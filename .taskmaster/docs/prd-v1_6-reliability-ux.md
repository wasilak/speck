# Speck 1.6 — Reliable CLI, useful network diagnostics and a lighter Mac

## Product outcome

A developer should trust the exit code, see which service is ready and locate a VPN failure without restarting the VM.
Keep the CLI quiet in scripts and easy to scan in a terminal.
Use docs/speck-review.html as a visual reference. Its timings and states are examples.

## Scope and implementation rules

This is a Rust 2024 workspace for Apple Silicon macOS. The baseline is 1.5.4 plus the existing speck and spk entry points.
Both names already share one signed binary. Preserve both, the profile selection rules and the active Docker context.
Paths under commands/ refer to crates/speck-cli/src/commands/. Keep presentation inside speck-cli.
Read CLAUDE.md and .planning/PROJECT.md decisions D-21 and D-22 before touching VM or proxy code.
Keep real guest dockerd, transparent proxying, the existing middleware allowlist, MS_MOVE and eager vsock reads.
Keep 4 MiB send and receive buffers on VM boundary sockets. Never block vsock reads on a slow client.
No GUI, Kubernetes, external telemetry, new release or signing changes. No automatic VM stops.
Write a failing behavioral test before each fix. Preserve existing CLI text, fields and exit codes unless explicitly changed below.
Each task must pass cargo fmt --check, cargo clippy -- -D warnings and cargo test on macOS.
Use real Rust process tests and local Unix sockets. Do not rely on source string assertions.

## Backlog

Create exactly 14 tasks, one per numbered section in order. Start each title with the bracketed ID.
Use only the dependencies given. Keep each task concise. Reference this PRD section for full acceptance criteria.
Use Rust terminology. Avoid pseudocode, invented APIs and unrelated setup tasks.
Use these exact integer IDs in the tasks array, including every row even when a task has dependencies.

| id | title prefix | dependencies |
|---|---|---|
| 1 | [COLOR] | [] |
| 2 | [CONTEXT] | [] |
| 3 | [BUILD] | [2] |
| 4 | [RUN] | [] |
| 5 | [READY] | [1] |
| 6 | [LOGS] | [] |
| 7 | [TUI] | [1,5,6] |
| 8 | [VPN] | [1,5] |
| 9 | [BASELINE] | [] |
| 10 | [IDLE] | [9] |
| 11 | [PRESSURE] | [9] |
| 12 | [SPEED] | [9] |
| 13 | [CI] | [] |
| 14 | [VERIFY] | [3,4,7,8,10,11,12,13] |

### 1. [COLOR] Subtle terminal colors for both CLI names
High priority. No dependencies.
Reuse theme.rs, output.rs and anstream. Replace hardcoded neon RGB with restrained terminal palette accents.
Use cyan for headings and starting, green for running and success, amber for warnings and red for failures.
Keep stopped states and metadata quiet. Highlight only meaningful words. Keep labels readable without color.
Cover status, list, profile ls, ps, config, version, doctor, start and stop. Compute column widths before styling.
Disable color for non-TTY streams, NO_COLOR and TERM=dumb. Treat stdout and stderr independently.
Never add escape sequences to JSON, YAML, legacy --json, shell exports, completion, ssh-config, raw logs or container streams.
Test both names under a pseudo-terminal, in pipes and with redirected files. Compare stripped plain output and column positions.
Parse JSON and YAML directly without stripping. Assert no ANSI bytes or encoded color escapes, even with color forced.

### 2. [CONTEXT] Respect Docker build exclusions and stream the context
High priority. No dependencies.
commands/build.rs currently packs every regular file into a Vec. A local test captured skip.me despite .dockerignore.
Filter before opening files. Match Docker behavior for directory patterns, nested paths, negation, Dockerfile-specific ignores and symlinks.
Never follow links outside the context. Preserve required build files. Stream the tar with bounded buffering through docker_client.rs.
Compare captured paths with docker build fixtures. Prove excluded dummy secrets never enter the tar.
Measure peak CLI memory with 10 MiB and 1 GiB contexts. Cancel a build and verify cleanup.

### 3. [BUILD] Report build failures and preserve progress
High priority. Depends on 2.
In commands/build.rs and docker_client.rs handle HTTP errors and streamed Docker JSON records across chunk boundaries.
HTTP 500 and HTTP 200 with errorDetail currently both return success. Fail on error, truncation or disconnect.
Show the cause on stderr. Print success only after successful completion. Support the documented -t alias for --tag.
Test both failures, split records, large progress streams, cancellation and a successful tagged build.

### 4. [RUN] Preserve run and exec streams and exit codes
High priority. No dependencies.
Review commands/run.rs, exec.rs and docker_client.rs. Handle pull records, empty successful responses and attach before output is lost.
Keep stdout and stderr separate for framed streams. Preserve TTY bytes. Forward stdin and propagate the actual exit code.
Verify exit 42, distinct output markers, immediate exit, failed pull, detach, Ctrl-C and a large stream.
Compare speck and spk against the Docker CLI on an isolated profile. Leave the guest proxy contract intact.

### 5. [READY] Separate daemon liveness from Docker readiness
High priority. Depends on 1.
commands/status.rs currently reports running after connect even without PONG. Preserve the existing running field and exit contract.
Report control reply and Docker /_ping separately. Reuse start --wait semantics. Distinguish starting, stopped, degraded and ready.
Keep structured fields backward compatible. Avoid unnecessary /info and /version calls in plain list.
Use bounded concurrency across profiles and a shared timeout budget. Keep row order and current-profile markers stable.
Test silent control sockets, missing Docker, startup, restart and five healthy profiles alongside one stalled profile.

### 6. [LOGS] Make dashboard logs follow the selection
High priority. No dependencies.
In commands/dashboard.rs select by stable container ID. Follow the selected stream instead of fetching the first row once.
Decode raw TTY and multiplexed logs. Bound retained history. Cancel old streams and reject stale updates on selection changes.
Use a single input reader. Restore raw mode and alternate screen on exit, error and panic.
Test two containers, reordered rows, empty lists, a lost socket and rapid selection. After 30 idle minutes one q must exit.
Check thread and descriptor counts for growth.

### 7. [TUI] Give Speck a restrained terminal identity
Medium priority. Depends on 1, 5 and 6.
Use the small dot motif with text labels and ASCII equivalents. Show profile, API readiness, ports, selected logs and keyboard hints.
Distinguish an empty list from an API failure. Show the last refresh time for stale data.
Keep humor optional and limited to successful interactive output. No jokes in errors or machine output.
Render only on meaningful changes. Test ratatui snapshots at 80x24 and smaller widths, resize, NO_COLOR and keyboard navigation.

### 8. [VPN] Diagnose one destination across Mac, VM and container
High priority. Depends on 1 and 5.
Extend commands/doctor.rs. Preserve doctor dns host lookup. Add an explicit diagnostic for a user-selected destination.
Show separate DNS, TCP and TLS outcomes and durations for host, guest and an optional existing container.
Reuse guest_exec safely. Validate input, avoid shell interpolation, bound timeouts and label skipped checks.
Never pull an image, change routes, restart the VM or send hostnames to telemetry. Different DNS answers alone do not prove failure.
Test split DNS, lost connectivity, missing tools and certificate failure. Follow docs/manual-testing.md for WARP, Wi-Fi and wake.

### 9. [BASELINE] Measure startup, CPU, memory and latency
Medium priority. No dependencies.
Reuse scripts/bench and docs/benchmarking.md. Record hardware, versions, profile, cache state and raw samples.
Time assets, VM boot, guest init, network and Docker readiness independently using startup.rs and up.rs.
Separate first download from 30 cached starts. Record median and p95, idle CPU, wakeups, host footprint, guest use and p99 jitter.
Measure 90 seconds after a 2 GiB allocation exits. Include signed size, run, exec and a 10,000-file bind copy.
BENCHMARKS.md contains older 1.5.2 data. Establish a fresh baseline before changing performance-sensitive code.

### 10. [IDLE] Reduce wakeups without delaying traffic
Medium priority. Depends on 9.
Compare zero, one and 100 quiet connections in speck-net/src/lib.rs. Investigate the 5 ms busy and 100 ms idle timers.
Measure readiness-driven wakeups with smoltcp deadlines. Retain the current implementation unless measurements support a change.
Target under 0.5 percent of one idle core. Verify p99 latency, TLS handshakes, UDP, port publishing and egress.

### 11. [PRESSURE] Measure slow consumers and prevent resource growth
High priority. Depends on 9.
Measure queued bytes, threads, descriptors and host memory in speck-vz/src/guest.rs and speck-net/src/reorigin.rs.
Exercise 1, 10 and 100 slow streams. Check cancellation, EOF, half-close, upgrades, byte integrity and recovery after disconnect.
Keep bridge_drains_vsock_with_stalled_downstream green. Do not introduce a blocking bounded send on the vsock reader.
Document the measured tradeoff before changing buffering. Avoid balloon changes based only on guest memory counters.

### 12. [SPEED] Improve measured start, Docker loop and file sharing
Medium priority. Depends on 9.
Use stage timings to select the dominant delay. Compare VirtioFS and guest volumes for node_modules or target with warm and cold caches.
Measure per-request connections in speck-dockerd/src/proxy.rs before considering reuse. Verify upgrades and restart behavior.
Proposed median targets are cached readiness under 2 s, run under 130 ms, exec under 30 ms and file copy under 4 s.
Report changes independently. Keep only reproducible improvements without p95 or correctness regressions.

### 13. [CI] Exercise the host CLI on Apple Silicon
High priority. No dependencies.
Keep the Linux guest job. Add a macOS arm64 job for workspace formatting, clippy, tests and CLI process fixtures.
Exercise both command names, README examples, plain output and machine documents. Separate live VM tests from unprivileged CI.
Verify failures reach CI and record any runner limitations. Do not require distribution credentials.

### 14. [VERIFY] Validate the full milestone on an isolated profile
High priority. Depends on 3, 4, 7, 8, 10, 11, 12 and 13.
Run scripts/cli-smoke.sh, scripts/conformance-smoke.sh and scripts/egress-smoke.sh against a signed local build.
Verify profiles and Docker context remain intact. Repeat benchmarks and report deltas, skipped tests and open risks.
Update README examples. Cross-reference existing v1_4-daily-driver tasks 8, 12, 15 and 20 for manual corporate checks.
Record WARP transitions, sleep/wake and five working days without manual DNS repair. Leave unverified checks open.

Check that the result has exactly 14 tasks. Their id fields must be 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14.
Keep each details field under 60 words. Include the matching PRD section ID. Keep each testStrategy under 40 words.
