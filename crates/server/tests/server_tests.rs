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

#[derive(Clone)]
struct MockProcessRunner {
    hold_download_until_cancel: bool,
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

        // Download command: emit structured progress lines and optionally wait until cancelled.
        on_line("__MD_PROGRESS__:downloading|2500000|10000000|NA|NA|NA|137");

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
}

impl TestServer {
    async fn start(runner: MockProcessRunner, max_active_jobs: usize) -> Self {
        let token = generate_token().expect("token should generate");
        let mut config = ServerConfig::new(0, token.clone());
        config.max_concurrent_jobs = 1;
        config.max_active_jobs = max_active_jobs;

        let engine = Arc::new(Engine::with_runner_and_resolver(runner, MockToolResolver));
        let bound = bind_server(config, engine)
            .await
            .expect("server should bind on loopback");
        let addr = bound.local_addr();
        let (tx, rx) = oneshot::channel();

        tokio::spawn(async move {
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
    let server = TestServer::start(
        MockProcessRunner {
            hold_download_until_cancel: false,
        },
        4,
    )
    .await;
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
    let server = TestServer::start(
        MockProcessRunner {
            hold_download_until_cancel: false,
        },
        4,
    )
    .await;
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
    let server = TestServer::start(
        MockProcessRunner {
            hold_download_until_cancel: false,
        },
        4,
    )
    .await;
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
