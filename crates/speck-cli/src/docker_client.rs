use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};

use http_body_util::BodyExt;
use http_body_util::Full;
use hyper::body::Body;
use hyper::body::Bytes;
use hyper::body::Incoming;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::UnixStream;
use tower::Service;

#[derive(Clone)]
struct UnixConnector {
    sock_path: PathBuf,
}

impl UnixConnector {
    fn new(sock_path: PathBuf) -> Self {
        Self { sock_path }
    }
}

impl Service<hyper::Uri> for UnixConnector {
    type Response = TokioIo<UnixStream>;
    type Error = std::io::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _req: hyper::Uri) -> Self::Future {
        let sock_path = self.sock_path.clone();
        Box::pin(async move {
            let stream = UnixStream::connect(sock_path).await?;
            Ok(TokioIo::new(stream))
        })
    }
}

pub struct DockerClient {
    sock_path: PathBuf,
}

impl DockerClient {
    pub fn new(sock_path: impl AsRef<Path>) -> Self {
        Self {
            sock_path: sock_path.as_ref().to_owned(),
        }
    }

    fn http_client<B>(&self) -> Client<UnixConnector, B>
    where
        B: Body<Data = Bytes> + Send + Unpin + 'static,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        Client::builder(TokioExecutor::new()).build(UnixConnector::new(self.sock_path.clone()))
    }

    async fn request<B>(&self, req: hyper::Request<B>) -> anyhow::Result<hyper::Response<Incoming>>
    where
        B: Body<Data = Bytes> + Send + Unpin + 'static,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        Ok(self.http_client().request(req).await?)
    }

    pub async fn get(&self, path: &str) -> anyhow::Result<serde_json::Value> {
        let uri: hyper::Uri = format!("http://localhost{path}").parse()?;
        let req = hyper::Request::builder()
            .method("GET")
            .uri(&uri)
            .body(Full::new(Bytes::new()))?;
        let resp = self.request(req).await?;
        let body = read_body(resp.into_body()).await?;
        Ok(serde_json::from_slice(&body)?)
    }

    /// Same as `get()` but returns the raw response bytes without JSON deserialization.
    ///
    /// Used for endpoints that return binary-framed data such as Docker's multiplexed
    /// log stream (`GET /containers/{id}/logs`), where the body is not valid JSON.
    pub async fn get_raw(&self, path: &str) -> anyhow::Result<Vec<u8>> {
        let uri: hyper::Uri = format!("http://localhost{path}").parse()?;
        let req = hyper::Request::builder()
            .method("GET")
            .uri(&uri)
            .body(Full::new(Bytes::new()))?;
        let resp = self.request(req).await?;
        read_body(resp.into_body()).await
    }

    pub async fn get_stream(&self, path: &str) -> anyhow::Result<hyper::Response<Incoming>> {
        let uri: hyper::Uri = format!("http://localhost{path}").parse()?;
        let req = hyper::Request::builder()
            .method("GET")
            .uri(&uri)
            .body(Full::new(Bytes::new()))?;
        self.request(req).await
    }

    pub async fn post<T: Into<hyper::body::Bytes>>(
        &self,
        path: &str,
        body: T,
        content_type: &str,
    ) -> anyhow::Result<serde_json::Value> {
        let uri: hyper::Uri = format!("http://localhost{path}").parse()?;
        let req = hyper::Request::builder()
            .method("POST")
            .uri(&uri)
            .header("Content-Type", content_type)
            .body(Full::new(body.into()))?;
        let resp = self.request(req).await?;
        let status = resp.status();
        let body = read_body(resp.into_body()).await?;
        anyhow::ensure!(
            status.is_success(),
            "Docker API returned HTTP {status}: {}",
            String::from_utf8_lossy(&body).trim()
        );
        if body.is_empty() {
            return Ok(serde_json::Value::Null);
        }
        Ok(serde_json::from_slice(&body)?)
    }

    pub async fn post_json(
        &self,
        path: &str,
        value: &serde_json::Value,
    ) -> anyhow::Result<serde_json::Value> {
        let bytes = serde_json::to_vec(value)?;
        self.post(path, bytes, "application/json").await
    }

    /// POST an empty body and return the response without assuming it contains JSON.
    pub async fn post_empty_response(
        &self,
        path: &str,
    ) -> anyhow::Result<hyper::Response<Incoming>> {
        let uri: hyper::Uri = format!("http://localhost{path}").parse()?;
        let req = hyper::Request::builder()
            .method("POST")
            .uri(&uri)
            .body(Full::new(Bytes::new()))?;
        self.request(req).await
    }

    /// Open a Docker attach/exec stream using the Engine's HTTP/1 upgrade protocol.
    pub async fn post_upgrade(
        &self,
        path: &str,
        value: &serde_json::Value,
    ) -> anyhow::Result<hyper_util::rt::TokioIo<hyper::upgrade::Upgraded>> {
        let uri: hyper::Uri = format!("http://localhost{path}").parse()?;
        let req = hyper::Request::builder()
            .method("POST")
            .uri(&uri)
            .header(hyper::header::CONNECTION, "Upgrade")
            .header(hyper::header::UPGRADE, "tcp")
            .header("Content-Type", "application/json")
            .body(Full::new(Bytes::from(serde_json::to_vec(value)?)))?;
        let response = self.request(req).await?;
        let status = response.status();
        if status != hyper::StatusCode::SWITCHING_PROTOCOLS {
            let body = read_body(response.into_body()).await?;
            anyhow::bail!(
                "Docker stream upgrade failed with HTTP {status}: {}",
                String::from_utf8_lossy(&body).trim()
            );
        }
        Ok(hyper_util::rt::TokioIo::new(
            hyper::upgrade::on(response).await?,
        ))
    }

    pub async fn post_empty(&self, path: &str) -> anyhow::Result<serde_json::Value> {
        let uri: hyper::Uri = format!("http://localhost{path}").parse()?;
        let req = hyper::Request::builder()
            .method("POST")
            .uri(&uri)
            .body(Full::new(Bytes::new()))?;
        let resp = self.request(req).await?;
        let status = resp.status();
        let body = read_body(resp.into_body()).await?;
        anyhow::ensure!(
            status.is_success(),
            "Docker API returned HTTP {status}: {}",
            String::from_utf8_lossy(&body).trim()
        );
        if body.is_empty() {
            return Ok(serde_json::Value::Null);
        }
        Ok(serde_json::from_slice(&body)?)
    }

    /// Returns `true` if `GET /_ping` on this socket responds with HTTP 200.
    /// Does not attempt JSON parsing — the Docker `/_ping` body is plain text `"OK"`.
    pub async fn ping(&self) -> bool {
        let Ok(uri) = "http://localhost/_ping".parse::<hyper::Uri>() else {
            return false;
        };
        let Ok(req) = hyper::Request::builder()
            .method("GET")
            .uri(&uri)
            .body(Full::new(Bytes::new()))
        else {
            return false;
        };
        match self.request(req).await {
            Ok(resp) => resp.status() == hyper::StatusCode::OK,
            Err(_) => false,
        }
    }

    pub async fn delete(&self, path: &str) -> anyhow::Result<serde_json::Value> {
        let uri: hyper::Uri = format!("http://localhost{path}").parse()?;
        let req = hyper::Request::builder()
            .method("DELETE")
            .uri(&uri)
            .body(Full::new(Bytes::new()))?;
        let resp = self.request(req).await?;
        let body = read_body(resp.into_body()).await?;
        Ok(serde_json::from_slice(&body)?)
    }

    pub async fn post_body_stream_response<B>(
        &self,
        path: &str,
        body: B,
    ) -> anyhow::Result<hyper::Response<Incoming>>
    where
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let uri: hyper::Uri = format!("http://localhost{path}").parse()?;
        let req = hyper::Request::builder()
            .method("POST")
            .uri(&uri)
            .header("Content-Type", "application/x-tar")
            .body(Box::pin(body))?;
        self.request(req).await
    }
}

async fn read_body(body: Incoming) -> anyhow::Result<Vec<u8>> {
    let collected = body.collect().await?;
    Ok(collected.to_bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const SOURCE: &str = include_str!("docker_client.rs");

    #[test]
    fn docker_client_uses_unix_socket_connector_without_tcp_fallback() {
        assert!(
            SOURCE.contains("tokio::net::UnixStream"),
            "DockerClient must dial the configured Unix socket with tokio::net::UnixStream"
        );
        assert!(
            SOURCE.contains("UnixConnector"),
            "DockerClient must define an in-repo Unix connector"
        );
        assert!(
            SOURCE.contains("UnixStream::connect"),
            "connector must call UnixStream::connect using the configured socket path"
        );
        assert!(
            !SOURCE.contains(concat!("Http", "Connector")),
            "DockerClient must not retain the TCP HTTP connector fallback"
        );
        assert!(
            !SOURCE.contains(concat!("build", "_http()")),
            "DockerClient must not build a TCP HTTP client"
        );
    }

    #[test]
    fn docker_client_routes_raw_and_json_paths_through_shared_unix_transport() {
        assert!(
            !SOURCE.contains(concat!("let _ = &self", ".sock_path")),
            "DockerClient must not keep unused socket-path markers"
        );
        assert!(
            SOURCE.contains("async fn request<"),
            "DockerClient should centralize request execution through one Unix-backed helper"
        );
    }

    #[tokio::test]
    async fn docker_client_upgrades_attach_and_preserves_raw_stream_bytes() {
        let socket = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
            ".docker-upgrade-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 1024];
            let header_end = loop {
                let count = stream.read(&mut buffer).await.unwrap();
                assert_ne!(count, 0);
                request.extend_from_slice(&buffer[..count]);
                if let Some(position) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                    break position + 4;
                }
            };
            let headers = String::from_utf8_lossy(&request[..header_end]).to_ascii_lowercase();
            assert!(headers.contains("connection: upgrade"));
            assert!(headers.contains("upgrade: tcp"));
            let content_length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            while request.len() < header_end + content_length {
                let count = stream.read(&mut buffer).await.unwrap();
                assert_ne!(count, 0);
                request.extend_from_slice(&buffer[..count]);
            }
            stream
                .write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n")
                .await
                .unwrap();
            stream.write_all(b"raw-output").await.unwrap();
            stream.shutdown().await.unwrap();
        });

        let client = super::DockerClient::new(&socket);
        let mut upgraded = client
            .post_upgrade(
                "/containers/test/attach?stream=1",
                &serde_json::json!({"stdin": false}),
            )
            .await
            .unwrap();
        let mut output = Vec::new();
        upgraded.read_to_end(&mut output).await.unwrap();
        assert_eq!(output, b"raw-output");
        server.await.unwrap();
        let _ = std::fs::remove_file(socket);
    }
}
