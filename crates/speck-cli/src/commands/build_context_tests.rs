use std::io::Read;

use super::{
    DockerJsonProgressDecoder, TarChannelWriter, build_context::create_tar, ensure_build_status,
};

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "speck-context-test-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn dockerignore_filters_nested_directories_and_reincludes_children() {
    let temp = TempDir::new();
    let root = temp.path();
    std::fs::create_dir_all(root.join("cache/keep")).unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join(".dockerignore"),
        "cache/\n!cache/keep/\n!cache/keep/file.txt\n",
    )
    .unwrap();
    std::fs::write(root.join("cache/drop.txt"), "secret-cache").unwrap();
    std::fs::write(root.join("cache/keep/file.txt"), "keep").unwrap();
    std::fs::write(root.join("src/main.rs"), "source").unwrap();

    let tar = create_tar(root, None).unwrap();
    let mut archive = tar::Archive::new(tar.as_slice());
    let paths = archive
        .entries()
        .unwrap()
        .map(|entry| {
            entry
                .unwrap()
                .path()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect::<Vec<_>>();
    assert!(paths.iter().any(|path| path == "cache/keep/file.txt"));
    assert!(paths.iter().any(|path| path == ".dockerignore"));
    assert!(!paths.iter().any(|path| path == "cache/drop.txt"));
    assert!(!String::from_utf8_lossy(&tar).contains("secret-cache"));
}

#[test]
fn cancelled_stream_stops_the_tar_producer() {
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    drop(rx);
    let mut writer = TarChannelWriter { tx };

    let error = std::io::Write::write(&mut writer, b"archive data").unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
}

#[test]
fn dockerignore_root_patterns_classes_and_parent_matches() {
    let temp = TempDir::new();
    let root = temp.path();
    std::fs::create_dir_all(root.join("src/cache")).unwrap();
    std::fs::write(
        root.join(".dockerignore"),
        "*.md\nsrc/cache\n**/secret[0-9].txt\n!src/cache/keep\n",
    )
    .unwrap();
    for path in [
        "root.md",
        "src/doc.md",
        "src/cache/drop",
        "src/cache/keep",
        "src/secret1.txt",
    ] {
        std::fs::write(root.join(path), "sample").unwrap();
    }
    let tar = create_tar(root, None).unwrap();
    let paths = tar::Archive::new(tar.as_slice())
        .entries()
        .unwrap()
        .map(|e| e.unwrap().path().unwrap().into_owned())
        .collect::<Vec<_>>();
    for path in ["src/doc.md", "src/cache/keep"] {
        assert!(
            paths.iter().any(|p| p == std::path::Path::new(path)),
            "{path}"
        );
    }
    for path in ["root.md", "src/cache/drop", "src/secret1.txt"] {
        assert!(
            !paths.iter().any(|p| p == std::path::Path::new(path)),
            "{path}"
        );
    }
}

#[test]
fn file_context_is_archived_and_nested_dockerfile_is_preserved_when_ignored() {
    let temp = TempDir::new();
    let file = temp.path().join("single.Dockerfile");
    std::fs::write(&file, "FROM scratch").unwrap();
    let tar = create_tar(&file, None).unwrap();
    assert!(
        tar::Archive::new(tar.as_slice())
            .entries()
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path()
            .unwrap()
            .ends_with("single.Dockerfile")
    );

    let root = temp.path().join("context");
    std::fs::create_dir_all(root.join("docker")).unwrap();
    std::fs::write(root.join(".dockerignore"), "docker/Buildfile\n").unwrap();
    std::fs::write(root.join("docker/Buildfile"), "FROM scratch").unwrap();
    let tar = create_tar(&root, Some("docker/../docker/Buildfile")).unwrap();
    let paths = tar::Archive::new(tar.as_slice())
        .entries()
        .unwrap()
        .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert!(paths.iter().any(|p| p == "docker/Buildfile"));
}

#[test]
#[ignore = "manual peak-RSS check for 10 MiB and 1 GiB contexts"]
fn streamed_context_memory_is_bounded() {
    let sizes = std::env::var("SPECK_CONTEXT_SIZE")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map_or_else(
            || vec![10 * 1024 * 1024, 1024 * 1024 * 1024],
            |size| vec![size],
        );
    for size in sizes {
        let temp = TempDir::new();
        let payload = std::fs::File::create(temp.path().join("payload.bin")).unwrap();
        payload.set_len(size).unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::channel(2);
        let context = temp.path().to_owned();
        let producer = std::thread::spawn(move || {
            super::build_context::write_tar(&context, None, TarChannelWriter { tx })
        });
        while rx.blocking_recv().is_some() {}
        producer.join().unwrap().unwrap();
    }
}

#[test]
fn dockerfile_specific_ignore_takes_precedence_and_symlinks_are_not_followed() {
    let temp = TempDir::new();
    let root = temp.path().join("context");
    std::fs::create_dir_all(root.join("nested")).unwrap();
    std::fs::create_dir_all(root.join("misc")).unwrap();
    std::fs::write(root.join("Dockerfile"), "FROM scratch").unwrap();
    std::fs::write(root.join("Dockerfile.dockerignore"), "nested/\n").unwrap();
    std::fs::write(root.join(".dockerignore"), "!nested/kept.txt\n").unwrap();
    std::fs::write(root.join("nested/kept.txt"), "ignored-by-specific-file").unwrap();
    std::fs::write(root.join("misc/notes.dockerignore"), "ordinary file").unwrap();
    let outside = temp.path().join("outside-secret");
    std::fs::write(&outside, "secret").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();

    let tar = create_tar(&root, Some("Dockerfile")).unwrap();
    let mut archive = tar::Archive::new(tar.as_slice());
    let entries = archive
        .entries()
        .unwrap()
        .map(|entry| {
            let mut entry = entry.unwrap();
            let path = entry.path().unwrap().to_string_lossy().into_owned();
            let mut contents = String::new();
            let _ = entry.read_to_string(&mut contents);
            (path, contents)
        })
        .collect::<Vec<_>>();
    assert!(entries.iter().any(|(path, _)| path == "Dockerfile"));
    assert!(entries.iter().any(|(path, _)| path == ".dockerignore"));
    assert!(
        entries
            .iter()
            .any(|(path, _)| path == "Dockerfile.dockerignore")
    );
    assert!(
        entries
            .iter()
            .any(|(path, _)| path == "misc/notes.dockerignore")
    );
    assert!(!entries.iter().any(|(path, _)| path == "nested/kept.txt"));
    assert!(
        !entries
            .iter()
            .any(|(_, contents)| contents.contains("secret"))
    );
}

#[test]
fn ignore_files_remain_in_the_context_even_when_a_pattern_excludes_them() {
    let temp = TempDir::new();
    let root = temp.path();
    std::fs::write(root.join("Dockerfile"), "FROM scratch").unwrap();
    std::fs::write(
        root.join(".dockerignore"),
        ".dockerignore\nDockerfile.dockerignore\n",
    )
    .unwrap();
    std::fs::write(root.join("Dockerfile.dockerignore"), "secret\n").unwrap();
    let tar = create_tar(root, None).unwrap();
    let paths = tar::Archive::new(tar.as_slice())
        .entries()
        .unwrap()
        .map(|entry| {
            entry
                .unwrap()
                .path()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect::<Vec<_>>();
    assert!(paths.iter().any(|path| path == "Dockerfile"));
    assert!(paths.iter().any(|path| path == ".dockerignore"));
    assert!(paths.iter().any(|path| path == "Dockerfile.dockerignore"));
}

#[test]
fn build_records_survive_chunk_splits_and_report_embedded_errors() {
    let mut decoder = DockerJsonProgressDecoder::default();
    let mut messages = Vec::new();
    decoder
        .push(br#"{"stream":"step 1"}"#, |message| {
            messages.push(message.to_owned())
        })
        .unwrap();
    assert!(messages.is_empty());
    decoder
        .push(b"\n{\"stream\":\"done\"}\n", |message| {
            messages.push(message.to_owned())
        })
        .unwrap();
    assert_eq!(messages, vec!["step 1", "done"]);
    decoder.finish().unwrap();

    let mut decoder = DockerJsonProgressDecoder::default();
    let error = decoder
        .push(
            b"{\"errorDetail\":{\"message\":\"missing base image\"},\"error\":\"failed\"}\n",
            |_| {},
        )
        .unwrap_err();
    assert!(error.to_string().contains("missing base image"));
}

#[test]
fn build_record_decoder_rejects_truncated_json_and_handles_large_progress() {
    let mut decoder = DockerJsonProgressDecoder::default();
    for _ in 0..50_000 {
        decoder
            .push(b"{\"stream\":\"progress\"}\n", |_| {})
            .unwrap();
    }
    decoder.finish().unwrap();

    let mut decoder = DockerJsonProgressDecoder::default();
    decoder.push(b"{\"stream\":", |_| {}).unwrap();
    assert!(decoder.finish().is_err());
}

#[test]
fn http_build_failure_is_not_reported_as_success() {
    let error = ensure_build_status(
        hyper::StatusCode::INTERNAL_SERVER_ERROR,
        b"daemon unavailable",
    )
    .unwrap_err();
    assert!(error.to_string().contains("HTTP 500"));
    assert!(error.to_string().contains("daemon unavailable"));
    ensure_build_status(hyper::StatusCode::OK, b"").unwrap();
}
