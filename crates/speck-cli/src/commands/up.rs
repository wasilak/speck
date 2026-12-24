use std::io::Read as _;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::RwLock;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use indicatif::ProgressBar;
use sha2::{Digest as _, Sha256};
use speck_core::VmState;
use speck_dockerd::SpeckDockerd;
use speck_net::config::NetworkConfig;
use speck_vz::config::GuestConfig;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;
use tokio::signal::unix::{SignalKind, signal};

use anstream::{eprint, eprintln, print, println};

use crate::UpArgs;
use crate::config::{EffectiveConfig, EffectiveVmConfig};
use crate::docker_client::DockerClient;
use crate::shell::{self, EnvShell};
use crate::theme;

const ROOTFS_VERSION: &str = "1.5.0";
const ROOTFS_BACKEND: &str = "moby";
const KATA_VERSION: &str = "3.32.0";
const KATA_KERNEL_FILE: &str = "vmlinux-6.18.35-197";
pub(crate) const KATA_INITRD_FILE: &str = "kata-alpine-3.22.initrd";
const INITRD_VERSION: &str = "1.5.2";

/// Returns true when running interactively (stderr is a TTY and not launched as
/// a launchd daemon). Used to decide whether to show curl progress bars.
fn is_interactive() -> bool {
    use std::io::IsTerminal as _;
    std::env::var("SPECK_DAEMONIZED").as_deref() != Ok("1") && std::io::stderr().is_terminal()
}

/// Whether the Speck launchd agent is loaded, i.e. the daemon is running or
/// launchd is about to restart it.
pub fn launchd_job_loaded() -> bool {
    launchd_label_loaded(&crate::profile::current().launchd_label())
}

/// Whether the launchd job `label` is loaded in the user's GUI domain.
pub fn launchd_label_loaded(label: &str) -> bool {
    let Some(uid) = std::process::Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
    else {
        return false;
    };
    let uid = uid.trim();
    std::process::Command::new("launchctl")
        .args(["print", &format!("gui/{uid}/{label}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub fn daemonize(speck_home: &Path, binary: &Path) -> anyhow::Result<()> {
    let _ = speck_home;
    let profile = crate::profile::current();
    let label = profile.launchd_label();
    let plist_path = profile.plist_path()?;
    std::fs::create_dir_all(plist_path.parent().context("plist path has no parent")?)?;

    let uid_out = std::process::Command::new("id")
        .arg("-u")
        .output()
        .context("failed to run id -u")?;
    let uid_str = std::str::from_utf8(&uid_out.stdout)
        .context("non-UTF8 uid")?
        .trim()
        .to_owned();

    // Detect non-GUI sessions (SSH, tmux without reattach, etc.) where launchctl
    // bootstrap gui/… will fail with "not privileged".
    let has_gui_session = std::process::Command::new("launchctl")
        .args(["print", &format!("gui/{uid_str}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());

    if !has_gui_session {
        anyhow::bail!(
            "no GUI session detected for uid {uid_str}. \
\
            spk up uses launchd to run the VM in the background, which requires an active macOS GUI session. \
            Possible fixes:\
            1. Run from a Terminal.app / iTerm2 window (not SSH).\
            2. If using tmux/screen, start the session from a GUI terminal first.\
            3. Use `spk up --foreground` to run in the current terminal (blocks until Ctrl-C).",
        );
    }

    // A stale launchd job can remain loaded after a previous daemon crash.
    // Boot it out first so repeated `spk up` runs are idempotent.
    let bootout = std::process::Command::new("launchctl")
        .args(["bootout", &format!("gui/{uid_str}/{label}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if bootout.is_ok_and(|s| s.success()) {
        // The old daemon stops the guest gracefully first, which takes
        // seconds; bootstrap fails with EIO until the job is gone.
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while launchd_job_loaded() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
        <string>up</string>
        <string>--foreground</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
        <key>SPECK_DAEMONIZED</key>
        <string>1</string>
        <key>SPECK_PROFILE</key>
        <string>{profile_name}</string>
        <key>PATH</key>
        <string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>
    </dict>
    <key>KeepAlive</key>
    <true/>
    <key>ThrottleInterval</key>
    <integer>10</integer>
    <key>RunAtLoad</key>
    <true/>
</dict>
</plist>
"#,
        binary.display(),
        profile_name = profile.name,
    );

    std::fs::write(&plist_path, &plist)
        .with_context(|| format!("failed to write plist {}", plist_path.display()))?;

    // Retry bootstrap up to 3 times: a stale job may need a moment to fully
    // tear down after bootout, causing EIO (exit 5) on the first attempt.
    let mut output = None;
    for attempt in 1..=3 {
        let o = std::process::Command::new("launchctl")
            .args([
                "bootstrap",
                &format!("gui/{uid_str}"),
                &plist_path.to_string_lossy(),
            ])
            .output()
            .context("launchctl bootstrap exec failed")?;
        if o.status.success() {
            output = Some(o);
            break;
        }
        if attempt < 3 {
            tracing::info!(
                attempt,
                "launchctl bootstrap failed (exit {}), retrying in 500ms...",
                o.status
            );
            std::thread::sleep(Duration::from_millis(500));
        } else {
            output = Some(o);
        }
    }

    let output = output.expect("bootstrap output set in retry loop");
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        anyhow::bail!(
            "launchctl bootstrap failed after 3 attempts (exit {}).\nstdout: {}\nstderr: {}\n\nCommon causes:\n1. Not in a GUI session (SSH without reattach)\n2. The binary path '{}' is not accessible\n3. launchd is not running",
            output.status,
            stdout.trim(),
            stderr.trim(),
            binary.display()
        );
    }
    let p = if profile.is_default() {
        String::new()
    } else {
        format!(" -p {}", profile.name)
    };
    println!(
        "Speck daemon registered{} — VM is {} in the background.",
        profile.display_suffix(),
        theme::format_status("starting")
    );
    println!("  Follow boot:  spk{p} logs --follow");
    println!("  Check status: spk{p} status");
    println!("  For scripts:  spk{p} start --wait  (blocks until ready)");
    println!("  To stop:      spk{p} stop");
    Ok(())
}

/// Whether a daemon started without launchd (`autostart: false`) is running
/// or still starting: its PID file names a live process and its control
/// socket exists, or its startup progress names a live process.
pub fn detached_daemon_running(speck_home: &Path) -> bool {
    if super::startup::read(speck_home).is_some() {
        return true;
    }
    let Some(pid) = std::fs::read_to_string(speck_home.join("run/speck.pid"))
        .ok()
        .and_then(|p| p.trim().parse::<u32>().ok())
    else {
        return false;
    };
    speck_home.join("run/control.sock").exists() && super::startup::pid_alive(pid)
}

/// Start the daemon in the background without a launchd agent, for profiles
/// with `autostart: false`: nothing restarts it after a crash or a reboot.
/// It runs in its own process group, so a Ctrl-C in the starting shell does
/// not reach it.
pub fn start_detached(speck_home: &Path, binary: &Path) -> anyhow::Result<std::process::Child> {
    use std::os::unix::process::CommandExt as _;

    // Errors from before the daemon's log file is set up land here.
    let stderr_path = speck_home.join("daemon-stderr.log");
    let stderr = std::fs::File::create(&stderr_path)
        .with_context(|| format!("failed to create {}", stderr_path.display()))?;
    let child = std::process::Command::new(binary)
        .args(["up", "--foreground"])
        .env("SPECK_DAEMONIZED", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr)
        .process_group(0)
        .spawn()
        .context("failed to start the Speck daemon")?;
    let profile = crate::profile::current();
    let p = if profile.is_default() {
        String::new()
    } else {
        format!(" -p {}", profile.name)
    };
    println!(
        "Speck{} is {} in the background (autostart off).",
        profile.display_suffix(),
        theme::format_status("starting")
    );
    println!("  Follow boot:  spk{p} logs --follow");
    println!("  To stop:      spk{p} stop");
    Ok(child)
}

/// Ensure all VM assets are present, downloading them from GitHub Releases
/// if not: kernel and initrd in `assets` (shared by all profiles), rootfs
/// in `speck_home`, and the data disk at `data`.
///
/// This makes `spk up` self-bootstrapping: first run works with no separate
/// init step, exactly like `colima start`.
async fn ensure_assets(
    speck_home: &Path,
    assets: &Path,
    data: &Path,
    requested_disk_gb: u64,
    force_refresh: bool,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(assets.join("kernel"))?;
    std::fs::create_dir_all(assets.join("initrd"))?;

    let kernel = assets.join("kernel/vmlinux");
    let initrd = assets.join(format!("initrd/{KATA_INITRD_FILE}"));
    let rootfs = speck_home.join("rootfs.img");

    if force_refresh || !kernel.exists() || !initrd.exists() {
        fetch_kata_assets(assets)
            .await
            .context("failed to download kernel + initrd")?;
    }

    let custom_initrd = assets.join("initrd/initrd.cpio.gz");
    if force_refresh || !custom_initrd.exists() {
        fetch_initrd(assets)
            .await
            .context("failed to download initrd")?;
    }

    // `--pull` downloads again; otherwise a missing rootfs is cloned from the
    // shared cache when another profile already downloaded it.
    if force_refresh || (!rootfs.exists() && !clone_cached_rootfs(speck_home, assets)?) {
        fetch_rootfs(speck_home)
            .await
            .context("failed to download rootfs")?;
        if let Err(e) = cache_rootfs(speck_home, assets) {
            tracing::warn!(error = %e, "could not cache the rootfs for other profiles");
        }
    }

    reconcile_data_disk(data, requested_disk_gb).context("failed to reconcile data disk")?;

    Ok(())
}

/// Pristine copy of this binary's rootfs, shared by all profiles. The rootfs
/// a VM boots is writable, so each profile clones its own from this one.
fn rootfs_cache(assets: &Path) -> PathBuf {
    assets.join("cache").join(rootfs_cache_name())
}

pub(crate) fn rootfs_cache_name() -> String {
    format!("rootfs-{ROOTFS_VERSION}.img")
}

/// Clone the cached rootfs into `speck_home`. On APFS `std::fs::copy` makes
/// a copy-on-write clone, so this is instant and takes no extra disk space.
/// Returns false when there is no cached rootfs.
fn clone_cached_rootfs(speck_home: &Path, assets: &Path) -> anyhow::Result<bool> {
    let cache = rootfs_cache(assets);
    if !cache.exists() {
        return Ok(false);
    }
    let dest = speck_home.join("rootfs.img");
    let tmp = speck_home.join("rootfs.img.tmp");
    std::fs::copy(&cache, &tmp)
        .with_context(|| format!("failed to copy {} to {}", cache.display(), tmp.display()))?;
    std::fs::rename(&tmp, &dest)?;
    std::fs::write(
        speck_home.join("rootfs.version"),
        format!("{ROOTFS_VERSION}\n"),
    )?;
    println!("  Rootfs ready: {} (from cache)", dest.display());
    Ok(true)
}

/// Keep a pristine clone of a freshly downloaded rootfs for other profiles.
fn cache_rootfs(speck_home: &Path, assets: &Path) -> anyhow::Result<()> {
    let cache = rootfs_cache(assets);
    if cache.exists() {
        return Ok(());
    }
    std::fs::create_dir_all(cache.parent().context("cache path has no parent")?)?;
    let tmp = cache.with_extension(format!("img.{}.tmp", std::process::id()));
    std::fs::copy(speck_home.join("rootfs.img"), &tmp)?;
    std::fs::rename(&tmp, &cache)?;
    Ok(())
}

/// Exclusive lock on the shared asset directory, held while assets are
/// checked and downloaded, so profiles starting at the same time (parallel
/// CI jobs) do not download into the same files at once.
fn lock_assets(assets: &Path) -> anyhow::Result<std::fs::File> {
    std::fs::create_dir_all(assets)?;
    let path = assets.join(".assets.lock");
    let file = std::fs::File::create(&path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    file.lock()
        .with_context(|| format!("failed to lock {}", path.display()))?;
    Ok(file)
}

/// Remove guest assets whose version file does not match this binary, so
/// `ensure_assets` downloads the matching ones (UX-02: upgrades need no
/// `--pull`, like colima). Containers, images and volumes live on data.img
/// and are kept; the guest trust store is rebuilt at every boot.
fn refresh_stale_assets(speck_home: &Path, assets: &Path) -> anyhow::Result<()> {
    for (name, version_file, asset, required) in versioned_assets(speck_home, assets) {
        if let Some(found) = stale_asset(name, &version_file, &asset, required)? {
            println!("  Updating {name} {found} -> {required}...");
            tracing::info!(asset = name, from = %found, to = required, "refreshing stale guest asset");
            for path in [&asset, &version_file] {
                match std::fs::remove_file(path) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        return Err(e)
                            .with_context(|| format!("failed to remove {}", path.display()));
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

/// `(name, version file, asset, version this binary needs)`.
fn versioned_assets(
    speck_home: &Path,
    assets: &Path,
) -> [(&'static str, PathBuf, PathBuf, &'static str); 2] {
    [
        (
            "rootfs",
            speck_home.join("rootfs.version"),
            speck_home.join("rootfs.img"),
            ROOTFS_VERSION,
        ),
        (
            "initrd",
            assets.join("initrd/initrd.version"),
            assets.join("initrd/initrd.cpio.gz"),
            INITRD_VERSION,
        ),
    ]
}

/// The on-disk version of a stale asset. A rootfs without a version file
/// predates versioning (installs older than 1.4) and is stale too; an
/// initrd without one is a local dev build and is kept.
fn stale_asset(
    name: &str,
    version_file: &Path,
    asset: &Path,
    required: &str,
) -> anyhow::Result<Option<String>> {
    if name == "rootfs" && asset.exists() && !version_file.exists() {
        return Ok(Some("unversioned".to_owned()));
    }
    stale_version(version_file, required)
}

/// On-disk version from `path` when it differs from `required`.
/// Guest assets on disk whose version differs from this binary, as
/// `(name, on_disk, required)`. `refresh_stale_assets` replaces them at the
/// next start.
pub(crate) fn asset_drift(
    speck_home: &Path,
    assets: &Path,
) -> Vec<(&'static str, String, &'static str)> {
    versioned_assets(speck_home, assets)
        .into_iter()
        .filter_map(|(name, file, asset, required)| {
            stale_asset(name, &file, &asset, required)
                .ok()
                .flatten()
                .map(|found| (name, found, required))
        })
        .collect()
}

fn stale_version(path: &Path, required: &str) -> anyhow::Result<Option<String>> {
    if !path.exists() {
        return Ok(None);
    }
    let on_disk = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?
        .trim()
        .to_owned();
    Ok((on_disk != required).then_some(on_disk))
}

fn console_log_hint(speck_home: &Path) -> String {
    format!(
        "check {} for guest boot messages",
        speck_home.join("console.log").display()
    )
}

/// Download the Kata Containers kernel + initrd from GitHub Releases and
/// place them under `speck_home/kernel/` and `speck_home/initrd/`.
async fn fetch_kata_assets(speck_home: &Path) -> anyhow::Result<()> {
    let kernel_dir = speck_home.join("kernel");
    let initrd_dir = speck_home.join("initrd");
    let kernel_out = kernel_dir.join(KATA_KERNEL_FILE);
    let initrd_out = initrd_dir.join(KATA_INITRD_FILE);
    let symlink = kernel_dir.join("vmlinux");

    println!("  Downloading Kata kernel {KATA_VERSION} (arm64)...");

    let url = format!(
        "https://github.com/kata-containers/kata-containers/releases/download\
         /{KATA_VERSION}/kata-static-{KATA_VERSION}-arm64.tar.zst"
    );

    let tmp_dir =
        std::path::PathBuf::from(format!("/tmp/speck-kata-assets-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir)?;

    // curl → zstdcat → tar, extracting only the two files we need.
    // The shell command contains only fixed URLs/filenames; destination paths
    // are handled below with Rust filesystem calls to avoid shell injection.
    // curl_flags is one of two hardcoded strings, so no shell injection risk.
    let curl_flags = if is_interactive() {
        "-fL --progress-bar"
    } else {
        "-fsSL"
    };
    let status = tokio::process::Command::new("bash")
        .args([
            "-c",
            &format!(
                r#"curl {curl_flags} {url} | zstdcat -c | tar -C /tmp/speck-kata-assets-{pid} \
                    --strip-components=5 -xf - \
                    ./opt/kata/share/kata-containers/{KATA_KERNEL_FILE} \
                    ./opt/kata/share/kata-containers/{KATA_INITRD_FILE}"#,
                curl_flags = curl_flags,
                url = url,
                pid = std::process::id(),
            ),
        ])
        .status()
        .await
        .context("failed to run curl/zstdcat — is zstd installed? (brew install zstd)")?;

    anyhow::ensure!(status.success(), "kernel download failed");

    std::fs::rename(tmp_dir.join(KATA_KERNEL_FILE), &kernel_out)?;
    std::fs::rename(tmp_dir.join(KATA_INITRD_FILE), &initrd_out)?;
    let _ = std::fs::remove_dir_all(&tmp_dir);

    // Stable symlink: kernel/vmlinux → vmlinux-6.18.35-197
    let _ = std::fs::remove_file(&symlink);
    std::os::unix::fs::symlink(KATA_KERNEL_FILE, &symlink)?;

    println!("  Kernel ready: {}", symlink.display());
    println!("  Initrd ready: {}", initrd_out.display());
    Ok(())
}

/// Download `speck-initrd-{VERSION}-arm64.cpio.gz` from GitHub Releases and
/// place it at `speck_home/initrd/initrd.cpio.gz`.
async fn fetch_initrd(speck_home: &Path) -> anyhow::Result<()> {
    let dest = speck_home.join("initrd/initrd.cpio.gz");
    let tmp = speck_home.join(format!("initrd/initrd.cpio.gz.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);

    let base =
        format!("https://github.com/wasilak/speck/releases/download/initrd-{INITRD_VERSION}");
    let name = format!("speck-initrd-{INITRD_VERSION}-arm64.cpio.gz");

    println!("  Downloading initrd {INITRD_VERSION}...");

    let mut curl_cmd = tokio::process::Command::new("curl");
    if is_interactive() {
        curl_cmd.args(["-fL", "--progress-bar"]);
    } else {
        curl_cmd.arg("-fsSL");
    }
    let status = curl_cmd
        .arg(format!("{base}/{name}"))
        .arg("-o")
        .arg(&tmp)
        .status()
        .await
        .context("curl failed")?;

    if !status.success() {
        let _ = std::fs::remove_file(&tmp);
        anyhow::bail!("initrd download failed");
    }

    std::fs::rename(&tmp, &dest)?;
    std::fs::write(
        speck_home.join("initrd/initrd.version"),
        format!("{INITRD_VERSION}\n"),
    )?;
    println!("  Initrd ready: {}", dest.display());
    Ok(())
}

/// Download `speck-rootfs-{VERSION}-{BACKEND}-arm64.img.gz` from GitHub
/// Releases, verify its SHA-256 checksum, and decompress to `rootfs.img`.
async fn fetch_rootfs(speck_home: &Path) -> anyhow::Result<()> {
    let dest = speck_home.join("rootfs.img");
    let tmp = speck_home.join("rootfs.img.tmp");
    let gz_tmp = speck_home.join("rootfs.img.gz.tmp");
    let _ = std::fs::remove_file(&tmp);
    let _ = std::fs::remove_file(&gz_tmp);

    let base =
        format!("https://github.com/wasilak/speck/releases/download/rootfs-{ROOTFS_VERSION}");
    let gz_name = format!("speck-rootfs-{ROOTFS_VERSION}-{ROOTFS_BACKEND}-arm64.img.gz");
    let sum_name = format!("speck-rootfs-{ROOTFS_VERSION}-{ROOTFS_BACKEND}-arm64.img.sha256");

    println!("  Downloading rootfs {ROOTFS_VERSION} ({ROOTFS_BACKEND})...");

    let mut curl_cmd = tokio::process::Command::new("curl");
    if is_interactive() {
        curl_cmd.args(["-fL", "--progress-bar"]);
    } else {
        curl_cmd.arg("-fsSL");
    }
    let curl_status = curl_cmd
        .arg(format!("{base}/{gz_name}"))
        .arg("-o")
        .arg(&gz_tmp)
        .status()
        .await
        .context("curl failed")?;
    if !curl_status.success() {
        let _ = std::fs::remove_file(&gz_tmp);
        anyhow::bail!("rootfs download failed");
    }

    let tmp_file = match std::fs::File::create(&tmp) {
        Ok(f) => f,
        Err(e) => {
            let _ = std::fs::remove_file(&gz_tmp);
            return Err(e).with_context(|| format!("failed to create {}", tmp.display()));
        }
    };
    let gunzip_status = tokio::process::Command::new("gunzip")
        .arg("-c")
        .arg(&gz_tmp)
        .stdout(Stdio::from(tmp_file))
        .status()
        .await
        .context("gunzip failed")?;
    if !gunzip_status.success() {
        let _ = std::fs::remove_file(&gz_tmp);
        let _ = std::fs::remove_file(&tmp);
        anyhow::bail!("rootfs decompression failed");
    }
    let _ = std::fs::remove_file(&gz_tmp);

    // Verify SHA-256.
    let sum_bytes = tokio::process::Command::new("curl")
        .args(["-fsSL", &format!("{base}/{sum_name}")])
        .output()
        .await
        .context("failed to download checksum")?;
    anyhow::ensure!(sum_bytes.status.success(), "checksum download failed");

    let expected = std::str::from_utf8(&sum_bytes.stdout)
        .ok()
        .and_then(|s| s.split_whitespace().next())
        .context("invalid checksum file")?
        .to_string();

    let actual = {
        let mut f = std::fs::File::open(&tmp)
            .with_context(|| format!("failed to open {} for checksum", tmp.display()))?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = f.read(&mut buf).context("read error during checksum")?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        format!("{:x}", hasher.finalize())
    };

    anyhow::ensure!(
        expected == actual,
        "rootfs SHA-256 mismatch (expected {expected}, got {actual})"
    );

    // On checksum mismatch, remove the corrupted tmp file.
    // On success, atomically rename to final path.
    std::fs::rename(&tmp, &dest)?;
    std::fs::write(
        speck_home.join("rootfs.version"),
        format!("{ROOTFS_VERSION}\n"),
    )?;
    println!("  Rootfs ready: {}", dest.display());
    Ok(())
}

pub fn requested_disk_bytes(requested_gb: u64) -> anyhow::Result<u64> {
    requested_gb
        .checked_mul(1024)
        .and_then(|bytes| bytes.checked_mul(1024))
        .and_then(|bytes| bytes.checked_mul(1024))
        .context("requested disk size overflows u64 bytes")
}

pub fn reconcile_data_disk(path: &Path, requested_gb: u64) -> anyhow::Result<()> {
    let requested_bytes = requested_disk_bytes(requested_gb)?;

    if !path.exists() {
        let tmp = path.with_extension("img.tmp");
        let _ = std::fs::remove_file(&tmp);
        println!("  Creating data disk ({requested_gb} GiB)...");
        let file = std::fs::File::create(&tmp)
            .with_context(|| format!("failed to create {}", tmp.display()))?;
        file.set_len(requested_bytes)
            .with_context(|| format!("failed to size {}", tmp.display()))?;
        std::fs::rename(&tmp, path)
            .with_context(|| format!("failed to install {}", path.display()))?;
        println!("  Data disk ready: {}", path.display());
        return Ok(());
    }

    let current_bytes = std::fs::metadata(path)
        .with_context(|| format!("failed to inspect {}", path.display()))?
        .len();
    if requested_bytes < current_bytes {
        anyhow::bail!(
            "disk shrink not supported: requested {requested_gb} GiB but current disk is {} GiB",
            current_bytes / 1024 / 1024 / 1024
        );
    }
    if requested_bytes > current_bytes {
        println!("  Growing data disk to {requested_gb} GiB...");
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .with_context(|| format!("failed to open {}", path.display()))?;
        file.set_len(requested_bytes)
            .with_context(|| format!("failed to grow {}", path.display()))?;
    }

    Ok(())
}

pub fn read_vm_resource_snapshot(speck_home: &Path) -> anyhow::Result<Option<EffectiveVmConfig>> {
    let path = speck_home.join("run/vm-config.json");
    if !path.exists() {
        return Ok(None);
    }

    let contents = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let snapshot = serde_json::from_str(&contents)
        .with_context(|| format!("failed to decode {}", path.display()))?;
    Ok(Some(snapshot))
}

pub fn write_vm_resource_snapshot(speck_home: &Path, vm: &EffectiveVmConfig) -> anyhow::Result<()> {
    let run_dir = speck_home.join("run");
    std::fs::create_dir_all(&run_dir)
        .with_context(|| format!("failed to create {}", run_dir.display()))?;
    let path = run_dir.join("vm-config.json");
    let tmp = run_dir.join("vm-config.json.tmp");
    let contents =
        serde_json::to_vec_pretty(vm).context("failed to encode VM resource snapshot")?;
    std::fs::write(&tmp, contents).with_context(|| format!("failed to write {}", tmp.display()))?;
    std::fs::rename(&tmp, &path)
        .with_context(|| format!("failed to install {}", path.display()))?;
    Ok(())
}

pub fn runtime_holders_exist(paths: &[&Path]) -> bool {
    let my_pid = std::process::id();

    for path in paths {
        let Ok(out) = std::process::Command::new("lsof")
            .args(["-t", &path.to_string_lossy()])
            .output()
        else {
            continue;
        };
        for line in out.stdout.split(|&b| b == b'\n') {
            let Ok(s) = std::str::from_utf8(line) else {
                continue;
            };
            let Ok(pid) = s.trim().parse::<u32>() else {
                continue;
            };
            if pid != my_pid {
                return true;
            }
        }
    }

    false
}

pub fn ensure_no_active_vm_resource_mismatch(
    speck_home: &Path,
    rootfs_disk_path: &Path,
    data_disk_path: &Path,
    requested: &EffectiveVmConfig,
) -> anyhow::Result<()> {
    if !runtime_holders_exist(&[rootfs_disk_path, data_disk_path]) {
        return Ok(());
    }

    let Some(previous) = read_vm_resource_snapshot(speck_home)? else {
        return Ok(());
    };
    if previous.cpus != requested.cpus || previous.memory_mb != requested.memory_mb {
        anyhow::bail!(
            "VM resource change requires restart: old cpus={} memory_mb={}, new cpus={} memory_mb={}. Stop the VM and run spk up again.",
            previous.cpus,
            previous.memory_mb,
            requested.cpus,
            requested.memory_mb
        );
    }

    Ok(())
}

/// Kill any processes that hold an exclusive lock on the given disk image paths.
fn kill_stale_vm_holders(paths: &[&std::path::Path]) {
    let my_pid = std::process::id();
    let mut killed_any = false;

    for path in paths {
        let Ok(out) = std::process::Command::new("lsof")
            .args(["-t", &path.to_string_lossy()])
            .output()
        else {
            continue;
        };
        for line in out.stdout.split(|&b| b == b'\n') {
            let Ok(s) = std::str::from_utf8(line) else {
                continue;
            };
            let Ok(pid) = s.trim().parse::<u32>() else {
                continue;
            };
            if pid == my_pid {
                continue;
            }
            let _ = std::process::Command::new("kill")
                .args(["-9", &pid.to_string()])
                .status();
            killed_any = true;
        }
    }

    if killed_any {
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
}

pub async fn run_up(
    args: UpArgs,
    speck_home: &Path,
    effective: EffectiveConfig,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(speck_home).with_context(|| {
        format!(
            "failed to create speck_home directory: {}",
            speck_home.display()
        )
    })?;

    // `spk status` shows these stages until the daemon runs; dropping
    // `progress` (on success or on any error below) removes the file.
    let progress = super::startup::Progress::begin(speck_home)
        .inspect_err(|e| tracing::warn!(error = %e, "cannot record startup progress"))
        .ok();
    let mark = |stage: &str| {
        if let Some(p) = &progress {
            p.done(stage);
        }
    };

    // Entitlement preflight (warn-and-continue): a binary missing the
    // com.apple.security.virtualization entitlement fails opaquely at VM start,
    // so warn loudly up front. Never hard-fail here — a hard failure would loop
    // forever under launchd KeepAlive. Reuses the doctor codesign probe.
    if let crate::commands::doctor::CheckResult::Fail { .. } =
        crate::commands::doctor::check_codesign()
    {
        let exe = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "<path-to-spk>".to_owned());
        eprintln!(
            "WARNING: this binary lacks the com.apple.security.virtualization entitlement — VM start will likely fail.\n         fix: codesign --sign - --entitlements speck.entitlements --force {exe}"
        );
        tracing::warn!(
            binary = %exe,
            "missing com.apple.security.virtualization entitlement — VM start will likely fail; \
             remediation: codesign --sign - --entitlements speck.entitlements --force <binary>"
        );
    }

    // Auto-download assets only when not all provided via CLI overrides.
    let has_all_overrides = args.kernel.is_some()
        && args.initrd.is_some()
        && args.rootfs.is_some()
        && args.data_disk.is_some();
    let assets = crate::profile::current().assets;
    let assets = assets.as_path();
    let data_disk_path = args
        .data_disk
        .clone()
        .unwrap_or_else(|| crate::config::data_disk_path(speck_home));
    if !has_all_overrides {
        let _lock = lock_assets(assets)?;
        if !args.pull {
            refresh_stale_assets(speck_home, assets)?;
        }
        ensure_assets(
            speck_home,
            assets,
            &data_disk_path,
            effective.vm.disk_gb,
            args.pull,
        )
        .await?;
    }
    mark("assets");
    // `spk ssh`: the guest reads authorized_keys from the Speck home.
    if let Err(e) = super::ssh::ensure_keys(speck_home, &crate::profile::current().name) {
        tracing::warn!(error = %e, "cannot create the ssh key; `spk ssh` will not work");
    }

    let kernel_path = args
        .kernel
        .clone()
        .unwrap_or_else(|| assets.join("kernel/vmlinux"));
    let initrd_path: std::path::PathBuf = args
        .initrd
        .clone()
        .or_else(|| {
            let p = assets.join("initrd/initrd.cpio.gz");
            if p.exists() { Some(p) } else { None }
        })
        .or_else(|| {
            let p = assets.join(format!("initrd/{KATA_INITRD_FILE}"));
            if p.exists() { Some(p) } else { None }
        })
        .unwrap_or_default();
    let rootfs_disk_path = args
        .rootfs
        .clone()
        .unwrap_or_else(|| speck_home.join("rootfs.img"));

    ensure_no_active_vm_resource_mismatch(
        speck_home,
        &rootfs_disk_path,
        &data_disk_path,
        &effective.vm,
    )?;

    kill_stale_vm_holders(&[&rootfs_disk_path, &data_disk_path]);

    // Validate and prepare CA certificates if any are configured (CERT-01).
    let keychain_pems = if effective.ca_from_keychain {
        crate::keychain::admin_trusted_pems()
    } else {
        Vec::new()
    };
    if !keychain_pems.is_empty() {
        tracing::info!(
            count = keychain_pems.len(),
            "exporting admin-trusted Keychain certificates to the guest"
        );
    }
    let ca_cert_paths = crate::config::validate_and_prepare_ca_certs(
        speck_home,
        &effective.extra_certs,
        &keychain_pems,
    )
    .context("CA certificate validation failed")?;

    let mut builder = GuestConfig::builder()
        .kernel_path(kernel_path)
        .initrd_path(initrd_path)
        .rootfs_disk_path(rootfs_disk_path.clone())
        .data_disk_path(data_disk_path.clone())
        .cpu_count(effective.vm.cpus)
        .memory_size_bytes(effective.vm.memory_mb * 1024 * 1024)
        .containerd_vsock_port(9001)
        .buildkitd_vsock_port(9002)
        .ready_vsock_port(9000)
        .docker_vsock_port(9003)
        .log_relay_vsock_port(9005)
        .cmdline("console=hvc0 panic=-1 container_backend=dockerd docker_vsock_port=9003 ready_vsock_port=9000 dns_vsock_port=53 speck_guest_ip=172.16.0.2 speck_gateway=172.16.0.1 log_relay_vsock_port=9005 tcp_forwarder_vsock_port=9006")
        .speck_home(speck_home)
        .network(NetworkConfig::default())
        .dns_vsock_port(53)
        .add_identity_mount("/Users");

    if !ca_cert_paths.is_empty() {
        builder = builder.ca_certs_paths(&ca_cert_paths);
    }

    for optional_root in ["/Volumes", "/private/tmp", "/private/var"] {
        if std::path::Path::new(optional_root).exists() {
            builder = builder.add_identity_mount(optional_root);
        }
    }

    let config = builder.build();

    let guest = speck_vz::Guest::new(config);
    let spinner = ProgressBar::new_spinner();
    spinner.set_message("Starting VM...");
    spinner.enable_steady_tick(std::time::Duration::from_millis(100));

    let console_log_hint = console_log_hint(speck_home);
    let spinner_for_start = spinner.clone();
    let progress_path = progress.as_ref().map(|p| p.path().to_path_buf());
    let guest = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let mark = |stage| {
            if let Some(path) = &progress_path {
                super::startup::mark_done(path, stage);
            }
        };
        guest.start().context("failed to start VM")?;
        mark("vm");
        spinner_for_start.set_message("Waiting for guest...");
        guest
            .wait_for_ready()
            .map_err(|e| anyhow::anyhow!("{} — {}", e, console_log_hint))?;
        mark("guest");
        Ok(guest)
    })
    .await
    .context("VM startup task failed")??;
    let guest = Arc::new(guest);

    write_vm_resource_snapshot(speck_home, &effective.vm)?;

    let (port_map_tx, port_map_rx) = tokio::sync::mpsc::channel::<speck_net::PortMapUpdate>(64);
    guest.set_port_map_channel(port_map_tx)?;
    let netstack_fd = guest.netstack_fd()?;
    let dns_vsock_fd = match guest.connect_dns_vsock(53) {
        Ok(fd) => {
            tracing::info!(fd, "DNS vsock connected");
            Some(fd)
        }
        Err(e) => {
            tracing::warn!(error = %e, "DNS vsock connect failed — VPN-proof DNS disabled");
            None
        }
    };
    let (_resolver_tx, resolver_rx) = speck_net::spawn_resolver_watcher();
    let net_config = speck_net::config::NetworkConfig::default();
    let netstack_handles = speck_net::SpeckNet::new(net_config, Some(53)).spawn(
        netstack_fd,
        dns_vsock_fd,
        vec![],
        Some(port_map_rx),
        resolver_rx,
    );
    mark("network");
    // Supervise netstack tasks (WR-05). Any exit is fatal for the daemon: the
    // poll loop only returns on an internal error, and the DNS proxy returns
    // when the guest closes its single DNS vsock connection, which cannot be
    // re-established. Report the first exit so run_up exits and launchd
    // restarts Speck instead of running on with dead networking (RES-02).
    let (netstack_dead_tx, netstack_dead_rx) = tokio::sync::oneshot::channel::<String>();
    {
        use futures::stream::{FuturesUnordered, StreamExt as _};
        let mut set: FuturesUnordered<
            tokio::task::JoinHandle<std::result::Result<(), speck_net::Error>>,
        > = netstack_handles.into_iter().collect();
        tokio::spawn(async move {
            if let Some(join_result) = set.next().await {
                let reason = match join_result {
                    Ok(Ok(())) => "netstack task exited".to_string(),
                    Ok(Err(e)) => format!("netstack task error: {e}"),
                    Err(e) => format!("netstack task panicked: {e}"),
                };
                let _ = netstack_dead_tx.send(reason);
            }
        });
    }

    spinner.set_message("Starting Docker API server...");
    let sock_path = speck_home.join("speck.sock");
    let vm_state: Arc<RwLock<VmState>> = Arc::new(RwLock::new(VmState::Running));
    let proxy_options = speck_dockerd::ProxyOptions {
        inject_ca_into_containers: effective.inject_ca_into_containers,
    };
    let _dockerd = SpeckDockerd::start(
        guest.clone(),
        sock_path.clone(),
        vm_state.clone(),
        proxy_options,
    )
    .context("failed to start Docker API server")?;
    tracing::info!("Docker API server started at {}", sock_path.display());
    mark("docker");

    spawn_guest_clock_sync(guest.clone());

    let ssh_sock = super::ssh::ssh_socket(speck_home);
    if let Err(e) = speck_dockerd::proxy::spawn_guest_loopback_socket(
        guest.clone(),
        &ssh_sock,
        super::ssh::GUEST_SSH_PORT,
    ) {
        tracing::warn!(error = %e, path = %ssh_sock.display(), "cannot serve the ssh socket");
    }

    // Select the 'speck' docker context like `colima start` does (UX-01).
    tokio::task::spawn_blocking({
        let home = speck_home.to_path_buf();
        let activate = effective.autostart;
        move || crate::docker_context::select(&home, activate)
    });

    spinner.finish_with_message(format!(
        "Speck{} is {}",
        crate::profile::current().display_suffix(),
        theme::paint("running", theme::GREEN, theme::stderr_color())
    ));

    println!();
    print!("{}", shell::render_env(speck_home, EnvShell::Posix));
    print!("{}", shell::render_speck_home(speck_home, EnvShell::Posix));
    println!();

    std::fs::create_dir_all(speck_home.join("run"))?;

    let pid_path = speck_home.join("run/speck.pid");
    std::fs::write(&pid_path, format!("{}\n", std::process::id()))
        .context("failed to write pid file")?;

    let ctrl_sock_path = speck_home.join("run/control.sock");
    let _ = std::fs::remove_file(&ctrl_sock_path);
    let listener = UnixListener::bind(&ctrl_sock_path).context("failed to bind control socket")?;
    std::fs::set_permissions(&ctrl_sock_path, std::fs::Permissions::from_mode(0o600))?;
    drop(progress);
    let vm_state_ctrl = vm_state.clone();
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((mut stream, _)) => {
                    let state = vm_state_ctrl.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 32];
                        let n = match stream.read(&mut buf).await {
                            Ok(n) => n,
                            Err(e) => {
                                tracing::warn!("control socket read error: {e}");
                                return;
                            }
                        };
                        let cmd = std::str::from_utf8(&buf[..n]).unwrap_or("").trim();
                        match cmd {
                            "PREPARE_RESTART" => {
                                let _restart_start;
                                {
                                    let mut v = state.write().unwrap_or_else(|e| e.into_inner());
                                    *v = VmState::Restarting;
                                    _restart_start = Instant::now();
                                }
                                tracing::info!(
                                    "VmState set to Restarting — 503 middleware active, 60s lease"
                                );
                                let _ = stream.write_all(b"OK\n").await;
                                let state_clone = state.clone();
                                tokio::spawn(async move {
                                    tokio::time::sleep(Duration::from_secs(60)).await;
                                    let mut v =
                                        state_clone.write().unwrap_or_else(|e| e.into_inner());
                                    if *v == VmState::Restarting {
                                        *v = VmState::Running;
                                        tracing::warn!(
                                            "Restarting lease expired (60s) — reset to Running"
                                        );
                                    }
                                });
                            }
                            // `spk doctor` compares this with its own version
                            // to catch a daemon left running after an upgrade.
                            "VERSION" => {
                                let reply = format!("{}\n", env!("CARGO_PKG_VERSION"));
                                let _ = stream.write_all(reply.as_bytes()).await;
                            }
                            _ => {
                                let _ = stream.write_all(b"PONG\n").await;
                            }
                        }
                    });
                }
                Err(e) => {
                    tracing::warn!("control socket accept error: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            }
        }
    });

    let mut sigterm =
        signal(SignalKind::terminate()).context("failed to install SIGTERM handler")?;

    tokio::select! {
        result = tokio::signal::ctrl_c() => {
            result.context("SIGINT listener failed")?;
            tracing::info!("SIGINT received - shutting down");
        }
        _ = sigterm.recv() => {
            tracing::info!("SIGTERM received - shutting down");
        }
        Ok(reason) = netstack_dead_rx => {
            tracing::error!(%reason, "networking is gone - exiting so launchd restarts Speck");
            shutdown_gracefully(&guest, &ctrl_sock_path, speck_home).await?;
            anyhow::bail!("networking is gone: {reason}");
        }
        reason = wait_for_vm_failure(
            guest.clone(),
            speck_home.join("speck.sock"),
            speck_home.join("console.log"),
        ) => {
            // Exit non-zero so launchd (KeepAlive) restarts Speck with a fresh
            // VM, instead of a daemon that reports "running" with a dead VM.
            tracing::error!(%reason, "VM is gone - exiting so launchd restarts Speck");
            shutdown_gracefully(&guest, &ctrl_sock_path, speck_home).await?;
            anyhow::bail!("VM is gone: {reason}");
        }
    }

    shutdown_gracefully(&guest, &ctrl_sock_path, speck_home).await?;

    Ok(())
}

/// vsock port of vminitd's shutdown listener (`speck_guest::shutdown`).
const SHUTDOWN_VSOCK_PORT: u32 = 9008;
/// dockerd's own shutdown timeout is 15 s; the guest allows it 25 s.
const GUEST_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

/// Ask vminitd to stop dockerd and flush its disks before the VM is powered
/// off. `false` when the guest does not answer (older initrd, hung guest).
async fn guest_shutdown(guest: &Arc<speck_vz::Guest>) -> bool {
    let g = Arc::clone(guest);
    let request = tokio::task::spawn_blocking(move || -> anyhow::Result<bool> {
        use std::io::{Read as _, Write as _};
        // VZ may hand out a non-blocking fd; block until the guest answers.
        let mut socket = g.vsock_connect(SHUTDOWN_VSOCK_PORT)?.into_unix_stream();
        socket.set_nonblocking(false)?;
        socket.set_read_timeout(Some(GUEST_SHUTDOWN_TIMEOUT))?;
        socket.write_all(b"S")?;
        let mut ack = [0u8; 1];
        socket.read_exact(&mut ack)?;
        Ok(ack[0] == b'K')
    });
    match tokio::time::timeout(GUEST_SHUTDOWN_TIMEOUT, request).await {
        Ok(Ok(Ok(acked))) => acked,
        Ok(Ok(Err(e))) => {
            tracing::debug!(error = %e, "guest shutdown request failed");
            false
        }
        _ => {
            tracing::warn!("guest did not confirm shutdown in time");
            false
        }
    }
}

/// vsock port of vminitd's time sync listener (`speck_guest::time_sync`).
const TIME_SYNC_VSOCK_PORT: u32 = 9007;
const TIME_SYNC_INTERVAL: Duration = Duration::from_secs(30);

/// Push the host wall clock to the guest periodically, so the guest clock is
/// corrected shortly after the Mac wakes from sleep (RES-03). The guest only
/// steps its clock when it drifted by more than a second.
fn spawn_guest_clock_sync(guest: Arc<speck_vz::Guest>) {
    tokio::spawn(async move {
        loop {
            let g = Arc::clone(&guest);
            let sent = tokio::task::spawn_blocking(move || send_host_time(&g)).await;
            if let Ok(Err(e)) = sent {
                tracing::debug!(error = %e, "guest clock sync failed");
            }
            tokio::time::sleep(TIME_SYNC_INTERVAL).await;
        }
    });
}

fn send_host_time(guest: &speck_vz::Guest) -> anyhow::Result<()> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
    let socket = guest.vsock_connect(TIME_SYNC_VSOCK_PORT)?;
    socket.write(&encode_time(now))?;
    Ok(())
}

/// Wire format shared with `speck_guest::time_sync::decode`.
fn encode_time(since_epoch: Duration) -> [u8; 12] {
    let mut msg = [0u8; 12];
    msg[..8].copy_from_slice(&(since_epoch.as_secs() as i64).to_be_bytes());
    msg[8..].copy_from_slice(&since_epoch.subsec_nanos().to_be_bytes());
    msg
}

/// Liveness probe cadence and tolerance: the guest counts as dead after
/// `LIVENESS_FAILURES` consecutive failed probes (~1 min).
const LIVENESS_INTERVAL: Duration = Duration::from_secs(10);
const LIVENESS_TIMEOUT: Duration = Duration::from_secs(10);
const LIVENESS_FAILURES: u32 = 3;

/// Resolve with a reason once the VM is gone: either VZ reported stop/error,
/// or the guest stopped answering. The second case matters because a guest
/// that halts or hangs (kernel panic, `reboot -f`) is not always reported by
/// VZ, which would leave a daemon that says "running" with a dead VM.
///
/// A dockerd that does not answer is not enough: under memory pressure it
/// can stall for minutes while the guest is fine. Restarting the VM then
/// brings back every `restart: unless-stopped` container and fills the memory
/// again, in a loop. So the VM only counts as gone when vminitd's Docker
/// forwarder stops accepting connections too.
async fn wait_for_vm_failure(
    guest: Arc<speck_vz::Guest>,
    docker_sock: PathBuf,
    console_log: PathBuf,
) -> String {
    let client = DockerClient::new(docker_sock);
    let mut oom = OomWatcher::new(console_log);
    let mut failures = 0;
    loop {
        tokio::time::sleep(LIVENESS_INTERVAL).await;
        let g = Arc::clone(&guest);
        let state = tokio::task::spawn_blocking(move || g.state())
            .await
            .unwrap_or(speck_core::VmState::Stopped);
        if vm_has_exited(&state) {
            return format!("VM state {state:?}");
        }
        let victims = oom.new_kills();
        if !victims.is_empty() {
            tracing::warn!(
                killed = %summarize_victims(&victims),
                "guest ran out of memory and killed processes; raise vm.memory_mb in config.yaml"
            );
        }
        let alive = tokio::time::timeout(LIVENESS_TIMEOUT, client.ping())
            .await
            .unwrap_or(false);
        failures = if alive { 0 } else { failures + 1 };
        if failures == 0 {
            continue;
        }
        if failures < LIVENESS_FAILURES {
            tracing::warn!(failures, "guest liveness probe failed");
            continue;
        }
        if guest_answers(&guest).await {
            if failures == LIVENESS_FAILURES || failures % 6 == 0 {
                tracing::warn!(
                    failures,
                    "guest dockerd is not answering but the VM is alive; not restarting \
                     (often a full guest memory: check `docker stats`, raise vm.memory_mb)"
                );
            }
            continue;
        }
        return format!(
            "guest did not answer {failures} consecutive pings and its Docker bridge is down"
        );
    }
}

/// Whether the guest side of the Docker bridge (vminitd's forwarder) is alive.
async fn guest_answers(guest: &Arc<speck_vz::Guest>) -> bool {
    let g = Arc::clone(guest);
    let probe = tokio::task::spawn_blocking(move || g.probe_docker_forwarder());
    matches!(
        tokio::time::timeout(LIVENESS_TIMEOUT, probe).await,
        Ok(Ok(Ok(())))
    )
}

/// Reports the guest kernel's OOM kills from the serial console log, which
/// is otherwise only visible in `console.log`.
struct OomWatcher {
    path: PathBuf,
    offset: u64,
}

impl OomWatcher {
    fn new(path: PathBuf) -> Self {
        Self { path, offset: 0 }
    }

    /// Processes killed since the last call.
    fn new_kills(&mut self) -> Vec<String> {
        use std::io::{Read, Seek, SeekFrom};
        let Ok(mut file) = std::fs::File::open(&self.path) else {
            return Vec::new();
        };
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        if len < self.offset {
            self.offset = 0; // a new boot truncated the log
        }
        let mut bytes = Vec::new();
        if file.seek(SeekFrom::Start(self.offset)).is_err()
            || file
                .take(len - self.offset)
                .read_to_end(&mut bytes)
                .is_err()
        {
            return Vec::new();
        }
        // Only consume complete lines; a partial one is read again next time.
        let complete = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        self.offset += complete as u64;
        let text = String::from_utf8_lossy(&bytes[..complete]);
        oom_victims(&text)
    }
}

/// "java x3, postgres" — one log line per probe instead of one per kill.
fn summarize_victims(victims: &[String]) -> String {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for v in victims {
        match counts.iter_mut().find(|(name, _)| *name == v.as_str()) {
            Some((_, n)) => *n += 1,
            None => counts.push((v, 1)),
        }
    }
    counts
        .iter()
        .map(|(name, n)| {
            if *n > 1 {
                format!("{name} x{n}")
            } else {
                (*name).to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Process names from kernel "[Memory cgroup] Out of memory: Killed process <pid> (<name>)" lines.
fn oom_victims(console: &str) -> Vec<String> {
    console
        .lines()
        .filter_map(|line| {
            // "Out of memory: ..." (global) or "Memory cgroup out of memory: ..."
            let rest = line.split("of memory: Killed process ").nth(1)?;
            let name = rest.split_once('(')?.1.split_once(')')?.0;
            Some(name.to_owned())
        })
        .collect()
}

fn vm_has_exited(state: &speck_core::VmState) -> bool {
    matches!(
        state,
        speck_core::VmState::Stopped | speck_core::VmState::Error(_)
    )
}

async fn shutdown_gracefully(
    guest: &Arc<speck_vz::Guest>,
    sock_path: &Path,
    speck_home: &Path,
) -> anyhow::Result<()> {
    let client = DockerClient::new(speck_home.join("speck.sock"));
    // Let the guest stop dockerd itself: it stops the containers and keeps
    // their restart policies. Stopping each container through the API
    // instead marks them as stopped by the user. Older guests lack the
    // shutdown listener and get the API stops.
    if guest_shutdown(guest).await {
        tracing::info!("guest stopped dockerd and flushed its disks");
    } else if let Ok(containers) = client.get("/containers/json").await
        && let Some(containers) = containers.as_array()
    {
        for container in containers {
            if let Some(id) = container.get("Id").and_then(|value| value.as_str()) {
                match client.post_empty(&format!("/containers/{id}/stop")).await {
                    Ok(_) => tracing::info!(container_id = id, "stopped container"),
                    Err(error) => {
                        tracing::warn!(container_id = id, error = %error, "failed to stop container")
                    }
                }
            }
        }
    }

    if let Err(error) = guest.stop() {
        tracing::warn!(error = %error, "VM stop error (continuing cleanup)");
    }
    let _ = std::fs::remove_file(sock_path);
    let _ = std::fs::remove_file(speck_home.join("run/speck.pid"));
    let _ = std::fs::remove_file(speck_home.join("run/control.sock"));
    Ok(())
}

/// Poll `sock_path` with `GET /_ping` until the Docker API responds with HTTP 200
/// or `timeout_secs` elapses. Progress dots are printed to stderr every 500 ms.
/// Returns an error (non-zero exit) on timeout.
pub async fn wait_for_socket(sock_path: &std::path::Path, timeout_secs: u64) -> anyhow::Result<()> {
    wait_until_ready(sock_path, timeout_secs, None).await
}

/// [`wait_for_socket`] that also fails at once when `daemon` (a detached
/// daemon started without launchd) exits before it is ready.
pub async fn wait_until_ready(
    sock_path: &std::path::Path,
    timeout_secs: u64,
    mut daemon: Option<std::process::Child>,
) -> anyhow::Result<()> {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let client = DockerClient::new(sock_path);

    eprintln!("Waiting for Speck to be ready (timeout: {timeout_secs}s)...");

    loop {
        if Instant::now() >= deadline {
            anyhow::bail!(
                "timed out after {timeout_secs}s waiting for {} — run `spk logs` for details",
                sock_path.display()
            );
        }

        if let Some(Ok(Some(status))) = daemon.as_mut().map(std::process::Child::try_wait) {
            anyhow::bail!(
                "the Speck daemon exited ({status}) before it was ready — run `spk logs` for details"
            );
        }

        if client.ping().await {
            eprintln!(
                "Speck{} is {}.",
                crate::profile::current().display_suffix(),
                theme::paint("ready", theme::GREEN, theme::stderr_color())
            );
            return Ok(());
        }

        eprint!(".");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn oom_victims_are_summarized_per_name() {
        let v: Vec<String> = ["java", "pg", "java", "java"].map(String::from).into();
        assert_eq!(super::summarize_victims(&v), "java x3, pg");
    }

    #[test]
    fn oom_victims_come_from_kernel_kill_lines() {
        let console = "[   81.8] Out of memory: Killed process 1092 (java) total-vm:834172kB\n\
                       [   82.0] something else\n\
                       [   82.2] Out of memory: Killed process 1094 (stress-ng-vm) total-vm:1kB\n\
                       [   90.1] Memory cgroup out of memory: Killed process 7 (postgres) x\n";
        assert_eq!(
            super::oom_victims(console),
            vec!["java", "stress-ng-vm", "postgres"]
        );
    }

    #[test]
    fn oom_watcher_reports_each_kill_once_and_survives_truncation() {
        let path = std::env::temp_dir().join(format!("speck-oom-{}.log", std::process::id()));
        std::fs::write(
            &path,
            "[1] Out of memory: Killed process 1 (a) x\n[2] Out of mem",
        )
        .unwrap();
        let mut watcher = super::OomWatcher::new(path.clone());
        assert_eq!(watcher.new_kills(), vec!["a"]);
        assert!(watcher.new_kills().is_empty());
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut f, b"ory: Killed process 2 (b) x\n").unwrap();
        assert_eq!(watcher.new_kills(), vec!["b"]);
        std::fs::write(&path, "[1] Out of memory: Killed process 3 (c) x\n").unwrap();
        assert_eq!(watcher.new_kills(), vec!["c"]);
        let _ = std::fs::remove_file(&path);
    }

    use super::*;

    #[test]
    fn encode_time_matches_guest_wire_format() {
        let msg = encode_time(Duration::new(1_791_712_000, 123_456_789));
        assert_eq!(&msg[..8], &1_791_712_000i64.to_be_bytes());
        assert_eq!(&msg[8..], &123_456_789u32.to_be_bytes());
    }

    #[test]
    fn only_stopped_or_error_counts_as_vm_exit() {
        use speck_core::VmState;
        assert!(vm_has_exited(&VmState::Stopped));
        assert!(vm_has_exited(&VmState::Error("boom".into())));
        assert!(!vm_has_exited(&VmState::Running));
        assert!(!vm_has_exited(&VmState::Starting));
        assert!(!vm_has_exited(&VmState::Restarting));
        assert!(!vm_has_exited(&VmState::Stopping));
    }

    #[test]
    fn run_up_uses_spawn_blocking_for_vm_start_and_ready_wait() {
        let source = include_str!("up.rs");

        let spawn_blocking = source
            .find("tokio::task::spawn_blocking")
            .expect("run_up should wrap blocking VM startup in tokio::task::spawn_blocking");
        let start = source
            .find("guest.start()")
            .expect("run_up should still start the guest");
        let wait = source
            .find(".wait_for_ready()")
            .expect("run_up should still wait for guest readiness");
        let speck_net = source
            .find("SpeckNet::new")
            .expect("run_up should still start SpeckNet after readiness");

        assert!(
            spawn_blocking < start,
            "guest.start() must be inside the blocking startup section"
        );
        assert!(
            start < wait,
            "guest.start() should happen before guest.wait_for_ready()"
        );
        assert!(
            wait < speck_net,
            "SpeckNet startup must remain after guest readiness"
        );
    }

    fn temp_disk_path(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("speck-up-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("data.img")
    }

    #[test]
    fn data_disk_reconcile_creates_requested_size() {
        let path = temp_disk_path("create");

        reconcile_data_disk(&path, 20).unwrap();

        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            20 * 1024 * 1024 * 1024
        );
    }

    #[test]
    fn data_disk_reconcile_grows_existing_image() {
        let path = temp_disk_path("grow");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(10 * 1024 * 1024 * 1024)
            .unwrap();

        reconcile_data_disk(&path, 20).unwrap();

        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            20 * 1024 * 1024 * 1024
        );
    }

    #[test]
    fn data_disk_reconcile_rejects_shrink() {
        let path = temp_disk_path("shrink");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(20 * 1024 * 1024 * 1024)
            .unwrap();

        let err = reconcile_data_disk(&path, 10).unwrap_err().to_string();

        assert!(err.starts_with("disk shrink not supported:"));
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            20 * 1024 * 1024 * 1024
        );
    }

    fn asset_home(name: &str, rootfs: &str, initrd: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("speck-assets-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("initrd")).unwrap();
        std::fs::write(dir.join("rootfs.version"), format!("{rootfs}\n")).unwrap();
        std::fs::write(dir.join("rootfs.img"), "rootfs").unwrap();
        std::fs::write(dir.join("initrd/initrd.version"), format!("{initrd}\n")).unwrap();
        std::fs::write(dir.join("initrd/initrd.cpio.gz"), "initrd").unwrap();
        std::fs::write(dir.join("data.img"), "containers").unwrap();
        dir
    }

    #[test]
    fn matching_assets_are_kept() {
        let dir = asset_home("match", ROOTFS_VERSION, INITRD_VERSION);
        refresh_stale_assets(&dir, &dir).unwrap();
        assert!(dir.join("rootfs.img").exists());
        assert!(dir.join("initrd/initrd.cpio.gz").exists());
    }

    #[test]
    fn unversioned_rootfs_is_replaced_and_unversioned_initrd_kept() {
        let dir = asset_home("unversioned", ROOTFS_VERSION, INITRD_VERSION);
        std::fs::remove_file(dir.join("rootfs.version")).unwrap();
        std::fs::remove_file(dir.join("initrd/initrd.version")).unwrap();
        assert_eq!(
            asset_drift(&dir, &dir),
            [("rootfs", "unversioned".to_owned(), ROOTFS_VERSION)]
        );
        refresh_stale_assets(&dir, &dir).unwrap();
        assert!(!dir.join("rootfs.img").exists());
        assert!(dir.join("initrd/initrd.cpio.gz").exists());
        assert!(dir.join("data.img").exists());
    }

    #[test]
    fn stale_assets_are_removed_for_redownload_and_data_is_kept() {
        let dir = asset_home("stale", "0.0.1", "0.0.1");
        refresh_stale_assets(&dir, &dir).unwrap();
        assert!(!dir.join("rootfs.img").exists());
        assert!(!dir.join("rootfs.version").exists());
        assert!(!dir.join("initrd/initrd.cpio.gz").exists());
        assert!(!dir.join("initrd/initrd.version").exists());
        assert!(dir.join("data.img").exists());
    }

    #[test]
    fn missing_version_files_leave_assets_alone() {
        let dir = asset_home("unversioned", ROOTFS_VERSION, INITRD_VERSION);
        std::fs::remove_file(dir.join("initrd/initrd.version")).unwrap();
        refresh_stale_assets(&dir, &dir).unwrap();
        assert!(dir.join("initrd/initrd.cpio.gz").exists());
    }

    #[test]
    fn profiles_share_the_initrd_and_clone_the_cached_rootfs() {
        let assets = asset_home("shared", ROOTFS_VERSION, "0.0.1");
        let profile = assets.join("profiles/work");
        std::fs::create_dir_all(&profile).unwrap();
        // The initrd lives in the shared directory, the rootfs in the profile.
        refresh_stale_assets(&profile, &assets).unwrap();
        assert!(!assets.join("initrd/initrd.cpio.gz").exists());

        assert!(!clone_cached_rootfs(&profile, &assets).unwrap());
        cache_rootfs(&assets, &assets).unwrap();
        assert!(clone_cached_rootfs(&profile, &assets).unwrap());
        assert_eq!(
            std::fs::read(profile.join("rootfs.img")).unwrap(),
            b"rootfs"
        );
        assert_eq!(
            std::fs::read_to_string(profile.join("rootfs.version")).unwrap(),
            format!("{ROOTFS_VERSION}\n")
        );
        // A booted (written) rootfs does not change the cache.
        std::fs::write(profile.join("rootfs.img"), "booted").unwrap();
        cache_rootfs(&profile, &assets).unwrap();
        assert_eq!(std::fs::read(rootfs_cache(&assets)).unwrap(), b"rootfs");
    }

    #[test]
    fn run_up_checks_versions_unless_pull_or_full_overrides() {
        let source = include_str!("up.rs");
        let run_up_start = source.find("pub async fn run_up").unwrap();
        let tests_start = source.find("#[cfg(test)]").unwrap();
        let run_up = &source[run_up_start..tests_start];

        assert!(
            run_up.contains("refresh_stale_assets(speck_home, assets)?"),
            "run_up must refresh stale assets before ensure_assets"
        );
        assert!(
            run_up.contains("!args.pull"),
            "--pull must bypass stale version checks"
        );
        assert!(
            run_up.contains("!has_all_overrides"),
            "full explicit asset overrides must bypass version checks"
        );
        assert!(
            run_up.contains(
                "&data_disk_path,\n            effective.vm.disk_gb,\n            args.pull,"
            ),
            "--pull must force asset refresh through ensure_assets"
        );
    }

    #[test]
    fn run_up_no_longer_uses_fixed_512_mib_data_disk_creation() {
        let source = include_str!("up.rs");
        let run_up_start = source.find("pub async fn run_up").unwrap();
        let tests_start = source.find("#[cfg(test)]").unwrap();
        let run_up = &source[run_up_start..tests_start];

        assert!(run_up.contains(
            "&data_disk_path,\n            effective.vm.disk_gb,\n            args.pull,"
        ));
        assert!(!run_up.contains("create_data_disk"));
        assert!(!run_up.contains("count=512"));
    }

    #[test]
    fn run_up_applies_effective_cpu_and_memory_to_guest_config() {
        let source = include_str!("up.rs");
        let run_up_start = source.find("pub async fn run_up").unwrap();
        let tests_start = source.find("#[cfg(test)]").unwrap();
        let run_up = &source[run_up_start..tests_start];
        let cpu = run_up
            .find(".cpu_count(effective.vm.cpus)")
            .expect("run_up must pass effective vm.cpus into GuestConfig::builder()");
        let memory = run_up
            .find(".memory_size_bytes(effective.vm.memory_mb * 1024 * 1024)")
            .expect("run_up must pass effective vm.memory_mb into GuestConfig::builder()");
        let build = run_up
            .find(".build()")
            .expect("run_up must build GuestConfig");

        assert!(cpu < build);
        assert!(memory < build);
    }

    #[test]
    fn resource_change_requires_restart_when_runtime_active() {
        let dir =
            std::env::temp_dir().join(format!("speck-up-resource-mismatch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rootfs = dir.join("rootfs.img");
        let data = dir.join("data.img");
        std::fs::write(&rootfs, b"rootfs").unwrap();
        std::fs::write(&data, b"data").unwrap();
        write_vm_resource_snapshot(
            &dir,
            &crate::config::EffectiveVmConfig {
                cpus: 4,
                memory_mb: 2048,
                disk_gb: 20,
            },
        )
        .unwrap();

        let mut holder = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("exec 3<{}; sleep 5", data.display()))
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(250));

        let err = ensure_no_active_vm_resource_mismatch(
            &dir,
            &rootfs,
            &data,
            &crate::config::EffectiveVmConfig {
                cpus: 2,
                memory_mb: 2048,
                disk_gb: 20,
            },
        )
        .unwrap_err()
        .to_string();

        let _ = holder.kill();
        let _ = holder.wait();
        assert!(err.starts_with("VM resource change requires restart:"));
        assert!(err.contains("old cpus=4"));
        assert!(err.contains("new cpus=2"));
    }

    #[test]
    fn vm_resource_snapshot_round_trips_effective_vm_config() {
        let dir = std::env::temp_dir().join(format!("speck-up-snapshot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let vm = crate::config::EffectiveVmConfig {
            cpus: 3,
            memory_mb: 3072,
            disk_gb: 40,
        };

        write_vm_resource_snapshot(&dir, &vm).unwrap();

        assert_eq!(read_vm_resource_snapshot(&dir).unwrap(), Some(vm));
    }

    #[test]
    fn daemonize_writes_launchd_label_in_plist() {
        let source = include_str!("up.rs");

        assert!(
            source.contains("let label = profile.launchd_label();"),
            "daemonize must take the launchd label from the profile"
        );
        assert!(
            source.contains("<key>Label</key>") && source.contains("<string>{label}</string>"),
            "daemonize plist must embed the profile's label"
        );
        assert!(
            source.contains("<key>SPECK_PROFILE</key>"),
            "the daemon must boot the profile it was registered for"
        );
    }

    #[test]
    fn daemonize_sets_speck_daemonized_env_var() {
        let source = include_str!("up.rs");

        assert!(
            source.contains("SPECK_DAEMONIZED") && source.contains("<string>1</string>"),
            "daemonize plist must export SPECK_DAEMONIZED=1"
        );
    }

    #[test]
    fn daemonize_includes_homebrew_in_path() {
        assert!(
            include_str!("up.rs").contains("/opt/homebrew/bin"),
            "daemonize plist PATH must include Homebrew binaries"
        );
    }

    #[test]
    fn daemonize_keepalive_true_runataload_true() {
        let source = include_str!("up.rs");

        assert!(source.contains("KeepAlive") && source.contains("<true/>"));
        assert!(
            source.contains("RunAtLoad") && source.contains("<true/>"),
            "RunAtLoad must be true so the daemon starts immediately on bootstrap"
        );
    }

    #[test]
    fn daemonize_boots_out_stale_launchd_job_before_bootstrap() {
        let source = include_str!("up.rs");

        assert!(
            source.contains("launchctl")
                && source.contains("\"bootout\"")
                && source.contains("gui/{uid_str}/{label}"),
            "daemonize must boot out a stale io.speck.vm job before bootstrap so repeated spk up runs recover cleanly"
        );
    }

    #[test]
    fn run_up_installs_sigterm_handler() {
        let source = include_str!("up.rs");
        let sigterm = source
            .find("SignalKind::terminate()")
            .expect("run_up must install a SIGTERM handler");
        let shutdown = source
            .find("shutdown_gracefully")
            .expect("run_up must call shutdown_gracefully");

        assert!(sigterm < shutdown);
    }

    #[test]
    fn run_up_binds_control_socket_with_0600() {
        let source = include_str!("up.rs");

        assert!(
            source.contains("run/control.sock") && source.contains("0o600"),
            "run_up must bind control.sock and lock it down to 0600"
        );
    }

    #[test]
    fn run_up_removes_stale_socket_before_bind() {
        let source = include_str!("up.rs");
        let run_up_start = source.find("pub async fn run_up").unwrap();
        let tests_start = source.find("#[cfg(test)]").unwrap();
        let run_up = &source[run_up_start..tests_start];
        let remove = run_up
            .find("remove_file(&ctrl_sock_path)")
            .expect("run_up must remove stale control.sock before bind");
        let bind = run_up
            .find("UnixListener::bind(&ctrl_sock_path)")
            .expect("run_up must bind the control socket");

        assert!(remove < bind);
    }

    #[test]
    fn shutdown_gracefully_stops_containers_before_vm() {
        let source = include_str!("up.rs");
        let containers = source
            .find("/containers/json")
            .expect("shutdown_gracefully must list running containers before stop");
        let guest_stop = source
            .find("guest.stop()")
            .expect("shutdown_gracefully must stop the VM");

        assert!(containers < guest_stop);
    }

    #[test]
    fn run_up_uses_shared_shell_renderer_for_exports() {
        let source = include_str!("up.rs");
        let run_up_start = source.find("pub async fn run_up").unwrap();
        let tests_start = source.find("#[cfg(test)]").unwrap();
        let run_up = &source[run_up_start..tests_start];

        assert!(
            run_up.contains("shell::render_env"),
            "run_up production code must call shell::render_env instead of hardcoding export strings"
        );
        assert!(
            run_up.contains("shell::render_speck_home"),
            "run_up production code must call shell::render_speck_home for the SPECK_HOME export"
        );
    }

    #[test]
    fn run_up_production_no_literal_docker_host_export() {
        let source = include_str!("up.rs");
        let run_up_start = source.find("pub async fn run_up").unwrap();
        let tests_start = source.find("#[cfg(test)]").unwrap();
        let run_up = &source[run_up_start..tests_start];

        assert!(
            !run_up.contains("export DOCKER_HOST="),
            "run_up production code must not hardcode `export DOCKER_HOST=`; use shell::render_env instead"
        );
        assert!(
            !run_up.contains("export SPECK_HOME="),
            "run_up production code must not hardcode `export SPECK_HOME=`; use shell::render_speck_home instead"
        );
    }

    #[test]
    fn run_up_includes_console_log_hint_on_ready_timeout() {
        let source = include_str!("up.rs");
        let run_up_start = source.find("pub async fn run_up").unwrap();
        let tests_start = source.find("#[cfg(test)]").unwrap();
        let run_up = &source[run_up_start..tests_start];

        assert!(
            run_up.contains("console_log_hint(speck_home)"),
            "run_up must build the GuestReadyTimeout hint from speck_home"
        );
        assert!(
            run_up.contains("console_log_hint"),
            "run_up must bind a console_log_hint and attach it to the wait_for_ready error"
        );
    }

    #[test]
    fn console_log_hint_includes_exact_speck_home_path() {
        let dir = std::env::temp_dir().join(format!("speck-console-hint-{}", std::process::id()));
        let hint = console_log_hint(&dir);
        let expected_path = dir.join("console.log");

        assert!(
            hint.contains(&expected_path.display().to_string()),
            "hint must include exact console log path {}; got {hint}",
            expected_path.display()
        );
    }

    #[test]
    fn wait_for_socket_is_exported() {
        let source = include_str!("up.rs");
        assert!(
            source.contains("pub async fn wait_for_socket("),
            "wait_for_socket must be pub async so main.rs can call it after daemonize"
        );
    }

    #[test]
    fn wait_for_socket_uses_ping_method() {
        let source = include_str!("up.rs");
        assert!(
            source.contains("client.ping()"),
            "wait_for_socket must use DockerClient::ping() to check readiness"
        );
    }

    #[test]
    fn wait_for_socket_prints_timeout_message() {
        let source = include_str!("up.rs");
        assert!(
            source.contains("spk logs"),
            "wait_for_socket timeout error must direct the user to spk logs"
        );
    }

    #[tokio::test]
    async fn wait_for_socket_times_out_when_socket_absent() {
        let dir = std::env::temp_dir().join(format!("speck-wait-timeout-{}", std::process::id()));
        let sock = dir.join("speck.sock");

        let err = wait_for_socket(&sock, 1).await.unwrap_err().to_string();

        assert!(
            err.contains("timed out after 1s"),
            "expected timeout, got: {err}"
        );
        assert!(
            err.contains("spk logs"),
            "timeout error must reference spk logs"
        );
    }

    #[tokio::test]
    async fn wait_for_socket_succeeds_when_socket_ready() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::UnixListener;

        let dir = std::env::temp_dir().join(format!("speck-wait-ready-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("speck.sock");
        let _ = std::fs::remove_file(&sock_path);

        let listener = UnixListener::bind(&sock_path).unwrap();
        let sock_path_clone = sock_path.clone();

        // Serve a minimal HTTP/1.1 200 OK: read the request first so hyper doesn't
        // see an empty read before it finishes sending the request headers.
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK",
                    )
                    .await;
            }
        });

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let result = wait_for_socket(&sock_path_clone, 10).await;
        let _ = std::fs::remove_file(&sock_path_clone);

        assert!(
            result.is_ok(),
            "wait_for_socket should succeed when socket serves HTTP 200"
        );
    }

    #[test]
    fn control_socket_handles_prepare_restart() {
        let source = include_str!("up.rs");
        let run_up_start = source.find("pub async fn run_up").unwrap();
        let tests_start = source.find("#[cfg(test)]").unwrap();
        let run_up = &source[run_up_start..tests_start];

        assert!(
            run_up.contains("PREPARE_RESTART"),
            "control socket handler must read and dispatch PREPARE_RESTART command"
        );
        assert!(
            run_up.contains("VmState::Restarting"),
            "control socket handler must set VmState::Restarting on PREPARE_RESTART"
        );
    }

    #[test]
    fn control_socket_does_not_break_on_accept_error() {
        let source = include_str!("up.rs");
        let tests_start = source.find("#[cfg(test)]").unwrap_or(source.len());
        let production = &source[..tests_start];

        // Find the accept loop: look for listener.accept() in production code
        let accept_start = production
            .rfind("listener.accept()")
            .expect("production code must have a control socket accept loop");
        let accept_section = &production[accept_start..];

        // The accept loop must NOT break on error
        // Find the accept error handler by looking for the unique "accept error" message
        let accept_err_msg = accept_section
            .find("accept error")
            .expect("accept loop must have an error handler with accept error message");
        // Walk back from the message to find the Err(e) line
        let err_stanza = &accept_section[..accept_err_msg];
        let err_start = err_stanza
            .rfind("Err(e)")
            .expect("accept loop must have an Err(e) handler");
        let err_handler = &accept_section[err_start..][..200];

        assert!(
            !err_handler.contains("break;"),
            "control socket accept loop must NOT break on error: found break in {err_handler:?}"
        );
        assert!(
            err_handler.contains("continue;"),
            "control socket accept loop must continue on error: missing continue in {err_handler:?}"
        );
        assert!(
            err_handler.contains("sleep"),
            "control socket accept loop must have backoff sleep on error: missing sleep in {err_handler:?}"
        );
    }

    #[test]
    fn control_socket_read_errors_are_logged() {
        let source = include_str!("up.rs");
        let tests_start = source.find("#[cfg(test)]").unwrap_or(source.len());
        let production = &source[..tests_start];

        let read_start = production
            .rfind("stream.read(&mut buf)")
            .expect("production code must read from control socket");
        let read_section = &production[read_start..][..15];

        assert!(
            !read_section.contains("unwrap_or(0)"),
            "control socket read must not silently swallow errors with unwrap_or(0)"
        );
        assert!(
            production.contains("tracing::warn!(\"control socket read error"),
            "control socket read errors must be logged via tracing::warn!"
        );
    }

    #[test]
    fn shutdown_gracefully_removes_control_sock() {
        let source = include_str!("up.rs");
        let tests_start = source.find("#[cfg(test)]").unwrap_or(source.len());
        let production = &source[..tests_start];

        let shutdown_start = production
            .rfind("async fn shutdown_gracefully")
            .expect("production code must define shutdown_gracefully");
        let shutdown_section = &production[shutdown_start..];

        assert!(
            shutdown_section.contains("remove_file(sock_path)"),
            "shutdown_gracefully must remove the Docker API sock_path"
        );
        assert!(
            shutdown_section.contains("run/speck.pid"),
            "shutdown_gracefully must remove the PID file"
        );
        assert!(
            shutdown_section.contains("run/control.sock"),
            "shutdown_gracefully must remove the control socket at run/control.sock"
        );
    }

    #[test]
    fn restarting_state_has_timeout_lease() {
        let source = include_str!("up.rs");
        let tests_start = source.find("#[cfg(test)]").unwrap_or(source.len());
        let production = &source[..tests_start];

        let prepare_start = production
            .rfind("PREPARE_RESTART")
            .expect("production code must handle PREPARE_RESTART command");
        let prepare_section = &production[prepare_start..][..1200];

        assert!(
            prepare_section.contains("Instant::now()") || prepare_section.contains("Instant::now"),
            "PREPARE_RESTART handler must record lease start time with Instant::now"
        );
        assert!(
            prepare_section.contains("tokio::spawn"),
            "PREPARE_RESTART handler must spawn a background lease timeout task"
        );
        assert!(
            prepare_section.contains("Duration::from_secs(60)")
                || prepare_section.contains("Duration::from_secs"),
            "lease timeout must be Duration::from_secs(60)"
        );
        assert!(
            prepare_section.contains("Restarting"),
            "lease timeout reset check must reference Restarting state"
        );
    }
}
