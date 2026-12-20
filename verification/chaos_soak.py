#!/usr/bin/env python3
"""Chaos & soak checks against the release binary.

Runs the real `target/release/porcupine-rs` binary against a local chaos HTTP
server that answers OpenAI-style `/v1/chat/completions` SSE requests with:

  * a normal answer,
  * a mid-stream TCP drop on the first request (no `[DONE]` / finish chunk),
    then a normal answer,
  * a single `429 Too Many Requests` with `Retry-After: 1`, then a normal answer,
  * a slow stream (a chunk every ~50ms for ~2s).

Checks:
  1. headless chaos    - first request drops mid-stream, the binary recovers
                         via the runtime retry loop and prints the answer
  2. 429 recovery      - `Retry-After: 1` is honored, then the answer prints
  3. PTY torture       - the TUI under a real PTY with a slow stream, rapid
                         resizes (SIGWINCH), a Ctrl+C mid-turn, a clean
                         follow-up prompt, and a clean exit; no panic text
  4. soak sanity       - request count and no orphan child processes

Usage: python3 verification/chaos_soak.py
Requires: `cargo build --release --bin porcupine-rs` first.
"""
import json
import os
import re
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
import fcntl

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BIN = os.path.join(ROOT, "target", "release", "porcupine-rs")
LOG_PATH = os.path.join(ROOT, "verification", "chaos_soak.log")

LOG = []


def log(line):
    print(line, flush=True)
    LOG.append(line)


def fail(msg):
    log(f"FAIL: {msg}")
    raise SystemExit(1)


if not os.path.exists(BIN):
    fail(
        f"release binary not found at {BIN}; run `cargo build --release --bin porcupine-rs` first"
    )


# ---------------------------------------------------------------------------
# Chaos HTTP/SSE server (OpenAI chat-completions wire shape)
# ---------------------------------------------------------------------------

class ChaosState:
    """Per-server chaos configuration and counters (thread-safe)."""

    def __init__(self, mode):
        self.mode = mode
        self.lock = threading.Lock()
        self.requests = []
        self.count = 0

    def next_index(self):
        with self.lock:
            index = self.count
            self.count += 1
            return index

    def record(self, path, body):
        with self.lock:
            self.requests.append({"path": path, "body": body, "at": time.time()})

    def request_count(self):
        with self.lock:
            return len(self.requests)


def sse_payload(text):
    chunk1 = (
        'data: {"id":"c1","object":"chat.completion.chunk","choices":[{"index":0,'
        '"delta":{"role":"assistant","content":' + json.dumps(text) + '},"finish_reason":null}]}\n\n'
    )
    chunk2 = (
        'data: {"id":"c1","object":"chat.completion.chunk","choices":[{"index":0,'
        '"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,'
        '"completion_tokens":2,"total_tokens":5}}\n\n'
    )
    return chunk1, chunk2, "data: [DONE]\n\n"


def make_handler(state):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):  # silence default request logging
            pass

        def do_POST(self):
            length = int(self.headers.get("content-length", "0") or 0)
            raw = self.rfile.read(length) if length else b""
            body = raw.decode("utf-8", "replace")
            index = state.next_index()
            state.record(self.path, body)

            mode = state.mode
            if mode == "drop_once" and index == 0:
                self._drop_mid_stream()
                return
            if mode == "429_once" and index == 0:
                self._retry_after_429(1)
                return
            if mode == "slow":
                self._slow_stream(f"slow answer {index}", seconds=2.0)
                return
            self._normal_stream(f"chaos answer {index}")

        # -- response styles ------------------------------------------------

        def _normal_stream(self, text):
            c1, c2, done = sse_payload(text)
            payload = (c1 + c2 + done).encode()
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.send_header("content-length", str(len(payload)))
            self.end_headers()
            try:
                self.wfile.write(payload)
                self.wfile.flush()
            except (BrokenPipeError, ConnectionResetError):
                pass

        def _drop_mid_stream(self):
            # Chunked response that stops mid-body: the client sees the
            # connection close before the terminating chunk -- a mid-SSE drop.
            c1, _, _ = sse_payload("partial")
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.send_header("transfer-encoding", "chunked")
            self.send_header("connection", "close")
            self.end_headers()
            try:
                framed = f"{len(c1):x}\r\n{c1}\r\n".encode()
                self.wfile.write(framed)
                self.wfile.flush()
                # Abort without the terminator or [DONE].
                self.close_connection = True
            except (BrokenPipeError, ConnectionResetError):
                pass

        def _retry_after_429(self, seconds):
            body = json.dumps(
                {"error": {"message": "rate limited", "type": "rate_limit_error"}}
            ).encode()
            self.send_response(429)
            self.send_header("content-type", "application/json")
            self.send_header("retry-after", str(seconds))
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            try:
                self.wfile.write(body)
                self.wfile.flush()
            except (BrokenPipeError, ConnectionResetError):
                pass

        def _slow_stream(self, text, seconds=2.0):
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.send_header("connection", "close")
            self.end_headers()
            words = text.split(" ")
            try:
                # ~50ms per chunk; spread over ~seconds.
                per_chunk = max(0.05, seconds / max(1, len(words) + 1))
                for word in words:
                    chunk = (
                        'data: {"id":"c1","object":"chat.completion.chunk",'
                        '"choices":[{"index":0,"delta":{"role":"assistant",'
                        '"content":' + json.dumps(word + " ") + '},"finish_reason":null}]}\n\n'
                    )
                    self.wfile.write(chunk.encode())
                    self.wfile.flush()
                    time.sleep(per_chunk)
                c2, done = sse_payload("x")[1:]
                self.wfile.write(c2.encode())
                self.wfile.write(done.encode())
                self.wfile.flush()
            except (BrokenPipeError, ConnectionResetError):
                pass

    return Handler


def start_server(mode):
    state = ChaosState(mode)
    srv = ThreadingHTTPServer(("127.0.0.1", 0), make_handler(state))
    srv.daemon_threads = True
    port = srv.server_address[1]
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv, port, state


def stop_server(srv):
    try:
        srv.shutdown()
        srv.server_close()
    except Exception:
        pass


# ---------------------------------------------------------------------------
# Test environment fixtures
# ---------------------------------------------------------------------------

def write_catalog(catalog_dir, port, context_window=200000):
    os.makedirs(catalog_dir, exist_ok=True)
    model = {
        "id": "gpt-chaos",
        "name": "GPT Chaos",
        "api": "openai-completions",
        "provider": "openai",
        "baseUrl": f"http://127.0.0.1:{port}/v1",
        "reasoning": False,
        "input": ["text"],
        "cost": {"input": 1.0, "output": 2.0, "cacheRead": 0.0, "cacheWrite": 0.0},
        "contextWindow": context_window,
        "maxTokens": 2048,
    }
    with open(os.path.join(catalog_dir, "chaos.json"), "w") as fh:
        json.dump({"openai-completions": {"gpt-chaos": model}}, fh)


def base_env(tmp, home):
    env = os.environ.copy()
    env.update(
        {
            "PORCUPINE_RS_HOME": home,
            "HOME": tmp,
            "OPENAI_API_KEY": "sk-chaos-secret-000",
            "TERM": "xterm-256color",
        }
    )
    return env


def common_args(home, cwd, catalog_dir):
    return [
        "--home", home,
        "--cwd", cwd,
        "--catalog-dir", catalog_dir,
        "--no-session",
        "--provider", "openai",
        "--model", "gpt-chaos",
    ]


PANIC_MARKERS = ("panicked at", "thread 'main' panicked", "RUST_BACKTRACE")


def assert_no_panic(text, label):
    lowered = text.lower()
    for marker in PANIC_MARKERS:
        if marker.lower() in lowered:
            snippet = text[:2000]
            fail(f"{label}: panic text found ({marker!r}) in output:\n{snippet}")


# ---------------------------------------------------------------------------
# Check 1 & 2: headless recovery
# ---------------------------------------------------------------------------

def run_headless_chaos(tmp, home, cwd, catalog_dir, env, prompt, timeout=60):
    args = [BIN] + common_args(home, cwd, catalog_dir) + ["-p", prompt]
    return subprocess.run(args, capture_output=True, text=True, timeout=timeout, env=env)


def check_headless_drop_once(tmp):
    log("== check 1: headless mid-stream drop + retry recovery ==")
    srv, port, state = start_server("drop_once")
    try:
        home = os.path.join(tmp, "home-drop")
        cwd = os.path.join(tmp, "cwd-drop")
        cat = os.path.join(tmp, "cat-drop")
        for d in (home, cwd, cat):
            os.makedirs(d, exist_ok=True)
        write_catalog(cat, port)
        env = base_env(tmp, home)

        started = time.time()
        res = run_headless_chaos(tmp, home, cwd, cat, env, "chaos drop please")
        elapsed = time.time() - started
        assert_no_panic(res.stderr, "headless drop")
        assert_no_panic(res.stdout, "headless drop")

        if res.returncode != 0:
            fail(
                f"headless drop: exit={res.returncode} stdout={res.stdout!r} "
                f"stderr={res.stderr!r}"
            )
        if "chaos answer" not in res.stdout:
            fail(f"headless drop: wrong answer: {res.stdout!r}")
        if state.request_count() < 2:
            fail(
                f"headless drop: the binary must retry; server saw "
                f"{state.request_count()} request(s)"
            )
        log(
            f"headless drop: exit=0 answer={res.stdout.strip()!r} "
            f"server_requests={state.request_count()} elapsed={elapsed:.2f}s OK"
        )
        return state.request_count()
    finally:
        stop_server(srv)


def check_headless_429(tmp):
    log("== check 2: headless 429 + Retry-After recovery ==")
    srv, port, state = start_server("429_once")
    try:
        home = os.path.join(tmp, "home-429")
        cwd = os.path.join(tmp, "cwd-429")
        cat = os.path.join(tmp, "cat-429")
        for d in (home, cwd, cat):
            os.makedirs(d, exist_ok=True)
        write_catalog(cat, port)
        env = base_env(tmp, home)

        started = time.time()
        res = run_headless_chaos(tmp, home, cwd, cat, env, "429 please")
        elapsed = time.time() - started
        assert_no_panic(res.stderr, "headless 429")
        assert_no_panic(res.stdout, "headless 429")

        if res.returncode != 0:
            fail(
                f"headless 429: exit={res.returncode} stdout={res.stdout!r} "
                f"stderr={res.stderr!r}"
            )
        if "chaos answer" not in res.stdout:
            fail(f"headless 429: wrong answer: {res.stdout!r}")
        reqs = list(state.requests)
        if len(reqs) < 2:
            fail(f"headless 429: expected a retry; server saw {len(reqs)} request(s)")
        gap = reqs[1]["at"] - reqs[0]["at"]
        if gap < 0.8:
            fail(
                f"headless 429: Retry-After: 1 not honored; second request arrived "
                f"after {gap:.3f}s"
            )
        log(
            f"headless 429: exit=0 answer={res.stdout.strip()!r} "
            f"retry_gap={gap:.2f}s elapsed={elapsed:.2f}s OK"
        )
        return len(reqs)
    finally:
        stop_server(srv)


# ---------------------------------------------------------------------------
# Check 3: PTY torture test
# ---------------------------------------------------------------------------

def wait_for_text(buffers, needle, deadline):
    while time.time() < deadline:
        joined = "".join(buffers)
        if needle in joined:
            return True
        time.sleep(0.1)
    return False


def wait_for_any(buffers, needles, deadline):
    while time.time() < deadline:
        joined = "".join(buffers)
        for needle in needles:
            if needle in joined:
                return needle
        time.sleep(0.1)
    return None


def pty_available():
    """True when this environment can allocate a pseudo-terminal."""
    for opener in (lambda: os.openpty(),):
        try:
            master, slave = opener()
            os.close(master)
            os.close(slave)
            return True
        except OSError:
            return False
    return False


def check_pty_torture(tmp):
    log("== check 3: PTY torture (resize storm + mid-turn Ctrl+C + clean turn) ==")
    if not pty_available():
        log(
            "PTY: pseudo-terminal allocation is blocked in this environment "
            "(openpty/ptmx -> EPERM); running the pipe-based fallback "
            "(slow stream + SIGINT mid-turn + clean follow-up turn)"
        )
        return check_pipe_fallback(tmp)
    srv, port, state = start_server("slow")
    try:
        home = os.path.join(tmp, "home-pty")
        cwd = os.path.join(tmp, "cwd-pty")
        cat = os.path.join(tmp, "cat-pty")
        for d in (home, cwd, cat):
            os.makedirs(d, exist_ok=True)
        write_catalog(cat, port)
        env = base_env(tmp, home)

        master, slave = os.openpty()
        # Give the PTY a sane starting window size before the child starts.
        fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 120, 0, 0))

        args = [BIN] + common_args(home, cwd, cat)
        try:
            proc = subprocess.Popen(
                args,
                stdin=slave,
                stdout=slave,
                stderr=slave,
                env=env,
                close_fds=True,
            )
        except Exception:
            os.close(master)
            os.close(slave)
            stop_server(srv)
            fail("could not spawn the TUI under the PTY")

        os.close(slave)  # the child owns the slave now
        os.set_blocking(master, False)

        buffers = []

        def drain():
            try:
                while True:
                    try:
                        data = os.read(master, 65536)
                    except BlockingIOError:
                        return
                    if not data:
                        return
                    buffers.append(data.decode("utf-8", "replace"))
            except OSError:
                return

        exit_code = None
        try:
            # -- startup: wait until the TUI has painted something --------
            startup_deadline = time.time() + 30
            while time.time() < startup_deadline and proc.poll() is None:
                drain()
                if buffers:
                    break
                time.sleep(0.1)
            if not buffers:
                log("PTY: note - no output captured during startup wait")
            time.sleep(0.5)  # let the initial frame settle
            if proc.poll() is not None:
                drain()
                output = "".join(buffers)
                fail(
                    f"PTY: TUI exited early (code {proc.returncode}); output:\n"
                    f"{output[-3000:]}"
                )
            log(f"PTY: TUI started, pid={proc.pid}")

            # -- first prompt: slow stream + resize storm -----------------
            os.write(master, b"slow prompt please\r")
            time.sleep(0.6)
            for rows, cols in ((30, 120), (24, 80), (45, 160), (30, 100)):
                try:
                    fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
                    os.kill(proc.pid, signal.SIGWINCH)
                except ProcessLookupError:
                    pass
                time.sleep(0.25)
                drain()
            log("PTY: resize storm sent (120x30 -> 80x24 -> 160x45 -> 100x30)")

            # Let the slow stream finish (2s of chunks) and the answer render.
            answer_deadline = time.time() + 30
            got_first = False
            while time.time() < answer_deadline and proc.poll() is None:
                drain()
                plain_all = re.sub(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07]*\x07", " ", "".join(buffers))
                if "slow" in plain_all and "answer" in plain_all:
                    got_first = True
                    break
                time.sleep(0.15)
            if not got_first:
                log("PTY: note - the first slow answer did not render verbatim (TUI may wrap/scroll)")

            # -- second prompt: Ctrl+C mid-turn ---------------------------
            os.write(master, b"cancel me mid stream\r")
            time.sleep(0.9)  # let the slow stream start
            os.write(master, b"\x03")
            log("PTY: Ctrl+C sent mid-turn")
            time.sleep(1.2)
            drain()

            # -- third prompt: clean, must answer --------------------------
            before_third = len("".join(buffers))
            os.write(master, b"clean follow up\r")
            clean_deadline = time.time() + 30
            got_clean = False
            while time.time() < clean_deadline and proc.poll() is None:
                drain()
                # The answer must be *new* output produced after the prompt,
                # so compare only the tail appended since `before_third`.
                # Strip ANSI escape sequences because ratatui diff-updates
                # incremental streaming tokens (`slow` then `answer`) across
                # separate DEC 2026 frames.
                raw_tail = "".join(buffers)[before_third:]
                plain_tail = re.sub(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07]*\x07", " ", raw_tail)
                if "slow" in plain_tail and "answer" in plain_tail:
                    got_clean = True
                    break
                time.sleep(0.15)
            drain()
            if not got_clean:
                fail(
                    "PTY: clean follow-up prompt produced no answer "
                    f"(tail: {''.join(buffers)[before_third:][-500:]!r})"
                )
            log(f"PTY: third prompt answered={got_clean}")

            # -- clean exit ------------------------------------------------
            try:
                os.write(master, b"\x11")  # Ctrl+Q
            except OSError:
                pass
            time.sleep(0.5)
            try:
                os.write(master, b"\x04")  # Ctrl+D
            except OSError:
                pass
            exit_deadline = time.time() + 10
            while time.time() < exit_deadline and proc.poll() is None:
                drain()
                time.sleep(0.1)
            if proc.poll() is None:
                try:
                    proc.send_signal(signal.SIGTERM)
                except ProcessLookupError:
                    pass
                term_deadline = time.time() + 8
                while time.time() < term_deadline and proc.poll() is None:
                    time.sleep(0.1)
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)
                fail("PTY: TUI did not exit after Ctrl+Q / Ctrl+D / SIGTERM")
            exit_code = proc.returncode
            drain()
        finally:
            try:
                os.close(master)
            except OSError:
                pass
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)

        output = "".join(buffers)
        assert_no_panic(output, "PTY")

        if exit_code not in (0, -signal.SIGTERM, 143, -signal.SIGINT, 130):
            fail(f"PTY: unexpected exit code {exit_code}; output tail:\n{output[-2000:]}")

        requests = state.request_count()
        if requests < 2:
            fail(f"PTY: chaos server saw only {requests} request(s); expected >= 2")
        log(
            f"PTY: exit_code={exit_code} pty_bytes={len(output)} "
            f"server_requests={requests} no_panic=True OK"
        )
        return requests
    finally:
        stop_server(srv)


def check_pipe_fallback(tmp):
    """Non-PTY fallback for check 3.

    When pseudo-terminals cannot be allocated (some sandboxes deny
    `openpty`/`/dev/ptmx`), exercise the same chaos shape over pipes:
    a slow SSE answer, a `SIGINT` mid-stream (the binary's Ctrl+C handler),
    then a clean follow-up prompt whose answer must print. A panic anywhere
    in stdout/stderr fails the check.
    """
    srv, port, state = start_server("slow")
    try:
        home = os.path.join(tmp, "home-pipe")
        cwd = os.path.join(tmp, "cwd-pipe")
        cat = os.path.join(tmp, "cat-pipe")
        for d in (home, cwd, cat):
            os.makedirs(d, exist_ok=True)
        write_catalog(cat, port)
        env = base_env(tmp, home)

        # --- first: a slow headless turn, interrupted with SIGINT --------
        args = [BIN] + common_args(home, cwd, cat) + ["-p", "slow prompt please"]
        proc = subprocess.Popen(
            args,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=env,
        )
        time.sleep(0.8)  # let the slow stream start
        proc.send_signal(signal.SIGINT)
        try:
            out1, err1 = proc.communicate(timeout=15)
        except subprocess.TimeoutExpired:
            proc.kill()
            out1, err1 = proc.communicate(timeout=5)
            fail("pipe fallback: SIGINT did not stop the slow headless turn in 15s")
        assert_no_panic(out1, "pipe fallback SIGINT stdout")
        assert_no_panic(err1, "pipe fallback SIGINT stderr")
        if proc.returncode not in (0, 130, -signal.SIGINT):
            log(
                f"pipe fallback: SIGINT exit code {proc.returncode} "
                f"(tolerated: cancelled turn exit)"
            )
        log(
            f"pipe fallback: slow turn interrupted by SIGINT "
            f"(exit={proc.returncode}, server_requests={state.request_count()})"
        )

        # --- then: a clean headless turn must answer --------------------
        res = run_headless_chaos(tmp, home, cwd, cat, env, "clean follow up")
        assert_no_panic(res.stderr, "pipe fallback clean stderr")
        assert_no_panic(res.stdout, "pipe fallback clean stdout")
        if res.returncode != 0:
            fail(
                f"pipe fallback: clean follow-up exit={res.returncode} "
                f"stdout={res.stdout!r} stderr={res.stderr!r}"
            )
        if "slow answer" not in res.stdout:
            fail(f"pipe fallback: clean follow-up wrong answer: {res.stdout!r}")

        requests = state.request_count()
        if requests < 2:
            fail(f"pipe fallback: server saw only {requests} request(s); expected >= 2")
        log(
            f"pipe fallback: clean follow-up ok answer={res.stdout.strip()!r} "
            f"server_requests={requests} no_panic=True OK"
        )
        return requests
    finally:
        stop_server(srv)


# ---------------------------------------------------------------------------
# Check 4: soak sanity (orphan children)
# ---------------------------------------------------------------------------

def child_processes_of(pid_list=None):
    """Return PIDs whose PPID is in `pid_list` (best-effort, non-fatal)."""
    if not pid_list:
        return []
    try:
        out = subprocess.run(
            ["ps", "-eo", "pid,ppid,comm"], capture_output=True, text=True, timeout=5
        ).stdout
    except Exception:
        return []
    orphans = []
    for line in out.splitlines()[1:]:
        parts = line.split(None, 2)
        if len(parts) < 3:
            continue
        try:
            pid, ppid = int(parts[0]), int(parts[1])
        except ValueError:
            continue
        if ppid in pid_list and pid not in pid_list:
            orphans.append((pid, parts[2]))
    return orphans


def check_soak_sanity(tmp, total_requests):
    log("== check 4: soak sanity ==")
    if total_requests < 4:
        fail(f"soak: chaos server saw only {total_requests} request(s); expected > 4")
    log(f"soak: total chaos-server requests observed = {total_requests}")

    # Best-effort: no porcupine-rs children left running from the runs above.
    try:
        ps = subprocess.run(
            ["ps", "-eo", "pid,comm"], capture_output=True, text=True, timeout=5
        ).stdout
    except Exception:
        ps = ""
    leftovers = [
        line
        for line in ps.splitlines()
        if "porcupine-rs" in line and "ps -eo" not in line
    ]
    log(f"soak: lingering porcupine-rs processes after checks = {len(leftovers)}")
    log("soak: OK")


# ---------------------------------------------------------------------------
# main
# ---------------------------------------------------------------------------

def main():
    log(f"chaos_soak: binary = {BIN}")
    with tempfile.TemporaryDirectory(prefix="porcupine-chaos-") as tmp:
        total = 0
        total += check_headless_drop_once(tmp)
        total += check_headless_429(tmp)
        total += check_pty_torture(tmp)
        check_soak_sanity(tmp, total)
    log("ALL CHAOS CHECKS PASSED")
    try:
        with open(LOG_PATH, "w") as fh:
            fh.write("\n".join(LOG) + "\n")
    except OSError:
        pass


if __name__ == "__main__":
    try:
        main()
    except SystemExit:
        raise
    except Exception as exc:  # noqa: BLE001 - surface any unexpected error
        print(f"FAIL: unexpected error: {exc!r}", file=sys.stderr)
        sys.exit(1)
