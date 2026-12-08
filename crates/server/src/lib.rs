pub mod jobs;
pub mod models;
pub mod routes;
pub mod security;
pub mod token;

use std::future::Future;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use mediadownloader_engine::{Engine, ProcessRunner, ToolResolver};
use tokio::net::TcpListener;

pub use jobs::{
    EnqueueError, JobManager, SequencedJobEvent, DEFAULT_MAX_ACTIVE_JOBS,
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

/// Configuration for starting the local HTTP/WebSocket daemon.
#[derive(Debug, Clone)]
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
    /// Number of recent events kept in the replay ring buffer.
    pub ring_buffer_capacity: usize,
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
        }
    }
}

/// Resolved token and token file path for CLI daemon startup.
#[derive(Debug, Clone)]
pub struct ResolvedToken {
    pub path: PathBuf,
    pub token: String,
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
}

impl BoundServer {
    /// Returns the actual bound loopback socket address (`127.0.0.1:<port>`).
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Runs the HTTP/WebSocket server until the `shutdown` future resolves.
    pub async fn serve_with_graceful_shutdown<F>(self, shutdown: F) -> io::Result<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        axum::serve(self.listener, self.router)
            .with_graceful_shutdown(shutdown)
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
    );
    let router = build_router(AppState { jobs }, policy);

    Ok(BoundServer {
        listener,
        local_addr,
        router,
    })
}
