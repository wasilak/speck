use std::os::unix::io::AsRawFd;
use std::path::PathBuf;

use crate::config::{GuestConfig, PortMapConfig, PortMapUpdate};
use crate::error::Error;
use crate::vm_thread::{VmCommand, VmThread};
use crate::vsock::VzSocket;
use speck_core::EventSink;

const BRIDGE_CHUNK_SIZE: usize = 65536;
const BRIDGE_MIN_CHUNK_CHARGE: usize = 4096;
const BRIDGE_QUEUE_BYTES: usize = 16 * 1024 * 1024;
const BRIDGE_QUEUE_CHUNKS: usize = BRIDGE_QUEUE_BYTES / BRIDGE_MIN_CHUNK_CHARGE;
const BRIDGE_GLOBAL_QUEUE_BYTES: usize = 256 * 1024 * 1024;
static BRIDGE_GLOBAL_QUEUED_BYTES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

struct BridgeQueueChunk {
    bytes: Vec<u8>,
    charged_bytes: usize,
    bridge_queued_bytes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl Drop for BridgeQueueChunk {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;

        BRIDGE_GLOBAL_QUEUED_BYTES.fetch_sub(self.charged_bytes, Ordering::Relaxed);
        self.bridge_queued_bytes
            .fetch_sub(self.charged_bytes, Ordering::Relaxed);
    }
}

enum BridgeQueueError {
    BudgetExceeded,
    Disconnected,
}

fn reserve_bridge_bytes(
    counter: &std::sync::atomic::AtomicUsize,
    bytes: usize,
    limit: usize,
) -> bool {
    use std::sync::atomic::Ordering;

    let mut current = counter.load(Ordering::Relaxed);
    loop {
        if bytes > limit.saturating_sub(current) {
            return false;
        }
        match counter.compare_exchange_weak(
            current,
            current + bytes,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
}

fn try_enqueue_bridge_chunk(
    tx: &std::sync::mpsc::SyncSender<BridgeQueueChunk>,
    bridge_queued_bytes: &std::sync::Arc<std::sync::atomic::AtomicUsize>,
    bytes: Vec<u8>,
) -> Result<(), BridgeQueueError> {
    let charged_bytes = bytes.len().max(BRIDGE_MIN_CHUNK_CHARGE);
    if !reserve_bridge_bytes(
        &BRIDGE_GLOBAL_QUEUED_BYTES,
        charged_bytes,
        BRIDGE_GLOBAL_QUEUE_BYTES,
    ) {
        return Err(BridgeQueueError::BudgetExceeded);
    }
    if !reserve_bridge_bytes(bridge_queued_bytes, charged_bytes, BRIDGE_QUEUE_BYTES) {
        BRIDGE_GLOBAL_QUEUED_BYTES.fetch_sub(charged_bytes, std::sync::atomic::Ordering::Relaxed);
        return Err(BridgeQueueError::BudgetExceeded);
    }

    let chunk = BridgeQueueChunk {
        bytes,
        charged_bytes,
        bridge_queued_bytes: std::sync::Arc::clone(bridge_queued_bytes),
    };
    match tx.try_send(chunk) {
        Ok(()) => Ok(()),
        Err(std::sync::mpsc::TrySendError::Full(_)) => Err(BridgeQueueError::BudgetExceeded),
        Err(std::sync::mpsc::TrySendError::Disconnected(_)) => Err(BridgeQueueError::Disconnected),
    }
}

pub struct Guest {
    thread: VmThread,
    config: GuestConfig,
    sink: Option<Box<dyn EventSink>>,
}

impl Guest {
    pub fn new(config: GuestConfig) -> Self {
        Self {
            thread: VmThread::spawn(),
            config,
            sink: None,
        }
    }

    pub fn with_sink(mut self, sink: Box<dyn EventSink>) -> Self {
        self.sink = Some(sink);
        self
    }

    pub fn start(&self) -> Result<speck_core::VmState, Error> {
        let state = self.thread.start(self.config.clone())?;
        let core_state = speck_core::VmState::from(state);
        if let Some(ref sink) = self.sink {
            sink.emit(speck_core::EngineEvent::VmStateChanged {
                state: core_state.clone(),
            });
        }
        Ok(core_state)
    }

    pub fn stop(&self) -> Result<speck_core::VmState, Error> {
        let state = self.thread.stop(self.config.stop_timeout)?;
        let core_state = speck_core::VmState::from(state);
        if let Some(ref sink) = self.sink {
            sink.emit(speck_core::EngineEvent::VmStateChanged {
                state: core_state.clone(),
            });
        }
        Ok(core_state)
    }

    pub fn state(&self) -> speck_core::VmState {
        self.thread
            .state()
            .map(speck_core::VmState::from)
            .unwrap_or(speck_core::VmState::Stopped)
    }

    pub fn vsock_connect(&self, port: u32) -> Result<VzSocket, Error> {
        self.thread.vsock_connect(port)
    }

    /// Open and drop a connection to vminitd's dockerd forwarder. It accepts
    /// even while dockerd itself is stalled, so success means the guest side
    /// of the Docker bridge is alive; after a guest crash or silent reboot
    /// the connection is refused.
    pub fn probe_docker_forwarder(&self) -> Result<(), Error> {
        self.vsock_connect(self.config.docker_vsock_port.unwrap_or(9003))
            .map(drop)
    }

    pub fn join(&mut self) -> Result<(), Error> {
        self.thread.join()
    }

    pub fn netstack_fd(&self) -> Result<std::os::unix::io::RawFd, Error> {
        self.thread.netstack_fd()
    }

    pub fn dns_vsock_fd(&self) -> Result<std::os::unix::io::RawFd, Error> {
        self.thread.dns_vsock_fd()
    }

    /// Connect to the guest vsock DNS forwarder on `port` and return the raw fd.
    ///
    /// Must be called AFTER `wait_for_ready`. Blocks up to 10 s for the connection.
    pub fn connect_dns_vsock(&self, port: u32) -> Result<std::os::unix::io::RawFd, Error> {
        self.thread.connect_dns_vsock(port)
    }

    /// Return the configured vminitd log relay vsock port, if enabled.
    pub fn log_relay_vsock_port(&self) -> Option<u32> {
        self.config.log_relay_vsock_port
    }

    pub fn add_port_map(&self, host_port: u16, container_port: u16) -> Result<(), Error> {
        self.thread.add_port_map_config(PortMapConfig {
            host_port,
            container_port,
            target_ip: None,
            udp: false,
        })
    }

    pub fn remove_port_map(&self, host_port: u16, container_port: u16) -> Result<(), Error> {
        self.thread.remove_port_map_config(PortMapConfig {
            host_port,
            container_port,
            target_ip: None,
            udp: false,
        })
    }

    pub fn add_port_map_config(&self, config: PortMapConfig) -> Result<(), Error> {
        self.thread.add_port_map_config(config)
    }

    pub fn remove_port_map_config(&self, config: PortMapConfig) -> Result<(), Error> {
        self.thread.remove_port_map_config(config)
    }

    /// Update the pre-provisioned `virtiofs-binds` VirtioFS device with Docker
    /// bind mounts (D-05).
    ///
    /// Bind mounts are accumulated across containers: repeated calls append to the
    /// list and rebuild `VZMultipleDirectoryShare` on the running VM so every
    /// container's bind-mounted host paths remain visible. Returns
    /// `Err(NotRunning)` if the VM is not yet started.
    pub fn add_bind_mounts(
        &self,
        binds: Vec<crate::config::VolumeMountConfig>,
    ) -> Result<(), Error> {
        self.thread.update_bind_mounts(binds)
    }

    /// Remove bind mounts previously registered for a container.
    pub fn remove_bind_mounts(
        &self,
        binds: Vec<crate::config::VolumeMountConfig>,
    ) -> Result<(), Error> {
        self.thread.remove_bind_mounts(binds)
    }

    /// Register the netstack port-map sender with the VM thread.
    ///
    /// Delegates to [`VmThread::set_port_map_channel`]. Required by `up.rs` (Plan 06.1-02)
    /// to wire the netstack's receiver so that subsequent `add_port_map` calls are forwarded.
    pub fn set_port_map_channel(
        &self,
        tx: tokio::sync::mpsc::Sender<PortMapUpdate>,
    ) -> Result<(), Error> {
        self.thread.set_port_map_channel(tx)
    }

    /// Build a closure that creates a new vsock connection to `port` on demand.
    ///
    /// The returned closure captures a cloned `mpsc::Sender<VmCommand>` from a `std::sync::mpsc`
    /// channel, so it is safe to call from any thread context — `std::thread::spawn` OS threads,
    /// async tasks, or synchronous callers.
    fn vsock_connector_for_port(
        &self,
        port: u32,
    ) -> impl Fn() -> Result<VzSocket, Error> + Send + Sync + 'static {
        let sender = self.thread.clone_cmd_sender();
        move || {
            let (tx, rx) = std::sync::mpsc::channel();
            sender
                .send(VmCommand::VsockConnect { port, reply: tx })
                .map_err(|_| Error::ChannelError("vm thread channel closed".into()))?;
            rx.recv()
                .map_err(|_| Error::ChannelError("vm thread reply channel closed".into()))?
        }
    }

    /// Block until vminitd sends the READY signal on the configured vsock port.
    ///
    /// Delegates to [`VmThread::wait_for_ready`] using `ready_vsock_port` from the config.
    /// Returns an error if `ready_vsock_port` is not set in the config.
    pub fn wait_for_ready(&self) -> Result<(), Error> {
        let ready_vsock_port = self.config.ready_vsock_port.ok_or_else(|| {
            Error::VsockConnect("ready_vsock_port not configured in GuestConfig".into())
        })?;
        self.thread.wait_for_ready(ready_vsock_port)
    }

    /// Connect the in-guest BuildKit gRPC socket to a persistent Unix socket on the host.
    ///
    /// Binds a temporary Unix socket at `/tmp/speck-buildkitd-<pid>-<port>.sock` and spawns
    /// a persistent proxy thread that accepts multiple sequential Unix clients, creating a
    /// fresh vsock connection for each one. Returns the path to the Unix socket.
    pub fn buildkitd_unix_proxy(&self) -> Result<PathBuf, Error> {
        let buildkitd_vsock_port = self
            .config
            .buildkitd_vsock_port
            .ok_or_else(|| Error::VsockConnect("buildkitd_vsock_port not configured".into()))?;

        let sock_path = std::env::temp_dir().join(format!(
            "speck-buildkitd-{}-{}.sock",
            std::process::id(),
            buildkitd_vsock_port,
        ));

        unix_vsock_proxy(
            self.vsock_connector_for_port(buildkitd_vsock_port),
            sock_path.clone(),
            "buildkitd",
        )?;

        Ok(sock_path)
    }

    /// Connect the in-guest containerd gRPC socket to a persistent Unix socket on the host.
    ///
    /// Binds a temporary Unix socket at `/tmp/speck-containerd-<pid>-<port>.sock` and spawns
    /// a persistent proxy thread that accepts multiple sequential Unix clients, creating a
    /// fresh vsock connection for each one. Returns the path to the Unix socket.
    /// Callers can pass that path to `containerd_client::connect()`.
    pub fn containerd_unix_proxy(&self) -> Result<PathBuf, Error> {
        let containerd_vsock_port = self
            .config
            .containerd_vsock_port
            .ok_or_else(|| Error::VsockConnect("containerd_vsock_port not configured".into()))?;

        let sock_path = std::env::temp_dir().join(format!(
            "speck-containerd-{}-{}.sock",
            std::process::id(),
            containerd_vsock_port,
        ));

        unix_vsock_proxy(
            self.vsock_connector_for_port(containerd_vsock_port),
            sock_path.clone(),
            "containerd",
        )?;

        Ok(sock_path)
    }

    /// Expose the guest Docker Engine (moby) socket on a host Unix socket.
    ///
    /// Binds `sock_path` (typically `$SPECK_HOME/speck.sock`) and transparently
    /// forwards every connection to the dockerd vsock port inside the guest.
    /// Because moby is the Docker API reference implementation, no shim layer
    /// is needed — raw bytes flow straight through.
    pub fn docker_api_unix_proxy(&self, sock_path: PathBuf) -> Result<PathBuf, Error> {
        let docker_vsock_port = self.config.docker_vsock_port.unwrap_or(9003);

        unix_vsock_proxy(
            self.vsock_connector_for_port(docker_vsock_port),
            sock_path.clone(),
            "dockerd",
        )?;

        Ok(sock_path)
    }
}

/// Bind a Unix socket at `sock_path` and spawn a persistent proxy thread.
///
/// For each accepted Unix client a fresh vsock connection is created via `connector`, then
/// [`bridge_vsock_unix`] copies bytes bidirectionally. Stale socket files are removed before
/// binding. The proxy thread runs until the listener returns an error.
fn unix_vsock_proxy(
    connector: impl Fn() -> Result<VzSocket, Error> + Send + 'static,
    sock_path: PathBuf,
    label: &'static str,
) -> Result<(), Error> {
    const CONNECT_RETRIES: usize = 3;
    const CONNECT_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(25);

    // Remove stale socket file if it exists (e.g., from a previous run).
    let _ = std::fs::remove_file(&sock_path);

    let listener = std::os::unix::net::UnixListener::bind(&sock_path).map_err(Error::NetworkIo)?;

    // Persistent proxy thread: accepts multiple clients, each gets its own vsock connection.
    std::thread::spawn(move || {
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    let mut stream = Some(stream);
                    let mut connected = None;
                    for attempt in 1..=CONNECT_RETRIES {
                        match connector() {
                            Ok(vsock) => {
                                connected = Some(vsock);
                                break;
                            }
                            Err(err) if attempt < CONNECT_RETRIES => {
                                tracing::debug!(
                                    error = %err,
                                    attempt,
                                    retries = CONNECT_RETRIES,
                                    "transient vsock connect failure for {label} proxy client; retrying"
                                );
                                std::thread::sleep(CONNECT_RETRY_DELAY);
                            }
                            Err(err) => {
                                tracing::warn!(
                                    error = %err,
                                    retries = CONNECT_RETRIES,
                                    "vsock connect failed for {label} proxy client"
                                );
                            }
                        }
                    }

                    if let Some(vsock) = connected {
                        let stream = stream.take().expect("accepted unix stream missing");
                        std::thread::spawn(move || bridge_vsock_unix(vsock, stream));
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "{label} unix listener accept error; proxy exiting");
                    break;
                }
            }
        }
    });

    Ok(())
}

/// Bidirectional byte bridge between a [`VzSocket`] (vsock) and a [`UnixStream`].
///
/// Three threads cooperate:
///
/// - a **drain thread** owns the vsock read fd and does nothing but read and
///   queue chunks — its only blocking point is the vsock `read` itself, so
///   Virtualization.framework's fixed 8KB socketpair send buffer can never
///   fill due to downstream backpressure (which makes the framework DROP data
///   and close the connection);
/// - a **downstream writer thread** dequeues chunks and writes them to the
///   unix stream, emitting the half-close and cancel byte only after the
///   queue is fully flushed;
/// - the **calling thread** runs the unix→vsock `poll()` loop.
///
/// A `pipe()` is used as a cancellation signal: the downstream writer thread
/// writes a byte when the vsock→unix direction finishes; the unix→vsock
/// `poll()` wakes up and exits. This is necessary because macOS `AF_UNIX`
/// sockets do not unblock a concurrent `read()` via `shutdown()`.
fn bridge_vsock_unix(vsock: VzSocket, stream: std::os::unix::net::UnixStream) {
    // Dup the vsock fd so both directions have independent ownership.
    let dup_fd = unsafe { libc::dup(vsock.as_raw_fd()) };
    if dup_fd < 0 {
        return;
    }
    let vsock_dup = unsafe { VzSocket::from_raw_fd(dup_fd) };

    let stream_clone = match stream.try_clone() {
        Ok(stream) => stream,
        Err(e) => {
            tracing::warn!(error = %e, "failed to clone unix stream for vsock bridge; dropping connection");
            return;
        }
    };

    // Cancellation pipe: the vsock→unix thread writes a byte when it finishes;
    // the unix→vsock poll() wakes up and exits cleanly.
    let mut pipe_fds = [0i32; 2];
    if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } < 0 {
        return;
    }
    let cancel_r = pipe_fds[0];
    let cancel_w = pipe_fds[1];
    let overflow_cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let overflow_cancelled_writer = std::sync::Arc::clone(&overflow_cancelled);

    // Keep draining vsock without waiting for the downstream writer. Queue
    // usage is capped at 16 MiB per connection and 256 MiB across all bridges.
    // On overflow, abort explicitly; never block the reader or report success.
    let (tx, rx) = std::sync::mpsc::sync_channel::<BridgeQueueChunk>(BRIDGE_QUEUE_CHUNKS);
    let bridge_queued_bytes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let bridge_queued_bytes_drain = std::sync::Arc::clone(&bridge_queued_bytes);
    let cancel_w_drain = unsafe { libc::dup(cancel_w) };
    if cancel_w_drain < 0 {
        unsafe {
            libc::close(cancel_r);
            libc::close(cancel_w);
        }
        return;
    }

    // Drain thread: owns the vsock read fd. Never blocks on anything except
    // the vsock read itself, so the framework's writer-side buffer is always
    // drained promptly. On EOF/error it exits, dropping `tx` — the flush
    // signal for the writer thread. On the error/cancel teardown paths the
    // unix→vsock loop's SHUT_RDWR on the dup'd fd (same open file
    // description) unblocks a `read` parked here, so this thread cannot leak
    // when the downstream dies first. On the client half-close path there is
    // deliberately no SHUT_RDWR: this thread keeps draining guest output and
    // exits on its own via guest EOF — which is what triggers the cancel byte
    // that releases the parked unix→vsock thread.
    std::thread::spawn(move || {
        let vsock_read = vsock;
        let mut buf = [0u8; BRIDGE_CHUNK_SIZE];
        let mut overflowed = false;
        let mut bytes_read = 0u64;
        loop {
            match vsock_read.read(&mut buf) {
                Ok(0) => break,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    tracing::debug!(error = %err, bytes_read, "vsock proxy read ended with error");
                    break;
                }
                Ok(n) => {
                    bytes_read += n as u64;
                    match try_enqueue_bridge_chunk(
                        &tx,
                        &bridge_queued_bytes_drain,
                        buf[..n].to_vec(),
                    ) {
                        Ok(()) => {}
                        Err(BridgeQueueError::BudgetExceeded) => {
                            overflowed = true;
                            break;
                        }
                        Err(BridgeQueueError::Disconnected) => break,
                    }
                }
            }
        }
        tracing::debug!(bytes_read, overflowed, "vsock proxy drain ended");
        if overflowed {
            tracing::warn!(
                per_stream_queue_bytes = BRIDGE_QUEUE_BYTES,
                global_queue_bytes = BRIDGE_GLOBAL_QUEUE_BYTES,
                "vsock proxy slow consumer exceeded its queue; cancelling connection"
            );
            let overflow = [1u8];
            unsafe {
                libc::write(
                    cancel_w_drain,
                    overflow.as_ptr() as *const libc::c_void,
                    overflow.len(),
                );
            }
        }
        unsafe { libc::close(cancel_w_drain) };
    });

    // Downstream writer thread: owns the unix write half and `cancel_w`.
    // On guest EOF, `recv()` flushes queued chunks before half-close and cancel.
    // On overflow, the caller shuts the stream down and interrupts this writer.
    //
    // NOTE: the unix→vsock loop below sets O_NONBLOCK on the shared open file
    // description, so writes here can fail with WouldBlock under downstream
    // backpressure; `write_chunk_blocking` waits for writability via
    // poll(POLLOUT) instead of erroring out.
    std::thread::spawn(move || {
        let stream_write = stream_clone;
        let mut bytes_written = 0u64;
        while let Ok(chunk) = rx.recv() {
            if write_chunk_blocking(&stream_write, &chunk.bytes).is_err() {
                break;
            }
            bytes_written += chunk.bytes.len() as u64;
        }
        tracing::debug!(bytes_written, "vsock proxy downstream writer ended");
        let _ = stream_write.shutdown(std::net::Shutdown::Write);
        if !overflow_cancelled_writer.load(std::sync::atomic::Ordering::Relaxed) {
            unsafe {
                libc::write(cancel_w, c"".as_ptr() as *const libc::c_void, 1);
            }
        }
        unsafe { libc::close(cancel_w) };
    });

    // unix → vsock: poll-based so the cancellation pipe can interrupt it.
    {
        let stream_fd = stream.as_raw_fd();
        let vsock_write = vsock_dup;
        unsafe {
            let flags = libc::fcntl(stream_fd, libc::F_GETFL, 0);
            if flags < 0 || libc::fcntl(stream_fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
                tracing::warn!(error = %std::io::Error::last_os_error(), "failed to set unix stream nonblocking; dropping connection");
                // `cancel_w` is owned by the downstream writer thread, which
                // writes and closes it exactly once when the vsock→unix
                // direction ends; one-directional bridging continues.
                libc::close(cancel_r);
                return;
            }
        }
        /// Why the unix→vsock loop exited.
        enum ExitCause {
            /// Unix read-EOF: the client half-closed (docker CLI CloseWrite /
            /// stdin EOF on a hijacked stream). Only the vsock write direction
            /// may be shut down — the guest can still produce output.
            HalfClose,
            /// Unix read error, vsock write failure, poll error, or
            /// cancel-pipe wake: tear down both directions.
            Teardown,
            /// The userspace queue filled; cancel both sides so the connection
            /// fails instead of retaining unbounded memory or losing bytes.
            Overflow,
        }

        let mut buf = [0u8; 65536];
        let cause = 'outer: loop {
            let mut fds = [
                libc::pollfd {
                    fd: stream_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: cancel_r,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let ret = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
            if ret <= 0 {
                break ExitCause::Teardown;
            }

            if fds[1].revents & libc::POLLIN != 0 {
                let mut cancel = [0u8; 1];
                let n = unsafe {
                    libc::read(
                        cancel_r,
                        cancel.as_mut_ptr() as *mut libc::c_void,
                        cancel.len(),
                    )
                };
                break if n == 1 && cancel[0] == 1 {
                    ExitCause::Overflow
                } else {
                    ExitCause::Teardown
                };
            }

            if fds[0].revents != 0 {
                loop {
                    let n = unsafe {
                        libc::read(stream_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len())
                    };
                    if n <= 0 {
                        if n < 0 {
                            let e = std::io::Error::last_os_error();
                            if e.kind() == std::io::ErrorKind::WouldBlock {
                                break;
                            }
                            break 'outer ExitCause::Teardown;
                        }
                        // read == 0: client half-close. All client bytes were
                        // already written to the vsock before EOF was
                        // observed, so no flush is needed here.
                        break 'outer ExitCause::HalfClose;
                    }
                    let data = &buf[..n as usize];
                    let mut written = 0;
                    while written < data.len() {
                        match vsock_write.write(&data[written..]) {
                            Ok(0) | Err(_) => break 'outer ExitCause::Teardown,
                            Ok(w) => written += w,
                        }
                    }
                }
            }
        };

        match cause {
            ExitCause::HalfClose => {
                // Propagate the half-close to the guest: shut down ONLY the
                // vsock write direction. The drain thread keeps reading guest
                // output produced after the client's stdin EOF.
                unsafe { libc::shutdown(vsock_write.as_raw_fd(), libc::SHUT_WR) };
                // Park until the vsock→unix direction finishes: the drain
                // thread exits on guest EOF, the downstream writer thread
                // flushes the queue and then fires the cancel byte.
                //
                // Accepted trade-off (T-20-03): a client that fully closes is
                // indistinguishable from a half-close at read time. If the
                // guest never writes again, the bridge threads stay parked
                // until the guest's next write hits EPIPE at the downstream
                // writer, which fires the cancel byte. This mirrors the guest
                // sock_forwarder's half-close semantics (fixed in commit
                // d56a55ef) and is bounded per-connection.
                loop {
                    let mut pfd = libc::pollfd {
                        fd: cancel_r,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let ret = unsafe { libc::poll(&mut pfd, 1, -1) };
                    if ret > 0 {
                        break;
                    }
                    if ret < 0 {
                        let e = std::io::Error::last_os_error();
                        if e.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    }
                }
                // Defensive full shutdown: harmless — the cancel byte is
                // emitted strictly after the drain thread exited and the
                // queue was flushed downstream.
                unsafe { libc::shutdown(vsock_write.as_raw_fd(), libc::SHUT_RDWR) };
            }
            ExitCause::Teardown => {
                // Full teardown: this SHUT_RDWR is what unblocks a drain
                // thread parked in `read` when the downstream dies first
                // (same open file description as the dup'd read fd). Do not
                // weaken this path.
                unsafe { libc::shutdown(vsock_write.as_raw_fd(), libc::SHUT_RDWR) };
            }
            ExitCause::Overflow => {
                overflow_cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
                unsafe {
                    libc::shutdown(vsock_write.as_raw_fd(), libc::SHUT_RDWR);
                    libc::shutdown(stream_fd, libc::SHUT_RDWR);
                }
            }
        }
        unsafe { libc::close(cancel_r) };
        drop(stream);
    }
}

/// Write `data` fully to `stream`, waiting for writability on `WouldBlock`.
///
/// The unix→vsock poll loop sets `O_NONBLOCK` on the stream's open file
/// description (shared with the `try_clone`d write half), so a stalled
/// downstream consumer surfaces as `WouldBlock` here rather than a blocking
/// write. Waiting on poll(POLLOUT) keeps the writer thread parked without
/// erroring out — the drain thread keeps emptying the vsock fd meanwhile.
fn write_chunk_blocking(
    stream: &std::os::unix::net::UnixStream,
    mut data: &[u8],
) -> std::io::Result<()> {
    use std::io::Write;

    let mut stream_ref = stream;
    while !data.is_empty() {
        match stream_ref.write(data) {
            Ok(0) => return Err(std::io::Error::other("downstream write returned 0")),
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                let mut pfd = libc::pollfd {
                    fd: stream.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                };
                let ret = unsafe { libc::poll(&mut pfd, 1, -1) };
                if ret < 0 {
                    let e = std::io::Error::last_os_error();
                    if e.kind() != std::io::ErrorKind::Interrupted {
                        return Err(e);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl Drop for Guest {
    fn drop(&mut self) {
        let _ = self.thread.send_shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use speck_core::VmState;
    use std::time::Duration;

    fn wait_for_bridge_queue_bytes(expected: usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while BRIDGE_GLOBAL_QUEUED_BYTES.load(std::sync::atomic::Ordering::Relaxed) != expected {
            assert!(
                std::time::Instant::now() < deadline,
                "bridge queue reservations did not return to {expected} bytes"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    #[ignore = "requires com.apple.security.virtualization entitlement + signed binary"]
    fn test_guest_boots_to_running() {
        let config = GuestConfig {
            kernel_path: std::path::PathBuf::from(
                std::env::var("SPECK_HOME")
                    .map(|h| format!("{h}/kernel/vmlinux"))
                    .unwrap_or_else(|_| {
                        format!(
                            "{}/.local/share/speck/kernel/vmlinux",
                            std::env::var("HOME").unwrap_or_else(|_| "/tmp".into())
                        )
                    }),
            ),
            cmdline: "console=hvc0 quiet panic=-1".into(),
            ..Default::default()
        };
        let guest = Guest::new(config);
        let result = guest.start();
        assert!(result.is_ok(), "VM should boot: {:?}", result);
        assert_eq!(result.unwrap(), VmState::Running);
    }

    /// Regression test for guest-to-host vsock data loss under downstream
    /// backpressure.
    ///
    /// `VZVirtioSocketConnection`'s guest-to-host path flows through a
    /// framework-internal unix socketpair whose writer-side SO_SNDBUF is fixed
    /// at 8192 bytes. If the bridge blocks on downstream unix writes, that 8KB
    /// fills and the framework drops the remaining data and closes the
    /// connection. This test mimics the framework side with a socketpair whose
    /// writer SNDBUF is capped at 8192 and a downstream client that reads
    /// NOTHING for the entire duration of a 64KB write: the bridge must drain
    /// the vsock fd continuously regardless of downstream backpressure.
    #[test]
    fn bridge_drains_vsock_with_stalled_downstream() {
        use std::io::{Read, Write};
        use std::os::unix::io::IntoRawFd;
        use std::os::unix::net::UnixStream;

        // Fake Virtualization.framework socketpair. Cap the WRITER side send
        // buffer at 8192 to mimic the framework's fixed internal buffer (on
        // macOS AF_UNIX, in-flight capacity is governed solely by the writer's
        // SNDBUF).
        let (mut fw_writer, vsock_end) = UnixStream::pair().expect("framework socketpair");
        let sndbuf: libc::c_int = 8192;
        let rc = unsafe {
            libc::setsockopt(
                fw_writer.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                &sndbuf as *const libc::c_int as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        assert_eq!(rc, 0, "setsockopt(SO_SNDBUF=8192) failed");
        let vsock = unsafe { VzSocket::from_raw_fd(vsock_end.into_raw_fd()) };

        // Downstream pair: bridge_end goes into the bridge; client_end stalls.
        let (bridge_end, mut client_end) = UnixStream::pair().expect("downstream socketpair");

        // bridge_vsock_unix blocks its caller in the unix→vsock poll loop, so
        // run it on its own thread.
        let bridge = std::thread::spawn(move || bridge_vsock_unix(vsock, bridge_end));

        const TOTAL: usize = 65536;
        let expected: Vec<u8> = (0..TOTAL).map(|i| (i % 251) as u8).collect();

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let payload = expected.clone();
        let writer = std::thread::spawn(move || {
            fw_writer
                .write_all(&payload)
                .expect("framework writer failed");
            drop(fw_writer); // EOF for the drain side
            let _ = done_tx.send(());
        });

        // CRITICAL: nothing reads from client_end before this assertion — the
        // downstream stall during the entire write is the point of the test.
        done_rx.recv_timeout(Duration::from_secs(5)).expect(
            "vsock bridge applied downstream backpressure to the framework's \
             8KB buffer: the 64KB guest-side write did not complete within 5s",
        );
        writer.join().expect("framework writer thread panicked");

        // Only now does the stalled client read. Everything must arrive
        // intact, followed by EOF — proving the half-close and cancel byte
        // fired only after the queue was fully flushed.
        let mut got = Vec::new();
        client_end
            .read_to_end(&mut got)
            .expect("downstream read_to_end failed");
        assert_eq!(got.len(), TOTAL, "byte count mismatch at downstream");
        assert_eq!(got, expected, "payload corrupted in transit");
        drop(client_end);

        // The bridge call itself must return: the cancel pipe still
        // terminates the unix→vsock poll loop.
        bridge.join().expect("bridge thread panicked");
    }

    #[test]
    fn bridge_forwards_small_guest_response_before_guest_eof() {
        use std::io::{Read, Write};
        use std::os::unix::io::IntoRawFd;
        use std::os::unix::net::UnixStream;

        let (mut guest_end, vsock_end) = UnixStream::pair().expect("fake vsock socketpair");
        let vsock = unsafe { VzSocket::from_raw_fd(vsock_end.into_raw_fd()) };
        let (bridge_end, mut client_end) = UnixStream::pair().expect("downstream socketpair");
        client_end
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set client read timeout");
        let bridge = std::thread::spawn(move || bridge_vsock_unix(vsock, bridge_end));

        guest_end
            .write_all(b"OK")
            .expect("guest response write failed");
        let mut response = [0u8; 2];
        client_end
            .read_exact(&mut response)
            .expect("bridge waited for a full chunk or EOF before forwarding");
        assert_eq!(&response, b"OK");

        drop(guest_end);
        let mut tail = Vec::new();
        client_end
            .read_to_end(&mut tail)
            .expect("client read after guest EOF failed");
        assert!(tail.is_empty());
        bridge.join().expect("bridge thread panicked");
    }

    #[test]
    fn bridge_cancels_when_slow_consumer_exceeds_queue_budget() {
        use std::io::Write;
        use std::os::unix::io::IntoRawFd;
        use std::os::unix::net::UnixStream;

        let (mut fw_writer, vsock_end) = UnixStream::pair().expect("fake vsock socketpair");
        let vsock = unsafe { VzSocket::from_raw_fd(vsock_end.into_raw_fd()) };
        let (bridge_end, client_end) = UnixStream::pair().expect("downstream socketpair");
        let sndbuf: libc::c_int = 8192;
        let rc = unsafe {
            libc::setsockopt(
                bridge_end.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                &sndbuf as *const libc::c_int as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        assert_eq!(rc, 0, "setsockopt(SO_SNDBUF=8192) failed");

        let queued_before = BRIDGE_GLOBAL_QUEUED_BYTES.load(std::sync::atomic::Ordering::Relaxed);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let bridge = std::thread::spawn(move || {
            bridge_vsock_unix(vsock, bridge_end);
            let _ = done_tx.send(());
        });
        let (writer_done_tx, writer_done_rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            let chunk = [0x5a; 65536];
            for _ in 0..512 {
                // 32 MiB, twice the queue budget
                if let Err(e) = fw_writer.write_all(&chunk) {
                    let _ = writer_done_tx.send(Err(e));
                    return;
                }
            }
            let _ = writer_done_tx.send(Ok(()));
        });

        let write_result = writer_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("overflow did not unblock fake guest writer");
        assert!(
            write_result.is_err(),
            "overflow must cancel the guest stream"
        );
        writer.join().expect("fake guest writer panicked");
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("overflow did not cancel both bridge directions");
        bridge.join().expect("bridge thread panicked");
        drop(client_end);
        wait_for_bridge_queue_bytes(queued_before);
    }

    /// Regression test for half-close semantics on the unix→vsock direction.
    ///
    /// A docker CLI half-close (`CloseWrite` after stdin EOF on `exec -i` /
    /// hijacked streams) surfaces as read-EOF on the unix side of the bridge.
    /// That must shut down ONLY the vsock write direction (`SHUT_WR`): the
    /// guest may still produce output afterwards, and those bytes must reach
    /// the client. A `SHUT_RDWR` here kills the drain thread's read (the dup
    /// shares the same open file description) and loses everything the guest
    /// writes after stdin EOF.
    #[test]
    fn bridge_half_close_delivers_data_after_unix_closewrite() {
        use std::io::{Read, Write};
        use std::os::unix::io::IntoRawFd;
        use std::os::unix::net::UnixStream;

        // Fake vsock: guest_end plays the guest, vsock_end goes into the bridge.
        let (mut guest_end, vsock_end) = UnixStream::pair().expect("fake vsock socketpair");
        let vsock = unsafe { VzSocket::from_raw_fd(vsock_end.into_raw_fd()) };

        // Downstream pair: bridge_end goes into the bridge; client_end is the
        // docker-CLI-like client.
        let (bridge_end, mut client_end) = UnixStream::pair().expect("downstream socketpair");

        let (bridge_done_tx, bridge_done_rx) = std::sync::mpsc::channel();
        let bridge = std::thread::spawn(move || {
            bridge_vsock_unix(vsock, bridge_end);
            let _ = bridge_done_tx.send(());
        });

        // 1. Client sends its request.
        client_end
            .write_all(b"REQUEST")
            .expect("client request write failed");

        // 2. Guest reads exactly the request bytes.
        let mut req = [0u8; 7];
        guest_end
            .read_exact(&mut req)
            .expect("guest did not receive the request");
        assert_eq!(&req, b"REQUEST");

        // 3. Client half-closes (docker CLI CloseWrite / stdin EOF).
        client_end
            .shutdown(std::net::Shutdown::Write)
            .expect("client CloseWrite failed");

        // 4. Guest observes EOF on its read side — the half-close propagated
        //    as SHUT_WR on the vsock write direction.
        let mut sink = [0u8; 16];
        let n = guest_end
            .read(&mut sink)
            .expect("guest read failed while waiting for EOF");
        assert_eq!(n, 0, "expected EOF on guest read side after CloseWrite");

        // 5. Guest THEN produces output — this is the data a SHUT_RDWR
        //    teardown would lose (or reject with EPIPE).
        guest_end
            .write_all(b"RESPONSE")
            .expect("guest write after client CloseWrite failed");
        drop(guest_end); // EOF for the drain thread

        // 6. All post-half-close output must reach the client, then EOF.
        let mut got = Vec::new();
        client_end
            .read_to_end(&mut got)
            .expect("client read_to_end failed");
        assert_eq!(got, b"RESPONSE", "guest output after CloseWrite was lost");

        // 7. The bridge must tear down fully (cancel byte from the drained
        //    vsock→unix direction releases the parked unix→vsock thread).
        bridge_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("bridge did not tear down within 5s after guest EOF");
        bridge.join().expect("bridge thread panicked");
    }

    /// Reproducible slow-consumer pressure fixture. Set `SPECK_PRESSURE_MIB`
    /// to 2, 4, or 16 and `SPECK_PRESSURE_STREAMS` to 1, 10, or 100. Each
    /// socketpair guest writes the selected payload while its client does not
    /// read. The 100 × 4 MiB case offers 400 MiB and exercises global cancel.
    /// Run with `cargo test -p speck-vz --lib bridge_slow_consumer_pressure_measurement
    /// -- --ignored --nocapture --test-threads=1`.
    #[test]
    #[ignore = "run explicitly with SPECK_PRESSURE_MIB and SPECK_PRESSURE_STREAMS; up to 256 MiB queue budget"]
    fn bridge_slow_consumer_pressure_measurement() {
        use std::io::Write;
        use std::os::unix::io::IntoRawFd;
        use std::os::unix::net::UnixStream;
        fn snapshot() -> (usize, usize, usize) {
            let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
            assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) }, 0);
            let mut task_info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
            let task_info_bytes = unsafe {
                libc::proc_pidinfo(
                    std::process::id() as libc::c_int,
                    libc::PROC_PIDTASKINFO,
                    0,
                    &mut task_info as *mut _ as *mut libc::c_void,
                    std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int,
                )
            };
            let thread_count =
                if task_info_bytes as usize >= std::mem::size_of::<libc::proc_taskinfo>() {
                    task_info.pti_threadnum.max(0) as usize
                } else {
                    0
                };
            let fd_count = std::fs::read_dir("/dev/fd").unwrap().count();
            (usage.ru_maxrss as usize, thread_count, fd_count)
        }

        let mib = std::env::var("SPECK_PRESSURE_MIB")
            .unwrap_or_else(|_| "4".into())
            .parse::<usize>()
            .expect("SPECK_PRESSURE_MIB must be 2, 4, or 16");
        let streams = std::env::var("SPECK_PRESSURE_STREAMS")
            .unwrap_or_else(|_| "1".into())
            .parse::<usize>()
            .expect("SPECK_PRESSURE_STREAMS must be 1, 10, or 100");
        assert!(
            matches!(mib, 2 | 4 | 16),
            "SPECK_PRESSURE_MIB must be 2, 4, or 16"
        );
        assert!(
            matches!(streams, 1 | 10 | 100),
            "SPECK_PRESSURE_STREAMS must be 1, 10, or 100"
        );
        assert!(
            mib != 16 || streams <= 10,
            "16 MiB × 100 streams would allocate 1.6 GiB"
        );
        let per_stream = mib * 1024 * 1024;
        let baseline = snapshot();
        let queued_before = BRIDGE_GLOBAL_QUEUED_BYTES.load(std::sync::atomic::Ordering::Relaxed);
        let mut bridges = Vec::with_capacity(streams);
        let mut clients = Vec::with_capacity(streams);
        let mut accepted_streams = 0;
        for _ in 0..streams {
            let (mut fw_writer, vsock_end) = UnixStream::pair().unwrap();
            let vsock = unsafe { VzSocket::from_raw_fd(vsock_end.into_raw_fd()) };
            let (bridge_end, client_end) = UnixStream::pair().unwrap();
            let bridge = std::thread::spawn(move || bridge_vsock_unix(vsock, bridge_end));
            if fw_writer.write_all(&vec![0x5a; per_stream]).is_ok() {
                accepted_streams += 1;
            }
            drop(fw_writer);
            bridges.push(bridge);
            clients.push(client_end);
        }
        std::thread::sleep(Duration::from_millis(100));
        let (rss, threads, fds) = snapshot();
        println!(
            "PRESSURE guest streams={streams} mib_per_stream={mib} attempted_payload={} accepted_streams={accepted_streams} maxrss_bytes={} maxrss_delta_bytes={} threads={} thread_delta={} fds={} fd_delta={}",
            streams * per_stream,
            rss,
            rss.saturating_sub(baseline.0),
            threads,
            threads.saturating_sub(baseline.1),
            fds,
            fds.saturating_sub(baseline.2)
        );
        let cancelled_streams = streams - accepted_streams;
        let total_payload = streams * per_stream;
        assert_eq!(
            cancelled_streams > 0,
            total_payload > BRIDGE_GLOBAL_QUEUE_BYTES,
            "global queue budget cancellation did not match the offered payload"
        );
        drop(clients); // force downstream EPIPE and cancel each bridge
        for bridge in bridges {
            bridge.join().unwrap();
        }
        wait_for_bridge_queue_bytes(queued_before);
        let (_, _, fds_after) = snapshot();
        assert!(
            fds_after <= baseline.2 + 1,
            "bridge descriptors leaked: baseline={}, after={fds_after}",
            baseline.2
        );
        println!(
            "PRESSURE guest recovery streams={streams} fds_after={fds_after} fds_baseline={}",
            baseline.2
        );
    }

    #[test]
    fn unix_vsock_proxy_retries_transient_connect_failure() {
        use std::io::{Read, Write};
        use std::os::unix::io::IntoRawFd;
        use std::os::unix::net::UnixStream;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let attempts = std::sync::Arc::new(AtomicUsize::new(0));
        let attempts_in_connector = std::sync::Arc::clone(&attempts);
        let (guest_tx, guest_rx) = std::sync::mpsc::channel();
        let connector = move || {
            let n = attempts_in_connector.fetch_add(1, Ordering::SeqCst);
            if n < 2 {
                return Err(Error::VsockConnect(
                    "transient refusal (guest backlog-1 listener busy)".into(),
                ));
            }
            let (guest_end, vsock_end) = UnixStream::pair().expect("fake vsock socketpair");
            guest_tx.send(guest_end).expect("test receiver gone");
            Ok(unsafe { VzSocket::from_raw_fd(vsock_end.into_raw_fd()) })
        };

        let sock_path = std::env::temp_dir().join(format!(
            "speck-test-{}-unix_vsock_proxy_retries.sock",
            std::process::id(),
        ));
        unix_vsock_proxy(connector, sock_path.clone(), "test").expect("proxy bind failed");

        let mut client = UnixStream::connect(&sock_path).expect("client connect failed");
        client.write_all(b"PING").expect("client write failed");

        let mut guest_end = guest_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("connector was not retried to success; the accepted client was dropped");
        guest_end
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set_read_timeout failed");
        let mut buf = [0u8; 4];
        guest_end
            .read_exact(&mut buf)
            .expect("fake guest did not receive the client's bytes");
        assert_eq!(&buf, b"PING");
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            3,
            "expected exactly 3 attempts"
        );

        let _ = std::fs::remove_file(&sock_path);
    }

    #[test]
    fn ten_start_stop_cycles() {
        if std::env::var("SPECK_STRESS_TEST").is_err() {
            eprintln!(
                "Skipping: set SPECK_STRESS_TEST=1 to run \
                 (requires virtualization entitlement)"
            );
            return;
        }

        let kernel_path = std::env::var("SPECK_HOME")
            .map(|h| format!("{h}/kernel/vmlinux"))
            .unwrap_or_else(|_| {
                format!(
                    "{}/.local/share/speck/kernel/vmlinux",
                    std::env::var("HOME").unwrap_or_else(|_| "/tmp".into())
                )
            });
        let config = GuestConfig {
            kernel_path: kernel_path.into(),
            cmdline: "console=hvc0 quiet panic=-1".into(),
            stop_timeout: Duration::from_secs(10),
            ..Default::default()
        };

        for i in 0..10 {
            let guest = Guest::new(config.clone());
            let start = std::time::Instant::now();

            let state = guest
                .start()
                .unwrap_or_else(|e| panic!("Cycle {i}: start should succeed: {e}"));

            assert_eq!(
                state,
                VmState::Running,
                "Cycle {i}: state should be Running"
            );
            let boot_time = start.elapsed();
            println!("Cycle {i}: booted in {boot_time:?}");

            std::thread::sleep(std::time::Duration::from_millis(100));

            guest
                .stop()
                .unwrap_or_else(|e| panic!("Cycle {i}: stop should succeed: {e}"));

            let stop_time = start.elapsed() - boot_time;
            println!("Cycle {i}: stopped in ~{stop_time:?}");
        }
    }
}
