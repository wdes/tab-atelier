// SPDX-License-Identifier: MPL-2.0

//! Workflow worker pool and Unix-socket WebSocket transport.
//!
//! The service runs a WebSocket server on a Unix socket file. Workers connect
//! as WebSocket clients, receive jobs, confirm they accepted a job, execute it
//! and return the result. Dispatch cycles through idle workers using the
//! `concurrent-round-robin` crate. If a worker does not confirm within two
//! minutes, the job is requeued for another worker. Ping/Pong frames are
//! exchanged both ways and bump `last_seen_at`.

#![allow(
    clippy::significant_drop_tightening,
    clippy::needless_pass_by_value,
    clippy::too_many_lines,
    clippy::large_enum_variant
)]

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use concurrent_round_robin::WeightedRoundRobinSelector;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tungstenite::Message;

use crate::util::{now_unix, random_hex};
use crate::workflows::{WorkflowJob, WorkflowJobResult, WorkflowProgress, execute_workflow_job_with_progress};

/// A job not confirmed by its worker within this many seconds is reassigned.
pub const ACK_TIMEOUT_SECS: u64 = 120;
const PING_INTERVAL: Duration = Duration::from_secs(15);
const READ_POLL: Duration = Duration::from_millis(200);
const RECONNECT_DELAY: Duration = Duration::from_secs(2);

/// Completion delivered to the workflow run result handler.
#[derive(Debug, Clone)]
pub struct JobCompletion {
    pub job: WorkflowJob,
    pub worker_id: String,
    pub result: WorkflowJobResult,
}

/// Progress update delivered while a job is still running.
#[derive(Debug, Clone)]
pub struct JobProgressUpdate {
    pub job: WorkflowJob,
    pub worker_id: String,
    pub progress: WorkflowProgress,
}

/// Public worker state exposed by `GET /api/workers`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, JsonSchema)]
pub struct WorkerInfo {
    pub id: String,
    pub name: String,
    pub status: String,
    pub last_seen_at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerStatus {
    Idle,
    Reserved,
    Busy,
}

impl WorkerStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Reserved => "reserved",
            Self::Busy => "busy",
        }
    }
}

struct WorkerState {
    name: String,
    tx: Sender<WorkerOutbound>,
    status: WorkerStatus,
    last_seen_at: u64,
    last_ping_at: u64,
}

struct Assignment {
    job: WorkflowJob,
    worker_id: String,
    sent_at: u64,
    accepted: bool,
}

struct QueuedJob {
    job: WorkflowJob,
    last_worker: Option<String>,
}

enum WorkerOutbound {
    Job { job: WorkflowJob, attempt: u32 },
    GetCloneRoot { request_id: String },
    SetCloneRoot { request_id: String, path: String },
    Probe { request_id: String, path: String },
    Ping,
    Disconnect,
}

/// Result of a worker filesystem access probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerPathProbe {
    pub worker_id: String,
    pub ok: bool,
    pub path: String,
    pub message: String,
}

/// Reply to a worker control request.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WorkerControlReply {
    worker_id: String,
    ok: bool,
    clone_root: String,
    path: String,
    message: String,
}

#[derive(Default)]
struct PoolState {
    workers: BTreeMap<String, WorkerState>,
    assignments: BTreeMap<String, Assignment>,
    queue: VecDeque<QueuedJob>,
    requests: BTreeMap<String, (String, Sender<WorkerControlReply>)>,
    balancer: Option<WeightedRoundRobinSelector<String>>,
    balancer_ids: Vec<String>,
}

/// Pool of connected workflow workers with round-robin dispatch.
pub struct WorkerPool {
    state: Mutex<PoolState>,
    result_tx: Sender<JobCompletion>,
    progress_tx: Sender<JobProgressUpdate>,
}

impl WorkerPool {
    /// Create a pool and the completion receiver consumed by the service.
    #[must_use]
    pub fn new() -> (Arc<Self>, Receiver<JobCompletion>) {
        let (pool, result_rx, _progress_rx) = Self::new_with_progress();
        (pool, result_rx)
    }

    /// Create a pool with both completion and live progress receivers.
    #[must_use]
    pub fn new_with_progress() -> (Arc<Self>, Receiver<JobCompletion>, Receiver<JobProgressUpdate>) {
        let (result_tx, result_rx) = mpsc::channel();
        let (progress_tx, progress_rx) = mpsc::channel();
        (
            Arc::new(Self {
                state: Mutex::new(PoolState::default()),
                result_tx,
                progress_tx,
            }),
            result_rx,
            progress_rx,
        )
    }

    fn lock(&self) -> MutexGuard<'_, PoolState> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Queue a job and try to dispatch it immediately.
    pub fn submit(&self, job: WorkflowJob) {
        let mut state = self.lock();
        state.queue.push_back(QueuedJob { job, last_worker: None });
        dispatch_locked(&mut state);
    }

    fn control_request(&self, make: impl FnOnce(String) -> WorkerOutbound) -> Result<WorkerControlReply, String> {
        let request_id = format!("control-{}", random_hex(6)?);
        let (tx, rx) = mpsc::channel();
        {
            let mut state = self.lock();
            let Some(worker_id) = select_idle_worker(&mut state, None) else {
                return Err("no idle worker is connected; start source-stove-worker".to_owned());
            };
            let Some(worker) = state.workers.get_mut(&worker_id) else {
                return Err("selected worker disappeared".to_owned());
            };
            let worker_tx = worker.tx.clone();
            worker.status = WorkerStatus::Reserved;
            worker.last_ping_at = now_unix();
            if worker_tx.send(make(request_id.clone())).is_err() {
                return Err("worker connection closed while sending control request".to_owned());
            }
            state.requests.insert(request_id.clone(), (worker_id, tx));
        }
        rx.recv_timeout(Duration::from_secs(5)).map_err(|_| {
            let mut state = self.lock();
            if let Some((worker_id, _)) = state.requests.remove(&request_id)
                && let Some(worker) = state.workers.get_mut(&worker_id)
                && worker.status == WorkerStatus::Reserved
            {
                worker.status = WorkerStatus::Idle;
            }
            dispatch_locked(&mut state);
            "worker did not answer the control request in time".to_owned()
        })
    }

    /// Ask an idle worker to create, write, read and delete a probe file under
    /// `path`, exercising the worker's real process sandbox.
    ///
    /// # Errors
    ///
    /// Returns a message when no idle worker is available or none answers.
    pub fn probe_path(&self, path: &str) -> Result<WorkerPathProbe, String> {
        let path_owned = path.to_owned();
        let reply = self.control_request(|request_id| WorkerOutbound::Probe {
            request_id,
            path: path_owned,
        })?;
        Ok(WorkerPathProbe {
            worker_id: reply.worker_id,
            ok: reply.ok,
            path: reply.path,
            message: reply.message,
        })
    }

    /// Ask a worker for its persisted clone folder.
    ///
    /// # Errors
    ///
    /// Returns a message when no worker answers or reports a failure.
    pub fn get_clone_root(&self) -> Result<String, String> {
        let reply = self.control_request(|request_id| WorkerOutbound::GetCloneRoot { request_id })?;
        if reply.ok {
            Ok(reply.clone_root)
        } else {
            Err(reply.message)
        }
    }

    /// Ask a worker to validate and persist its clone folder.
    ///
    /// # Errors
    ///
    /// Returns a message when no worker answers or rejects the path.
    pub fn set_clone_root(&self, path: &str) -> Result<String, String> {
        let path_owned = path.to_owned();
        let reply = self.control_request(|request_id| WorkerOutbound::SetCloneRoot {
            request_id,
            path: path_owned,
        })?;
        if reply.ok {
            Ok(reply.clone_root)
        } else {
            Err(reply.message)
        }
    }

    /// Complete a worker control request and release the worker.
    pub fn on_control_result(
        &self,
        worker_id: &str,
        request_id: &str,
        ok: bool,
        clone_root: String,
        path: String,
        message: String,
    ) {
        let waiter = {
            let mut state = self.lock();
            if let Some(worker) = state.workers.get_mut(worker_id)
                && worker.status == WorkerStatus::Reserved
            {
                worker.status = WorkerStatus::Idle;
                worker.last_ping_at = now_unix();
            }
            let waiter = state.requests.remove(request_id);
            dispatch_locked(&mut state);
            waiter
        };
        if let Some((_, tx)) = waiter {
            let _ = tx.send(WorkerControlReply {
                worker_id: worker_id.to_owned(),
                ok,
                clone_root,
                path,
                message,
            });
        }
    }

    /// Register a freshly connected worker.
    fn register_worker(&self, worker_id: String, name: String, tx: Sender<WorkerOutbound>) {
        let mut state = self.lock();
        let now = now_unix();
        if let Some(previous) = state.workers.remove(&worker_id)
            && let Some(assignment) = take_assignment_for_worker(&mut state, &worker_id)
        {
            let _ = previous.tx.send(WorkerOutbound::Disconnect);
            state.queue.push_front(QueuedJob {
                job: assignment.job,
                last_worker: Some(worker_id.clone()),
            });
        }
        state.workers.insert(
            worker_id,
            WorkerState {
                name,
                tx,
                status: WorkerStatus::Idle,
                last_seen_at: now,
                last_ping_at: now,
            },
        );
        dispatch_locked(&mut state);
    }

    /// Remove a disconnected worker and requeue any in-flight job.
    pub fn unregister_worker(&self, worker_id: &str) {
        let mut state = self.lock();
        let removed = state.workers.remove(worker_id);
        if let Some(assignment) = take_assignment_for_worker(&mut state, worker_id) {
            state.queue.push_front(QueuedJob {
                job: assignment.job,
                last_worker: Some(worker_id.to_owned()),
            });
        }
        drop(removed);
        dispatch_locked(&mut state);
    }

    /// Record that a worker confirmed it took a job.
    pub fn on_accepted(&self, worker_id: &str, job_id: &str, attempt: u32) {
        let mut state = self.lock();
        let now = now_unix();
        let Some(assignment) = state.assignments.get_mut(job_id) else {
            return;
        };
        if assignment.worker_id != worker_id || assignment.job.attempt != attempt {
            return;
        }
        assignment.accepted = true;
        if let Some(worker) = state.workers.get_mut(worker_id) {
            worker.status = WorkerStatus::Busy;
            worker.last_seen_at = now;
        }
    }

    /// Record a live progress update for an accepted running job.
    pub fn on_progress(&self, worker_id: &str, job_id: &str, attempt: u32, progress: WorkflowProgress) {
        let update = {
            let state = self.lock();
            let Some(assignment) = state.assignments.get(job_id) else {
                return;
            };
            if assignment.worker_id != worker_id || assignment.job.attempt != attempt || !assignment.accepted {
                return;
            }
            Some(JobProgressUpdate {
                job: assignment.job.clone(),
                worker_id: worker_id.to_owned(),
                progress,
            })
        };
        if let Some(update) = update {
            let _ = self.progress_tx.send(update);
        }
    }

    /// Record a completed job, release its worker and dispatch the next queued job.
    pub fn on_result(&self, worker_id: &str, job_id: &str, attempt: u32, result: WorkflowJobResult) {
        let completion = {
            let mut state = self.lock();
            let Some(assignment) = state.assignments.get(job_id) else {
                return;
            };
            if assignment.worker_id != worker_id || assignment.job.attempt != attempt || !assignment.accepted {
                return;
            }
            let Some(assignment) = state.assignments.remove(job_id) else {
                return;
            };
            if let Some(worker) = state.workers.get_mut(worker_id) {
                worker.status = WorkerStatus::Idle;
                worker.last_seen_at = now_unix();
            }
            dispatch_locked(&mut state);
            Some(JobCompletion {
                job: assignment.job,
                worker_id: worker_id.to_owned(),
                result,
            })
        };
        if let Some(completion) = completion {
            let _ = self.result_tx.send(completion);
        }
    }

    /// Bump a worker's last-seen timestamp from a received frame or message.
    pub fn touch_worker(&self, worker_id: &str) {
        let mut state = self.lock();
        if let Some(worker) = state.workers.get_mut(worker_id) {
            worker.last_seen_at = now_unix();
        }
    }

    /// Periodic scheduler tick: time out unconfirmed assignments, send ping
    /// frames, and dispatch queued jobs.
    pub fn tick(&self) {
        let now = now_unix();
        let mut state = self.lock();
        let timed_out = state
            .assignments
            .iter()
            .filter(|(_, assignment)| {
                !assignment.accepted && now.saturating_sub(assignment.sent_at) >= ACK_TIMEOUT_SECS
            })
            .map(|(job_id, _)| job_id.clone())
            .collect::<Vec<_>>();
        for job_id in timed_out {
            let Some(assignment) = state.assignments.remove(&job_id) else {
                continue;
            };
            if let Some(worker) = state.workers.remove(&assignment.worker_id) {
                let _ = worker.tx.send(WorkerOutbound::Disconnect);
            }
            state.queue.push_back(QueuedJob {
                job: assignment.job,
                last_worker: Some(assignment.worker_id),
            });
        }
        for worker in state.workers.values_mut() {
            if now.saturating_sub(worker.last_ping_at) >= PING_INTERVAL.as_secs() {
                let _ = worker.tx.send(WorkerOutbound::Ping);
                worker.last_ping_at = now;
            }
        }
        dispatch_locked(&mut state);
    }

    /// Snapshot connected workers for the UI/API.
    #[must_use]
    pub fn snapshot(&self) -> Vec<WorkerInfo> {
        let state = self.lock();
        state
            .workers
            .iter()
            .map(|(id, worker)| WorkerInfo {
                id: id.clone(),
                name: worker.name.clone(),
                status: worker.status.as_str().to_owned(),
                last_seen_at: worker.last_seen_at,
            })
            .collect()
    }
}

fn take_assignment_for_worker(state: &mut PoolState, worker_id: &str) -> Option<Assignment> {
    let job_id = state
        .assignments
        .iter()
        .find(|(_, assignment)| assignment.worker_id == worker_id)
        .map(|(job_id, _)| job_id.clone())?;
    state.assignments.remove(&job_id)
}

fn rebuild_balancer(state: &mut PoolState) {
    let ids = state.workers.keys().cloned().collect::<Vec<_>>();
    if ids == state.balancer_ids {
        return;
    }
    state.balancer_ids.clone_from(&ids);
    state.balancer = if ids.is_empty() {
        None
    } else {
        Some(WeightedRoundRobinSelector::new(
            ids.into_iter().map(|id| (id, 1)).collect(),
        ))
    };
}

fn select_idle_worker(state: &mut PoolState, last_worker: Option<&str>) -> Option<String> {
    rebuild_balancer(state);
    let count = state.balancer_ids.len();
    if count == 0 {
        return None;
    }
    let mut fallback = None;
    for _ in 0..count {
        let selected = {
            let balancer = state.balancer.as_ref()?;
            let guard = balancer.select()?;
            guard.value().clone()
        };
        let Some(worker) = state.workers.get(&selected) else {
            continue;
        };
        if worker.status == WorkerStatus::Idle {
            if Some(selected.as_str()) == last_worker {
                if fallback.is_none() {
                    fallback = Some(selected);
                }
            } else {
                return Some(selected);
            }
        }
    }
    fallback
}

fn dispatch_locked(state: &mut PoolState) {
    rebuild_balancer(state);
    let now = now_unix();
    while let Some(queued) = state.queue.pop_front() {
        let Some(worker_id) = select_idle_worker(state, queued.last_worker.as_deref()) else {
            state.queue.push_front(queued);
            break;
        };
        let mut job = queued.job;
        job.attempt = job.attempt.saturating_add(1);
        let Some(worker) = state.workers.get_mut(&worker_id) else {
            state.queue.push_front(QueuedJob {
                job,
                last_worker: Some(worker_id),
            });
            continue;
        };
        worker.status = WorkerStatus::Reserved;
        worker.last_ping_at = now;
        let tx = worker.tx.clone();
        let attempt = job.attempt;
        if tx
            .send(WorkerOutbound::Job {
                job: job.clone(),
                attempt,
            })
            .is_err()
        {
            state.workers.remove(&worker_id);
            state.queue.push_front(QueuedJob {
                job,
                last_worker: Some(worker_id),
            });
            rebuild_balancer(state);
            continue;
        }
        let job_id = job.job_id.clone();
        state.assignments.insert(
            job_id,
            Assignment {
                job,
                worker_id,
                sent_at: now,
                accepted: false,
            },
        );
    }
}

/// Spawn the scheduler that checks ack timeouts and pings workers.
pub fn spawn_scheduler(pool: Arc<WorkerPool>) {
    let spawned = thread::Builder::new()
        .name("source-stove-worker-scheduler".to_owned())
        .spawn(move || {
            loop {
                pool.tick();
                thread::sleep(Duration::from_millis(500));
            }
        });
    if let Err(error) = spawned {
        log::error!("source-stove: start worker scheduler: {error}");
    }
}

/// Bind the Unix socket file used by the WebSocket server.
///
/// # Errors
///
/// Returns an error when the socket file cannot be created.
pub fn bind_worker_socket(path: &Path) -> Result<UnixListener, String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("create socket dir {}: {error}", parent.display()))?;
    }
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    let listener =
        UnixListener::bind(path).map_err(|error| format!("bind worker socket {}: {error}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("restrict worker socket {}: {error}", path.display()))?;
    Ok(listener)
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientMessage {
    Hello {
        worker_id: String,
        #[serde(default)]
        name: String,
    },
    Accepted {
        job_id: String,
        attempt: u32,
    },
    Result {
        job_id: String,
        attempt: u32,
        result: WorkflowJobResult,
    },
    Progress {
        job_id: String,
        attempt: u32,
        progress: WorkflowProgress,
    },
    ControlResult {
        request_id: String,
        ok: bool,
        #[serde(default)]
        clone_root: String,
        #[serde(default)]
        path: String,
        message: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ServerMessage {
    Job { job: WorkflowJob, attempt: u32 },
    GetCloneRoot { request_id: String },
    SetCloneRoot { request_id: String, path: String },
    Probe { request_id: String, path: String },
}

/// Spawn the Unix-socket WebSocket server accepting worker connections.
pub fn spawn_worker_server(pool: Arc<WorkerPool>, listener: UnixListener) {
    let spawned = thread::Builder::new()
        .name("source-stove-worker-ws".to_owned())
        .spawn(move || {
            for stream in listener.incoming() {
                match stream {
                    Ok(stream) => {
                        let connection_pool = Arc::clone(&pool);
                        let connection = thread::Builder::new()
                            .name("source-stove-worker-conn".to_owned())
                            .spawn(move || handle_worker_connection(connection_pool, stream));
                        if let Err(error) = connection {
                            log::warn!("source-stove: start worker connection: {error}");
                        }
                    }
                    Err(error) => log::warn!("source-stove: accept worker: {error}"),
                }
            }
        });
    if let Err(error) = spawned {
        log::error!("source-stove: start worker WebSocket server: {error}");
    }
}

fn send_json(ws: &mut tungstenite::WebSocket<UnixStream>, message: &ServerMessage) -> bool {
    let Ok(text) = serde_json::to_string(message) else {
        return false;
    };
    if ws.send(Message::Text(text.into())).is_err() {
        return false;
    }
    ws.flush().is_ok()
}

fn handle_worker_connection(pool: Arc<WorkerPool>, stream: UnixStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let Ok(mut ws) = tungstenite::accept(stream) else {
        return;
    };
    let _ = ws.get_mut().set_read_timeout(Some(READ_POLL));
    let (tx, rx) = mpsc::channel::<WorkerOutbound>();
    let mut worker_id: Option<String> = None;
    let mut last_ping = Instant::now();
    loop {
        while let Ok(command) = rx.try_recv() {
            let sent = match command {
                WorkerOutbound::Job { job, attempt } => send_json(&mut ws, &ServerMessage::Job { job, attempt }),
                WorkerOutbound::GetCloneRoot { request_id } => {
                    send_json(&mut ws, &ServerMessage::GetCloneRoot { request_id })
                }
                WorkerOutbound::SetCloneRoot { request_id, path } => {
                    send_json(&mut ws, &ServerMessage::SetCloneRoot { request_id, path })
                }
                WorkerOutbound::Probe { request_id, path } => {
                    send_json(&mut ws, &ServerMessage::Probe { request_id, path })
                }
                WorkerOutbound::Ping => ws.send(Message::Ping(Vec::new().into())).is_ok() && ws.flush().is_ok(),
                WorkerOutbound::Disconnect => {
                    let _ = ws.close(None);
                    if let Some(id) = worker_id.take() {
                        pool.unregister_worker(&id);
                    }
                    return;
                }
            };
            if !sent {
                if let Some(id) = worker_id.take() {
                    pool.unregister_worker(&id);
                }
                return;
            }
        }
        if worker_id.is_some() && last_ping.elapsed() >= PING_INTERVAL {
            if ws.send(Message::Ping(Vec::new().into())).is_err() || ws.flush().is_err() {
                break;
            }
            last_ping = Instant::now();
        }
        match ws.read() {
            Ok(Message::Text(text)) => {
                if let Some(id) = &worker_id {
                    pool.touch_worker(id);
                }
                match serde_json::from_str::<ClientMessage>(&text) {
                    Ok(ClientMessage::Hello {
                        worker_id: new_id,
                        name,
                    }) => {
                        if let Some(previous) = worker_id.replace(new_id.clone()) {
                            pool.unregister_worker(&previous);
                        }
                        pool.register_worker(new_id, name, tx.clone());
                    }
                    Ok(ClientMessage::Accepted { job_id, attempt }) => {
                        if let Some(id) = &worker_id {
                            pool.on_accepted(id, &job_id, attempt);
                        }
                    }
                    Ok(ClientMessage::Result {
                        job_id,
                        attempt,
                        result,
                    }) => {
                        if let Some(id) = &worker_id {
                            pool.on_result(id, &job_id, attempt, result);
                        }
                    }
                    Ok(ClientMessage::Progress {
                        job_id,
                        attempt,
                        progress,
                    }) => {
                        if let Some(id) = &worker_id {
                            pool.on_progress(id, &job_id, attempt, progress);
                        }
                    }
                    Ok(ClientMessage::ControlResult {
                        request_id,
                        ok,
                        clone_root,
                        path,
                        message,
                    }) => {
                        if let Some(id) = &worker_id {
                            pool.on_control_result(id, &request_id, ok, clone_root, path, message);
                        }
                    }
                    Err(error) => log::warn!("source-stove: worker message: {error}"),
                }
            }
            Ok(Message::Ping(payload)) => {
                if let Some(id) = &worker_id {
                    pool.touch_worker(id);
                }
                if ws.send(Message::Pong(payload)).is_err() || ws.flush().is_err() {
                    break;
                }
            }
            Ok(Message::Pong(_)) => {
                if let Some(id) = &worker_id {
                    pool.touch_worker(id);
                }
            }
            Ok(Message::Close(_)) => break,
            Ok(_) => {}
            Err(tungstenite::Error::Io(error))
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => break,
        }
    }
    if let Some(id) = worker_id {
        pool.unregister_worker(&id);
    }
}

fn connect_worker(socket_path: &Path) -> Result<tungstenite::WebSocket<UnixStream>, String> {
    let stream = UnixStream::connect(socket_path)
        .map_err(|error| format!("connect worker socket {}: {error}", socket_path.display()))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let (mut ws, _) = tungstenite::client("ws://source-stove/workflow-worker", stream)
        .map_err(|error| format!("worker WebSocket handshake: {error}"))?;
    let _ = ws.get_mut().set_read_timeout(Some(READ_POLL));
    Ok(ws)
}

/// Run the worker WebSocket client loop, reconnecting forever.
///
/// Each received job is immediately confirmed with `accepted` before it is
/// executed locally with [`execute_workflow_job`]. Ping/Pong frames update the
/// connection's last-seen state.
pub fn run_worker_client_loop(socket_path: &Path, worker_id: &str, name: &str) {
    loop {
        match run_worker_connection(socket_path, worker_id, name) {
            Ok(()) => log::info!("source-stove-worker: connection closed, reconnecting"),
            Err(error) => log::warn!("source-stove-worker: {error}"),
        }
        thread::sleep(RECONNECT_DELAY);
    }
}

fn run_worker_connection(socket_path: &Path, worker_id: &str, name: &str) -> Result<(), String> {
    let mut ws = connect_worker(socket_path)?;
    let hello = ClientMessage::Hello {
        worker_id: worker_id.to_owned(),
        name: name.to_owned(),
    };
    let hello = serde_json::to_string(&hello).map_err(|error| error.to_string())?;
    ws.send(Message::Text(hello.into()))
        .map_err(|error| error.to_string())?;
    ws.flush().map_err(|error| error.to_string())?;
    let mut last_ping = Instant::now();
    loop {
        if last_ping.elapsed() >= PING_INTERVAL {
            ws.send(Message::Ping(Vec::new().into()))
                .map_err(|error| error.to_string())?;
            ws.flush().map_err(|error| error.to_string())?;
            last_ping = Instant::now();
        }
        match ws.read() {
            Ok(Message::Text(text)) => {
                let Ok(message) = serde_json::from_str::<ServerMessage>(&text) else {
                    continue;
                };
                match message {
                    ServerMessage::Job { mut job, attempt } => {
                        job.worker_clone_root =
                            crate::config::load_worker_clone_root(&crate::config::resolve_state_dir(None));
                        let accepted = ClientMessage::Accepted {
                            job_id: job.job_id.clone(),
                            attempt,
                        };
                        let accepted = serde_json::to_string(&accepted).map_err(|error| error.to_string())?;
                        ws.send(Message::Text(accepted.into()))
                            .map_err(|error| error.to_string())?;
                        ws.flush().map_err(|error| error.to_string())?;
                        let result = {
                            let mut send_progress = |progress: &WorkflowProgress| {
                                let message = ClientMessage::Progress {
                                    job_id: job.job_id.clone(),
                                    attempt,
                                    progress: progress.clone(),
                                };
                                if let Ok(text) = serde_json::to_string(&message) {
                                    let _ = ws.send(Message::Text(text.into()));
                                    let _ = ws.flush();
                                }
                            };
                            execute_workflow_job_with_progress(&job, &mut send_progress)
                        };
                        let reply = ClientMessage::Result {
                            job_id: job.job_id.clone(),
                            attempt,
                            result,
                        };
                        let reply = serde_json::to_string(&reply).map_err(|error| error.to_string())?;
                        ws.send(Message::Text(reply.into()))
                            .map_err(|error| error.to_string())?;
                        ws.flush().map_err(|error| error.to_string())?;
                    }
                    ServerMessage::GetCloneRoot { request_id } => {
                        let state_dir = crate::config::resolve_state_dir(None);
                        let clone_root = crate::config::load_worker_clone_root(&state_dir);
                        let reply = ClientMessage::ControlResult {
                            request_id,
                            ok: true,
                            clone_root,
                            path: String::new(),
                            message: "worker clone folder".to_owned(),
                        };
                        let reply = serde_json::to_string(&reply).map_err(|error| error.to_string())?;
                        ws.send(Message::Text(reply.into()))
                            .map_err(|error| error.to_string())?;
                        ws.flush().map_err(|error| error.to_string())?;
                    }
                    ServerMessage::SetCloneRoot { request_id, path } => {
                        let state_dir = crate::config::resolve_state_dir(None);
                        let trimmed = path.trim();
                        let valid = trimmed.is_empty()
                            || (trimmed.starts_with('/')
                                && trimmed.chars().count() <= 1024
                                && !trimmed.chars().any(char::is_control));
                        let (ok, clone_root, message) = if valid {
                            match crate::config::save_worker_clone_root(&state_dir, trimmed) {
                                Ok(root) => (true, root, "worker clone folder saved".to_owned()),
                                Err(error) => (false, String::new(), error),
                            }
                        } else {
                            (false, String::new(), "clone folder must be an absolute path".to_owned())
                        };
                        let reply = ClientMessage::ControlResult {
                            request_id,
                            ok,
                            clone_root,
                            path: path.clone(),
                            message,
                        };
                        let reply = serde_json::to_string(&reply).map_err(|error| error.to_string())?;
                        ws.send(Message::Text(reply.into()))
                            .map_err(|error| error.to_string())?;
                        ws.flush().map_err(|error| error.to_string())?;
                    }
                    ServerMessage::Probe { request_id, path } => {
                        let (ok, message) = probe_worker_path(&path);
                        let reply = ClientMessage::ControlResult {
                            request_id,
                            ok,
                            clone_root: String::new(),
                            path,
                            message,
                        };
                        let reply = serde_json::to_string(&reply).map_err(|error| error.to_string())?;
                        ws.send(Message::Text(reply.into()))
                            .map_err(|error| error.to_string())?;
                        ws.flush().map_err(|error| error.to_string())?;
                    }
                }
            }
            Ok(Message::Ping(payload)) => {
                ws.send(Message::Pong(payload)).map_err(|error| error.to_string())?;
                ws.flush().map_err(|error| error.to_string())?;
            }
            Ok(Message::Close(_)) => return Ok(()),
            Ok(_) => {}
            Err(tungstenite::Error::Io(error))
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(error) => return Err(error.to_string()),
        }
    }
}

/// Create, write, read back and delete a temporary file under `path`.
fn probe_worker_path(path: &str) -> (bool, String) {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return (false, "path is empty".to_owned());
    }
    let dir = Path::new(trimmed);
    if let Err(error) = fs::create_dir_all(dir) {
        return (false, format!("worker cannot create {}: {error}", dir.display()));
    }
    let Ok(token) = random_hex(6) else {
        return (false, "could not generate probe file name".to_owned());
    };
    let probe = dir.join(format!(".source-stove-access-{}-{token}", std::process::id()));
    let payload = b"source-stove worker access probe\n";
    if let Err(error) = fs::write(&probe, payload) {
        return (false, format!("worker cannot write {}: {error}", probe.display()));
    }
    let read = match fs::read(&probe) {
        Ok(bytes) => bytes == payload,
        Err(error) => {
            let _ = fs::remove_file(&probe);
            return (false, format!("worker cannot read back {}: {error}", probe.display()));
        }
    };
    let removed = fs::remove_file(&probe).is_ok();
    if !read {
        return (false, "worker read back different probe bytes".to_owned());
    }
    if !removed {
        return (false, format!("worker cannot delete {}", probe.display()));
    }
    (
        true,
        format!("worker can create, write, read and delete files in {}", dir.display()),
    )
}

/// Generate a unique default worker id.
///
/// # Errors
///
/// Returns an error when randomness cannot be read.
pub fn default_worker_id() -> Result<String, String> {
    Ok(format!("worker-{}-{}", std::process::id(), random_hex(4)?))
}

#[cfg(test)]
mod tests {
    use super::{ACK_TIMEOUT_SECS, WorkerOutbound, WorkerPool, WorkerStatus, probe_worker_path, random_hex};
    use crate::data::WorkflowTargetStatus;
    use crate::util::now_unix;
    use crate::workflows::{WorkflowJob, WorkflowJobRepository, WorkflowJobResult, WorkflowJobSource};
    use std::collections::BTreeMap;

    fn job(id: &str) -> WorkflowJob {
        WorkflowJob {
            job_id: id.to_owned(),
            run_id: "run-1".to_owned(),
            username: "alice".to_owned(),
            workflow_id: "validate-yaml".to_owned(),
            repository: WorkflowJobRepository {
                id: "repo-1".to_owned(),
                path: "acme/widget".to_owned(),
                name: "widget".to_owned(),
                provider: "github".to_owned(),
                external_id: "1".to_owned(),
                default_branch: Some("main".to_owned()),
                web_url: "https://github.test/acme/widget".to_owned(),
                source: WorkflowJobSource {
                    id: "source-1".to_owned(),
                    label: "Demo".to_owned(),
                    provider: "github".to_owned(),
                    base_url: "https://github.test".to_owned(),
                    api_base_url: "https://github.test/api/v3".to_owned(),
                    actions_api_base_url: "https://github.test/api/v3".to_owned(),
                    username: "alice".to_owned(),
                    token: "unit-token".to_owned(),
                },
            },
            inputs: BTreeMap::new(),
            ai_connector: None,
            worker_clone_root: String::new(),
            resume: None,
            attempt: 0,
        }
    }

    fn empty_result() -> WorkflowJobResult {
        WorkflowJobResult {
            status: WorkflowTargetStatus::Success,
            summary: "ok".to_owned(),
            stdout: String::new(),
            stderr: String::new(),
            outputs: serde_json::json!({}),
            steps: Vec::new(),
            runtime: None,
            exit_code: Some(0),
            started_at: 1,
            finished_at: 2,
            outbound: Vec::new(),
            approval: None,
            resume: None,
        }
    }

    #[test]
    fn pool_dispatches_round_robin_to_idle_workers() {
        let (pool, _rx) = WorkerPool::new();
        let (tx1, rx1) = std::sync::mpsc::channel();
        let (tx2, rx2) = std::sync::mpsc::channel();
        pool.register_worker("w1".to_owned(), "one".to_owned(), tx1);
        pool.register_worker("w2".to_owned(), "two".to_owned(), tx2);
        pool.submit(job("job-1"));
        pool.submit(job("job-2"));
        let first = rx1.try_recv().expect("worker 1 job");
        let second = rx2.try_recv().expect("worker 2 job");
        assert!(matches!(first, WorkerOutbound::Job { .. }));
        assert!(matches!(second, WorkerOutbound::Job { .. }));
        assert!(rx1.try_recv().is_err());
        assert!(rx2.try_recv().is_err());
        let snapshot = pool.snapshot();
        assert_eq!(snapshot.len(), 2);
        assert!(snapshot.iter().all(|worker| worker.status == "reserved"));
    }

    #[test]
    fn unconfirmed_job_times_out_and_is_sent_to_another_worker() {
        let (pool, completion_rx) = WorkerPool::new();
        let (tx1, rx1) = std::sync::mpsc::channel();
        let (tx2, rx2) = std::sync::mpsc::channel();
        pool.register_worker("w1".to_owned(), "one".to_owned(), tx1);
        pool.register_worker("w2".to_owned(), "two".to_owned(), tx2);
        pool.submit(job("job-1"));
        let WorkerOutbound::Job { job: sent, attempt } = rx1.try_recv().unwrap() else {
            panic!("expected job");
        };
        assert_eq!(sent.job_id, "job-1");
        assert_eq!(attempt, 1);
        {
            let mut state = pool.lock();
            let assignment = state.assignments.get_mut("job-1").unwrap();
            assignment.sent_at = now_unix() - ACK_TIMEOUT_SECS;
        }
        pool.tick();
        assert!(matches!(rx1.try_recv().unwrap(), WorkerOutbound::Disconnect));
        let WorkerOutbound::Job { job: retried, attempt } = rx2.try_recv().unwrap() else {
            panic!("expected retried job");
        };
        assert_eq!(retried.job_id, "job-1");
        assert_eq!(attempt, 2);
        pool.on_accepted("w2", "job-1", 2);
        let status = pool.lock().workers.get("w2").map(|worker| worker.status);
        assert_eq!(status, Some(WorkerStatus::Busy));
        pool.on_result("w2", "job-1", 2, empty_result());
        let completion = completion_rx.try_recv().expect("completion");
        assert_eq!(completion.job.job_id, "job-1");
        assert_eq!(completion.worker_id, "w2");
        assert_eq!(
            pool.lock().workers.get("w2").map(|worker| worker.status),
            Some(WorkerStatus::Idle)
        );
    }

    #[test]
    fn worker_path_probe_writes_reads_and_removes_a_file() {
        let dir = std::env::temp_dir().join(format!("source-stove-probe-{}", random_hex(6).unwrap()));
        let (ok, message) = probe_worker_path(&dir.to_string_lossy());
        assert!(ok, "{message}");
        assert!(dir.is_dir());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!probe_worker_path("").0);
    }

    #[test]
    fn ping_tick_and_touch_bump_last_seen() {
        let (pool, _rx) = WorkerPool::new();
        let (tx, rx) = std::sync::mpsc::channel();
        pool.register_worker("w1".to_owned(), "one".to_owned(), tx);
        {
            let mut state = pool.lock();
            let worker = state.workers.get_mut("w1").unwrap();
            worker.last_ping_at = 0;
            worker.last_seen_at = 1;
        }
        pool.tick();
        assert!(matches!(rx.try_recv().unwrap(), WorkerOutbound::Ping));
        assert_eq!(pool.snapshot()[0].last_seen_at, 1);
        pool.touch_worker("w1");
        assert!(pool.snapshot()[0].last_seen_at > 1);
    }
}
