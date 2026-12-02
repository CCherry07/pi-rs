import os
import signal
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "drivers"))
from pty_driver import TerminalHarness, detect_protocol_leak  # type: ignore


class PtyDriverTests(unittest.TestCase):
    def test_captures_utf8_alt_screen_modes_resize_and_restoration(self) -> None:
        script = (
            "import signal, sys, time\n"
            "sys.stdout.write('\\x1b[?1049h\\x1b[?2004hREADY_你好🚀\\n')\n"
            "sys.stdout.flush()\n"
            "def on_term(*_):\n"
            "  sys.stdout.write('\\x1b[?2004l\\x1b[?1049lRESTORED\\n')\n"
            "  sys.stdout.flush()\n"
            "  sys.exit(0)\n"
            "signal.signal(signal.SIGTERM, on_term)\n"
            "time.sleep(5)\n"
        )
        with tempfile.TemporaryDirectory() as tmp:
            harness = TerminalHarness(
                [sys.executable, "-c", script],
                cwd=tmp,
                env=dict(os.environ),
            )
            try:
                self.assertTrue(harness.wait_for(lambda s: "READY_你好🚀" in s, timeout=5.0))
                modes_before = harness.terminal_modes()
                self.assertTrue(modes_before["entered_alt_screen"])
                self.assertTrue(modes_before["alt_screen_active"])
                self.assertFalse(detect_protocol_leak(harness.raw_text()))

                harness.resize(30, 100)
                harness.send_signal(signal.SIGTERM)
                code = harness.wait_exit(timeout=5.0)
                self.assertEqual(code, 0)

                modes_after = harness.terminal_modes()
                self.assertTrue(modes_after["left_alt_screen"])
                self.assertFalse(modes_after["alt_screen_active"])
                self.assertFalse(modes_after["bracketed_paste_active"])
            finally:
                harness.close()


if __name__ == "__main__":
    unittest.main()
