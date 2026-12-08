use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use mediadownloader_core::ToolKind;
use mediadownloader_engine::{Engine, ProcessOutput, ProcessRequest, ProcessRunner, ToolResolver};
use mediadownloader_server::{bind_server, generate_token, ServerConfig, MAX_BODY_BYTES};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message as WsMessage;

const VALID_ORIGIN: &str = "moz-extension://12345678-1234-4abc-8def-1234567890ab";

#[derive(Clone, Default)]
struct MockToolResolver;

impl ToolResolver for MockToolResolver {
    fn resolve(&self, kind: ToolKind, _explicit: Option<&Path>) -> Option<PathBuf> {
        match kind {
            ToolKind::YtDlp => Some(PathBuf::from("/mock/yt-dlp")),
            ToolKind::Ffmpeg => Some(PathBuf::from("/mock/ffmpeg")),
            ToolKind::JavaScriptRuntime => Some(PathBuf::from("/mock/deno")),
        }
    }
}

#[derive(Clone, Default)]
struct MockProcessRunner {
    hold_download_until_cancel: bool,
    hold_probe_until_signal: bool,
    progress_ticks: usize,
    create_output_file: bool,
    probe_started: Option<Arc<AtomicBool>>,
    probe_release: Option<Arc<AtomicBool>>,
    probe_saw_cancel: Option<Arc<AtomicBool>>,
    mid_job_ready: Option<Arc<AtomicBool>>,
    download_release: Option<Arc<AtomicBool>>,
}

impl ProcessRunner for MockProcessRunner {
    fn run(
        &self,
        request: &ProcessRequest,
        cancel: &Arc<AtomicBool>,
        on_line: &mut dyn FnMut(&str),
    ) -> std::io::Result<ProcessOutput> {
        let args = &request.args;
        if args.iter().any(|a| a == "--version" || a == "-version") {
            return Ok(ProcessOutput {
                exit_code: 0,
                cancelled: false,
                output: "mock-tool 1.0.0".to_string(),
            });
        }

        if args.iter().any(|a| a == "--dump-single-json") {
            if let Some(started) = &self.probe_started {
                started.store(true, Ordering::SeqCst);
            }
            if self.hold_probe_until_signal {
                for _ in 0..400 {
                    if cancel.load(Ordering::SeqCst) {
                        if let Some(saw) = &self.probe_saw_cancel {
                            saw.store(true, Ordering::SeqCst);
                        }
                        return Ok(ProcessOutput {
                            exit_code: -1,
                            cancelled: true,
                            output: String::new(),
                        });
                    }
                    if self
                        .probe_release
                        .as_ref()
                        .is_some_and(|r| r.load(Ordering::SeqCst))
                    {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            let payload = json!({
                "id": "abc123",
                "title": "Vidéo de test",
                "duration": 42
            })
            .to_string();
            return Ok(ProcessOutput {
                exit_code: 0,
                cancelled: false,
                output: payload,
            });
        }

        // Download command: emit structured progress lines and optionally wait.
        let ticks = self.progress_ticks.max(1);
        for i in 1..=ticks {
            let downloaded = (i as u64) * 10_000;
            let total = (ticks as u64 + 1) * 10_000;
            on_line(&format!(
                "__MD_PROGRESS__:downloading|{downloaded}|{total}|NA|NA|NA|137"
            ));
        }

        if let Some(ready) = &self.mid_job_ready {
            ready.store(true, Ordering::SeqCst);
        }

        if let Some(release) = &self.download_release {
            for _ in 0..400 {
                if cancel.load(Ordering::SeqCst) {
                    return Ok(ProcessOutput {
                        exit_code: -1,
                        cancelled: true,
                        output: String::new(),
                    });
                }
                if release.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        if self.hold_download_until_cancel {
            for _ in 0..200 {
                if cancel.load(Ordering::SeqCst) {
                    return Ok(ProcessOutput {
                        exit_code: -1,
                        cancelled: true,
                        output: String::new(),
                    });
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        if self.create_output_file {
            if let Some(pos) = args.iter().position(|a| a == "-o") {
                if let Some(template) = args.get(pos + 1) {
                    if let Some(parent) = Path::new(template).parent() {
                        let _ = std::fs::write(parent.join("video.mp4"), b"fake-mp4-bytes");
                    }
                }
            }
        }

        on_line("__MD_PROGRESS__:finished|10000000|10000000|NA|NA|NA|137");
        Ok(ProcessOutput {
            exit_code: 0,
            cancelled: false,
            output: "ok".to_string(),
        })
    }
}

struct TestServer {
    addr: SocketAddr,
    token: String,
    shutdown: Option<oneshot::Sender<()>>,
    server_handle: Option<tokio::task::JoinHandle<()>>,
}

impl TestServer {
    async fn start(runner: MockProcessRunner, max_active_jobs: usize) -> Self {
        Self::start_with_config(runner, move |config| {
            config.max_concurrent_jobs = 1;
            config.max_active_jobs = max_active_jobs;
        })
        .await
    }

    async fn start_with_config<F>(runner: MockProcessRunner, configure: F) -> Self
    where
        F: FnOnce(&mut ServerConfig),
    {
        let token = generate_token().expect("token should generate");
        let mut config = ServerConfig::new(0, token.clone());
        configure(&mut config);

        let engine = Arc::new(Engine::with_runner_and_resolver(runner, MockToolResolver));
        let bound = bind_server(config, engine)
            .await
            .expect("server should bind on loopback");
        let addr = bound.local_addr();
        let (tx, rx) = oneshot::channel();

        let handle = tokio::spawn(async move {
            let _ = bound
                .serve_with_graceful_shutdown(async move {
                    let _ = rx.await;
                })
                .await;
        });

        Self {
            addr,
            token,
            shutdown: Some(tx),
            server_handle: Some(handle),
        }
    }

    fn host_header(&self) -> String {
        format!("127.0.0.1:{}", self.addr.port())
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

struct RawHttpResponse {
    status: u16,
    body: String,
}

async fn send_raw_http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> RawHttpResponse {
    let mut stream = TcpStream::connect(addr)
        .await
        .expect("TCP connect to loopback server should succeed");

    let mut req = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
    for (name, value) in headers {
        req.push_str(&format!("{name}: {value}\r\n"));
    }
    if !body.is_empty()
        && !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("Content-Length"))
    {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    req.push_str(body);

    stream
        .write_all(req.as_bytes())
        .await
        .expect("writing HTTP request should succeed");
    stream.flush().await.expect("flush should succeed");

    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw).await;
    let text = String::from_utf8_lossy(&raw);
    let (head, resp_body) = text
        .split_once("\r\n\r\n")
        .expect("HTTP response should contain header/body separator");
    let status_line = head.lines().next().expect("status line should exist");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code should exist")
        .parse::<u16>()
        .expect("status code should be numeric");

    RawHttpResponse {
        status,
        body: resp_body.to_string(),
    }
}

#[tokio::test]
async fn rejects_bad_host_missing_or_web_origin_and_bad_token() {
    let server = TestServer::start(MockProcessRunner::default(), 4).await;
    let auth = format!("Bearer {}", server.token);
    let host = server.host_header();

    // 1. Bad Host (DNS rebinding) -> 403
    let bad_host = send_raw_http(
        server.addr,
        "GET",
        "/health",
        &[
            ("Host", "evil.example:48791"),
            ("Origin", VALID_ORIGIN),
            ("Authorization", &auth),
        ],
        "",
    )
    .await;
    assert_eq!(bad_host.status, 403);

    // 2. Missing Origin -> 403
    let missing_origin = send_raw_http(
        server.addr,
        "GET",
        "/health",
        &[("Host", &host), ("Authorization", &auth)],
        "",
    )
    .await;
    assert_eq!(missing_origin.status, 403);

    // 3. Web Origin (https://example.com) -> 403
    let web_origin = send_raw_http(
        server.addr,
        "GET",
        "/health",
        &[
            ("Host", &host),
            ("Origin", "https://example.com"),
            ("Authorization", &auth),
        ],
        "",
    )
    .await;
    assert_eq!(web_origin.status, 403);

    // 4. Missing token -> 401
    let no_token = send_raw_http(
        server.addr,
        "GET",
        "/health",
        &[("Host", &host), ("Origin", VALID_ORIGIN)],
        "",
    )
    .await;
    assert_eq!(no_token.status, 401);

    // 5. Wrong token -> 401
    let wrong_token = send_raw_http(
        server.addr,
        "GET",
        "/health",
        &[
            ("Host", &host),
            ("Origin", VALID_ORIGIN),
            ("Authorization", "Bearer 0000000000000000"),
        ],
        "",
    )
    .await;
    assert_eq!(wrong_token.status, 401);

    // 6. WebSocket handshake with bad Origin -> 403
    let mut bad_ws_req = format!("ws://{}/ws?token={}", server.addr, server.token)
        .into_client_request()
        .unwrap();
    bad_ws_req
        .headers_mut()
        .insert("Origin", HeaderValue::from_static("https://example.com"));
    let err = tokio_tungstenite::connect_async(bad_ws_req)
        .await
        .expect_err("WS with https Origin must be rejected");
    let err_str = err.to_string();
    assert!(
        err_str.contains("403"),
        "expected 403 Forbidden on WS bad origin, got: {err_str}"
    );

    // 7. WebSocket handshake with missing Origin -> 403
    let missing_origin_ws = format!("ws://{}/ws?token={}", server.addr, server.token)
        .into_client_request()
        .unwrap();
    let err = tokio_tungstenite::connect_async(missing_origin_ws)
        .await
        .expect_err("WS without Origin must be rejected");
    assert!(
        err.to_string().contains("403"),
        "expected 403 Forbidden on WS missing origin, got: {err}"
    );
}

#[tokio::test]
async fn enforces_json_content_type_and_64_kib_body_limit() {
    let server = TestServer::start(MockProcessRunner::default(), 4).await;
    let auth = format!("Bearer {}", server.token);
    let host = server.host_header();

    // text/plain POST -> 415 Unsupported Media Type
    let text_plain = send_raw_http(
        server.addr,
        "POST",
        "/probe",
        &[
            ("Host", &host),
            ("Origin", VALID_ORIGIN),
            ("Authorization", &auth),
            ("Content-Type", "text/plain"),
        ],
        r#"{"url":"https://example.com/v"}"#,
    )
    .await;
    assert_eq!(text_plain.status, 415);

    // >64 KiB JSON body -> 413 Payload Too Large
    let oversized_url = format!("https://example.com/{}", "a".repeat(MAX_BODY_BYTES + 128));
    let oversized_body = json!({ "url": oversized_url }).to_string();
    let too_large = send_raw_http(
        server.addr,
        "POST",
        "/probe",
        &[
            ("Host", &host),
            ("Origin", VALID_ORIGIN),
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        &oversized_body,
    )
    .await;
    assert_eq!(too_large.status, 413);
}

#[tokio::test]
async fn health_doctor_and_probe_endpoints_succeed() {
    let server = TestServer::start(MockProcessRunner::default(), 4).await;
    let auth = format!("Bearer {}", server.token);
    let host = server.host_header();

    let health = send_raw_http(
        server.addr,
        "GET",
        "/health",
        &[
            ("Host", &host),
            ("Origin", VALID_ORIGIN),
            ("Authorization", &auth),
        ],
        "",
    )
    .await;
    assert_eq!(health.status, 200);
    let health_json: Value = serde_json::from_str(&health.body).unwrap();
    assert_eq!(health_json["status"], "ok");
    assert!(!health_json["version"].as_str().unwrap_or("").is_empty());

    let doctor = send_raw_http(
        server.addr,
        "GET",
        "/doctor",
        &[
            ("Host", &host),
            ("Origin", VALID_ORIGIN),
            ("Authorization", &auth),
        ],
        "",
    )
    .await;
    assert_eq!(doctor.status, 200);
    let doctor_json: Value = serde_json::from_str(&doctor.body).unwrap();
    assert_eq!(doctor_json["ok"], true);
    assert_eq!(doctor_json["tools"]["yt-dlp"]["found"], true);
    assert_eq!(doctor_json["tools"]["ffmpeg"]["found"], true);

    let probe = send_raw_http(
        server.addr,
        "POST",
        "/probe",
        &[
            ("Host", &host),
            ("Origin", VALID_ORIGIN),
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        r#"{"url":"https://example.com/watch?v=abc123"}"#,
    )
    .await;
    assert_eq!(probe.status, 200);
    let probe_json: Value = serde_json::from_str(&probe.body).unwrap();
    assert_eq!(probe_json["id"], "abc123");
    assert_eq!(probe_json["title"], "Vidéo de test");
}

#[tokio::test]
async fn job_lifecycle_streams_ws_events_and_cancels_cleanly() {
    let server = TestServer::start(
        MockProcessRunner {
            hold_download_until_cancel: true,
            ..MockProcessRunner::default()
        },
        2,
    )
    .await;
    let auth = format!("Bearer {}", server.token);
    let host = server.host_header();

    let out_dir = std::env::temp_dir().join(format!("md-server-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&out_dir);

    // Create a job
    let body = json!({
        "url": "https://example.com/watch?v=cancel-me",
        "outputDir": out_dir.to_string_lossy(),
        "discord": true
    })
    .to_string();
    let create = send_raw_http(
        server.addr,
        "POST",
        "/jobs",
        &[
            ("Host", &host),
            ("Origin", VALID_ORIGIN),
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        &body,
    )
    .await;
    assert_eq!(create.status, 202, "body: {}", create.body);
    let create_json: Value = serde_json::from_str(&create.body).unwrap();
    let job_id = create_json["jobId"].as_str().unwrap().to_string();
    assert!(!job_id.is_empty());

    // Connect to /ws/jobs/{id} with ?token= and valid Origin (Firefox WebSocket pattern)
    let mut ws_req = format!(
        "ws://{}/ws/jobs/{}?token={}",
        server.addr, job_id, server.token
    )
    .into_client_request()
    .unwrap();
    ws_req
        .headers_mut()
        .insert("Origin", HeaderValue::from_static(VALID_ORIGIN));

    let (mut ws_stream, _resp) = tokio_tungstenite::connect_async(ws_req)
        .await
        .expect("authorized WS upgrade should succeed");

    // Read replayed + live events until we observe progress, then cancel via DELETE /jobs/{id}
    use futures_util::StreamExt;

    let mut saw_job_event = false;
    let mut saw_progress = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline && !saw_progress {
        if let Ok(Some(Ok(WsMessage::Text(text)))) =
            tokio::time::timeout(Duration::from_secs(2), ws_stream.next()).await
        {
            let ev: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(ev["jobId"], job_id);
            saw_job_event = true;
            if ev["type"] == "progress" {
                saw_progress = true;
            }
        }
    }
    assert!(saw_job_event, "expected at least one job event over WS");
    assert!(saw_progress, "expected download progress event over WS");

    // Cancel running job via DELETE /jobs/{id}
    let cancel_resp = send_raw_http(
        server.addr,
        "DELETE",
        &format!("/jobs/{job_id}"),
        &[
            ("Host", &host),
            ("Origin", VALID_ORIGIN),
            ("Authorization", &auth),
        ],
        "",
    )
    .await;
    assert_eq!(cancel_resp.status, 202);
    let cancel_json: Value = serde_json::from_str(&cancel_resp.body).unwrap();
    assert_eq!(cancel_json["jobId"], job_id);
    assert_eq!(cancel_json["cancelled"], true);

    // Observe cancelled error event on WebSocket
    let mut saw_cancelled = false;
    let cancel_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < cancel_deadline && !saw_cancelled {
        if let Ok(Some(Ok(WsMessage::Text(text)))) =
            tokio::time::timeout(Duration::from_secs(2), ws_stream.next()).await
        {
            let ev: Value = serde_json::from_str(&text).unwrap();
            if ev["type"] == "error" && ev["code"] == "cancelled" {
                saw_cancelled = true;
            }
        }
    }
    assert!(
        saw_cancelled,
        "expected cancelled error event over WS after DELETE /jobs/{{id}}"
    );

    // Deleting an unknown job returns 404 Not Found
    let unknown_cancel = send_raw_http(
        server.addr,
        "DELETE",
        "/jobs/does-not-exist",
        &[
            ("Host", &host),
            ("Origin", VALID_ORIGIN),
            ("Authorization", &auth),
        ],
        "",
    )
    .await;
    assert_eq!(unknown_cancel.status, 404);
    let _ = std::fs::remove_dir_all(&out_dir);
}

#[tokio::test]
async fn rejects_excess_jobs_with_429_too_many_requests() {
    let server = TestServer::start(
        MockProcessRunner {
            hold_download_until_cancel: true,
            ..MockProcessRunner::default()
        },
        1,
    )
    .await;
    let auth = format!("Bearer {}", server.token);
    let host = server.host_header();
    let out_dir = std::env::temp_dir().join(format!("md-server-busy-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&out_dir);
    let body = json!({
        "url": "https://example.com/watch?v=busy",
        "outputDir": out_dir.to_string_lossy()
    })
    .to_string();

    let first = send_raw_http(
        server.addr,
        "POST",
        "/jobs",
        &[
            ("Host", &host),
            ("Origin", VALID_ORIGIN),
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        &body,
    )
    .await;
    assert_eq!(first.status, 202);
    let first_id = serde_json::from_str::<Value>(&first.body).unwrap()["jobId"]
        .as_str()
        .unwrap()
        .to_string();

    let second = send_raw_http(
        server.addr,
        "POST",
        "/jobs",
        &[
            ("Host", &host),
            ("Origin", VALID_ORIGIN),
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        &body,
    )
    .await;
    assert_eq!(second.status, 429);

    // Clean up running job
    let _ = send_raw_http(
        server.addr,
        "DELETE",
        &format!("/jobs/{first_id}"),
        &[
            ("Host", &host),
            ("Origin", VALID_ORIGIN),
            ("Authorization", &auth),
        ],
        "",
    )
    .await;
    let _ = std::fs::remove_dir_all(&out_dir);
}

#[tokio::test]
async fn ws_upgrade_rejects_missing_and_invalid_token_with_401() {
    let server = TestServer::start(MockProcessRunner::default(), 4).await;

    // Missing token on /ws -> 401
    let mut missing_tok_req = format!("ws://{}/ws", server.addr)
        .into_client_request()
        .unwrap();
    missing_tok_req
        .headers_mut()
        .insert("Origin", HeaderValue::from_static(VALID_ORIGIN));
    let err = tokio_tungstenite::connect_async(missing_tok_req)
        .await
        .expect_err("WS without token must be rejected");
    assert!(
        err.to_string().contains("401"),
        "expected 401 Unauthorized on WS missing token, got: {err}"
    );

    // Invalid token on /ws/jobs/{id} -> 401
    let mut invalid_tok_req = format!("ws://{}/ws/jobs/any-id?token=0000invalid", server.addr)
        .into_client_request()
        .unwrap();
    invalid_tok_req
        .headers_mut()
        .insert("Origin", HeaderValue::from_static(VALID_ORIGIN));
    let err = tokio_tungstenite::connect_async(invalid_tok_req)
        .await
        .expect_err("WS with invalid token must be rejected");
    assert!(
        err.to_string().contains("401"),
        "expected 401 Unauthorized on WS invalid token, got: {err}"
    );
}

#[tokio::test]
async fn ws_reconnection_replays_mid_job_and_post_completion_after_many_progress_ticks() {
    use futures_util::StreamExt;

    let mid_job_ready = Arc::new(AtomicBool::new(false));
    let download_release = Arc::new(AtomicBool::new(false));
    let runner = MockProcessRunner {
        progress_ticks: 320,
        create_output_file: true,
        mid_job_ready: Some(Arc::clone(&mid_job_ready)),
        download_release: Some(Arc::clone(&download_release)),
        ..MockProcessRunner::default()
    };
    let server = TestServer::start(runner, 4).await;
    let auth = format!("Bearer {}", server.token);
    let host = server.host_header();

    let out_dir =
        std::env::temp_dir().join(format!("md-server-replay-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&out_dir);
    let _ = std::fs::create_dir_all(&out_dir);

    let body = json!({
        "url": "https://example.com/watch?v=replay-test",
        "outputDir": out_dir.to_string_lossy()
    })
    .to_string();
    let create = send_raw_http(
        server.addr,
        "POST",
        "/jobs",
        &[
            ("Host", &host),
            ("Origin", VALID_ORIGIN),
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        &body,
    )
    .await;
    assert_eq!(create.status, 202, "body: {}", create.body);
    let job_id = serde_json::from_str::<Value>(&create.body).unwrap()["jobId"]
        .as_str()
        .unwrap()
        .to_string();

    // Wait until all 320 progress ticks have been emitted mid-job.
    let wait_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !mid_job_ready.load(Ordering::SeqCst) && tokio::time::Instant::now() < wait_deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        mid_job_ready.load(Ordering::SeqCst),
        "mock runner should have emitted progress ticks"
    );
    // Allow final ticks to be recorded into JobReplayState.
    tokio::time::sleep(Duration::from_millis(50)).await;

    // 1. Mid-job WS reconnection on /ws/jobs/{id}: must still replay sticky `started` and latest `progress`.
    let mut mid_req = format!(
        "ws://{}/ws/jobs/{}?token={}",
        server.addr, job_id, server.token
    )
    .into_client_request()
    .unwrap();
    mid_req
        .headers_mut()
        .insert("Origin", HeaderValue::from_static(VALID_ORIGIN));
    let (mut mid_ws, _) = tokio_tungstenite::connect_async(mid_req)
        .await
        .expect("mid-job WS reconnect should succeed");

    let mut mid_types = Vec::new();
    while let Ok(Some(Ok(WsMessage::Text(text)))) =
        tokio::time::timeout(Duration::from_millis(250), mid_ws.next()).await
    {
        let ev: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(ev["jobId"], job_id);
        mid_types.push(ev["type"].as_str().unwrap_or("").to_string());
    }
    assert!(
        mid_types.iter().any(|t| t == "started"),
        "mid-job replay must preserve sticky started event, got: {mid_types:?}"
    );
    assert!(
        mid_types.iter().any(|t| t == "progress"),
        "mid-job replay must include latest progress event, got: {mid_types:?}"
    );

    // Release download and wait until we observe `completed` on the live socket.
    download_release.store(true, Ordering::SeqCst);
    let mut saw_live_completed = false;
    let live_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < live_deadline && !saw_live_completed {
        if let Ok(Some(Ok(WsMessage::Text(text)))) =
            tokio::time::timeout(Duration::from_secs(2), mid_ws.next()).await
        {
            let ev: Value = serde_json::from_str(&text).unwrap();
            if ev["type"] == "completed" {
                saw_live_completed = true;
            }
        }
    }
    assert!(saw_live_completed, "expected live completed event");
    drop(mid_ws);

    // 2. Post-completion WS reconnection on /ws/jobs/{id}: must replay `started`, `progress`, and `completed`.
    let mut post_req = format!(
        "ws://{}/ws/jobs/{}?token={}",
        server.addr, job_id, server.token
    )
    .into_client_request()
    .unwrap();
    post_req
        .headers_mut()
        .insert("Origin", HeaderValue::from_static(VALID_ORIGIN));
    let (mut post_ws, _) = tokio_tungstenite::connect_async(post_req)
        .await
        .expect("post-completion WS reconnect should succeed");

    let mut post_types = Vec::new();
    while let Ok(Some(Ok(WsMessage::Text(text)))) =
        tokio::time::timeout(Duration::from_millis(250), post_ws.next()).await
    {
        let ev: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(ev["jobId"], job_id);
        post_types.push(ev["type"].as_str().unwrap_or("").to_string());
    }
    assert!(
        post_types.iter().any(|t| t == "started"),
        "post-completion replay must preserve started, got: {post_types:?}"
    );
    assert!(
        post_types.iter().any(|t| t == "progress"),
        "post-completion replay must preserve latest progress, got: {post_types:?}"
    );
    assert!(
        post_types.iter().any(|t| t == "completed"),
        "post-completion replay must preserve terminal completed event, got: {post_types:?}"
    );

    let _ = std::fs::remove_dir_all(&out_dir);
}

#[tokio::test]
async fn probe_enforces_concurrency_limit_timeout_and_disconnect_cancel() {
    // 1. Concurrency saturation (max_concurrent_probes = 1 -> second probe gets 429)
    let probe_started = Arc::new(AtomicBool::new(false));
    let probe_release = Arc::new(AtomicBool::new(false));
    let server = TestServer::start_with_config(
        MockProcessRunner {
            hold_probe_until_signal: true,
            probe_started: Some(Arc::clone(&probe_started)),
            probe_release: Some(Arc::clone(&probe_release)),
            ..MockProcessRunner::default()
        },
        |cfg| {
            cfg.max_concurrent_probes = 1;
            cfg.probe_timeout = Duration::from_secs(5);
        },
    )
    .await;
    let auth = format!("Bearer {}", server.token);
    let host = server.host_header();

    let addr = server.addr;
    let host_clone = host.clone();
    let auth_clone = auth.clone();
    let first_probe = tokio::spawn(async move {
        send_raw_http(
            addr,
            "POST",
            "/probe",
            &[
                ("Host", &host_clone),
                ("Origin", VALID_ORIGIN),
                ("Authorization", &auth_clone),
                ("Content-Type", "application/json"),
            ],
            r#"{"url":"https://example.com/watch?v=slow1"}"#,
        )
        .await
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !probe_started.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(probe_started.load(Ordering::SeqCst));

    let second_probe = send_raw_http(
        server.addr,
        "POST",
        "/probe",
        &[
            ("Host", &host),
            ("Origin", VALID_ORIGIN),
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        r#"{"url":"https://example.com/watch?v=slow2"}"#,
    )
    .await;
    assert_eq!(second_probe.status, 429);

    probe_release.store(true, Ordering::SeqCst);
    let first_resp = first_probe.await.unwrap();
    assert_eq!(first_resp.status, 200);
    drop(server);

    // 2. Subprocess timeout -> 504 Gateway Timeout and sets cancel = true
    let timeout_saw_cancel = Arc::new(AtomicBool::new(false));
    let timeout_server = TestServer::start_with_config(
        MockProcessRunner {
            hold_probe_until_signal: true,
            probe_saw_cancel: Some(Arc::clone(&timeout_saw_cancel)),
            ..MockProcessRunner::default()
        },
        |cfg| {
            cfg.probe_timeout = Duration::from_millis(120);
        },
    )
    .await;
    let auth = format!("Bearer {}", timeout_server.token);
    let host = timeout_server.host_header();
    let timed_out = send_raw_http(
        timeout_server.addr,
        "POST",
        "/probe",
        &[
            ("Host", &host),
            ("Origin", VALID_ORIGIN),
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        r#"{"url":"https://example.com/watch?v=timeout"}"#,
    )
    .await;
    assert_eq!(timed_out.status, 504);

    let cancel_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !timeout_saw_cancel.load(Ordering::SeqCst)
        && tokio::time::Instant::now() < cancel_deadline
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        timeout_saw_cancel.load(Ordering::SeqCst),
        "probe timeout must set cancel = true on the running subprocess"
    );
    drop(timeout_server);

    // 3. Client disconnect mid-probe -> RAII Drop guard sets cancel = true
    let disc_started = Arc::new(AtomicBool::new(false));
    let disc_saw_cancel = Arc::new(AtomicBool::new(false));
    let disc_server = TestServer::start_with_config(
        MockProcessRunner {
            hold_probe_until_signal: true,
            probe_started: Some(Arc::clone(&disc_started)),
            probe_saw_cancel: Some(Arc::clone(&disc_saw_cancel)),
            ..MockProcessRunner::default()
        },
        |cfg| {
            cfg.probe_timeout = Duration::from_secs(10);
        },
    )
    .await;
    let body = r#"{"url":"https://example.com/watch?v=disconnect"}"#;
    let req = format!(
        "POST /probe HTTP/1.1\r\nHost: {}\r\nOrigin: {VALID_ORIGIN}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        disc_server.host_header(),
        disc_server.token,
        body.len()
    );
    let mut stream = TcpStream::connect(disc_server.addr).await.unwrap();
    stream.write_all(req.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();

    let start_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !disc_started.load(Ordering::SeqCst) && tokio::time::Instant::now() < start_deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(disc_started.load(Ordering::SeqCst));
    drop(stream);

    let cancel_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !disc_saw_cancel.load(Ordering::SeqCst) && tokio::time::Instant::now() < cancel_deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        disc_saw_cancel.load(Ordering::SeqCst),
        "client disconnect must trigger CancelOnDrop and cancel the probe subprocess"
    );
}

#[tokio::test]
async fn graceful_shutdown_cancels_active_jobs_and_closes_open_websockets() {
    use futures_util::StreamExt;

    let mut server = TestServer::start(
        MockProcessRunner {
            hold_download_until_cancel: true,
            ..MockProcessRunner::default()
        },
        2,
    )
    .await;
    let auth = format!("Bearer {}", server.token);
    let host = server.host_header();

    let out_dir = std::env::temp_dir().join(format!("md-server-shutdown-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&out_dir);
    let body = json!({
        "url": "https://example.com/watch?v=shutdown-me",
        "outputDir": out_dir.to_string_lossy()
    })
    .to_string();

    let create = send_raw_http(
        server.addr,
        "POST",
        "/jobs",
        &[
            ("Host", &host),
            ("Origin", VALID_ORIGIN),
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        &body,
    )
    .await;
    assert_eq!(create.status, 202);
    let job_id = serde_json::from_str::<Value>(&create.body).unwrap()["jobId"]
        .as_str()
        .unwrap()
        .to_string();

    let mut ws_req = format!(
        "ws://{}/ws/jobs/{}?token={}",
        server.addr, job_id, server.token
    )
    .into_client_request()
    .unwrap();
    ws_req
        .headers_mut()
        .insert("Origin", HeaderValue::from_static(VALID_ORIGIN));
    let (mut ws_stream, _) = tokio_tungstenite::connect_async(ws_req)
        .await
        .expect("WS connect should succeed");

    // Consume initial event so the stream is active
    let _ = tokio::time::timeout(Duration::from_secs(2), ws_stream.next()).await;

    // Trigger graceful shutdown
    if let Some(tx) = server.shutdown.take() {
        let _ = tx.send(());
    }

    // Open WebSocket must close cleanly on shutdown
    let mut closed = false;
    let ws_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < ws_deadline {
        match tokio::time::timeout(Duration::from_secs(1), ws_stream.next()).await {
            Ok(Some(Ok(WsMessage::Close(_)))) | Ok(None) | Ok(Some(Err(_))) => {
                closed = true;
                break;
            }
            Ok(Some(Ok(_))) => continue,
            Err(_) => break,
        }
    }
    assert!(
        closed,
        "open WebSocket stream must close on graceful shutdown"
    );

    // Server task itself must terminate cleanly
    if let Some(handle) = server.server_handle.take() {
        tokio::time::timeout(Duration::from_secs(3), handle)
            .await
            .expect("graceful shutdown must complete promptly")
            .expect("server task should not panic");
    }

    let _ = std::fs::remove_dir_all(&out_dir);
}

#[tokio::test]
async fn rejects_duplicate_and_malformed_security_headers() {
    let server = TestServer::start(MockProcessRunner::default(), 4).await;
    let auth = format!("Bearer {}", server.token);
    let host = server.host_header();

    // Duplicate Origin -> 400
    let dup_origin = send_raw_http(
        server.addr,
        "GET",
        "/health",
        &[
            ("Host", &host),
            ("Origin", VALID_ORIGIN),
            ("Origin", VALID_ORIGIN),
            ("Authorization", &auth),
        ],
        "",
    )
    .await;
    assert_eq!(dup_origin.status, 400);

    // Duplicate Authorization -> 400
    let dup_auth = send_raw_http(
        server.addr,
        "GET",
        "/health",
        &[
            ("Host", &host),
            ("Origin", VALID_ORIGIN),
            ("Authorization", &auth),
            ("Authorization", &auth),
        ],
        "",
    )
    .await;
    assert_eq!(dup_auth.status, 400);

    // Duplicate Content-Type -> 400
    let dup_ct = send_raw_http(
        server.addr,
        "POST",
        "/probe",
        &[
            ("Host", &host),
            ("Origin", VALID_ORIGIN),
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
            ("Content-Type", "application/json"),
        ],
        r#"{"url":"https://example.com/v"}"#,
    )
    .await;
    assert_eq!(dup_ct.status, 400);

    // Malformed Content-Length -> 400
    let bad_cl = send_raw_http(
        server.addr,
        "POST",
        "/probe",
        &[
            ("Host", &host),
            ("Origin", VALID_ORIGIN),
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
            ("Content-Length", "not-a-number"),
        ],
        "",
    )
    .await;
    assert_eq!(bad_cl.status, 400);

    // Overflowing Content-Length -> 400
    let overflow_cl = send_raw_http(
        server.addr,
        "POST",
        "/probe",
        &[
            ("Host", &host),
            ("Origin", VALID_ORIGIN),
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
            ("Content-Length", "99999999999999999999999999999999"),
        ],
        "",
    )
    .await;
    assert_eq!(overflow_cl.status, 400);
}
