use crate::adapters;
use crate::backend::{
    format_herdr_addr, herdr_scope, parse_scope, sleep_interruptible, HerdrSessionInfo,
    RunOptions, TermRecord, KIND_HC, KIND_HERDR, SCOPE_HERDR_APP,
};
use crate::config::{self, Config, Profile};
use crate::hub::{
    main_id, project_root, slug, to_agent_record, trim_cap, unique_main_id, Hub, HubError,
    LoadQErr, QuestionRecord, WakeSignal, LABEL_CHARTER, LABEL_DOING, LABEL_HERDR_AGENT,
    LABEL_HERDR_SPACE, LABEL_HERDR_TAB, LABEL_ID, LABEL_KIND, LABEL_MANAGED, LABEL_PROJECT,
    LABEL_TIER,
};
use crate::ipc::{AgentRecord, FromInfo, StartMainResult};
use crate::messages::{
    format_mcp_ask, format_mcp_message, mcp_message_marker, normalize_caller_label,
};
use crate::paths;
use crate::subagents::{
    build_managed_agent_env, hc_name, is_folder_owned_by_parent, main_identity,
};
use crate::transcript;
use crate::util::{atomic_write_private, new_uuid_v4, now_unix_f64, random_hex};
use miniserde::json::{self, Array, Object, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

// --- Command-layer output types ---

#[derive(Clone, Default)]
pub struct McpAgent {
    pub id: String,
    pub backend: String,
    pub session: String,
    pub tier: String,
    pub parent: String,
    pub cli: String,
    pub profile: String,
    pub project: String,
    pub status: String,
    pub charter: String,
    pub doing: String,
    pub turn: i64,
    pub address: String,
}

impl McpAgent {
    #[inline(never)]
    pub fn to_json_value(&self) -> Value {
        use crate::ipc::*;
        let mut o = Object::new();
        put_str(&mut o, "id", &self.id);
        put_nonempty(&mut o, "backend", &self.backend);
        put_str(&mut o, "session", &self.session);
        put_str(&mut o, "tier", &self.tier);
        put_nonempty(&mut o, "parent", &self.parent);
        put_str(&mut o, "cli", &self.cli);
        put_nonempty(&mut o, "profile", &self.profile);
        put_str(&mut o, "project", &self.project);
        put_str(&mut o, "status", &self.status);
        put_nonempty(&mut o, "charter", &self.charter);
        put_nonempty(&mut o, "doing", &self.doing);
        put_i64(&mut o, "turn", self.turn);
        put_str(&mut o, "address", &self.address);
        Value::Object(o)
    }
}

#[derive(Clone, Default)]
pub struct McpSession {
    pub name: String,
    pub app: String,
    pub running: bool,
    pub default: bool,
    pub agents: i64,
}

impl McpSession {
    #[inline(never)]
    pub fn to_json_value(&self) -> Value {
        use crate::ipc::*;
        let mut o = Object::new();
        put_str(&mut o, "name", &self.name);
        put_str(&mut o, "app", &self.app);
        put_bool(&mut o, "running", self.running);
        if self.default {
            put_bool(&mut o, "default", true);
        }
        put_i64(&mut o, "agents", self.agents);
        Value::Object(o)
    }
}

#[derive(Clone, Default)]
pub struct McpAgentList {
    pub sessions: Vec<McpSession>,
    pub agents: Vec<McpAgent>,
}

impl McpAgentList {
    pub fn to_json_value(&self) -> Value {
        let mut s_arr = Array::new();
        for s in &self.sessions {
            s_arr.push(s.to_json_value());
        }
        let mut a_arr = Array::new();
        for a in &self.agents {
            a_arr.push(a.to_json_value());
        }
        let mut o = Object::new();
        o.insert("sessions".into(), Value::Array(s_arr));
        o.insert("agents".into(), Value::Array(a_arr));
        Value::Object(o)
    }
}

#[derive(Clone, Default)]
pub struct McpPeekResult {
    pub agent: String,
    pub address: String,
    pub cli: String,
    pub tier: String,
    pub status: String,
    pub blocked: bool,
    pub turn: i64,
    pub screen: String,
}

impl McpPeekResult {
    pub fn to_json_value(&self) -> Value {
        use crate::ipc::*;
        let mut o = Object::new();
        put_str(&mut o, "agent", &self.agent);
        put_str(&mut o, "address", &self.address);
        put_str(&mut o, "cli", &self.cli);
        put_str(&mut o, "tier", &self.tier);
        put_str(&mut o, "status", &self.status);
        put_bool(&mut o, "blocked", self.blocked);
        put_i64(&mut o, "turn", self.turn);
        put_str(&mut o, "screen", &self.screen);
        Value::Object(o)
    }
}

#[derive(Clone, Default)]
pub struct McpMessageResult {
    pub id: String,
    pub agent: String,
    pub address: String,
}

impl McpMessageResult {
    pub fn to_json_value(&self) -> Value {
        use crate::ipc::*;
        let mut o = Object::new();
        put_str(&mut o, "id", &self.id);
        put_str(&mut o, "agent", &self.agent);
        put_str(&mut o, "address", &self.address);
        Value::Object(o)
    }
}

#[derive(Clone, Default)]
pub struct McpAskResult {
    pub id: String,
    pub agent: String,
    pub address: String,
}

impl McpAskResult {
    pub fn to_json_value(&self) -> Value {
        use crate::ipc::*;
        let mut o = Object::new();
        put_str(&mut o, "id", &self.id);
        put_str(&mut o, "agent", &self.agent);
        put_str(&mut o, "address", &self.address);
        Value::Object(o)
    }
}

#[derive(Clone, Default)]
pub struct McpInterruptResult {
    pub agent: String,
    pub address: String,
    pub interrupted: bool,
}

impl McpInterruptResult {
    pub fn to_json_value(&self) -> Value {
        use crate::ipc::*;
        let mut o = Object::new();
        put_str(&mut o, "agent", &self.agent);
        put_str(&mut o, "address", &self.address);
        put_bool(&mut o, "interrupted", self.interrupted);
        Value::Object(o)
    }
}

#[derive(Clone, Default)]
pub struct McpAnswerResult {
    pub agent: String,
    pub address: String,
    pub status: String,
    pub blocked: bool,
    pub screen: String,
}

impl McpAnswerResult {
    pub fn to_json_value(&self) -> Value {
        use crate::ipc::*;
        let mut o = Object::new();
        put_str(&mut o, "agent", &self.agent);
        put_str(&mut o, "address", &self.address);
        put_str(&mut o, "status", &self.status);
        put_bool(&mut o, "blocked", self.blocked);
        put_str(&mut o, "screen", &self.screen);
        Value::Object(o)
    }
}

#[derive(Clone, Default)]
pub struct McpCloseResult {
    pub agent: String,
    pub address: String,
    pub closed: bool,
}

impl McpCloseResult {
    pub fn to_json_value(&self) -> Value {
        use crate::ipc::*;
        let mut o = Object::new();
        put_str(&mut o, "agent", &self.agent);
        put_str(&mut o, "address", &self.address);
        put_bool(&mut o, "closed", self.closed);
        Value::Object(o)
    }
}

#[derive(Clone, Default)]
pub struct McpGetResultOut {
    pub id: String,
    pub kind: String,
    pub agent: String,
    pub address: String,
    pub status: String,
    pub agent_state: String,
    pub result: String,
    pub reply: String,
    pub screen: String,
    pub note: String,
    pub took: String,
}

impl McpGetResultOut {
    #[inline(never)]
    pub fn to_json_value(&self) -> Value {
        use crate::ipc::*;
        let mut o = Object::new();
        put_str(&mut o, "id", &self.id);
        put_str(&mut o, "kind", &self.kind);
        put_str(&mut o, "agent", &self.agent);
        put_nonempty(&mut o, "address", &self.address);
        put_str(&mut o, "status", &self.status);
        put_nonempty(&mut o, "agent_state", &self.agent_state);
        put_nonempty(&mut o, "result", &self.result);
        put_nonempty(&mut o, "reply", &self.reply);
        put_nonempty(&mut o, "screen", &self.screen);
        put_nonempty(&mut o, "note", &self.note);
        put_nonempty(&mut o, "took", &self.took);
        Value::Object(o)
    }
}

#[derive(Clone, Default)]
pub struct StartMainOptions {
    pub cli: String,
    pub profile: String,
    pub backend: String,
    pub session: String,
    pub dir: String,
    pub prompt: String,
    pub name: String,
    pub from_mcp: bool,
    pub caller_label: String,
}

/// Persisted at `<runtime>/ops/<id>.json` for MCP message (`m-…`) and start (`s-…`) operations.
#[derive(Clone, Default)]
pub struct OpRecord {
    pub id: String,
    pub kind: String,
    pub agent_id: String,
    pub agent_addr: String,
    pub cli: String,
    pub has_prompt: Option<bool>,
    pub status: String,
    pub created_at: f64,
    pub delivered_at: Option<f64>,
    pub started_at: Option<f64>,
    pub ended_at: Option<f64>,
    pub base_turn: i64,
    pub started_from_error: Option<bool>,
    pub stop_requested: Option<f64>,
    pub session_id: Option<String>,
    pub marker: Option<String>,
    pub launched_at: Option<f64>,
    pub transcript_path: Option<String>,
    pub mark_offset: Option<i64>,
    pub mark_text: Option<String>,
    pub result: Option<String>,
    pub screen: Option<String>,
    pub note: Option<String>,
}

impl OpRecord {
    fn to_value(&self) -> Value {
        use crate::ipc::*;
        let mut o = Object::new();
        put_str(&mut o, "id", &self.id);
        put_str(&mut o, "kind", &self.kind);
        put_str(&mut o, "agent_id", &self.agent_id);
        put_str(&mut o, "agent_addr", &self.agent_addr);
        put_str(&mut o, "cli", &self.cli);
        put_opt_bool(&mut o, "has_prompt", self.has_prompt);
        put_str(&mut o, "status", &self.status);
        put_f64(&mut o, "created_at", self.created_at);
        put_opt_f64(&mut o, "delivered_at", self.delivered_at);
        put_opt_f64(&mut o, "started_at", self.started_at);
        put_opt_f64(&mut o, "ended_at", self.ended_at);
        put_i64(&mut o, "base_turn", self.base_turn);
        put_opt_bool(&mut o, "started_from_error", self.started_from_error);
        put_opt_f64(&mut o, "stop_requested", self.stop_requested);
        put_opt_str(&mut o, "session_id", &self.session_id);
        put_opt_str(&mut o, "marker", &self.marker);
        put_opt_f64(&mut o, "launched_at", self.launched_at);
        put_opt_str(&mut o, "transcript_path", &self.transcript_path);
        put_opt_i64(&mut o, "mark_offset", self.mark_offset);
        put_opt_str(&mut o, "mark_text", &self.mark_text);
        put_opt_str(&mut o, "result", &self.result);
        put_opt_str(&mut o, "screen", &self.screen);
        put_opt_str(&mut o, "note", &self.note);
        Value::Object(o)
    }

    fn from_json(raw: &str) -> Option<Self> {
        use crate::ipc::*;
        let Value::Object(o) = json::from_str::<Value>(raw).ok()? else {
            return None;
        };
        Some(Self {
            id: get_str(&o, "id"),
            kind: get_str(&o, "kind"),
            agent_id: get_str(&o, "agent_id"),
            agent_addr: get_str(&o, "agent_addr"),
            cli: get_str(&o, "cli"),
            has_prompt: get_opt_bool(&o, "has_prompt"),
            status: get_str(&o, "status"),
            created_at: get_f64(&o, "created_at"),
            delivered_at: get_opt_f64(&o, "delivered_at"),
            started_at: get_opt_f64(&o, "started_at"),
            ended_at: get_opt_f64(&o, "ended_at"),
            base_turn: get_i64(&o, "base_turn"),
            started_from_error: get_opt_bool(&o, "started_from_error"),
            stop_requested: get_opt_f64(&o, "stop_requested"),
            session_id: get_opt_str(&o, "session_id"),
            marker: get_opt_str(&o, "marker"),
            launched_at: get_opt_f64(&o, "launched_at"),
            transcript_path: get_opt_str(&o, "transcript_path"),
            mark_offset: get_opt_i64(&o, "mark_offset"),
            mark_text: get_opt_str(&o, "mark_text"),
            result: get_opt_str(&o, "result"),
            screen: get_opt_str(&o, "screen"),
            note: get_opt_str(&o, "note"),
        })
    }
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.status.as_str(),
            "ready" | "done" | "interrupted" | "error" | "exited"
        )
    }

    pub fn took(&self) -> String {
        let mut start = self.started_at.unwrap_or(0.0);
        if start == 0.0 {
            start = self.delivered_at.unwrap_or(0.0);
        }
        if start == 0.0 {
            start = self.created_at;
        }
        if start == 0.0 {
            return "0s".to_string();
        }
        let end = self
            .ended_at
            .filter(|&e| e != 0.0)
            .unwrap_or_else(now_unix_f64);
        let sec = ((end - start) as i64).max(0);
        if sec < 60 {
            format!("{sec}s")
        } else {
            format!("{}m{:02}s", sec / 60, sec % 60)
        }
    }

    fn has_prompt_val(&self) -> bool {
        self.has_prompt.unwrap_or(false)
    }

    fn started_from_error_val(&self) -> bool {
        self.started_from_error.unwrap_or(false)
    }

    fn stop_requested_val(&self) -> f64 {
        self.stop_requested.unwrap_or(0.0)
    }

    fn transcript_path_str(&self) -> &str {
        self.transcript_path.as_deref().unwrap_or("")
    }

    fn session_id_str(&self) -> &str {
        self.session_id.as_deref().unwrap_or("")
    }

    fn marker_str(&self) -> &str {
        self.marker.as_deref().unwrap_or("")
    }

    fn mark_offset_val(&self) -> i64 {
        self.mark_offset.unwrap_or(0)
    }

    fn mark_text_str(&self) -> &str {
        self.mark_text.as_deref().unwrap_or("")
    }
}

pub struct ActiveOp {
    pub id: String,
    pub agent_id: String,
    pub addr: String,
    pub wake: Arc<WakeSignal>,
}

struct ActiveOpGuard {
    hub: Arc<Hub>,
    ao: Arc<ActiveOp>,
}

impl Drop for ActiveOpGuard {
    fn drop(&mut self) {
        self.hub.clear_active_op(&self.ao);
    }
}

struct StartMainParams {
    profile: Profile,
    identity: String,
    trusted: bool,
    wanted_mode: String,
    log_path: String,
    prompt: String,
    from_mcp: bool,
    caller_label: String,
}

fn opt_non_empty(s: String) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

impl Hub {
    pub fn wake_ops_by_addr(&self, addr: &str) {
        let ops = self.active_ops.lock().unwrap();
        for ao in ops.values() {
            if ao.addr == addr {
                ao.wake.notify();
            }
        }
    }

    pub fn wake_all_ops(&self) {
        let ops = self.active_ops.lock().unwrap();
        for ao in ops.values() {
            ao.wake.notify();
        }
    }

    fn clear_active_op(&self, ao: &Arc<ActiveOp>) {
        let mut ops = self.active_ops.lock().unwrap();
        if ops.get(&ao.id).is_some_and(|cur| Arc::ptr_eq(cur, ao)) {
            ops.remove(&ao.id);
        }
    }

    // --- Shared Main-Agent Starter (`huddle <cli>` and MCP `start_agent`) ---

    pub fn start_main(
        self: &Arc<Self>,
        from: &FromInfo,
        opts: StartMainOptions,
    ) -> Result<StartMainResult, HubError> {
        self.sync_and_adopt().map_err(HubError::Internal)?;
        let (target_backend, target_session) = self.resolve_start_session(from, &opts)?;
        if target_backend == KIND_HERDR {
            self.ensure_herdr_session(&target_session);
        }

        let caller = if !opts.from_mcp {
            let c = self.resolve_caller(from);
            if c.as_ref().is_some_and(|a| a.tier == "sub") {
                return Err(HubError::refused("subagents cannot start main agents"));
            }
            c
        } else {
            None
        };

        let cfg = config::load().map_err(HubError::Internal)?;
        let profile = resolve_main_start_profile(&cfg, &opts.cli, &opts.profile)?;
        let cli_bin = config::find_cli(&profile.kind).ok_or_else(|| {
            HubError::refused(format!("{} is not installed on this machine", profile.kind))
        })?;

        let base_cwd = from.cwd.as_deref().unwrap_or("");
        let cwd = resolve_start_dir(&opts.dir, base_cwd)?;
        let project = project_root(&cwd);

        let trusted = if opts.from_mcp {
            true
        } else if let Some(ref c) = caller {
            is_folder_owned_by_parent(&cwd, &c.cwd, &c.project)
        } else {
            true
        };

        let (agent_id, mut hc_nm, chosen_default) =
            self.allocate_main_identity(&project, &profile.kind, &opts.name)?;

        let identity = main_identity(&agent_id, &cwd);
        let session_id = if profile.kind == "claude" {
            new_uuid_v4()
        } else {
            String::new()
        };

        let wanted_mode = adapters::wanted_mode(&profile.kind, &profile.args);
        let mut log_path = String::new();
        if !wanted_mode.is_empty() {
            if let Some(lp) = adapters::startup_log_path(&profile.kind, &agent_id) {
                if let Some(parent_dir) = lp.parent() {
                    let _ = fs::create_dir_all(parent_dir);
                }
                log_path = lp.to_string_lossy().into_owned();
            }
        }

        let cli_args = adapters::launch_args(
            &profile.kind,
            &profile.args,
            &identity,
            &session_id,
            &log_path,
        );
        let mut argv = Vec::with_capacity(cli_args.len() + 1);
        argv.push(cli_bin.to_string_lossy().into_owned());
        argv.extend(cli_args.iter().cloned());

        let charter = self.remembered_charter(&agent_id);
        let mut labels = BTreeMap::new();
        labels.insert(LABEL_ID.to_string(), agent_id.clone());
        labels.insert(LABEL_TIER.to_string(), "main".to_string());
        labels.insert(LABEL_KIND.to_string(), profile.kind.clone());
        labels.insert(LABEL_PROJECT.to_string(), project.clone());
        labels.insert(LABEL_MANAGED.to_string(), "1".to_string());
        labels.insert(LABEL_CHARTER.to_string(), charter);
        labels.insert(LABEL_DOING.to_string(), String::new());

        let mut space_id = String::new();
        let mut tab_id = String::new();
        let mut workspace_id = String::new();
        if target_backend == KIND_HC {
            space_id = self.resolve_main_space_id(from, opts.from_mcp, &project, &cwd);
            tab_id = format!("tb{}", random_hex(16));
            labels.insert(LABEL_HERDR_SPACE.to_string(), space_id.clone());
            labels.insert(LABEL_HERDR_TAB.to_string(), tab_id.clone());
        } else {
            workspace_id =
                self.resolve_herdr_workspace_id(from, opts.from_mcp, &target_session, &project, &cwd);
            if hc_nm.is_empty() {
                hc_nm = hc_name(&agent_id, "main");
            }
            labels.insert(LABEL_HERDR_AGENT.to_string(), hc_nm.clone());
        }

        let mut env_map = build_managed_agent_env();
        if target_backend == KIND_HERDR {
            env_map.insert("HUDDLE_ID".to_string(), agent_id.clone());
            env_map.insert("HUDDLE_HERDR_SESSION".to_string(), target_session.clone());
        }

        let run_opts = RunOptions {
            backend: target_backend.to_string(),
            session: target_session.clone(),
            kind: profile.kind.clone(),
            name: hc_nm,
            parent: String::new(),
            workspace_id,
            tab_label: agent_id.clone(),
            cwd: cwd.clone(),
            labels,
            env: env_map,
            argv,
            cli_args,
            no_notify: false,
            keep: true,
            trusted,
            focus: false,
        };
        let rec = self
            .backend
            .run(&run_opts)
            .map_err(|e| HubError::Internal(format!("start {}: {e}", profile.kind)))?;

        let rec_addr = rec.address.clone();
        let rec_ws = rec.workspace_id.clone();
        self.terms.write().unwrap().insert(rec_addr.clone(), rec);
        if target_backend == KIND_HERDR {
            (self.log)(&format!(
                "started main agent id={agent_id} backend=herdr session={target_session} kind={} addr={rec_addr} workspace={rec_ws} cwd={cwd}",
                profile.kind
            ));
        } else {
            (self.log)(&format!(
                "started main agent id={agent_id} backend=hc kind={} addr={rec_addr} space={space_id} tab={tab_id} cwd={cwd}",
                profile.kind
            ));
        }

        if let Some(default_id) = chosen_default {
            let charter = self.remembered_charter(&agent_id);
            if let Err(e) = self.remember_name(&agent_id, &agent_id, &default_id, &charter) {
                (self.log)(&format!("remember name {agent_id} failed: {e}"));
            }
        }

        let op_id = self.new_op_id("s");
        let prompt = opts.prompt.trim().to_string();
        let has_prompt = !prompt.is_empty();
        let marker = if has_prompt && opts.from_mcp {
            mcp_message_marker(&op_id)
        } else {
            String::new()
        };

        let now = now_unix_f64();
        let op = OpRecord {
            id: op_id.clone(),
            kind: "start".to_string(),
            agent_id: agent_id.clone(),
            agent_addr: rec_addr.clone(),
            cli: profile.kind.clone(),
            has_prompt: if has_prompt { Some(true) } else { None },
            status: "starting".to_string(),
            created_at: now,
            launched_at: Some(now),
            session_id: opt_non_empty(session_id),
            marker: opt_non_empty(marker),
            ..Default::default()
        };
        self.save_op(&op).map_err(HubError::Internal)?;

        let ao = Arc::new(ActiveOp {
            id: op_id.clone(),
            agent_id: agent_id.clone(),
            addr: rec_addr.clone(),
            wake: WakeSignal::new(),
        });
        self.active_ops
            .lock()
            .unwrap()
            .insert(op_id.clone(), Arc::clone(&ao));

        let hub = Arc::clone(self);
        let sp = StartMainParams {
            profile,
            identity,
            trusted,
            wanted_mode,
            log_path,
            prompt,
            from_mcp: opts.from_mcp,
            caller_label: opts.caller_label,
        };
        crate::util::spawn_thread(Box::new(move || hub.run_start_main_lifecycle(ao, op, sp)));

        Ok(StartMainResult {
            id: op_id,
            agent: agent_id,
            address: rec_addr,
        })
    }

    fn run_start_main_lifecycle(
        self: Arc<Self>,
        ao: Arc<ActiveOp>,
        mut op: OpRecord,
        sp: StartMainParams,
    ) {
        let _guard = ActiveOpGuard {
            hub: Arc::clone(&self),
            ao: Arc::clone(&ao),
        };

        if let Err(e) = self.settle_subagent(
            &op.agent_addr,
            &sp.profile.kind,
            sp.trusted,
            &sp.wanted_mode,
            &sp.log_path,
            Duration::from_secs(180),
        ) {
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            match self.backend.get(&op.agent_addr) {
                Ok(rec) if rec.state.is_empty() || rec.state == "live" => {
                    if rec.status_state == "blocked" {
                        let screen = self.backend.read(&op.agent_addr, 0).unwrap_or_default();
                        op.status = "blocked".to_string();
                        op.screen = opt_non_empty(adapters::excerpt(&screen, 14));
                        op.note = opt_non_empty(e);
                        let _ = self.save_op(&op);
                        return;
                    }
                    self.finish_op(
                        op,
                        "error",
                        "",
                        &format!("could not start {}: {e}", sp.profile.kind),
                    );
                }
                _ => {
                    self.finish_op(
                        op,
                        "exited",
                        "",
                        &format!("could not start {}: {e}", sp.profile.kind),
                    );
                }
            }
            return;
        }

        for cmd in adapters::non_task_after_start(&sp.profile.kind, &sp.profile.after_start) {
            let _ = self.backend.send(&op.agent_addr, &cmd, "");
            if !sleep_interruptible(&self.stop, 2000) {
                return;
            }
        }

        if !op.has_prompt_val() {
            self.finish_op(op, "ready", "", "");
            return;
        }

        let body = if sp.from_mcp {
            format_mcp_message(&op.id, &sp.caller_label, &sp.prompt)
        } else {
            sp.prompt.clone()
        };
        let msg = adapters::first_message(
            &sp.profile.kind,
            &sp.identity,
            "",
            &body,
            &sp.profile.after_start,
        );

        let updated = match self.deliver_start_prompt(op.clone(), &msg) {
            Ok(u) => u,
            Err(StartPromptErr::Cancelled) => return,
            Err(StartPromptErr::Exited) => {
                self.finish_op(
                    op,
                    "exited",
                    "",
                    "The CLI exited before the prompt was delivered.",
                );
                return;
            }
            Err(StartPromptErr::Other(e)) => {
                self.finish_op(
                    op,
                    "error",
                    "",
                    &format!("huddle could not deliver the prompt: {e}"),
                );
                return;
            }
        };

        self.follow_op_turn_loop(&ao, updated);
    }

    fn deliver_start_prompt(&self, mut op: OpRecord, prompt: &str) -> Result<OpRecord, StartPromptErr> {
        let wait_deadline = Instant::now() + Duration::from_secs(60);
        let rec = loop {
            if self.stop.load(Ordering::Relaxed) {
                return Err(StartPromptErr::Cancelled);
            }
            let r = match self.backend.get(&op.agent_addr) {
                Ok(r) => r,
                Err(e) if e.is_not_found() || e.is_finished() => return Err(StartPromptErr::Exited),
                Err(e) => return Err(StartPromptErr::Other(e.to_string())),
            };
            if !r.state.is_empty() && r.state != "live" {
                return Err(StartPromptErr::Exited);
            }
            if r.has_status && matches!(r.status_state.as_str(), "idle" | "done" | "error") {
                break r;
            }
            if Instant::now() >= wait_deadline {
                return Err(StartPromptErr::Other(
                    "agent did not become idle before prompt delivery".to_string(),
                ));
            }
            if !sleep_interruptible(&self.stop, 500) {
                return Err(StartPromptErr::Cancelled);
            }
        };

        let was_error = rec.status_state == "error";
        op.base_turn = rec.turn;
        op.started_from_error = if was_error { Some(true) } else { None };
        op.delivered_at = Some(now_unix_f64());
        op.status = "delivered".to_string();
        let _ = self.save_op(&op);

        let if_status = if rec.status_state == "idle" {
            "idle"
        } else {
            ""
        };
        if let Err(e) = self.backend.send(&op.agent_addr, prompt, if_status) {
            return if e.is_not_found() || e.is_finished() {
                Err(StartPromptErr::Exited)
            } else {
                Err(StartPromptErr::Other(e.to_string()))
            };
        }

        self.confirm_op_started(&op.agent_addr, op.base_turn, was_error)?;

        op.status = "running".to_string();
        op.started_at = Some(now_unix_f64());
        let _ = self.save_op(&op);
        Ok(op)
    }

    fn confirm_op_started(
        &self,
        addr: &str,
        base_turn: i64,
        was_error: bool,
    ) -> Result<(), StartPromptErr> {
        let confirm = |wait: Duration| -> Result<bool, StartPromptErr> {
            let deadline = Instant::now() + wait;
            while Instant::now() < deadline {
                if self.stop.load(Ordering::Relaxed) {
                    return Err(StartPromptErr::Cancelled);
                }
                let r = match self.backend.get(addr) {
                    Ok(r) => r,
                    Err(e) if e.is_not_found() || e.is_finished() => {
                        return Err(StartPromptErr::Exited)
                    }
                    Err(e) => return Err(StartPromptErr::Other(e.to_string())),
                };
                if !r.state.is_empty() && r.state != "live" {
                    return Err(StartPromptErr::Exited);
                }
                if r.turn > base_turn
                    || r.status_state == "working"
                    || r.status_state == "blocked"
                    || (!was_error && r.status_state == "error")
                {
                    return Ok(true);
                }
                if !sleep_interruptible(&self.stop, 300) {
                    return Err(StartPromptErr::Cancelled);
                }
            }
            Ok(false)
        };

        let mut started = confirm(Duration::from_secs(15))?;
        if !started {
            let _ = self.backend.keys(addr, &["enter"]);
            started = confirm(Duration::from_secs(10))?;
            if !started {
                return Err(StartPromptErr::Other(
                    "the CLI never started a turn for it".to_string(),
                ));
            }
        }
        Ok(())
    }

    fn resolve_start_session(
        &self,
        from: &FromInfo,
        opts: &StartMainOptions,
    ) -> Result<(&'static str, String), HubError> {
        let raw_backend = opts.backend.trim().to_ascii_lowercase();
        let mut kind: &'static str = match raw_backend.as_str() {
            "" => "",
            KIND_HC => KIND_HC,
            KIND_HERDR => KIND_HERDR,
            _ => {
                return Err(HubError::refused(format!(
                    "unknown backend {:?} (expected hc or herdr)",
                    opts.backend
                )));
            }
        };

        let mut session = String::new();
        let sess_arg = opts.session.trim();
        if !sess_arg.is_empty() {
            let Some((k, name)) = parse_scope(sess_arg) else {
                return Err(HubError::refused(format!(
                    "unknown session {sess_arg:?}; {}",
                    self.sessions_hint()
                )));
            };
            if !kind.is_empty() && kind != k {
                return Err(HubError::refused(format!(
                    "session {sess_arg:?} is not a {kind} session"
                )));
            }
            kind = k;
            session = name;
        }

        let caller_scope = if !opts.from_mcp {
            let caller = self.resolve_caller(from);
            self.caller_scope(from, caller.as_ref())
        } else {
            String::new()
        };

        if kind.is_empty() {
            if !caller_scope.is_empty() {
                if let Some((k, name)) = parse_scope(&caller_scope) {
                    kind = k;
                    session = name;
                }
            } else {
                kind = self.default_backend();
            }
        }

        if kind == KIND_HERDR && session.is_empty() {
            if !opts.from_mcp {
                session = self.learn_caller_session(from);
            }
            if session.is_empty() {
                if let Ok(v) = env::var("HUDDLE_HERDR_SESSION") {
                    session = v.trim().to_string();
                }
            }
            if session.is_empty() {
                session = "default".to_string();
            }
        }

        let target = if kind == KIND_HERDR {
            herdr_scope(&session)
        } else {
            SCOPE_HERDR_APP.to_string()
        };
        if !caller_scope.is_empty() && target != caller_scope {
            return Err(HubError::refused(format!(
                "this terminal runs in {caller_scope}, so main agents started from it start there too"
            )));
        }

        if kind == KIND_HC {
            if !self.backend.has_hc() {
                return Err(HubError::refused(format!(
                    "herdr-app is not installed; {}",
                    self.sessions_hint()
                )));
            }
            return Ok((KIND_HC, String::new()));
        }

        if !self.backend.has_herdr() {
            return Err(HubError::refused(format!(
                "herdr is not installed; {}",
                self.sessions_hint()
            )));
        }
        let infos = self.backend.herdr_session_list();
        if !infos.is_empty() {
            let running = infos.iter().any(|i| i.name == session && i.running);
            if !running {
                return Err(HubError::refused(format!(
                    "herdr session {session:?} is not running; {}",
                    self.sessions_hint()
                )));
            }
        }
        Ok((KIND_HERDR, session))
    }

    fn sessions_hint(&self) -> String {
        let names: Vec<String> = self
            .sessions()
            .into_iter()
            .filter(|s| s.running)
            .map(|s| s.name)
            .collect();
        if names.is_empty() {
            "no herdr-app or herdr session is running".to_string()
        } else {
            format!("sessions: {}", names.join(", "))
        }
    }

    /// Picks a new main agent's name: the one requested (returned with the
    /// default name it stands in for), else a name chosen before for this
    /// project and CLI, else the default.
    fn allocate_main_identity(
        &self,
        project: &str,
        kind: &str,
        requested_name: &str,
    ) -> Result<(String, String, Option<String>), HubError> {
        let (taken_ids, taken_names) = {
            let terms = self.terms.read().unwrap();
            let mut ids = BTreeSet::new();
            let mut names = BTreeSet::new();
            for rec in terms.values() {
                if !rec.state.is_empty() && rec.state != "live" {
                    continue;
                }
                if !rec.name.is_empty() {
                    names.insert(rec.name.clone());
                }
                if let Some(a) = to_agent_record(rec) {
                    if !a.id.is_empty() {
                        ids.insert(a.id);
                    }
                }
            }
            (ids, names)
        };

        let trimmed = requested_name.trim();
        let default_id = unique_main_id(&main_id(project, kind), &taken_ids);
        let (agent_id, chosen_default) = if !trimmed.is_empty() {
            let b = trim_cap(&slug(trimmed), 40);
            if b.is_empty() {
                return Err(HubError::refused(format!(
                    "invalid agent name {requested_name:?}"
                )));
            }
            (unique_main_id(&b, &taken_ids), Some(default_id))
        } else {
            let id = self
                .remembered_name(&default_id, &taken_ids)
                .unwrap_or(default_id);
            (id, None)
        };
        let mut hc_nm = hc_name(&agent_id, "main");
        if taken_names.contains(&hc_nm) {
            hc_nm.clear();
        }
        Ok((agent_id, hc_nm, chosen_default))
    }

    fn resolve_main_space_id(
        &self,
        from: &FromInfo,
        from_mcp: bool,
        project: &str,
        cwd: &str,
    ) -> String {
        let terms_copy = self.terms.read().unwrap().clone();

        if !from_mcp {
            let term_id = from.env_val("HC_TERMINAL_ID").trim();
            if !term_id.is_empty() {
                if let Some(sp) = find_space_for_terminal(&terms_copy, term_id) {
                    return sp;
                }
            }
        }

        for rec in terms_copy.values() {
            if !rec.state.is_empty() && rec.state != "live" {
                continue;
            }
            let Some(raw_sp) = rec.labels.get(LABEL_HERDR_SPACE) else {
                continue;
            };
            let sp = strip_machine_prefix(raw_sp);
            if sp.is_empty() {
                continue;
            }
            if let Some(rec_proj) = rec.labels.get(LABEL_PROJECT).filter(|s| !s.is_empty()) {
                if same_path(rec_proj, project) {
                    return sp.to_string();
                }
            }
            let folder = rec.folder();
            if !folder.is_empty()
                && (same_path(folder, cwd) || same_path(&project_root(folder), project))
            {
                return sp.to_string();
            }
        }

        format!("sp{}", random_hex(16))
    }

    fn resolve_herdr_workspace_id(
        &self,
        from: &FromInfo,
        from_mcp: bool,
        session: &str,
        project: &str,
        cwd: &str,
    ) -> String {
        let terms_copy = self.terms.read().unwrap().clone();

        if !from_mcp {
            let pane_id = from.env_val("HERDR_PANE_ID").trim();
            if !pane_id.is_empty() {
                let q_addr = format_herdr_addr(session, pane_id);
                if let Some(rec) = terms_copy.get(&q_addr) {
                    if !rec.workspace_id.is_empty() {
                        return rec.workspace_id.clone();
                    }
                }
            }
        }

        for rec in terms_copy.values() {
            if rec.backend_kind() != KIND_HERDR
                || rec.session != session
                || rec.workspace_id.is_empty()
            {
                continue;
            }
            if !rec.state.is_empty() && rec.state != "live" {
                continue;
            }
            if let Some(rec_proj) = rec.labels.get(LABEL_PROJECT).filter(|s| !s.is_empty()) {
                if same_path(rec_proj, project) {
                    return rec.workspace_id.clone();
                }
            }
            let folder = rec.folder();
            if !folder.is_empty()
                && (same_path(folder, cwd) || same_path(&project_root(folder), project))
            {
                return rec.workspace_id.clone();
            }
        }
        String::new()
    }

    // --- MCP Command-Layer Hub Operations ---

    pub fn sessions(&self) -> Vec<McpSession> {
        let mut out = Vec::new();
        if self.backend.has_hc() {
            out.push(McpSession {
                name: SCOPE_HERDR_APP.to_string(),
                app: "herdr-app".to_string(),
                running: true,
                default: false,
                agents: 0,
            });
        }
        if self.backend.has_herdr() {
            let mut infos = self.backend.herdr_session_list();
            if infos.is_empty() {
                for name in self.backend.herdr_sessions() {
                    let is_def = name == "default";
                    infos.push(HerdrSessionInfo {
                        name,
                        running: true,
                        default: is_def,
                    });
                }
            }
            for info in infos {
                out.push(McpSession {
                    name: herdr_scope(&info.name),
                    app: "herdr".to_string(),
                    running: info.running,
                    default: info.default,
                    agents: 0,
                });
            }
        }
        out
    }

    pub fn list_all_agents(&self) -> Result<McpAgentList, HubError> {
        self.sync_and_adopt().map_err(HubError::Internal)?;

        let mains = self.list_mains_in("");
        let subs = self.list_subs_in("", "");
        let mut agents = Vec::with_capacity(mains.len() + subs.len());

        for m in mains {
            agents.push(McpAgent {
                id: m.id,
                backend: m.backend,
                session: m.scope,
                tier: m.tier,
                parent: String::new(),
                cli: m.kind,
                profile: String::new(),
                project: m.project,
                status: m.state,
                charter: m.charter,
                doing: m.doing,
                turn: m.turn_count,
                address: m.terminal,
            });
        }
        for s in subs {
            let turn = self
                .load_turn(&s.id)
                .filter(|tr| tr.n > 0)
                .map(|tr| tr.n)
                .unwrap_or(s.turn_count);
            agents.push(McpAgent {
                id: s.id,
                backend: s.backend,
                session: s.scope,
                tier: s.tier,
                parent: s.parent,
                cli: s.kind,
                profile: s.profile,
                project: s.project,
                status: s.state,
                charter: s.charter,
                doing: s.doing,
                turn,
                address: s.terminal,
            });
        }

        let mut sessions = self.sessions();
        let mut index: BTreeMap<String, usize> = BTreeMap::new();
        for (i, sess) in sessions.iter().enumerate() {
            index.insert(sess.name.clone(), i);
        }
        for a in &agents {
            let idx = match index.get(&a.session).copied() {
                Some(i) => i,
                None => {
                    let app = if a.session == SCOPE_HERDR_APP {
                        "herdr-app"
                    } else {
                        "herdr"
                    };
                    let i = sessions.len();
                    sessions.push(McpSession {
                        name: a.session.clone(),
                        app: app.to_string(),
                        running: true,
                        default: false,
                        agents: 0,
                    });
                    index.insert(a.session.clone(), i);
                    i
                }
            };
            sessions[idx].agents += 1;
        }

        // Group agents by session in session order, preserving mains before subagents.
        agents.sort_by_key(|a| index.get(&a.session).copied().unwrap_or(usize::MAX));
        Ok(McpAgentList { sessions, agents })
    }

    pub fn peek_agent(&self, agent_ref: &str, lines: i64) -> Result<McpPeekResult, HubError> {
        self.sync_and_adopt().map_err(HubError::Internal)?;
        let target = self.resolve_agent_by_id_or_addr(agent_ref)?;
        let n_lines = if lines > 0 { lines as usize } else { 30 };
        let rec = self
            .backend
            .get(&target.terminal)
            .map_err(|e| HubError::Internal(e.to_string()))?;
        let screen = self
            .backend
            .read(&target.terminal, n_lines)
            .map_err(|e| HubError::Internal(e.to_string()))?;
        let status = if rec.status_state.is_empty() {
            target.state.clone()
        } else {
            rec.status_state
        };
        Ok(McpPeekResult {
            agent: target.id,
            address: target.terminal,
            cli: target.kind,
            tier: target.tier,
            blocked: status == "blocked",
            status,
            turn: rec.turn,
            screen: adapters::excerpt(&screen, n_lines),
        })
    }

    pub fn send_mcp_message(
        self: &Arc<Self>,
        agent_ref: &str,
        caller_label: &str,
        text: &str,
    ) -> Result<McpMessageResult, HubError> {
        let body = text.trim();
        if body.is_empty() {
            return Err(HubError::refused("message text is required"));
        }
        self.sync_and_adopt().map_err(HubError::Internal)?;
        let target = self.resolve_agent_by_id_or_addr(agent_ref)?;

        let op_id = self.new_op_id("m");
        let op = OpRecord {
            id: op_id.clone(),
            kind: "message".to_string(),
            agent_id: target.id.clone(),
            agent_addr: target.terminal.clone(),
            cli: target.kind.clone(),
            has_prompt: Some(true),
            status: "queued".to_string(),
            created_at: now_unix_f64(),
            marker: Some(mcp_message_marker(&op_id)),
            ..Default::default()
        };
        self.save_op(&op).map_err(HubError::Internal)?;

        let formatted = format_mcp_message(&op_id, caller_label, body);
        self.enqueue_with_op(&target.id, &target.terminal, &formatted, Some(op_id.clone()))
            .map_err(HubError::Internal)?;

        Ok(McpMessageResult {
            id: op_id,
            agent: target.id,
            address: target.terminal,
        })
    }

    pub fn ask_mcp(
        self: &Arc<Self>,
        agent_ref: &str,
        caller_label: &str,
        question: &str,
    ) -> Result<McpAskResult, HubError> {
        let body = question.trim();
        if body.is_empty() {
            return Err(HubError::refused("question text is required"));
        }
        self.sync_and_adopt().map_err(HubError::Internal)?;
        let target = self.resolve_agent_by_id_or_addr(agent_ref)?;

        let qid = {
            let _qs = self.q_mu.lock().unwrap();
            let qid = self.new_question_id_locked();
            let q = QuestionRecord {
                id: qid.clone(),
                from: String::new(),
                caller: Some(normalize_caller_label(caller_label).to_string()),
                to: target.id.clone(),
                body: body.to_string(),
                asked: now_unix_f64(),
                reply: None,
                replied: None,
            };
            self.save_question_locked(&q).map_err(HubError::Internal)?;
            qid
        };

        let msg = format_mcp_ask(&qid, caller_label, body);
        self.enqueue_with_op(&target.id, &target.terminal, &msg, None)
            .map_err(HubError::Internal)?;

        Ok(McpAskResult {
            id: qid,
            agent: target.id,
            address: target.terminal,
        })
    }

    pub fn interrupt_agent(&self, agent_ref: &str) -> Result<McpInterruptResult, HubError> {
        self.sync_and_adopt().map_err(HubError::Internal)?;
        let target = self.resolve_agent_by_id_or_addr(agent_ref)?;

        let now = now_unix_f64();
        if target.tier == "sub" {
            let _guard = self.active_turns.lock().unwrap();
            if let Some(mut tr) = self.load_turn(&target.id) {
                if !tr.is_terminal() {
                    tr.stop_requested = Some(now);
                    let _ = self.save_turn(&target.id, &tr);
                }
            }
        }

        {
            let ops = self.active_ops.lock().unwrap();
            for (id, ao) in ops.iter() {
                if ao.agent_id == target.id || ao.addr == target.terminal {
                    if let Some(mut op) = self.load_op(id) {
                        if !op.is_terminal() {
                            op.stop_requested = Some(now);
                            let _ = self.save_op(&op);
                        }
                    }
                }
            }
        }

        self.backend
            .interrupt(&target.terminal)
            .map_err(|e| HubError::Internal(e.to_string()))?;
        self.wake_sub_turn_by_addr(&target.terminal);
        self.wake_ops_by_addr(&target.terminal);

        Ok(McpInterruptResult {
            agent: target.id,
            address: target.terminal,
            interrupted: true,
        })
    }

    pub fn answer_dialog(
        &self,
        agent_ref: &str,
        mut keys: Vec<String>,
        text: &str,
    ) -> Result<McpAnswerResult, HubError> {
        self.sync_and_adopt().map_err(HubError::Internal)?;
        let target = self.resolve_agent_by_id_or_addr(agent_ref)?;

        if !text.is_empty() {
            if keys.is_empty() {
                self.backend
                    .send_force(&target.terminal, text)
                    .map_err(|e| HubError::Internal(e.to_string()))?;
            } else if keys.len() == 1 && keys[0].eq_ignore_ascii_case("enter") {
                self.backend
                    .send_force(&target.terminal, text)
                    .map_err(|e| HubError::Internal(e.to_string()))?;
                keys.clear();
            } else {
                let kvec = adapters::text_to_keys(text);
                let refs: Vec<&str> = kvec.iter().map(String::as_str).collect();
                self.backend
                    .keys(&target.terminal, &refs)
                    .map_err(|e| HubError::Internal(e.to_string()))?;
            }
        }
        if !keys.is_empty() {
            let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
            self.backend
                .keys(&target.terminal, &refs)
                .map_err(|e| HubError::Internal(e.to_string()))?;
        }

        let _ = sleep_interruptible(&self.stop, 1000);
        self.wake_sub_turn_by_addr(&target.terminal);
        self.wake_ops_by_addr(&target.terminal);

        let screen = self
            .backend
            .read(&target.terminal, 0)
            .map_err(|e| HubError::Internal(e.to_string()))?;
        let mut status = target.state.clone();
        if let Ok(rec) = self.backend.get(&target.terminal) {
            if !rec.status_state.is_empty() {
                status = rec.status_state;
            }
        }
        Ok(McpAnswerResult {
            agent: target.id,
            address: target.terminal,
            blocked: status == "blocked",
            status,
            screen: adapters::excerpt(&screen, 14),
        })
    }

    pub fn rename_agent(&self, agent_ref: &str, name: &str) -> Result<AgentRecord, HubError> {
        self.sync_and_adopt().map_err(HubError::Internal)?;
        let target = self.resolve_agent_by_id_or_addr(agent_ref)?;
        self.rename_main(&target, name)?;
        self.agent_at(&target.terminal)
            .ok_or_else(|| HubError::Internal(format!("{} is gone", target.terminal)))
    }

    pub fn close_agent(self: &Arc<Self>, agent_ref: &str) -> Result<McpCloseResult, HubError> {
        self.sync_and_adopt().map_err(HubError::Internal)?;
        let target = self.resolve_agent_by_id_or_addr(agent_ref)?;

        let children: Vec<AgentRecord> = if target.tier == "main" {
            self.list_subs_in(&target.id, "")
        } else {
            Vec::new()
        };

        let finalize_target = |a: &AgentRecord, note: &str| {
            if a.tier == "sub" {
                self.finalize_sub_turn_on_close(&a.id, note);
            }
            let op_ids: Vec<String> = {
                let ops = self.active_ops.lock().unwrap();
                ops.iter()
                    .filter(|(_, ao)| ao.agent_id == a.id || ao.addr == a.terminal)
                    .map(|(id, _)| id.clone())
                    .collect()
            };
            for id in op_ids {
                if let Some(op) = self.load_op(&id) {
                    if !op.is_terminal() {
                        self.finish_op(op, "exited", "", note);
                    }
                }
            }
        };

        for child in &children {
            finalize_target(child, "The parent agent was closed.");
        }
        finalize_target(&target, "The agent was closed.");

        self.kill_and_remove(&target.terminal)
            .map_err(HubError::Internal)?;
        for child in &children {
            let _ = self.kill_and_remove(&child.terminal);
        }

        {
            let mut terms = self.terms.write().unwrap();
            terms.remove(&target.terminal);
            for child in &children {
                terms.remove(&child.terminal);
            }
        }

        self.wake_ops_by_addr(&target.terminal);
        Ok(McpCloseResult {
            agent: target.id,
            address: target.terminal,
            closed: true,
        })
    }

    pub fn get_result(&self, id: &str) -> Result<McpGetResultOut, HubError> {
        let id = id.trim();
        if id.is_empty() || id.contains(['/', '\\']) {
            return Err(HubError::refused(format!("unknown id {id:?}")));
        }

        if id.starts_with("q-") || self.question_exists(id) {
            let q = {
                let _qs = self.q_mu.lock().unwrap();
                match self.load_question_locked(id) {
                    Ok(q) => q,
                    Err(LoadQErr::NotFound) => {
                        return Err(HubError::refused(format!("unknown id {id:?}")));
                    }
                    Err(LoadQErr::Other(e)) => return Err(HubError::Internal(e)),
                }
            };
            let mut out = McpGetResultOut {
                id: q.id,
                kind: "question".to_string(),
                agent: q.to,
                status: "waiting".to_string(),
                ..Default::default()
            };
            if let Some(reply) = q.reply {
                out.status = "answered".to_string();
                out.reply = reply;
            }
            return Ok(out);
        }

        let op = self
            .load_op(id)
            .ok_or_else(|| HubError::refused(format!("unknown id {id:?}")))?;
        let agent_state = self.live_agent_state(&op.agent_id, &op.agent_addr);
        let took = op.took();

        Ok(McpGetResultOut {
            id: op.id,
            kind: op.kind,
            agent: op.agent_id,
            address: op.agent_addr,
            status: op.status,
            agent_state,
            result: op.result.unwrap_or_default(),
            reply: String::new(),
            screen: op.screen.unwrap_or_default(),
            note: op.note.unwrap_or_default(),
            took,
        })
    }

    fn question_exists(&self, qid: &str) -> bool {
        if self.questions_dir.as_os_str().is_empty() {
            return false;
        }
        self.question_path(qid).exists()
    }

    fn live_agent_state(&self, agent_id: &str, addr: &str) -> String {
        let resolved = self.current_addr_for_target(agent_id, addr);
        if resolved.is_empty() {
            return "exited".to_string();
        }
        match self.backend.get(&resolved) {
            Ok(rec) => {
                if !rec.state.is_empty() && rec.state != "live" {
                    "exited".to_string()
                } else if !rec.status_state.is_empty() {
                    rec.status_state
                } else {
                    "starting".to_string()
                }
            }
            Err(e) if e.is_not_found() || e.is_finished() => "exited".to_string(),
            Err(_) => String::new(),
        }
    }

    // --- Delivery -> Follow Handoff for MCP Messages ---

    pub(crate) fn on_op_message_delivered(
        self: &Arc<Self>,
        op_id: &str,
        addr: &str,
        base_turn: i64,
        was_error: bool,
    ) {
        let Some(mut op) = self.load_op(op_id) else {
            return;
        };
        if op.is_terminal() {
            return;
        }
        op.status = "delivered".to_string();
        op.agent_addr = addr.to_string();
        op.base_turn = base_turn;
        op.started_from_error = if was_error { Some(true) } else { None };
        op.delivered_at = Some(now_unix_f64());
        let _ = self.save_op(&op);

        let ao = {
            let mut ops = self.active_ops.lock().unwrap();
            if ops.contains_key(op_id) {
                return;
            }
            let ao = Arc::new(ActiveOp {
                id: op_id.to_string(),
                agent_id: op.agent_id.clone(),
                addr: addr.to_string(),
                wake: WakeSignal::new(),
            });
            ops.insert(op_id.to_string(), Arc::clone(&ao));
            ao
        };

        let hub = Arc::clone(self);
        let addr_owned = addr.to_string();
        crate::util::spawn_thread(Box::new(move || {
            let _guard = ActiveOpGuard {
                hub: Arc::clone(&hub),
                ao: Arc::clone(&ao),
            };
            if let Err(e) = hub.confirm_op_started(&addr_owned, op.base_turn, was_error) {
                match e {
                    StartPromptErr::Cancelled => return,
                    StartPromptErr::Exited => {
                        hub.finish_op(op, "exited", "", "The CLI exited before starting a turn.");
                        return;
                    }
                    StartPromptErr::Other(msg) => {
                        hub.finish_op(
                            op,
                            "error",
                            "",
                            &format!("huddle could not confirm turn start: {msg}"),
                        );
                        return;
                    }
                }
            }
            op.status = "running".to_string();
            op.started_at = Some(now_unix_f64());
            let _ = hub.save_op(&op);
            hub.follow_op_turn_loop(&ao, op);
        }));
    }

    pub(crate) fn on_op_message_dropped(&self, op_id: &str, note: &str) {
        let Some(op) = self.load_op(op_id) else {
            return;
        };
        if op.is_terminal() {
            return;
        }
        self.finish_op(op, "exited", "", note);
    }

    fn follow_op_turn_loop(&self, ao: &ActiveOp, mut op: OpRecord) {
        if op.status != "running" && op.status != "blocked" {
            op.status = "running".to_string();
            if op.started_at.unwrap_or(0.0) == 0.0 {
                op.started_at = Some(now_unix_f64());
            }
            let _ = self.save_op(&op);
        }

        let mut saw_working = false;
        let mut idle_since: Option<Instant> = None;
        let mut blocked_since: Option<Instant> = None;
        let mut blocked_reported = op.status == "blocked";

        let since_unix = op
            .delivered_at
            .filter(|&v| v != 0.0)
            .or_else(|| op.launched_at.filter(|&v| v != 0.0))
            .unwrap_or(op.created_at);

        loop {
            if self.stop.load(Ordering::Relaxed) {
                return;
            }

            if let Some(saved) = self.load_op(&op.id) {
                if saved.is_terminal() {
                    return;
                }
                op.stop_requested = saved.stop_requested;
            }

            let rec = match self.backend.get(&op.agent_addr) {
                Ok(r) => r,
                Err(e) => {
                    if self.stop.load(Ordering::Relaxed) {
                        return;
                    }
                    if e.is_not_found() || e.is_finished() {
                        self.finish_op(op, "exited", "", "The CLI exited.");
                        return;
                    }
                    if !ao.wake.wait_timeout(&self.stop, Duration::from_secs(1)) {
                        return;
                    }
                    continue;
                }
            };

            if !rec.state.is_empty() && rec.state != "live" {
                self.finish_op(op, "exited", "", "The CLI exited.");
                return;
            }

            let status = rec.status_state.as_str();
            if status == "working" {
                saw_working = true;
                idle_since = None;
                blocked_since = None;
                if blocked_reported || op.status != "running" {
                    blocked_reported = false;
                    op.status = "running".to_string();
                    op.screen = None;
                    let _ = self.save_op(&op);
                }
                if !ao.wake.wait_timeout(&self.stop, Duration::from_secs(1)) {
                    return;
                }
                continue;
            }

            if status == "error" {
                if op.started_from_error_val() && !saw_working && rec.turn <= op.base_turn {
                    if !ao.wake.wait_timeout(&self.stop, Duration::from_secs(1)) {
                        return;
                    }
                    continue;
                }
                let screen = self.backend.read(&op.agent_addr, 0).unwrap_or_default();
                let ex = adapters::excerpt(&screen, 8);
                let note = if ex.is_empty() {
                    "The CLI reported an error."
                } else {
                    ex.as_str()
                };
                self.finish_op(op, "error", "", note);
                return;
            }

            if status == "blocked" {
                idle_since = None;
                let since = *blocked_since.get_or_insert_with(Instant::now);
                if !blocked_reported && since.elapsed() > Duration::from_secs(2) {
                    blocked_reported = true;
                    let screen = self.backend.read(&op.agent_addr, 0).unwrap_or_default();
                    op.status = "blocked".to_string();
                    op.screen = opt_non_empty(adapters::excerpt(&screen, 14));
                    let _ = self.save_op(&op);
                }
                if !ao.wake.wait_timeout(&self.stop, Duration::from_secs(1)) {
                    return;
                }
                continue;
            }
            if blocked_reported {
                blocked_reported = false;
                op.status = "running".to_string();
                op.screen = None;
                let _ = self.save_op(&op);
            }
            blocked_since = None;

            let turn_moved =
                rec.turn > op.base_turn || saw_working || op.stop_requested_val() > 0.0;
            if (status == "idle" || status == "done") && turn_moved {
                if rec.backend_kind() == KIND_HERDR {
                    let screen = self.backend.read(&op.agent_addr, 0).unwrap_or_default();
                    if adapters::busy(&op.cli, &screen) {
                        idle_since = None;
                        if !ao.wake.wait_timeout(&self.stop, Duration::from_secs(2)) {
                            return;
                        }
                        continue;
                    }
                }

                let since = *idle_since.get_or_insert_with(Instant::now);

                if op.transcript_path_str().is_empty() {
                    let found_path = transcript::find_transcript(
                        &op.cli,
                        op.session_id_str(),
                        op.marker_str(),
                        since_unix,
                    );
                    if !found_path.is_empty() {
                        op.transcript_path = Some(found_path);
                        let _ = self.save_op(&op);
                    }
                }

                let mut text = String::new();
                let mut found = false;
                let tpath = op.transcript_path_str();
                if !tpath.is_empty() {
                    let marker = op.marker_str();
                    if !marker.is_empty() {
                        if let Some(marker_off) =
                            transcript::find_marker_offset(&op.cli, tpath, marker)
                        {
                            let (t, ok, _) = transcript::answer_after(&op.cli, tpath, marker_off, "");
                            text = t;
                            found = ok;
                        }
                    } else {
                        let (t, ok, _) = transcript::answer_after(
                            &op.cli,
                            tpath,
                            op.mark_offset_val(),
                            op.mark_text_str(),
                        );
                        text = t;
                        found = ok;
                    }
                }

                if found || since.elapsed() > Duration::from_secs(10) {
                    if !found && !op.transcript_path_str().is_empty() && op.marker_str().is_empty() {
                        let last = transcript::last_answer(&op.cli, op.transcript_path_str());
                        if !last.is_empty()
                            && (op.mark_text_str().is_empty() || last != op.mark_text_str())
                        {
                            text = last;
                        }
                    }
                    if op.stop_requested_val() > 0.0 {
                        self.finish_op(op, "interrupted", &text, "Interrupted.");
                        return;
                    }
                    let note = if text.is_empty() {
                        "It left no final message."
                    } else {
                        ""
                    };
                    self.finish_op(op, "done", &text, note);
                    return;
                }

                if !ao.wake.wait_timeout(&self.stop, Duration::from_secs(1)) {
                    return;
                }
                continue;
            }

            if !ao.wake.wait_timeout(&self.stop, Duration::from_secs(1)) {
                return;
            }
        }
    }

    fn finish_op(&self, mut op: OpRecord, status: &str, result: &str, note: &str) {
        if let Some(saved) = self.load_op(&op.id) {
            if saved.is_terminal() {
                return;
            }
        }
        op.status = status.to_string();
        op.ended_at = Some(now_unix_f64());
        op.result = opt_non_empty(result.to_string());
        op.note = opt_non_empty(note.to_string());
        if status != "blocked" {
            op.screen = None;
        }
        let took = op.took();
        let _ = self.save_op(&op);
        (self.log)(&format!(
            "op ended id={} kind={} agent={} status={status} took={took}",
            op.id, op.kind, op.agent_id
        ));
    }

    // --- Daemon Restart Recovery ---

    pub(crate) fn resume_op_turns(self: &Arc<Self>) {
        if self.ops_dir.as_os_str().is_empty() {
            return;
        }
        let Ok(entries) = fs::read_dir(&self.ops_dir) else {
            return;
        };
        let mut resumed = 0usize;
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".json") {
                continue;
            }
            let Ok(raw) = fs::read_to_string(entry.path()) else {
                continue;
            };
            let Some(mut op) = OpRecord::from_json(&raw) else {
                continue;
            };
            if op.is_terminal() || op.status == "queued" {
                continue;
            }

            let addr = self.current_addr_for_target(&op.agent_id, &op.agent_addr);
            let live = !addr.is_empty()
                && self
                    .backend
                    .get(&addr)
                    .is_ok_and(|rec| rec.state.is_empty() || rec.state == "live");
            if !live {
                self.finish_op(op, "exited", "", "The CLI exited.");
                continue;
            }
            op.agent_addr = addr.clone();

            if op.kind == "start" && !op.has_prompt_val() && op.status == "starting" {
                let ao = {
                    let mut ops = self.active_ops.lock().unwrap();
                    if ops.contains_key(&op.id) {
                        continue;
                    }
                    let ao = Arc::new(ActiveOp {
                        id: op.id.clone(),
                        agent_id: op.agent_id.clone(),
                        addr: addr.clone(),
                        wake: WakeSignal::new(),
                    });
                    ops.insert(op.id.clone(), Arc::clone(&ao));
                    ao
                };
                let hub = Arc::clone(self);
                crate::util::spawn_thread(Box::new(move || {
                    let _guard = ActiveOpGuard {
                        hub: Arc::clone(&hub),
                        ao: Arc::clone(&ao),
                    };
                    if let Err(e) = hub.settle_subagent(
                        &op.agent_addr,
                        &op.cli,
                        false,
                        "",
                        "",
                        Duration::from_secs(120),
                    ) {
                        if !hub.stop.load(Ordering::Relaxed) {
                            hub.finish_op(op, "error", "", &e);
                        }
                        return;
                    }
                    hub.finish_op(op, "ready", "", "");
                }));
                resumed += 1;
                continue;
            }

            if matches!(op.status.as_str(), "delivered" | "running" | "blocked") {
                let ao = {
                    let mut ops = self.active_ops.lock().unwrap();
                    if ops.contains_key(&op.id) {
                        continue;
                    }
                    let ao = Arc::new(ActiveOp {
                        id: op.id.clone(),
                        agent_id: op.agent_id.clone(),
                        addr: addr.clone(),
                        wake: WakeSignal::new(),
                    });
                    ops.insert(op.id.clone(), Arc::clone(&ao));
                    ao
                };
                let op_id = op.id.clone();
                let op_kind = op.kind.clone();
                let op_agent = op.agent_id.clone();
                let hub = Arc::clone(self);
                crate::util::spawn_thread(Box::new(move || {
                    let _guard = ActiveOpGuard {
                        hub: Arc::clone(&hub),
                        ao: Arc::clone(&ao),
                    };
                    hub.follow_op_turn_loop(&ao, op);
                }));
                resumed += 1;
                (self.log)(&format!(
                    "resumed op follower id={op_id} kind={op_kind} agent={op_agent} addr={addr}"
                ));
            }
        }
        if resumed > 0 {
            (self.log)(&format!("resumed {resumed} active op follower(s)"));
        }
    }

    // --- Op persistence ---

    fn op_path(&self, id: &str) -> PathBuf {
        self.ops_dir.join(format!("{id}.json"))
    }

    fn new_op_id(&self, prefix: &str) -> String {
        for _ in 0..64 {
            let cand = format!("{prefix}-{}", random_hex(2));
            if self.ops_dir.as_os_str().is_empty() || !self.op_path(&cand).exists() {
                return cand;
            }
        }
        format!("{prefix}-{}", random_hex(4))
    }

    fn save_op(&self, op: &OpRecord) -> Result<(), String> {
        if self.ops_dir.as_os_str().is_empty() {
            return Ok(());
        }
        let encoded = format!("{}\n", json::to_string(&op.to_value()));
        atomic_write_private(&self.op_path(&op.id), encoded.as_bytes())
    }

    fn load_op(&self, id: &str) -> Option<OpRecord> {
        if self.ops_dir.as_os_str().is_empty() {
            return None;
        }
        let raw = fs::read_to_string(self.op_path(id)).ok()?;
        OpRecord::from_json(&raw)
    }
}

enum StartPromptErr {
    Cancelled,
    Exited,
    Other(String),
}

pub fn resolve_main_start_profile(
    cfg: &Config,
    cli: &str,
    profile_name: &str,
) -> Result<Profile, HubError> {
    let cli = cli.trim();
    let profile_name = profile_name.trim();
    let kinds_list = config::MAIN_KINDS.join(", ");

    let main_profile = |p: &Profile| {
        if config::MAIN_KINDS.contains(&p.kind.as_str()) {
            Ok(p.clone())
        } else {
            Err(HubError::refused(format!("{} is a subagent-only profile", p.name)))
        }
    };

    if !profile_name.is_empty() {
        if let Some(p) = cfg.profiles.get(profile_name) {
            return main_profile(p);
        }
        if !cfg.profile_order.is_empty() {
            return Err(HubError::refused(format!(
                "unknown profile {profile_name:?}; profiles in agents.json: {}; or use cli with one of {kinds_list}",
                cfg.profile_order.join(", ")
            )));
        }
        return Err(HubError::refused(format!(
            "unknown profile {profile_name:?}; no profiles defined in agents.json; use cli with one of {kinds_list}"
        )));
    }
    if !cli.is_empty() {
        if config::MAIN_KINDS.contains(&cli) {
            if let Some(m) = cfg.mains.get(cli) {
                return Ok(m.clone());
            }
            return Ok(Profile {
                name: cli.to_string(),
                kind: cli.to_string(),
                args: Vec::new(),
                after_start: Vec::new(),
                use_note: String::new(),
            });
        }
        if let Some(p) = cfg.profiles.get(cli) {
            return main_profile(p);
        }
        if !cfg.profile_order.is_empty() {
            return Err(HubError::refused(format!(
                "unknown CLI or profile {cli:?}; use cli with one of {kinds_list}, or a profile in agents.json: {}",
                cfg.profile_order.join(", ")
            )));
        }
        return Err(HubError::refused(format!(
            "unknown CLI or profile {cli:?}; use cli with one of {kinds_list}"
        )));
    }
    Err(HubError::refused(format!(
        "provide cli (one of {kinds_list}) or profile"
    )))
}

fn resolve_start_dir(dir: &str, base_cwd: &str) -> Result<String, HubError> {
    let mut d = dir.trim().to_string();
    if d.is_empty() {
        d = base_cwd.trim().to_string();
    }
    if d.is_empty() {
        let wd = env::current_dir()
            .map_err(|e| HubError::Internal(format!("resolve folder: {e}")))?;
        d = wd.to_string_lossy().into_owned();
    }
    if d == "~" || d.starts_with("~/") || d.starts_with("~\\") {
        if let Ok(home) = paths::home_dir() {
            if d == "~" {
                d = home.to_string_lossy().into_owned();
            } else {
                d = home.join(&d[2..]).to_string_lossy().into_owned();
            }
        }
    }
    let p = Path::new(&d);
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else if !base_cwd.is_empty() {
        Path::new(base_cwd).join(p)
    } else {
        env::current_dir()
            .map_err(|e| HubError::refused(format!("invalid folder {dir:?}: {e}")))?
            .join(p)
    };
    match fs::metadata(&abs) {
        Ok(m) if m.is_dir() => {}
        _ => {
            return Err(HubError::refused(format!(
                "no such directory {}",
                abs.display()
            )));
        }
    }
    let final_path = fs::canonicalize(&abs).unwrap_or(abs);
    Ok(final_path.to_string_lossy().into_owned())
}

fn strip_machine_prefix(id: &str) -> &str {
    let id = id.trim();
    match id.split_once('/') {
        Some((_, after)) if !after.is_empty() => after,
        _ => id,
    }
}

fn find_space_for_terminal(terms: &BTreeMap<String, TermRecord>, start_addr: &str) -> Option<String> {
    let mut visited = BTreeSet::new();
    let mut addr = start_addr;
    for _ in 0..16 {
        if addr.is_empty() || !visited.insert(addr) {
            break;
        }
        let rec = terms.get(addr)?;
        if let Some(raw_sp) = rec.labels.get(LABEL_HERDR_SPACE) {
            let sp = strip_machine_prefix(raw_sp);
            if !sp.is_empty() {
                return Some(sp.to_string());
            }
        }
        addr = rec.parent.as_str();
    }
    None
}

fn same_path(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    let pa = fs::canonicalize(a).unwrap_or_else(|_| PathBuf::from(a));
    let pb = fs::canonicalize(b).unwrap_or_else(|_| PathBuf::from(b));
    pa == pb
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_main_start_profile_lists_configured_profiles_on_refusal() {
        let mut cfg = Config {
            source: PathBuf::new(),
            limits: config::Limits {
                max_children: 4,
                max_subagents: 10,
            },
            mains: BTreeMap::new(),
            profiles: BTreeMap::new(),
            profile_order: vec!["claude".into(), "codex-xhigh".into()],
        };
        cfg.profiles.insert(
            "claude".into(),
            Profile {
                name: "claude".into(),
                kind: "claude".into(),
                args: vec!["--permission-mode".into(), "auto".into()],
                after_start: vec![],
                use_note: "general".into(),
            },
        );
        cfg.profiles.insert(
            "codex-xhigh".into(),
            Profile {
                name: "codex-xhigh".into(),
                kind: "codex".into(),
                args: vec![],
                after_start: vec![],
                use_note: "deep".into(),
            },
        );

        let err = match resolve_main_start_profile(&cfg, "", "bogus") {
            Err(HubError::Refused(m)) => m,
            _ => panic!("expected refused"),
        };
        assert!(err.contains("claude, codex-xhigh"), "got: {err}");
        assert!(err.contains("agents.json"), "got: {err}");

        let ok_cli = resolve_main_start_profile(&cfg, "claude", "").unwrap();
        assert_eq!(ok_cli.kind, "claude");
        let ok_prof = resolve_main_start_profile(&cfg, "", "codex-xhigh").unwrap();
        assert_eq!(ok_prof.kind, "codex");
    }

    #[test]
    fn strip_machine_prefix_and_space_walk() {
        assert_eq!(strip_machine_prefix("m1/sp1234"), "sp1234");
        assert_eq!(strip_machine_prefix("sp1234"), "sp1234");

        let mut parent_labels = BTreeMap::new();
        parent_labels.insert(LABEL_HERDR_SPACE.into(), "host/sp99".into());
        let mut terms = BTreeMap::new();
        terms.insert(
            "t1".into(),
            TermRecord {
                address: "t1".into(),
                labels: parent_labels,
                ..Default::default()
            },
        );
        terms.insert(
            "t2".into(),
            TermRecord {
                address: "t2".into(),
                parent: "t1".into(),
                ..Default::default()
            },
        );
        assert_eq!(find_space_for_terminal(&terms, "t2"), Some("sp99".into()));
    }

    #[test]
    fn ambiguous_agent_id_asks_for_address() {
        use crate::backend::{Backend, BackendError, Event};
        use std::sync::atomic::AtomicBool;
        use std::sync::Mutex;

        struct DupBackend(Mutex<BTreeMap<String, TermRecord>>);
        impl Backend for DupBackend {
            fn list_detailed(&self) -> Result<Vec<TermRecord>, BackendError> {
                Ok(self.0.lock().unwrap().values().cloned().collect())
            }
            fn get(&self, addr: &str) -> Result<TermRecord, BackendError> {
                self.0
                    .lock()
                    .unwrap()
                    .get(addr)
                    .cloned()
                    .ok_or_else(|| BackendError::NotFound(addr.into()))
            }
            fn set_labels(&self, _: &str, _: &BTreeMap<String, String>) -> Result<(), BackendError> {
                Ok(())
            }
            fn read(&self, _: &str, _: usize) -> Result<String, BackendError> {
                Ok(String::new())
            }
            fn read_ansi(&self, _: &str) -> Result<String, BackendError> {
                Ok(String::new())
            }
            fn send(&self, _: &str, _: &str, _: &str) -> Result<(), BackendError> {
                Ok(())
            }
            fn send_force(&self, _: &str, _: &str) -> Result<(), BackendError> {
                Ok(())
            }
            fn keys(&self, _: &str, _: &[&str]) -> Result<(), BackendError> {
                Ok(())
            }
            fn interrupt(&self, _: &str) -> Result<(), BackendError> {
                Ok(())
            }
            fn kill(&self, _: &str) -> Result<(), BackendError> {
                Ok(())
            }
            fn remove(&self, _: &str) -> Result<(), BackendError> {
                Ok(())
            }
            fn run(&self, _: &RunOptions) -> Result<TermRecord, BackendError> {
                Err(BackendError::Other("unused".into()))
            }
            fn watch_events(
                &self,
                _: Arc<AtomicBool>,
                _: Arc<dyn Fn(Event) + Send + Sync>,
            ) -> Result<(), BackendError> {
                Ok(())
            }
        }

        let mut lbl = BTreeMap::new();
        lbl.insert(LABEL_ID.into(), "app-claude".into());
        lbl.insert(LABEL_TIER.into(), "main".into());
        lbl.insert(LABEL_KIND.into(), "claude".into());
        lbl.insert(LABEL_PROJECT.into(), "/tmp/app".into());

        let mut map = BTreeMap::new();
        map.insert(
            "t1".into(),
            TermRecord {
                backend: KIND_HC.into(),
                address: "t1".into(),
                raw_address: "t1".into(),
                state: "live".into(),
                reported: true,
                has_status: true,
                status_app: "claude-code".into(),
                status_state: "idle".into(),
                labels: lbl.clone(),
                ..Default::default()
            },
        );
        let h_addr = format_herdr_addr("dev", "w1:p1");
        map.insert(
            h_addr.clone(),
            TermRecord {
                backend: KIND_HERDR.into(),
                session: "dev".into(),
                address: h_addr.clone(),
                raw_address: "w1:p1".into(),
                state: "live".into(),
                reported: true,
                has_status: true,
                status_app: "claude".into(),
                status_state: "idle".into(),
                labels: lbl,
                ..Default::default()
            },
        );

        let stop = Arc::new(AtomicBool::new(false));
        let hub = Hub::new(
            Arc::new(DupBackend(Mutex::new(map))),
            PathBuf::new(),
            PathBuf::new(),
            PathBuf::new(),
            PathBuf::new(),
            PathBuf::new(),
            PathBuf::new(),
            stop,
            Arc::new(|_| {}),
        );
        hub.sync_and_adopt().unwrap();

        match hub.resolve_agent_by_id_or_addr("app-claude") {
            Err(HubError::Refused(m)) => {
                assert!(m.contains("several agents are named"), "got: {m}");
                assert!(m.contains("give the address instead"), "got: {m}");
                assert!(m.contains("t1 in herdr-app"), "got: {m}");
                assert!(m.contains("herdr:dev:w1:p1 in herdr:dev"), "got: {m}");
            }
            _ => panic!("expected ambiguous refusal"),
        }
        assert_eq!(
            hub.resolve_agent_by_id_or_addr(&h_addr).unwrap().terminal,
            h_addr
        );
    }
}
