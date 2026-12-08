pub mod jobs;
pub mod models;
pub mod routes;
pub mod security;
pub mod token;

use std::fmt;
use std::future::Future;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use mediadownloader_engine::{Engine, ProcessRunner, ToolResolver};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

pub use jobs::{
    EnqueueError, JobManager, SequencedJobEvent, DEFAULT_JOB_TIMEOUT, DEFAULT_MAX_ACTIVE_JOBS,
    DEFAULT_MAX_CONCURRENT_JOBS, DEFAULT_RING_BUFFER_CAPACITY,
};
pub use models::{
    CancelJobResponse, CreateJobRequest, CreateJobResponse, DoctorReport, ErrorBody, ErrorResponse,
    HealthResponse, JobEvent, ProbeRequest,
};
pub use security::{is_valid_moz_extension_origin, SecurityPolicy, MAX_BODY_BYTES};
pub use token::{
    constant_time_eq, default_token_path, generate_token, is_valid_token_format,
    load_or_create_token, TOKEN_BYTE_LEN, TOKEN_HEX_LEN,
};

use crate::routes::{build_router, AppState};

/// Default TCP port for the local MediaDownloader daemon (`127.0.0.1:48791`).
pub const DEFAULT_PORT: u16 = 48791;
/// Default timeout for `POST /probe` subprocess execution (`60 seconds`).
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(60);
/// Default timeout for `GET /doctor` subprocess execution (`60 seconds`).
pub const DEFAULT_DOCTOR_TIMEOUT: Duration = Duration::from_secs(60);
/// Default maximum number of concurrent `POST /probe` requests before returning `429`.
pub const DEFAULT_MAX_CONCURRENT_PROBES: usize = 4;
/// Default maximum number of concurrent `GET /doctor` requests before returning `429`.
pub const DEFAULT_MAX_CONCURRENT_DOCTORS: usize = 2;

/// Configuration for starting the local HTTP/WebSocket daemon.
#[derive(Clone)]
pub struct ServerConfig {
    /// Port to bind on `127.0.0.1`. Use `0` in tests to request an ephemeral port.
    pub port: u16,
    /// Shared secret 256-bit hex token required on all routes.
    pub token: String,
    /// Optional explicit allowlist of exact `Origin` values.
    /// When empty, any valid `moz-extension://<uuid>` origin is accepted.
    pub allowed_origins: Vec<String>,
    /// Test-only escape hatch allowing requests without an `Origin` header.
    /// Always `false` in production `serve`.
    pub allow_missing_origin: bool,
    /// Maximum number of concurrently running download jobs.
    pub max_concurrent_jobs: usize,
    /// Maximum total number of queued + running download jobs before returning `429`.
    pub max_active_jobs: usize,
    /// Number of recent `Log` events kept per job for WebSocket replay.
    pub ring_buffer_capacity: usize,
    /// Maximum duration for a `POST /probe` request before cancelling the subprocess (`504`).
    pub probe_timeout: Duration,
    /// Maximum duration for a `GET /doctor` request before cancelling the subprocess (`504`).
    pub doctor_timeout: Duration,
    /// Maximum duration for a download job before triggering watchdog cancellation.
    pub job_timeout: Duration,
    /// Maximum number of concurrent `POST /probe` requests before returning `429`.
    pub max_concurrent_probes: usize,
    /// Maximum number of concurrent `GET /doctor` requests before returning `429`.
    pub max_concurrent_doctors: usize,
}

impl fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerConfig")
            .field("port", &self.port)
            .field("token", &"[REDACTED]")
            .field("allowed_origins", &self.allowed_origins)
            .field("allow_missing_origin", &self.allow_missing_origin)
            .field("max_concurrent_jobs", &self.max_concurrent_jobs)
            .field("max_active_jobs", &self.max_active_jobs)
            .field("ring_buffer_capacity", &self.ring_buffer_capacity)
            .field("probe_timeout", &self.probe_timeout)
            .field("doctor_timeout", &self.doctor_timeout)
            .field("job_timeout", &self.job_timeout)
            .field("max_concurrent_probes", &self.max_concurrent_probes)
            .field("max_concurrent_doctors", &self.max_concurrent_doctors)
            .finish()
    }
}

impl ServerConfig {
    /// Creates a production-hardened configuration with the given port and secret token.
    #[must_use]
    pub fn new(port: u16, token: String) -> Self {
        Self {
            port,
            token,
            allowed_origins: Vec::new(),
            allow_missing_origin: false,
            max_concurrent_jobs: DEFAULT_MAX_CONCURRENT_JOBS,
            max_active_jobs: DEFAULT_MAX_ACTIVE_JOBS,
            ring_buffer_capacity: DEFAULT_RING_BUFFER_CAPACITY,
            probe_timeout: DEFAULT_PROBE_TIMEOUT,
            doctor_timeout: DEFAULT_DOCTOR_TIMEOUT,
            job_timeout: DEFAULT_JOB_TIMEOUT,
            max_concurrent_probes: DEFAULT_MAX_CONCURRENT_PROBES,
            max_concurrent_doctors: DEFAULT_MAX_CONCURRENT_DOCTORS,
        }
    }
}

/// Resolved token and token file path for CLI daemon startup.
#[derive(Clone)]
pub struct ResolvedToken {
    pub path: PathBuf,
    pub token: String,
}

impl fmt::Debug for ResolvedToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedToken")
            .field("path", &self.path)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

/// Resolves the token file path (using `explicit` or the default user config path)
/// and loads or creates the 256-bit secret token.
pub fn resolve_and_load_token(explicit: Option<PathBuf>) -> io::Result<ResolvedToken> {
    let path = match explicit {
        Some(path) => path,
        None => default_token_path()?,
    };
    let token = load_or_create_token(&path)?;
    Ok(ResolvedToken { path, token })
}

/// A bound loopback HTTP/WebSocket server ready to serve requests.
pub struct BoundServer {
    listener: TcpListener,
    local_addr: SocketAddr,
    router: Router,
    on_shutdown: Box<dyn FnOnce() + Send>,
}

impl BoundServer {
    /// Returns the actual bound loopback socket address (`127.0.0.1:<port>`).
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Runs the HTTP/WebSocket server until the `shutdown` future resolves,
    /// cancelling active jobs and closing open WebSocket streams cleanly.
    pub async fn serve_with_graceful_shutdown<F>(self, shutdown: F) -> io::Result<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let on_shutdown = self.on_shutdown;
        axum::serve(self.listener, self.router)
            .with_graceful_shutdown(async move {
                shutdown.await;
                on_shutdown();
            })
            .await
    }

    /// Runs the HTTP/WebSocket server until `Ctrl+C` is received.
    pub async fn serve(self) -> io::Result<()> {
        self.serve_with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
    }
}

/// Binds the daemon strictly to `127.0.0.1:<config.port>` and builds the secured router.
pub async fn bind_server<R, T>(
    config: ServerConfig,
    engine: Arc<Engine<R, T>>,
) -> io::Result<BoundServer>
where
    R: ProcessRunner + 'static,
    T: ToolResolver + 'static,
{
    let bind_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, config.port));
    let listener = TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;

    let policy = SecurityPolicy {
        expected_host: format!("127.0.0.1:{}", local_addr.port()),
        token: config.token,
        allowed_origins: config.allowed_origins,
        allow_missing_origin: config.allow_missing_origin,
    };

    let jobs = JobManager::new(
        engine,
        config.max_concurrent_jobs,
        config.max_active_jobs,
        config.ring_buffer_capacity,
        config.job_timeout,
    );
    let shutdown_jobs = jobs.clone();
    let state = AppState {
        jobs,
        probe_semaphore: Arc::new(Semaphore::new(config.max_concurrent_probes.max(1))),
        doctor_semaphore: Arc::new(Semaphore::new(config.max_concurrent_doctors.max(1))),
        probe_timeout: config.probe_timeout,
        doctor_timeout: config.doctor_timeout,
    };
    let router = build_router(state, policy);

    Ok(BoundServer {
        listener,
        local_addr,
        router,
        on_shutdown: Box::new(move || shutdown_jobs.shutdown()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_impls_redact_secret_token() {
        let secret = "deadbeef".repeat(8);
        let config = ServerConfig::new(DEFAULT_PORT, secret.clone());
        let config_dbg = format!("{config:?}");
        assert!(config_dbg.contains("[REDACTED]"));
        assert!(!config_dbg.contains(&secret));

        let resolved = ResolvedToken {
            path: PathBuf::from("/tmp/token"),
            token: secret.clone(),
        };
        let resolved_dbg = format!("{resolved:?}");
        assert!(resolved_dbg.contains("[REDACTED]"));
        assert!(!resolved_dbg.contains(&secret));
    }
}
