#!/usr/bin/env python3
"""Black-box installer upgrades against an isolated running daemon; no network."""
import hashlib
import http.client
import json
import os
from pathlib import Path
import queue
import shutil
import socket
import subprocess
import sys
import tempfile
import threading

installer, daemon_binary = map(lambda value: Path(value).resolve(), sys.argv[1:3])
cli_binary = Path(sys.argv[3]).resolve() if len(sys.argv) > 3 else None
version = subprocess.check_output([str(daemon_binary), "--version"], text=True, timeout=10).split()[1]


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def executable(path, body):
    path.write_text(body)
    path.chmod(0o755)


def request(sock, method, path, payload=None):
    connection = http.client.HTTPConnection("localhost", timeout=5)
    connection.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    connection.sock.settimeout(5)
    connection.sock.connect(str(sock))
    try:
        body = json.dumps(payload) if payload is not None else None
        connection.request(method, path, body, {"Content-Type": "application/json"})
        response = connection.getresponse()
        data = response.read()
        assert response.status == 200, (response.status, data)
        return json.loads(data)
    finally:
        connection.close()


with tempfile.TemporaryDirectory(prefix="vapor-install-test-") as temporary:
    root = Path(temporary)
    installed, tools, payload = (root / name for name in ("installed", "tools", "payload"))
    for directory in (installed, tools, payload):
        directory.mkdir()
    # Release archives ship stripped binaries. Exercise the real executable and
    # its leases while avoiding repeated packaging of test-only symbol tables.
    shipped_daemon = payload / "vapord"
    shutil.copy2(daemon_binary, shipped_daemon)
    if sys.platform.startswith("linux") and cli_binary is None:
        subprocess.run(["strip", "--strip-all", str(shipped_daemon)], check=True)
    shutil.copy2(shipped_daemon, installed / "vapord")
    executable(installed / "vapor", "#!/bin/sh\nprintf 'previous CLI\\n'\n")
    if cli_binary:
        shutil.copy2(cli_binary, payload / "vapor")
    else:
        executable(payload / "vapor", f"#!/bin/sh\nprintf 'vapor {version}\\n'\n")
    companion = "vapor-trail-0.1.1.pyz"
    (payload / companion).write_bytes(b"fixture companion")
    sentinel = installed / ".vapor-install.user-owned"
    sentinel.write_text("foreign file must survive installer cleanup")
    executable(tools / "curl", r'''#!/usr/bin/env python3
import hashlib, os, pathlib, shutil, sys, tarfile
args = sys.argv[1:]
url = next(value for value in args if value.startswith("https://"))
out = pathlib.Path(args[args.index("-o") + 1])
payload = pathlib.Path(os.environ["TEST_INSTALL_PAYLOAD"])
name = url.rsplit("/", 1)[1]
if name.endswith(".tar.gz"):
    # Immutable downloads reuse exact bytes; do not repeatedly compress a
    # large debug daemon for the identical-install and blocked-path cases.
    # Content hashes invalidate the cache when the failed-staging fixture
    # changes its CLI, retaining every installer and preservation assertion.
    daemon_stat = (payload / "vapord").stat()
    inputs = (
        hashlib.sha256((payload / "vapor").read_bytes()).hexdigest()
        + f":{daemon_stat.st_size}:{daemon_stat.st_mtime_ns}"
    )
    archive, identity = payload / name, payload / f"{name}.inputs"
    if not archive.exists() or not identity.exists() or identity.read_text() != inputs:
        directory = name.removesuffix(".tar.gz")
        # Stored gzip still exercises real extraction and checksums; release
        # compression ratio is not part of this inode/state regression.
        with tarfile.open(archive, "w:gz", compresslevel=0) as package:
            for binary in ("vapor", "vapord", "vapor-trail-0.1.1.pyz"):
                package.add(payload / binary, arcname=f"{directory}/{binary}")
        checksum = hashlib.sha256(archive.read_bytes()).hexdigest()
        (payload / "SHA256SUMS").write_text(f"{checksum}  {name}\n")
        identity.write_text(inputs)
    shutil.copyfile(archive, out)
else:
    assert name == "SHA256SUMS", name
    shutil.copyfile(payload / name, out)
''')
    environment = dict(os.environ, PATH=f"{tools}{os.pathsep}{os.environ['PATH']}",
                       VAPOR_VERSION=f"v{version}", VAPOR_INSTALL_DIR=str(installed),
                       TEST_INSTALL_PAYLOAD=str(payload))

    def install(expect_success=True, destination=installed):
        env = dict(environment, VAPOR_INSTALL_DIR=str(destination))
        result = subprocess.run(["sh", str(installer)], env=env, capture_output=True, text=True, timeout=30)
        assert (result.returncode == 0) == expect_success, (result.stdout, result.stderr)

    plugins = root / "plugins"
    plugins.mkdir()
    sock, state = root / "daemon.sock", root / "pool.json"
    with (installed / "vapor").open("rb") as old_cli, (installed / "vapord").open("rb") as old_daemon:
        original_inodes = {"vapor": os.fstat(old_cli.fileno()).st_ino,
                           "vapord": os.fstat(old_daemon.fileno()).st_ino}
        original_bytes = {"vapor": old_cli.read(), "vapord": old_daemon.read()}
        daemon = subprocess.Popen([str(installed / "vapord"), "--socket", str(sock),
                                   "--state", str(state), "--plugins-dir", str(plugins),
                                   "--probe-interval-secs", "0"],
                                  stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
        try:
            ready = queue.Queue()
            threading.Thread(target=lambda: ready.put(daemon.stderr.readline()), daemon=True).start()
            assert "listening on unix://" in ready.get(timeout=10)
            account = {"id": "claude:fixture", "label": "Installer fixture", "provider": "claude",
                       "pinned_host": None, "config_dir": None, "readiness": "ready", "usage": None,
                       "active_sessions": 0, "active_frontier_sessions": 0, "supports_images": True}
            request(sock, "POST", "/v1/accounts", account)
            lease = request(sock, "POST", "/v1/leases/acquire", {
                "session_id": "fixture-session", "host_id": "fixture-host", "provider": "claude",
                "tier": "standard", "exclude_accounts": [], "allow_model_fallback": False,
                "allow_cross_provider": False, "has_queued_images": False, "ttl_secs": 3600})
            assert lease and lease["account_id"] == account["id"]
            snapshot = request(sock, "GET", "/v1/snapshot")
            state_bytes = state.read_bytes()

            for attempt in range(2):
                before = {name: (installed / name).stat().st_ino for name in ("vapor", "vapord")}
                install()
                for name in before:
                    assert (installed / name).stat().st_ino != before[name], (name, "inode overwritten")
                    assert digest(installed / name) == digest(payload / name)
                assert daemon.poll() is None, "installer stopped the existing daemon"
                for name, stream in (("vapor", old_cli), ("vapord", old_daemon)):
                    assert os.fstat(stream.fileno()).st_ino == original_inodes[name]
                    stream.seek(0)
                    assert stream.read() == original_bytes[name], (name, "old inode changed")
                live = request(sock, "GET", "/v1/snapshot")
                assert live["leases"] == snapshot["leases"] and live["accounts"] == snapshot["accounts"]
                assert state.read_bytes() == state_bytes, "installer modified daemon state"
                assert {item.name for item in installed.iterdir()} == {"vapor", "vapord", companion, sentinel.name}

            # A failed second staging copy must publish neither binary and clean only owned stages.
            current = {name: ((installed / name).stat().st_ino, digest(installed / name))
                       for name in ("vapor", "vapord")}
            executable(payload / "vapor", "#!/bin/sh\nprintf 'must not publish\\n'\n")
            executable(tools / "cp", r'''#!/usr/bin/env python3
import pathlib, shutil, sys
source, destination = map(pathlib.Path, sys.argv[-2:])
if source.name == "vapord":
    sys.exit(23)
shutil.copyfile(source, destination)
''')
            install(expect_success=False)
            assert current == {name: ((installed / name).stat().st_ino, digest(installed / name))
                               for name in current}, "failed staging partially published an upgrade"
            assert {item.name for item in installed.iterdir()} == {"vapor", "vapord", companion, sentinel.name}
            assert sentinel.read_text() == "foreign file must survive installer cleanup"
            assert daemon.poll() is None and state.read_bytes() == state_bytes
        finally:
            if daemon.poll() is None:
                daemon.terminate()
            daemon.wait(timeout=10)
            daemon.stderr.close()
        assert daemon.returncode == 0

    # A directory (including a symlink to one) must never turn rename into a move-inside.
    (tools / "cp").unlink()
    blocked = root / "blocked"
    blocked.mkdir()
    executable(blocked / "vapor", "#!/bin/sh\nprintf 'preserve me\\n'\n")
    old_hash = digest(blocked / "vapor")
    foreign = root / "foreign-directory"
    foreign.mkdir()
    (foreign / "keep").write_text("preserve directory contents")
    (blocked / "vapord").symlink_to(foreign, target_is_directory=True)
    install(expect_success=False, destination=blocked)
    assert digest(blocked / "vapor") == old_hash
    assert (blocked / "vapord").is_symlink()
    assert {item.name for item in foreign.iterdir()} == {"keep"}
    assert {item.name for item in blocked.iterdir()} == {"vapor", "vapord"}
print("PASS: atomic replacement preserves running inode + active lease/state; same-version repeat and failed staging cleanly preserve owned paths")
