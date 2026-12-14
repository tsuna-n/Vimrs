"""POSIX smoke test. Run python3 tests/terminal_smoke.py target/debug/vimrs-tui."""
import os
import sys
from pathlib import Path
from tempfile import TemporaryDirectory

import pexpect


def run(binary, *options):
    with TemporaryDirectory() as tmp:
        root = Path(tmp)
        env = dict(os.environ, TERM="xterm-256color", XDG_CONFIG_HOME=tmp, HOME=tmp)
        env.pop("DISPLAY", None)
        env.pop("WAYLAND_DISPLAY", None)
        source = root / "xyz.py"
        source.write_text("print('terminal-ok')\n", encoding="utf-8")
        with pexpect.spawn(str(Path(binary).resolve()), [*options, "."], cwd=tmp,
                           env=env, dimensions=(24, 90), timeout=4) as child:
            child.expect_exact(b"xyz.py")
            child.send(b"\r")
            child.expect_exact(b"print")
            child.setwinsize(16, 65)
            child.send(b"\x1b[15~")
            child.expect_exact(b"python3")
            child.send(b"\r")
            child.expect_exact(b"terminal-ok\r\n")
            child.expect_exact(b"Enter to return")
            child.send(b"\r")
            child.expect_exact(b"\x1b[?1049h")
            (root / "test_demo.py").write_text(
                "import unittest\nclass Demo(unittest.TestCase):\n"
                "    def test_ok(self): self.assertTrue(True)\n", encoding="utf-8"
            )
            for key, cmd in [(b"\x1b[17~", b"py_compile"), (b"\x1b[18~", b"discover")]:
                child.send(key)
                child.expect_exact(cmd)
                child.send(b"\r")
                if cmd == b"discover":
                    child.expect_exact(b"Ran 1 test")
                child.expect_exact(b"exit status: 0")
                child.expect_exact(b"Enter to return")
                child.send(b"\r")
                child.expect_exact(b"\x1b[?1049h")
            child.send(b"i\x1b[200~" + "# สวัสดี\n".encode() + b"\x1b[201~")
            child.sendcontrol("q")
            child.expect_exact(b"E37")
            child.sendcontrol("s")
            child.sendcontrol("q")
            child.expect_exact(b"\x1b[?1049l")
            child.expect(pexpect.EOF)
        assert child.exitstatus == 0
        assert source.read_text(encoding="utf-8").splitlines() == ["# สวัสดี", "print('terminal-ok')"]


if __name__ == "__main__":
    run(*sys.argv[1:])
