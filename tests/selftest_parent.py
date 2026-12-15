"""Run python3 tests/selftest_parent.py target/debug/huddle on Unix. No model calls."""

import json
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time
import unittest


ROOT = Path(__file__).resolve().parents[1]
BINARY = ROOT / "target/debug/huddle"


class SelftestParent(unittest.TestCase):
    def exercise(self, backend, refuse=False, keep=False):
        with tempfile.TemporaryDirectory() as tmp, socket.socket(socket.AF_UNIX) as listener:
            root = Path(tmp)
            for cli in ("codex", "agy", "hc", "herdr"):
                path = root / cli
                path.write_text("""#!/bin/sh
echo "$@" >> "$HOME/calls"
echo '{"address":"t1","result":{"root_pane":{"pane_id":"w1:p1"}}}'
""")
                path.chmod(0o700)
            listener.bind(str(root / "huddle.sock"))
            listener.listen()
            listener.settimeout(0.1)
            requests = []
            env = dict(
                HOME=tmp, PATH=tmp, TMPDIR=tmp, HUDDLE_RUNTIME=tmp,
                HUDDLE_HERDR_SESSION="test", HUDDLE_SKILL_DIR=str(ROOT / "huddle"),
            )
            args = [BINARY, "selftest", "codex", "agy", "--backend", backend]
            if keep:
                args.append("--keep")
            deadline = time.monotonic() + 15
            with subprocess.Popen(args, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as proc:
                try:
                    while proc.poll() is None:
                        self.assertLess(time.monotonic(), deadline, "selftest timed out")
                        try:
                            conn, _ = listener.accept()
                        except socket.timeout:
                            continue
                        with conn:
                            conn.settimeout(3)
                            with conn.makefile("rb") as reader:
                                req = json.loads(reader.readline())
                            requests.append(req)
                            reply = {"ok": True, "result": {}}
                            if req["op"] == "me" and refuse:
                                reply = {"ok": False, "error": {"code": "refused", "message": "test refusal"}}
                            if req["op"] == "spawn":
                                reply["result"] = {"status": "done", "text": req["args"]["prompt"]}
                            conn.sendall(json.dumps(reply).encode() + b"\n")
                finally:
                    if proc.poll() is None:
                        proc.kill()
                output = proc.stdout.read().decode()
            ops = [r["op"] for r in requests if r["op"] in ("me", "spawn")]
            self.assertEqual(ops, ["me"] if refuse else ["me", "spawn", "spawn"], output)
            intro = next(r for r in requests if r["op"] == "me")
            self.assertEqual(intro["args"]["name"], intro["from"]["env"]["HUDDLE_ID"])
            self.assertTrue(intro["args"]["doing"].strip())
            for req in requests:
                if req["op"] == "spawn":
                    self.assertEqual(req["from"], intro["from"])
            self.assertEqual(proc.returncode, int(refuse), output)
            if refuse:
                self.assertIn("test refusal", output)
                self.assertEqual("kill" in (root / "calls").read_text(), not keep)
            self.assertEqual(bool(list(root.glob("huddle-selftest-*"))), keep)

    def test_both_backends_introduce_once_before_spawning(self):
        for backend in ("hc", "herdr"):
            with self.subTest(backend=backend):
                self.exercise(backend)

    def test_failed_introduction_cleans_up_without_spawning(self):
        for keep in (False, True):
            with self.subTest(keep=keep):
                self.exercise("hc", refuse=True, keep=keep)


if __name__ == "__main__":
    if len(sys.argv) > 1 and not sys.argv[1].startswith("-"):
        BINARY = Path(sys.argv.pop(1)).resolve()
    unittest.main()
