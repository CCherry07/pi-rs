"""Reusable Unix PTY acceptance harness for pi-rs conformance tests."""
from __future__ import annotations

import codecs
import errno
import fcntl
import os
import pty
import re
import select
import signal
import struct
import termios
import time
from pathlib import Path
from typing import Callable, Optional, Sequence

try:
    import pyte  # type: ignore
except ImportError:  # pragma: no cover - optional fallback when pyte is not installed
    pyte = None

CSI_RE = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
OSC_RE = re.compile(r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)")
ESC_RE = re.compile(r"\x1b[@-Z\\-_]")


def strip_ansi(text: str) -> str:
    text = OSC_RE.sub("", text)
    text = CSI_RE.sub("", text)
    text = ESC_RE.sub("", text)
    return text


def detect_protocol_leak(raw_text: str) -> bool:
    return (
        '"type":"agent_start"' in raw_text
        or '"type":"response"' in raw_text
        or '"jsonrpc":"2.0"' in raw_text
    )


class TerminalHarness:
    """Drives a real CLI executable inside a Unix PTY and tracks terminal modes."""

    def __init__(
        self,
        argv: Sequence[str],
        cwd: Path | str,
        env: dict[str, str],
        rows: int = 24,
        cols: int = 80,
    ) -> None:
        self.argv = list(argv)
        self.cwd = str(cwd)
        self.rows = rows
        self.cols = cols
        self.raw_chunks: list[bytes] = []
        self._decoder = codecs.getincrementaldecoder("utf-8")(errors="replace")
        self._decoded = ""
        self._closed = False
        self.exit_status: Optional[int] = None

        if pyte is not None:
            self._screen = pyte.Screen(cols, rows)
            self._stream = pyte.ByteStream(self._screen)
        else:
            self._screen = None
            self._stream = None

        self.pid, self.master = pty.fork()
        if self.pid == 0:
            os.chdir(self.cwd)
            fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
            os.execve(self.argv[0], self.argv, env)
            os._exit(127)

        fcntl.ioctl(self.master, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        flags = fcntl.fcntl(self.master, fcntl.F_GETFL)
        fcntl.fcntl(self.master, fcntl.F_SETFL, flags | os.O_NONBLOCK)

    def _reply_terminal_queries(self, chunk: bytes) -> None:
        if b"\x1b[6n" in chunk:
            self.send(b"\x1b[1;1R")
        if b"\x1b]10;?" in chunk:
            self.send(b"\x1b]10;rgb:ffff/ffff/ffff\x1b\\")
        if b"\x1b]11;?" in chunk:
            self.send(b"\x1b]11;rgb:0000/0000/0000\x1b\\")

    def drain(self, timeout: float = 0.05) -> None:
        if self._closed:
            return
        deadline = time.monotonic() + timeout
        while True:
            remaining = max(0.0, deadline - time.monotonic())
            ready, _, _ = select.select([self.master], [], [], remaining)
            if not ready:
                break
            try:
                data = os.read(self.master, 65536)
            except OSError as err:
                if err.errno in (errno.EIO, errno.EAGAIN, errno.EWOULDBLOCK):
                    break
                raise
            if not data:
                break
            self.raw_chunks.append(data)
            self._decoded += self._decoder.decode(data)
            if self._stream is not None:
                self._stream.feed(data)
            self._reply_terminal_queries(data)

    def send(self, data: bytes | str) -> None:
        if self._closed:
            return
        payload = data.encode("utf-8") if isinstance(data, str) else data
        try:
            os.write(self.master, payload)
        except OSError as err:
            if err.errno not in (errno.EIO, errno.EPIPE, errno.EBADF):
                raise

    def resize(self, rows: int, cols: int) -> None:
        self.rows = rows
        self.cols = cols
        if not self._closed:
            fcntl.ioctl(self.master, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
            if self._screen is not None:
                self._screen.resize(rows, cols)
            try:
                os.kill(self.pid, signal.SIGWINCH)
            except ProcessLookupError:
                pass

    def raw_text(self) -> str:
        return self._decoded

    def screen_text(self) -> str:
        if self._screen is not None:
            return "\n".join(self._screen.display)
        return strip_ansi(self._decoded)

    def terminal_modes(self) -> dict[str, bool]:
        raw = self._decoded
        enter_alt = raw.rfind("\x1b[?1049h")
        leave_alt = raw.rfind("\x1b[?1049l")
        enter_paste = raw.rfind("\x1b[?2004h")
        leave_paste = raw.rfind("\x1b[?2004l")
        return {
            "entered_alt_screen": enter_alt >= 0,
            "left_alt_screen": leave_alt >= 0,
            "alt_screen_active": enter_alt >= 0 and enter_alt > leave_alt,
            "bracketed_paste_active": enter_paste >= 0 and enter_paste > leave_paste,
        }

    def wait_for(
        self,
        predicate: Callable[[str], bool],
        timeout: float = 10.0,
        poll: float = 0.03,
    ) -> bool:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            self.drain(poll)
            if predicate(self.screen_text()) or predicate(strip_ansi(self._decoded)):
                return True
            if self.poll_exit() is not None:
                self.drain(0.05)
                return predicate(self.screen_text()) or predicate(strip_ansi(self._decoded))
        return False

    def poll_exit(self) -> Optional[int]:
        if self.exit_status is not None:
            return self.exit_status
        try:
            pid, status = os.waitpid(self.pid, os.WNOHANG)
        except ChildProcessError:
            self.exit_status = 0
            return self.exit_status
        if pid == 0:
            return None
        if os.WIFEXITED(status):
            self.exit_status = os.WEXITSTATUS(status)
        elif os.WIFSIGNALED(status):
            self.exit_status = 128 + os.WTERMSIG(status)
        else:
            self.exit_status = status
        return self.exit_status

    def wait_exit(self, timeout: float = 8.0) -> Optional[int]:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            self.drain(0.03)
            code = self.poll_exit()
            if code is not None:
                self.drain(0.05)
                return code
        return None

    def send_signal(self, sig: int) -> None:
        try:
            os.kill(self.pid, sig)
        except ProcessLookupError:
            pass

    def close(self) -> Optional[int]:
        if self._closed:
            return self.exit_status
        code = self.poll_exit()
        if code is None:
            self.send_signal(signal.SIGTERM)
            code = self.wait_exit(timeout=3.0)
        if code is None:
            self.send_signal(signal.SIGKILL)
            code = self.wait_exit(timeout=2.0)
        self._closed = True
        try:
            os.close(self.master)
        except OSError:
            pass
        return code
