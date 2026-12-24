use std::collections::HashMap;
use std::time::Instant;

use smoltcp::iface::{SocketHandle, SocketSet};
use smoltcp::socket::tcp;
use smoltcp::wire::{IpAddress, IpEndpoint};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Notify, mpsc, oneshot};

use crate::connector;
use crate::device::SynInfo;
use crate::mtu;

/// How long a host stream connected for a guest SYN waits for the guest to
/// finish the handshake before it is dropped.
const PRECONNECTED_TTL: std::time::Duration = std::time::Duration::from_secs(30);

/// Number of 64 KB chunks buffered per direction per bridge.
/// 128 × 64 KB = 8 MB of read-ahead per active connection.
const CHANNEL_CAP: usize = 128;
const CHUNK_SIZE: usize = 65536;

/// Per-connection bridge: channels connect the smoltcp poll loop (sync) to
/// per-direction tokio tasks (async) that do the actual TCP I/O.
///
/// H2G (host → guest): TCP reader task fills h2g_rx; poll loop drains it
///   into smoltcp's TX buffer every cycle.
/// G2H (guest → host): poll loop drains smoltcp's RX buffer into g2h_tx;
///   TCP writer task drains g2h_rx and writes to the host stream.
struct BridgeState {
    h2g_rx: mpsc::Receiver<Vec<u8>>,
    /// Chunk partially consumed into smoltcp TX last cycle (offset = bytes already sent).
    h2g_overflow: Option<(Vec<u8>, usize)>,
    host_eof: bool,

    g2h_tx: Option<mpsc::Sender<Vec<u8>>>,
    /// Data read from smoltcp RX that didn't fit in g2h_tx (channel was full).
    g2h_stash: Option<Vec<u8>>,
    writer_task: tokio::task::JoinHandle<()>,
}

impl BridgeState {
    fn new(stream: tokio::net::TcpStream, wake: Arc<Notify>) -> Self {
        let (h2g_tx, h2g_rx) = mpsc::channel::<Vec<u8>>(CHANNEL_CAP);
        let (g2h_tx, mut g2h_rx) = mpsc::channel::<Vec<u8>>(CHANNEL_CAP);

        let (mut read_half, mut write_half) = stream.into_split();

        // H2G: read from the host TCP stream and enqueue for the poll loop.
        let reader_wake = wake.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; CHUNK_SIZE];
            loop {
                let result = tokio::select! {
                    _ = h2g_tx.closed() => break,
                    result = read_half.read(&mut buf) => result,
                };
                match result {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if h2g_tx.send(buf[..n].to_vec()).await.is_err() {
                            break; // poll loop dropped h2g_rx → bridge torn down
                        }
                        reader_wake.notify_one();
                    }
                }
            }
            drop(h2g_tx);
            reader_wake.notify_one();
        });

        // G2H: drain the g2h channel and write to the host TCP stream.
        let writer_task = tokio::spawn(async move {
            while let Some(data) = g2h_rx.recv().await {
                wake.notify_one();
                if write_half.write_all(&data).await.is_err() {
                    break;
                }
            }
            drop(g2h_rx);
            let _ = write_half.shutdown().await;
            wake.notify_one();
        });

        BridgeState {
            h2g_rx,
            h2g_overflow: None,
            host_eof: false,
            g2h_tx: Some(g2h_tx),
            g2h_stash: None,
            writer_task,
        }
    }

    /// Drain buffered host data into smoltcp's TX buffer.
    /// Returns `true` when the host TCP connection has closed (h2g channel disconnected).
    fn poll_h2g(&mut self, socket: &mut tcp::Socket) -> bool {
        // Finish sending any chunk that was only partially consumed last cycle.
        if let Some((data, offset)) = &mut self.h2g_overflow {
            let send_avail = socket.send_capacity().saturating_sub(socket.send_queue());
            if send_avail == 0 {
                return false;
            }
            let remaining = &data[*offset..];
            let n = remaining.len().min(send_avail);
            let _ = socket.send_slice(&remaining[..n]);
            *offset += n;
            if *offset >= data.len() {
                self.h2g_overflow = None;
            } else {
                return false; // TX buffer still full
            }
        }

        // Drain as many channel items as smoltcp's TX buffer will accept.
        loop {
            let send_avail = socket.send_capacity().saturating_sub(socket.send_queue());
            match self.h2g_rx.try_recv() {
                Ok(data) => {
                    let n = data.len().min(send_avail);
                    if n > 0 {
                        let _ = socket.send_slice(&data[..n]);
                    }
                    if n < data.len() {
                        self.h2g_overflow = Some((data, n));
                        return false; // TX buffer full; resume next cycle
                    }
                }
                Err(mpsc::error::TryRecvError::Empty) => return false,
                Err(mpsc::error::TryRecvError::Disconnected) => return true, // host closed
            }
        }
    }

    /// Drain smoltcp's RX buffer into the g2h channel.
    /// Returns `true` when the G2H TCP writer task has exited.
    fn poll_g2h(&mut self, socket: &mut tcp::Socket) -> bool {
        let Some(tx) = &self.g2h_tx else {
            return false;
        };
        if tx.is_closed() {
            return true;
        }
        // Retry stashed data that didn't fit in the channel last cycle.
        if let Some(data) = self.g2h_stash.take() {
            match tx.try_send(data) {
                Ok(_) => {}
                Err(mpsc::error::TrySendError::Full(d)) => {
                    self.g2h_stash = Some(d);
                    return false; // Channel still full → backpressure to guest
                }
                Err(mpsc::error::TrySendError::Closed(_)) => return true,
            }
        }

        while socket.can_recv() {
            let mut buf = vec![0u8; CHUNK_SIZE];
            match socket.recv_slice(&mut buf) {
                Ok(0) => break,
                Ok(n) => match tx.try_send(buf[..n].to_vec()) {
                    Ok(_) => {}
                    Err(mpsc::error::TrySendError::Full(d)) => {
                        self.g2h_stash = Some(d);
                        break; // Channel full → stop draining → TCP zero-window to guest
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => return true,
                },
                Err(_) => break,
            }
        }
        if !socket.may_recv() && self.g2h_stash.is_none() {
            // Guest FIN: finish queued writes and half-close the host stream.
            // Its read half remains live for the response.
            self.g2h_tx.take();
        }
        false
    }
}

pub(crate) struct ReoriginBridge {
    wake: Arc<Notify>,
    bridges: HashMap<SocketHandle, BridgeState>,
    /// Async connects in flight. Each resolves to a tokio TcpStream (or error).
    pending: HashMap<SocketHandle, oneshot::Receiver<std::io::Result<tokio::net::TcpStream>>>,
    /// Host streams already connected for a guest SYN, keyed by
    /// (local = destination, remote = guest) endpoints of the future socket.
    preconnected: HashMap<(IpEndpoint, IpEndpoint), (tokio::net::TcpStream, Instant)>,
    max_bridges: usize,
    mtu: u16,
}

impl ReoriginBridge {
    pub fn new(mtu: u16) -> Self {
        Self {
            wake: Arc::new(Notify::new()),
            bridges: HashMap::new(),
            pending: HashMap::new(),
            preconnected: HashMap::new(),
            max_bridges: 256,
            mtu,
        }
    }

    /// Keep the host stream the connector opened for `syn`; it is bridged as
    /// soon as smoltcp finishes the guest handshake for that SYN.
    pub fn adopt(&mut self, syn: SynInfo, stream: tokio::net::TcpStream) {
        let key = (endpoint(syn.dst), endpoint(syn.src));
        self.preconnected.insert(key, (stream, Instant::now()));
    }

    /// Promote completed async connects into active bridges; reset sockets on failure.
    pub fn poll_pending(&mut self, sockets: &mut SocketSet) {
        let handles: Vec<SocketHandle> = self.pending.keys().copied().collect();
        for handle in handles {
            let rx = self.pending.get_mut(&handle).unwrap();
            match rx.try_recv() {
                Ok(Ok(stream)) => {
                    self.pending.remove(&handle);
                    let socket = sockets.get_mut::<tcp::Socket>(handle);
                    if socket.is_open() {
                        self.bridges
                            .insert(handle, BridgeState::new(stream, self.wake.clone()));
                    } else {
                        socket.close(); // guest closed while we were connecting
                    }
                }
                Ok(Err(_)) => {
                    self.pending.remove(&handle);
                    // RST, not FIN: the guest must see a failed connection,
                    // not a peer that closed after accepting.
                    sockets.get_mut::<tcp::Socket>(handle).abort();
                }
                Err(oneshot::error::TryRecvError::Empty) => {}
                Err(oneshot::error::TryRecvError::Closed) => {
                    self.pending.remove(&handle);
                    sockets.get_mut::<tcp::Socket>(handle).abort();
                }
            }
        }
    }

    /// Forward data between active bridges and smoltcp sockets.
    pub fn poll_bridges(&mut self, sockets: &mut SocketSet) {
        let handles: Vec<SocketHandle> = self.bridges.keys().copied().collect();
        for handle in handles {
            let socket = sockets.get_mut::<tcp::Socket>(handle);
            if !socket.is_open() {
                if let Some(bridge) = self.bridges.remove(&handle)
                    && socket.state() != tcp::State::TimeWait
                    && bridge.g2h_tx.is_some()
                {
                    bridge.writer_task.abort();
                }
                socket.close();
                continue;
            }

            let bridge = self.bridges.get_mut(&handle).unwrap();
            if !bridge.host_eof && bridge.poll_h2g(socket) {
                bridge.host_eof = true;
                // Host FIN closes only the guest-facing transmit half.
                socket.close();
            }
            if bridge.poll_g2h(socket) {
                self.bridges.remove(&handle);
                socket.abort();
            }
        }
    }

    /// Detect newly-established smoltcp sockets and bridge them to their
    /// pre-connected host stream (or, as a fallback, dial the host now).
    pub fn handle_new_connections(&mut self, sockets: &mut SocketSet) {
        self.preconnected
            .retain(|_, (_, since)| since.elapsed() < PRECONNECTED_TTL);

        if self.bridges.len() + self.pending.len() >= self.max_bridges {
            return;
        }

        let new_connections: Vec<(SocketHandle, IpEndpoint, Option<IpEndpoint>)> = sockets
            .iter()
            .filter_map(|(handle, socket)| {
                if self.bridges.contains_key(&handle) || self.pending.contains_key(&handle) {
                    return None;
                }
                match socket {
                    smoltcp::socket::Socket::Tcp(tcp_socket) => {
                        if tcp_socket.state() != tcp::State::Established {
                            return None;
                        }
                        let endpoint = tcp_socket.local_endpoint()?;
                        if let IpAddress::Ipv4(v4) = endpoint.addr {
                            let o = v4.octets();
                            if o[0] == 127 || o == [0, 0, 0, 0] {
                                return None;
                            }
                            if o == [172, 16, 0, 2] {
                                return None;
                            }
                            // Gateway-local sockets belong to port publishing,
                            // except guest connects to the host alias, which
                            // the connector already dialed and adopted.
                            if o == [172, 16, 0, 1]
                                && !self
                                    .preconnected
                                    .contains_key(&(endpoint, tcp_socket.remote_endpoint()?))
                            {
                                return None;
                            }
                        }
                        Some((handle, endpoint, tcp_socket.remote_endpoint()))
                    }
                    _ => None,
                }
            })
            .collect();

        let _mss = mtu::mss_for_mtu(self.mtu);

        for (handle, endpoint, remote) in new_connections {
            if let Some((stream, _)) = remote.and_then(|r| self.preconnected.remove(&(endpoint, r)))
            {
                self.bridges
                    .insert(handle, BridgeState::new(stream, self.wake.clone()));
                continue;
            }

            let IpAddress::Ipv4(ip) = endpoint.addr else {
                sockets.get_mut::<tcp::Socket>(handle).abort();
                continue;
            };
            let dst = std::net::SocketAddrV4::new(ip, endpoint.port);
            let (tx, rx) = oneshot::channel::<std::io::Result<tokio::net::TcpStream>>();
            tokio::spawn(async move {
                let _ = tx.send(connector::connect_host(dst).await);
            });
            self.pending.insert(handle, rx);
        }
    }

    #[allow(dead_code)]
    pub fn bridge_count(&self) -> usize {
        self.bridges.len()
    }

    #[allow(dead_code)]
    pub fn preconnected_count(&self) -> usize {
        self.preconnected.len()
    }

    /// Connections in setup still need timer polling. Established bridges signal their own readiness.
    pub fn needs_polling(&self) -> bool {
        !self.pending.is_empty() || !self.preconnected.is_empty()
    }

    pub fn notifier(&self) -> Arc<Notify> {
        self.wake.clone()
    }

    /// Whether `handle` is still referenced by an active bridge or pending connect.
    pub fn owns(&self, handle: SocketHandle) -> bool {
        self.bridges.contains_key(&handle) || self.pending.contains_key(&handle)
    }
}

fn endpoint(addr: std::net::SocketAddrV4) -> IpEndpoint {
    IpEndpoint::new(IpAddress::Ipv4(*addr.ip()), addr.port())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "measure 1, 10 or 100 stalled TCP consumers with SPECK_PRESSURE_STREAMS"]
    async fn reorigin_slow_consumer_pressure_measurement() {
        fn snapshot() -> (usize, usize, usize) {
            let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
            assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) }, 0);
            let mut task: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
            let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
            assert_eq!(
                unsafe {
                    libc::proc_pidinfo(
                        std::process::id() as libc::c_int,
                        libc::PROC_PIDTASKINFO,
                        0,
                        (&mut task as *mut libc::proc_taskinfo).cast(),
                        size,
                    )
                },
                size
            );
            (
                usage.ru_maxrss as usize,
                task.pti_threadnum as usize,
                std::fs::read_dir("/dev/fd").unwrap().count(),
            )
        }
        let streams: usize = std::env::var("SPECK_PRESSURE_STREAMS")
            .unwrap_or_else(|_| "1".into())
            .parse()
            .unwrap();
        assert!(matches!(streams, 1 | 10 | 100));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let baseline = snapshot();
        let payload = vec![0x5a; 2 * 1024 * 1024];
        let wake = Arc::new(Notify::new());
        let mut bridges = Vec::new();
        let mut hosts = Vec::new();
        for _ in 0..streams {
            let mut host = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let (guest, _) = listener.accept().await.unwrap();
            bridges.push(BridgeState::new(guest, wake.clone()));
            host.write_all(&payload).await.unwrap();
            hosts.push(host);
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let measured = snapshot();
        let mut queued = 0;
        for bridge in &mut bridges {
            while let Ok(chunk) = bridge.h2g_rx.try_recv() {
                assert!(chunk.iter().all(|byte| *byte == 0x5a));
                queued += chunk.len();
            }
        }
        assert_eq!(queued, payload.len() * streams);
        println!(
            "PRESSURE reorigin streams={streams} queued_bytes={queued} maxrss_delta_bytes={} thread_delta={} fd_delta={}",
            measured.0.saturating_sub(baseline.0),
            measured.1.saturating_sub(baseline.1),
            measured.2.saturating_sub(baseline.2)
        );
        drop(bridges);
        drop(hosts);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while snapshot().2 > baseline.2 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(snapshot().2 <= baseline.2);
        println!("PRESSURE reorigin recovery fds={}", snapshot().2);
    }

    #[tokio::test]
    async fn established_bridge_notifies_on_host_data_and_eof() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut host = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (guest, _) = listener.accept().await.unwrap();
        let wake = Arc::new(Notify::new());
        let mut bridge = BridgeState::new(guest, wake.clone());
        host.write_all(b"echo").await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), wake.notified())
            .await
            .unwrap();
        assert_eq!(bridge.h2g_rx.try_recv().unwrap(), b"echo");
        host.shutdown().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), wake.notified())
            .await
            .unwrap();
        assert!(matches!(
            bridge.h2g_rx.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
        bridge
            .g2h_tx
            .as_ref()
            .unwrap()
            .send(b"after FIN".to_vec())
            .await
            .unwrap();
        let mut reply = [0; 9];
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            host.read_exact(&mut reply),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(&reply, b"after FIN");
    }

    #[tokio::test]
    async fn guest_receive_eof_flushes_host_write_half_without_stopping_reads() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut host = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (guest, _) = listener.accept().await.unwrap();
        let wake = Arc::new(Notify::new());
        let mut bridge = BridgeState::new(guest, wake);
        bridge
            .g2h_tx
            .as_ref()
            .unwrap()
            .send(b"request".to_vec())
            .await
            .unwrap();
        // A socket with no readable half models the drained receive queue after FIN.
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; 1024]),
            tcp::SocketBuffer::new(vec![0; 1024]),
        );
        assert!(!socket.may_recv());
        assert!(!bridge.poll_g2h(&mut socket));
        let mut request = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            host.read_to_end(&mut request),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(request, b"request");
        host.write_all(b"response").await.unwrap();
        let reply = tokio::time::timeout(std::time::Duration::from_secs(1), bridge.h2g_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply, b"response");
    }
}
