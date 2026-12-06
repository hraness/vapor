"""Run the packaged CLI, session helper and daemon with synthetic data in a real terminal."""
import errno
import fcntl
import json
import os
from pathlib import Path
import pty
import re
import select
import struct
import subprocess
import sys
import tempfile
import termios
import time


BINARIES = Path(sys.argv[1]).resolve()


def read_until(master, marker):
    deadline = time.monotonic() + 8
    received = bytearray()
    while marker not in received:
        left = deadline - time.monotonic()
        assert left > 0, ('terminal did not show', marker, bytes(received[-120:]))
        if select.select([master], [], [], left)[0]:
            received.extend(os.read(master, 16384))


def own_terminal():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


def exercise_terminal(root, env, cli):
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 35, 135, 0, 0))
    terminal = subprocess.Popen([BINARIES / 'vapor'], cwd=root, env=env,
                                stdin=slave, stdout=slave, stderr=slave, preexec_fn=own_terminal)
    os.close(slave)
    try:
        read_until(master, b'ORIGINALTITLE')
        renamed = cli('tasks', 'rename', 'session-demo', 'STREAMEDTITLE')
        assert renamed.returncode == 0, renamed.stderr
        read_until(master, b'STREAMED')
        children = subprocess.run(['pgrep', '-P', str(terminal.pid)], capture_output=True, text=True, check=True)
        helpers = {int(pid) for pid in children.stdout.split()}
        assert helpers, 'live session helper exited before terminal closed'
        os.write(master, b'\x03')
        deadline = time.monotonic() + 8
        while terminal.poll() is None:
            assert time.monotonic() < deadline, 'terminal did not shut down'
            if select.select([master], [], [], .05)[0]:
                try:
                    os.read(master, 16384)
                except OSError as error:
                    # Linux PTYs signal EIO when the slave has closed.
                    if error.errno != errno.EIO:
                        raise
        assert terminal.returncode == 0, terminal.returncode
        for pid in helpers:
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                continue
            raise AssertionError('terminal left an active helper')
    finally:
        os.close(master)
        if terminal.poll() is None:
            terminal.terminate()
            terminal.wait(timeout=6)


def qualify(root):
    plugins = root / 'plugins'
    plugins.mkdir()
    sock = root / 'v.sock'
    env = {'USERPROFILE': str(root), 'PATH': str(plugins), 'TERM': 'xterm-256color',
           'VAPOR_DAEMON_URL': 'unix://' + str(sock), 'VAPOR_AUTH_TOKEN': 'surface-test-token'}
    row = dict(id='session-demo', prompt='synthetic', title='ORIGINALTITLE', cwd='', project='Fixture',
               rex_session='', provider='codex', state='working', headline='', created_at_secs=5, updated_at_secs=5)
    (root / 'tasks.json').write_text(json.dumps([row]))
    log = root / 'daemon.log'
    with log.open('wb') as output:
        daemon = subprocess.Popen([BINARIES / 'vapord', '--socket', sock, '--listen', '127.0.0.1:0',
                                   '--state', root / 'pool.json', '--plugins-dir', plugins, '--probe-interval-secs', '0'],
                                  cwd=root, env=env, stdout=subprocess.DEVNULL, stderr=output)
    try:
        deadline = time.monotonic() + 8
        while not (address := re.search(r'listening on (http://127\.0\.0\.1:\d+)', log.read_text())):
            assert time.monotonic() < deadline and daemon.poll() is None, 'synthetic daemon unavailable'
            time.sleep(.025)

        def cli(*args, environment=env):
            return subprocess.run([BINARIES / 'vapor', *args], cwd=root, env=environment,
                                  capture_output=True, timeout=12)

        for endpoint in [env['VAPOR_DAEMON_URL'], address[1]]:
            original = cli('tasks', environment={**env, 'VAPOR_DAEMON_URL': endpoint})
            assert original.returncode == 0 and b'ORIGINALTITLE' in original.stdout, original.stderr
        denied = cli('tasks', environment={**env, 'VAPOR_AUTH_TOKEN': 'wrong'})
        assert denied.returncode != 0 and b'401' in denied.stderr and b'ORIGINALTITLE' not in denied.stdout
        exercise_terminal(root, env, cli)
    finally:
        daemon.terminate()
        daemon.wait(timeout=5)


with tempfile.TemporaryDirectory(prefix='vapor-session-') as fixture:
    qualify(Path(fixture))
print('Packaged TCP and Unix reads, live terminal events, denied bearer, and helper cleanup passed.')
