"""Exercise release binaries with one synthetic subscription and a private, empty home."""
import hashlib
import http.client
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time


class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, path):
        super().__init__("localhost", timeout=15)
        self.path = str(path)

    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(self.timeout)
        self.sock.connect(self.path)


def request(sock, method, path, body=None, expected=200):
    connection = UnixHTTP(sock)
    try:
        data = None if body is None else json.dumps(body)
        connection.request(method, path, body=data, headers={"Content-Type": "application/json"})
        response = connection.getresponse()
        raw = response.read()
        assert response.status == expected, (path, response.status, raw)
        return json.loads(raw) if raw else None
    finally:
        connection.close()


def replay(directory):
    vapor, vapord = [directory.resolve() / x for x in ("vapor", "vapord")]
    with tempfile.TemporaryDirectory(prefix="trail-") as temporary:
        root = Path(temporary)
        sock = root / "v.sock"
        profile = root / "codex"
        profile.mkdir()
        (root / "other").mkdir()
        epoch = int(time.time())
        reset = epoch + 7200
        (root / "reset").write_text(str(reset))
        fake = root / "native-probe"
        fake.write_text("""#!/usr/bin/env python3
import json, os, sys, time
from pathlib import Path
assert 'app-server' in sys.argv and Path(os.environ['CODEX_HOME']).is_dir()
for line in sys.stdin:
    req = json.loads(line)
    if 'id' not in req:
        continue
    if req['method'] == 'initialize':
        result = {'userAgent':'fixture'}
    elif req['method'] == 'account/read':
        subject = 'fixture-seat' if Path(os.environ['CODEX_HOME']).name == 'codex' else 'different-seat'
        result = {'account':{'type':'chatgpt', 'id':subject, 'planType':'pro'}}
    elif req['method'] == 'account/rateLimits/read':
        result = {'rateLimits':{'primary':{'usedPercent':25,'resetsAt':int((Path(os.environ['HOME'])/'reset').read_text())}}}
    else:
        raise AssertionError(req['method'])
    print(json.dumps({'id':req['id'],'result':result}),flush=True)
""")
        fake.chmod(0o755)
        env = {"HOME": str(root), "PATH": str(Path(sys.executable).resolve().parent) + os.pathsep + os.defpath, "TRAIL_DB": str(root / "trail.db"),
               "VAPOR_CODEX_BIN": str(fake), "VAPOR_DAEMON_URL": "unix://" + str(sock)}
        daemon = subprocess.Popen([str(vapord), "--socket", str(sock), "--state",
                                   str(root / "pool.json"), "--probe-interval-secs", "0"],
                                  env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        try:
            limit = time.monotonic() + 10
            while not sock.is_socket():
                if daemon.poll() is not None or time.monotonic() > limit:
                    raise RuntimeError("fixture daemon did not start")
                time.sleep(0.01)
            hosts = request(sock, "GET", "/v1/hosts")
            assert len(hosts) == 1
            account = dict(id="codex:one", provider="codex", label="fixture", config_dir=str(profile),
                           readiness="ready", active_sessions=0, active_frontier_sessions=0, supports_images=True)
            request(sock, "POST", "/v1/accounts", account)
            key = hashlib.sha256(b"openai:fixture-seat").hexdigest()
            prior = [dict(account=key, provider="openai", bucket="primary", plan="pro", reset=reset,
                          at=epoch-(4-i)*600, used=5+i*5) for i in range(4)]
            subprocess.run([str(vapor), "trail", "meter-batch"], input=json.dumps(prior).encode(),
                           env=env, stdout=subprocess.DEVNULL, check=True, timeout=15)
            request(sock, "POST", "/v1/probe")

            def trail(*args):
                return json.loads(subprocess.check_output([str(vapor), "trail", *args], env=env, timeout=15))

            forecast = trail("forecast", "--account", key, "--fuel", "1")
            meter, = forecast["buckets"]
            assert (meter["plan"], meter["used_percent"], meter["bucket"]) == ("pro", 25, "primary")
            result = trail("advise", "--provider", "codex", "--fuel", "1", "--model", "gpt-5.4")
            assert result["model"] == "gpt-5.4"
            assert result["recommended"] is None
            assert [(c["account"], c["fit"]) for c in result["candidates"]] == [(key, "unknown")]

            # The existing meter display receives a clock estimate even when call coverage
            # is too sparse to answer a fuel budget question.
            limit = time.monotonic() + 10
            while True:
                status = subprocess.check_output([str(vapor), "pool", "status"], env=env, text=True, timeout=10)
                if "primary meter resets before projected exhaustion" in status:
                    break
                if time.monotonic() > limit:
                    raise AssertionError("pool status did not show the observed quota runway")
                time.sleep(0.05)

            lease = request(sock, "POST", "/v1/leases/acquire",
                            dict(session_id="fixture-session",host_id="local",provider="codex",
                                 tier="standard",exclude_accounts=[],allow_model_fallback=False,
                                 allow_cross_provider=False,has_queued_images=False,ttl_secs=60))
            endpoint = "/v1/trail/leases/" + str(lease["token"])
            binding = request(sock, "GET", endpoint)
            assert binding["account"] == key and binding["daemon_host"] == hosts[0]["host_id"]
            # Reconfiguring the enrollment invalidates its original lease, even after
            # the other profile has produced a valid new observation.
            account["config_dir"] = str(root / "other")
            request(sock, "POST", "/v1/accounts", account)
            assert trail("advise", "--provider", "codex", "--fuel", "1")["candidates"][0]["account"] is None
            request(sock, "POST", "/v1/probe")
            new_key = hashlib.sha256(b"openai:different-seat").hexdigest()
            assert trail("advise", "--provider", "codex", "--fuel", "1")["candidates"][0]["account"] == new_key
            request(sock, "GET", endpoint, expected=404)
            assert request(sock, "POST", "/v1/leases/release", {"token": lease["token"]})["released"]
            request(sock, "GET", endpoint, expected=404)
        finally:
            daemon.terminate()
            daemon.wait(timeout=10)
            daemon.stderr.close()
    print("Verified native meter, budget uncertainty, lease evidence and enrollment-change recovery.")


if __name__ == "__main__":
    replay(Path(sys.argv[1]) if len(sys.argv) > 1 else Path("target/debug"))
