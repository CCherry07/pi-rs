"""Shared byte-level stdio fixture for current and pi-owned transports."""

import array
import fcntl
import json
import os
import signal
import subprocess
import sys
import termios
import time


mode = sys.argv[1]
secret = os.environ.get("FIXTURE_SECRET", "fixture-secret")


def diagnostic():
    sys.stderr.write("x" * (1024 * 1024))
    sys.stderr.write("\nconfiguration unavailable\ncredential=" + secret + "\nlast diagnostic line\n")
    sys.stderr.flush()


def send(message):
    sys.stdout.write(json.dumps(message, separators=(",", ":")) + "\n")
    sys.stdout.flush()


def stdin_available():
    available = array.array("i", [0])
    fcntl.ioctl(sys.stdin.fileno(), termios.FIONREAD, available, True)
    return available[0]


if mode == "raw-diagnostics":
    sys.stdout.write(
        "{bad}\n"
        '{"jsonrpc":"2.0","method":"one"}\n'
        + ("x" * 49)
        + "\n"
        + '{"jsonrpc":"2.0","method":"two"}\n'
        + '{"jsonrpc":"2.0","method":"three"}\n'
        + "tail"
    )
    sys.stdout.flush()
    sys.exit(0)


if mode == "boot":
    diagnostic()
    sys.exit(1)


if mode in (
    "natural-close",
    "blocked-close",
    "blocked-stdout",
    "drop-cleanup",
    "post-init-disconnect",
):
    log_path = os.environ["PI_MCP_LIFECYCLE_LOG"]
    with open(log_path, "w", encoding="utf-8") as log:
        log.write("pid=" + str(os.getpid()) + "\n")
        log.write("stage=started\n")
        log.flush()
        raw = sys.stdin.buffer.readline()
        request = json.loads(raw)
        assert request.get("method") == "initialize"
        send({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "serverInfo": {"name": "lifecycle-parity", "version": "1"},
            },
        })
        log.write("stage=initialized\n")
        log.flush()
        if mode == "natural-close":
            time.sleep(0.15)
            log.write("stage=natural-exit\n")
            log.flush()
            sys.exit(0)
        if mode == "blocked-close":
            log.write("stage=blocked-stdin\n")
            log.flush()
            while stdin_available() == 0:
                time.sleep(0.01)
            log.write("stdin-buffered=" + str(stdin_available()) + "\n")
            log.write("stage=stdin-buffered\n")
            log.flush()
        if mode == "blocked-stdout":
            log.write("stage=stdout-started\n")
            log.flush()
            payload = "y" * (512 * 1024)
            for index in range(64):
                send({
                    "jsonrpc": "2.0",
                    "method": "notifications/test/backpressure",
                    "params": {"data": payload},
                })
                log.write("stdout-message=" + str(index + 1) + "\n")
                log.flush()
            log.write("stage=stdout-finished\n")
            log.flush()
        if mode == "post-init-disconnect":
            sys.stderr.write("post-initialize diagnostic\nlast disconnect line\n")
            sys.stderr.flush()
            log.write("stage=stderr-written\n")
            log.flush()
            sys.exit(7)
        if mode == "drop-cleanup":
            descendant = subprocess.Popen(
                [
                    sys.executable,
                    "-c",
                    "import signal,time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(60)",
                ],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            log.write("descendant-pid=" + str(descendant.pid) + "\n")
            log.write("stage=descendant-started\n")
            log.flush()
        signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
        while True:
            time.sleep(1)


if mode == "parity":
    log_path = os.environ["PI_MCP_PARITY_LOG"]
    with open(log_path, "w", encoding="utf-8") as log:
        log.write("cwd=" + os.getcwd() + "\n")
        log.write("value=" + os.environ.get("PI_MCP_PARITY_VALUE", "") + "\n")
        log.write("home=" + ("1" if "HOME" in os.environ else "0") + "\n")
        log.flush()
        sys.stderr.write("shared parity stderr\n")
        sys.stderr.flush()
        for raw in sys.stdin.buffer:
            request = json.loads(raw)
            method = request.get("method", "response")
            log.write("method=" + method + ";lf=" + ("1" if raw.endswith(b"\n") else "0") + "\n")
            log.flush()
            identifier = request.get("id")
            if method == "initialize":
                sys.stdout.write("{bad}\n")
                sys.stdout.write("x" * 1025 + "\n")
                send({"jsonrpc": "2.0", "method": "notifications/message", "params": {"level": "info", "data": "parity"}})
                result = {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "serverInfo": {"name": "parity", "version": "1"},
                }
            elif method == "ping":
                result = {}
            else:
                continue
            send({"jsonrpc": "2.0", "id": identifier, "result": result})
        log.write("eof=1\n")
        log.flush()
    sys.exit(0)


for line in sys.stdin:
    request = json.loads(line)
    method = request.get("method")
    identifier = request.get("id")
    if identifier is None:
        continue
    if method == "server/discover":
        send({"jsonrpc": "2.0", "id": identifier, "error": {"code": -32601, "message": "unsupported"}})
        continue
    if method == "initialize":
        result = {
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {}, "logging": {}},
            "serverInfo": {"name": "diagnostics-fixture", "version": "1"},
        }
    elif method == "tools/list":
        if mode == "discovery":
            diagnostic()
            sys.exit(3)
        send({"jsonrpc": "2.0", "method": "notifications/message", "params": {
            "level": "warning", "logger": "fixture", "data": "first line\ncredential=" + secret}})
        result = {"tools": [{"name": "close", "description": "Close the fixture", "inputSchema": {"type": "object"}}]}
    elif method == "tools/call":
        diagnostic()
        sys.exit(2)
    else:
        result = {}
    send({"jsonrpc": "2.0", "id": identifier, "result": result})
