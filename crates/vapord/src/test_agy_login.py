"""Exercise the provider's session-only callback with a synthetic terminal client."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

PROBE = Path(__file__).with_name("agy_login.py")
FAKE = """#!/usr/bin/env python3
import json, subprocess, sys, time
from pathlib import Path
assert sys.argv[1] == '--settings' and len(sys.argv) == 3
assert Path.cwd().name.startswith('vapor-agy-')
cmd = json.loads(sys.argv[2])['statusLine']['command']
for frame in (dict(email='untrusted@example.com'), dict(email='bad\\nname@example.org', quota={'a':{}}),
              dict(email='builder@example.org', plan_tier='Google AI Ultra', quota={'a':{}}, unrelated='private')):
    subprocess.run(cmd, shell=True, input=json.dumps(frame), text=True, check=True)
time.sleep(30)
"""

class StatusLine(unittest.TestCase):
    def test_authentication_and_quota_are_required_in_one_frame(self):
        with tempfile.TemporaryDirectory() as directory:
            binary = Path(directory) / "fake agy"
            binary.write_text(FAKE)
            binary.chmod(0o700)
            output = subprocess.check_output([sys.executable, "-I", str(PROBE), str(binary)], timeout=12)
            self.assertEqual(json.loads(output), {"email": "builder@example.org", "plan": "Google AI Ultra"})

if __name__ == "__main__":
    unittest.main()
