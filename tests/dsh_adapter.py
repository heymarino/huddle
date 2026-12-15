"""Exercise the packaged DSH adapter with an offline CLI double on Unix."""
import json
import os
from pathlib import Path
import pty
import select
import subprocess
import tempfile
import time
import unittest


ADAPTER = Path(__file__).resolve().parents[1] / "huddle/hooks/huddle-dsh"


class DshAdapter(unittest.TestCase):
    def test_session_and_permissions(self):
        for mode in ("execute", "review"):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as tmp:
                home = Path(tmp)
                cli = home / "dsh"
                cli.write_text("""#!/usr/bin/env python3
from pathlib import Path
import json, sys
args = sys.argv
assert args[1:4] == ['--profile', 'headless', '--patch'] and args[5] == '--json'
assert 'tool-subagent' in Path(args[args.index('--patch') + 1]).read_text()
permission = args[args.index('--permission-mode') + 1]
prompt = sys.stdin.read()
if prompt == 'fail':
    sys.exit('private diagnostic')
if '--session-id' in args:
    assert args[args.index('--session-id') + 1] == 'example'
    prompt = 'resumed'
print(json.dumps(dict(type='final', reason=dict(kind='completed'), sessionId='example',
                      text=permission + ' ' + prompt)))
""")
                cli.chmod(0o700)
                master, slave = pty.openpty()
                self.addCleanup(os.close, master)
                self.addCleanup(os.close, slave)

                def wait_state(state):
                    deadline = time.monotonic() + 8
                    output = b""
                    while b"state=" + state + b":app=dsh" not in output:
                        remaining = deadline - time.monotonic()
                        if remaining <= 0 or not select.select([master], [], [], remaining)[0]:
                            self.fail(f"adapter timeout: {output!r}")
                        output += os.read(master, 8192)
                    self.assertNotIn(b"private diagnostic", output)

                env = {"HOME": tmp, "PATH": tmp + os.pathsep + os.environ["PATH"]}
                with subprocess.Popen([ADAPTER, mode], env=env, cwd=tmp, stdin=slave,
                                      stdout=slave, stderr=slave) as proc:
                    try:
                        wait_state(b"idle")
                        for task in [b"\x1b[200~one\ntwo\x1b[201~", b"next", b"fail"]:
                            os.write(master, task + b"\r")
                            wait_state(b"done")
                        os.write(master, b"/exit\r")
                        self.assertEqual(proc.wait(timeout=3), 0)
                    finally:
                        if proc.poll() is None:
                            proc.kill()
                log, = (home / ".local/state/huddle-dsh/turns").glob("*.jsonl")
                self.assertEqual(log.stat().st_mode & 0o077, 0)
                rows = [json.loads(line) for line in log.read_text().splitlines()]
                self.assertEqual([r["role"] for r in rows], ["user", "assistant"] * 3)
                answers = [r["message"]["content"][0]["text"] for r in rows[1::2]]
                permission = "read-only" if mode == "review" else "workspace-write"
                self.assertEqual(answers[:2], [permission + " one\ntwo", permission + " resumed"])
                self.assertTrue(answers[2].startswith("DSH_FAILED:"))
                self.assertNotIn("private diagnostic", log.read_text())


if __name__ == "__main__":
    unittest.main()
