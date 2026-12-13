use crate::backends::grok::resolve_grok_target_model;
use crate::backends::{BackendRegistry, CodingBackend};
use crate::config::BridgeConfig;
use crate::core::daemon_pool::{
    DaemonPool, LiveAgentControl, LiveTurnCallbacks, LiveTurnRequest, PrepareSessionParams,
};
use crate::core::store::{
    is_active_process_status, AgentControl, AgentPatch, AgentStore, BoxFuture, CreateRecordInput,
    SummarizeOptions,
};
use crate::core::types::{AgentEvent, AgentRecord, AgentRunRequest, TurnRecord};
use crate::core::worktree::{create_worktree, get_worktree_diff, remove_worktree};
use crate::utils::exec::{cleanup_paths, signal_process_group_or_pid};
use crate::utils::paths::{build_child_env, resolve_cwd};
use crate::utils::text::{
    append_rolling_tail_in_place, normalize_permission_mode, now_iso, parse_context_window,
    push_bounded_event, resolve_timeout_ms, truncate_text,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{oneshot, Notify};

pub type SpawnBatchDoneCb = Arc<dyn Fn(AgentRecord, usize, Vec<String>) + Send + Sync>;

struct QueuedFollowUp {
    req: AgentRunRequest,
    done_tx: oneshot::Sender<Result<Value, String>>,
}

struct CliControl {
    cancel_fn: Arc<dyn Fn(&str) + Send + Sync>,
}

impl AgentControl for CliControl {
    fn cancel(&self, reason: &str) {
        (self.cancel_fn)(reason);
    }
}

struct LiveTurnCallbackImpl {
    agent_id: String,
    store: AgentStore,
    config: Arc<BridgeConfig>,
    track_session_cb: Arc<dyn Fn(&str) + Send + Sync>,
}

impl LiveTurnCallbacks for LiveTurnCallbackImpl {
    fn on_session_id(&self, sid: &str) {
        let should_notify = self
            .store
            .get(&self.agent_id)
            .is_some_and(|rec| rec.session_id.as_deref() != Some(sid));
        if should_notify && !sid.is_empty() {
            (self.track_session_cb)(sid);
            self.store.update_live_streaming(
                &self.agent_id,
                None,
                None,
                None,
                Some(sid.to_string()),
                None,
                None,
            );
        }
    }

    fn on_turn_started(&self, turn_id: &str) {
        if !turn_id.is_empty() {
            self.store.update_live_streaming(
                &self.agent_id,
                None,
                None,
                None,
                None,
                Some(turn_id.to_string()),
                None,
            );
        }
    }

    fn on_live_update(&self, text: &str, reasoning: &str, events: &[AgentEvent], _sid: &str) {
        let out_txt = if !text.is_empty() {
            Some(truncate_text(text, self.config.max_response_chars))
        } else {
            None
        };
        let rs = if !reasoning.is_empty() {
            Some(truncate_text(reasoning, 4000))
        } else {
            None
        };
        let mut evs = events.to_vec();
        if evs.len() > self.config.max_event_buffer {
            let drop_n = evs.len() - self.config.max_event_buffer;
            evs.drain(0..drop_n);
        }
        self.store
            .update_live_streaming(&self.agent_id, out_txt, rs, Some(evs), None, None, None);
    }

    fn on_awaiting_input(&self, pending: crate::core::types::PendingInput, events: &[AgentEvent]) {
        self.store.update(
            &self.agent_id,
            AgentPatch {
                status: Some("awaiting_input".to_string()),
                pending_input: Some(Some(pending)),
                events: Some(events.to_vec()),
                ..Default::default()
            },
        );
    }

    fn on_input_resolved(&self) {
        self.store.update(
            &self.agent_id,
            AgentPatch {
                status: Some("running".to_string()),
                pending_input: Some(None),
                ..Default::default()
            },
        );
    }
}

struct RestartingGuard {
    store: AgentStore,
    agent_id: String,
    active: bool,
}

impl RestartingGuard {
    fn new(store: AgentStore, agent_id: &str) -> Self {
        store.set_restarting(agent_id, true);
        Self {
            store,
            agent_id: agent_id.to_string(),
            active: true,
        }
    }

    fn disarm(&mut self) {
        if self.active {
            self.active = false;
            self.store.set_restarting(&self.agent_id, false);
        }
    }
}

impl Drop for RestartingGuard {
    fn drop(&mut self) {
        self.disarm();
    }
}

struct RunnerState {
    registry: BackendRegistry,
    store: AgentStore,
    config: Arc<BridgeConfig>,
    daemon_pool: DaemonPool,
    active_sessions: Mutex<HashSet<String>>,
    pending_queues: Mutex<HashMap<String, Vec<QueuedFollowUp>>>,
    active_cancellers: Mutex<HashMap<String, Arc<dyn AgentControl>>>,
}

#[derive(Clone)]
pub struct AgentRunner {
    state: Arc<RunnerState>,
}

impl AgentRunner {
    pub fn new(
        registry: BackendRegistry,
        store: AgentStore,
        config: Arc<BridgeConfig>,
    ) -> Self {
        let daemon_pool = DaemonPool::new(config.live_session_idle_ms);
        daemon_pool.attach_store(store.clone());
        Self {
            state: Arc::new(RunnerState {
                registry,
                store,
                config,
                daemon_pool,
                active_sessions: Mutex::new(HashSet::new()),
                pending_queues: Mutex::new(HashMap::new()),
                active_cancellers: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub fn daemon_pool(&self) -> &DaemonPool {
        &self.state.daemon_pool
    }

    fn reject_pending_queue(&self, agent_id: &str, reason: &str) {
        let items = self
            .state
            .pending_queues
            .lock()
            .ok()
            .and_then(|mut g| g.remove(agent_id));
        let Some(queue) = items else {
            return;
        };
        if let Some(rec) = self.state.store.get(agent_id) {
            if rec.queued_messages > 0 {
                self.state.store.update(
                    agent_id,
                    AgentPatch {
                        queued_messages: Some(0),
                        ..Default::default()
                    },
                );
            }
        }
        for item in queue {
            let _ = item.done_tx.send(Err(reason.to_string()));
        }
    }

    pub fn cleanup_all_running(&self) {
        let queued_keys: Vec<String> = self
            .state
            .pending_queues
            .lock()
            .map(|g| g.keys().cloned().collect())
            .unwrap_or_default();
        for id in queued_keys {
            self.reject_pending_queue(&id, "Bridge process shutting down");
        }

        let active: Vec<(String, Arc<dyn AgentControl>)> = self
            .state
            .active_cancellers
            .lock()
            .map(|mut g| g.drain().collect())
            .unwrap_or_default();
        for (_id, ctrl) in active {
            ctrl.cancel("Bridge process shutting down");
        }

        for rec in self.state.store.list(Some("queued"), None, None, 0) {
            if let Some(ctrl) = self.state.store.get_control(&rec.agent_id) {
                ctrl.cancel("Bridge process shutting down");
            }
        }

        self.state
            .daemon_pool
            .close_all_sync("Bridge process shutting down");
    }

    fn should_use_live_transport(
        &self,
        backend: &Arc<dyn CodingBackend>,
        req: &AgentRunRequest,
    ) -> bool {
        let mode = req
            .transport
            .as_deref()
            .unwrap_or(&self.state.config.default_transport)
            .trim()
            .to_ascii_lowercase();
        if mode == "cli" {
            return false;
        }
        if mode == "live" {
            return true;
        }
        backend.supports_live_session(req, &self.state.config)
    }

    async fn finalize_turn_result(
        &self,
        record: &AgentRecord,
        req: &AgentRunRequest,
        started: Instant,
        status: String,
        text: String,
        reasoning: String,
        session_id: Option<String>,
        usage: Option<Value>,
        error: Option<String>,
        stderr: String,
        exit_code: Option<i32>,
        events: Option<Vec<AgentEvent>>,
        live_session_open: bool,
        child_pid_override: Option<Option<i64>>,
        tracked_session_key: &Arc<Mutex<Option<String>>>,
    ) -> AgentRecord {
        let artifact_path = self.state.store.save_artifact(&record.agent_id, &text);
        let mut git_summary = record.git_summary.clone();
        if let Some(ref wt) = record.worktree {
            if let Some(diff) = get_worktree_diff(&PathBuf::from(&wt.path), false, 12_000).await {
                git_summary = Some(diff);
            }
        }

        let finished_at = now_iso();
        let duration_ms = started.elapsed().as_millis() as u64;
        let current = self.state.store.get(&record.agent_id).unwrap_or_else(|| record.clone());
        let turn_entry = TurnRecord {
            turn: current.turns.len() + 1,
            prompt: truncate_text(&req.prompt, 2000),
            response: truncate_text(&text, 8000),
            model: req.model.clone().or(current.model.clone()),
            reasoning_effort: req.reasoning_effort.clone().or(current.reasoning_effort.clone()),
            status: status.clone(),
            duration_ms,
            timestamp: finished_at.clone(),
        };
        let mut next_turns = current.turns.clone();
        next_turns.push(turn_entry);

        if let Ok(mut key_guard) = tracked_session_key.lock() {
            if let Some(key) = key_guard.take() {
                if let Ok(mut active) = self.state.active_sessions.lock() {
                    active.remove(&key);
                }
            }
        }

        let next_child_pid = match child_pid_override {
            Some(v) => v,
            None => {
                if live_session_open {
                    current.child_pid
                } else {
                    None
                }
            }
        };

        self.state
            .store
            .update(
                &record.agent_id,
                AgentPatch {
                    status: Some(status),
                    session_id: Some(session_id.or(current.session_id.clone())),
                    live_session_open: Some(live_session_open),
                    pending_input: Some(None),
                    active_turn_id: Some(None),
                    finished_at: Some(Some(finished_at)),
                    duration_ms: Some(Some(duration_ms)),
                    exit_code: Some(exit_code),
                    child_pid: Some(next_child_pid),
                    output_text: Some(text),
                    artifact_path: Some(artifact_path),
                    reasoning_summary: Some(reasoning),
                    usage: Some(usage.or(current.usage.clone())),
                    error: Some(error),
                    stderr_tail: Some(stderr),
                    events,
                    turns: Some(next_turns),
                    git_summary: Some(git_summary),
                    ..Default::default()
                },
            )
            .unwrap_or(current)
    }

    fn make_session_tracker(
        &self,
        backend_id: &str,
        fork: bool,
        tracked_session_key: Arc<Mutex<Option<String>>>,
    ) -> Arc<dyn Fn(&str) + Send + Sync> {
        let active_sessions = Arc::clone(&self.state);
        let backend_str = backend_id.to_string();
        Arc::new(move |sid: &str| {
            if fork || sid.is_empty() {
                return;
            }
            if let Ok(mut g) = tracked_session_key.lock() {
                if g.is_none() {
                    let key = format!("{backend_str}:{sid}");
                    if let Ok(mut aset) = active_sessions.active_sessions.lock() {
                        aset.insert(key.clone());
                    }
                    *g = Some(key);
                }
            }
        })
    }

    async fn execute_live_turn(
        &self,
        record: &AgentRecord,
        backend: &Arc<dyn CodingBackend>,
        req: &AgentRunRequest,
        is_resume: bool,
        tracked_session_key: Arc<Mutex<Option<String>>>,
    ) -> AgentRecord {
        let timeout_ms = resolve_timeout_ms(req.timeout_ms, self.state.config.default_timeout_ms);
        let target_cwd = record
            .worktree
            .as_ref()
            .map(|w| PathBuf::from(&w.path))
            .unwrap_or_else(|| PathBuf::from(&record.cwd));
        let started = Instant::now();

        if let Err(err_msg) = backend.validate_live_session(
            &AgentRunRequest {
                permission_mode: Some(normalize_permission_mode(
                    req.permission_mode.as_deref().or(Some(&record.permission_mode)),
                    &self.state.config.default_permission_mode,
                )),
                ..req.clone()
            },
            &self.state.config,
        ) {
            return self
                .finalize_turn_result(
                    record,
                    req,
                    started,
                    "failed".to_string(),
                    String::new(),
                    String::new(),
                    record.session_id.clone(),
                    record.usage.clone(),
                    Some(err_msg),
                    String::new(),
                    None,
                    Some(record.events.clone()),
                    false,
                    Some(None),
                    &tracked_session_key,
                )
                .await;
        }

        let Some(bin) = backend.resolve_bin(&self.state.config) else {
            return self
                .finalize_turn_result(
                    record,
                    req,
                    started,
                    "failed".to_string(),
                    String::new(),
                    String::new(),
                    record.session_id.clone(),
                    record.usage.clone(),
                    Some(format!("{} binary not found in PATH", backend.id())),
                    String::new(),
                    None,
                    Some(record.events.clone()),
                    false,
                    Some(None),
                    &tracked_session_key,
                )
                .await;
        };

        let desired_ctx = parse_context_window(req.context_window.as_ref())
            .ok()
            .flatten()
            .or(record.context_window);
        let eff_perm = normalize_permission_mode(
            req.permission_mode.as_deref().or(Some(&record.permission_mode)),
            &self.state.config.default_permission_mode,
        );
        let eff_perm_derived = if record.backend == "opencode"
            && (req.agent_profile.as_deref() == Some("plan")
                || record.agent_profile.as_deref() == Some("plan"))
        {
            "read_only".to_string()
        } else {
            eff_perm.clone()
        };

        let eff_model = req
            .model
            .clone()
            .or_else(|| record.model.clone())
            .or_else(|| self.state.config.backend_config(backend.id()).default_model.clone());
        let eff_effort = req
            .reasoning_effort
            .clone()
            .or_else(|| record.reasoning_effort.clone());

        let env = build_child_env(req.env.as_ref());
        let grok_target_model = if record.backend == "grok" && desired_ctx.is_some() {
            Some(resolve_grok_target_model(
                &AgentRunRequest {
                    model: eff_model.clone(),
                    env: req.env.clone(),
                    ..Default::default()
                },
                &self.state.config,
            ))
        } else {
            None
        };

        let cancelled_before_start = Arc::new(AtomicBool::new(false));
        let cancel_reason_lock = Arc::new(Mutex::new(None::<String>));
        let timed_out_flag = Arc::new(AtomicBool::new(false));
        let cancel_notify = Arc::new(Notify::new());

        let c_flag = Arc::clone(&cancelled_before_start);
        let c_reason = Arc::clone(&cancel_reason_lock);
        let c_notify = Arc::clone(&cancel_notify);
        let pool_c = self.state.daemon_pool.clone();
        let aid_c = record.agent_id.clone();

        let cancel_cb: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |reason: &str| {
            if c_flag.swap(true, Ordering::AcqRel) {
                return;
            }
            if let Ok(mut g) = c_reason.lock() {
                *g = Some(reason.to_string());
            }
            c_notify.notify_waiters();
            let pool = pool_c.clone();
            let aid = aid_c.clone();
            let r = reason.to_string();
            tokio::spawn(async move {
                let _ = pool.interrupt(&aid).await;
                let _ = pool.close_agent_session(&aid, &r).await;
            });
        });

        let ctrl: Arc<dyn AgentControl> = LiveAgentControl::new(
            self.state.daemon_pool.clone(),
            record.agent_id.clone(),
            record.backend == "codex",
            Arc::clone(&cancel_cb),
        );

        if let Ok(mut g) = self.state.active_cancellers.lock() {
            g.insert(record.agent_id.clone(), Arc::clone(&ctrl));
        }
        self.state.store.set_control(&record.agent_id, ctrl);

        let timeout_cancel_flag = Arc::new(AtomicBool::new(false));
        let timeout_task = if timeout_ms > 0 {
            let t_flag = Arc::clone(&timed_out_flag);
            let t_cancel = Arc::clone(&timeout_cancel_flag);
            let cb = Arc::clone(&cancel_cb);
            Some(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
                if !t_cancel.load(Ordering::Acquire) {
                    t_flag.store(true, Ordering::Release);
                    cb(&format!("Timed out after {timeout_ms}ms"));
                }
            }))
        } else {
            None
        };

        let prep_params = PrepareSessionParams {
            agent_id: record.agent_id.clone(),
            backend: record.backend.clone(),
            bin,
            cwd: target_cwd.clone(),
            env,
            extra_env_overrides: req.env.clone(),
            model: eff_model.clone(),
            reasoning_effort: eff_effort.clone(),
            context_window: desired_ctx,
            permission_mode: eff_perm_derived.clone(),
            role: req.role.clone(),
            system_prompt: req.system_prompt.clone(),
            session_id: if is_resume {
                req.session_id.clone().or_else(|| record.session_id.clone())
            } else {
                record.session_id.clone()
            },
            fork: req.fork.unwrap_or(false),
            grok_target_model,
            grok_real_home: None,
        };

        let prep_fut = self.state.daemon_pool.prepare_session(&prep_params);
        let prep_res = tokio::select! {
            r = prep_fut => r,
            _ = cancel_notify.notified() => Err(
                cancel_reason_lock
                    .lock()
                    .ok()
                    .and_then(|g| g.clone())
                    .unwrap_or_else(|| "Cancelled by caller".to_string())
            ),
        };

        let prepared = match prep_res {
            Ok(p) => p,
            Err(err_msg) => {
                timeout_cancel_flag.store(true, Ordering::Release);
                if let Some(h) = timeout_task {
                    h.abort();
                }
                if let Ok(mut g) = self.state.active_cancellers.lock() {
                    g.remove(&record.agent_id);
                }
                let is_to = timed_out_flag.load(Ordering::Acquire);
                let is_can = cancelled_before_start.load(Ordering::Acquire);
                let status = if is_to {
                    "timed_out".to_string()
                } else if is_can {
                    "cancelled".to_string()
                } else {
                    "failed".to_string()
                };
                let stderr = self.state.daemon_pool.stderr_tail_for(&record.agent_id);
                let _ = self
                    .state
                    .daemon_pool
                    .close_agent_session(&record.agent_id, &err_msg)
                    .await;
                return self
                    .finalize_turn_result(
                        record,
                        req,
                        started,
                        status,
                        String::new(),
                        String::new(),
                        record.session_id.clone(),
                        record.usage.clone(),
                        Some(err_msg),
                        stderr,
                        None,
                        Some(record.events.clone()),
                        false,
                        Some(None),
                        &tracked_session_key,
                    )
                    .await;
            }
        };

        if cancelled_before_start.load(Ordering::Acquire) {
            timeout_cancel_flag.store(true, Ordering::Release);
            if let Some(h) = timeout_task {
                h.abort();
            }
            if let Ok(mut g) = self.state.active_cancellers.lock() {
                g.remove(&record.agent_id);
            }
            let is_to = timed_out_flag.load(Ordering::Acquire);
            let reason = cancel_reason_lock
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_else(|| "Cancelled by caller".to_string());
            let _ = self
                .state
                .daemon_pool
                .close_agent_session(&record.agent_id, &reason)
                .await;
            return self
                .finalize_turn_result(
                    record,
                    req,
                    started,
                    if is_to { "timed_out" } else { "cancelled" }.to_string(),
                    String::new(),
                    String::new(),
                    Some(prepared.session_id),
                    record.usage.clone(),
                    Some(reason),
                    String::new(),
                    None,
                    Some(record.events.clone()),
                    false,
                    Some(None),
                    &tracked_session_key,
                )
                .await;
        }

        let track_cb = self.make_session_tracker(
            &record.backend,
            req.fork.unwrap_or(false),
            Arc::clone(&tracked_session_key),
        );
        track_cb(&prepared.session_id);

        self.state.store.update(
            &record.agent_id,
            AgentPatch {
                host_pid: Some(Some(self.state.store.host_pid())),
                child_pid: Some(prepared.child_pid),
                transport: Some("live".to_string()),
                live_session_open: Some(true),
                session_id: Some(Some(prepared.session_id.clone())),
                ..Default::default()
            },
        );

        let cb: Arc<dyn LiveTurnCallbacks> = Arc::new(LiveTurnCallbackImpl {
            agent_id: record.agent_id.clone(),
            store: self.state.store.clone(),
            config: Arc::clone(&self.state.config),
            track_session_cb: Arc::clone(&track_cb),
        });

        let turn_req = LiveTurnRequest {
            prompt: req.prompt.clone(),
            model: req.model.clone(),
            reasoning_effort: req.reasoning_effort.clone(),
            context_window: desired_ctx,
            permission_mode: eff_perm_derived,
            role: req.role.clone(),
            system_prompt: req.system_prompt.clone(),
            cwd: target_cwd,
            files: req.files.clone().unwrap_or_default(),
            output_schema: req.output_schema.clone(),
        };

        let turn_fut = self
            .state
            .daemon_pool
            .run_turn(&record.agent_id, &turn_req, cb);

        let turn_outcome = tokio::select! {
            r = turn_fut => r,
            _ = cancel_notify.notified() => Err(
                cancel_reason_lock
                    .lock()
                    .ok()
                    .and_then(|g| g.clone())
                    .unwrap_or_else(|| "Cancelled by caller".to_string())
            ),
        };

        timeout_cancel_flag.store(true, Ordering::Release);
        if let Some(h) = timeout_task {
            h.abort();
        }
        if let Ok(mut g) = self.state.active_cancellers.lock() {
            g.remove(&record.agent_id);
        }

        let is_to = timed_out_flag.load(Ordering::Acquire);
        let is_can = cancelled_before_start.load(Ordering::Acquire);
        let latest_rec = self
            .state
            .store
            .get(&record.agent_id)
            .unwrap_or_else(|| record.clone());
        let stderr = self.state.daemon_pool.stderr_tail_for(&record.agent_id);
        let current_child_pid = self.state.daemon_pool.child_pid_for(&record.agent_id);

        match turn_outcome {
            Ok(turn_res) => {
                let mut status = turn_res.status;
                let mut err_msg = turn_res.error;
                if is_to {
                    status = "timed_out".to_string();
                    err_msg = Some(format!("Agent timed out after {timeout_ms}ms"));
                } else if is_can {
                    status = "cancelled".to_string();
                    err_msg = cancel_reason_lock
                        .lock()
                        .ok()
                        .and_then(|g| g.clone())
                        .or_else(|| Some("Cancelled by caller".to_string()));
                }

                let keep_warm = !is_to
                    && !is_can
                    && self.state.daemon_pool.has_open(&record.agent_id);
                if !keep_warm {
                    let close_r = err_msg.as_deref().unwrap_or("Session closed");
                    let _ = self
                        .state
                        .daemon_pool
                        .close_agent_session(&record.agent_id, close_r)
                        .await;
                }

                self.finalize_turn_result(
                    &latest_rec,
                    req,
                    started,
                    status,
                    turn_res.text,
                    turn_res.reasoning,
                    turn_res.session_id.or(Some(prepared.session_id)),
                    turn_res.usage,
                    err_msg,
                    stderr,
                    None,
                    Some(turn_res.events),
                    keep_warm,
                    Some(if keep_warm { current_child_pid } else { None }),
                    &tracked_session_key,
                )
                .await
            }
            Err(err_str) => {
                let status = if is_to {
                    "timed_out".to_string()
                } else if is_can {
                    "cancelled".to_string()
                } else {
                    "failed".to_string()
                };
                let err_msg = if is_to {
                    format!("Agent timed out after {timeout_ms}ms")
                } else if is_can {
                    cancel_reason_lock
                        .lock()
                        .ok()
                        .and_then(|g| g.clone())
                        .unwrap_or_else(|| "Cancelled by caller".to_string())
                } else {
                    err_str
                };

                let open = !is_to && !is_can && self.state.daemon_pool.has_open(&record.agent_id);
                if !open {
                    let _ = self
                        .state
                        .daemon_pool
                        .close_agent_session(&record.agent_id, &err_msg)
                        .await;
                }

                self.finalize_turn_result(
                    &latest_rec,
                    req,
                    started,
                    status,
                    latest_rec.output_text.clone(),
                    latest_rec.reasoning_summary.clone(),
                    Some(prepared.session_id),
                    latest_rec.usage.clone(),
                    Some(err_msg),
                    stderr,
                    None,
                    Some(latest_rec.events.clone()),
                    open,
                    Some(if open { current_child_pid } else { None }),
                    &tracked_session_key,
                )
                .await
            }
        }
    }

    async fn execute_cli_turn(
        &self,
        record: &AgentRecord,
        backend: &Arc<dyn CodingBackend>,
        req: &AgentRunRequest,
        is_resume: bool,
        tracked_session_key: Arc<Mutex<Option<String>>>,
    ) -> AgentRecord {
        let timeout_ms = resolve_timeout_ms(req.timeout_ms, self.state.config.default_timeout_ms);

        if self.state.daemon_pool.has_open(&record.agent_id) {
            let _ = self
                .state
                .daemon_pool
                .close_agent_session(&record.agent_id, "Switching to CLI transport")
                .await;
        }

        let cancelled_before_spawn = Arc::new(AtomicBool::new(false));
        let pre_spawn_reason = Arc::new(Mutex::new(None::<String>));
        let ps_flag = Arc::clone(&cancelled_before_spawn);
        let ps_reason = Arc::clone(&pre_spawn_reason);
        let pre_ctrl: Arc<dyn AgentControl> = Arc::new(CliControl {
            cancel_fn: Arc::new(move |reason: &str| {
                ps_flag.store(true, Ordering::Release);
                if let Ok(mut g) = ps_reason.lock() {
                    *g = Some(reason.to_string());
                }
            }),
        });
        if let Ok(mut g) = self.state.active_cancellers.lock() {
            g.insert(record.agent_id.clone(), Arc::clone(&pre_ctrl));
        }
        self.state.store.set_control(&record.agent_id, pre_ctrl);

        let inv_cwd = record
            .worktree
            .as_ref()
            .map(|w| w.path.clone())
            .unwrap_or_else(|| record.cwd.clone());
        let inv_req = AgentRunRequest {
            cwd: Some(inv_cwd),
            model: req.model.clone().or_else(|| record.model.clone()),
            reasoning_effort: req
                .reasoning_effort
                .clone()
                .or_else(|| record.reasoning_effort.clone()),
            context_window: req
                .context_window
                .clone()
                .or_else(|| record.context_window.map(|n| json!(n))),
            agent_profile: req
                .agent_profile
                .clone()
                .or_else(|| record.agent_profile.clone()),
            permission_mode: Some(normalize_permission_mode(
                req.permission_mode.as_deref().or(Some(&record.permission_mode)),
                &self.state.config.default_permission_mode,
            )),
            session_id: if is_resume {
                req.session_id.clone().or_else(|| record.session_id.clone())
            } else {
                None
            },
            ..req.clone()
        };

        let inv = match backend
            .build_invocation(&inv_req, &self.state.config, None)
            .await
        {
            Ok(i) => i,
            Err(err_msg) => {
                if let Ok(mut g) = self.state.active_cancellers.lock() {
                    g.remove(&record.agent_id);
                }
                if let Ok(mut kg) = tracked_session_key.lock() {
                    if let Some(k) = kg.take() {
                        if let Ok(mut aset) = self.state.active_sessions.lock() {
                            aset.remove(&k);
                        }
                    }
                }
                let was_can = cancelled_before_spawn.load(Ordering::Acquire);
                let final_err = if was_can {
                    pre_spawn_reason
                        .lock()
                        .ok()
                        .and_then(|g| g.clone())
                        .unwrap_or_else(|| "Cancelled by caller".to_string())
                } else {
                    err_msg
                };
                return self
                    .state
                    .store
                    .update(
                        &record.agent_id,
                        AgentPatch {
                            status: Some(if was_can { "cancelled" } else { "failed" }.to_string()),
                            live_session_open: Some(false),
                            finished_at: Some(Some(now_iso())),
                            duration_ms: Some(Some(0)),
                            error: Some(Some(final_err)),
                            ..Default::default()
                        },
                    )
                    .unwrap_or_else(|| record.clone());
            }
        };

        if cancelled_before_spawn.load(Ordering::Acquire) {
            cleanup_paths(&inv.cleanup_paths);
            if let Ok(mut g) = self.state.active_cancellers.lock() {
                g.remove(&record.agent_id);
            }
            if let Ok(mut kg) = tracked_session_key.lock() {
                if let Some(k) = kg.take() {
                    if let Ok(mut aset) = self.state.active_sessions.lock() {
                        aset.remove(&k);
                    }
                }
            }
            let reason = pre_spawn_reason
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_else(|| "Cancelled by caller".to_string());
            return self
                .state
                .store
                .update(
                    &record.agent_id,
                    AgentPatch {
                        status: Some("cancelled".to_string()),
                        live_session_open: Some(false),
                        finished_at: Some(Some(now_iso())),
                        duration_ms: Some(Some(0)),
                        error: Some(Some(reason)),
                        ..Default::default()
                    },
                )
                .unwrap_or_else(|| record.clone());
        }

        let mut cmd = Command::new(&inv.bin);
        cmd.args(&inv.args)
            .current_dir(&inv.cwd)
            .env_clear()
            .envs(&inv.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);

        let started = Instant::now();
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                cleanup_paths(&inv.cleanup_paths);
                if let Ok(mut g) = self.state.active_cancellers.lock() {
                    g.remove(&record.agent_id);
                }
                if let Ok(mut kg) = tracked_session_key.lock() {
                    if let Some(k) = kg.take() {
                        if let Ok(mut aset) = self.state.active_sessions.lock() {
                            aset.remove(&k);
                        }
                    }
                }
                return self
                    .state
                    .store
                    .update(
                        &record.agent_id,
                        AgentPatch {
                            status: Some("failed".to_string()),
                            live_session_open: Some(false),
                            finished_at: Some(Some(now_iso())),
                            duration_ms: Some(Some(started.elapsed().as_millis() as u64)),
                            error: Some(Some(format!(
                                "Failed to spawn {}: {err}",
                                inv.bin.display()
                            ))),
                            ..Default::default()
                        },
                    )
                    .unwrap_or_else(|| record.clone());
            }
        };

        let child_pid_i64 = child.id().map(|id| id as i64);
        let child_pid_i32 = child.id().map(|id| id as i32);

        let cancelled_flag = Arc::new(AtomicBool::new(false));
        let cancel_reason = Arc::new(Mutex::new(None::<String>));
        let timed_out_flag = Arc::new(AtomicBool::new(false));

        let c_flag = Arc::clone(&cancelled_flag);
        let c_reason = Arc::clone(&cancel_reason);
        let cancel_fn: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |reason: &str| {
            if c_flag.swap(true, Ordering::AcqRel) {
                return;
            }
            if let Ok(mut g) = c_reason.lock() {
                *g = Some(reason.to_string());
            }
            if let Some(pid) = child_pid_i32 {
                #[cfg(unix)]
                signal_process_group_or_pid(pid, libc::SIGTERM);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(4000)).await;
                    #[cfg(unix)]
                    signal_process_group_or_pid(pid, libc::SIGKILL);
                });
            }
        });

        let ctrl: Arc<dyn AgentControl> = Arc::new(CliControl {
            cancel_fn: Arc::clone(&cancel_fn),
        });
        if let Ok(mut g) = self.state.active_cancellers.lock() {
            g.insert(record.agent_id.clone(), Arc::clone(&ctrl));
        }
        self.state.store.set_control(&record.agent_id, ctrl);
        self.state.store.update(
            &record.agent_id,
            AgentPatch {
                host_pid: Some(Some(self.state.store.host_pid())),
                child_pid: Some(child_pid_i64),
                transport: Some("cli".to_string()),
                live_session_open: Some(false),
                ..Default::default()
            },
        );

        let timeout_cancel_flag = Arc::new(AtomicBool::new(false));
        let timeout_task = if timeout_ms > 0 {
            let t_flag = Arc::clone(&timed_out_flag);
            let t_cancel = Arc::clone(&timeout_cancel_flag);
            let cb = Arc::clone(&cancel_fn);
            Some(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
                if !t_cancel.load(Ordering::Acquire) {
                    t_flag.store(true, Ordering::Release);
                    cb(&format!("Timed out after {timeout_ms}ms"));
                }
            }))
        } else {
            None
        };

        if let Some(mut stdin) = child.stdin.take() {
            if let Some(ref s) = inv.stdin_text {
                let _ = stdin.write_all(s.as_bytes()).await;
            }
            let _ = stdin.shutdown().await;
        }

        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();

        let parser = Arc::new(Mutex::new(backend.create_output_parser(&inv.parser_mode)));
        let track_cb = self.make_session_tracker(
            &record.backend,
            req.fork.unwrap_or(false),
            Arc::clone(&tracked_session_key),
        );

        let store_out = self.state.store.clone();
        let cfg_out = Arc::clone(&self.state.config);
        let parser_out = Arc::clone(&parser);
        let aid_out = record.agent_id.clone();
        let track_out = Arc::clone(&track_cb);

        let stdout_handle = tokio::spawn(async move {
            let mut stdout_full = String::new();
            let mut last_event_count = 0usize;
            let mut last_event_ts = String::new();
            let mut last_live_text = String::new();
            let mut last_live_reasoning = String::new();
            let mut last_sid = String::new();

            if let Some(pipe) = stdout_pipe {
                let mut reader = BufReader::new(pipe).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    stdout_full.push_str(&line);
                    stdout_full.push('\n');
                    if stdout_full.len() > 600_000 {
                        let mut start = stdout_full.len() - 512_000;
                        while start < stdout_full.len() && !stdout_full.is_char_boundary(start) {
                            start += 1;
                        }
                        stdout_full.drain(..start);
                    }

                    let (sid_opt, ev_slice, live_text, live_reasoning) = {
                        let Ok(mut p) = parser_out.lock() else {
                            continue;
                        };
                        p.feed_line(&line);
                        let sid = p.get_live_session_id().map(str::to_string);
                        let evs = p.get_live_events().to_vec();
                        let lt = p.get_live_text();
                        let lr = p.get_live_reasoning();
                        (sid, evs, lt, lr)
                    };

                    let mut next_sid = None;
                    if let Some(sid) = sid_opt {
                        if sid != last_sid {
                            last_sid = sid.clone();
                            track_out(&sid);
                            next_sid = Some(sid);
                        }
                    }

                    let mut next_evs = None;
                    let tail_ts = ev_slice
                        .last()
                        .map(|e| e.timestamp.clone())
                        .unwrap_or_default();
                    if ev_slice.len() != last_event_count || tail_ts != last_event_ts {
                        last_event_count = ev_slice.len();
                        last_event_ts = tail_ts;
                        let mut trimmed = ev_slice;
                        if trimmed.len() > cfg_out.max_event_buffer {
                            let drop_n = trimmed.len() - cfg_out.max_event_buffer;
                            trimmed.drain(0..drop_n);
                        }
                        next_evs = Some(trimmed);
                    }

                    let mut next_txt = None;
                    if !live_text.is_empty() && live_text != last_live_text {
                        last_live_text = live_text.clone();
                        next_txt = Some(truncate_text(&live_text, cfg_out.max_response_chars));
                    }

                    let mut next_rs = None;
                    if !live_reasoning.is_empty() && live_reasoning != last_live_reasoning {
                        last_live_reasoning = live_reasoning.clone();
                        next_rs = Some(truncate_text(&live_reasoning, 4000));
                    }

                    if next_sid.is_some()
                        || next_evs.is_some()
                        || next_txt.is_some()
                        || next_rs.is_some()
                    {
                        store_out.update_live_streaming(
                            &aid_out, next_txt, next_rs, next_evs, next_sid, None, None,
                        );
                    }
                }
            }
            stdout_full
        });

        let store_err = self.state.store.clone();
        let aid_err = record.agent_id.clone();
        let stderr_handle = tokio::spawn(async move {
            let mut stderr_tail = String::new();
            if let Some(mut pipe) = stderr_pipe {
                let mut buf = [0u8; 4096];
                loop {
                    match pipe.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let chunk = String::from_utf8_lossy(&buf[..n]);
                            append_rolling_tail_in_place(&mut stderr_tail, &chunk, 65_536);
                            store_err.update_live_streaming(
                                &aid_err,
                                None,
                                None,
                                None,
                                None,
                                None,
                                Some(stderr_tail.clone()),
                            );
                        }
                    }
                }
            }
            stderr_tail
        });

        let wait_res = child.wait().await;
        timeout_cancel_flag.store(true, Ordering::Release);
        if let Some(h) = timeout_task {
            h.abort();
        }
        if let Ok(mut g) = self.state.active_cancellers.lock() {
            g.remove(&record.agent_id);
        }

        let stdout_full = stdout_handle.await.unwrap_or_default();
        let stderr_tail = stderr_handle.await.unwrap_or_default();

        let (exit_code, exit_signal, spawn_err) = match wait_res {
            Ok(st) => {
                #[cfg(unix)]
                let sig = {
                    use std::os::unix::process::ExitStatusExt;
                    st.signal()
                };
                #[cfg(not(unix))]
                let sig = None;
                (st.code(), sig, None)
            }
            Err(e) => (None, None, Some(e.to_string())),
        };

        let output_file_text = inv
            .output_file_path
            .as_ref()
            .filter(|p| p.exists())
            .and_then(|p| fs::read_to_string(p).ok())
            .unwrap_or_default();

        cleanup_paths(&inv.cleanup_paths);

        let parsed = parser
            .lock()
            .map(|mut p| p.finalize(&stdout_full, &stderr_tail, exit_code, &output_file_text))
            .unwrap_or_default();

        let mut status = "completed".to_string();
        let mut error_msg = parsed.error.clone();
        if timed_out_flag.load(Ordering::Acquire) {
            status = "timed_out".to_string();
            error_msg = Some(format!("Agent timed out after {timeout_ms}ms"));
        } else if cancelled_flag.load(Ordering::Acquire) {
            status = "cancelled".to_string();
            error_msg = cancel_reason
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .or_else(|| Some("Cancelled by caller".to_string()));
        } else if let Some(se) = spawn_err {
            status = "failed".to_string();
            error_msg = Some(se);
        } else if exit_code != Some(0) {
            status = "failed".to_string();
            if error_msg.is_none() {
                let s = stderr_tail.trim();
                if !s.is_empty() {
                    error_msg = Some(s.to_string());
                } else if let Some(sig) = exit_signal {
                    error_msg = Some(format!("Process terminated by signal {sig}"));
                } else {
                    error_msg = Some(format!(
                        "Process exited with code {}",
                        exit_code.unwrap_or(-1)
                    ));
                }
            }
        } else if parsed.error.is_some() {
            status = "failed".to_string();
        }

        let latest = self
            .state
            .store
            .get(&record.agent_id)
            .unwrap_or_else(|| record.clone());

        self.finalize_turn_result(
            &latest,
            req,
            started,
            status,
            parsed.text,
            parsed.reasoning,
            parsed.session_id.or(latest.session_id.clone()),
            parsed.usage,
            error_msg,
            stderr_tail,
            exit_code,
            Some(parsed.events),
            false,
            Some(None),
            &tracked_session_key,
        )
        .await
    }

    fn execute_turn<'a>(
        &'a self,
        record: AgentRecord,
        req: AgentRunRequest,
        is_resume: bool,
        owned_session_key: Option<String>,
    ) -> BoxFuture<'a, AgentRecord> {
        Box::pin(async move {
            let Ok(backend) = self.state.registry.get(&record.backend) else {
                return record;
            };
            let tracked = Arc::new(Mutex::new(owned_session_key));
            if !is_resume {
                if let Some(ref sid) = record.session_id {
                    let t_cb = self.make_session_tracker(
                        &record.backend,
                        req.fork.unwrap_or(false),
                        Arc::clone(&tracked),
                    );
                    t_cb(sid);
                }
            }

            let use_live = self.should_use_live_transport(&backend, &req);
            let result = if use_live {
                self.execute_live_turn(&record, &backend, &req, is_resume, tracked)
                    .await
            } else {
                self.execute_cli_turn(&record, &backend, &req, is_resume, tracked)
                    .await
            };

            if result.status != "awaiting_input" {
                let runner_clone = self.clone();
                let aid = record.agent_id.clone();
                let res_clone = result.clone();
                tokio::spawn(async move {
                    runner_clone.drain_queued_messages(&aid, &res_clone).await;
                });
            }

            result
        })
    }

    async fn drain_queued_messages(&self, agent_id: &str, last_result: &AgentRecord) {
        let next_item_opt = {
            let Ok(mut g) = self.state.pending_queues.lock() else {
                return;
            };
            let Some(q) = g.get_mut(agent_id) else {
                return;
            };
            if q.is_empty() {
                g.remove(agent_id);
                return;
            }
            if last_result.status == "cancelled" || last_result.status == "timed_out" {
                let reason = last_result
                    .error
                    .clone()
                    .unwrap_or_else(|| format!("Agent {}", last_result.status));
                let items = g.remove(agent_id).unwrap_or_default();
                drop(g);
                self.state.store.update(
                    agent_id,
                    AgentPatch {
                        queued_messages: Some(0),
                        ..Default::default()
                    },
                );
                for it in items {
                    let _ = it.done_tx.send(Err(reason.clone()));
                }
                return;
            }
            let first = q.remove(0);
            let rem = q.len();
            if rem == 0 {
                g.remove(agent_id);
            }
            Some((first, rem))
        };

        let Some((next_item, remaining_count)) = next_item_opt else {
            return;
        };

        let Some(current) = self.state.store.get(agent_id) else {
            let _ = next_item
                .done_tx
                .send(Err(format!("Agent not found: {agent_id}")));
            return;
        };

        let q_req = next_item.req;
        let next_ctx = if q_req.context_window.is_some() {
            parse_context_window(q_req.context_window.as_ref())
                .ok()
                .flatten()
        } else {
            current.context_window
        };
        let is_fork = q_req.fork.unwrap_or(false);
        let session_key = current
            .session_id
            .as_ref()
            .map(|sid| format!("{}:{sid}", current.backend));
        if let Some(ref k) = session_key {
            if !is_fork {
                if let Ok(mut g) = self.state.active_sessions.lock() {
                    g.insert(k.clone());
                }
            }
        }

        let updated = self
            .state
            .store
            .update(
                agent_id,
                AgentPatch {
                    host_pid: Some(Some(self.state.store.host_pid())),
                    status: Some("running".to_string()),
                    started_at: Some(Some(now_iso())),
                    finished_at: Some(None),
                    duration_ms: Some(None),
                    exit_code: Some(None),
                    output_text: Some(String::new()),
                    artifact_path: Some(None),
                    reasoning_summary: Some(String::new()),
                    pending_input: Some(None),
                    error: Some(None),
                    queued_messages: Some(remaining_count),
                    model: Some(q_req.model.clone().or(current.model.clone())),
                    reasoning_effort: Some(
                        q_req
                            .reasoning_effort
                            .clone()
                            .or(current.reasoning_effort.clone()),
                    ),
                    context_window: Some(next_ctx),
                    agent_profile: Some(
                        q_req
                            .agent_profile
                            .clone()
                            .or(current.agent_profile.clone()),
                    ),
                    permission_mode: Some(normalize_permission_mode(
                        q_req
                            .permission_mode
                            .as_deref()
                            .or(Some(&current.permission_mode)),
                        &self.state.config.default_permission_mode,
                    )),
                    ..Default::default()
                },
            )
            .unwrap_or(current.clone());

        let turn_req = AgentRunRequest {
            session_id: updated.session_id.clone(),
            fork: Some(is_fork),
            cwd: Some(updated.cwd.clone()),
            context_window: next_ctx.map(|n| json!(n)),
            ..q_req.clone()
        };

        let owned = if !is_fork { session_key.clone() } else { None };
        let is_res = updated.session_id.is_some();
        let finished = self.execute_turn(updated, turn_req, is_res, owned).await;
        if let Some(ref k) = session_key {
            if !is_fork {
                if let Ok(mut g) = self.state.active_sessions.lock() {
                    g.remove(k);
                }
            }
        }
        let max_out =
            resolve_timeout_ms(q_req.max_output_chars, self.state.config.max_response_chars as u64)
                as usize;
        let mut summary = self.state.store.summarize(
            &finished,
            SummarizeOptions {
                max_output_chars: max_out,
                include_events: q_req.include_events.unwrap_or(false),
                include_turns: q_req.include_turns.unwrap_or(false),
                compact: false,
            },
        );
        if let Some(obj) = summary.as_object_mut() {
            obj.insert("delivery".into(), json!("queued"));
        }
        let _ = next_item.done_tx.send(Ok(summary));
    }

    async fn prepare_agent_record(
        &self,
        req: &AgentRunRequest,
        status: &str,
    ) -> Result<AgentRecord, String> {
        let backend_raw = req
            .backend
            .as_deref()
            .ok_or_else(|| "Missing `backend` parameter".to_string())?;
        let backend_id = self
            .state
            .registry
            .normalize_id(backend_raw)
            .ok_or_else(|| format!("Unknown backend: '{backend_raw}'"))?;
        let backend = self.state.registry.get(backend_id)?;

        let resolved_cwd = resolve_cwd(req.cwd.as_deref())?;
        let context_window = parse_context_window(req.context_window.as_ref())?;
        let perm = normalize_permission_mode(
            req.permission_mode.as_deref(),
            &self.state.config.default_permission_mode,
        );
        let mut req_check = req.clone();
        req_check.permission_mode = Some(perm.clone());
        let use_live = self.should_use_live_transport(&backend, &req_check);

        let worktree = if req.worktree.unwrap_or(false) {
            let label = req.name.as_deref().or(req.role.as_deref()).or(Some(backend_id));
            Some(create_worktree(&resolved_cwd, label).await?)
        } else {
            None
        };

        let model = req
            .model
            .clone()
            .or_else(|| self.state.config.backend_config(backend_id).default_model.clone());

        Ok(self.state.store.create_record(CreateRecordInput {
            agent_id: None,
            name: req.name.clone(),
            role: req.role.clone(),
            tags: req.tags.clone().unwrap_or_default(),
            backend: backend_id.to_string(),
            model,
            reasoning_effort: req.reasoning_effort.clone(),
            context_window,
            agent_profile: req.agent_profile.clone(),
            permission_mode: perm,
            cwd: resolved_cwd.to_string_lossy().into_owned(),
            worktree,
            session_id: req.named_session_id.clone(),
            transport: if use_live { "live" } else { "cli" }.to_string(),
            live_session_open: false,
            host_pid: Some(self.state.store.host_pid()),
            child_pid: None,
            status: status.to_string(),
            artifact_path: None,
        }))
    }

    fn make_handle(record: &AgentRecord) -> Value {
        json!({
            "agent_id": record.agent_id,
            "name": record.name,
            "role": record.role,
            "backend": record.backend,
            "model": record.model,
            "reasoning_effort": record.reasoning_effort,
            "context_window": record.context_window,
            "permission_mode": record.permission_mode,
            "transport": record.transport,
            "cwd": record.cwd,
            "worktree": record.worktree,
            "status": record.status,
            "created_at": record.created_at,
        })
    }

    pub fn format_wait_result(
        &self,
        rec: &AgentRecord,
        req: &AgentRunRequest,
        is_timeout_pending: bool,
    ) -> Value {
        let max_out = resolve_timeout_ms(
            req.max_output_chars,
            self.state.config.max_response_chars as u64,
        ) as usize;
        let mut summary = self.state.store.summarize(
            rec,
            SummarizeOptions {
                max_output_chars: max_out,
                include_events: req.include_events.unwrap_or(false),
                include_turns: req.include_turns.unwrap_or(false),
                compact: false,
            },
        );
        if rec.status == "awaiting_input" {
            if let Some(obj) = summary.as_object_mut() {
                obj.insert("awaiting_input".into(), json!(true));
                obj.insert("pending_input".into(), json!(rec.pending_input));
                obj.insert(
                    "hint".into(),
                    json!("Agent paused and requested input from the parent/user. Relay pending_input to the parent and call send_to_agent with the answer to resume the exact same turn."),
                );
            }
            return summary;
        }
        if is_timeout_pending {
            if let Some(obj) = summary.as_object_mut() {
                obj.insert("still_running".into(), json!(true));
                obj.insert(
                    "hint".into(),
                    json!("Agent is still actively running in the background with no execution timeout cap (returned early only to stay under the MCP RPC deadline). Call wait_agents with this agent_id to continue waiting until completion."),
                );
            }
        }
        summary
    }

    async fn wait_with_abort(
        &self,
        agent_id: &str,
        req: &AgentRunRequest,
        aborted: Option<&Arc<AtomicBool>>,
        abort_notify: Option<&Arc<Notify>>,
    ) -> Result<Value, String> {
        let wait_timeout_ms = resolve_timeout_ms(
            req.wait_timeout_ms,
            self.state.config.default_wait_timeout_ms,
        );
        let aborted_ref = aborted.map(|a| a.as_ref());
        let notify_ref = abort_notify.map(|n| n.as_ref());

        let current = self
            .state
            .store
            .wait_for_one(agent_id, wait_timeout_ms, aborted_ref, notify_ref)
            .await?;
        let still_active = current.status == "running" || current.status == "queued";
        Ok(self.format_wait_result(&current, req, still_active))
    }

    pub async fn run_agent(
        &self,
        req: AgentRunRequest,
        aborted: Option<Arc<AtomicBool>>,
        abort_notify: Option<Arc<Notify>>,
    ) -> Result<Value, String> {
        let record = self.prepare_agent_record(&req, "running").await?;
        let agent_id = record.agent_id.clone();

        if let (Some(ab), Some(nt)) = (&aborted, &abort_notify) {
            if ab.load(Ordering::Acquire) {
                let _ = self.cancel_agent(&agent_id, Some("Request aborted"));
            } else {
                let ab_c = Arc::clone(ab);
                let nt_c = Arc::clone(nt);
                let runner_c = self.clone();
                let aid = agent_id.clone();
                tokio::spawn(async move {
                    nt_c.notified().await;
                    if ab_c.load(Ordering::Acquire) {
                        let _ = runner_c.cancel_agent(&aid, Some("Request aborted"));
                    }
                });
            }
        }

        let runner_c = self.clone();
        let req_c = req.clone();
        tokio::spawn(async move {
            runner_c.execute_turn(record, req_c, false, None).await;
        });

        self.wait_with_abort(&agent_id, &req, aborted.as_ref(), abort_notify.as_ref())
            .await
    }

    pub async fn spawn_agent(&self, req: AgentRunRequest) -> Result<Value, String> {
        let record = self.prepare_agent_record(&req, "running").await?;
        let handle = Self::make_handle(&record);
        let runner_c = self.clone();
        tokio::spawn(async move {
            runner_c.execute_turn(record, req, false, None).await;
        });
        Ok(handle)
    }

    pub async fn spawn_batch(
        &self,
        tasks: Vec<AgentRunRequest>,
        concurrency: usize,
        on_item_done: Option<SpawnBatchDoneCb>,
    ) -> Result<Vec<Value>, String> {
        let limit = concurrency.max(1);
        for task in &tasks {
            let backend_raw = task
                .backend
                .as_deref()
                .ok_or_else(|| "Task missing `backend`".to_string())?;
            let _ = self.state.registry.get(backend_raw)?;
            let _ = resolve_cwd(task.cwd.as_deref())?;
            let _ = parse_context_window(task.context_window.as_ref())?;
        }

        let mut items: Vec<(AgentRecord, AgentRunRequest)> = Vec::with_capacity(tasks.len());
        for task in tasks {
            match self.prepare_agent_record(&task, "queued").await {
                Ok(record) => {
                    let store_c = self.state.store.clone();
                    let aid = record.agent_id.clone();
                    let q_ctrl: Arc<dyn AgentControl> = Arc::new(CliControl {
                        cancel_fn: Arc::new(move |reason: &str| {
                            if let Some(cur) = store_c.get(&aid) {
                                if cur.status == "queued" {
                                    store_c.update(
                                        &aid,
                                        AgentPatch {
                                            status: Some("cancelled".to_string()),
                                            finished_at: Some(Some(now_iso())),
                                            duration_ms: Some(Some(0)),
                                            error: Some(Some(reason.to_string())),
                                            ..Default::default()
                                        },
                                    );
                                }
                            }
                        }),
                    });
                    self.state.store.set_control(&record.agent_id, q_ctrl);
                    items.push((record, task));
                }
                Err(err) => {
                    for (prev, _) in items {
                        if let Some(wt) = prev.worktree {
                            let _ = remove_worktree(
                                Some(&PathBuf::from(&wt.repo_root)),
                                &PathBuf::from(&wt.path),
                                true,
                                Some(&wt.branch),
                            )
                            .await;
                        }
                        self.state.store.remove(&prev.agent_id);
                    }
                    return Err(err);
                }
            }
        }

        let handles: Vec<Value> = items
            .iter()
            .map(|(r, _)| {
                self.state
                    .store
                    .get(&r.agent_id)
                    .map(|cur| Self::make_handle(&cur))
                    .unwrap_or_else(|| Self::make_handle(r))
            })
            .collect();

        let all_ids: Vec<String> = items.iter().map(|(r, _)| r.agent_id.clone()).collect();
        let next_idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let shared_items = Arc::new(items);
        let worker_count = limit.min(shared_items.len());

        for _ in 0..worker_count {
            let idx_ref = Arc::clone(&next_idx);
            let items_ref = Arc::clone(&shared_items);
            let ids_ref = all_ids.clone();
            let runner_c = self.clone();
            let done_cb = on_item_done.clone();

            tokio::spawn(async move {
                loop {
                    let idx = idx_ref.fetch_add(1, Ordering::AcqRel);
                    if idx >= items_ref.len() {
                        break;
                    }
                    let (ref rec, ref task) = items_ref[idx];
                    let Some(latest) = runner_c.state.store.get(&rec.agent_id) else {
                        continue;
                    };
                    if latest.status != "queued" {
                        continue;
                    }
                    let updated = runner_c
                        .state
                        .store
                        .update(
                            &rec.agent_id,
                            AgentPatch {
                                status: Some("running".to_string()),
                                started_at: Some(Some(now_iso())),
                                ..Default::default()
                            },
                        )
                        .unwrap_or(latest);
                    let finished = runner_c
                        .execute_turn(updated, task.clone(), false, None)
                        .await;
                    if let Some(ref cb) = done_cb {
                        cb(finished, idx, ids_ref.clone());
                    }
                }
            });
        }

        Ok(handles)
    }

    async fn enqueue_follow_up(
        &self,
        source_record: &AgentRecord,
        req: AgentRunRequest,
        aborted: Option<Arc<AtomicBool>>,
        abort_notify: Option<Arc<Notify>>,
    ) -> Result<Value, String> {
        let (done_tx, done_rx) = oneshot::channel();
        let queue_len = {
            let mut g = self
                .state
                .pending_queues
                .lock()
                .map_err(|_| "Queue mutex poisoned".to_string())?;
            let q = g.entry(source_record.agent_id.clone()).or_default();
            q.push(QueuedFollowUp {
                req: req.clone(),
                done_tx,
            });
            q.len()
        };

        self.state.store.update(
            &source_record.agent_id,
            AgentPatch {
                queued_messages: Some(queue_len),
                ..Default::default()
            },
        );

        if req.wait == Some(false) {
            return Ok(json!({
                "agent_id": source_record.agent_id,
                "name": source_record.name,
                "backend": source_record.backend,
                "model": source_record.model,
                "session_id": source_record.session_id,
                "status": source_record.status,
                "delivery": "queued",
                "queued_position": queue_len,
                "queued_messages": queue_len,
            }));
        }

        let wait_timeout_ms = resolve_timeout_ms(
            req.wait_timeout_ms,
            self.state.config.default_wait_timeout_ms,
        );
        let timeout_fut = async {
            if wait_timeout_ms > 0 {
                tokio::time::sleep(Duration::from_millis(wait_timeout_ms)).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let abort_fut = async {
            if let Some(ref nt) = abort_notify {
                nt.notified().await;
            } else {
                std::future::pending::<()>().await;
            }
        };

        tokio::pin!(done_rx);
        tokio::select! {
            biased;
            _ = abort_fut, if aborted.as_ref().is_some_and(|a| a.load(Ordering::Acquire)) || abort_notify.is_some() => {
                if aborted.as_ref().is_some_and(|a| a.load(Ordering::Acquire)) {
                    let _ = self.cancel_agent(&source_record.agent_id, Some("Request aborted"));
                    return Err("Request aborted while queued".to_string());
                }
                match done_rx.await {
                    Ok(Ok(val)) => Ok(val),
                    Ok(Err(e)) => Err(e),
                    Err(_) => Err("Queued follow-up cancelled".to_string()),
                }
            }
            _ = timeout_fut, if wait_timeout_ms > 0 => {
                let cur = self
                    .state
                    .store
                    .get(&source_record.agent_id)
                    .unwrap_or_else(|| source_record.clone());
                let mut v = self.format_wait_result(&cur, &req, true);
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("delivery".into(), json!("queued"));
                }
                Ok(v)
            }
            res = &mut done_rx => {
                match res {
                    Ok(Ok(val)) => Ok(val),
                    Ok(Err(e)) => Err(e),
                    Err(_) => Err("Queued follow-up channel dropped".to_string()),
                }
            }
        }
    }

    pub async fn send_to_agent(
        &self,
        mut req: AgentRunRequest,
        aborted: Option<Arc<AtomicBool>>,
        abort_notify: Option<Arc<Notify>>,
    ) -> Result<Value, String> {
        let mut source_record: Option<AgentRecord> = if let Some(ref aid) = req.agent_id {
            Some(
                self.state
                    .store
                    .get(aid)
                    .ok_or_else(|| format!("Agent not found: {aid}"))?,
            )
        } else {
            None
        };

        // Case 1: Answer paused live session awaiting user input
        if let Some(ref src) = source_record {
            if src.status == "awaiting_input" {
                let ctrl = self
                    .state
                    .active_cancellers
                    .lock()
                    .ok()
                    .and_then(|g| g.get(&src.agent_id).cloned())
                    .or_else(|| self.state.store.get_control(&src.agent_id))
                    .ok_or_else(|| {
                        format!(
                            "Agent {} is awaiting input without an active control handler.",
                            src.agent_id
                        )
                    })?;
                if !ctrl.has_answer_input() {
                    return Err(format!(
                        "Agent {} is awaiting input without an answer handler.",
                        src.agent_id
                    ));
                }
                ctrl.answer_input(req.prompt.clone(), req.answers.clone())
                    .await?;
                if req.wait == Some(false) {
                    let cur = self.state.store.get(&src.agent_id).unwrap_or_else(|| src.clone());
                    return Ok(json!({
                        "agent_id": src.agent_id,
                        "name": src.name,
                        "backend": src.backend,
                        "session_id": cur.session_id,
                        "status": "running",
                        "answered": true,
                    }));
                }
                return self
                    .wait_with_abort(&src.agent_id, &req, aborted.as_ref(), abort_notify.as_ref())
                    .await;
            }
        }

        // Guard across interrupt transition so external waiters stay waiting
        let mut restarting_guard: Option<RestartingGuard> = None;

        // Case 2: Deliver to active (running / queued) agent via steer, queue, or interrupt
        if let Some(ref src) = source_record.clone() {
            if src.status == "running" || src.status == "queued" {
                let delivery = req
                    .delivery
                    .as_deref()
                    .unwrap_or("auto")
                    .trim()
                    .to_ascii_lowercase();
                let ctrl_opt = self
                    .state
                    .active_cancellers
                    .lock()
                    .ok()
                    .and_then(|g| g.get(&src.agent_id).cloned())
                    .or_else(|| self.state.store.get_control(&src.agent_id));

                if delivery == "interrupt" {
                    restarting_guard = Some(RestartingGuard::new(
                        self.state.store.clone(),
                        &src.agent_id,
                    ));
                    let _ = self
                        .interrupt_agent(&src.agent_id, Some("Interrupted for new message"))
                        .await?;
                    let _ = self
                        .state
                        .store
                        .wait_for_one_internal(&src.agent_id, 10_000, None, None)
                        .await;
                    let mut refreshed = self.state.store.get(&src.agent_id);
                    if let Some(ref cur) = refreshed {
                        if is_active_process_status(&cur.status) {
                            let _ = self.cancel_agent(
                                &src.agent_id,
                                Some("Force-cancelled after interrupt timeout"),
                            );
                            let _ = self
                                .state
                                .store
                                .wait_for_one_internal(&src.agent_id, 5000, None, None)
                                .await;
                            refreshed = self.state.store.get(&src.agent_id);
                        }
                    }
                    if let Some(ref cur) = refreshed {
                        if is_active_process_status(&cur.status) {
                            return Err(format!(
                                "Agent {} did not stop after interrupt/cancel",
                                src.agent_id
                            ));
                        }
                    }
                    source_record = refreshed;
                    // Fall through to Case 4 and start replacement turn on same warm session
                } else if (delivery == "auto" || delivery == "steer")
                    && src.status == "running"
                    && ctrl_opt.as_ref().is_some_and(|c| c.has_steer())
                {
                    let ctrl = ctrl_opt.unwrap();
                    match ctrl.steer(req.prompt.clone()).await {
                        Ok(method_used) => {
                            let cur_opt = self.state.store.get(&src.agent_id);
                            if let Some(ref cur) = cur_opt {
                                let mut next_events = cur.events.clone();
                                push_bounded_event(
                                    &mut next_events,
                                    AgentEvent {
                                        event_type: "steer".to_string(),
                                        summary: truncate_text(&req.prompt, 180),
                                        timestamp: now_iso(),
                                    },
                                    self.state.config.max_event_buffer,
                                );
                                self.state.store.update(
                                    &src.agent_id,
                                    AgentPatch {
                                        events: Some(next_events),
                                        ..Default::default()
                                    },
                                );
                            }
                            if req.wait == Some(false) {
                                return Ok(json!({
                                    "agent_id": src.agent_id,
                                    "name": src.name,
                                    "backend": src.backend,
                                    "session_id": cur_opt.as_ref().and_then(|c| c.session_id.clone()).or_else(|| src.session_id.clone()),
                                    "status": "running",
                                    "delivery": "steered",
                                    "steered": true,
                                    "method": method_used,
                                }));
                            }
                            let mut waited = self
                                .wait_with_abort(
                                    &src.agent_id,
                                    &req,
                                    aborted.as_ref(),
                                    abort_notify.as_ref(),
                                )
                                .await?;
                            if let Some(obj) = waited.as_object_mut() {
                                obj.insert("delivery".into(), json!("steered"));
                                obj.insert("steered".into(), json!(true));
                            }
                            return Ok(waited);
                        }
                        Err(_) => {
                            let latest = self.state.store.get(&src.agent_id);
                            if let Some(ref lrec) = latest {
                                if lrec.status != "running" && lrec.status != "queued" {
                                    source_record = latest;
                                    // Turn finished right before steer landed -> continue idle
                                } else {
                                    return self
                                        .enqueue_follow_up(lrec, req, aborted, abort_notify)
                                        .await;
                                }
                            } else {
                                return self
                                    .enqueue_follow_up(src, req, aborted, abort_notify)
                                    .await;
                            }
                        }
                    }
                } else {
                    return self
                        .enqueue_follow_up(src, req, aborted, abort_notify)
                        .await;
                }
            }
        }

        let backend_raw = req
            .backend
            .as_deref()
            .or_else(|| source_record.as_ref().map(|r| r.backend.as_str()))
            .ok_or_else(|| "Either agent_id or backend + session_id must be provided.".to_string())?;
        let backend_id = self
            .state
            .registry
            .normalize_id(backend_raw)
            .ok_or_else(|| format!("Unknown backend: '{backend_raw}'"))?;
        let session_id = req
            .session_id
            .clone()
            .or_else(|| source_record.as_ref().and_then(|r| r.session_id.clone()))
            .ok_or_else(|| {
                format!(
                    "No session_id recorded for agent {} on backend {backend_id}. Cannot resume.",
                    req.agent_id.as_deref().unwrap_or("(unknown)")
                )
            })?;

        let resolved_cwd = if req.cwd.is_some() {
            resolve_cwd(req.cwd.as_deref())?
        } else if let Some(ref src) = source_record {
            PathBuf::from(&src.cwd)
        } else {
            resolve_cwd(None)?
        };
        let cwd_str = resolved_cwd.to_string_lossy().into_owned();

        let next_ctx = if req.context_window.is_some() {
            parse_context_window(req.context_window.as_ref())?
        } else {
            source_record.as_ref().and_then(|r| r.context_window)
        };
        let is_fork = req.fork.unwrap_or(false);
        let session_key = format!("{backend_id}:{session_id}");

        if !is_fork {
            let mut active = self
                .state
                .active_sessions
                .lock()
                .map_err(|_| "Active session lock poisoned".to_string())?;
            if active.contains(&session_key) {
                return Err(format!(
                    "Session {session_key} already has an active turn in progress. Wait for completion or use fork: true."
                ));
            }
            active.insert(session_key.clone());
        }

        let next_perm = normalize_permission_mode(
            req.permission_mode
                .as_deref()
                .or_else(|| source_record.as_ref().map(|r| r.permission_mode.as_str())),
            &self.state.config.default_permission_mode,
        );
        let next_backend = match self.state.registry.get(backend_id) {
            Ok(b) => b,
            Err(e) => {
                if !is_fork {
                    if let Ok(mut g) = self.state.active_sessions.lock() {
                        g.remove(&session_key);
                    }
                }
                return Err(e);
            }
        };

        let mut req_check = req.clone();
        req_check.permission_mode = Some(next_perm.clone());
        req_check.fork = Some(is_fork);
        let next_use_live = self.should_use_live_transport(&next_backend, &req_check);

        let target_record = if is_fork || source_record.is_none() {
            let worktree = if req.worktree.unwrap_or(false) {
                let label = req
                    .name
                    .as_deref()
                    .or_else(|| source_record.as_ref().map(|s| s.name.as_str()))
                    .or(Some(backend_id));
                match create_worktree(&resolved_cwd, label).await {
                    Ok(w) => Some(w),
                    Err(e) => {
                        if !is_fork {
                            if let Ok(mut g) = self.state.active_sessions.lock() {
                                g.remove(&session_key);
                            }
                        }
                        return Err(e);
                    }
                }
            } else if !is_fork {
                source_record.as_ref().and_then(|s| s.worktree.clone())
            } else {
                None
            };

            let fork_name = req.name.clone().or_else(|| {
                source_record
                    .as_ref()
                    .map(|s| format!("{}-fork", s.name))
            });

            self.state.store.create_record(CreateRecordInput {
                agent_id: None,
                name: fork_name,
                role: req
                    .role
                    .clone()
                    .or_else(|| source_record.as_ref().and_then(|s| s.role.clone())),
                tags: req
                    .tags
                    .clone()
                    .or_else(|| source_record.as_ref().map(|s| s.tags.clone()))
                    .unwrap_or_default(),
                backend: backend_id.to_string(),
                model: req
                    .model
                    .clone()
                    .or_else(|| source_record.as_ref().and_then(|s| s.model.clone())),
                reasoning_effort: req.reasoning_effort.clone().or_else(|| {
                    source_record
                        .as_ref()
                        .and_then(|s| s.reasoning_effort.clone())
                }),
                context_window: next_ctx,
                agent_profile: req
                    .agent_profile
                    .clone()
                    .or_else(|| source_record.as_ref().and_then(|s| s.agent_profile.clone())),
                permission_mode: next_perm,
                cwd: cwd_str.clone(),
                worktree,
                session_id: if is_fork { None } else { Some(session_id.clone()) },
                transport: if next_use_live { "live" } else { "cli" }.to_string(),
                live_session_open: false,
                host_pid: Some(self.state.store.host_pid()),
                child_pid: None,
                status: "running".to_string(),
                artifact_path: None,
            })
        } else {
            let src = source_record.unwrap();
            let updated = self
                .state
                .store
                .update(
                    &src.agent_id,
                    AgentPatch {
                        host_pid: Some(Some(self.state.store.host_pid())),
                        status: Some("running".to_string()),
                        started_at: Some(Some(now_iso())),
                        finished_at: Some(None),
                        duration_ms: Some(None),
                        exit_code: Some(None),
                        output_text: Some(String::new()),
                        artifact_path: Some(None),
                        reasoning_summary: Some(String::new()),
                        pending_input: Some(None),
                        error: Some(None),
                        transport: Some(if next_use_live { "live" } else { "cli" }.to_string()),
                        model: Some(req.model.clone().or(src.model.clone())),
                        reasoning_effort: Some(
                            req.reasoning_effort
                                .clone()
                                .or(src.reasoning_effort.clone()),
                        ),
                        context_window: Some(next_ctx),
                        agent_profile: Some(
                            req.agent_profile.clone().or(src.agent_profile.clone()),
                        ),
                        permission_mode: Some(next_perm),
                        ..Default::default()
                    },
                )
                .unwrap_or(src);
            if let Some(ref mut rg) = restarting_guard {
                rg.disarm();
            }
            updated
        };

        req.session_id = Some(session_id.clone());
        req.fork = Some(is_fork);
        req.cwd = Some(cwd_str);
        req.context_window = next_ctx.map(|n| json!(n));

        let runner_c = self.clone();
        let target_id = target_record.agent_id.clone();
        let target_transport = target_record.transport.clone();
        let target_model = target_record.model.clone();
        let target_backend = target_record.backend.clone();
        let owned = if is_fork { None } else { Some(session_key.clone()) };
        let sk_cleanup = session_key.clone();
        let req_exec = req.clone();

        tokio::spawn(async move {
            let _ = runner_c
                .execute_turn(target_record, req_exec, true, owned)
                .await;
            if !is_fork {
                if let Ok(mut g) = runner_c.state.active_sessions.lock() {
                    g.remove(&sk_cleanup);
                }
            }
        });

        if req.wait == Some(false) {
            return Ok(json!({
                "agent_id": target_id,
                "name": self.state.store.get(&target_id).map(|r| r.name).unwrap_or_else(|| target_id.clone()),
                "backend": target_backend,
                "model": target_model,
                "context_window": next_ctx,
                "transport": target_transport,
                "session_id": session_id,
                "forked": is_fork,
                "status": "running",
            }));
        }

        self.wait_with_abort(&target_id, &req, aborted.as_ref(), abort_notify.as_ref())
            .await
    }

    pub fn cancel_agent(&self, agent_id: &str, reason: Option<&str>) -> Value {
        let Some(rec) = self.state.store.get(agent_id) else {
            return json!({
                "agent_id": agent_id,
                "cancelled": false,
                "error": format!("Agent not found: {agent_id}"),
            });
        };
        let why = reason.unwrap_or("Cancelled by user");
        self.reject_pending_queue(agent_id, why);

        let ctrl_opt = self
            .state
            .active_cancellers
            .lock()
            .ok()
            .and_then(|g| g.get(agent_id).cloned())
            .or_else(|| self.state.store.get_control(agent_id));
        if ctrl_opt.is_none() || !is_active_process_status(&rec.status) {
            return json!({
                "agent_id": agent_id,
                "cancelled": false,
                "status": rec.status,
                "note": "Agent is not currently active",
            });
        }
        let was_queued = rec.status == "queued";
        ctrl_opt.unwrap().cancel(why);
        json!({
            "agent_id": agent_id,
            "cancelled": true,
            "status": if was_queued { "cancelled" } else { "cancelling" },
        })
    }

    pub async fn interrupt_agent(&self, agent_id: &str, reason: Option<&str>) -> Result<Value, String> {
        let rec = self
            .state
            .store
            .get(agent_id)
            .ok_or_else(|| format!("Agent not found: {agent_id}"))?;
        let why = reason.unwrap_or("Interrupted by caller");
        self.reject_pending_queue(agent_id, why);

        if !is_active_process_status(&rec.status) {
            return Ok(json!({
                "agent_id": agent_id,
                "interrupted": false,
                "status": rec.status,
                "note": "Agent is not currently active",
            }));
        }

        let ctrl_opt = self
            .state
            .active_cancellers
            .lock()
            .ok()
            .and_then(|g| g.get(agent_id).cloned())
            .or_else(|| self.state.store.get_control(agent_id));

        if let Some(ctrl) = ctrl_opt {
            if ctrl.has_interrupt() {
                ctrl.interrupt(why.to_string()).await?;
                return Ok(json!({
                    "agent_id": agent_id,
                    "interrupted": true,
                    "status": "interrupting",
                    "transport": rec.transport,
                }));
            }
        }

        let res = self.cancel_agent(agent_id, Some(why));
        Ok(json!({
            "agent_id": agent_id,
            "interrupted": res.get("cancelled").and_then(|v| v.as_bool()).unwrap_or(false),
            "status": res.get("status").cloned().unwrap_or(json!(rec.status)),
            "transport": rec.transport,
        }))
    }

    pub async fn close_session(&self, agent_id: &str, reason: Option<&str>) -> Result<Value, String> {
        let rec = self
            .state
            .store
            .get(agent_id)
            .ok_or_else(|| format!("Agent not found: {agent_id}"))?;
        if is_active_process_status(&rec.status) {
            return Err(format!(
                "Cannot close session while agent {agent_id} is {}; interrupt or cancel it first.",
                rec.status
            ));
        }
        let closed = self
            .state
            .daemon_pool
            .close_agent_session(agent_id, reason.unwrap_or("Session closed by caller"))
            .await;
        self.state.store.update(
            agent_id,
            AgentPatch {
                live_session_open: Some(false),
                child_pid: Some(None),
                ..Default::default()
            },
        );
        self.state.store.save_now();
        Ok(json!({
            "agent_id": agent_id,
            "closed": closed,
            "session_id": rec.session_id,
        }))
    }

    pub async fn close_pooled_sessions(&self, agent_ids: &[String], reason: &str) -> usize {
        self.state
            .daemon_pool
            .close_agent_sessions(agent_ids, reason)
            .await
    }

    pub fn cancel_all(&self, reason: Option<&str>) -> Value {
        let host_pid = self.state.store.host_pid();
        let mut targets = Vec::new();
        for status in ["running", "queued", "awaiting_input"] {
            for r in self.state.store.list(Some(status), None, None, 0) {
                if r.host_pid == Some(host_pid) {
                    targets.push(r);
                }
            }
        }
        let why = reason.unwrap_or("Cancelled all active agents");
        let mut cancelled_ids = Vec::new();
        for rec in targets {
            let res = self.cancel_agent(&rec.agent_id, Some(why));
            if res
                .get("cancelled")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                cancelled_ids.push(rec.agent_id);
            }
        }
        json!({
            "cancelled_count": cancelled_ids.len(),
            "agent_ids": cancelled_ids,
        })
    }

    pub async fn cleanup_worktree_for_agent(
        &self,
        agent_id: &str,
        delete_branch: bool,
    ) -> Result<Value, String> {
        let rec = self
            .state
            .store
            .get(agent_id)
            .ok_or_else(|| format!("Agent not found: {agent_id}"))?;
        if is_active_process_status(&rec.status) {
            return Err(format!(
                "Cannot clean up worktree while agent {agent_id} is {}.",
                rec.status
            ));
        }
        let Some(wt) = rec.worktree else {
            return Ok(json!({
                "agent_id": agent_id,
                "cleaned": false,
                "note": "Agent does not have a worktree",
            }));
        };
        let res = remove_worktree(
            Some(&PathBuf::from(&wt.repo_root)),
            &PathBuf::from(&wt.path),
            delete_branch,
            Some(&wt.branch),
        )
        .await;
        self.state.store.update(
            agent_id,
            AgentPatch {
                worktree: Some(None),
                ..Default::default()
            },
        );
        self.state.store.save_now();
        Ok(json!({
            "agent_id": agent_id,
            "cleaned": res.removed_worktree,
            "removedWorktree": res.removed_worktree,
            "deletedBranch": res.deleted_branch,
            "errors": res.errors,
        }))
    }
}
