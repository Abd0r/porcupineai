#!/usr/bin/env python3
"""Release-binary smoke tests: --help, --version, cold start, headless, serve health."""
import json, os, signal, socket, subprocess, tempfile, threading, time, urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BIN = os.path.join(ROOT, "target", "release", "porcupine-rs")

def run(args, env=None, timeout=30):
    e = os.environ.copy(); e.update(env or {})
    return subprocess.run([BIN] + args, capture_output=True, text=True, timeout=timeout, env=e)

out = []
def log(s):
    print(s); out.append(s)

# 1. --help
r = run(["--help"])
log(f"--help exit={r.returncode} bytes={len(r.stdout)}")
assert r.returncode == 0
for flag in ["--prompt", "--no-session", "--model", "--provider", "--cwd", "serve", "login", "models"]:
    assert flag in r.stdout, f"missing {flag} in help"
log("--help contains all required flags/subcommands: OK")

# 2. --version
r = run(["--version"])
log(f"--version exit={r.returncode} stdout={r.stdout.strip()}")
assert r.returncode == 0 and "porcupine-rs" in r.stdout

# 3. cold start latency (5 runs of --version)
times = []
for _ in range(5):
    t0 = time.perf_counter(); run(["--version"]); times.append((time.perf_counter() - t0) * 1000)
times.sort()
log(f"cold_start_ms runs={[round(t,1) for t in times]} median={times[2]:.1f}ms mean={sum(times)/len(times):.1f}ms")

class Handler(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_POST(self):
        n = int(self.headers.get("content-length", "0"))
        body = self.rfile.read(n).decode("utf-8", "replace")
        Handler.last_path = self.path
        Handler.last_auth = self.headers.get("authorization", "")
        Handler.last_body = body
        sse = (
            'data: {"id":"c1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant","content":"release smoke ok"},"finish_reason":null}]}\n\n'
            'data: {"id":"c1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}\n\n'
            'data: [DONE]\n\n'
        ).encode()
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("content-length", str(len(sse)))
        self.end_headers()
        self.wfile.write(sse)

srv = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
port = srv.server_address[1]
threading.Thread(target=srv.serve_forever, daemon=True).start()

with tempfile.TemporaryDirectory() as tmp:
    home = os.path.join(tmp, "home"); cwd = os.path.join(tmp, "work"); cat = os.path.join(tmp, "cat")
    os.makedirs(home); os.makedirs(cwd); os.makedirs(cat)
    json.dump({"openai-completions": {"gpt-mock": {
        "id": "gpt-mock", "name": "GPT Mock", "api": "openai-completions", "provider": "openai",
        "baseUrl": f"http://127.0.0.1:{port}/v1", "reasoning": False, "input": ["text"],
        "cost": {"input": 1.0, "output": 2.0, "cacheRead": 0.0, "cacheWrite": 0.0},
        "contextWindow": 200000, "maxTokens": 2048}}},
        open(os.path.join(cat, "mock.json"), "w"))
    env = {"PORCUPINE_RS_HOME": home, "OPENAI_API_KEY": "sk-smoke-secret-123", "HOME": tmp}

    # 4. headless -p
    r = run(["--home", home, "--cwd", cwd, "--catalog-dir", cat, "--no-session",
             "--provider", "openai", "--model", "gpt-mock", "-p", "smoke please"], env=env)
    log(f"headless exit={r.returncode} stdout={r.stdout.strip()!r} stderr={r.stderr.strip()!r}")
    assert r.returncode == 0 and r.stdout.strip() == "release smoke ok", r.stderr
    assert Handler.last_path == "/v1/chat/completions", Handler.last_path
    assert Handler.last_auth == "Bearer sk-smoke-secret-123", Handler.last_auth
    assert "smoke please" in Handler.last_body
    log(f"headless mock provider wire check: path={Handler.last_path} auth_header_present=True body_has_prompt=True OK")

    # 5. serve health
    def free_port():
        s = socket.socket(); s.bind(("127.0.0.1", 0)); p = s.getsockname()[1]; s.close(); return p
    sport = free_port()
    proc = subprocess.Popen([BIN, "--home", home, "--cwd", cwd, "--catalog-dir", cat,
                             "--provider", "openai", "--model", "gpt-mock", "--port", str(sport),
                             "serve"], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env={**os.environ, **env})
    try:
        health = None
        deadline = time.time() + 10
        while time.time() < deadline:
            try:
                with urllib.request.urlopen(f"http://127.0.0.1:{sport}/api/health", timeout=1) as resp:
                    health = json.loads(resp.read())
                    break
            except Exception:
                time.sleep(0.1)
        assert health and health["status"] == "ok", f"server health failed: {health}"
        log(f"serve /api/health status=ok name={health['name']} version={health['version']} model={health['model']} OK")
        with urllib.request.urlopen(f"http://127.0.0.1:{sport}/api/sessions", timeout=2) as resp:
            sessions = json.loads(resp.read())
        log(f"serve /api/sessions count={len(sessions['sessions'])} OK")
        with urllib.request.urlopen(f"http://127.0.0.1:{sport}/api/models", timeout=5) as resp:
            models = json.loads(resp.read())
        model_count = models.get("count", len(models.get("models", []))) if isinstance(models, dict) else len(models)
        assert model_count >= 1, models
        log(f"serve /api/models count={model_count} OK")
        with urllib.request.urlopen(f"http://127.0.0.1:{sport}/api/settings", timeout=2) as resp:
            settings = json.loads(resp.read())
        assert isinstance(settings, dict) and settings.get("hud_mode") is not None, settings
        log(f"serve /api/settings keys={len(settings)} OK")
        with urllib.request.urlopen(f"http://127.0.0.1:{sport}/api/tasks", timeout=2) as resp:
            tasks = json.loads(resp.read())
        task_count = tasks.get("tasks", tasks) if isinstance(tasks, dict) else tasks
        log(f"serve /api/tasks count={len(task_count)} OK")
        with urllib.request.urlopen(f"http://127.0.0.1:{sport}/api/memory", timeout=2) as resp:
            memory = json.loads(resp.read())
        assert isinstance(memory, dict) and "user" in memory and "memory" in memory, memory
        log("serve /api/memory OK")
        with urllib.request.urlopen(f"http://127.0.0.1:{sport}/api/bridges", timeout=2) as resp:
            bridges = json.loads(resp.read())
        bridge_list = bridges.get("bridges", bridges) if isinstance(bridges, dict) else bridges
        assert isinstance(bridge_list, list) and len(bridge_list) >= 6, bridges
        log(f"serve /api/bridges count={len(bridge_list)} OK")
        with urllib.request.urlopen(f"http://127.0.0.1:{sport}/api/extensions", timeout=2) as resp:
            extensions = json.loads(resp.read())
        ext_list = extensions.get("extensions", extensions) if isinstance(extensions, dict) else extensions
        assert isinstance(ext_list, list), extensions
        log(f"serve /api/extensions count={len(ext_list)} OK")
    finally:
        proc.send_signal(signal.SIGTERM)
        try: proc.wait(timeout=5)
        except Exception: proc.kill()

srv.server_close()
log("ALL SMOKE CHECKS PASSED")
open(os.path.join(ROOT, "verification", "smoke.log"), "w").write("\n".join(out) + "\n")
