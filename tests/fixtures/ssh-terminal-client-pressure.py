"""Check that the tmux substitute can detach while its display is blocked."""
import os
from pathlib import Path
import pty
import runpy
import select
import subprocess
import sys
import tempfile
import time

unpressured = len(sys.argv) > 1 and sys.argv[1] == "unpressured"

with tempfile.TemporaryDirectory(prefix="ssh-client-pressure-") as root:
    log = Path(root, "input")
    master, slave = pty.openpty()
    environment = dict(os.environ, FLUENT_TEST_TERMINAL_CLIENT_LOG=str(log),
                       FLUENT_TEST_TERMINAL_OUTPUT_LINES="16000",
                       FLUENT_SSH_FULLSCREEN_SIGNALS=root)
    child = subprocess.Popen(
        [sys.executable, "-I", "-S", "tests/fixtures/ssh-terminal-client.py", "control"],
        stdin=slave, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=environment,
    )
    os.close(slave)
    try:
        assert select.select([child.stdout], [], [], 5)[0], "client did not start"
        # Leave the repaint unread. An ordinary key must not block the input
        # reader in an echo write before it can process a subsequent detach.
        assert not Path(root, "pressure").exists(), "unarmed pressure receipt"
        if unpressured:
            # Consume the entire repaint, then arm the same bounded probe used
            # by the PTY driver. Elapsed time alone must never produce success.
            output = bytearray()
            deadline = time.monotonic() + 2
            while b"SSH_FULLSCREEN_PAINT_END" not in output:
                assert time.monotonic() < deadline, "producer did not drain"
                if select.select([child.stdout], [], [], 0.01)[0]:
                    output.extend(os.read(child.stdout.fileno(), 65536))
            probe = runpy.run_path("tests/fixtures/ssh-terminal-handoff.py")["wait_for_pressure"]
            try:
                probe(Path(root), "detach", "control", timeout=0.05)
            except AssertionError as error:
                assert str(error) == "display pressure deadline: control detach", str(error)
            else:
                raise AssertionError("unpressured producer was accepted")
        else:
            Path(root, "pressure-request").touch()
            deadline = time.monotonic() + 2
            while not Path(root, "pressure").exists() and time.monotonic() < deadline:
                time.sleep(0.01)
            assert Path(root, "pressure").exists(), "blocked producer did not report pressure"
        os.write(master, b"x")
        deadline = time.monotonic() + 2
        while not log.exists() and time.monotonic() < deadline:
            time.sleep(0.01)
        assert log.exists() and log.read_bytes() == b"x", "client did not receive input"
        time.sleep(0.1)
        assert child.poll() is None, "client exited before detach"
        os.write(master, b"\x02d")
        try:
            child.wait(timeout=2)
        except subprocess.TimeoutExpired:
            raise AssertionError("client could not detach without draining its display") from None
        assert child.returncode == 0, child.stderr.read().decode(errors="replace")
        assert log.read_bytes() == b"x\x02d"
        # A pipe retains queued display bytes after the writer exits, unlike
        # a macOS PTY that can discard its unread output on slave close.
        output = child.stdout.read()
        if unpressured:
            assert not Path(root, "pressure").exists()
        else:
            assert output.startswith(b"\x1b[2J\x1b[HSSH_FULLSCREEN_PAINT")
            assert b"SSH_FULLSCREEN_PAINT_END" not in output
        print("ok client receives input and detaches before display drain")
    finally:
        if child.poll() is None:
            child.kill()
        child.wait()
        child.stdout.close()
        child.stderr.close()
        os.close(master)
