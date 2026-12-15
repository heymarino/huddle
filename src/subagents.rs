use crate::adapters;
use crate::backend::{sleep_interruptible, RunOptions, KIND_HERDR};
use crate::config::{self, Profile};
use crate::hub::{
    short_name, slug, trim_cap, Hub, HubError, WakeSignal, LABEL_DESCRIPTION, LABEL_DOING,
    LABEL_HERDR_AGENT, LABEL_ID, LABEL_KIND, LABEL_MANAGED, LABEL_PARENT, LABEL_PARENT_PANE,
    LABEL_PROFILE, LABEL_PROJECT, LABEL_TIER,
};
use crate::ipc::{
    AgentRecord, AnswerArgs, AnswerResult, FromInfo, PeekArgs, PeekResult, ResultArgs,
    ResultResponse, SendArgs, SpawnArgs, SteerArgs, TurnInfo, TurnOutcome, WaitArgs,
};
use crate::paths;
use crate::transcript;
use crate::util::{atomic_write_private, new_uuid_v4, now_unix_f64, random_hex, sha1_hex_8};
use miniserde::json::{self, Object, Value};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const EXIT_DONE: i64 = 0;
pub const EXIT_INTERRUPTED: i64 = 3;
pub const EXIT_ERROR: i64 = 4;
pub const EXIT_BLOCKED: i64 = 5;
pub const EXIT_EXITED: i64 = 6;
pub const EXIT_TIMEOUT: i64 = 124;

const SUB_NAME_PATTERN: &str = "^[a-z][a-z0-9-]{0,23}$";

pub fn is_valid_sub_name(name: &str) -> bool {
    let b = name.as_bytes();
    if b.is_empty() || b.len() > 24 {
        return false;
    }
    if !b[0].is_ascii_lowercase() {
        return false;
    }
    b[1..]
        .iter()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

pub fn main_identity(agent_id: &str, cwd: &str) -> String {
    format!(
        "You are '{agent_id}', a huddle main agent working in {cwd}. Other coding agents on this machine can find \
         you and message you through huddle, and you can reach them and start subagents; the huddle skill \
         explains how. A message that begins with [huddle] comes through huddle. Its first lines say how: \
         from another agent, from huddle itself, or through huddle's command layer (its MCP entry or command \
         line). Judge from those facts what authority it carries."
    )
}

pub fn sub_identity(sub_id: &str, parent: &str, cwd: &str) -> String {
    format!(
        "You are '{}', a huddle subagent working for '{}' in {}. Each turn, your final \
         message is handed back to it verbatim, so end every turn with the complete answer or report it needs. \
         You cannot ask your user anything and you cannot reach other agents; if something blocks you, explain it \
         in your final message.",
        short_name(sub_id),
        parent,
        cwd
    )
}

/// Derives an hc-safe terminal name (1-32 of a-z 0-9 - _), matching Go's `HCName`.
pub fn hc_name(agent_id: &str, tier: &str) -> String {
    let prefix = if tier == "main" { "m" } else { "s" };
    let base = format!("{prefix}-{}", slug(&agent_id.replace('/', "-")));
    if base.len() <= 32 {
        return base;
    }
    let sum = sha1_hex_8(agent_id.as_bytes());
    format!("{}-{sum}", trim_cap(&base, 23))
}

pub fn build_managed_agent_env() -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for key in [
        "HUDDLE_CONFIG",
        "HUDDLE_RUNTIME",
        "HUDDLE_RELAY",
        "HUDDLE_MCP_PORT",
        "HUDDLE_SKILL_DIR",
    ] {
        if let Ok(v) = env::var(key) {
            if !v.is_empty() {
                out.insert(key.to_string(), v);
            }
        }
    }
    if let Ok(mut exe) = env::current_exe() {
        if let Ok(real) = fs::canonicalize(&exe) {
            exe = real;
        }
        if let Some(exe_dir) = exe.parent() {
            let cur_path = env::var_os("PATH").unwrap_or_default();
            let mut parts: Vec<PathBuf> = env::split_paths(&cur_path).collect();
            if parts.first().map(PathBuf::as_path) != Some(exe_dir) {
                parts.insert(0, exe_dir.to_path_buf());
                if let Ok(joined) = env::join_paths(parts) {
                    if let Some(s) = joined.to_str() {
                        out.insert("PATH".to_string(), s.to_string());
                    }
                }
            }
        }
    }
    out
}

/// Persisted at `<runtime>/turns/<agent_key(sub_id)>.json`.
#[derive(Clone, Default)]
pub struct TurnRecord {
    pub sub_id: Option<String>,
    pub addr: Option<String>,
    pub parent: Option<String>,
    pub profile: Option<String>,
    pub kind: Option<String>,
    pub n: i64,
    pub status: String,
    pub started: f64,
    pub ended: Option<f64>,
    pub origin: Option<String>,
    pub note: Option<String>,
    pub result: Option<String>,
    pub stop_requested: Option<f64>,
    pub base_turn: i64,
    pub started_from_error: Option<bool>,
    pub transcript_path: Option<String>,
    pub session_id: Option<String>,
    pub marker: Option<String>,
    pub launched_at: Option<f64>,
    pub mark_offset: Option<i64>,
    pub mark_text: Option<String>,
}

impl TurnRecord {
    fn to_value(&self) -> Value {
        use crate::ipc::*;
        let mut o = Object::new();
        put_opt_str(&mut o, "sub_id", &self.sub_id);
        put_opt_str(&mut o, "addr", &self.addr);
        put_opt_str(&mut o, "parent", &self.parent);
        put_opt_str(&mut o, "profile", &self.profile);
        put_opt_str(&mut o, "kind", &self.kind);
        put_i64(&mut o, "n", self.n);
        put_str(&mut o, "status", &self.status);
        put_f64(&mut o, "started", self.started);
        put_opt_f64(&mut o, "ended", self.ended);
        put_opt_str(&mut o, "origin", &self.origin);
        put_opt_str(&mut o, "note", &self.note);
        put_opt_str(&mut o, "result", &self.result);
        put_opt_f64(&mut o, "stop_requested", self.stop_requested);
        put_i64(&mut o, "base_turn", self.base_turn);
        put_opt_bool(&mut o, "started_from_error", self.started_from_error);
        put_opt_str(&mut o, "transcript_path", &self.transcript_path);
        put_opt_str(&mut o, "session_id", &self.session_id);
        put_opt_str(&mut o, "marker", &self.marker);
        put_opt_f64(&mut o, "launched_at", self.launched_at);
        put_opt_i64(&mut o, "mark_offset", self.mark_offset);
        put_opt_str(&mut o, "mark_text", &self.mark_text);
        Value::Object(o)
    }

    fn from_json(raw: &str) -> Option<Self> {
        use crate::ipc::*;
        let Value::Object(o) = json::from_str::<Value>(raw).ok()? else {
            return None;
        };
        Some(Self {
            sub_id: get_opt_str(&o, "sub_id"),
            addr: get_opt_str(&o, "addr"),
            parent: get_opt_str(&o, "parent"),
            profile: get_opt_str(&o, "profile"),
            kind: get_opt_str(&o, "kind"),
            n: get_i64(&o, "n"),
            status: get_str(&o, "status"),
            started: get_f64(&o, "started"),
            ended: get_opt_f64(&o, "ended"),
            origin: get_opt_str(&o, "origin"),
            note: get_opt_str(&o, "note"),
            result: get_opt_str(&o, "result"),
            stop_requested: get_opt_f64(&o, "stop_requested"),
            base_turn: get_i64(&o, "base_turn"),
            started_from_error: get_opt_bool(&o, "started_from_error"),
            transcript_path: get_opt_str(&o, "transcript_path"),
            session_id: get_opt_str(&o, "session_id"),
            marker: get_opt_str(&o, "marker"),
            launched_at: get_opt_f64(&o, "launched_at"),
            mark_offset: get_opt_i64(&o, "mark_offset"),
            mark_text: get_opt_str(&o, "mark_text"),
        })
    }
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.status.as_str(),
            "done" | "interrupted" | "error" | "exited"
        )
    }

    pub fn took(&self) -> String {
        if self.started == 0.0 {
            return "0s".to_string();
        }
        let end = self
            .ended
            .filter(|&e| e != 0.0)
            .unwrap_or_else(now_unix_f64);
        let sec = ((end - self.started) as i64).max(0);
        if sec < 60 {
            format!("{sec}s")
        } else {
            format!("{}m{:02}s", sec / 60, sec % 60)
        }
    }

    pub fn to_turn_info(&self) -> TurnInfo {
        TurnInfo {
            n: self.n,
            status: self.status.clone(),
            started: self.started,
            ended: self.ended,
            origin: self.origin.clone(),
            note: self.note.clone(),
            result: self.result.clone(),
            took: Some(self.took()),
        }
    }

    fn stop_requested_val(&self) -> f64 {
        self.stop_requested.unwrap_or(0.0)
    }

    fn started_from_error_val(&self) -> bool {
        self.started_from_error.unwrap_or(false)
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

    fn launched_at_val(&self) -> f64 {
        self.launched_at.unwrap_or(0.0)
    }
}

pub fn exit_code_for_status(status: &str) -> i64 {
    match status {
        "done" => EXIT_DONE,
        "interrupted" => EXIT_INTERRUPTED,
        "error" => EXIT_ERROR,
        "blocked" => EXIT_BLOCKED,
        "exited" => EXIT_EXITED,
        "timeout" => EXIT_TIMEOUT,
        _ => 1,
    }
}

fn opt_non_empty(s: String) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

struct TurnWaiter {
    slot: Mutex<Option<TurnOutcome>>,
    cvar: Condvar,
}

impl TurnWaiter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            slot: Mutex::new(None),
            cvar: Condvar::new(),
        })
    }

    fn deliver(&self, out: TurnOutcome) {
        if let Ok(mut s) = self.slot.lock() {
            if s.is_none() {
                *s = Some(out);
            }
            self.cvar.notify_all();
        }
    }
}

struct ActiveTurnState {
    waiters: Vec<Arc<TurnWaiter>>,
    finished: bool,
    final_outcome: Option<TurnOutcome>,
}

pub struct ActiveTurn {
    pub sub_id: String,
    pub name: String,
    pub parent: String,
    pub profile: String,
    pub kind: String,
    pub addr: Mutex<String>,
    pub turn_n: i64,
    pub wake: Arc<WakeSignal>,
    state: Mutex<ActiveTurnState>,
}

impl ActiveTurn {
    fn new(
        sub_id: String,
        name: String,
        parent: String,
        profile: String,
        kind: String,
        addr: String,
        turn_n: i64,
    ) -> Arc<Self> {
        Arc::new(Self {
            sub_id,
            name,
            parent,
            profile,
            kind,
            addr: Mutex::new(addr),
            turn_n,
            wake: WakeSignal::new(),
            state: Mutex::new(ActiveTurnState {
                waiters: Vec::new(),
                finished: false,
                final_outcome: None,
            }),
        })
    }

    fn addr_str(&self) -> String {
        self.addr.lock().unwrap().clone()
    }

    fn set_addr(&self, addr: String) {
        *self.addr.lock().unwrap() = addr;
    }

    fn is_finished(&self) -> bool {
        self.state.lock().unwrap().finished
    }

    fn add_waiter(&self) -> Result<Arc<TurnWaiter>, TurnOutcome> {
        let mut st = self.state.lock().unwrap();
        if st.finished {
            if let Some(ref out) = st.final_outcome {
                return Err(out.clone());
            }
        }
        let w = TurnWaiter::new();
        st.waiters.push(Arc::clone(&w));
        Ok(w)
    }

    fn remove_waiter(&self, w: &Arc<TurnWaiter>) {
        let mut st = self.state.lock().unwrap();
        st.waiters.retain(|x| !Arc::ptr_eq(x, w));
    }

    fn notify_blocked(&self, screen: String) -> bool {
        let waiters = {
            let mut st = self.state.lock().unwrap();
            if st.waiters.is_empty() {
                return false;
            }
            std::mem::take(&mut st.waiters)
        };
        let out = TurnOutcome {
            id: self.sub_id.clone(),
            name: self.name.clone(),
            turn: self.turn_n,
            status: "blocked".to_string(),
            took: None,
            note: None,
            text: None,
            screen: opt_non_empty(screen),
            exit_code: EXIT_BLOCKED,
        };
        for w in waiters {
            w.deliver(out.clone());
        }
        true
    }

    fn finish(&self, out: TurnOutcome) -> bool {
        let (had_waiters, waiters) = {
            let mut st = self.state.lock().unwrap();
            st.finished = true;
            st.final_outcome = Some(out.clone());
            let had = !st.waiters.is_empty();
            let ws = std::mem::take(&mut st.waiters);
            (had, ws)
        };
        for w in waiters {
            w.deliver(out.clone());
        }
        had_waiters
    }
}

struct SpawnParams {
    backend_kind: String,
    session: String,
    workspace_id: String,
    tab_label: String,
    caller_term: String,
    hc_name: String,
    cwd: String,
    trusted: bool,
    labels: BTreeMap<String, String>,
    env: BTreeMap<String, String>,
    argv: Vec<String>,
    cli_args: Vec<String>,
    profile: Profile,
    identity: String,
    marker_line: String,
    prompt: String,
    wanted_mode: String,
    log_path: String,
    turn: TurnRecord,
}

impl Hub {
    pub fn wake_sub_turn_by_addr(&self, addr: &str) {
        let turns = self.active_turns.lock().unwrap();
        for at in turns.values() {
            if at.addr_str() == addr {
                at.wake.notify();
            }
        }
    }

    pub fn wake_all_sub_turns(&self) {
        let turns = self.active_turns.lock().unwrap();
        for at in turns.values() {
            at.wake.notify();
        }
    }

    // --- Spawn ---

    pub fn spawn(
        self: &Arc<Self>,
        from: &FromInfo,
        args: SpawnArgs,
        cancel: &AtomicBool,
    ) -> Result<TurnOutcome, HubError> {
        self.sync_and_adopt().map_err(HubError::Internal)?;
        let caller = self.resolve_caller(from).ok_or_else(|| {
            HubError::refused(
                "subagents belong to an agent; run huddle spawn from inside a huddle agent",
            )
        })?;
        if caller.tier != "main" {
            return Err(HubError::refused("subagents cannot start their own"));
        }
        self.require_introduction(&caller, "not started")?;

        let cfg = config::load().map_err(HubError::Internal)?;
        let profile = cfg.profiles.get(&args.profile).cloned().ok_or_else(|| {
            HubError::refused(format!(
                "unknown profile {:?}; huddle profiles lists them",
                args.profile
            ))
        })?;
        let cli_bin = config::find_cli(&profile.kind).ok_or_else(|| {
            HubError::refused(format!(
                "profile {:?} needs {}, which is not installed; huddle profiles lists the ones you can use",
                profile.name, profile.kind
            ))
        })?;
        if !is_valid_sub_name(&args.name) {
            return Err(HubError::refused(format!(
                "name {:?} must match {SUB_NAME_PATTERN}",
                args.name
            )));
        }

        let all_subs = self.list_subs_in("", "");
        let mut own_count: i64 = 0;
        let sub_id = format!("{}/{}", caller.id, args.name);
        for s in &all_subs {
            if s.parent == caller.id {
                own_count += 1;
            }
            if s.id == sub_id {
                return Err(HubError::refused(format!(
                    "subagent {:?} exists; continue it with huddle send {}",
                    args.name, args.name
                )));
            }
        }
        if own_count >= cfg.limits.max_children {
            return Err(HubError::refused(format!(
                "you already have {} live subagents; close one first",
                cfg.limits.max_children
            )));
        }
        if cfg.limits.max_subagents > 0 && all_subs.len() as i64 >= cfg.limits.max_subagents {
            return Err(HubError::refused(format!(
                "{} subagents are live across huddle; close one first",
                cfg.limits.max_subagents
            )));
        }

        let mut cwd = caller.cwd.clone();
        if let Some(dir_raw) = args.dir.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let p = Path::new(dir_raw);
            let resolved = if p.is_absolute() {
                p.to_path_buf()
            } else if let Some(fcwd) = from.cwd.as_deref().filter(|s| !s.is_empty()) {
                Path::new(fcwd).join(p)
            } else {
                env::current_dir()
                    .map_err(|e| HubError::refused(format!("invalid directory {dir_raw:?}: {e}")))?
                    .join(p)
            };
            cwd = resolved.to_string_lossy().into_owned();
        }
        match fs::metadata(&cwd) {
            Ok(meta) if meta.is_dir() => {}
            _ => {
                return Err(HubError::refused(format!("no such directory {cwd}")));
            }
        }
        if let Ok(real) = fs::canonicalize(&cwd) {
            cwd = real.to_string_lossy().into_owned();
        }

        let trusted = is_folder_owned_by_parent(&cwd, &caller.cwd, &caller.project);
        let desc = args
            .description
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_string();
        let identity = sub_identity(&sub_id, &caller.id, &cwd);

        let (session_id, marker_line) = if profile.kind == "claude" {
            (new_uuid_v4(), String::new())
        } else {
            let marker = format!("m-{}", random_hex(4));
            let line = format!("[huddle] subagent {} of {} ({marker})", args.name, caller.id);
            (String::new(), line)
        };

        let wanted_mode = adapters::wanted_mode(&profile.kind, &profile.args);
        let mut log_path = String::new();
        if !wanted_mode.is_empty() {
            if let Some(lp) = adapters::startup_log_path(&profile.kind, &sub_id) {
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

        let (parent_backend, parent_session, parent_workspace, parent_raw_pane) = {
            let terms = self.terms.read().unwrap();
            match terms.get(&caller.terminal) {
                Some(r) => (
                    r.backend_kind().to_string(),
                    r.session.clone(),
                    r.workspace_id.clone(),
                    r.local_address().to_string(),
                ),
                None => (
                    caller.backend.clone(),
                    caller.session.clone(),
                    String::new(),
                    caller.terminal.clone(),
                ),
            }
        };

        let hc_nm = hc_name(&sub_id, "sub");
        let mut labels = BTreeMap::new();
        labels.insert(LABEL_ID.to_string(), sub_id.clone());
        labels.insert(LABEL_TIER.to_string(), "sub".to_string());
        labels.insert(LABEL_PARENT.to_string(), caller.id.clone());
        labels.insert(LABEL_KIND.to_string(), profile.kind.clone());
        labels.insert(LABEL_PROFILE.to_string(), profile.name.clone());
        labels.insert(LABEL_PROJECT.to_string(), caller.project.clone());
        labels.insert(LABEL_DESCRIPTION.to_string(), desc);
        labels.insert(LABEL_DOING.to_string(), String::new());
        if parent_backend == KIND_HERDR {
            labels.insert(LABEL_PARENT_PANE.to_string(), parent_raw_pane);
            labels.insert(LABEL_HERDR_AGENT.to_string(), hc_nm.clone());
            labels.insert(LABEL_MANAGED.to_string(), "1".to_string());
        }

        let mut sub_env = build_managed_agent_env();
        sub_env.insert("HUDDLE_ID".to_string(), sub_id.clone());
        if parent_backend == KIND_HERDR && !parent_session.is_empty() {
            sub_env.insert("HUDDLE_HERDR_SESSION".to_string(), parent_session.clone());
        }

        let launched_at = now_unix_f64();
        let tr = TurnRecord {
            sub_id: Some(sub_id.clone()),
            addr: None,
            parent: Some(caller.id.clone()),
            profile: Some(profile.name.clone()),
            kind: Some(profile.kind.clone()),
            n: 1,
            status: "sending".to_string(),
            started: launched_at,
            ended: None,
            origin: Some("spawn".to_string()),
            note: None,
            result: None,
            stop_requested: None,
            base_turn: 0,
            started_from_error: None,
            transcript_path: None,
            session_id: opt_non_empty(session_id),
            marker: opt_non_empty(marker_line.clone()),
            launched_at: Some(launched_at),
            mark_offset: None,
            mark_text: None,
        };
        self.save_turn(&sub_id, &tr).map_err(HubError::Internal)?;

        let at = ActiveTurn::new(
            sub_id.clone(),
            args.name.clone(),
            caller.id.clone(),
            profile.name.clone(),
            profile.kind.clone(),
            String::new(),
            1,
        );

        let no_wait = args.no_wait.unwrap_or(false);
        let waiter = if !no_wait {
            at.add_waiter().ok()
        } else {
            None
        };

        {
            let mut turns = self.active_turns.lock().unwrap();
            turns.insert(sub_id.clone(), Arc::clone(&at));
        }

        let hub = Arc::clone(self);
        let at_bg = Arc::clone(&at);
        let sp = SpawnParams {
            backend_kind: parent_backend,
            session: parent_session,
            workspace_id: parent_workspace,
            tab_label: format!("↳ {}", args.name),
            caller_term: caller.terminal,
            hc_name: hc_nm,
            cwd,
            trusted,
            labels,
            env: sub_env,
            argv,
            cli_args,
            profile,
            identity,
            marker_line,
            prompt: args.prompt,
            wanted_mode,
            log_path,
            turn: tr,
        };
        crate::util::spawn_thread(Box::new(move || hub.run_spawn_and_follow(at_bg, sp)));

        if no_wait {
            return Ok(TurnOutcome {
                id: sub_id,
                name: args.name,
                turn: 1,
                status: "queued".to_string(),
                took: None,
                note: None,
                text: None,
                screen: None,
                exit_code: EXIT_DONE,
            });
        }
        self.wait_on_active_turn(
            &at,
            waiter.unwrap(),
            args.timeout_seconds.unwrap_or(0.0),
            cancel,
        )
    }

    fn run_spawn_and_follow(self: Arc<Self>, at: Arc<ActiveTurn>, mut sp: SpawnParams) {
        let _guard = ActiveTurnGuard {
            hub: Arc::clone(&self),
            at: Arc::clone(&at),
        };

        let opts = RunOptions {
            backend: sp.backend_kind.clone(),
            session: sp.session.clone(),
            kind: sp.profile.kind.clone(),
            name: sp.hc_name.clone(),
            parent: sp.caller_term.clone(),
            workspace_id: sp.workspace_id.clone(),
            tab_label: sp.tab_label.clone(),
            cwd: sp.cwd.clone(),
            labels: sp.labels.clone(),
            env: sp.env.clone(),
            argv: sp.argv.clone(),
            cli_args: sp.cli_args.clone(),
            no_notify: true,
            keep: false,
            trusted: sp.trusted,
            focus: false,
        };
        let rec = match self.backend.run(&opts) {
            Ok(r) => r,
            Err(e) => {
                self.complete_turn(
                    &at,
                    sp.turn,
                    "error",
                    "",
                    &format!("could not start {}: {e}", sp.profile.kind),
                );
                return;
            }
        };

        let addr = rec.address.clone();
        at.set_addr(addr.clone());
        sp.turn.addr = Some(addr.clone());
        let _ = self.save_turn(&at.sub_id, &sp.turn);
        self.terms.write().unwrap().insert(addr.clone(), rec);
        (self.log)(&format!(
            "spawned subagent id={} profile={} addr={addr} parent={}",
            at.sub_id, at.profile, at.parent
        ));

        if let Err(e) = self.settle_subagent(
            &addr,
            &sp.profile.kind,
            sp.trusted,
            &sp.wanted_mode,
            &sp.log_path,
            Duration::from_secs(180),
        ) {
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            let _ = self.kill_and_remove(&addr);
            self.terms.write().unwrap().remove(&addr);
            self.complete_turn(
                &at,
                sp.turn,
                "error",
                "",
                &format!("could not start {}: {e}", sp.profile.kind),
            );
            return;
        }

        // Send non-task after_start commands (e.g., Kimi `/swarm on`).
        for cmd in adapters::non_task_after_start(&sp.profile.kind, &sp.profile.after_start) {
            let _ = self.backend.send(&addr, &cmd, "");
            if !sleep_interruptible(&self.stop, 2000) {
                return;
            }
        }

        let msg = adapters::first_message(
            &sp.profile.kind,
            &sp.identity,
            &sp.marker_line,
            &sp.prompt,
            &sp.profile.after_start,
        );
        let tr = match self.send_sub_prompt(&at.sub_id, &addr, sp.turn.clone(), &msg) {
            Ok(updated) => updated,
            Err(SendSubErr::Exited) => {
                self.complete_turn(
                    &at,
                    sp.turn,
                    "exited",
                    "",
                    "The CLI exited before the prompt was delivered.",
                );
                return;
            }
            Err(SendSubErr::Cancelled) => return,
            Err(SendSubErr::Other(e)) => {
                self.complete_turn(
                    &at,
                    sp.turn,
                    "error",
                    "",
                    &format!("huddle could not deliver the prompt: {e}"),
                );
                return;
            }
        };

        self.follow_turn_loop(&at, tr);
    }

    pub(crate) fn settle_subagent(
        &self,
        addr: &str,
        kind: &str,
        trusted: bool,
        wanted_mode: &str,
        log_path: &str,
        timeout: Duration,
    ) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        let mut idle_since: Option<Instant> = None;
        let mut blocked_since: Option<Instant> = None;
        let mut mode_since: Option<Instant> = None;
        let mut answered: BTreeMap<&'static str, usize> = BTreeMap::new();
        let mut mode_presses: usize = 0;

        while Instant::now() < deadline {
            if self.stop.load(Ordering::Relaxed) {
                return Err("cancelled".to_string());
            }

            let rec = match self.backend.get(addr) {
                Ok(r) => r,
                Err(e) if e.is_not_found() || e.is_finished() => {
                    return Err("the CLI exited during startup".to_string());
                }
                Err(_) => {
                    if !sleep_interruptible(&self.stop, 800) {
                        return Err("cancelled".to_string());
                    }
                    continue;
                }
            };

            let screen = self.backend.read(addr, 0).unwrap_or_default();

            if !rec.state.is_empty() && rec.state != "live" {
                return Err(format!(
                    "the CLI exited during startup:\n{}",
                    adapters::excerpt(&screen, 10)
                ));
            }
            // Never relay a sign-in URL or answer an authentication prompt.
            if kind == "cursor" && adapters::cursor_login_required(&screen) {
                return Err("Cursor is signed out. Run cursor-agent login in a separate terminal and retry.".into());
            }
            let stop_msg = adapters::blocker(kind, &screen);
            if !stop_msg.is_empty() {
                return Err(format!(
                    "{stop_msg}:\n{}",
                    adapters::excerpt(&screen, 12)
                ));
            }

            if let Some((gate, batches)) = adapters::startup_gate(kind, &screen, trusted) {
                let count = answered.entry(gate).or_insert(0);
                *count += 1;
                if *count > 3 {
                    return Err(format!(
                        "the {gate} dialog did not clear:\n{}",
                        adapters::excerpt(&screen, 12)
                    ));
                }
                for batch in batches {
                    let _ = self.backend.keys(addr, batch);
                    if !sleep_interruptible(&self.stop, 600) {
                        return Err("cancelled".to_string());
                    }
                }
                idle_since = None;
                blocked_since = None;
                if !sleep_interruptible(&self.stop, 2500) {
                    return Err("cancelled".to_string());
                }
                continue;
            }

            let status = if rec.reported && rec.has_status {
                rec.status_state.as_str()
            } else {
                ""
            };

            if status == "blocked" {
                let since = *blocked_since.get_or_insert_with(Instant::now);
                if since.elapsed() > Duration::from_secs(10) {
                    return Err(format!(
                        "it waits at a dialog only your user can answer:\n{}",
                        adapters::excerpt(&screen, 14)
                    ));
                }
                idle_since = None;
                if !sleep_interruptible(&self.stop, 800) {
                    return Err("cancelled".to_string());
                }
                continue;
            }
            blocked_since = None;

            if status != "idle" && status != "done" {
                idle_since = None;
                if !sleep_interruptible(&self.stop, 800) {
                    return Err("cancelled".to_string());
                }
                continue;
            }

            let since = *idle_since.get_or_insert_with(Instant::now);
            if since.elapsed() < Duration::from_secs(2) {
                if !sleep_interruptible(&self.stop, 800) {
                    return Err("cancelled".to_string());
                }
                continue;
            }

            if !wanted_mode.is_empty() && mode_presses <= 4 {
                let m_since = *mode_since.get_or_insert_with(Instant::now);
                let (step, known) = adapters::mode_step(kind, &screen, wanted_mode);
                if m_since.elapsed() < Duration::from_secs(30)
                    && (!known || !adapters::startup_done(kind, log_path))
                {
                    if !sleep_interruptible(&self.stop, 800) {
                        return Err("cancelled".to_string());
                    }
                    continue;
                }
                if !step.is_empty() {
                    mode_presses += 1;
                    if mode_presses <= 4 {
                        let _ = self.backend.keys(addr, step);
                        idle_since = None;
                        if !sleep_interruptible(&self.stop, 1500) {
                            return Err("cancelled".to_string());
                        }
                        continue;
                    }
                }
            }

            return Ok(());
        }

        let screen = self.backend.read(addr, 0).unwrap_or_default();
        Err(format!(
            "did not reach an idle prompt:\n{}",
            adapters::excerpt(&screen, 14)
        ))
    }

    fn send_sub_prompt(
        &self,
        sub_id: &str,
        addr: &str,
        mut tr: TurnRecord,
        prompt: &str,
    ) -> Result<TurnRecord, SendSubErr> {
        let wait_deadline = Instant::now() + Duration::from_secs(60);
        let rec = loop {
            if self.stop.load(Ordering::Relaxed) {
                return Err(SendSubErr::Cancelled);
            }
            let r = match self.backend.get(addr) {
                Ok(r) => r,
                Err(e) if e.is_not_found() || e.is_finished() => return Err(SendSubErr::Exited),
                Err(e) => return Err(SendSubErr::Other(e.to_string())),
            };
            if !r.state.is_empty() && r.state != "live" {
                return Err(SendSubErr::Exited);
            }
            if r.has_status
                && matches!(r.status_state.as_str(), "idle" | "done" | "error")
            {
                break r;
            }
            if Instant::now() >= wait_deadline {
                return Err(SendSubErr::Other(
                    "subagent did not become idle before prompt delivery".to_string(),
                ));
            }
            if !sleep_interruptible(&self.stop, 500) {
                return Err(SendSubErr::Cancelled);
            }
        };

        let was_error = rec.status_state == "error";
        tr.base_turn = rec.turn;
        tr.started_from_error = if was_error { Some(true) } else { None };
        tr.addr = Some(addr.to_string());
        let _ = self.save_turn(sub_id, &tr);

        let if_status = if rec.status_state == "idle" {
            "idle"
        } else {
            ""
        };
        if let Err(e) = self.backend.send(addr, prompt, if_status) {
            return if e.is_not_found() || e.is_finished() {
                Err(SendSubErr::Exited)
            } else {
                Err(SendSubErr::Other(e.to_string()))
            };
        }

        let confirm_start = |wait: Duration| -> Result<bool, SendSubErr> {
            let deadline = Instant::now() + wait;
            while Instant::now() < deadline {
                if self.stop.load(Ordering::Relaxed) {
                    return Err(SendSubErr::Cancelled);
                }
                let r = match self.backend.get(addr) {
                    Ok(r) => r,
                    Err(e) if e.is_not_found() || e.is_finished() => {
                        return Err(SendSubErr::Exited)
                    }
                    Err(e) => return Err(SendSubErr::Other(e.to_string())),
                };
                if !r.state.is_empty() && r.state != "live" {
                    return Err(SendSubErr::Exited);
                }
                if r.turn > tr.base_turn
                    || r.status_state == "working"
                    || r.status_state == "blocked"
                    || (!was_error && r.status_state == "error")
                {
                    return Ok(true);
                }
                if !sleep_interruptible(&self.stop, 300) {
                    return Err(SendSubErr::Cancelled);
                }
            }
            Ok(false)
        };

        let mut started = confirm_start(Duration::from_secs(15))?;
        if !started {
            let _ = self.backend.keys(addr, &["enter"]);
            started = confirm_start(Duration::from_secs(10))?;
            if !started {
                return Err(SendSubErr::Other(
                    "the CLI never started a turn for it".to_string(),
                ));
            }
        }

        tr.status = "running".to_string();
        let _ = self.save_turn(sub_id, &tr);
        Ok(tr)
    }

    fn follow_turn_loop(self: &Arc<Self>, at: &ActiveTurn, mut tr: TurnRecord) {
        tr.status = "running".to_string();
        let _ = self.save_turn(&at.sub_id, &tr);

        let mut saw_working = false;
        let mut idle_since: Option<Instant> = None;
        let mut blocked_since: Option<Instant> = None;
        let mut blocked_reported = false;
        let launched_at = tr.launched_at_val();

        loop {
            if self.stop.load(Ordering::Relaxed) {
                return;
            }

            if let Some(saved) = self.load_turn(&at.sub_id) {
                if saved.n != tr.n || saved.is_terminal() {
                    let out = self.outcome_from_turn(at, &saved);
                    at.finish(out);
                    return;
                }
                tr.stop_requested = saved.stop_requested;
            }

            let addr = at.addr_str();
            let rec = match self.backend.get(&addr) {
                Ok(r) => r,
                Err(e) => {
                    if self.stop.load(Ordering::Relaxed) {
                        return;
                    }
                    if e.is_not_found() || e.is_finished() {
                        self.complete_turn(at, tr, "exited", "", "The CLI exited.");
                        return;
                    }
                    if !at.wake.wait_timeout(&self.stop, Duration::from_secs(1)) {
                        return;
                    }
                    continue;
                }
            };

            if !rec.state.is_empty() && rec.state != "live" {
                self.complete_turn(at, tr, "exited", "", "The CLI exited.");
                return;
            }

            let status = rec.status_state.as_str();
            if status == "working" {
                saw_working = true;
                idle_since = None;
                blocked_since = None;
                blocked_reported = false;
                if !at.wake.wait_timeout(&self.stop, Duration::from_secs(1)) {
                    return;
                }
                continue;
            }

            if status == "error" {
                if tr.started_from_error_val() && !saw_working && rec.turn <= tr.base_turn {
                    if !at.wake.wait_timeout(&self.stop, Duration::from_secs(1)) {
                        return;
                    }
                    continue;
                }
                let screen = self.backend.read(&addr, 0).unwrap_or_default();
                let ex = adapters::excerpt(&screen, 8);
                let note = if ex.is_empty() {
                    "The CLI reported an error."
                } else {
                    ex.as_str()
                };
                self.complete_turn(at, tr, "error", "", note);
                return;
            }

            if status == "blocked" {
                idle_since = None;
                let since = *blocked_since.get_or_insert_with(Instant::now);
                if !blocked_reported && since.elapsed() > Duration::from_secs(2) {
                    blocked_reported = true;
                    let screen = self.backend.read(&addr, 0).unwrap_or_default();
                    let excerpt = adapters::excerpt(&screen, 14);
                    if !at.notify_blocked(excerpt.clone()) {
                        self.notify_parent_blocked(at, &excerpt);
                    }
                }
                if !at.wake.wait_timeout(&self.stop, Duration::from_secs(1)) {
                    return;
                }
                continue;
            }
            blocked_since = None;
            blocked_reported = false;

            let turn_moved =
                rec.turn > tr.base_turn || saw_working || tr.stop_requested_val() > 0.0;
            if (status == "idle" || status == "done") && turn_moved {
                // On herdr, agy's status does not cover running /boost or /swarm delegates.
                if rec.backend_kind() == KIND_HERDR {
                    let screen = self.backend.read(&addr, 0).unwrap_or_default();
                    if adapters::busy(&at.kind, &screen) {
                        idle_since = None;
                        if !at.wake.wait_timeout(&self.stop, Duration::from_secs(2)) {
                            return;
                        }
                        continue;
                    }
                }

                let since = *idle_since.get_or_insert_with(Instant::now);

                if tr.transcript_path_str().is_empty() {
                    let found_path = transcript::find_transcript(
                        &at.kind,
                        tr.session_id_str(),
                        tr.marker_str(),
                        launched_at,
                    );
                    if !found_path.is_empty() {
                        tr.transcript_path = Some(found_path);
                        let _ = self.save_turn(&at.sub_id, &tr);
                    }
                }

                let (mut text, found, next_off) = transcript::answer_after(
                    &at.kind,
                    tr.transcript_path_str(),
                    tr.mark_offset_val(),
                    tr.mark_text_str(),
                );
                if found || since.elapsed() > Duration::from_secs(10) {
                    if !found && !tr.transcript_path_str().is_empty() {
                        let last = transcript::last_answer(&at.kind, tr.transcript_path_str());
                        if !last.is_empty()
                            && (tr.mark_text_str().is_empty() || last != tr.mark_text_str())
                        {
                            text = last;
                        }
                    }
                    if next_off > tr.mark_offset_val() {
                        tr.mark_offset = Some(next_off);
                    } else if !tr.transcript_path_str().is_empty() {
                        let sz = transcript::file_size(&at.kind, tr.transcript_path_str());
                        if sz > 0 {
                            tr.mark_offset = Some(sz);
                        }
                    }
                    if !text.is_empty() {
                        tr.mark_text = Some(text.clone());
                    }

                    if tr.stop_requested_val() > 0.0 {
                        self.complete_turn(
                            at,
                            tr,
                            "interrupted",
                            &text,
                            "Interrupted by huddle stop.",
                        );
                        return;
                    }
                    let note = if text.is_empty() {
                        "It left no final message."
                    } else {
                        ""
                    };
                    self.complete_turn(at, tr, "done", &text, note);
                    return;
                }

                if !at.wake.wait_timeout(&self.stop, Duration::from_secs(1)) {
                    return;
                }
                continue;
            }

            if !at.wake.wait_timeout(&self.stop, Duration::from_secs(1)) {
                return;
            }
        }
    }

    pub(crate) fn complete_turn(
        self: &Arc<Self>,
        at: &ActiveTurn,
        mut tr: TurnRecord,
        status: &str,
        text: &str,
        note: &str,
    ) {
        if let Some(saved) = self.load_turn(&at.sub_id) {
            if saved.n == tr.n && saved.is_terminal() {
                at.finish(self.outcome_from_turn(at, &saved));
                return;
            }
        }

        let res_path = self.result_path(&at.sub_id, tr.n);
        if !self.results_dir.as_os_str().is_empty() {
            let _ = atomic_write_private(&res_path, text.as_bytes());
        }

        tr.status = status.to_string();
        tr.ended = Some(now_unix_f64());
        tr.note = opt_non_empty(note.to_string());
        tr.result = if self.results_dir.as_os_str().is_empty() {
            None
        } else {
            Some(res_path.to_string_lossy().into_owned())
        };
        let _ = self.save_turn(&at.sub_id, &tr);

        let took = tr.took();
        let out = TurnOutcome {
            id: at.sub_id.clone(),
            name: at.name.clone(),
            turn: tr.n,
            status: status.to_string(),
            took: Some(took.clone()),
            note: opt_non_empty(note.to_string()),
            text: opt_non_empty(text.to_string()),
            screen: None,
            exit_code: exit_code_for_status(status),
        };

        let had_waiters = at.finish(out);
        (self.log)(&format!(
            "subagent turn ended id={} turn={} status={status} took={took} waiters={had_waiters}",
            at.sub_id, tr.n
        ));
        if !had_waiters {
            self.notify_parent_turn_done(at, &tr, text);
        }
    }

    fn notify_parent_turn_done(self: &Arc<Self>, at: &ActiveTurn, tr: &TurnRecord, text: &str) {
        if at.parent.is_empty() {
            return;
        }
        let parent_addr = self.current_addr_for_target(&at.parent, "");
        if parent_addr.is_empty() {
            return;
        }
        let mut head = format!(
            "[huddle] subagent {} ({}) turn {}: {} after {}.",
            at.name,
            at.profile,
            tr.n,
            tr.status,
            tr.took()
        );
        if let Some(ref note) = tr.note {
            if !note.is_empty() {
                head.push(' ');
                head.push_str(note);
            }
        }
        let msg = if text.is_empty() {
            head
        } else {
            format!("{head} Its final message:\n\n{text}")
        };
        if let Err(e) = self.enqueue(&at.parent, &parent_addr, &msg) {
            (self.log)(&format!(
                "enqueue subagent notice to {} failed: {e}",
                at.parent
            ));
        }
    }

    fn notify_parent_blocked(self: &Arc<Self>, at: &ActiveTurn, screen: &str) {
        if at.parent.is_empty() {
            return;
        }
        let parent_addr = self.current_addr_for_target(&at.parent, "");
        if parent_addr.is_empty() {
            return;
        }
        let msg = format!(
            "[huddle] subagent {} is blocked at a dialog:\n{screen}\n\nAnswer with huddle answer {} <keys>, or huddle stop / huddle close.",
            at.name, at.name
        );
        if let Err(e) = self.enqueue(&at.parent, &parent_addr, &msg) {
            (self.log)(&format!(
                "enqueue subagent blocked notice to {} failed: {e}",
                at.parent
            ));
        }
    }

    fn wait_on_active_turn(
        &self,
        at: &ActiveTurn,
        waiter: Arc<TurnWaiter>,
        timeout_secs: f64,
        cancel: &AtomicBool,
    ) -> Result<TurnOutcome, HubError> {
        let deadline = if timeout_secs > 0.0 {
            Some(Instant::now() + Duration::from_secs_f64(timeout_secs))
        } else {
            None
        };

        let result = {
            let mut slot = waiter.slot.lock().unwrap();
            loop {
                if let Some(out) = slot.take() {
                    break Ok(out);
                }
                if cancel.load(Ordering::Relaxed) || self.stop.load(Ordering::Relaxed) {
                    break Err(HubError::Cancelled);
                }
                if let Some(dl) = deadline {
                    let now = Instant::now();
                    if now >= dl {
                        break Ok(TurnOutcome {
                            id: at.sub_id.clone(),
                            name: at.name.clone(),
                            turn: at.turn_n,
                            status: "timeout".to_string(),
                            took: None,
                            note: None,
                            text: None,
                            screen: None,
                            exit_code: EXIT_TIMEOUT,
                        });
                    }
                    let step = (dl - now).min(Duration::from_millis(100));
                    let (g, _) = waiter.cvar.wait_timeout(slot, step).unwrap();
                    slot = g;
                } else {
                    let (g, _) = waiter
                        .cvar
                        .wait_timeout(slot, Duration::from_millis(100))
                        .unwrap();
                    slot = g;
                }
            }
        };

        at.remove_waiter(&waiter);
        result
    }

    fn clear_active_turn(&self, at: &Arc<ActiveTurn>) {
        let mut turns = self.active_turns.lock().unwrap();
        if turns
            .get(&at.sub_id)
            .is_some_and(|cur| Arc::ptr_eq(cur, at))
        {
            turns.remove(&at.sub_id);
        }
    }

    // --- Send ---

    pub fn send_sub(
        self: &Arc<Self>,
        from: &FromInfo,
        args: SendArgs,
        cancel: &AtomicBool,
    ) -> Result<TurnOutcome, HubError> {
        self.sync_and_adopt().map_err(HubError::Internal)?;
        let sub = self.resolve_sub_for_from(from, &args.name)?;

        let (at, tr, waiter) = {
            let mut turns = self.active_turns.lock().unwrap();
            if let Some(active) = turns.get(&sub.id) {
                if !active.is_finished() {
                    return Err(HubError::refused(format!(
                        "{} is still on turn {}; add to it with huddle steer, wait with huddle wait, or interrupt with huddle stop",
                        short_name(&sub.id),
                        active.turn_n
                    )));
                }
            }
            let prev = self.load_turn(&sub.id);
            if let Some(ref p) = prev {
                if !p.is_terminal() {
                    return Err(HubError::refused(format!(
                        "{} is still on turn {} ({}); add to it with huddle steer, wait with huddle wait, or interrupt with huddle stop",
                        short_name(&sub.id),
                        p.n,
                        p.status
                    )));
                }
            }

            let mut next_n = 1;
            let mut transcript_path = String::new();
            let mut session_id = String::new();
            let mut marker = String::new();
            let mut launched_at = 0.0;
            let mut mark_offset = 0;
            let mut mark_text = String::new();
            if let Some(p) = prev {
                next_n = p.n + 1;
                transcript_path = p.transcript_path.unwrap_or_default();
                session_id = p.session_id.unwrap_or_default();
                marker = p.marker.unwrap_or_default();
                launched_at = p.launched_at.unwrap_or(0.0);
                if !transcript_path.is_empty() {
                    mark_offset = transcript::file_size(&sub.kind, &transcript_path);
                    mark_text = transcript::last_answer(&sub.kind, &transcript_path);
                }
            }

            let tr = TurnRecord {
                sub_id: Some(sub.id.clone()),
                addr: Some(sub.terminal.clone()),
                parent: Some(sub.parent.clone()),
                profile: Some(sub.profile.clone()),
                kind: Some(sub.kind.clone()),
                n: next_n,
                status: "sending".to_string(),
                started: now_unix_f64(),
                ended: None,
                origin: Some("send".to_string()),
                note: None,
                result: None,
                stop_requested: None,
                base_turn: 0,
                started_from_error: None,
                transcript_path: opt_non_empty(transcript_path),
                session_id: opt_non_empty(session_id),
                marker: opt_non_empty(marker),
                launched_at: if launched_at != 0.0 {
                    Some(launched_at)
                } else {
                    None
                },
                mark_offset: if mark_offset > 0 {
                    Some(mark_offset)
                } else {
                    None
                },
                mark_text: opt_non_empty(mark_text),
            };
            self.save_turn(&sub.id, &tr).map_err(HubError::Internal)?;

            let at = ActiveTurn::new(
                sub.id.clone(),
                short_name(&sub.id).to_string(),
                sub.parent.clone(),
                sub.profile.clone(),
                sub.kind.clone(),
                sub.terminal.clone(),
                next_n,
            );
            let no_wait = args.no_wait.unwrap_or(false);
            let waiter = if !no_wait {
                at.add_waiter().ok()
            } else {
                None
            };
            turns.insert(sub.id.clone(), Arc::clone(&at));
            (at, tr, waiter)
        };

        let hub = Arc::clone(self);
        let at_bg = Arc::clone(&at);
        let prompt = args.prompt;
        crate::util::spawn_thread(Box::new(move || {
            let _guard = ActiveTurnGuard {
                hub: Arc::clone(&hub),
                at: Arc::clone(&at_bg),
            };
            let addr = at_bg.addr_str();
            let updated = match hub.send_sub_prompt(&at_bg.sub_id, &addr, tr.clone(), &prompt) {
                Ok(u) => u,
                Err(SendSubErr::Exited) => {
                    hub.complete_turn(
                        &at_bg,
                        tr,
                        "exited",
                        "",
                        "The CLI exited before the prompt was delivered.",
                    );
                    return;
                }
                Err(SendSubErr::Cancelled) => return,
                Err(SendSubErr::Other(e)) => {
                    hub.complete_turn(
                        &at_bg,
                        tr,
                        "error",
                        "",
                        &format!("huddle could not deliver the prompt: {e}"),
                    );
                    return;
                }
            };
            hub.follow_turn_loop(&at_bg, updated);
        }));

        if args.no_wait.unwrap_or(false) {
            return Ok(TurnOutcome {
                id: sub.id.clone(),
                name: short_name(&sub.id).to_string(),
                turn: at.turn_n,
                status: "queued".to_string(),
                took: None,
                note: None,
                text: None,
                screen: None,
                exit_code: EXIT_DONE,
            });
        }
        self.wait_on_active_turn(
            &at,
            waiter.unwrap(),
            args.timeout_seconds.unwrap_or(0.0),
            cancel,
        )
    }

    // --- Wait ---

    pub fn wait_sub(
        self: &Arc<Self>,
        from: &FromInfo,
        args: WaitArgs,
        cancel: &AtomicBool,
    ) -> Result<TurnOutcome, HubError> {
        self.sync_and_adopt().map_err(HubError::Internal)?;
        let sub = self.resolve_sub_for_from(from, &args.name)?;

        let existing = self.active_turns.lock().unwrap().get(&sub.id).cloned();
        if let Some(at) = existing {
            let waiter = match at.add_waiter() {
                Ok(w) => w,
                Err(done) => return Ok(done),
            };
            if let Ok(rec) = self.backend.get(&sub.terminal) {
                if rec.status_state == "blocked" {
                    let screen = self.backend.read(&sub.terminal, 0).unwrap_or_default();
                    at.remove_waiter(&waiter);
                    return Ok(TurnOutcome {
                        id: sub.id.clone(),
                        name: short_name(&sub.id).to_string(),
                        turn: at.turn_n,
                        status: "blocked".to_string(),
                        took: None,
                        note: None,
                        text: None,
                        screen: opt_non_empty(adapters::excerpt(&screen, 14)),
                        exit_code: EXIT_BLOCKED,
                    });
                }
            }
            return self.wait_on_active_turn(
                &at,
                waiter,
                args.timeout_seconds.unwrap_or(0.0),
                cancel,
            );
        }

        let tr = self
            .load_turn(&sub.id)
            .ok_or_else(|| HubError::refused(format!("{} has no turn", args.name)))?;
        if tr.is_terminal() {
            let dummy = ActiveTurn::new(
                sub.id.clone(),
                short_name(&sub.id).to_string(),
                sub.parent.clone(),
                sub.profile.clone(),
                sub.kind.clone(),
                sub.terminal.clone(),
                tr.n,
            );
            return Ok(self.outcome_from_turn(&dummy, &tr));
        }

        // Daemon may have restarted mid-turn: start a follower for the in-progress turn.
        let at = ActiveTurn::new(
            sub.id.clone(),
            short_name(&sub.id).to_string(),
            sub.parent.clone(),
            sub.profile.clone(),
            sub.kind.clone(),
            sub.terminal.clone(),
            tr.n,
        );
        let waiter = at.add_waiter().ok().unwrap();
        {
            let mut turns = self.active_turns.lock().unwrap();
            turns.insert(sub.id.clone(), Arc::clone(&at));
        }
        let hub = Arc::clone(self);
        let at_bg = Arc::clone(&at);
        crate::util::spawn_thread(Box::new(move || {
            let _guard = ActiveTurnGuard {
                hub: Arc::clone(&hub),
                at: Arc::clone(&at_bg),
            };
            hub.follow_turn_loop(&at_bg, tr);
        }));
        self.wait_on_active_turn(&at, waiter, args.timeout_seconds.unwrap_or(0.0), cancel)
    }

    // --- Result ---

    pub fn result_sub(
        &self,
        from: &FromInfo,
        args: ResultArgs,
    ) -> Result<ResultResponse, HubError> {
        self.sync_and_adopt().map_err(HubError::Internal)?;
        let sub_id = match self.resolve_sub_for_from(from, &args.name) {
            Ok(sub) => sub.id,
            Err(orig_err) => {
                let caller = self.resolve_caller(from).ok_or(orig_err)?;
                let cand = if args.name.contains('/') {
                    args.name.clone()
                } else {
                    format!("{}/{}", caller.id, args.name)
                };
                let res_dir = self.results_dir.join(paths::agent_key(&cand));
                if !res_dir.is_dir() {
                    return Err(HubError::refused(format!(
                        "no subagent {:?} of yours; huddle ls lists them",
                        args.name
                    )));
                }
                cand
            }
        };

        let mut n = args.turn.unwrap_or(0);
        if n <= 0 {
            if let Some(tr) = self.load_turn(&sub_id) {
                n = tr.n;
            }
        }
        if n <= 0 {
            return Err(HubError::refused(format!(
                "{} has no finished turn",
                args.name
            )));
        }
        let data = fs::read_to_string(self.result_path(&sub_id, n)).map_err(|_| {
            HubError::refused(format!("{} has no finished turn {n}", args.name))
        })?;
        Ok(ResultResponse {
            id: sub_id,
            turn: n,
            text: data,
        })
    }

    // --- Steer ---

    pub fn steer_sub(
        &self,
        from: &FromInfo,
        args: SteerArgs,
        cancel: &AtomicBool,
    ) -> Result<(), HubError> {
        self.sync_and_adopt().map_err(HubError::Internal)?;
        let sub = self.resolve_sub_for_from(from, &args.name)?;
        let tr = self.load_turn(&sub.id);
        if !tr
            .as_ref()
            .is_some_and(|t| t.status == "running" || t.status == "sending")
        {
            return Err(HubError::refused(format!(
                "{} is not mid-turn; use huddle send",
                args.name
            )));
        }

        let note = format!(
            "[huddle] note from {} (your parent agent) during this turn: {}",
            sub.parent, args.text
        );
        self.backend
            .send(&sub.terminal, &note, "")
            .map_err(|e| HubError::Internal(e.to_string()))?;

        if sub.kind == "agy" {
            let deadline = Instant::now() + Duration::from_secs(4);
            while Instant::now() < deadline {
                let screen = self.backend.read(&sub.terminal, 0).unwrap_or_default();
                let lower = screen.to_ascii_lowercase();
                if lower.contains("alt+m") || lower.contains("queued") || lower.contains("steer") {
                    break;
                }
                if cancel.load(Ordering::Relaxed) || self.stop.load(Ordering::Relaxed) {
                    return Err(HubError::Cancelled);
                }
                thread::sleep(Duration::from_millis(250));
            }
            let _ = self.backend.keys(&sub.terminal, &["alt+m"]);
        }
        Ok(())
    }

    // --- Stop ---

    pub fn stop_sub(&self, from: &FromInfo, name: &str) -> Result<(), HubError> {
        self.sync_and_adopt().map_err(HubError::Internal)?;
        let sub = self.resolve_sub_for_from(from, name)?;

        {
            let _guard = self.active_turns.lock().unwrap();
            if let Some(mut tr) = self.load_turn(&sub.id) {
                if !tr.is_terminal() {
                    tr.stop_requested = Some(now_unix_f64());
                    let _ = self.save_turn(&sub.id, &tr);
                }
            }
        }

        self.backend
            .interrupt(&sub.terminal)
            .map_err(|e| HubError::Internal(e.to_string()))?;
        self.wake_sub_turn_by_addr(&sub.terminal);
        Ok(())
    }

    // --- Peek ---

    pub fn peek_sub(&self, from: &FromInfo, args: PeekArgs) -> Result<PeekResult, HubError> {
        self.sync_and_adopt().map_err(HubError::Internal)?;
        let mut sub = self.resolve_sub_for_from(from, &args.name)?;
        let lines = args.lines.filter(|&l| l > 0).unwrap_or(30) as usize;
        let screen = self
            .backend
            .read(&sub.terminal, lines)
            .map_err(|e| HubError::Internal(e.to_string()))?;
        if let Some(tr) = self.load_turn(&sub.id) {
            sub.turn = Some(tr.to_turn_info());
        }
        Ok(PeekResult {
            agent: sub,
            screen: adapters::excerpt(&screen, lines),
        })
    }

    // --- Answer ---

    pub fn answer_sub(
        &self,
        from: &FromInfo,
        args: AnswerArgs,
        cancel: &AtomicBool,
    ) -> Result<AnswerResult, HubError> {
        self.sync_and_adopt().map_err(HubError::Internal)?;
        let sub = self.resolve_sub_for_from(from, &args.name)?;

        let text = args.text.unwrap_or_default();
        let mut keys = args.keys.unwrap_or_default();

        if !text.is_empty() {
            if keys.is_empty() {
                self.backend
                    .send_force(&sub.terminal, &text)
                    .map_err(|e| HubError::Internal(e.to_string()))?;
            } else if keys.len() == 1 && keys[0].eq_ignore_ascii_case("enter") {
                self.backend
                    .send_force(&sub.terminal, &text)
                    .map_err(|e| HubError::Internal(e.to_string()))?;
                keys.clear();
            } else {
                let kvec = adapters::text_to_keys(&text);
                let refs: Vec<&str> = kvec.iter().map(String::as_str).collect();
                self.backend
                    .keys(&sub.terminal, &refs)
                    .map_err(|e| HubError::Internal(e.to_string()))?;
            }
        }
        if !keys.is_empty() {
            let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
            self.backend
                .keys(&sub.terminal, &refs)
                .map_err(|e| HubError::Internal(e.to_string()))?;
        }

        for _ in 0..10 {
            if cancel.load(Ordering::Relaxed) || self.stop.load(Ordering::Relaxed) {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        self.wake_sub_turn_by_addr(&sub.terminal);

        let screen = self
            .backend
            .read(&sub.terminal, 0)
            .map_err(|e| HubError::Internal(e.to_string()))?;
        Ok(AnswerResult {
            screen: adapters::excerpt(&screen, 12),
        })
    }

    // --- Close turn cleanup & daemon restart resume ---

    pub(crate) fn finalize_sub_turn_on_close(self: &Arc<Self>, sub_id: &str, note: &str) {
        let (at, tr) = {
            let turns = self.active_turns.lock().unwrap();
            (turns.get(sub_id).cloned(), self.load_turn(sub_id))
        };
        if let Some(mut tr) = tr {
            if !tr.is_terminal() {
                if let Some(at) = at {
                    self.complete_turn(&at, tr, "exited", "", note);
                } else {
                    tr.status = "exited".to_string();
                    tr.ended = Some(now_unix_f64());
                    tr.note = Some(note.to_string());
                    let _ = self.save_turn(sub_id, &tr);
                }
            }
        }
    }

    pub(crate) fn finalize_orphan_turn(&self, sub_id: &str) {
        if sub_id.is_empty() {
            return;
        }
        let (at, tr) = {
            let turns = self.active_turns.lock().unwrap();
            (turns.get(sub_id).cloned(), self.load_turn(sub_id))
        };
        if let Some(mut tr) = tr {
            if !tr.is_terminal() {
                tr.status = "exited".to_string();
                tr.ended = Some(now_unix_f64());
                tr.note = Some("The parent agent exited.".to_string());
                let _ = self.save_turn(sub_id, &tr);
                if let Some(at) = at {
                    let out = self.outcome_from_turn(&at, &tr);
                    at.finish(out);
                }
            }
        }
    }

    pub(crate) fn resume_subagent_turns(self: &Arc<Self>) {
        if self.turns_dir.as_os_str().is_empty() {
            return;
        }
        let Ok(entries) = fs::read_dir(&self.turns_dir) else {
            return;
        };
        let subs = self.list_subs_in("", "");
        let mut sub_by_key: BTreeMap<String, AgentRecord> = BTreeMap::new();
        let mut sub_by_id: BTreeMap<String, AgentRecord> = BTreeMap::new();
        for s in subs {
            sub_by_key.insert(paths::agent_key(&s.id), s.clone());
            sub_by_id.insert(s.id.clone(), s);
        }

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
            let Some(tr) = TurnRecord::from_json(&raw) else {
                continue;
            };
            if tr.is_terminal() || (tr.status != "running" && tr.status != "sending") {
                continue;
            }

            let stem = name.trim_end_matches(".json");
            let sub_opt = tr
                .sub_id
                .as_deref()
                .and_then(|id| sub_by_id.get(id))
                .or_else(|| sub_by_key.get(stem))
                .cloned();

            let Some(sub) = sub_opt else {
                let mut sub_id = tr.sub_id.clone().unwrap_or_default();
                if sub_id.is_empty() {
                    sub_id = stem.replace('~', "/");
                }
                let mut parent = tr.parent.clone().unwrap_or_default();
                if parent.is_empty() {
                    if let Some((p, _)) = sub_id.split_once('/') {
                        parent = p.to_string();
                    }
                }
                let at = ActiveTurn::new(
                    sub_id.clone(),
                    short_name(&sub_id).to_string(),
                    parent,
                    tr.profile.clone().unwrap_or_default(),
                    tr.kind.clone().unwrap_or_default(),
                    tr.addr.clone().unwrap_or_default(),
                    tr.n,
                );
                self.complete_turn(&at, tr, "exited", "", "The CLI exited.");
                continue;
            };

            let at = {
                let mut turns = self.active_turns.lock().unwrap();
                if turns.contains_key(&sub.id) {
                    continue;
                }
                let at = ActiveTurn::new(
                    sub.id.clone(),
                    short_name(&sub.id).to_string(),
                    sub.parent.clone(),
                    sub.profile.clone(),
                    sub.kind.clone(),
                    sub.terminal.clone(),
                    tr.n,
                );
                turns.insert(sub.id.clone(), Arc::clone(&at));
                at
            };

            let mut tr_copy = tr;
            tr_copy.sub_id = Some(sub.id.clone());
            tr_copy.addr = Some(sub.terminal.clone());
            tr_copy.parent = Some(sub.parent.clone());
            tr_copy.profile = Some(sub.profile.clone());
            tr_copy.kind = Some(sub.kind.clone());

            let hub = Arc::clone(self);
            let at_bg = Arc::clone(&at);
            let turn_n = tr_copy.n;
            crate::util::spawn_thread(Box::new(move || {
                let _guard = ActiveTurnGuard {
                    hub: Arc::clone(&hub),
                    at: Arc::clone(&at_bg),
                };
                hub.follow_turn_loop(&at_bg, tr_copy);
            }));
            resumed += 1;
            (self.log)(&format!(
                "resumed subagent turn follower id={} turn={turn_n} addr={}",
                sub.id, sub.terminal
            ));
        }

        if resumed > 0 {
            (self.log)(&format!(
                "resumed {resumed} active subagent turn follower(s)"
            ));
        }
    }

    // --- Persistence & lookup helpers ---

    fn resolve_sub_for_from(
        &self,
        from: &FromInfo,
        name: &str,
    ) -> Result<AgentRecord, HubError> {
        let caller = self.resolve_caller(from).ok_or_else(|| {
            HubError::refused(format!(
                "no subagent {name:?} of yours; huddle ls lists them"
            ))
        })?;
        self.resolve_sub_of_caller(&caller, name)
    }

    fn turn_path(&self, sub_id: &str) -> PathBuf {
        self.turns_dir
            .join(format!("{}.json", paths::agent_key(sub_id)))
    }

    fn result_path(&self, sub_id: &str, turn_n: i64) -> PathBuf {
        self.results_dir
            .join(paths::agent_key(sub_id))
            .join(format!("{turn_n}.md"))
    }

    pub(crate) fn load_turn(&self, sub_id: &str) -> Option<TurnRecord> {
        if self.turns_dir.as_os_str().is_empty() {
            return None;
        }
        let raw = fs::read_to_string(self.turn_path(sub_id)).ok()?;
        TurnRecord::from_json(&raw)
    }

    pub(crate) fn save_turn(&self, sub_id: &str, tr: &TurnRecord) -> Result<(), String> {
        if self.turns_dir.as_os_str().is_empty() {
            return Ok(());
        }
        let encoded = format!("{}\n", json::to_string(&tr.to_value()));
        atomic_write_private(&self.turn_path(sub_id), encoded.as_bytes())
    }

    fn outcome_from_turn(&self, at: &ActiveTurn, tr: &TurnRecord) -> TurnOutcome {
        let text = tr
            .result
            .as_deref()
            .filter(|s| !s.is_empty())
            .and_then(|p| fs::read_to_string(p).ok())
            .unwrap_or_default();
        TurnOutcome {
            id: at.sub_id.clone(),
            name: at.name.clone(),
            turn: tr.n,
            status: tr.status.clone(),
            took: Some(tr.took()),
            note: tr.note.clone(),
            text: opt_non_empty(text),
            screen: None,
            exit_code: exit_code_for_status(&tr.status),
        }
    }
}

struct ActiveTurnGuard {
    hub: Arc<Hub>,
    at: Arc<ActiveTurn>,
}

impl Drop for ActiveTurnGuard {
    fn drop(&mut self) {
        self.hub.clear_active_turn(&self.at);
    }
}

enum SendSubErr {
    Exited,
    Cancelled,
    Other(String),
}

pub(crate) fn is_folder_owned_by_parent(dir: &str, parent_cwd: &str, parent_project: &str) -> bool {
    let dir_path = Path::new(dir);
    for base in [parent_cwd, parent_project] {
        if base.is_empty() {
            continue;
        }
        let resolved = fs::canonicalize(base).unwrap_or_else(|_| PathBuf::from(base));
        if dir_path == resolved || dir_path.starts_with(&resolved) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sub_name_validation_and_hc_name() {
        assert!(is_valid_sub_name("a"));
        assert!(is_valid_sub_name("research-1"));
        assert!(is_valid_sub_name("a23456789012345678901234"));
        assert!(!is_valid_sub_name(""));
        assert!(!is_valid_sub_name("1abc"));
        assert!(!is_valid_sub_name("Upper"));
        assert!(!is_valid_sub_name("has_under"));
        assert!(!is_valid_sub_name("a234567890123456789012345")); // 25 chars

        assert_eq!(hc_name("api-claude/r1", "sub"), "s-api-claude-r1");
        assert_eq!(hc_name("api-claude", "main"), "m-api-claude");
        let long = hc_name(
            "very-long-workspace-name-claude/investigate-subagent-1",
            "sub",
        );
        assert!(long.len() <= 32, "len={} val={long}", long.len());
        assert!(long.starts_with("s-very-long-workspace-n-"), "got {long}");
    }

    #[test]
    fn turn_record_roundtrip_and_took() {
        let tr = TurnRecord {
            sub_id: Some("app-claude/r1".into()),
            n: 2,
            status: "done".into(),
            started: 100.0,
            ended: Some(165.0),
            base_turn: 3,
            ..Default::default()
        };
        assert!(tr.is_terminal());
        assert_eq!(tr.took(), "1m05s");
        let enc = json::to_string(&tr.to_value());
        let dec = TurnRecord::from_json(&enc).unwrap();
        assert_eq!(dec.n, 2);
        assert_eq!(dec.status, "done");
        assert_eq!(dec.base_turn, 3);
    }

    #[test]
    fn folder_ownership_checks_descendants() {
        let dir = env::temp_dir().join(format!("huddle-own-{}", random_hex(4)));
        let child = dir.join("sub");
        let other = env::temp_dir().join(format!("huddle-other-{}", random_hex(4)));
        fs::create_dir_all(&child).unwrap();
        fs::create_dir_all(&other).unwrap();
        let canon_dir = fs::canonicalize(&dir).unwrap();
        let canon_child = fs::canonicalize(&child).unwrap();
        let canon_other = fs::canonicalize(&other).unwrap();

        assert!(is_folder_owned_by_parent(
            canon_dir.to_str().unwrap(),
            canon_dir.to_str().unwrap(),
            ""
        ));
        assert!(is_folder_owned_by_parent(
            canon_child.to_str().unwrap(),
            "",
            canon_dir.to_str().unwrap()
        ));
        assert!(!is_folder_owned_by_parent(
            canon_other.to_str().unwrap(),
            canon_dir.to_str().unwrap(),
            canon_dir.to_str().unwrap()
        ));

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&other);
    }

    #[test]
    fn subagent_resume_send_steer_blocked_stop_and_result_after_close() {
        use crate::backend::{Backend, BackendError, Event, TermRecord, KIND_HC};

        struct SubFakeBackend {
            terms: Mutex<BTreeMap<String, TermRecord>>,
            delivered: Mutex<Vec<(String, String)>>,
            keys_sent: Mutex<Vec<(String, Vec<String>)>>,
            interrupted: Mutex<Vec<String>>,
            screens: Mutex<BTreeMap<String, String>>,
            on_send: Mutex<Option<Box<dyn Fn(&str, &str) + Send>>>,
        }

        impl Backend for SubFakeBackend {
            fn list_detailed(&self) -> Result<Vec<TermRecord>, BackendError> {
                Ok(self.terms.lock().unwrap().values().cloned().collect())
            }
            fn get(&self, addr: &str) -> Result<TermRecord, BackendError> {
                self.terms
                    .lock()
                    .unwrap()
                    .get(addr)
                    .cloned()
                    .ok_or_else(|| BackendError::NotFound(addr.into()))
            }
            fn set_labels(
                &self,
                addr: &str,
                labels: &BTreeMap<String, String>,
            ) -> Result<(), BackendError> {
                let mut m = self.terms.lock().unwrap();
                let rec = m
                    .get_mut(addr)
                    .ok_or_else(|| BackendError::NotFound(addr.into()))?;
                for (k, v) in labels {
                    if v.is_empty() {
                        rec.labels.remove(k);
                    } else {
                        rec.labels.insert(k.clone(), v.clone());
                    }
                }
                Ok(())
            }
            fn read(&self, addr: &str, _lines: usize) -> Result<String, BackendError> {
                Ok(self
                    .screens
                    .lock()
                    .unwrap()
                    .get(addr)
                    .cloned()
                    .unwrap_or_else(|| "❯ \n".into()))
            }
            fn read_ansi(&self, addr: &str) -> Result<String, BackendError> {
                self.read(addr, 0)
            }
            fn send(&self, addr: &str, text: &str, _if_status: &str) -> Result<(), BackendError> {
                self.delivered
                    .lock()
                    .unwrap()
                    .push((addr.to_string(), text.to_string()));
                if let Some(ref cb) = *self.on_send.lock().unwrap() {
                    cb(addr, text);
                }
                Ok(())
            }
            fn send_force(&self, addr: &str, text: &str) -> Result<(), BackendError> {
                self.send(addr, text, "")
            }
            fn keys(&self, addr: &str, keys: &[&str]) -> Result<(), BackendError> {
                self.keys_sent.lock().unwrap().push((
                    addr.to_string(),
                    keys.iter().map(|s| s.to_string()).collect(),
                ));
                Ok(())
            }
            fn interrupt(&self, addr: &str) -> Result<(), BackendError> {
                self.interrupted.lock().unwrap().push(addr.to_string());
                if let Some(r) = self.terms.lock().unwrap().get_mut(addr) {
                    r.status_state = "idle".into();
                    r.turn += 1;
                }
                Ok(())
            }
            fn kill(&self, addr: &str) -> Result<(), BackendError> {
                self.terms.lock().unwrap().remove(addr);
                Ok(())
            }
            fn remove(&self, _addr: &str) -> Result<(), BackendError> {
                Ok(())
            }
            fn run(&self, _opts: &RunOptions) -> Result<TermRecord, BackendError> {
                Err(BackendError::Other("unused".into()))
            }
            fn watch_events(
                &self,
                stop: Arc<AtomicBool>,
                _on_event: Arc<dyn Fn(Event) + Send + Sync>,
            ) -> Result<(), BackendError> {
                while !stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(20));
                }
                Ok(())
            }
        }

        let dir = env::temp_dir().join(format!("huddle-sub-test-{}", random_hex(4)));
        let turns_dir = dir.join("turns");
        let results_dir = dir.join("results");
        fs::create_dir_all(&turns_dir).unwrap();
        fs::create_dir_all(&results_dir).unwrap();

        let transcript_file = dir.join("claude-session.jsonl");
        fs::write(
            &transcript_file,
            "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"RESUMED-TURN-1\"}]}}\n",
        )
        .unwrap();

        let mut parent_labels = BTreeMap::new();
        parent_labels.insert(LABEL_ID.into(), "proj-claude".into());
        parent_labels.insert(LABEL_TIER.into(), "main".into());
        parent_labels.insert(LABEL_KIND.into(), "claude".into());
        parent_labels.insert(LABEL_PROJECT.into(), dir.display().to_string());

        let mut sub_labels = BTreeMap::new();
        sub_labels.insert(LABEL_ID.into(), "proj-claude/r1".into());
        sub_labels.insert(LABEL_TIER.into(), "sub".into());
        sub_labels.insert(LABEL_PARENT.into(), "proj-claude".into());
        sub_labels.insert(LABEL_KIND.into(), "claude".into());
        sub_labels.insert(LABEL_PROFILE.into(), "claude".into());
        sub_labels.insert(LABEL_PROJECT.into(), dir.display().to_string());

        let mut agy_labels = BTreeMap::new();
        agy_labels.insert(LABEL_ID.into(), "proj-claude/a1".into());
        agy_labels.insert(LABEL_TIER.into(), "sub".into());
        agy_labels.insert(LABEL_PARENT.into(), "proj-claude".into());
        agy_labels.insert(LABEL_KIND.into(), "agy".into());
        agy_labels.insert(LABEL_PROFILE.into(), "agy".into());
        agy_labels.insert(LABEL_PROJECT.into(), dir.display().to_string());

        let mut terms = BTreeMap::new();
        terms.insert(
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
                cwd: dir.display().to_string(),
                labels: parent_labels,
                ..Default::default()
            },
        );
        terms.insert(
            "t2".into(),
            TermRecord {
                backend: KIND_HC.into(),
                address: "t2".into(),
                raw_address: "t2".into(),
                state: "live".into(),
                reported: true,
                has_status: true,
                status_app: "claude-code".into(),
                status_state: "idle".into(),
                turn: 1,
                cwd: dir.display().to_string(),
                labels: sub_labels,
                ..Default::default()
            },
        );
        terms.insert(
            "t3".into(),
            TermRecord {
                backend: KIND_HC.into(),
                address: "t3".into(),
                raw_address: "t3".into(),
                state: "live".into(),
                reported: true,
                has_status: true,
                status_app: "antigravity".into(),
                status_state: "working".into(),
                turn: 0,
                cwd: dir.display().to_string(),
                labels: agy_labels,
                ..Default::default()
            },
        );

        // Pre-write an in-progress TurnRecord for r1 to test resume_subagent_turns().
        let pre_turn = TurnRecord {
            sub_id: Some("proj-claude/r1".into()),
            addr: Some("t2".into()),
            parent: Some("proj-claude".into()),
            profile: Some("claude".into()),
            kind: Some("claude".into()),
            n: 1,
            status: "running".into(),
            started: now_unix_f64() - 2.0,
            base_turn: 0,
            transcript_path: Some(transcript_file.display().to_string()),
            ..Default::default()
        };
        let pre_path = turns_dir.join(format!("{}.json", paths::agent_key("proj-claude/r1")));
        fs::write(&pre_path, json::to_string(&pre_turn.to_value())).unwrap();

        let mut screens = BTreeMap::new();
        screens.insert("t3".into(), "Working... alt+m to steer queued prompt".into());

        let fb = Arc::new(SubFakeBackend {
            terms: Mutex::new(terms),
            delivered: Mutex::new(Vec::new()),
            keys_sent: Mutex::new(Vec::new()),
            interrupted: Mutex::new(Vec::new()),
            screens: Mutex::new(screens),
            on_send: Mutex::new(None),
        });

        let stop = Arc::new(AtomicBool::new(false));
        let hub = Hub::new(
            fb.clone(),
            dir.join("mains.json"),
            dir.join("deliveries.json"),
            dir.join("questions"),
            turns_dir.clone(),
            results_dir.clone(),
            dir.join("ops"),
            Arc::clone(&stop),
            Arc::new(|_| {}),
        );
        let handle = hub.start();

        // 1. Resumed follower completes turn 1 and delivers notice to parent t1.
        let dl = Instant::now() + Duration::from_secs(4);
        while Instant::now() < dl {
            if fb
                .delivered
                .lock()
                .unwrap()
                .iter()
                .any(|(a, m)| a == "t1" && m.contains("RESUMED-TURN-1"))
            {
                break;
            }
            thread::sleep(Duration::from_millis(30));
        }
        assert!(fb
            .delivered
            .lock()
            .unwrap()
            .iter()
            .any(|(a, m)| a == "t1" && m.contains("RESUMED-TURN-1")));

        let mut env_map = BTreeMap::new();
        env_map.insert("HC_TERMINAL_ID".into(), "t1".into());
        let parent_from = FromInfo {
            pid: 1,
            cwd: None,
            env: Some(env_map),
        };

        // `ls` includes turn info.
        let ls = hub.list_subs(&parent_from).unwrap();
        let r1 = ls.subagents.iter().find(|s| s.id == "proj-claude/r1").unwrap();
        assert_eq!(r1.turn.as_ref().unwrap().n, 1);
        assert_eq!(r1.turn.as_ref().unwrap().status, "done");

        // 2. Turn 2 via `send_sub`: hook backend send to append turn 2 answer & bump turn.
        {
            let fb_c = Arc::clone(&fb);
            let tf_c = transcript_file.clone();
            *fb.on_send.lock().unwrap() = Some(Box::new(move |addr, _text| {
                if addr == "t2" {
                    let mut raw = fs::read_to_string(&tf_c).unwrap();
                    raw.push_str(
                        "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"TURN-2-OK\"}]}}\n",
                    );
                    fs::write(&tf_c, raw).unwrap();
                    if let Some(r) = fb_c.terms.lock().unwrap().get_mut("t2") {
                        r.turn += 1;
                        r.status_state = "idle".into();
                    }
                }
            }));
        }
        let cancel = AtomicBool::new(false);
        let out2 = hub
            .send_sub(
                &parent_from,
                SendArgs {
                    name: "r1".into(),
                    prompt: "second turn".into(),
                    no_wait: None,
                    timeout_seconds: Some(5.0),
                },
                &cancel,
            )
            .unwrap();
        assert_eq!(out2.turn, 2);
        assert_eq!(out2.status, "done");
        assert_eq!(out2.text.as_deref(), Some("TURN-2-OK"));

        // 3. Close r1, then confirm `result_sub` still returns both turn 1 and turn 2!
        hub.close(&parent_from, "r1").unwrap();
        let res1 = hub
            .result_sub(
                &parent_from,
                ResultArgs {
                    name: "r1".into(),
                    turn: Some(1),
                },
            )
            .unwrap();
        assert_eq!(res1.text, "RESUMED-TURN-1");
        let res_latest = hub
            .result_sub(
                &parent_from,
                ResultArgs {
                    name: "r1".into(),
                    turn: None,
                },
            )
            .unwrap();
        assert_eq!(res_latest.turn, 2);
        assert_eq!(res_latest.text, "TURN-2-OK");

        // 4. Steer on agy mid-turn presses alt+m, and stop interrupts cleanly.
        let agy_turn = TurnRecord {
            sub_id: Some("proj-claude/a1".into()),
            addr: Some("t3".into()),
            parent: Some("proj-claude".into()),
            profile: Some("agy".into()),
            kind: Some("agy".into()),
            n: 1,
            status: "running".into(),
            started: now_unix_f64(),
            base_turn: 0,
            ..Default::default()
        };
        hub.save_turn("proj-claude/a1", &agy_turn).unwrap();
        hub.steer_sub(
            &parent_from,
            SteerArgs {
                name: "a1".into(),
                text: "focus on tests".into(),
            },
            &cancel,
        )
        .unwrap();
        assert!(fb
            .keys_sent
            .lock()
            .unwrap()
            .iter()
            .any(|(a, k)| a == "t3" && k == &vec!["alt+m".to_string()]));

        // Blocked dialog + answer.
        fb.terms.lock().unwrap().get_mut("t3").unwrap().status_state = "blocked".into();
        fb.screens
            .lock()
            .unwrap()
            .insert("t3".into(), "Allow tool? [y/n]".into());
        let ans = hub
            .answer_sub(
                &parent_from,
                AnswerArgs {
                    name: "a1".into(),
                    text: None,
                    keys: Some(vec!["y".into(), "enter".into()]),
                },
                &cancel,
            )
            .unwrap();
        assert!(ans.screen.contains("Allow tool?"));
        assert!(fb
            .keys_sent
            .lock()
            .unwrap()
            .iter()
            .any(|(a, k)| a == "t3" && k == &vec!["y".to_string(), "enter".to_string()]));

        // Stop marks stop_requested and interrupts t3.
        hub.stop_sub(&parent_from, "a1").unwrap();
        assert!(fb.interrupted.lock().unwrap().contains(&"t3".to_string()));
        let saved_a1 = hub.load_turn("proj-claude/a1").unwrap();
        assert!(saved_a1.stop_requested_val() > 0.0);

        stop.store(true, Ordering::SeqCst);
        hub.wake_all_deliveries();
        hub.wake_all_sub_turns();
        let _ = handle.join();
        let _ = fs::remove_dir_all(&dir);
    }
}
