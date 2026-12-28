#!/usr/bin/env python3
"""Measure Speck using an isolated raw home and a signed local binary."""
import argparse
import ctypes
from datetime import datetime, timezone
import json
import math
import os
from pathlib import Path
import re
import socket
import statistics
import subprocess
import time

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("binary", type=Path)
parser.add_argument("home", type=Path)
parser.add_argument("out", type=Path)
parser.add_argument("--cached-only", action="store_true", help="reuse assets in an isolated raw home")
parser.add_argument("--resources-only", action="store_true", help="repeat the resource measurements with cached assets")
parser.add_argument("--startup-only", action="store_true", help="measure startup without the resource and speed suites")
args = parser.parse_args()
binary, home, out = (p.resolve() for p in (args.binary, args.home, args.out))
if not args.cached_only and home.exists():
    parser.error("cold run requires a new raw home")
if args.cached_only and not (home / 'data.img').is_file():
    parser.error("cached run requires a previous isolated VM disk")
if args.resources_only and not args.cached_only:
    parser.error("--resources-only requires --cached-only")
if args.resources_only and args.startup_only:
    parser.error("choose one suite")
if not home.is_relative_to(Path('/private/tmp')):
    parser.error("use an isolated home under /private/tmp")
if (home / 'run/speck.pid').exists():
    parser.error("stop the isolated instance first")
out.mkdir(parents=True, exist_ok=False)
env = dict(os.environ, SPECK_HOME=str(home), DOCKER_HOST=f"unix://{home}/speck.sock", NO_COLOR="1")
for key in ('SPECK_PROFILE', 'DOCKER_CONTEXT', 'SPECK_DAEMONIZED'):
    env.pop(key, None)
results = out / 'samples.ndjson'


def command(*argv, timeout=60):
    return subprocess.check_output(argv, env=env, text=True, timeout=timeout).strip()


def record(metric, value, **details):
    with results.open('a') as file:
        file.write(json.dumps(dict(metric=metric, value=value, **details)) + '\n')
    print(metric, value, {key: val for key, val in details.items() if key not in ('raw', 'samples')}, flush=True)


def measure(metric, fn, n):
    samples = []
    for _ in range(n):
        start = time.monotonic()
        fn()
        samples.append((time.monotonic() - start) * 1000)
    record(metric, statistics.median(samples), unit='ms', p95=sorted(samples)[math.ceil(n * .95)-1], samples=samples)


def ping():
    try:
        with socket.socket(socket.AF_UNIX) as sock:
            sock.settimeout(.1)
            sock.connect(str(home / 'speck.sock'))
            sock.sendall(b'GET /_ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n')
            return sock.recv(256).startswith(b'HTTP/1.1 200')
    except OSError:
        return False


def stage_timings(log_path, ping_time):
    # The daemon logs precise boundaries even when the progress file is
    # removed before the observer can read the last few stages.
    started = None
    previous = None
    durations = {}
    for line in log_path.read_text().splitlines():
        if 'startup timing:' not in line:
            continue
        timestamp = datetime.fromisoformat(line.split()[0].replace('Z', '+00:00'))
        if 'startup timing: begin' in line:
            started = previous = timestamp
        elif started is not None:
            match = re.search(r'stage="?([a-z]+)', line)
            if match:
                durations[match.group(1)] = (timestamp - previous).total_seconds() * 1000
                previous = timestamp
    if 'docker' in durations:
        durations['docker_ping_after_proxy'] = (ping_time - previous).total_seconds() * 1000
    return durations


def start_vm(label):
    begin = time.monotonic()
    stages = {}
    with (out / f'{label}.log').open('w') as log:
        proc = subprocess.Popen([binary, 'up', '--foreground', '--cpus', '4', '--memory', '4g', '--disk', '20g', '--no-autostart'], env=env, stdout=log, stderr=log)
    try:
        while time.monotonic() - begin < 300:
            if proc.poll() is not None:
                raise RuntimeError(f'{label}: daemon exited {proc.returncode}')
            try:
                progress = (home / 'run/startup').read_text().splitlines()[1:]
            except FileNotFoundError:
                progress = []
            for stage in progress:
                stages.setdefault(stage, (time.monotonic() - begin) * 1000)
            if (home / 'run/control.sock').exists() and ping():
                elapsed = (time.monotonic() - begin) * 1000
                ping_time = datetime.now(timezone.utc)
                record('start', elapsed, label=label, unit='ms', stage_completed_ms=stages,
                       daemon_stage_duration_ms=stage_timings(out / f'{label}.log', ping_time))
                return proc, elapsed
            time.sleep(.01)
        raise TimeoutError(label)
    except BaseException:
        stop_vm(proc)
        raise


def stop_vm(proc):
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=30)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


class Rusage(ctypes.Structure):
    # macOS SDK sys/resource.h, rusage_info_v0.
    _fields_ = [('uuid', ctypes.c_uint8 * 16)] + [(name, ctypes.c_uint64) for name in (
        'user_time', 'system_time', 'package_idle_wakeups', 'interrupt_wakeups', 'pageins', 'wired', 'resident', 'footprint', 'start', 'exit')]


def process_usage(pid):
    data = Rusage()
    if ctypes.CDLL('/usr/lib/libproc.dylib').proc_pid_rusage(pid, 0, ctypes.byref(data)) != 0:
        raise RuntimeError(f'proc_pid_rusage failed for {pid}')
    return {name: getattr(data, name) for name, _ in data._fields_ if name != 'uuid'}


def usage(pid):
    # The VZ XPC process owns the disk and guest memory. Include it with
    # the CLI process, following the runtime adapter's PID discovery.
    pids = sorted({pid, *map(int, command('lsof', '-t', home / 'data.img').split())})
    counters = {str(p): process_usage(p) for p in pids}
    totals = {name: sum(data[name] for data in counters.values()) for name in (
        'package_idle_wakeups', 'interrupt_wakeups', 'footprint')}
    cpu_seconds = 0
    for p in pids:
        elapsed = 0
        for field in command('ps', '-o', 'time=', '-p', str(p)).split(':'):
            elapsed = elapsed * 60 + float(field)
        cpu_seconds += elapsed
    return dict(totals, cpu_seconds=cpu_seconds, processes=counters)


def docker(*argv, timeout=600):
    return command('docker', *argv, timeout=timeout)


record('metadata', dict(version=command(binary, '--version'), signed_bytes=binary.stat().st_size, sha256=command('shasum', '-a', '256', binary), hardware=command('sysctl', '-n', 'hw.model', 'hw.memsize', 'hw.ncpu'), os=command('sw_vers'), profile=str(home), cpus=4, memory_mib=4096, disk_gib=20, cache='existing' if args.cached_only else 'empty'))
proc = None
try:
    if not args.cached_only:
        proc, _ = start_vm('first-download')
        stop_vm(proc)
    starts = []
    count = 1 if args.resources_only else 30
    for i in range(count):
        proc, elapsed = start_vm(f'cached-{i+1:02d}')
        starts.append(elapsed)
        if i < count - 1:
            stop_vm(proc)
    if not args.resources_only:
        record('cached_start_summary', statistics.median(starts), unit='ms', p95=sorted(starts)[28], samples=starts)
    if args.startup_only:
        raise SystemExit(0)
    record('docker_version', docker('version'))
    for image in ('alpine:latest', 'python:3.12-alpine'):
        docker('pull', image)
    time.sleep(30)
    idle0 = usage(proc.pid)
    time.sleep(60)
    idle1 = usage(proc.pid)
    record('idle_cpu', (idle1['cpu_seconds']-idle0['cpu_seconds'])/60*100, unit='percent', raw=[idle0,idle1])
    record('idle_wakeups', (idle1['package_idle_wakeups']-idle0['package_idle_wakeups'])/60, unit='per second', interrupts=(idle1['interrupt_wakeups']-idle0['interrupt_wakeups'])/60)
    record('idle_memory', idle1['footprint']/2**20, unit='MiB')
    record('guest_memory', docker('run','--rm','alpine','cat','/proc/meminfo'))
    jitter = []
    for _ in range(1000):
        start = time.monotonic()
        time.sleep(.01)
        jitter.append((time.monotonic()-start-.01)*1000)
    record('idle_jitter_p99', sorted(jitter)[989], unit='ms', samples=jitter)
    docker('run','-d','--name','bench-mem','python:3.12-alpine','python3','-c','import time; b=bytearray(2*1024**3); b[::4096]=b"x"*(len(b)//4096); time.sleep(25)')
    peak = []
    for _ in range(5):
        time.sleep(4)
        peak.append(usage(proc.pid)['footprint']/2**20)
    record('load_memory', max(peak), unit='MiB', samples=peak)
    if docker('wait','bench-mem') != '0':
        raise RuntimeError('2 GiB allocation failed')
    docker('rm','bench-mem')
    time.sleep(90)
    record('after_load_memory', usage(proc.pid)['footprint']/2**20, unit='MiB')
    record('guest_memory_after_load', docker('run','--rm','alpine','cat','/proc/meminfo'))
    if args.resources_only:
        raise SystemExit(0)
    measure('run_container', lambda: docker('run','--rm','alpine','true'), 10)
    docker('run','-d','--name','bench-exec','alpine','sleep','600')
    measure('exec', lambda: docker('exec','bench-exec','true'), 20)
    docker('rm','-f','bench-exec')
    tree = out / 'tree'
    for d in range(400):
        folder = tree / f'pkg{d}' / 'lib'
        folder.mkdir(parents=True)
        for f in range(25):
            (folder / f'f{f}.js').write_text(f'module.exports = {f};\n' * 40)
    measure('bind_write_small', lambda: docker('run','--rm','-v',f'{out}:/w','alpine','sh','-c','rm -rf /w/copy && cp -r /w/tree /w/copy'), 3)
finally:
    if proc is not None:
        stop_vm(proc)
