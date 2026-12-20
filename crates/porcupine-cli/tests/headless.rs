use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

struct MockServer {
    port: u16,
    stop: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<String>>>,
    join: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop_c = stop.clone();
        let req_c = requests.clone();
        let join = thread::spawn(move || {
            while !stop_c.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 4096];
                        let mut header_end = None;
                        let mut content_len = 0usize;
                        loop {
                            match stream.read(&mut tmp) {
                                Ok(0) => break,
                                Ok(n) => {
                                    buf.extend_from_slice(&tmp[..n]);
                                    if header_end.is_none() {
                                        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                                            header_end = Some(pos + 4);
                                            let head =
                                                String::from_utf8_lossy(&buf[..pos]).to_string();
                                            for line in head.lines() {
                                                let lower = line.to_ascii_lowercase();
                                                if let Some(v) =
                                                    lower.strip_prefix("content-length:")
                                                {
                                                    content_len = v.trim().parse().unwrap_or(0);
                                                }
                                            }
                                        }
                                    }
                                    if let Some(end) = header_end {
                                        if buf.len() >= end + content_len {
                                            break;
                                        }
                                    }
                                }
                                Err(ref e)
                                    if e.kind() == std::io::ErrorKind::WouldBlock
                                        || e.kind() == std::io::ErrorKind::TimedOut =>
                                {
                                    break
                                }
                                Err(_) => break,
                            }
                        }
                        let text = String::from_utf8_lossy(&buf).to_string();
                        req_c.lock().unwrap().push(text);
                        let sse = concat!(
                            "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hello from mock\"},\"finish_reason\":null}]}\n\n",
                            "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":3,\"total_tokens\":8}}\n\n",
                            "data: [DONE]\n\n"
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            sse.len(),
                            sse
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            stop,
            requests,
            join: Some(join),
        }
    }

    fn shutdown(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[test]
fn help_flag_prints_usage() {
    let exe = env!("CARGO_BIN_EXE_porcupine-rs");
    let out = std::process::Command::new(exe)
        .arg("--help")
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("porcupine-rs"), "stdout: {stdout}");
    assert!(stdout.contains("--model"));
    assert!(stdout.contains("serve"));
}

#[test]
fn version_flag_prints_version() {
    let exe = env!("CARGO_BIN_EXE_porcupine-rs");
    let out = std::process::Command::new(exe)
        .arg("--version")
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("porcupine-rs"));
}

#[test]
fn headless_prompt_hits_mock_provider_and_prints_answer() {
    let server = MockServer::start();
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let cwd = tmp.path().join("work");
    let catalog = tmp.path().join("catalog");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&catalog).unwrap();

    let catalog_json = serde_json::json!({
        "openai-completions": {
            "gpt-mock": {
                "id": "gpt-mock",
                "name": "GPT Mock",
                "api": "openai-completions",
                "provider": "openai",
                "baseUrl": format!("http://127.0.0.1:{}/v1", server.port),
                "reasoning": false,
                "input": ["text"],
                "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0},
                "contextWindow": 32000,
                "maxTokens": 1024
            }
        }
    });
    std::fs::write(
        catalog.join("openai-mock.json"),
        serde_json::to_string_pretty(&catalog_json).unwrap(),
    )
    .unwrap();

    let exe = env!("CARGO_BIN_EXE_porcupine-rs");
    let out = std::process::Command::new(exe)
        .args([
            "--home",
            home.to_str().unwrap(),
            "--cwd",
            cwd.to_str().unwrap(),
            "--catalog-dir",
            catalog.to_str().unwrap(),
            "--no-session",
            "--provider",
            "openai",
            "--model",
            "gpt-mock",
            "--mode",
            "auto",
            "-p",
            "say hi to the cli",
        ])
        .env("PORCUPINE_RS_HOME", &home)
        .env("OPENAI_API_KEY", "sk-test-secret-key-123456")
        .env("HOME", tmp.path())
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        out.status.success(),
        "process failed: status={:?}\nstdout={stdout}\nstderr={stderr}",
        out.status
    );
    assert_eq!(stdout.trim(), "hello from mock");

    let reqs = server.requests.lock().unwrap().clone();
    assert!(!reqs.is_empty(), "mock server received no request");
    let first = &reqs[0];
    assert!(
        first.starts_with("POST /v1/chat/completions"),
        "request line: {}",
        first.lines().next().unwrap_or("")
    );
    let lower = first.to_ascii_lowercase();
    assert!(lower.contains("authorization: bearer sk-test-secret-key-123456"));
    assert!(first.contains("say hi to the cli"));
    server.shutdown();
}

#[test]
fn headless_missing_credential_fails_cleanly_without_leaking() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let catalog = tmp.path().join("catalog");
    std::fs::create_dir_all(&catalog).unwrap();
    let catalog_json = serde_json::json!({
        "openai-completions": {
            "gpt-mock": {
                "id": "gpt-mock", "name": "GPT Mock", "api": "openai-completions",
                "provider": "openai", "baseUrl": "http://127.0.0.1:1/v1",
                "input": ["text"], "contextWindow": 1000, "maxTokens": 100
            }
        }
    });
    std::fs::write(catalog.join("m.json"), catalog_json.to_string()).unwrap();
    let exe = env!("CARGO_BIN_EXE_porcupine-rs");
    let out = std::process::Command::new(exe)
        .args([
            "--home",
            home.to_str().unwrap(),
            "--catalog-dir",
            catalog.to_str().unwrap(),
            "--no-session",
            "--provider",
            "openai",
            "--model",
            "gpt-mock",
            "-p",
            "hi",
        ])
        .env_remove("OPENAI_API_KEY")
        .env("PORCUPINE_RS_HOME", &home)
        .env("HOME", tmp.path())
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no credential for provider 'openai'"),
        "stderr: {stderr}"
    );
    assert!(stderr.contains("login openai"));
}
