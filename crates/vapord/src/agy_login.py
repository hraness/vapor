"""Observe agy's session-only status line before sending any input to the terminal."""
import errno
import fcntl
import json
import os
from pathlib import Path
import pty
import select
import shlex
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time

# agy can deliver signed-out and partially populated frames during startup.
# Keep only the two display fields from a single authenticated quota frame.
CALLBACK = """
import json, os, re, sys, tempfile
try:
    frame = json.loads(sys.stdin.buffer.read(65537))
    email = frame.get('email')
    quota = frame.get('quota')
    if not (isinstance(quota, dict) and quota and isinstance(email, str) and
            len(email) <= 254 and re.fullmatch(r"[a-zA-Z0-9_.+%-]+@[a-zA-Z0-9.-]+", email)):
        sys.exit(0)
    plan = frame.get('plan_tier')
    if not isinstance(plan, str) or not re.fullmatch(r"[a-zA-Z0-9 ()_.-]{1,79}", plan):
        plan = None
    target = sys.argv[1]
    with tempfile.NamedTemporaryFile(dir=os.path.dirname(target), delete=False, mode='w') as out:
        json.dump(dict(email=email, plan=plan), out)
    os.replace(out.name, target)
except (OSError, ValueError, AttributeError):
    pass
"""


def observe(binary):
    # A new private working directory has no project settings or trusted tools.
    with tempfile.TemporaryDirectory(prefix="vapor-agy-") as directory:
        result = Path(directory) / "login"
        command = shlex.join([sys.executable, "-I", "-c", CALLBACK, str(result)])
        settings = json.dumps({"statusLine": {"enabled": True, "type": "command", "command": command}})
        env = {key: os.environ[key] for key in (
            "HOME", "PATH", "USER", "LOGNAME", "SHELL", "LANG", "LC_ALL", "TMPDIR",
            "XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS", "XDG_CONFIG_HOME", "XDG_STATE_HOME",
        ) if key in os.environ}
        env.update(TERM="xterm-256color", AGY_CLI_DISABLE_AUTO_UPDATE="true")
        master, slave = pty.openpty()
        child = None
        try:
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 100, 0, 0))
            child = subprocess.Popen([binary, "--settings", settings], cwd=directory, env=env,
                                     stdin=slave, stdout=slave, stderr=slave, start_new_session=True)
            os.close(slave)
            slave = None
            deadline = time.monotonic() + 8
            while time.monotonic() < deadline and child.poll() is None:
                if result.exists():
                    login = json.loads(result.read_text())
                    if login["plan"]:
                        return login
                if select.select([master], [], [], 0.1)[0]:
                    try:
                        if not os.read(master, 65536):
                            break
                    except OSError as error:
                        if error.errno != errno.EIO:
                            raise
                        break
            if result.exists():
                return json.loads(result.read_text())
        finally:
            if slave is not None:
                os.close(slave)
            if child is not None and child.poll() is None:
                try:
                    os.killpg(child.pid, signal.SIGTERM)
                    child.wait(timeout=1)
                except subprocess.TimeoutExpired:
                    os.killpg(child.pid, signal.SIGKILL)
                    child.wait()
                except ProcessLookupError:
                    child.wait()
            os.close(master)


if __name__ == "__main__":
    try:
        print(json.dumps(observe(sys.argv[1])))
    except (ValueError, OSError):
        sys.exit(1)
