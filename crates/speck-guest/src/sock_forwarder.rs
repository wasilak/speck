//! Guest-side vsock→Unix socket bidirectional byte forwarder.
//!
//! Listens on a vsock port and proxies raw bytes bidirectionally between
//! the vsock connection and a Unix domain socket path. Used by vminitd
//! to expose containerd and buildkitd gRPC sockets to the host over vsock.
//!
//! # Safety
//!
//! This module calls libc functions (socket, bind, listen, accept, dup,
//! connect, read, write, close) directly with raw file descriptors.
//! All operations are safe under normal operation; invalid fds return IO
//! errors via `io::Error::last_os_error()`.

#![cfg(target_os = "linux")]

use std::io;

const VSOCK_BURST_BYTES: usize = 64 * 1024;
const VSOCK_BURST_PAUSE: std::time::Duration = std::time::Duration::from_micros(250);
const VSOCK_FIN_PAUSE: std::time::Duration = std::time::Duration::from_millis(1);

/// Listen on `vsock_port` and proxy each accepted connection to the Unix
/// domain socket at `unix_path`. Runs indefinitely, handling reconnects.
///
/// For each accepted vsock connection:
/// 1. Connects to `unix_path` (AF_UNIX SOCK_STREAM).
/// 2. Spawns two threads — one copying vsock→unix, the other unix→vsock.
/// 3. Re-accepts the next vsock connection.
///
/// If `unix_connect` fails (e.g., the socket doesn't exist yet), the vsock
/// connection is closed and the loop continues.
pub fn serve(vsock_port: u32, unix_path: &'static str) -> io::Result<()> {
    // --- Create vsock listener ---
    let listen_fd = unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM, 0) };
    if listen_fd < 0 {
        return Err(io::Error::last_os_error());
    }

    let addr = libc::sockaddr_vm {
        svm_family: libc::AF_VSOCK as u16,
        svm_reserved1: 0,
        svm_port: vsock_port,
        svm_cid: libc::VMADDR_CID_ANY,
        svm_zero: [0u8; 4],
    };

    let addr_ptr = &addr as *const libc::sockaddr_vm as *const libc::sockaddr;
    let addr_len = std::mem::size_of::<libc::sockaddr_vm>() as u32;

    let ret = unsafe { libc::bind(listen_fd, addr_ptr, addr_len) };
    if ret < 0 {
        unsafe {
            libc::close(listen_fd);
        }
        return Err(io::Error::last_os_error());
    }

    let ret = unsafe { libc::listen(listen_fd, 1) };
    if ret < 0 {
        unsafe {
            libc::close(listen_fd);
        }
        return Err(io::Error::last_os_error());
    }

    // --- Accept loop ---
    loop {
        let vsock_fd =
            unsafe { libc::accept(listen_fd, std::ptr::null_mut(), std::ptr::null_mut()) };
        if vsock_fd < 0 {
            let err = io::Error::last_os_error();
            eprintln!("sock_forwarder: accept failed: {err}");
            continue;
        }

        let mut last_connect_error = None;
        let unix_fd = {
            let mut connected = None;
            for _ in 0..150 {
                match unix_connect(unix_path) {
                    Ok(fd) => {
                        connected = Some(fd);
                        break;
                    }
                    Err(e) => {
                        last_connect_error = Some(e);
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                }
            }

            match connected {
                Some(fd) => fd,
                None => {
                    if let Some(e) = last_connect_error {
                        eprintln!("sock_forwarder: unix_connect({unix_path}) failed: {e}");
                    }
                    unsafe {
                        libc::close(vsock_fd);
                    }
                    continue;
                }
            }
        };

        // Dup both fds so each thread owns an independent pair.
        let vsock_a = unsafe { libc::dup(vsock_fd) };
        let unix_a = unsafe { libc::dup(unix_fd) };
        let vsock_b = unsafe { libc::dup(vsock_fd) };
        let unix_b = unsafe { libc::dup(unix_fd) };

        // Close originals — threads have their copies.
        unsafe {
            libc::close(vsock_fd);
        }
        unsafe {
            libc::close(unix_fd);
        }

        // Thread A: vsock → unix
        std::thread::spawn(move || {
            if let Err(err) = proxy_copy(vsock_a, unix_a, false) {
                eprintln!("sock_forwarder: vsock to unix copy failed: {err}");
            }
            // Half-close: signal dockerd that no more data is coming from the host.
            unsafe { libc::shutdown(unix_a, libc::SHUT_WR) };
            unsafe { libc::close(vsock_a) };
            unsafe { libc::close(unix_a) };
        });

        // Thread B: unix → vsock
        std::thread::spawn(move || {
            // A Linux virtio-vsock write can complete while its transmit queue
            // still contains bytes. Virtualization.framework can discard that
            // tail if FIN arrives first. Wait for the queue before half-closing.
            let shutdown =
                match proxy_copy(unix_b, vsock_b, true).and_then(|()| wait_vsock_outq(vsock_b)) {
                    Ok(()) => libc::SHUT_WR,
                    Err(err) => {
                        eprintln!("sock_forwarder: unix to vsock copy or drain failed: {err}");
                        libc::SHUT_RDWR
                    }
                };
            // Half-close: send FIN to host so host v→u thread unblocks and sees EOF.
            // shutdown() on a dup'd fd still affects the underlying socket on Linux.
            unsafe { libc::shutdown(vsock_b, shutdown) };
            unsafe { libc::close(unix_b) };
            unsafe { libc::close(vsock_b) };
        });
    }
}

/// Wait for Linux virtio-vsock's outstanding transmit bytes before sending FIN.
fn wait_vsock_outq(fd: libc::c_int) -> io::Result<()> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let mut pending: libc::c_int = 0;
        if unsafe { libc::ioctl(fd, libc::TIOCOUTQ, &mut pending) } < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if matches!(err.raw_os_error(), Some(libc::ENOTTY | libc::EOPNOTSUPP)) {
                static WARNED: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    eprintln!("sock_forwarder: kernel does not expose the vsock transmit queue");
                }
                return Ok(());
            }
            return Err(err);
        }
        if pending == 0 {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "vsock transmit queue did not drain",
            ));
        }
        std::thread::sleep(std::time::Duration::from_micros(100));
    }
}

/// Copy bytes from `read_fd` to `write_fd` until EOF or error.
fn proxy_copy(
    read_fd: libc::c_int,
    write_fd: libc::c_int,
    writes_to_vsock: bool,
) -> io::Result<()> {
    let mut buf = [0u8; 16384];
    let mut burst = 0usize;
    let mut paced = false;
    loop {
        let n = unsafe { libc::read(read_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n == 0 {
            if paced {
                std::thread::sleep(VSOCK_FIN_PAUSE);
            }
            return Ok(());
        }
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        let mut written = 0usize;
        while written < n as usize {
            let w = unsafe {
                libc::write(
                    write_fd,
                    buf.as_ptr().add(written) as *const libc::c_void,
                    n as usize - written,
                )
            };
            if w == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "socket write returned zero",
                ));
            }
            if w < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            written += w as usize;
            if writes_to_vsock {
                // shortcut: the VZ pump can lose burst data even after the
                // guest queue drains. Measured on M3 Pro with 1–32 MiB exec
                // streams; replace when VZ reliably honors transmit credits.
                burst += w as usize;
                if burst >= VSOCK_BURST_BYTES {
                    std::thread::sleep(VSOCK_BURST_PAUSE);
                    burst = 0;
                    paced = true;
                }
            }
        }
    }
}

/// Connect to a Unix domain socket at `path`.
///
/// Returns a SOCK_STREAM fd on success, or an IO error on failure.
fn unix_connect(path: &str) -> io::Result<libc::c_int> {
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }

    let path_bytes = path.as_bytes();
    if path_bytes.len() >= 108 {
        unsafe {
            libc::close(fd);
        }
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unix socket path too long",
        ));
    }

    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as u16;

    // Copy path bytes into sun_path.
    for (i, &b) in path_bytes.iter().enumerate() {
        addr.sun_path[i] = b as _;
    }

    let addr_ptr = &addr as *const libc::sockaddr_un as *const libc::sockaddr;
    let addr_len = std::mem::size_of::<libc::sockaddr_un>() as u32;

    let ret = unsafe { libc::connect(fd, addr_ptr, addr_len) };
    if ret < 0 {
        unsafe {
            libc::close(fd);
        }
        return Err(io::Error::last_os_error());
    }

    Ok(fd)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    #[test]
    fn transmit_queue_drains_before_half_close() {
        let (mut writer, mut reader) = UnixStream::pair().unwrap();
        let payload = vec![b'x'; 16 * 1024];
        writer.write_all(&payload).unwrap();
        let mut pending = 0;
        assert_eq!(
            unsafe { libc::ioctl(writer.as_raw_fd(), libc::TIOCOUTQ, &mut pending) },
            0
        );
        assert!(pending > 0);
        let receive = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(10));
            let mut data = Vec::new();
            reader.read_to_end(&mut data).unwrap();
            data
        });
        wait_vsock_outq(writer.as_raw_fd()).unwrap();
        writer.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(receive.join().unwrap(), payload);
    }
}
