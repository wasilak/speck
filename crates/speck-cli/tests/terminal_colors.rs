use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Command, Stdio};

fn command(path: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(path);
    cmd.env("SPECK_HOME", home)
        .env_remove("SPECK_PROFILE")
        .env_remove("NO_COLOR")
        .env_remove("CLICOLOR")
        .env_remove("CLICOLOR_FORCE")
        .env("TERM", "xterm-256color");
    cmd
}

fn strip(bytes: &[u8]) -> String {
    anstream::adapter::strip_str(std::str::from_utf8(bytes).unwrap())
        .to_string()
        .replace("\r\n", "\n")
}

fn tty(path: &Path, home: &Path, args: &[&str], vars: &[(&str, &str)]) -> Vec<u8> {
    let mut cmd = command(Path::new("/usr/bin/script"), home);
    cmd.args(["-q", "/dev/null"]).arg(path).args(args);
    cmd.envs(vars.iter().copied());
    let out = cmd.stdin(Stdio::null()).output().unwrap();
    // BSD script may echo its synthetic EOF on the pseudo-terminal.
    out.stdout
        .strip_prefix(b"^D\x08\x08")
        .unwrap_or(&out.stdout)
        .to_vec()
}

#[test]
fn terminal_palette_and_machine_documents() {
    let home = std::env::temp_dir().join(format!("spk-colors-{}", std::process::id()));
    fs::create_dir_all(&home).unwrap();
    for name in ["spk", "speck"] {
        let path = home.join(name);
        symlink(env!("CARGO_BIN_EXE_spk"), &path).unwrap();
        let plain = command(&path, &home).arg("list").output().unwrap();
        assert!(plain.status.success());
        assert!(!plain.stdout.contains(&27));
        let colored = tty(&path, &home, &["list"], &[]);
        assert!(colored.windows(5).any(|s| s == b"\x1b[36m"), "{colored:?}");
        assert_eq!(strip(&colored), strip(&plain.stdout));
        for output in [
            tty(&path, &home, &["list"], &[("NO_COLOR", "1")]),
            tty(&path, &home, &["list"], &[("TERM", "dumb")]),
        ] {
            assert!(!output.contains(&27));
            assert_eq!(strip(&output), strip(&plain.stdout));
        }
        let forced = command(&path, &home)
            .env("CLICOLOR_FORCE", "1")
            .arg("list")
            .output()
            .unwrap();
        assert_eq!(forced.stdout, plain.stdout);
        let file = home.join("redirected");
        let status = command(&path, &home)
            .env("CLICOLOR_FORCE", "1")
            .arg("list")
            .stdout(fs::File::create(&file).unwrap())
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(fs::read(file).unwrap(), plain.stdout);
        for report in [
            &["list"][..],
            &["profile", "ls"],
            &["status"],
            &["config"],
            &["version"],
        ] {
            for format in ["json", "yaml"] {
                let mut args = report.to_vec();
                args.extend(["-o", format]);
                let out = command(&path, &home)
                    .env("CLICOLOR_FORCE", "1")
                    .args(&args)
                    .output()
                    .unwrap();
                for bytes in [
                    out.stdout,
                    tty(&path, &home, &args, &[("CLICOLOR_FORCE", "1")]),
                ] {
                    assert!(!bytes.contains(&27), "{bytes:?}");
                    let doc = std::str::from_utf8(&bytes).unwrap();
                    assert!(!doc.contains("\\u001b") && !doc.contains("\\e"));
                    if format == "json" {
                        serde_json::from_str::<serde_json::Value>(doc).unwrap();
                    } else {
                        serde_yaml::from_str::<serde_yaml::Value>(doc).unwrap();
                    }
                }
            }
        }
        let legacy = command(&path, &home)
            .env("CLICOLOR_FORCE", "1")
            .args(["list", "--json"])
            .output()
            .unwrap();
        assert!(!legacy.stdout.contains(&27));
        serde_json::from_slice::<serde_json::Value>(&legacy.stdout).unwrap();
        fs::write(home.join("speck.log"), "raw log line\n").unwrap();
        for args in [
            &["env"][..],
            &["completion", "zsh"],
            &["ssh-config"],
            &["logs"],
        ] {
            let out = command(&path, &home)
                .env("CLICOLOR_FORCE", "1")
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            assert!(!out.stdout.is_empty());
            assert!(!out.stdout.contains(&27));
            assert!(!tty(&path, &home, args, &[("CLICOLOR_FORCE", "1")]).contains(&27));
        }
        fs::remove_file(path).unwrap();
    }
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn container_table_aligns_and_keeps_stopped_states_quiet() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    let home = std::env::temp_dir().join(format!("spk-table-{}", std::process::id()));
    fs::create_dir_all(&home).unwrap();
    let socket = UnixListener::bind(home.join("speck.sock")).unwrap();
    let response = r#"[{"Id":"0123456789abcdef","Image":"short","State":"running","Created":"now"},{"Id":"fedcba9876543210","Image":"long-image:tag","State":"exited","Created":"then"}]"#;
    let server = std::thread::spawn(move || {
        for _ in 0..4 {
            let (mut stream, _) = socket.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut line = String::new();
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                response.len()
            )
            .unwrap();
        }
    });
    for name in ["spk", "speck"] {
        let path = home.join(name);
        symlink(env!("CARGO_BIN_EXE_spk"), &path).unwrap();
        let plain = command(&path, &home)
            .env("CLICOLOR_FORCE", "1")
            .arg("ps")
            .output()
            .unwrap();
        assert!(plain.status.success(), "{plain:?}");
        assert!(!plain.stdout.contains(&27));
        let colored = tty(&path, &home, &["ps"], &[]);
        let rendered = std::str::from_utf8(&colored).unwrap();
        assert!(rendered.contains("\x1b[32mrunning\x1b[0m"));
        assert!(!rendered.contains("\x1b[33mexited"));
        assert_eq!(strip(&colored), strip(&plain.stdout));
        let text = strip(&plain.stdout);
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines[0].find("STATUS"), lines[1].find("running"));
        assert_eq!(lines[1].find("running"), lines[2].find("exited"));
    }
    server.join().unwrap();
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn diagnostic_color_follows_stderr_even_when_stdout_is_redirected() {
    let home = std::env::temp_dir().join(format!("spk-stream-color-{}", std::process::id()));
    fs::create_dir_all(&home).unwrap();
    // A missing PID and control socket make stop fail before it changes anything.
    for name in ["spk", "speck"] {
        let path = home.join(name);
        symlink(env!("CARGO_BIN_EXE_spk"), &path).unwrap();
        let file = home.join("redirected");
        let vars = [("RUST_LOG", "info"), ("CLICOLOR_FORCE", "1")];
        let stdout_redirected = tty(
            Path::new("/bin/sh"),
            &home,
            &[
                "-c",
                "exec \"$1\" stop >\"$2\"",
                "sh",
                path.to_str().unwrap(),
                file.to_str().unwrap(),
            ],
            &vars,
        );
        assert!(stdout_redirected.contains(&27), "{stdout_redirected:?}");
        assert!(fs::read(&file).unwrap().is_empty());

        let stderr_redirected = tty(
            Path::new("/bin/sh"),
            &home,
            &[
                "-c",
                "exec \"$1\" stop 2>\"$2\"",
                "sh",
                path.to_str().unwrap(),
                file.to_str().unwrap(),
            ],
            &vars,
        );
        assert!(!stderr_redirected.contains(&27));
        let diagnostic = fs::read(&file).unwrap();
        assert!(!diagnostic.contains(&27));
        assert!(String::from_utf8_lossy(&diagnostic).contains("pid file not found"));
    }
    fs::remove_dir_all(home).unwrap();
}
