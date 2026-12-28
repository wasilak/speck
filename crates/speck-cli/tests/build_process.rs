use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn build(status: u16, records: &[&str]) -> (std::process::Output, Vec<u8>, String) {
    let home =
        Fixture(std::env::temp_dir().join(format!("spk-build-{}-{status}", std::process::id())));
    std::fs::create_dir_all(home.0.join("ctx")).unwrap();
    std::fs::write(home.0.join("ctx/Dockerfile"), "FROM scratch\n").unwrap();
    std::fs::write(home.0.join("ctx/.dockerignore"), "**/secret[0-9].txt\n").unwrap();
    std::fs::write(home.0.join("ctx/secret1.txt"), "DUMMY_SECRET_NEVER_UPLOAD").unwrap();
    let listener = UnixListener::bind(home.0.join("speck.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let records = records
        .iter()
        .map(|record| record.to_string())
        .collect::<Vec<_>>();
    let handle = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let (mut stream, _) = loop {
            match listener.accept() {
                Ok(connection) => break connection,
                Err(err)
                    if err.kind() == std::io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(err) => panic!("build fixture accept: {err}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut reader = BufReader::new(&stream);
        let mut request = String::new();
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            request.push_str(&line);
            if line == "\r\n" {
                break;
            }
        }
        assert!(
            request
                .to_ascii_lowercase()
                .contains("transfer-encoding: chunked")
        );
        let mut tar = Vec::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let size = usize::from_str_radix(line.trim(), 16).unwrap();
            if size == 0 {
                break;
            }
            let start = tar.len();
            tar.resize(start + size, 0);
            reader.read_exact(&mut tar[start..]).unwrap();
            let mut ending = [0; 2];
            reader.read_exact(&mut ending).unwrap();
            assert_eq!(ending, *b"\r\n");
        }
        write!(
            stream,
            "HTTP/1.1 {status} Result\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        for record in records {
            write!(stream, "{:x}\r\n{record}\r\n", record.len()).unwrap();
            stream.flush().unwrap();
        }
        stream.write_all(b"0\r\n\r\n").unwrap();
        (tar, request)
    });
    let output = Command::new(env!("CARGO_BIN_EXE_spk"))
        .env("SPECK_HOME", &home.0)
        .env_remove("SPECK_PROFILE")
        .args(["build", "-t", "speck-fixture:tag"])
        .arg(home.0.join("ctx"))
        .output()
        .unwrap();
    let (tar, request) = handle.join().unwrap();
    (output, tar, request)
}

#[test]
fn build_process_streams_context_and_reports_failures() {
    let (ok, tar, request) = build(
        200,
        &[
            "{\"stream\":\"step ",
            "one\\n\"}\n",
            "{\"aux\":{\"ID\":\"sha256:abc\"}}\n",
        ],
    );
    assert!(ok.status.success(), "{ok:?}");
    assert!(String::from_utf8_lossy(&ok.stderr).contains("step one"));
    assert!(request.contains("t=speck-fixture:tag"));
    assert!(
        request
            .to_ascii_lowercase()
            .contains("content-type: application/x-tar")
    );
    assert!(
        !tar.windows(b"DUMMY_SECRET_NEVER_UPLOAD".len())
            .any(|bytes| bytes == b"DUMMY_SECRET_NEVER_UPLOAD")
    );
    let (failed, _, _) = build(
        200,
        &["{\"errorDetail\":{\"message\":\"fixture failed\"}}\n"],
    );
    assert!(!failed.status.success(), "{failed:?}");
    assert!(String::from_utf8_lossy(&failed.stderr).contains("fixture failed"));
    let (failed, _, _) = build(500, &["daemon failure"]);
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("daemon failure"));
    let (failed, _, _) = build(200, &["{\"stream\":"]);
    assert!(!failed.status.success());
    let (failed, _, _) = build(200, &["{\"stream\":\"only progress\\n\"}\n"]);
    assert!(!failed.status.success());
}
