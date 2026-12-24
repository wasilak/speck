use std::io::{IsTerminal, Write};
use std::path::Path;

use indicatif::ProgressBar;
use serde_json::json;

use anstream::println;

use crate::RunArgs;
use crate::docker_client::DockerClient;

pub async fn run_run(args: RunArgs, speck_home: &Path) -> anyhow::Result<i32> {
    let sock_path = speck_home.join("speck.sock");
    let client = DockerClient::new(&sock_path);

    let image = &args.image;
    let spinner = ProgressBar::new_spinner();
    spinner.set_message(format!("Pulling {image}..."));
    spinner.enable_steady_tick(std::time::Duration::from_millis(100));

    pull_image(&client, image).await?;
    spinner.finish_and_clear();

    let mut env: Vec<String> = args.env.clone();
    env.push("SPECK_CONTAINER=true".to_string());

    let mut exposed_ports = serde_json::Map::new();
    let mut port_bindings = serde_json::Map::new();
    for port_spec in &args.port {
        if let Some((host, container)) = port_spec.split_once(':') {
            let proto = "tcp";
            let cport: u16 = container.parse()?;
            exposed_ports.insert(format!("{cport}/{proto}"), serde_json::Map::new().into());
            port_bindings.insert(
                format!("{cport}/{proto}"),
                json!([{"HostIp": "0.0.0.0", "HostPort": host}]),
            );
        }
    }

    let mut binds: Vec<String> = Vec::new();
    for vol in &args.volume {
        if let Some((host_path, container_path)) = vol.split_once(':') {
            if std::fs::metadata(host_path).is_err() {
                anyhow::bail!("volume host path does not exist: {host_path}");
            }
            if host_path.contains("..") {
                anyhow::bail!("volume host path must not contain '..': {host_path}");
            }
            binds.push(format!("{host_path}:{container_path}"));
        }
    }

    let create_body = json!({
        "Image": image,
        "Cmd": args.cmd,
        "Env": env,
        "ExposedPorts": exposed_ports,
        "OpenStdin": args.interactive,
        "StdinOnce": args.interactive,
        "Tty": args.tty,
        "HostConfig": {
            "Binds": binds,
            "PortBindings": port_bindings,
        }
    });

    let create_resp = client.post_json("/containers/create", &create_body).await?;
    let container_id = create_resp["Id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing container ID in create response"))?
        .to_string();

    if args.detach {
        client
            .post_empty(&format!("/containers/{container_id}/start"))
            .await?;
        let short = &container_id[..container_id.len().min(12)];
        println!("{short}");
        return Ok(0);
    }

    // Establish the stream before start so commands that exit immediately cannot
    // write output before the attach request is accepted.
    let mut attach = format!(
        "/containers/{container_id}/attach?stream=1&stdout=1&stderr=1&stdin={}",
        u8::from(args.interactive)
    );
    if args.interactive {
        attach.push_str("&detachKeys=ctrl-p%2Cctrl-q");
    }
    let raw_mode_enabled = args.tty && args.interactive && std::io::stdin().is_terminal();
    let _raw_mode = if raw_mode_enabled {
        Some(RawModeGuard::enable()?)
    } else {
        None
    };
    let attach_body = json!({
        "stdin": args.interactive,
        "stdout": true,
        "stderr": true,
        "stream": true,
    });
    let stream = client.post_upgrade(&attach, &attach_body).await?;

    client
        .post_empty(&format!("/containers/{container_id}/start"))
        .await?;

    let interrupt = (!raw_mode_enabled).then_some((&client, container_id.as_str()));
    stream_upgraded(stream, args.tty, args.interactive, interrupt).await?;

    let wait = client
        .post_empty(&format!(
            "/containers/{container_id}/wait?condition=not-running"
        ))
        .await?;
    let status = wait["StatusCode"]
        .as_i64()
        .ok_or_else(|| anyhow::anyhow!("Docker wait response is missing StatusCode"))?;
    Ok(i32::try_from(status)?)
}

async fn pull_image(client: &DockerClient, image: &str) -> anyhow::Result<()> {
    let path = format!("/images/create?fromImage={image}");
    let response = client.post_empty_response(&path).await?;
    let status = response.status();
    if !status.is_success() {
        let body = http_body_util::BodyExt::collect(response.into_body())
            .await?
            .to_bytes();
        anyhow::bail!(
            "Docker image pull failed with HTTP {status}: {}",
            String::from_utf8_lossy(&body).trim()
        );
    }

    let mut decoder = super::build::DockerJsonProgressDecoder::default();
    let mut body = response.into_body();
    let mut saw_data = false;
    while let Some(frame) = http_body_util::BodyExt::frame(&mut body).await {
        let frame = frame?;
        if let Ok(data) = frame.into_data() {
            saw_data |= !data.is_empty();
            decoder.push(&data, |_| {})?;
        }
    }
    if saw_data {
        decoder.finish()?;
    }
    Ok(())
}

pub(super) async fn stream_upgraded(
    stream: hyper_util::rt::TokioIo<hyper::upgrade::Upgraded>,
    tty: bool,
    attach_stdin: bool,
    interrupt: Option<(&DockerClient, &str)>,
) -> anyhow::Result<()> {
    use tokio::io::AsyncReadExt;

    let (mut reader, mut writer) = tokio::io::split(stream);
    let stdin_task = if attach_stdin {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<hyper::body::Bytes>(2);
        std::thread::spawn(move || {
            let mut stdin = std::io::stdin();
            let mut buffer = vec![0_u8; 16 * 1024];
            loop {
                let count = match std::io::Read::read(&mut stdin, &mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => count,
                };
                if tx
                    .blocking_send(hyper::body::Bytes::copy_from_slice(&buffer[..count]))
                    .is_err()
                {
                    break;
                }
            }
        });
        Some(tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            while let Some(bytes) = rx.recv().await {
                writer.write_all(&bytes).await?;
            }
            let _ = writer.shutdown().await;
            Ok::<(), std::io::Error>(())
        }))
    } else {
        // Match Docker's CloseWrite behavior when stdin is not attached.
        // Dropping a Tokio split write half alone does not send EOF.
        use tokio::io::AsyncWriteExt;
        writer.shutdown().await?;
        drop(writer);
        None
    };

    let stdout = std::io::stdout();
    let stderr = std::io::stderr();
    let mut stdout = stdout.lock();
    let mut stderr = stderr.lock();
    let mut decoder = DockerStreamDecoder::default();
    let mut buffer = vec![0_u8; 64 * 1024];
    let mut interrupt_enabled = interrupt.is_some();
    loop {
        let count = if interrupt_enabled {
            tokio::select! {
                result = reader.read(&mut buffer) => result?,
                signal = tokio::signal::ctrl_c() => {
                    signal?;
                    if let Some((client, container_id)) = interrupt {
                        client.post_empty(&format!("/containers/{container_id}/kill?signal=SIGINT")).await?;
                    }
                    interrupt_enabled = false;
                    continue;
                }
            }
        } else {
            reader.read(&mut buffer).await?
        };
        if count == 0 {
            break;
        }
        if tty {
            stdout.write_all(&buffer[..count])?;
        } else {
            decoder.push(&buffer[..count], |stream, bytes| match stream {
                1 => stdout.write_all(bytes).map_err(anyhow::Error::from),
                2 => stderr.write_all(bytes).map_err(anyhow::Error::from),
                _ => anyhow::bail!("invalid Docker stream channel {stream}"),
            })?;
        }
    }
    if !tty {
        decoder.finish()?;
    }
    stdout.flush()?;
    stderr.flush()?;
    if let Some(task) = stdin_task {
        if !task.is_finished() {
            task.abort();
        }
        if let Ok(result) = task.await {
            result?;
        }
    }
    Ok(())
}

pub(super) struct RawModeGuard;

impl RawModeGuard {
    pub(super) fn enable() -> anyhow::Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

#[derive(Default)]
struct DockerStreamDecoder {
    header: [u8; 8],
    header_len: usize,
    stream: u8,
    remaining: usize,
}

impl DockerStreamDecoder {
    fn push(
        &mut self,
        mut data: &[u8],
        mut output: impl FnMut(u8, &[u8]) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        while !data.is_empty() {
            if self.remaining == 0 {
                let count = (8 - self.header_len).min(data.len());
                self.header[self.header_len..self.header_len + count]
                    .copy_from_slice(&data[..count]);
                self.header_len += count;
                data = &data[count..];
                if self.header_len < 8 {
                    continue;
                }
                anyhow::ensure!(
                    self.header[1..4] == [0, 0, 0],
                    "invalid Docker stream header"
                );
                self.stream = self.header[0];
                anyhow::ensure!(
                    self.stream == 1 || self.stream == 2,
                    "invalid Docker stream channel"
                );
                self.remaining = u32::from_be_bytes(self.header[4..8].try_into()?) as usize;
                self.header_len = 0;
                continue;
            }
            let count = self.remaining.min(data.len());
            output(self.stream, &data[..count])?;
            self.remaining -= count;
            data = &data[count..];
        }
        Ok(())
    }

    fn finish(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.header_len == 0 && self.remaining == 0,
            "truncated Docker stream"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::DockerStreamDecoder;

    #[test]
    fn demultiplexes_split_frames_and_keeps_streams_separate() {
        let mut decoder = DockerStreamDecoder::default();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let bytes = [
            1, 0, 0, 0, 0, 0, 0, 3, b'o', b'u', b't', 2, 0, 0, 0, 0, 0, 0, 3, b'e', b'r', b'r',
        ];
        for chunk in bytes.chunks(2) {
            decoder
                .push(chunk, |stream, bytes| {
                    match stream {
                        1 => stdout.extend_from_slice(bytes),
                        2 => stderr.extend_from_slice(bytes),
                        _ => unreachable!(),
                    }
                    Ok(())
                })
                .unwrap();
        }
        decoder.finish().unwrap();
        assert_eq!(stdout, b"out");
        assert_eq!(stderr, b"err");
    }

    #[test]
    fn reports_truncated_frames() {
        let mut decoder = DockerStreamDecoder::default();
        decoder.push(&[1, 0], |_, _| Ok(())).unwrap();
        assert!(decoder.finish().is_err());
    }
}
