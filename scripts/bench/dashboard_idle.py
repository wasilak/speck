#!/usr/bin/env python3
"""Exercise the dashboard through a PTY and a fake Docker Unix socket."""
import argparse
import errno
import fcntl
import json
import os
from pathlib import Path
import pty
import select
import socket
import struct
import subprocess
import tempfile
import termios
import threading
import time

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('binary', type=Path)
parser.add_argument('--seconds', type=int, default=1800)
args = parser.parse_args()
binary = args.binary.resolve()
if args.seconds < 1:
    parser.error('--seconds must be positive')

rows = [
    dict(Id='aaaaaaaaaaaa1111', Names=['/alpha'], Image='alpine', State='running', Ports=[]),
    dict(Id='bbbbbbbbbbbb2222', Names=['/beta'], Image='alpine', State='running', Ports=[]),
]
state = dict(rows='two', requests=0, logs=0)
stop = threading.Event()


def respond(conn):
    with conn:
        conn.settimeout(4)
        try:
            request = b''
            while b'\r\n\r\n' not in request:
                data = conn.recv(4096)
                if not data:
                    return
                request += data
            path = request.split(b' ')[1].decode()
            state['requests'] += 1
            status = 200
            if path.startswith('/containers/json'):
                if state['rows'] == 'error':
                    status, body = 500, b'{"message":"gone"}'
                else:
                    containers = rows if state['rows'] == 'two' else rows[::-1] if state['rows'] == 'reordered' else []
                    body = json.dumps(containers).encode()
            elif path.endswith('/json'):
                body = b'{"Config":{"Tty":false}}'
            elif '/logs?' in path:
                state['logs'] += 1
                conn.sendall(b'HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Type: application/vnd.docker.raw-stream\r\n\r\n')
                marker = b'ALPHA-MARKER\n' if 'aaaa' in path else b'BETA-MARKER\n'
                while not stop.is_set():
                    frame = struct.pack('>B3xI', 1, len(marker)) + marker
                    conn.sendall(f'{len(frame):x}\r\n'.encode() + frame + b'\r\n')
                    time.sleep(.4)
                return
            else:
                body = b'OK'
            conn.sendall(f'HTTP/1.1 {status} Result\r\nContent-Length: {len(body)}\r\nConnection: close\r\n\r\n'.encode() + body)
        except OSError:
            pass


def accept(listener):
    while not stop.is_set():
        try:
            conn, _ = listener.accept()
            threading.Thread(target=respond, args=(conn,), daemon=True).start()
        except socket.timeout:
            pass
        except OSError:
            break


def drain(fd, output, seconds):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if select.select([fd], [], [], min(.2, max(0, deadline - time.monotonic())))[0]:
            try:
                data = os.read(fd, 65536)
            except OSError as err:
                if err.errno == errno.EIO:
                    return
                raise
            if not data:
                return
            output.extend(data)


def counts(pid):
    threads = subprocess.check_output(['ps', '-M', '-p', str(pid)], text=True).splitlines()
    fds = subprocess.check_output(['lsof', '-p', str(pid), '-Fn'], text=True).splitlines()
    return dict(threads=len(threads) - 1, fds=sum(line.startswith('f') and line[1:].isdigit() for line in fds),
                requests=state['requests'], log_connections=state['logs'])


with tempfile.TemporaryDirectory(prefix='spk-dashboard-', dir='/private/tmp') as path:
    listener = socket.socket(socket.AF_UNIX)
    listener.bind(str(Path(path) / 'speck.sock'))
    listener.listen(32)
    listener.settimeout(.2)
    pid, fd = pty.fork()
    if pid == 0:
        env = dict(os.environ, SPECK_HOME=path, TERM='xterm-256color', NO_COLOR='1')
        env.pop('SPECK_PROFILE', None)
        os.execve(binary, [str(binary), 'dashboard'], env)
    threading.Thread(target=accept, args=(listener,), daemon=True).start()
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack('HHHH', 24, 80, 0, 0))
    output = bytearray()
    try:
        drain(fd, output, 4)
        assert b'ALPHA-MARKER' in output, output[-1000:]
        output.clear()
        os.write(fd, b'\x1b[B')
        drain(fd, output, 3)
        assert b'BETA-MARKER' in output, output[-1000:]
        output.clear()
        state['rows'] = 'reordered'
        drain(fd, output, 3)
        state['rows'] = 'error'
        drain(fd, output, 6)
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack('HHHH', 25, 81, 0, 0))
        drain(fd, output, 2)
        assert b'stale' in output, output[-1500:]
        state['rows'] = 'empty'
        drain(fd, output, 4)
        output.clear()
        baseline = counts(pid)
        print(json.dumps(dict(phase='idle_start', **baseline)), flush=True)
        start = time.monotonic()
        remaining = args.seconds
        while remaining:
            interval = min(300, remaining)
            drain(fd, output, interval)
            observed = counts(pid)
            assert observed['threads'] == baseline['threads'] and observed['fds'] <= baseline['fds']
            print(json.dumps(dict(elapsed_s=time.monotonic() - start, **observed)), flush=True)
            output.clear()
            remaining -= interval
        os.write(fd, b'q')
        drain(fd, output, 3)
        deadline = time.monotonic() + 5
        while True:
            done, status = os.waitpid(pid, os.WNOHANG)
            if done == pid:
                break
            if time.monotonic() >= deadline:
                raise TimeoutError('dashboard did not exit after q')
            time.sleep(.02)
        assert os.waitstatus_to_exitcode(status) == 0
        assert b'\x1b[?1049l' in output
        print(json.dumps(dict(quit='success', elapsed_s=time.monotonic() - start)), flush=True)
    finally:
        stop.set()
        listener.close()
        os.close(fd)
        try:
            done, _ = os.waitpid(pid, os.WNOHANG)
            if not done:
                os.kill(pid, 15)
                os.waitpid(pid, 0)
        except (ChildProcessError, ProcessLookupError):
            pass
