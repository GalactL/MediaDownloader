use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mediadownloader_core::{Event, Options};
use mediadownloader_engine::{Engine, EventSink, ProcessRunner, ToolResolver};
use tokio::sync::{broadcast, watch, Notify, Semaphore};

use crate::models::JobEvent;
use crate::token::generate_job_id;

/// Default maximum number of concurrently executing download jobs.
pub const DEFAULT_MAX_CONCURRENT_JOBS: usize = 2;
/// Default maximum number of active (queued + running) jobs before returning `429`.
pub const DEFAULT_MAX_ACTIVE_JOBS: usize = 8;
/// Default maximum number of recent `Log` events retained per job for WS replay.
pub const DEFAULT_RING_BUFFER_CAPACITY: usize = 256;
/// Default watchdog timeout for a single download job (`30 minutes`).
pub const DEFAULT_JOB_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Maximum number of completed job records retained for history / WS lookup.
const MAX_RETAINED_JOBS: usize = 64;
/// Grace period after setting `cancel = true` on job timeout before abandoning the blocking worker.
const JOB_TIMEOUT_GRACE: Duration = Duration::from_secs(5);

/// A [`JobEvent`] paired with a monotonic sequence number for gap-free replay.
#[derive(Debug, Clone)]
pub struct SequencedJobEvent {
    pub seq: u64,
    pub payload: JobEvent,
}

/// Errors that can occur when enqueuing a download job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnqueueError {
    /// Active (queued + running) job limit reached.
    QueueFull,
    /// Server is shutting down and no longer accepts new jobs.
    ShuttingDown,
    /// Failed to generate a unique job identifier.
    IdGeneration(String),
}

/// Bounded per-job replay state so high-volume progress ticks never evict sticky
/// lifecycle headers (`Started`, `EncodingPlan`), terminal events (`Completed`/`Error`),
/// or another job's events.
struct JobReplayState {
    started: Option<SequencedJobEvent>,
    latest_phase: Option<SequencedJobEvent>,
    encoding_plan: Option<SequencedJobEvent>,
    latest_progress: Option<SequencedJobEvent>,
    recent_logs: VecDeque<SequencedJobEvent>,
    terminal: Option<SequencedJobEvent>,
    max_logs: usize,
}

impl JobReplayState {
    fn new(max_logs: usize) -> Self {
        Self {
            started: None,
            latest_phase: None,
            encoding_plan: None,
            latest_progress: None,
            recent_logs: VecDeque::with_capacity(max_logs.min(64)),
            terminal: None,
            max_logs,
        }
    }

    fn record(&mut self, ev: SequencedJobEvent) {
        match &ev.payload.event {
            Event::Started { .. } => self.started = Some(ev),
            Event::Phase { .. } => self.latest_phase = Some(ev),
            Event::EncodingPlan { .. } => self.encoding_plan = Some(ev),
            Event::Progress { .. } => self.latest_progress = Some(ev),
            Event::Completed { .. } | Event::Error { .. } => self.terminal = Some(ev),
            Event::Log { .. } | Event::Doctor { .. } | Event::Probe { .. } => {
                if self.max_logs > 0 {
                    if self.recent_logs.len() >= self.max_logs {
                        self.recent_logs.pop_front();
                    }
                    self.recent_logs.push_back(ev);
                }
            }
        }
    }

    fn collect_into(&self, out: &mut Vec<SequencedJobEvent>) {
        if let Some(ev) = &self.started {
            out.push(ev.clone());
        }
        if let Some(ev) = &self.latest_phase {
            out.push(ev.clone());
        }
        if let Some(ev) = &self.encoding_plan {
            out.push(ev.clone());
        }
        if let Some(ev) = &self.latest_progress {
            out.push(ev.clone());
        }
        out.extend(self.recent_logs.iter().cloned());
        if let Some(ev) = &self.terminal {
            out.push(ev.clone());
        }
    }

    fn has_terminal(&self) -> bool {
        self.terminal.is_some()
    }
}

struct JobEntry {
    cancel: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
    finished: bool,
    replay: JobReplayState,
}

struct JobRegistry {
    next_seq: u64,
    active_count: usize,
    shutting_down: bool,
    jobs: HashMap<String, JobEntry>,
    job_order: VecDeque<String>,
    per_job_log_capacity: usize,
}

impl JobRegistry {
    fn new(per_job_log_capacity: usize) -> Self {
        Self {
            next_seq: 1,
            active_count: 0,
            shutting_down: false,
            jobs: HashMap::new(),
            job_order: VecDeque::new(),
            per_job_log_capacity,
        }
    }

    fn push_event(&mut self, job_id: &str, event: Event) -> SequencedJobEvent {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);

        let sequenced = SequencedJobEvent {
            seq,
            payload: JobEvent {
                job_id: job_id.to_string(),
                event,
            },
        };

        if let Some(entry) = self.jobs.get_mut(job_id) {
            entry.replay.record(sequenced.clone());
        }
        sequenced
    }

    fn prune_finished_jobs(&mut self) {
        while self.job_order.len() > MAX_RETAINED_JOBS {
            let Some(removed) = self
                .job_order
                .pop_front_if(|oldest| self.jobs.get(oldest).is_some_and(|entry| entry.finished))
            else {
                break;
            };
            self.jobs.remove(&removed);
        }
    }
}

/// Manages bounded download job execution, cancellation, and WebSocket event streaming.
pub struct JobManager<R, T> {
    engine: Arc<Engine<R, T>>,
    semaphore: Arc<Semaphore>,
    max_active_jobs: usize,
    job_timeout: Duration,
    tx: broadcast::Sender<SequencedJobEvent>,
    shutdown_tx: watch::Sender<bool>,
    registry: Arc<Mutex<JobRegistry>>,
}

impl<R, T> Clone for JobManager<R, T> {
    fn clone(&self) -> Self {
        Self {
            engine: Arc::clone(&self.engine),
            semaphore: Arc::clone(&self.semaphore),
            max_active_jobs: self.max_active_jobs,
            job_timeout: self.job_timeout,
            tx: self.tx.clone(),
            shutdown_tx: self.shutdown_tx.clone(),
            registry: Arc::clone(&self.registry),
        }
    }
}

impl<R: ProcessRunner + 'static, T: ToolResolver + 'static> JobManager<R, T> {
    /// Creates a new [`JobManager`] backed by `engine`.
    #[must_use]
    pub fn new(
        engine: Arc<Engine<R, T>>,
        max_concurrent_jobs: usize,
        max_active_jobs: usize,
        ring_capacity: usize,
        job_timeout: Duration,
    ) -> Self {
        let concurrency = max_concurrent_jobs.max(1);
        let max_active = max_active_jobs.max(concurrency);
        let log_cap = ring_capacity.max(1);
        let (tx, _) = broadcast::channel(log_cap.max(64));
        let (shutdown_tx, _) = watch::channel(false);

        Self {
            engine,
            semaphore: Arc::new(Semaphore::new(concurrency)),
            max_active_jobs: max_active,
            job_timeout,
            tx,
            shutdown_tx,
            registry: Arc::new(Mutex::new(JobRegistry::new(log_cap))),
        }
    }

    /// Returns a reference to the underlying [`Engine`].
    #[must_use]
    pub fn engine(&self) -> Arc<Engine<R, T>> {
        Arc::clone(&self.engine)
    }

    /// Returns a receiver that resolves to `true` when [`JobManager::shutdown`] is invoked.
    #[must_use]
    pub fn shutdown_receiver(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    /// Cancels all queued and running jobs and signals all open WebSocket streams to close cleanly.
    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        let mut guard = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        guard.shutting_down = true;
        for entry in guard.jobs.values() {
            if !entry.finished {
                entry.cancel.store(true, Ordering::SeqCst);
                entry.cancel_notify.notify_waiters();
            }
        }
        self.semaphore.close();
    }

    /// Records `event` into the job's bounded replay state and broadcasts it to all active WS subscribers.
    fn publish(&self, job_id: &str, event: Event) {
        let sequenced = {
            let mut guard = self.registry.lock().unwrap_or_else(|e| e.into_inner());
            guard.push_event(job_id, event)
        };
        let _ = self.tx.send(sequenced);
    }

    fn has_terminal_event(&self, job_id: &str) -> bool {
        let guard = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .jobs
            .get(job_id)
            .is_some_and(|entry| entry.replay.has_terminal())
    }

    /// Marks a job as finished and decrements the active job counter.
    fn mark_finished(&self, job_id: &str) {
        let mut guard = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.jobs.get_mut(job_id) {
            if !entry.finished {
                entry.finished = true;
                guard.active_count = guard.active_count.saturating_sub(1);
            }
        }
        guard.prune_finished_jobs();
    }

    /// Enqueues a new download job and spawns its background worker task.
    pub fn enqueue(&self, options: Options) -> Result<String, EnqueueError> {
        let job_id =
            generate_job_id().map_err(|err| EnqueueError::IdGeneration(err.to_string()))?;
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_notify = Arc::new(Notify::new());

        {
            let mut guard = self.registry.lock().unwrap_or_else(|e| e.into_inner());
            if guard.shutting_down {
                return Err(EnqueueError::ShuttingDown);
            }
            if guard.active_count >= self.max_active_jobs {
                return Err(EnqueueError::QueueFull);
            }

            let per_job_log_capacity = guard.per_job_log_capacity;
            guard.active_count += 1;
            guard.jobs.insert(
                job_id.clone(),
                JobEntry {
                    cancel: Arc::clone(&cancel),
                    cancel_notify: Arc::clone(&cancel_notify),
                    finished: false,
                    replay: JobReplayState::new(per_job_log_capacity),
                },
            );
            guard.job_order.push_back(job_id.clone());
            let queued = guard.push_event(
                &job_id,
                Event::Phase {
                    stage: "queued".to_string(),
                },
            );
            let _ = self.tx.send(queued);
        }

        let manager = self.clone();
        let spawned_job_id = job_id.clone();

        tokio::spawn(async move {
            let permit = tokio::select! {
                biased;
                _ = cancel_notify.notified() => None,
                acquired = Arc::clone(&manager.semaphore).acquire_owned() => acquired.ok(),
            };

            let Some(_permit) = permit else {
                manager.publish(
                    &spawned_job_id,
                    Event::Error {
                        code: "cancelled".to_string(),
                        message: "Téléchargement annulé.".to_string(),
                    },
                );
                manager.mark_finished(&spawned_job_id);
                return;
            };

            if cancel.load(Ordering::SeqCst) {
                manager.publish(
                    &spawned_job_id,
                    Event::Error {
                        code: "cancelled".to_string(),
                        message: "Téléchargement annulé.".to_string(),
                    },
                );
                manager.mark_finished(&spawned_job_id);
                return;
            }

            let engine = Arc::clone(&manager.engine);
            let sink_manager = manager.clone();
            let sink_job_id = spawned_job_id.clone();
            let worker_cancel = Arc::clone(&cancel);

            let mut handle = tokio::task::spawn_blocking(move || {
                let mut sink = BroadcastEventSink {
                    manager: sink_manager,
                    job_id: sink_job_id,
                };
                engine.download(&options, &mut sink, &worker_cancel)
            });

            let mut timed_out = false;
            let join_result = match tokio::time::timeout(manager.job_timeout, &mut handle).await {
                Ok(res) => Some(res),
                Err(_elapsed) => {
                    timed_out = true;
                    cancel.store(true, Ordering::SeqCst);
                    tokio::time::timeout(JOB_TIMEOUT_GRACE, handle).await.ok()
                }
            };

            match join_result {
                Some(Ok(_)) => {
                    if timed_out && !manager.has_terminal_event(&spawned_job_id) {
                        manager.publish(
                            &spawned_job_id,
                            Event::Error {
                                code: "timeout".to_string(),
                                message: "Le téléchargement a dépassé le délai maximal autorisé."
                                    .to_string(),
                            },
                        );
                    }
                }
                Some(Err(join_err)) => {
                    manager.publish(
                        &spawned_job_id,
                        Event::Error {
                            code: "internal_error".to_string(),
                            message: format!("Erreur interne lors du téléchargement : {join_err}"),
                        },
                    );
                }
                None => {
                    if !manager.has_terminal_event(&spawned_job_id) {
                        manager.publish(
                            &spawned_job_id,
                            Event::Error {
                                code: "timeout".to_string(),
                                message: "Le téléchargement a dépassé le délai maximal autorisé."
                                    .to_string(),
                            },
                        );
                    }
                }
            }

            manager.mark_finished(&spawned_job_id);
        });

        Ok(job_id)
    }

    /// Requests cancellation of a running or queued job.
    /// Returns `true` if the job exists, `false` if unknown.
    #[must_use]
    pub fn cancel(&self, job_id: &str) -> bool {
        let guard = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.jobs.get(job_id) else {
            return false;
        };
        entry.cancel.store(true, Ordering::SeqCst);
        entry.cancel_notify.notify_waiters();
        true
    }

    /// Subscribes to live events and returns a per-job replay snapshot ordered by sequence number.
    /// Returns `None` if `job_filter` is `Some(id)` and `id` is not a known job.
    #[must_use]
    pub fn subscribe(
        &self,
        job_filter: Option<&str>,
    ) -> Option<(
        Vec<SequencedJobEvent>,
        broadcast::Receiver<SequencedJobEvent>,
    )> {
        let guard = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        let mut snapshot = Vec::new();
        if let Some(id) = job_filter {
            let entry = guard.jobs.get(id)?;
            entry.replay.collect_into(&mut snapshot);
        } else {
            for entry in guard.jobs.values() {
                entry.replay.collect_into(&mut snapshot);
            }
        }
        snapshot.sort_by_key(|ev| ev.seq);

        let rx = self.tx.subscribe();
        Some((snapshot, rx))
    }
}

struct BroadcastEventSink<R, T> {
    manager: JobManager<R, T>,
    job_id: String,
}

impl<R: ProcessRunner + 'static, T: ToolResolver + 'static> EventSink for BroadcastEventSink<R, T> {
    fn emit(&mut self, event: Event) {
        self.manager.publish(&self.job_id, event);
    }
}
