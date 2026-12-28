#!/usr/bin/env python3
"""Measure quiet TCP connections and echo latency on an isolated Speck VM."""
import argparse
import ctypes
import json
import os
from pathlib import Path
import socket
import statistics
import subprocess
import threading
import time

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("binary", type=Path)
parser.add_argument("home", type=Path)
parser.add_argument("out", type=Path)
args = parser.parse_args()
binary, home, out = (p.resolve() for p in (args.binary, args.home, args.out))
if not home.is_relative_to(Path('/private/tmp')) or not (home / 'data.img').is_file():
    parser.error("use a cached isolated VM home under /private/tmp")
if (home / 'run/speck.pid').exists():
    parser.error("isolated VM is already running")
out.mkdir(parents=True, exist_ok=False)
env = dict(os.environ, SPECK_HOME=str(home), DOCKER_HOST=f"unix://{home}/speck.sock", NO_COLOR="1")
for key in ('SPECK_PROFILE', 'DOCKER_CONTEXT', 'SPECK_DAEMONIZED'):
    env.pop(key, None)


def command(*argv):
    return subprocess.check_output(argv, env=env, text=True, timeout=60).strip()


def docker(*argv):
    return command('docker', *argv)


class Rusage(ctypes.Structure):
    _fields_ = [('uuid', ctypes.c_uint8 * 16)] + [(name, ctypes.c_uint64) for name in (
        'user_time', 'system_time', 'package_idle_wakeups', 'interrupt_wakeups',
        'pageins', 'wired', 'resident', 'footprint', 'start', 'exit')]


class Timebase(ctypes.Structure):
    _fields_ = [('numer', ctypes.c_uint32), ('denom', ctypes.c_uint32)]


timebase = Timebase()
assert ctypes.CDLL('/usr/lib/libSystem.B.dylib').mach_timebase_info(ctypes.byref(timebase)) == 0
libproc = ctypes.CDLL('/usr/lib/libproc.dylib')


def usage(pid):
    pids = sorted({pid, *map(int, command('lsof', '-t', home / 'data.img').split())})
    totals = dict.fromkeys(('user_time', 'system_time', 'package_idle_wakeups', 'interrupt_wakeups', 'footprint'), 0)
    for process in pids:
        data = Rusage()
        if libproc.proc_pid_rusage(process, 0, ctypes.byref(data)) != 0:
            raise RuntimeError(f'proc_pid_rusage failed for {process}')
        for name in totals:
            totals[name] += getattr(data, name)
    return totals


listener = socket.socket()
listener.bind(('127.0.0.1', 0))
listener.listen(200)
listener.settimeout(.2)
port = listener.getsockname()[1]
peers = []
stop = threading.Event()


def echo(peer):
    with peer:
        try:
            while data := peer.recv(4096):
                peer.sendall(data)
        except OSError:
            pass


def accept():
    while not stop.is_set():
        try:
            peer, _ = listener.accept()
            peers.append(peer)
            threading.Thread(target=echo, args=(peer,), daemon=True).start()
        except socket.timeout:
            pass
        except OSError:
            break


def ready(proc):
    deadline = time.monotonic() + 120
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError('VM exited')
        try:
            with socket.socket(socket.AF_UNIX) as sock:
                sock.settimeout(.2)
                sock.connect(str(home / 'speck.sock'))
                sock.sendall(b'GET /_ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n')
                if sock.recv(256).startswith(b'HTTP/1.1 200'):
                    return
        except OSError:
            pass
        time.sleep(.1)
    raise TimeoutError('Docker readiness')


def record(value):
    with (out / 'samples.ndjson').open('a') as file:
        file.write(json.dumps(value) + '\n')
    print(value['connections'], value['cpu_percent'], value['p99_ms'], flush=True)


threading.Thread(target=accept, daemon=True).start()
with (out / 'vm.log').open('w') as log:
    proc = subprocess.Popen([binary, 'up', '--foreground', '--cpus', '4', '--memory', '4g', '--disk', '20g', '--no-autostart'], env=env, stdout=log, stderr=log)
    try:
        ready(proc)
        for count in (0, 1, 100):
            container = None
            try:
                if count:
                    code = f'import socket,time; ss=[socket.create_connection(("host.docker.internal",{port}),10) for _ in range({count})]; time.sleep(150)'
                    container = docker('run', '-d', '--pull=never', 'python:3.12-alpine', 'python', '-c', code)
                    deadline = time.monotonic() + 20
                    while len(peers) < count and time.monotonic() < deadline:
                        time.sleep(.1)
                    if len(peers) < count:
                        raise RuntimeError(f'only {len(peers)} of {count} connections accepted')
                time.sleep(5)
                start = time.monotonic()
                before = usage(proc.pid)
                time.sleep(60)
                after = usage(proc.pid)
                elapsed = time.monotonic() - start
                ticks = sum(after[name] - before[name] for name in ('user_time', 'system_time'))
                code = f'import socket,time,json; s=socket.create_connection(("host.docker.internal",{port}),5); a=[]\nfor _ in range(100):\n t=time.monotonic();s.sendall(b"x");assert s.recv(1)==b"x";a.append((time.monotonic()-t)*1000)\nprint(json.dumps(a))'
                samples = json.loads(docker('run', '--rm', '--pull=never', 'python:3.12-alpine', 'python', '-c', code))
                record(dict(connections=count, duration_s=elapsed,
                            cpu_percent=ticks * timebase.numer / timebase.denom / 1e9 / elapsed * 100,
                            interrupt_wakeups_s=(after['interrupt_wakeups'] - before['interrupt_wakeups']) / elapsed,
                            package_idle_wakeups_s=(after['package_idle_wakeups'] - before['package_idle_wakeups']) / elapsed,
                            mach_timebase=dict(numer=timebase.numer, denom=timebase.denom), raw=[before, after],
                            median_ms=statistics.median(samples), p99_ms=sorted(samples)[98], samples=samples))
            finally:
                if container:
                    docker('rm', '-f', container)
                for peer in peers:
                    peer.close()
                peers.clear()
    finally:
        stop.set()
        listener.close()
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=30)
