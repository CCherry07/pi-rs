"""Real-executable Unix PTY acceptance tests for C10-01, C10-02, and C10-03."""
from __future__ import annotations

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "drivers"))
from pty_driver import TerminalHarness, detect_protocol_leak  # type: ignore

REPO_ROOT = Path(__file__).resolve().parents[3]
RUST_CLI = REPO_ROOT / "target" / "debug" / "pi"
NODE_CLI = REPO_ROOT / "packages" / "pi" / "dist" / "bin" / "pi.js"
EXT_UI_FIXTURE = REPO_ROOT / "conformance" / "legacy-pi-core" / "fixtures" / "extensions" / "ui.ts"


class LocalProvider:
    def __init__(self, reply_text: str) -> None:
        self.reply_text = reply_text
        self.requests: list[dict] = []
        outer = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_POST(self):
                length = int(self.headers.get("content-length", "0"))
                body = json.loads(self.rfile.read(length) or b"{}")
                outer.requests.append(body)
                self.send_response(200)
                self.send_header("content-type", "text/event-stream")
                self.end_headers()
                chunk = {
                    "id": "chatcmpl-c10",
                    "object": "chat.completion.chunk",
                    "created": 0,
                    "model": "fixture-model",
                    "choices": [
                        {
                            "index": 0,
                            "delta": {"role": "assistant", "content": outer.reply_text},
                            "finish_reason": "stop",
                        }
                    ],
                    "usage": {"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8},
                }
                self.wfile.write(f"data: {json.dumps(chunk)}\n\ndata: [DONE]\n\n".encode("utf-8"))
                self.wfile.flush()

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.base_url = f"http://127.0.0.1:{self._server.server_address[1]}/v1"
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def close(self) -> None:
        self._server.shutdown()
        self._server.server_close()


def prepare_sandbox(root: Path, provider_url: str) -> tuple[Path, Path, dict[str, str]]:
    agent_dir = root / "agent"
    cwd = root / "cwd"
    agent_dir.mkdir(parents=True, exist_ok=True)
    cwd.mkdir(parents=True, exist_ok=True)
    (agent_dir / "models.json").write_text(
        json.dumps(
            {
                "providers": {
                    "fixture": {
                        "baseUrl": provider_url,
                        "api": "openai-completions",
                        "apiKey": "fixture-key",
                        "models": [
                            {
                                "id": "fixture-model",
                                "name": "Fixture Model",
                                "reasoning": False,
                                "contextWindow": 32000,
                                "maxTokens": 1024,
                            }
                        ],
                    }
                }
            }
        ),
        encoding="utf-8",
    )
    (agent_dir / "settings.json").write_text(
        json.dumps(
            {
                "defaultProvider": "fixture",
                "defaultModel": "fixture-model",
                "retry": {"enabled": False, "maxRetries": 0, "baseDelayMs": 0},
                "compaction": {"enabled": False},
            }
        ),
        encoding="utf-8",
    )
    env = dict(os.environ)
    env.pop("PI_RS_NATIVE_BINDING", None)
    env["PI_AGENT_DIR"] = str(agent_dir)
    env["HOME"] = str(root)
    env["TERM"] = "xterm-256color"
    return cwd, agent_dir, env


class C10TuiConformanceTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        if not RUST_CLI.exists():
            subprocess.run(
                ["cargo", "build", "--locked", "-p", "pi-cli"],
                cwd=REPO_ROOT,
                check=True,
            )

    def test_c10_01_fullscreen_default_streamed_reply_and_main_screen_opt_out(self) -> None:
        provider = LocalProvider("C10_01_STREAMED_ASSISTANT_REPLY")
        try:
            with tempfile.TemporaryDirectory(prefix="pi-c10-01-") as tmp:
                cwd, _, env = prepare_sandbox(Path(tmp), provider.base_url)
                harness = TerminalHarness(
                    [
                        str(RUST_CLI),
                        "--no-session",
                        "--no-approve",
                        "--no-extensions",
                        "--no-mcp",
                        "Hello C10-01",
                    ],
                    cwd=cwd,
                    env=env,
                )
                try:
                    self.assertTrue(
                        harness.wait_for(
                            lambda s: "C10_01_STREAMED_ASSISTANT_REPLY" in s,
                            timeout=12.0,
                        ),
                        f"Expected streamed reply in PTY screen:\n{harness.screen_text()}",
                    )
                    modes_active = harness.terminal_modes()
                    self.assertTrue(modes_active["entered_alt_screen"])
                    self.assertFalse(detect_protocol_leak(harness.raw_text()))
                    harness.send("\x03\x03")
                    code = harness.wait_exit(timeout=5.0)
                    if code is None:
                        harness.send_signal(signal.SIGTERM)
                        code = harness.wait_exit(timeout=5.0)
                    self.assertIsNotNone(code)
                    self.assertTrue(harness.terminal_modes()["left_alt_screen"])
                finally:
                    harness.close()

            with tempfile.TemporaryDirectory(prefix="pi-c10-01-main-") as tmp:
                cwd, _, env = prepare_sandbox(Path(tmp), provider.base_url)
                harness = TerminalHarness(
                    [
                        str(RUST_CLI),
                        "--no-fullscreen",
                        "--no-session",
                        "--no-approve",
                        "--no-extensions",
                        "--no-mcp",
                        "Main screen check",
                    ],
                    cwd=cwd,
                    env=env,
                )
                try:
                    self.assertTrue(
                        harness.wait_for(
                            lambda s: "C10_01_STREAMED_ASSISTANT_REPLY" in s,
                            timeout=12.0,
                        )
                    )
                    self.assertFalse(harness.terminal_modes()["entered_alt_screen"])
                finally:
                    harness.close()
        finally:
            provider.close()

    def test_c10_02_unicode_input_and_slash_selector_interaction(self) -> None:
        provider = LocalProvider("C10_02_UNICODE_ACK")
        try:
            with tempfile.TemporaryDirectory(prefix="pi-c10-02-") as tmp:
                cwd, _, env = prepare_sandbox(Path(tmp), provider.base_url)
                harness = TerminalHarness(
                    [
                        str(RUST_CLI),
                        "--no-session",
                        "--no-approve",
                        "--no-extensions",
                        "--no-mcp",
                    ],
                    cwd=cwd,
                    env=env,
                )
                try:
                    self.assertTrue(
                        harness.wait_for(lambda s: "fixture-model" in s or "pi" in s.lower(), timeout=8.0)
                    )
                    harness.send("你好🚀C10\r")
                    self.assertTrue(
                        harness.wait_for(lambda s: "C10_02_UNICODE_ACK" in s, timeout=12.0),
                        f"Expected unicode ack on screen:\n{harness.screen_text()}",
                    )
                    self.assertGreaterEqual(len(provider.requests), 1)
                    sent_json = json.dumps(provider.requests[0], ensure_ascii=False)
                    self.assertIn("你好🚀C10", sent_json)

                    # Open /model selector and verify it renders cleanly without protocol leaks.
                    harness.send("/model\r")
                    self.assertTrue(
                        harness.wait_for(lambda s: "fixture-model" in s, timeout=6.0)
                    )
                    self.assertFalse(detect_protocol_leak(harness.raw_text()))
                finally:
                    harness.close()
        finally:
            provider.close()

    def test_c10_03_resize_restoration_standalone_js_rejection_and_node_host_pty(self) -> None:
        provider = LocalProvider("C10_03_RESIZE_OK")
        try:
            # 1. Resize + signal restoration on rust-standalone
            with tempfile.TemporaryDirectory(prefix="pi-c10-03-resize-") as tmp:
                cwd, _, env = prepare_sandbox(Path(tmp), provider.base_url)
                harness = TerminalHarness(
                    [
                        str(RUST_CLI),
                        "--no-session",
                        "--no-approve",
                        "--no-extensions",
                        "--no-mcp",
                        "Resize check",
                    ],
                    cwd=cwd,
                    env=env,
                )
                try:
                    self.assertTrue(
                        harness.wait_for(lambda s: "C10_03_RESIZE_OK" in s, timeout=12.0)
                    )
                    harness.resize(32, 110)
                    harness.drain(0.15)
                    harness.send("\x03\x03")
                    code = harness.wait_exit(timeout=5.0)
                    self.assertIsNotNone(code)
                    self.assertFalse(harness.terminal_modes()["alt_screen_active"])
                    self.assertTrue(harness.terminal_modes()["left_alt_screen"])
                finally:
                    harness.close()

            # 2. Standalone JS rejection
            with tempfile.TemporaryDirectory(prefix="pi-c10-03-reject-") as tmp:
                cwd, _, env = prepare_sandbox(Path(tmp), provider.base_url)
                proc = subprocess.run(
                    [
                        str(RUST_CLI),
                        "--no-session",
                        "--no-approve",
                        "--no-extensions",
                        "--no-mcp",
                        "-e",
                        str(EXT_UI_FIXTURE),
                        "--print",
                        "Reject JS",
                    ],
                    cwd=cwd,
                    env=env,
                    capture_output=True,
                    text=True,
                    timeout=10,
                )
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn("@pi-rs/cli", proc.stderr)

            # 3. Node-hosted JS extension PTY startup and clean restoration
            node = shutil.which("node")
            if node and NODE_CLI.exists():
                with tempfile.TemporaryDirectory(prefix="pi-c10-03-node-") as tmp:
                    cwd, _, env = prepare_sandbox(Path(tmp), provider.base_url)
                    harness = TerminalHarness(
                        [
                            node,
                            str(NODE_CLI),
                            "--no-session",
                            "--no-approve",
                            "--no-extensions",
                            "--no-mcp",
                            "-e",
                            str(EXT_UI_FIXTURE),
                            "Node PTY check",
                        ],
                        cwd=cwd,
                        env=env,
                    )
                    try:
                        self.assertTrue(
                            harness.wait_for(lambda s: "C10_03_RESIZE_OK" in s, timeout=15.0),
                            f"Expected node PTY reply:\n{harness.screen_text()}",
                        )
                        self.assertFalse(detect_protocol_leak(harness.raw_text()))
                        harness.send_signal(signal.SIGTERM)
                        code = harness.wait_exit(timeout=5.0)
                        self.assertIsNotNone(code)
                    finally:
                        harness.close()
        finally:
            provider.close()

    def test_c10_04_inline_edit_diff_and_theme_hotkeys_parity(self) -> None:
        call_count = 0

        class EditProviderHandler(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_POST(self):
                nonlocal call_count
                length = int(self.headers.get("content-length", "0"))
                _ = self.rfile.read(length)
                call_count += 1
                self.send_response(200)
                self.send_header("content-type", "text/event-stream")
                self.end_headers()
                if call_count == 1:
                    args_str = json.dumps(
                        {"path": "hello.rs", "oldText": "    1", "newText": "    42"}
                    )
                    chunk = {
                        "id": "chatcmpl-c10-edit-1",
                        "object": "chat.completion.chunk",
                        "created": 0,
                        "model": "fixture-model",
                        "choices": [
                            {
                                "index": 0,
                                "delta": {
                                    "role": "assistant",
                                    "tool_calls": [
                                        {
                                            "index": 0,
                                            "id": "call_edit_1",
                                            "type": "function",
                                            "function": {
                                                "name": "edit",
                                                "arguments": args_str,
                                            },
                                        }
                                    ],
                                },
                                "finish_reason": "tool_calls",
                            }
                        ],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 8, "total_tokens": 18},
                    }
                else:
                    chunk = {
                        "id": "chatcmpl-c10-edit-2",
                        "object": "chat.completion.chunk",
                        "created": 0,
                        "model": "fixture-model",
                        "choices": [
                            {
                                "index": 0,
                                "delta": {"role": "assistant", "content": "C10_04_EDIT_DONE"},
                                "finish_reason": "stop",
                            }
                        ],
                        "usage": {"prompt_tokens": 20, "completion_tokens": 4, "total_tokens": 24},
                    }
                self.wfile.write(f"data: {json.dumps(chunk)}\n\ndata: [DONE]\n\n".encode("utf-8"))
                self.wfile.flush()

        server = ThreadingHTTPServer(("127.0.0.1", 0), EditProviderHandler)
        base_url = f"http://127.0.0.1:{server.server_address[1]}/v1"
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            with tempfile.TemporaryDirectory(prefix="pi-c10-04-") as tmp:
                cwd, _, env = prepare_sandbox(Path(tmp), base_url)
                target_file = cwd / "hello.rs"
                target_file.write_text("fn greet() -> i32 {\n    1\n}\n", encoding="utf-8")

                harness = TerminalHarness(
                    [
                        str(RUST_CLI),
                        "--no-session",
                        "--no-approve",
                        "--no-extensions",
                        "--no-mcp",
                        "Update hello.rs",
                    ],
                    cwd=cwd,
                    env=env,
                )
                try:
                    self.assertTrue(
                        harness.wait_for(
                            lambda s: "C10_04_EDIT_DONE" in s,
                            timeout=12.0,
                        ),
                        f"Expected completed edit turn on PTY screen:\n{harness.screen_text()}",
                    )
                    screen = harness.screen_text()
                    self.assertIn("edit hello.rs", screen)
                    self.assertIn("-2     1", screen)
                    self.assertIn("+2     42", screen)
                    self.assertIn("42", target_file.read_text(encoding="utf-8"))

                    # Open /theme picker and dismiss with Esc, then open /hotkeys.
                    harness.send("/theme\r")
                    self.assertTrue(
                        harness.wait_for(lambda s: "Select Theme" in s, timeout=6.0),
                        f"Expected /theme selector:\n{harness.screen_text()}",
                    )
                    harness.send("\x1b")
                    harness.drain(0.1)
                    harness.send("/hotkeys\r")
                    self.assertTrue(
                        harness.wait_for(lambda s: "Keyboard Shortcuts" in s, timeout=6.0),
                        f"Expected /hotkeys output:\n{harness.screen_text()}",
                    )
                    self.assertFalse(detect_protocol_leak(harness.raw_text()))
                finally:
                    harness.close()
        finally:
            server.shutdown()
            server.server_close()


if __name__ == "__main__":
    unittest.main()
