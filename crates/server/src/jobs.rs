use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use mediadownloader_core::{Event, Options};
use mediadownloader_engine::{Engine, EventSink, ProcessRunner, ToolResolver};
use tokio::sync::{broadcast, Notify, Semaphore};

use crate::models::JobEvent;
use crate::token::generate_job_id;

/// Default maximum number of concurrently executing download jobs.
pub const DEFAULT_MAX_CONCURRENT_JOBS: usize = 2;
/// Default maximum number of active (queued + running) jobs before returning `429`.
pub const DEFAULT_MAX_ACTIVE_JOBS: usize = 8;
/// Default number of recent events retained in the replay ring buffer.
pub const DEFAULT_RING_BUFFER_CAPACITY: usize = 256;
/// Maximum number of completed job records retained for history / WS lookup.
const MAX_RETAINED_JOBS: usize = 64;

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
    /// Failed to generate a unique job identifier.
    IdGeneration(String),
}

struct JobEntry {
    cancel: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
    finished: bool,
}

struct JobRegistry {
    next_seq: u64,
    active_count: usize,
    jobs: HashMap<String, JobEntry>,
    job_order: VecDeque<String>,
    recent_events: VecDeque<SequencedJobEvent>,
    ring_capacity: usize,
}

impl JobRegistry {
    fn new(ring_capacity: usize) -> Self {
        Self {
            next_seq: 1,
            active_count: 0,
            jobs: HashMap::new(),
            job_order: VecDeque::new(),
            recent_events: VecDeque::with_capacity(ring_capacity),
            ring_capacity,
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

        if self.recent_events.len() >= self.ring_capacity {
            self.recent_events.pop_front();
        }
        self.recent_events.push_back(sequenced.clone());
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
    tx: broadcast::Sender<SequencedJobEvent>,
    registry: Arc<Mutex<JobRegistry>>,
}

impl<R, T> Clone for JobManager<R, T> {
    fn clone(&self) -> Self {
        Self {
            engine: Arc::clone(&self.engine),
            semaphore: Arc::clone(&self.semaphore),
            max_active_jobs: self.max_active_jobs,
            tx: self.tx.clone(),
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
    ) -> Self {
        let concurrency = max_concurrent_jobs.max(1);
        let max_active = max_active_jobs.max(concurrency);
        let ring = ring_capacity.max(16);
        let (tx, _) = broadcast::channel(ring.max(64));

        Self {
            engine,
            semaphore: Arc::new(Semaphore::new(concurrency)),
            max_active_jobs: max_active,
            tx,
            registry: Arc::new(Mutex::new(JobRegistry::new(ring))),
        }
    }

    /// Returns a reference to the underlying [`Engine`].
    #[must_use]
    pub fn engine(&self) -> Arc<Engine<R, T>> {
        Arc::clone(&self.engine)
    }

    /// Records `event` into the bounded ring buffer and broadcasts it to all active WS subscribers.
    fn publish(&self, job_id: &str, event: Event) {
        let sequenced = {
            let mut guard = self.registry.lock().unwrap_or_else(|e| e.into_inner());
            guard.push_event(job_id, event)
        };
        let _ = self.tx.send(sequenced);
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
            if guard.active_count >= self.max_active_jobs {
                return Err(EnqueueError::QueueFull);
            }

            guard.active_count += 1;
            guard.jobs.insert(
                job_id.clone(),
                JobEntry {
                    cancel: Arc::clone(&cancel),
                    cancel_notify: Arc::clone(&cancel_notify),
                    finished: false,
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

            let join_result = tokio::task::spawn_blocking(move || {
                let mut sink = BroadcastEventSink {
                    manager: sink_manager,
                    job_id: sink_job_id,
                };
                engine.download(&options, &mut sink, &worker_cancel)
            })
            .await;

            if let Err(join_err) = join_result {
                manager.publish(
                    &spawned_job_id,
                    Event::Error {
                        code: "internal_error".to_string(),
                        message: format!("Erreur interne lors du téléchargement : {join_err}"),
                    },
                );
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

    /// Subscribes to live events and returns a snapshot of recent matching events from the ring buffer.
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
        if let Some(id) = job_filter {
            if !guard.jobs.contains_key(id) {
                return None;
            }
        }

        let rx = self.tx.subscribe();
        let snapshot = guard
            .recent_events
            .iter()
            .filter(|ev| job_filter.is_none_or(|id| ev.payload.job_id == id))
            .cloned()
            .collect();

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
