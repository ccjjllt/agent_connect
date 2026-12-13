use crate::core::types::{
    AgentEvent, AgentRecord, DaemonPoolStats, GitSummary, PendingInput, TurnRecord,
};
use crate::utils::paths::{get_agent_connect_home, is_pid_alive};
use crate::utils::text::{now_iso, random_id, truncate_text};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, Notify};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait AgentControl: Send + Sync {
    fn cancel(&self, reason: &str);
    fn has_interrupt(&self) -> bool {
        false
    }
    fn interrupt(&self, _reason: String) -> BoxFuture<'static, Result<bool, String>> {
        Box::pin(async { Ok(false) })
    }
    fn has_steer(&self) -> bool {
        false
    }
    fn steer(&self, _text: String) -> BoxFuture<'static, Result<String, String>> {
        Box::pin(async { Err("Steer unsupported".to_string()) })
    }
    fn has_answer_input(&self) -> bool {
        false
    }
    fn answer_input(
        &self,
        _prompt: String,
        _answers: Option<Value>,
    ) -> BoxFuture<'static, Result<(), String>> {
        Box::pin(async { Err("Answer input unsupported".to_string()) })
    }
}

pub fn is_wait_settled_status(status: &str) -> bool {
    status != "running" && status != "queued"
}

pub fn is_active_process_status(status: &str) -> bool {
    status == "running" || status == "queued" || status == "awaiting_input"
}

#[derive(Debug, Clone)]
pub enum StoreNotification {
    Activity {
        agent_id: String,
        backend: String,
        event: AgentEvent,
    },
    Settled {
        agent_id: String,
        status: String,
    },
    StateChanged {
        agent_id: String,
    },
}

#[derive(Debug, Default)]
pub struct AgentPatch {
    pub name: Option<String>,
    pub status: Option<String>,
    pub session_id: Option<Option<String>>,
    pub transport: Option<String>,
    pub live_session_open: Option<bool>,
    pub queued_messages: Option<usize>,
    pub pending_input: Option<Option<PendingInput>>,
    pub active_turn_id: Option<Option<String>>,
    pub host_pid: Option<Option<i64>>,
    pub child_pid: Option<Option<i64>>,
    pub started_at: Option<Option<String>>,
    pub finished_at: Option<Option<String>>,
    pub duration_ms: Option<Option<u64>>,
    pub exit_code: Option<Option<i32>>,
    pub output_text: Option<String>,
    pub artifact_path: Option<Option<String>>,
    pub reasoning_summary: Option<String>,
    pub usage: Option<Option<Value>>,
    pub error: Option<Option<String>>,
    pub stderr_tail: Option<String>,
    pub events: Option<Vec<AgentEvent>>,
    pub turns: Option<Vec<TurnRecord>>,
    pub git_summary: Option<Option<GitSummary>>,
    pub worktree: Option<Option<crate::core::types::AgentWorktree>>,
    pub model: Option<Option<String>>,
    pub reasoning_effort: Option<Option<String>>,
    pub context_window: Option<Option<u64>>,
    pub agent_profile: Option<Option<String>>,
    pub permission_mode: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct CreateRecordInput {
    pub agent_id: Option<String>,
    pub name: Option<String>,
    pub role: Option<String>,
    pub tags: Vec<String>,
    pub backend: String,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub context_window: Option<u64>,
    pub agent_profile: Option<String>,
    pub permission_mode: String,
    pub cwd: String,
    pub worktree: Option<crate::core::types::AgentWorktree>,
    pub session_id: Option<String>,
    pub transport: String,
    pub live_session_open: bool,
    pub host_pid: Option<i64>,
    pub child_pid: Option<i64>,
    pub status: String,
    pub artifact_path: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct SummarizeOptions {
    pub max_output_chars: usize,
    pub include_events: bool,
    pub include_turns: bool,
    pub compact: bool,
}

#[derive(Debug, Clone)]
pub struct WaitManyResult {
    pub completed: Vec<AgentRecord>,
    pub pending: Vec<AgentRecord>,
    pub timed_out: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct DiskPayload {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    agents: Vec<AgentRecord>,
}

fn default_version() -> u32 {
    1
}

#[derive(Debug, Serialize)]
struct LiveSnapshotPayload {
    version: u32,
    owner_pid: i64,
    host_pid: i64,
    updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    shared_daemons: Option<DaemonPoolStats>,
    agents: Vec<Value>,
}

struct StoreInner {
    agents: HashMap<String, AgentRecord>,
    deleted_ids: HashSet<String>,
    restarting_agents: HashSet<String>,
    controls: HashMap<String, Arc<dyn AgentControl>>,
    last_live_write_ms: u64,
    last_prune_ms: u64,
    daemon_stats: DaemonPoolStats,
}

struct StoreState {
    inner: RwLock<StoreInner>,
    disk_io_lock: Mutex<()>,
    store_path: PathBuf,
    base_dir: PathBuf,
    live_dir: PathBuf,
    artifacts_dir: PathBuf,
    owner_pid: i64,
    host_pid: i64,
    live_path: PathBuf,
    max_stored_agents: usize,
    max_event_buffer: usize,
    tx: broadcast::Sender<StoreNotification>,
    disk_dirty: AtomicBool,
    disk_notify: Notify,
    live_dirty: AtomicBool,
    live_notify: Notify,
    shutdown: AtomicBool,
}

#[derive(Clone)]
pub struct AgentStore {
    state: Arc<StoreState>,
}

fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn parse_ts_ms(ts: Option<&str>) -> Option<u64> {
    let raw = ts?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(ms) = raw.parse::<u64>() {
        return Some(ms);
    }
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.timestamp_millis().max(0) as u64)
}

impl AgentStore {
    pub fn new(
        store_path: Option<PathBuf>,
        max_stored_agents: usize,
        max_event_buffer: usize,
    ) -> Self {
        let resolved_store_path =
            store_path.unwrap_or_else(|| get_agent_connect_home().join("agents.json"));
        let base_dir = resolved_store_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(get_agent_connect_home);
        let live_dir = base_dir.join("live");
        let artifacts_dir = base_dir.join("artifacts");
        let host_pid = std::process::id() as i64;
        let owner_pid = std::env::var("AGENT_CONNECT_OWNER_PID")
            .ok()
            .and_then(|v| v.parse::<i64>().ok())
            .filter(|&p| p > 0)
            .unwrap_or_else(|| {
                #[cfg(unix)]
                {
                    unsafe { libc::getppid() as i64 }
                }
                #[cfg(not(unix))]
                {
                    host_pid
                }
            });
        let live_path = live_dir.join(format!("{owner_pid}.json"));
        let (tx, _rx) = broadcast::channel(1024);

        let store = Self {
            state: Arc::new(StoreState {
                inner: RwLock::new(StoreInner {
                    agents: HashMap::new(),
                    deleted_ids: HashSet::new(),
                    restarting_agents: HashSet::new(),
                    controls: HashMap::new(),
                    last_live_write_ms: 0,
                    last_prune_ms: 0,
                    daemon_stats: DaemonPoolStats::default(),
                }),
                disk_io_lock: Mutex::new(()),
                store_path: resolved_store_path,
                base_dir: base_dir.clone(),
                live_dir: live_dir.clone(),
                artifacts_dir,
                owner_pid,
                host_pid,
                live_path,
                max_stored_agents: max_stored_agents.max(1),
                max_event_buffer: max_event_buffer.max(1),
                tx,
                disk_dirty: AtomicBool::new(false),
                disk_notify: Notify::new(),
                live_dirty: AtomicBool::new(false),
                live_notify: Notify::new(),
                shutdown: AtomicBool::new(false),
            }),
        };

        store.load_from_disk();
        let _ = fs::create_dir_all(&live_dir);
        let _ = fs::remove_file(base_dir.join("live.json"));
        store.write_live_snapshot_now();
        store.spawn_background_flushers();
        store
    }

    pub fn base_dir(&self) -> &Path {
        &self.state.base_dir
    }

    pub fn store_path(&self) -> &Path {
        &self.state.store_path
    }

    pub fn owner_pid(&self) -> i64 {
        self.state.owner_pid
    }

    pub fn host_pid(&self) -> i64 {
        self.state.host_pid
    }

    pub fn subscribe(&self) -> broadcast::Receiver<StoreNotification> {
        self.state.tx.subscribe()
    }

    fn spawn_background_flushers(&self) {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let state_live = Arc::clone(&self.state);
            handle.spawn(async move {
                while !state_live.shutdown.load(Ordering::Relaxed) {
                    state_live.live_notify.notified().await;
                    if state_live.shutdown.load(Ordering::Relaxed) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    if state_live.live_dirty.swap(false, Ordering::AcqRel) {
                        let store = AgentStore {
                            state: Arc::clone(&state_live),
                        };
                        store.write_live_snapshot_now();
                    }
                }
            });

            let state_disk = Arc::clone(&self.state);
            handle.spawn(async move {
                while !state_disk.shutdown.load(Ordering::Relaxed) {
                    state_disk.disk_notify.notified().await;
                    if state_disk.shutdown.load(Ordering::Relaxed) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    if state_disk.disk_dirty.swap(false, Ordering::AcqRel) {
                        let store = AgentStore {
                            state: Arc::clone(&state_disk),
                        };
                        store.persist_to_disk();
                    }
                }
            });
        }
    }

    pub fn set_daemon_stats(&self, stats: DaemonPoolStats) {
        if let Ok(mut inner) = self.state.inner.write() {
            inner.daemon_stats = stats;
        }
        self.notify_live_update(false);
    }

    pub fn get_daemon_stats(&self) -> DaemonPoolStats {
        self.state
            .inner
            .read()
            .map(|g| g.daemon_stats.clone())
            .unwrap_or_default()
    }

    pub fn set_restarting(&self, agent_id: &str, restarting: bool) {
        if let Ok(mut inner) = self.state.inner.write() {
            if restarting {
                inner.restarting_agents.insert(agent_id.to_string());
            } else {
                inner.restarting_agents.remove(agent_id);
            }
        }
    }

    pub fn is_restarting(&self, agent_id: &str) -> bool {
        self.state
            .inner
            .read()
            .map(|g| g.restarting_agents.contains(agent_id))
            .unwrap_or(false)
    }

    fn is_live_session_open_rec(&self, rec: &AgentRecord) -> bool {
        if !rec.live_session_open {
            return false;
        }
        match rec.host_pid {
            None => true,
            Some(pid) if pid == self.state.host_pid => true,
            Some(pid) => is_pid_alive(pid),
        }
    }

    fn build_live_entry(&self, rec: &AgentRecord) -> Value {
        let last_event = rec.events.last().cloned();
        let output_preview = if rec.output_text.is_empty() {
            String::new()
        } else {
            truncate_text(&rec.output_text, 160)
        };
        let error_preview = rec.error.as_deref().map(|e| truncate_text(e, 160));
        json!({
            "agent_id": rec.agent_id,
            "name": rec.name,
            "role": rec.role,
            "backend": rec.backend,
            "model": rec.model,
            "reasoning_effort": rec.reasoning_effort,
            "context_window": rec.context_window,
            "permission_mode": rec.permission_mode,
            "cwd": rec.cwd,
            "status": rec.status,
            "transport": rec.transport,
            "live_session_open": self.is_live_session_open_rec(rec),
            "queued_messages": rec.queued_messages,
            "pending_input": rec.pending_input,
            "owner_pid": self.state.owner_pid,
            "host_pid": rec.host_pid.unwrap_or(self.state.host_pid),
            "child_pid": rec.child_pid,
            "started_at": rec.started_at,
            "created_at": rec.created_at,
            "finished_at": rec.finished_at,
            "duration_ms": rec.duration_ms,
            "session_id": rec.session_id,
            "turn_count": rec.turns.len(),
            "worktree_branch": rec.worktree.as_ref().map(|w| w.branch.as_str()),
            "last_event": last_event,
            "output_preview": output_preview,
            "error_preview": error_preview,
        })
    }

    fn prune_stale_live_files(&self, now: u64) {
        let should_prune = {
            let Ok(mut inner) = self.state.inner.write() else {
                return;
            };
            if inner.last_prune_ms > 0 && now.saturating_sub(inner.last_prune_ms) < 60_000 {
                false
            } else {
                inner.last_prune_ms = now;
                true
            }
        };
        if !should_prune {
            return;
        }
        let Ok(entries) = fs::read_dir(&self.state.live_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let fname = entry.file_name();
            let s = fname.to_string_lossy();
            if let Some(stem) = s.strip_suffix(".json") {
                if let Ok(pid) = stem.parse::<i64>() {
                    if pid > 0 && pid != self.state.owner_pid && !is_pid_alive(pid) {
                        let _ = fs::remove_file(entry.path());
                    }
                }
            }
        }
    }

    fn write_live_snapshot_now(&self) {
        if fs::create_dir_all(&self.state.live_dir).is_err() {
            return;
        }
        let now = epoch_ms();
        let recent_window_ms = 600_000u64;

        let (snapshot_entries, daemon_stats) = {
            let Ok(inner) = self.state.inner.read() else {
                return;
            };
            let mut active: Vec<&AgentRecord> = Vec::new();
            let mut recent: Vec<&AgentRecord> = Vec::new();
            for rec in inner.agents.values() {
                if rec.host_pid != Some(self.state.host_pid) {
                    continue;
                }
                if is_active_process_status(&rec.status) {
                    active.push(rec);
                } else {
                    let ts = parse_ts_ms(rec.finished_at.as_deref())
                        .or_else(|| parse_ts_ms(Some(&rec.created_at)))
                        .unwrap_or(0);
                    if now.saturating_sub(ts) <= recent_window_ms {
                        recent.push(rec);
                    }
                }
            }
            active.sort_by(|a, b| b.created_at.cmp(&a.created_at));
            recent.sort_by(|a, b| {
                let ta = a.finished_at.as_deref().unwrap_or(&a.created_at);
                let tb = b.finished_at.as_deref().unwrap_or(&b.created_at);
                tb.cmp(ta)
            });

            let mut out = Vec::with_capacity(active.len() + recent.len().min(6));
            for rec in active {
                out.push(self.build_live_entry(rec));
            }
            for rec in recent.into_iter().take(6) {
                out.push(self.build_live_entry(rec));
            }
            (out, inner.daemon_stats.clone())
        };

        let payload = LiveSnapshotPayload {
            version: 1,
            owner_pid: self.state.owner_pid,
            host_pid: self.state.host_pid,
            updated_at: now_iso(),
            shared_daemons: if daemon_stats.total_daemons > 0 {
                Some(daemon_stats)
            } else {
                None
            },
            agents: snapshot_entries,
        };

        if let Ok(json_str) = serde_json::to_string(&payload) {
            let tmp_path = format!(
                "{}.{}.tmp",
                self.state.live_path.display(),
                self.state.host_pid
            );
            if fs::write(&tmp_path, json_str).is_ok() {
                let _ = fs::rename(&tmp_path, &self.state.live_path);
            }
        }
        if let Ok(mut inner) = self.state.inner.write() {
            inner.last_live_write_ms = now;
        }
        self.prune_stale_live_files(now);
    }

    fn persist_live_snapshot(&self, immediate: bool) {
        if immediate {
            self.state.live_dirty.store(false, Ordering::Release);
            self.write_live_snapshot_now();
            return;
        }
        let now = epoch_ms();
        let last = self
            .state
            .inner
            .read()
            .map(|g| g.last_live_write_ms)
            .unwrap_or(0);
        if now.saturating_sub(last) >= 200 || tokio::runtime::Handle::try_current().is_err() {
            self.state.live_dirty.store(false, Ordering::Release);
            self.write_live_snapshot_now();
        } else {
            self.state.live_dirty.store(true, Ordering::Release);
            self.state.live_notify.notify_one();
        }
    }

    pub fn notify_live_update(&self, immediate: bool) {
        self.persist_live_snapshot(immediate);
    }

    pub fn emit_activity(&self, agent_id: &str, backend: &str, event: AgentEvent) {
        let _ = self.state.tx.send(StoreNotification::Activity {
            agent_id: agent_id.to_string(),
            backend: backend.to_string(),
            event,
        });
    }

    pub fn load_from_disk(&self) {
        let Ok(raw) = fs::read_to_string(&self.state.store_path) else {
            return;
        };
        let Ok(parsed) = serde_json::from_str::<DiskPayload>(&raw) else {
            return;
        };
        let Ok(mut inner) = self.state.inner.write() else {
            return;
        };
        for mut item in parsed.agents {
            if item.agent_id.is_empty() {
                continue;
            }
            let dead_host = !item.host_pid.is_some_and(is_pid_alive);
            if dead_host {
                item.live_session_open = false;
                item.child_pid = None;
            }
            if is_active_process_status(&item.status) && dead_host {
                item.status = "interrupted".to_string();
                item.pending_input = None;
                if item.error.is_none() {
                    item.error =
                        Some("Previous bridge process exited while agent was active".to_string());
                }
                if item.finished_at.is_none() {
                    item.finished_at = Some(now_iso());
                }
            }
            inner.agents.insert(item.agent_id.clone(), item);
        }
    }

    fn pick_newer_record<'a>(
        &self,
        mem_rec: &'a AgentRecord,
        disk_rec: &'a AgentRecord,
    ) -> &'a AgentRecord {
        if mem_rec.host_pid == Some(self.state.host_pid)
            && is_active_process_status(&mem_rec.status)
        {
            return mem_rec;
        }
        if disk_rec.host_pid != Some(self.state.host_pid)
            && is_active_process_status(&disk_rec.status)
            && disk_rec.host_pid.is_some_and(is_pid_alive)
        {
            return disk_rec;
        }
        if disk_rec.turns.len() > mem_rec.turns.len() {
            return disk_rec;
        }
        if mem_rec.turns.len() > disk_rec.turns.len() {
            return mem_rec;
        }
        let mem_ts = mem_rec
            .finished_at
            .as_deref()
            .or(mem_rec.started_at.as_deref())
            .unwrap_or(&mem_rec.created_at);
        let disk_ts = disk_rec
            .finished_at
            .as_deref()
            .or(disk_rec.started_at.as_deref())
            .unwrap_or(&disk_rec.created_at);
        if disk_ts > mem_ts {
            disk_rec
        } else {
            mem_rec
        }
    }

    pub fn persist_to_disk(&self) {
        let _io_guard = match self.state.disk_io_lock.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        if let Some(parent) = self.state.store_path.parent() {
            let _ = fs::create_dir_all(parent);
        }

        let mut merged: HashMap<String, AgentRecord> = HashMap::new();
        let deleted_snapshot: HashSet<String> = self
            .state
            .inner
            .read()
            .map(|g| g.deleted_ids.clone())
            .unwrap_or_default();

        if let Ok(raw) = fs::read_to_string(&self.state.store_path) {
            if let Ok(disk) = serde_json::from_str::<DiskPayload>(&raw) {
                for item in disk.agents {
                    if item.agent_id.is_empty() || deleted_snapshot.contains(&item.agent_id) {
                        continue;
                    }
                    merged.insert(item.agent_id.clone(), item);
                }
            }
        }

        let mut evicted_ids = Vec::new();
        {
            let inner = match self.state.inner.read() {
                Ok(g) => g,
                Err(_) => return,
            };
            for (id, mem_rec) in &inner.agents {
                if inner.deleted_ids.contains(id) {
                    continue;
                }
                let chosen = match merged.get(id) {
                    Some(disk_rec) => self.pick_newer_record(mem_rec, disk_rec).clone(),
                    None => mem_rec.clone(),
                };
                merged.insert(id.clone(), chosen);
            }
        }

        if merged.len() > self.state.max_stored_agents {
            let mut sorted: Vec<AgentRecord> = merged.values().cloned().collect();
            sorted.sort_by(|a, b| a.created_at.cmp(&b.created_at));
            for item in sorted {
                if merged.len() <= self.state.max_stored_agents {
                    break;
                }
                if !is_active_process_status(&item.status) {
                    merged.remove(&item.agent_id);
                    evicted_ids.push(item.agent_id.clone());
                    let _ = fs::remove_file(
                        self.state.artifacts_dir.join(format!("{}.md", item.agent_id)),
                    );
                }
            }
        }

        if !evicted_ids.is_empty() {
            if let Ok(mut inner) = self.state.inner.write() {
                for id in &evicted_ids {
                    inner.agents.remove(id);
                }
            }
        }

        let persisted_agents: Vec<AgentRecord> = merged
            .into_values()
            .map(|mut a| {
                if a.output_text.chars().count() > 40_000 {
                    a.output_text = truncate_text(&a.output_text, 40_000);
                }
                if a.reasoning_summary.chars().count() > 8_000 {
                    a.reasoning_summary = truncate_text(&a.reasoning_summary, 8_000);
                }
                if !is_active_process_status(&a.status) {
                    if a.events.len() > 40 {
                        let drop_n = a.events.len() - 40;
                        a.events.drain(0..drop_n);
                    }
                    if a.stderr_tail.len() > 8192 {
                        let mut start = a.stderr_tail.len() - 8192;
                        while start < a.stderr_tail.len() && !a.stderr_tail.is_char_boundary(start)
                        {
                            start += 1;
                        }
                        a.stderr_tail.drain(..start);
                    }
                }
                a
            })
            .collect();

        let payload = DiskPayload {
            version: 1,
            updated_at: now_iso(),
            agents: persisted_agents,
        };

        if let Ok(json_str) = serde_json::to_string(&payload) {
            let tmp_path = format!(
                "{}.{}.tmp",
                self.state.store_path.display(),
                self.state.host_pid
            );
            if fs::write(&tmp_path, json_str).is_ok() {
                let _ = fs::rename(&tmp_path, &self.state.store_path);
            }
        }
    }

    pub fn schedule_disk_persist(&self) {
        if tokio::runtime::Handle::try_current().is_ok() {
            self.state.disk_dirty.store(true, Ordering::Release);
            self.state.disk_notify.notify_one();
        } else {
            self.persist_to_disk();
        }
    }

    pub fn save_now(&self) {
        self.state.disk_dirty.store(false, Ordering::Release);
        self.state.live_dirty.store(false, Ordering::Release);
        self.persist_to_disk();
        self.write_live_snapshot_now();
    }

    pub fn flush_now(&self) {
        self.state.shutdown.store(true, Ordering::Release);
        self.state.disk_notify.notify_waiters();
        self.state.live_notify.notify_waiters();
        self.save_now();
    }

    pub fn save_artifact(&self, agent_id: &str, text: &str) -> Option<String> {
        if agent_id.is_empty() || text.trim().is_empty() {
            return None;
        }
        fs::create_dir_all(&self.state.artifacts_dir).ok()?;
        let file_path = self.state.artifacts_dir.join(format!("{agent_id}.md"));
        let tmp_path = format!("{}.{}.tmp", file_path.display(), self.state.host_pid);
        fs::write(&tmp_path, text).ok()?;
        fs::rename(&tmp_path, &file_path).ok()?;
        Some(file_path.to_string_lossy().into_owned())
    }

    pub fn create_record(&self, input: CreateRecordInput) -> AgentRecord {
        let now = now_iso();
        let agent_id = input.agent_id.unwrap_or_else(|| random_id("ag"));
        let status = if input.status.is_empty() {
            "running".to_string()
        } else {
            input.status
        };
        let record = AgentRecord {
            agent_id: agent_id.clone(),
            name: input.name.filter(|s| !s.is_empty()).unwrap_or_else(|| agent_id.clone()),
            role: input.role,
            tags: input.tags,
            backend: input.backend,
            model: input.model,
            reasoning_effort: input.reasoning_effort,
            context_window: input.context_window,
            agent_profile: input.agent_profile,
            permission_mode: if input.permission_mode.is_empty() {
                "auto_approve".to_string()
            } else {
                input.permission_mode
            },
            cwd: input.cwd,
            worktree: input.worktree,
            session_id: input.session_id,
            transport: if input.transport.is_empty() {
                "cli".to_string()
            } else {
                input.transport
            },
            live_session_open: input.live_session_open,
            queued_messages: 0,
            pending_input: None,
            active_turn_id: None,
            host_pid: Some(input.host_pid.unwrap_or(self.state.host_pid)),
            child_pid: input.child_pid,
            status: status.clone(),
            created_at: now.clone(),
            started_at: if status == "queued" { None } else { Some(now) },
            finished_at: None,
            duration_ms: None,
            exit_code: None,
            output_text: String::new(),
            artifact_path: input.artifact_path,
            reasoning_summary: String::new(),
            usage: None,
            error: None,
            stderr_tail: String::new(),
            events: Vec::new(),
            turns: Vec::new(),
            git_summary: None,
        };

        if let Ok(mut inner) = self.state.inner.write() {
            inner.deleted_ids.remove(&agent_id);
            inner.agents.insert(agent_id.clone(), record.clone());
        }
        self.save_now();
        let _ = self.state.tx.send(StoreNotification::StateChanged {
            agent_id: agent_id.clone(),
        });
        record
    }

    pub fn get(&self, agent_id: &str) -> Option<AgentRecord> {
        self.state
            .inner
            .read()
            .ok()
            .and_then(|g| g.agents.get(agent_id).cloned())
    }

    pub fn update(&self, agent_id: &str, patch: AgentPatch) -> Option<AgentRecord> {
        let mut status_settled_val: Option<String> = None;
        let mut immediate_live = false;

        let updated = {
            let mut inner = self.state.inner.write().ok()?;
            let mut remove_control = false;
            let rec_clone = {
                let rec = inner.agents.get_mut(agent_id)?;
                if let Some(v) = patch.name {
                    rec.name = v;
                }
                if let Some(v) = patch.status {
                    if is_wait_settled_status(&v) {
                        status_settled_val = Some(v.clone());
                        if !is_active_process_status(&v) {
                            remove_control = true;
                        }
                    }
                    immediate_live = true;
                    rec.status = v;
                }
                if let Some(v) = patch.session_id {
                    rec.session_id = v;
                }
                if let Some(v) = patch.transport {
                    rec.transport = v;
                }
                if let Some(v) = patch.live_session_open {
                    rec.live_session_open = v;
                    immediate_live = true;
                }
                if let Some(v) = patch.queued_messages {
                    rec.queued_messages = v;
                    immediate_live = true;
                }
                if let Some(v) = patch.pending_input {
                    rec.pending_input = v;
                    immediate_live = true;
                }
                if let Some(v) = patch.active_turn_id {
                    rec.active_turn_id = v;
                }
                if let Some(v) = patch.host_pid {
                    rec.host_pid = v;
                }
                if let Some(v) = patch.child_pid {
                    rec.child_pid = v;
                    immediate_live = true;
                }
                if let Some(v) = patch.started_at {
                    rec.started_at = v;
                }
                if let Some(v) = patch.finished_at {
                    rec.finished_at = v;
                }
                if let Some(v) = patch.duration_ms {
                    rec.duration_ms = v;
                }
                if let Some(v) = patch.exit_code {
                    rec.exit_code = v;
                }
                if let Some(v) = patch.output_text {
                    rec.output_text = v;
                }
                if let Some(v) = patch.artifact_path {
                    rec.artifact_path = v;
                }
                if let Some(v) = patch.reasoning_summary {
                    rec.reasoning_summary = v;
                }
                if let Some(v) = patch.usage {
                    rec.usage = v;
                }
                if let Some(v) = patch.error {
                    rec.error = v;
                }
                if let Some(v) = patch.stderr_tail {
                    rec.stderr_tail = v;
                }
                if let Some(mut v) = patch.events {
                    if v.len() > self.state.max_event_buffer {
                        let drop_n = v.len() - self.state.max_event_buffer;
                        v.drain(0..drop_n);
                    }
                    rec.events = v;
                }
                if let Some(v) = patch.turns {
                    rec.turns = v;
                }
                if let Some(v) = patch.git_summary {
                    rec.git_summary = v;
                }
                if let Some(v) = patch.worktree {
                    rec.worktree = v;
                }
                if let Some(v) = patch.model {
                    rec.model = v;
                }
                if let Some(v) = patch.reasoning_effort {
                    rec.reasoning_effort = v;
                }
                if let Some(v) = patch.context_window {
                    rec.context_window = v;
                }
                if let Some(v) = patch.agent_profile {
                    rec.agent_profile = v;
                }
                if let Some(v) = patch.permission_mode {
                    rec.permission_mode = v;
                }
                rec.clone()
            };
            if remove_control {
                inner.controls.remove(agent_id);
            }
            rec_clone
        };

        if let Some(status_val) = status_settled_val {
            self.schedule_disk_persist();
            self.persist_live_snapshot(true);
            let _ = self.state.tx.send(StoreNotification::Settled {
                agent_id: agent_id.to_string(),
                status: status_val,
            });
        } else if immediate_live {
            self.persist_live_snapshot(true);
        }

        let _ = self.state.tx.send(StoreNotification::StateChanged {
            agent_id: agent_id.to_string(),
        });

        Some(updated)
    }

    pub fn update_live_streaming(
        &self,
        agent_id: &str,
        output_text: Option<String>,
        reasoning_summary: Option<String>,
        events: Option<Vec<AgentEvent>>,
        session_id: Option<String>,
        active_turn_id: Option<String>,
        stderr_tail: Option<String>,
    ) {
        let mut latest_event: Option<(String, AgentEvent)> = None;
        if let Ok(mut inner) = self.state.inner.write() {
            if let Some(rec) = inner.agents.get_mut(agent_id) {
                if let Some(txt) = output_text {
                    rec.output_text = txt;
                }
                if let Some(rs) = reasoning_summary {
                    rec.reasoning_summary = rs;
                }
                if let Some(mut evs) = events {
                    if evs.len() > self.state.max_event_buffer {
                        let drop_n = evs.len() - self.state.max_event_buffer;
                        evs.drain(0..drop_n);
                    }
                    let changed_tail = evs.last().cloned().filter(|last| {
                        rec.events.last().is_none_or(|prev| {
                            prev.event_type != last.event_type
                                || prev.summary != last.summary
                                || prev.timestamp != last.timestamp
                        })
                    });
                    if let Some(ev) = changed_tail {
                        latest_event = Some((rec.backend.clone(), ev));
                    }
                    rec.events = evs;
                }
                if let Some(sid) = session_id {
                    rec.session_id = Some(sid);
                }
                if let Some(tid) = active_turn_id {
                    rec.active_turn_id = Some(tid);
                }
                if let Some(err_tail) = stderr_tail {
                    rec.stderr_tail = err_tail;
                }
            }
        }
        if let Some((backend, event)) = latest_event {
            self.emit_activity(agent_id, &backend, event);
        }
        self.persist_live_snapshot(false);
    }

    pub fn set_control(&self, agent_id: &str, control: Arc<dyn AgentControl>) {
        if let Ok(mut inner) = self.state.inner.write() {
            inner.controls.insert(agent_id.to_string(), control);
        }
    }

    pub fn get_control(&self, agent_id: &str) -> Option<Arc<dyn AgentControl>> {
        self.state
            .inner
            .read()
            .ok()
            .and_then(|g| g.controls.get(agent_id).cloned())
    }

    pub fn clear_control(&self, agent_id: &str) {
        if let Ok(mut inner) = self.state.inner.write() {
            inner.controls.remove(agent_id);
        }
    }

    pub fn list(
        &self,
        status: Option<&str>,
        backend: Option<&str>,
        tag: Option<&str>,
        limit: usize,
    ) -> Vec<AgentRecord> {
        let Ok(inner) = self.state.inner.read() else {
            return Vec::new();
        };
        let status_lc = status.map(|s| s.to_ascii_lowercase());
        let backend_lc = backend.map(|b| b.to_ascii_lowercase());
        let mut items: Vec<AgentRecord> = inner
            .agents
            .values()
            .filter(|a| {
                status_lc
                    .as_ref()
                    .is_none_or(|s| a.status.to_ascii_lowercase() == *s)
            })
            .filter(|a| {
                backend_lc
                    .as_ref()
                    .is_none_or(|b| a.backend.to_ascii_lowercase() == *b)
            })
            .filter(|a| tag.is_none_or(|t| a.tags.iter().any(|at| at == t)))
            .cloned()
            .collect();
        items.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        if limit > 0 && items.len() > limit {
            items.truncate(limit);
        }
        items
    }

    pub fn remove(&self, agent_id: &str) -> bool {
        let removed = {
            let Ok(mut inner) = self.state.inner.write() else {
                return false;
            };
            if inner.agents.remove(agent_id).is_none() {
                return false;
            }
            inner.deleted_ids.insert(agent_id.to_string());
            inner.controls.remove(agent_id);
            inner.restarting_agents.remove(agent_id);
            true
        };
        if removed {
            let _ = fs::remove_file(self.state.artifacts_dir.join(format!("{agent_id}.md")));
            self.save_now();
        }
        removed
    }

    pub fn prune(&self, max_age_ms: u64, statuses: Option<&[String]>) -> (usize, Vec<String>) {
        let default_statuses = [
            "completed".to_string(),
            "failed".to_string(),
            "cancelled".to_string(),
            "timed_out".to_string(),
            "interrupted".to_string(),
        ];
        let allowed = statuses.unwrap_or(&default_statuses);
        let now = epoch_ms();
        let mut removed_ids = Vec::new();

        {
            let Ok(mut inner) = self.state.inner.write() else {
                return (0, removed_ids);
            };
            let candidates: Vec<(String, AgentRecord)> = inner
                .agents
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            for (id, rec) in candidates {
                if is_active_process_status(&rec.status) {
                    continue;
                }
                if !allowed.iter().any(|s| s == &rec.status) {
                    continue;
                }
                if max_age_ms > 0 {
                    let ts = parse_ts_ms(rec.finished_at.as_deref())
                        .or_else(|| parse_ts_ms(Some(&rec.created_at)))
                        .unwrap_or(0);
                    if now.saturating_sub(ts) < max_age_ms {
                        continue;
                    }
                }
                inner.deleted_ids.insert(id.clone());
                inner.agents.remove(&id);
                let _ = fs::remove_file(self.state.artifacts_dir.join(format!("{id}.md")));
                removed_ids.push(id);
            }
        }

        if !removed_ids.is_empty() {
            self.save_now();
        }
        (removed_ids.len(), removed_ids)
    }

    pub async fn wait_for_one_internal(
        &self,
        agent_id: &str,
        timeout_ms: u64,
        aborted: Option<&AtomicBool>,
        cancel_notify: Option<&Notify>,
    ) -> Result<AgentRecord, String> {
        self.wait_for_one_impl(agent_id, timeout_ms, aborted, cancel_notify, false)
            .await
    }

    pub async fn wait_for_one(
        &self,
        agent_id: &str,
        timeout_ms: u64,
        aborted: Option<&AtomicBool>,
        cancel_notify: Option<&Notify>,
    ) -> Result<AgentRecord, String> {
        self.wait_for_one_impl(agent_id, timeout_ms, aborted, cancel_notify, true)
            .await
    }

    async fn wait_for_one_impl(
        &self,
        agent_id: &str,
        timeout_ms: u64,
        aborted: Option<&AtomicBool>,
        cancel_notify: Option<&Notify>,
        respect_restarting: bool,
    ) -> Result<AgentRecord, String> {
        let mut rx = self.state.tx.subscribe();
        let current = self
            .get(agent_id)
            .ok_or_else(|| format!("Unknown agent_id: {agent_id}"))?;
        let is_aborted = || aborted.is_some_and(|a| a.load(Ordering::Acquire));
        let ready = |rec: &AgentRecord| {
            is_wait_settled_status(&rec.status)
                && (!respect_restarting || !self.is_restarting(agent_id))
        };
        if ready(&current) || is_aborted() {
            return Ok(current);
        }

        let deadline = if timeout_ms > 0 {
            Some(tokio::time::Instant::now() + Duration::from_millis(timeout_ms))
        } else {
            None
        };

        loop {
            if let Some(rec) = self.get(agent_id) {
                if ready(&rec) || is_aborted() {
                    return Ok(rec);
                }
            }
            let wait_fut = async {
                loop {
                    tokio::select! {
                        biased;
                        _ = async {
                            if let Some(n) = cancel_notify {
                                n.notified().await;
                            } else {
                                std::future::pending::<()>().await;
                            }
                        } => {
                            return;
                        }
                        msg = rx.recv() => {
                            match msg {
                                Ok(StoreNotification::Settled { agent_id: id, .. })
                                | Ok(StoreNotification::StateChanged { agent_id: id }) if id == agent_id => {
                                    return;
                                }
                                Err(broadcast::error::RecvError::Lagged(_)) => return,
                                Err(broadcast::error::RecvError::Closed) => return,
                                _ => {}
                            }
                        }
                    }
                }
            };

            if let Some(dl) = deadline {
                if tokio::time::timeout_at(dl, wait_fut).await.is_err() {
                    return self
                        .get(agent_id)
                        .ok_or_else(|| format!("Unknown agent_id: {agent_id}"));
                }
            } else {
                wait_fut.await;
            }
        }
    }

    pub async fn wait_for_many(
        &self,
        agent_ids: &[String],
        mode: &str,
        timeout_ms: u64,
        aborted: Option<&AtomicBool>,
        cancel_notify: Option<&Notify>,
    ) -> Result<WaitManyResult, String> {
        if agent_ids.is_empty() {
            return Ok(WaitManyResult {
                completed: Vec::new(),
                pending: Vec::new(),
                timed_out: false,
            });
        }

        let mut unique_ids = Vec::new();
        let mut seen = HashSet::new();
        for id in agent_ids {
            if seen.insert(id.clone()) {
                if self.get(id).is_none() {
                    return Err(format!("Unknown agent_id: {id}"));
                }
                unique_ids.push(id.clone());
            }
        }

        let is_aborted = || aborted.is_some_and(|a| a.load(Ordering::Acquire));
        let is_finished = |id: &str| match self.get(id) {
            None => true,
            Some(a) => is_wait_settled_status(&a.status) && !self.is_restarting(id),
        };

        if !is_aborted() {
            let start = tokio::time::Instant::now();
            let deadline = if timeout_ms > 0 {
                Some(start + Duration::from_millis(timeout_ms))
            } else {
                None
            };

            let target_met = || {
                if mode == "any" {
                    unique_ids.iter().any(|id| is_finished(id))
                } else {
                    unique_ids.iter().all(|id| is_finished(id))
                }
            };
            let mut rx = self.state.tx.subscribe();
            loop {
                if is_aborted() || target_met() {
                    break;
                }
                let wait_fut = async {
                    tokio::select! {
                        biased;
                        _ = async {
                            if let Some(n) = cancel_notify {
                                n.notified().await;
                            } else {
                                std::future::pending::<()>().await;
                            }
                        } => {}
                        _ = async {
                            loop {
                                match rx.recv().await {
                                    Ok(StoreNotification::Settled { agent_id, .. })
                                    | Ok(StoreNotification::StateChanged { agent_id }) => {
                                        if seen.contains(&agent_id) {
                                            break;
                                        }
                                    }
                                    Err(broadcast::error::RecvError::Lagged(_))
                                    | Err(broadcast::error::RecvError::Closed) => break,
                                    _ => {}
                                }
                            }
                        } => {}
                    }
                };
                if let Some(dl) = deadline {
                    if tokio::time::timeout_at(dl, wait_fut).await.is_err() {
                        break;
                    }
                } else {
                    wait_fut.await;
                }
            }
        }

        let mut completed = Vec::new();
        let mut pending = Vec::new();
        for id in &unique_ids {
            if let Some(rec) = self.get(id) {
                if !is_wait_settled_status(&rec.status) || self.is_restarting(id) {
                    pending.push(rec);
                } else {
                    completed.push(rec);
                }
            }
        }

        let timed_out = !is_aborted()
            && !pending.is_empty()
            && (mode == "all" || completed.is_empty());

        Ok(WaitManyResult {
            completed,
            pending,
            timed_out,
        })
    }

    pub fn summarize(&self, rec: &AgentRecord, opts: SummarizeOptions) -> Value {
        let is_active = is_active_process_status(&rec.status);
        let elapsed_ms = if is_active {
            parse_ts_ms(rec.started_at.as_deref())
                .or_else(|| parse_ts_ms(Some(&rec.created_at)))
                .map(|ref_ts| epoch_ms().saturating_sub(ref_ts))
        } else {
            rec.duration_ms
        };
        let last_event = rec.events.last().cloned();
        let live_open = self.is_live_session_open_rec(rec);

        if opts.compact {
            let output_preview = if rec.output_text.is_empty() {
                String::new()
            } else {
                truncate_text(&rec.output_text, 200)
            };
            let error_preview = rec.error.as_deref().map(|e| truncate_text(e, 200));
            return json!({
                "agent_id": rec.agent_id,
                "name": rec.name,
                "role": rec.role,
                "backend": rec.backend,
                "model": rec.model,
                "reasoning_effort": rec.reasoning_effort,
                "context_window": rec.context_window,
                "permission_mode": rec.permission_mode,
                "transport": rec.transport,
                "live_session_open": live_open,
                "queued_messages": rec.queued_messages,
                "status": rec.status,
                "pending_input": rec.pending_input,
                "session_id": rec.session_id,
                "duration_ms": rec.duration_ms,
                "elapsed_ms": elapsed_ms,
                "turn_count": rec.turns.len(),
                "worktree": rec.worktree.as_ref().map(|w| json!({
                    "path": w.path,
                    "branch": w.branch,
                })),
                "last_event": last_event,
                "output_preview": output_preview,
                "error_preview": error_preview,
            });
        }

        let max_out = if opts.max_output_chars == 0 {
            40_000
        } else {
            opts.max_output_chars
        };
        let mut out = serde_json::Map::new();
        out.insert("agent_id".into(), json!(rec.agent_id));
        out.insert("name".into(), json!(rec.name));
        out.insert("role".into(), json!(rec.role));
        out.insert("tags".into(), json!(rec.tags));
        out.insert("backend".into(), json!(rec.backend));
        out.insert("model".into(), json!(rec.model));
        out.insert("reasoning_effort".into(), json!(rec.reasoning_effort));
        out.insert("context_window".into(), json!(rec.context_window));
        out.insert("agent_profile".into(), json!(rec.agent_profile));
        out.insert("permission_mode".into(), json!(rec.permission_mode));
        out.insert("transport".into(), json!(rec.transport));
        out.insert("live_session_open".into(), json!(live_open));
        out.insert("queued_messages".into(), json!(rec.queued_messages));
        out.insert("pending_input".into(), json!(rec.pending_input));
        out.insert("cwd".into(), json!(rec.cwd));
        out.insert("worktree".into(), json!(rec.worktree));
        out.insert("session_id".into(), json!(rec.session_id));
        out.insert("status".into(), json!(rec.status));
        out.insert("created_at".into(), json!(rec.created_at));
        out.insert("started_at".into(), json!(rec.started_at));
        out.insert("finished_at".into(), json!(rec.finished_at));
        out.insert("duration_ms".into(), json!(rec.duration_ms));
        out.insert("elapsed_ms".into(), json!(elapsed_ms));
        out.insert("exit_code".into(), json!(rec.exit_code));
        out.insert("last_event".into(), json!(last_event));
        out.insert("artifact_path".into(), json!(rec.artifact_path));
        out.insert(
            "output_text".into(),
            json!(truncate_text(&rec.output_text, max_out)),
        );
        let rs_out = if rec.reasoning_summary.is_empty() {
            String::new()
        } else {
            truncate_text(&rec.reasoning_summary, 4000)
        };
        out.insert("reasoning_summary".into(), json!(rs_out));
        out.insert("usage".into(), json!(rec.usage));
        out.insert("error".into(), json!(rec.error));
        out.insert("git_summary".into(), json!(rec.git_summary));
        out.insert("turn_count".into(), json!(rec.turns.len()));
        if opts.include_events {
            out.insert("events".into(), json!(rec.events));
            out.insert("stderr_tail".into(), json!(rec.stderr_tail));
        }
        if opts.include_turns {
            out.insert("turns".into(), json!(rec.turns));
        }
        Value::Object(out)
    }

    pub fn running_count(&self) -> usize {
        self.count_status("running")
    }

    pub fn queued_count(&self) -> usize {
        self.count_status("queued")
    }

    pub fn awaiting_input_count(&self) -> usize {
        self.count_status("awaiting_input")
    }

    fn count_status(&self, status: &str) -> usize {
        self.state
            .inner
            .read()
            .map(|g| {
                g.agents
                    .values()
                    .filter(|a| a.host_pid == Some(self.state.host_pid) && a.status == status)
                    .count()
            })
            .unwrap_or(0)
    }

    pub fn total_count(&self) -> usize {
        self.state
            .inner
            .read()
            .map(|g| g.agents.len())
            .unwrap_or(0)
    }
}
