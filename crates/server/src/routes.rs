use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::rejection::JsonRejection;
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{DefaultBodyLimit, Path, State, WebSocketUpgrade};
use axum::http::StatusCode;
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use mediadownloader_core::{Command, DoctorTool, DoctorTools, Event, ExitCode, Options};
use mediadownloader_engine::{ProcessRunner, ToolResolver};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{watch, Semaphore};

use crate::jobs::{EnqueueError, JobManager, SequencedJobEvent};
use crate::models::{
    CancelJobResponse, CreateJobRequest, CreateJobResponse, DoctorReport, ErrorResponse,
    HealthResponse, ProbeRequest,
};
use crate::security::{security_middleware, SecurityPolicy, MAX_BODY_BYTES};

/// Shared router state passed to HTTP and WebSocket handlers.
pub struct AppState<R, T> {
    pub jobs: JobManager<R, T>,
    pub probe_semaphore: Arc<Semaphore>,
    pub doctor_semaphore: Arc<Semaphore>,
    pub probe_timeout: Duration,
    pub doctor_timeout: Duration,
}

impl<R, T> Clone for AppState<R, T> {
    fn clone(&self) -> Self {
        Self {
            jobs: self.jobs.clone(),
            probe_semaphore: Arc::clone(&self.probe_semaphore),
            doctor_semaphore: Arc::clone(&self.doctor_semaphore),
            probe_timeout: self.probe_timeout,
            doctor_timeout: self.doctor_timeout,
        }
    }
}

/// RAII guard that sets `cancel = true` if dropped before [`CancelOnDrop::disarm`] is called
/// (e.g., when an HTTP client disconnects mid-request).
struct CancelOnDrop {
    cancel: Arc<AtomicBool>,
    armed: bool,
}

impl CancelOnDrop {
    fn new(cancel: Arc<AtomicBool>) -> Self {
        Self {
            cancel,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.cancel.store(true, Ordering::SeqCst);
        }
    }
}

/// Builds the Axum router with all REST/WS routes, 64 KiB body limit, and security middleware.
pub fn build_router<R, T>(state: AppState<R, T>, policy: SecurityPolicy) -> Router
where
    R: ProcessRunner + 'static,
    T: ToolResolver + 'static,
{
    Router::new()
        .route("/health", get(health_handler))
        .route("/doctor", get(doctor_handler::<R, T>))
        .route("/probe", post(probe_handler::<R, T>))
        .route("/jobs", post(create_job_handler::<R, T>))
        .route("/jobs/{id}", delete(cancel_job_handler::<R, T>))
        .route("/ws", get(ws_all_handler::<R, T>))
        .route("/ws/jobs/{id}", get(ws_job_handler::<R, T>))
        .with_state(state)
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(middleware::from_fn_with_state(policy, security_middleware))
}

async fn health_handler() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
    })
}

async fn doctor_handler<R, T>(State(state): State<AppState<R, T>>) -> Response
where
    R: ProcessRunner + 'static,
    T: ToolResolver + 'static,
{
    let Ok(permit) = Arc::clone(&state.doctor_semaphore).try_acquire_owned() else {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(ErrorResponse::new(
                "too_many_requests",
                "Trop de diagnostics en cours. Veuillez réessayer plus tard.",
            )),
        )
            .into_response();
    };

    let engine = state.jobs.engine();
    let cancel = Arc::new(AtomicBool::new(false));
    let mut cancel_guard = CancelOnDrop::new(Arc::clone(&cancel));
    let worker_cancel = Arc::clone(&cancel);

    let handle = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let options = Options {
            command: Command::Doctor,
            ..Options::default()
        };
        let mut events = Vec::new();
        let exit_code = engine.doctor(&options, &mut events, &worker_cancel);
        (exit_code, events)
    });

    let result = match tokio::time::timeout(state.doctor_timeout, handle).await {
        Ok(res) => {
            cancel_guard.disarm();
            res
        }
        Err(_elapsed) => {
            cancel.store(true, Ordering::SeqCst);
            return (
                StatusCode::GATEWAY_TIMEOUT,
                Json(ErrorResponse::new(
                    "timeout",
                    "Le diagnostic a dépassé le délai maximal autorisé.",
                )),
            )
                .into_response();
        }
    };

    let (exit_code, events) = match result {
        Ok(res) => res,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse::new(
                    "internal_error",
                    format!("Erreur interne lors du diagnostic : {err}"),
                )),
            )
                .into_response();
        }
    };

    let mut tools = DoctorTools {
        yt_dlp: DoctorTool::missing(),
        ffmpeg: DoctorTool::missing(),
        javascript_runtime: DoctorTool::missing(),
    };
    let mut logs = Vec::new();

    for event in events {
        match event {
            Event::Doctor { tools: found } => tools = found,
            Event::Log { message, .. } => logs.push(message),
            _ => {}
        }
    }

    let report = DoctorReport {
        ok: exit_code == ExitCode::Ok,
        tools,
        logs,
    };

    (StatusCode::OK, Json(report)).into_response()
}

fn map_json_rejection(rejection: JsonRejection) -> Response {
    match rejection {
        JsonRejection::BytesRejection(_) => (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(ErrorResponse::new(
                "payload_too_large",
                "Le corps de la requête dépasse la limite autorisée de 64 Kio.",
            )),
        )
            .into_response(),
        JsonRejection::MissingJsonContentType(_) => (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Json(ErrorResponse::new(
                "unsupported_media_type",
                "Le type de contenu doit être application/json.",
            )),
        )
            .into_response(),
        _ => (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::new(
                "invalid_json",
                "Le corps JSON de la requête est invalide.",
            )),
        )
            .into_response(),
    }
}

async fn probe_handler<R, T>(
    State(state): State<AppState<R, T>>,
    payload: Result<Json<ProbeRequest>, JsonRejection>,
) -> Response
where
    R: ProcessRunner + 'static,
    T: ToolResolver + 'static,
{
    let Json(request) = match payload {
        Ok(req) => req,
        Err(rejection) => return map_json_rejection(rejection),
    };

    let options = match request.to_options() {
        Ok(opts) => opts,
        Err(message) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse::new("invalid_arguments", message)),
            )
                .into_response();
        }
    };

    let Ok(permit) = Arc::clone(&state.probe_semaphore).try_acquire_owned() else {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(ErrorResponse::new(
                "too_many_requests",
                "Trop d'inspections en cours. Veuillez réessayer plus tard.",
            )),
        )
            .into_response();
    };

    let engine = state.jobs.engine();
    let cancel = Arc::new(AtomicBool::new(false));
    let mut cancel_guard = CancelOnDrop::new(Arc::clone(&cancel));
    let worker_cancel = Arc::clone(&cancel);

    let handle = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut events = Vec::new();
        let exit_code = engine.probe(&options, &mut events, &worker_cancel);
        (exit_code, events)
    });

    let result = match tokio::time::timeout(state.probe_timeout, handle).await {
        Ok(res) => {
            cancel_guard.disarm();
            res
        }
        Err(_elapsed) => {
            cancel.store(true, Ordering::SeqCst);
            return (
                StatusCode::GATEWAY_TIMEOUT,
                Json(ErrorResponse::new(
                    "timeout",
                    "L'inspection de la vidéo a dépassé le délai maximal autorisé.",
                )),
            )
                .into_response();
        }
    };

    let (exit_code, events) = match result {
        Ok(res) => res,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse::new(
                    "internal_error",
                    format!("Erreur interne lors de l'inspection : {err}"),
                )),
            )
                .into_response();
        }
    };

    if exit_code == ExitCode::Ok {
        if let Some(data) = events.iter().find_map(|ev| match ev {
            Event::Probe { data } => Some(data.clone()),
            _ => None,
        }) {
            return (StatusCode::OK, Json(data)).into_response();
        }
    }

    let (code, message) = events
        .into_iter()
        .rev()
        .find_map(|ev| match ev {
            Event::Error { code, message } => Some((code, message)),
            _ => None,
        })
        .unwrap_or_else(|| {
            (
                "probe_failed".to_string(),
                "L'inspection de la vidéo a échoué.".to_string(),
            )
        });

    let status = match exit_code {
        ExitCode::BadArgs => StatusCode::BAD_REQUEST,
        ExitCode::MissingTool => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::BAD_GATEWAY,
    };

    (status, Json(ErrorResponse::new(code, message))).into_response()
}

async fn create_job_handler<R, T>(
    State(state): State<AppState<R, T>>,
    payload: Result<Json<CreateJobRequest>, JsonRejection>,
) -> Response
where
    R: ProcessRunner + 'static,
    T: ToolResolver + 'static,
{
    let Json(request) = match payload {
        Ok(req) => req,
        Err(rejection) => return map_json_rejection(rejection),
    };

    let options = match request.to_options() {
        Ok(opts) => opts,
        Err(message) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse::new("invalid_arguments", message)),
            )
                .into_response();
        }
    };

    match state.jobs.enqueue(options) {
        Ok(job_id) => (StatusCode::ACCEPTED, Json(CreateJobResponse { job_id })).into_response(),
        Err(EnqueueError::QueueFull) => (
            StatusCode::TOO_MANY_REQUESTS,
            Json(ErrorResponse::new(
                "too_many_requests",
                "Trop de téléchargements en cours ou en attente. Veuillez réessayer plus tard.",
            )),
        )
            .into_response(),
        Err(EnqueueError::ShuttingDown) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ErrorResponse::new(
                "shutting_down",
                "Le démon est en cours d'arrêt et n'accepte plus de nouvelles tâches.",
            )),
        )
            .into_response(),
        Err(EnqueueError::IdGeneration(message)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse::new("internal_error", message)),
        )
            .into_response(),
    }
}

async fn cancel_job_handler<R, T>(
    State(state): State<AppState<R, T>>,
    Path(job_id): Path<String>,
) -> Response
where
    R: ProcessRunner + 'static,
    T: ToolResolver + 'static,
{
    if state.jobs.cancel(&job_id) {
        (
            StatusCode::ACCEPTED,
            Json(CancelJobResponse {
                job_id,
                cancelled: true,
            }),
        )
            .into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::new("job_not_found", "Tâche introuvable.")),
        )
            .into_response()
    }
}

async fn ws_all_handler<R, T>(State(state): State<AppState<R, T>>, ws: WebSocketUpgrade) -> Response
where
    R: ProcessRunner + 'static,
    T: ToolResolver + 'static,
{
    let Some((snapshot, rx)) = state.jobs.subscribe(None) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let shutdown_rx = state.jobs.shutdown_receiver();
    ws.on_upgrade(move |socket| stream_events(socket, snapshot, rx, shutdown_rx, None))
}

async fn ws_job_handler<R, T>(
    State(state): State<AppState<R, T>>,
    Path(job_id): Path<String>,
    ws: WebSocketUpgrade,
) -> Response
where
    R: ProcessRunner + 'static,
    T: ToolResolver + 'static,
{
    let Some((snapshot, rx)) = state.jobs.subscribe(Some(&job_id)) else {
        return (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse::new("job_not_found", "Tâche introuvable.")),
        )
            .into_response();
    };
    let shutdown_rx = state.jobs.shutdown_receiver();
    ws.on_upgrade(move |socket| stream_events(socket, snapshot, rx, shutdown_rx, Some(job_id)))
}

async fn stream_events(
    mut socket: WebSocket,
    snapshot: Vec<SequencedJobEvent>,
    mut rx: tokio::sync::broadcast::Receiver<SequencedJobEvent>,
    mut shutdown_rx: watch::Receiver<bool>,
    job_filter: Option<String>,
) {
    if *shutdown_rx.borrow() {
        let _ = socket.send(Message::Close(None)).await;
        return;
    }

    let mut last_seq = 0u64;

    for ev in snapshot {
        last_seq = ev.seq;
        if send_job_event(&mut socket, &ev).await.is_err() {
            return;
        }
    }

    loop {
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    let _ = socket.send(Message::Close(None)).await;
                    break;
                }
            }
            recv = rx.recv() => {
                match recv {
                    Ok(ev) => {
                        if ev.seq <= last_seq {
                            continue;
                        }
                        if job_filter.as_deref().is_some_and(|id| ev.payload.job_id != id) {
                            continue;
                        }
                        last_seq = ev.seq;
                        if send_job_event(&mut socket, &ev).await.is_err() {
                            break;
                        }
                    }
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Ping(payload))) => {
                        if socket.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Err(_)) => break,
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

async fn send_job_event(socket: &mut WebSocket, ev: &SequencedJobEvent) -> Result<(), ()> {
    let Ok(json) = serde_json::to_string(&ev.payload) else {
        return Ok(());
    };
    socket
        .send(Message::Text(json.into()))
        .await
        .map_err(|_| ())
}
