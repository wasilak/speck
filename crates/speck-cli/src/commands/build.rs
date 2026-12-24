use std::path::Path;

use anyhow::Context as _;
use http_body_util::BodyExt;
use indicatif::ProgressBar;

use crate::BuildArgs;
use crate::docker_client::DockerClient;

mod build_context {
    use std::io::Write;
    use std::path::Path;

    pub(super) fn dockerfile_name(
        context: &Path,
        dockerfile: Option<&str>,
    ) -> anyhow::Result<String> {
        let context = context.canonicalize()?;
        if context.is_file() {
            return Ok(context
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| anyhow::anyhow!("invalid build file name"))?
                .to_owned());
        }
        let file = Path::new(dockerfile.unwrap_or("Dockerfile"));
        let joined = if file.is_absolute() {
            file.to_path_buf()
        } else {
            context.join(file)
        };
        let resolved = joined.canonicalize().unwrap_or(joined);
        anyhow::ensure!(
            resolved.starts_with(&context),
            "Dockerfile path must be inside the build context"
        );
        Ok(resolved
            .strip_prefix(&context)?
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("Dockerfile path is not UTF-8"))?
            .to_owned())
    }

    #[cfg(test)]
    pub(super) fn create_tar(context: &Path, dockerfile: Option<&str>) -> anyhow::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        write_tar(context, dockerfile, &mut bytes)?;
        Ok(bytes)
    }

    pub(super) fn write_tar<W: Write>(
        context: &Path,
        dockerfile: Option<&str>,
        output: W,
    ) -> anyhow::Result<()> {
        let context = context.canonicalize()?;
        if context.is_file() {
            let mut builder = tar::Builder::new(output);
            builder.append_path_with_name(&context, context.file_name().unwrap_or_default())?;
            builder.finish()?;
            return Ok(());
        }
        let dockerfile = dockerfile_name(&context, dockerfile)?;
        let specific = context.join(format!("{dockerfile}.dockerignore"));
        let ignore = if specific.is_file() {
            Some(specific)
        } else {
            let default = context.join(".dockerignore");
            default.is_file().then_some(default)
        };
        let patterns = if let Some(ignore_path) = &ignore {
            anyhow::ensure!(
                ignore_path.canonicalize()?.starts_with(&context),
                "ignore file must be inside build context"
            );
            std::fs::read_to_string(ignore_path)?
                .trim_start_matches('\u{feff}')
                .lines()
                .filter_map(parse_pattern)
                .collect::<anyhow::Result<Vec<_>>>()?
        } else {
            Vec::new()
        };
        let mut builder = tar::Builder::new(output);
        builder.follow_symlinks(false);
        let has_exception = patterns.iter().any(|(include, _)| *include);
        let entries = walkdir::WalkDir::new(&context)
            .min_depth(1)
            .into_iter()
            .filter_entry(|entry| {
                if entry.depth() == 0 || !entry.file_type().is_dir() || has_exception {
                    return true;
                }
                let Some(name) = entry
                    .path()
                    .strip_prefix(&context)
                    .ok()
                    .and_then(Path::to_str)
                else {
                    return true;
                };
                !ignored(name, &patterns)
                    || dockerfile
                        .strip_prefix(name)
                        .is_some_and(|suffix| suffix.starts_with('/'))
            });
        for entry in entries {
            let entry = entry?;
            let relative = entry.path().strip_prefix(&context)?;
            let name = relative
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("build context path is not UTF-8"))?;
            let required = name == dockerfile
                || name == ".dockerignore"
                || name == format!("{dockerfile}.dockerignore");
            if !required && ignored(name, &patterns) {
                continue;
            }
            if entry.file_type().is_file()
                || entry.file_type().is_symlink()
                || entry.file_type().is_dir()
            {
                builder.append_path_with_name(entry.path(), relative)?;
            }
        }
        builder.finish()?;
        Ok(())
    }

    fn parse_pattern(line: &str) -> Option<anyhow::Result<(bool, regex::Regex)>> {
        if line.starts_with('#') {
            return None;
        }
        let line = line.trim();
        let (include, pattern) = line
            .strip_prefix('!')
            .map_or((false, line), |p| (true, p.trim()));
        let mut components = Vec::new();
        for part in pattern.trim_matches('/').split('/') {
            match part {
                "" | "." => {}
                ".." if components.last().is_some_and(|p| *p != "..") => {
                    components.pop();
                }
                part => components.push(part),
            }
        }
        if components.is_empty() {
            return if include {
                Some(Err(anyhow::anyhow!("empty .dockerignore exception")))
            } else {
                None
            };
        }
        let pattern = components.join("/");
        Some(compile_pattern(&pattern).map(|regex| (include, regex)))
    }

    fn compile_pattern(pattern: &str) -> anyhow::Result<regex::Regex> {
        let mut expression = String::from(r"\A");
        let mut chars = pattern.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '*' if chars.peek() == Some(&'*') => {
                    chars.next();
                    if chars.peek() == Some(&'/') {
                        chars.next();
                        expression.push_str("(?:.*/)?");
                    } else {
                        expression.push_str(".*");
                    }
                }
                '*' => expression.push_str("[^/]*"),
                '?' => expression.push_str("[^/]"),
                '[' => {
                    expression.push('[');
                    loop {
                        let next = chars.next().ok_or_else(|| {
                            anyhow::anyhow!("unclosed character class in .dockerignore: {pattern}")
                        })?;
                        if next == ']' {
                            expression.push(']');
                            break;
                        }
                        if next == '\\' {
                            let escaped = chars.next().ok_or_else(|| {
                                anyhow::anyhow!("incomplete escape in .dockerignore: {pattern}")
                            })?;
                            expression.push_str(&regex::escape(&escaped.to_string()));
                        } else {
                            expression.push(next);
                        }
                    }
                }
                '\\' => {
                    let escaped = chars.next().ok_or_else(|| {
                        anyhow::anyhow!("incomplete escape in .dockerignore: {pattern}")
                    })?;
                    expression.push_str(&regex::escape(&escaped.to_string()));
                }
                literal => expression.push_str(&regex::escape(&literal.to_string())),
            }
        }
        expression.push_str(r"\z");
        Ok(regex::Regex::new(&expression)?)
    }

    fn ignored(path: &str, patterns: &[(bool, regex::Regex)]) -> bool {
        let mut excluded = false;
        for (include, pattern) in patterns {
            if pattern.is_match(path)
                || path
                    .match_indices('/')
                    .any(|(index, _)| pattern.is_match(&path[..index]))
            {
                excluded = !include;
            }
        }
        excluded
    }
}

#[cfg(test)]
#[path = "build_context_tests.rs"]
mod build_context_tests;

pub async fn run_build(args: BuildArgs, speck_home: &Path) -> anyhow::Result<()> {
    let sock_path = speck_home.join("speck.sock");
    let client = DockerClient::new(&sock_path);

    let spinner = ProgressBar::new_spinner();
    spinner.set_message("Creating build context...");
    spinner.enable_steady_tick(std::time::Duration::from_millis(100));

    spinner.set_message("Sending build to server...");

    let mut build_path = "/build".to_string();
    let mut params: Vec<String> = Vec::new();
    if let Some(tag) = &args.tag {
        params.push(format!("t={}", query_value(tag)));
    }
    if args.dockerfile.is_some() || args.context.is_file() {
        let name = build_context::dockerfile_name(&args.context, args.dockerfile.as_deref())?;
        params.push(format!("dockerfile={}", query_value(&name)));
    }
    if let Some(target) = &args.target {
        params.push(format!("target={}", query_value(target)));
    }
    if args.no_cache {
        params.push("nocache=1".into());
    }
    if !params.is_empty() {
        build_path = format!("/build?{}", params.join("&"));
    }

    let (tx, rx) = tokio::sync::mpsc::channel::<hyper::body::Bytes>(2);
    let context = args.context.clone();
    let dockerfile = args.dockerfile.clone();
    let producer = tokio::task::spawn_blocking(move || {
        let writer = TarChannelWriter { tx };
        build_context::write_tar(&context, dockerfile.as_deref(), writer)
    });
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|chunk| (Ok::<_, std::io::Error>(hyper::body::Frame::data(chunk)), rx))
    });
    let body = http_body_util::StreamBody::new(stream);
    let mut decoder = DockerJsonProgressDecoder::default();
    let response = match client.post_body_stream_response(&build_path, body).await {
        Ok(response) => response,
        Err(error) => {
            let _ = producer.await;
            return Err(error).context("sending build context to Docker");
        }
    };
    let response_result = async {
        let status = response.status();
        let mut body = response.into_body();
        if !status.is_success() {
            let body = body.collect().await?.to_bytes();
            ensure_build_status(status, &body)?;
            return Ok(());
        }
        while let Some(frame) = body.frame().await {
            let frame = frame.context("reading Docker build response")?;
            if let Ok(data) = frame.into_data() {
                decoder
                    .push(&data, |message| eprint!("{message}"))
                    .context("Docker build failed")?;
            }
        }
        decoder
            .finish_build()
            .context("Docker build response ended unexpectedly")
    }
    .await;
    let producer_result = producer.await;
    response_result?;
    producer_result??;

    spinner.finish_with_message("Build complete");

    Ok(())
}

fn query_value(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~:/".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            write!(&mut encoded, "%{byte:02X}").unwrap();
        }
    }
    encoded
}

fn ensure_build_status(status: hyper::StatusCode, body: &[u8]) -> anyhow::Result<()> {
    anyhow::ensure!(
        status.is_success(),
        "Docker build failed with HTTP {status}: {}",
        String::from_utf8_lossy(body).trim()
    );
    Ok(())
}

#[derive(Default)]
pub(crate) struct DockerJsonProgressDecoder {
    pending: Vec<u8>,
    records: usize,
    build_complete: bool,
}

impl DockerJsonProgressDecoder {
    pub(crate) fn push(
        &mut self,
        data: &[u8],
        mut on_message: impl FnMut(&str),
    ) -> anyhow::Result<()> {
        self.pending.extend_from_slice(data);
        anyhow::ensure!(
            self.pending.len() <= 8 * 1024 * 1024 || self.pending.contains(&b'\n'),
            "Docker build response record exceeds 8 MiB"
        );
        while let Some(newline) = self.pending.iter().position(|byte| *byte == b'\n') {
            let line = self.pending.drain(..=newline).collect::<Vec<_>>();
            let line = std::str::from_utf8(&line[..line.len() - 1])?.trim();
            if line.is_empty() {
                continue;
            }
            let record: serde_json::Value = serde_json::from_str(line)
                .context("invalid JSON record in Docker build response")?;
            self.records += 1;
            if let Some(error) = record
                .get("errorDetail")
                .and_then(|detail| detail.get("message"))
                .and_then(serde_json::Value::as_str)
                .or_else(|| record.get("error").and_then(serde_json::Value::as_str))
            {
                anyhow::bail!("{error}");
            }
            if let Some(message) = record.get("stream").and_then(serde_json::Value::as_str) {
                self.build_complete |= message
                    .lines()
                    .any(|line| line.starts_with("Successfully built "));
                on_message(message);
            } else if let Some(status) = record.get("status").and_then(serde_json::Value::as_str) {
                let id = record
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let progress = record
                    .get("progress")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                on_message(&format!("{id} {status} {progress}\n"));
            }
            self.build_complete |= record
                .get("aux")
                .and_then(|aux| aux.get("ID"))
                .and_then(serde_json::Value::as_str)
                .is_some_and(|id| !id.is_empty());
        }
        Ok(())
    }

    pub(crate) fn finish(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.records != 0,
            "Docker response contained no complete records"
        );
        if self.pending.iter().all(u8::is_ascii_whitespace) {
            self.pending.clear();
            Ok(())
        } else {
            anyhow::bail!("truncated JSON record at end of Docker build response")
        }
    }

    fn finish_build(&mut self) -> anyhow::Result<()> {
        self.finish()?;
        anyhow::ensure!(
            self.build_complete,
            "Docker build ended before reporting a built image"
        );
        Ok(())
    }
}

struct TarChannelWriter {
    tx: tokio::sync::mpsc::Sender<hyper::body::Bytes>,
}

impl std::io::Write for TarChannelWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        for chunk in buf.chunks(64 * 1024) {
            self.tx
                .blocking_send(hyper::body::Bytes::copy_from_slice(chunk))
                .map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::BrokenPipe, "build request cancelled")
                })?;
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
