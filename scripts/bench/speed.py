#!/usr/bin/env python3
"""Measure API request latency and 10,000-file bind/guest-volume copies."""
import argparse
from datetime import datetime, timezone
import json
import math
import os
from pathlib import Path
import socket
import statistics
import subprocess
import time

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("binary", type=Path, help="signed spk binary")
parser.add_argument("home", type=Path, help="existing isolated VM home under /private/tmp")
parser.add_argument("out", type=Path, help="new output directory")
parser.add_argument("--file-reps", type=int, default=5)
args = parser.parse_args()
binary, home, out = (p.resolve() for p in (args.binary, args.home, args.out))
if not home.is_relative_to(Path('/private/tmp')) or not (home / 'data.img').is_file():
    parser.error("home must be an existing isolated VM under /private/tmp")
if (home / 'run/speck.pid').exists():
    parser.error("isolated VM is already running")
if args.file_reps < 3:
    parser.error("--file-reps must be at least 3")
out.mkdir(parents=True, exist_ok=False)
env = dict(os.environ, SPECK_HOME=str(home), DOCKER_HOST=f"unix://{home}/speck.sock", NO_COLOR="1")
for key in ('SPECK_PROFILE', 'DOCKER_CONTEXT', 'SPECK_DAEMONIZED'):
    env.pop(key, None)
results = out / 'samples.ndjson'
tree = out / 'node_modules-like'
source = tree / 'pkg'
volume = 'speck-speed-source'
dest_volume = 'speck-speed-dest'
proc = None


def command(*argv, timeout=300):
    return subprocess.check_output(argv, env=env, text=True, timeout=timeout, stderr=subprocess.STDOUT).strip()


def record(metric, value, **details):
    with results.open('a') as file:
        file.write(json.dumps(dict(metric=metric, value=value, **details)) + '\n')
    print(metric, value, {key: val for key, val in details.items() if key != 'samples'}, flush=True)


def measure(metric, fn, n):
    samples = []
    for _ in range(n):
        started = time.monotonic_ns()
        fn()
        samples.append((time.monotonic_ns() - started) / 1e6)
    ordered = sorted(samples)
    record(metric, statistics.median(samples), unit='ms', p95=ordered[math.ceil(n * .95)-1], samples=samples)


def ping():
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(1)
        sock.connect(str(home / 'speck.sock'))
        sock.sendall(b'GET /_ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n')
        response = sock.recv(256)
        if not response.startswith(b'HTTP/1.1 200'):
            raise RuntimeError(f'Docker ping failed: {response!r}')


def stop():
    if proc is not None and proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=30)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def docker(*argv):
    command('docker', *argv)


def tree_setup():
    for d in range(400):
        folder = source / f'pkg{d}' / 'lib'
        folder.mkdir(parents=True)
        for f in range(25):
            (folder / f'f{f}.js').write_text(f'module.exports = {f};\n' * 40)


def copy_bind():
    docker('run', '--rm', '-v', f'{tree}:/w', 'alpine:latest',
           'sh', '-c', 'rm -rf /w/copy && cp -R /w/pkg /w/copy')


def copy_guest_volume():
    docker('run', '--rm', '-v', f'{volume}:/src:ro', '-v', f'{dest_volume}:/dst', 'alpine:latest',
           'sh', '-c', 'rm -rf /dst/copy && cp -R /src/pkg /dst/copy')


try:
    metadata = dict(utc=datetime.now(timezone.utc).isoformat(), binary=str(binary), binary_bytes=binary.stat().st_size,
                    version=command(str(binary), '--version'), home=str(home), host=[os.uname().sysname, os.uname().release, os.uname().version, os.uname().machine],
                    docker_host=env['DOCKER_HOST'], cache='existing VM disk and image cache', file_reps=args.file_reps)
    record('metadata', metadata)
    with (out / 'startup.log').open('w') as log:
        proc = subprocess.Popen([binary, 'up', '--foreground', '--cpus', '4', '--memory', '4g', '--disk', '20g', '--no-autostart'],
                                env=env, stdout=log, stderr=log)
    deadline = time.monotonic() + 300
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f'VM exited with status {proc.returncode}')
        try:
            ping()
            break
        except OSError:
            time.sleep(.05)
    else:
        raise TimeoutError('Docker API did not become ready')

    # One fresh outer Unix socket for each request. The proxy also makes a
    # fresh backend client per request; this records full per-request cost.
    measure('api_ping_fresh_socket', ping, 200)
    measure('api_version_fresh_socket', lambda: docker('version', '--format', '{{.Server.Version}}'), 100)
    docker('pull', 'alpine:latest')

    tree_setup()
    docker('volume', 'create', volume)
    docker('volume', 'create', dest_volume)
    docker('run', '--rm', '-v', f'{tree}:/src:ro', '-v', f'{volume}:/dst', 'alpine:latest',
           'sh', '-c', 'cp -R /src/pkg /dst/pkg')

    # First copy has an empty destination. Source caches may already be warm
    # from volume seeding; later repetitions measure warm filesystem caches.
    for mode, fn in (('virtiofs', copy_bind), ('guest_volume', copy_guest_volume)):
        docker('volume', 'rm', dest_volume)
        docker('volume', 'create', dest_volume)
        measure(f'{mode}_copy_first', fn, 1)
        measure(f'{mode}_copy_warm', fn, args.file_reps)
finally:
    try:
        command('docker', 'volume', 'rm', volume, dest_volume, timeout=30)
    except Exception:
        pass
    stop()
