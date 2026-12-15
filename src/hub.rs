use crate::backend::{
    format_herdr_addr, herdr_scope, parse_herdr_session_from_socket, sleep_interruptible, Backend,
    Event, TermRecord, KIND_HERDR, SCOPE_HERDR_APP,
};
use crate::command_layer::ActiveOp;
use crate::config;
use crate::ipc::{
    get_bool, get_f64, get_opt_f64, get_opt_str, get_str, put_bool, put_f64, put_opt_f64,
    put_opt_str, put_str,
    AgentRecord, AskArgs, AskResult, CloseResult, FromInfo, FromValue, HerdrEventArgs, LsResult,
    MeArgs, PeersResult, ProfilesResult, RenameArgs, ReplyArgs, ReplyResult, TellArgs, TellResult,
    Terminal,
    ToValue,
};
use crate::messages::{
    fmt_wait, format_ask, format_batch, format_reply_notice, format_tell, with_wait,
};
use crate::paths;
use crate::screen;
use crate::subagents::ActiveTurn;
use crate::util::{atomic_write_private, now_unix_f64, random_hex};
use miniserde::json::{self, Array, Object, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

pub const LABEL_ID: &str = "huddle.id";
pub const LABEL_TIER: &str = "huddle.tier";
pub const LABEL_KIND: &str = "huddle.kind";
pub const LABEL_PROJECT: &str = "huddle.project";
pub const LABEL_CHARTER: &str = "huddle.charter";
pub const LABEL_DOING: &str = "huddle.doing";
pub const LABEL_PARENT: &str = "huddle.parent";
pub const LABEL_PARENT_PANE: &str = "huddle.parent_pane";
pub const LABEL_PROFILE: &str = "huddle.profile";
pub const LABEL_DESCRIPTION: &str = "huddle.description";
pub const LABEL_MANAGED: &str = "huddle.managed";
pub const LABEL_HERDR_AGENT: &str = "huddle.agent";
pub const LABEL_HERDR_SPACE: &str = "herdr.space";
pub const LABEL_HERDR_TAB: &str = "herdr.tab";

const REFUSE_NOT_AGENT: &str = "you are not a huddle agent (HC_TERMINAL_ID/HERDR_PANE_ID is unset or this terminal has no agent)";
const REFUSE_SUB_MSG: &str = "subagents cannot message other agents";

#[cfg_attr(test, derive(Debug))]
pub enum HubError {
    Refused(String),
    Cancelled,
    Internal(String),
}

impl HubError {
    pub fn refused(msg: impl Into<String>) -> Self {
        HubError::Refused(msg.into())
    }
}

// --- Detection & Naming (port of internal/hub/kinds.go) ---

pub fn detect_kind(rec: &TermRecord) -> &'static str {
    if !rec.state.is_empty() && rec.state != "live" {
        return "";
    }
    if !rec.reported || !rec.has_status {
        return "";
    }
    let k = map_app_word(&rec.status_app);
    if !k.is_empty() {
        return k;
    }
    if let Some(first) = rec.foreground_argv.first() {
        let k = map_argv0(first);
        if !k.is_empty() {
            return k;
        }
    }
    ""
}

fn map_app_word(app: &str) -> &'static str {
    match app.trim().to_ascii_lowercase().as_str() {
        "claude-code" | "claude" => "claude",
        "codex" | "codex-cli" => "codex",
        "kimi" | "kimi-code" | "kimi-cli" => "kimi",
        "grok" | "grok-cli" => "grok",
        "antigravity" | "agy" => "agy",
        "cursor" | "cursor-agent" => "cursor",
        "dsh" | "huddle-dsh" => "dsh",
        _ => "",
    }
}

fn map_argv0(argv0: &str) -> &'static str {
    let trimmed = argv0.trim_end_matches(['/', '\\']);
    let base = trimmed
        .rsplit_once(['/', '\\'])
        .map(|(_, b)| b)
        .unwrap_or(trimmed)
        .trim()
        .to_ascii_lowercase();
    let base = base.strip_suffix(".exe").unwrap_or(&base);
    match base {
        "claude" => "claude",
        "codex" => "codex",
        "kimi" | "kimi-code" => "kimi",
        "grok" => "grok",
        "agy" => "agy",
        _ => "",
    }
}

/// Hand-written port of 1.x / Go `Slug` without regex.
pub fn slug(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_dash = false;
    for c in text.chars() {
        let lc = c.to_ascii_lowercase();
        if lc.is_ascii_lowercase() || lc.is_ascii_digit() {
            out.push(lc);
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed
        .as_bytes()
        .first()
        .is_some_and(|b| b.is_ascii_lowercase())
    {
        trimmed.to_string()
    } else {
        format!("w-{trimmed}").trim_end_matches('-').to_string()
    }
}

pub(crate) fn trim_cap(s: &str, max_len: usize) -> String {
    let end = if s.len() > max_len { max_len } else { s.len() };
    s[..end].trim_end_matches('-').to_string()
}

pub fn main_id(project: &str, identity: &str) -> String {
    let trimmed = project.trim_end_matches(['/', '\\']);
    let base = Path::new(trimmed)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty() && *s != ".")
        .unwrap_or("root");
    let workspace = slug(base);
    let id = slug(identity);
    let prefix = format!("{workspace}-");
    if id.starts_with(&prefix) {
        return trim_cap(&id, 40);
    }
    let room = (40usize.saturating_sub(id.len() + 1)).max(12);
    let ws = trim_cap(&workspace, room);
    trim_cap(&format!("{ws}-{id}"), 40)
}

pub fn unique_main_id(base: &str, taken: &BTreeSet<String>) -> String {
    if !taken.contains(base) {
        return base.to_string();
    }
    for n in 2usize.. {
        let suffix = format!("-{n}");
        let room = 40 - suffix.len();
        // Too long with the suffix: shorten the project part, keep the CLI.
        let prefix = match base.rsplit_once('-') {
            _ if base.len() <= room => base.to_string(),
            Some((head, tail)) if tail.len() + 2 < room => {
                format!("{}-{tail}", trim_cap(head, room - tail.len() - 1))
            }
            _ => trim_cap(base, room),
        };
        let cand = format!("{prefix}{suffix}");
        if !taken.contains(&cand) {
            return cand;
        }
    }
    unreachable!()
}

pub fn project_root(cwd: &str) -> String {
    if cwd.is_empty() {
        return paths::home_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
    }
    if let Ok(out) = Command::new("git")
        .args(["-C", cwd, "rev-parse", "--show-toplevel"])
        .stdin(Stdio::null())
        .output()
    {
        if out.status.success() {
            let top = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !top.is_empty() {
                return top;
            }
        }
    }
    cwd.to_string()
}

pub fn short_name(id: &str) -> &str {
    id.split_once('/').map(|(_, after)| after).unwrap_or(id)
}

// --- Persisted records ---

#[derive(Clone, Default)]
struct MainMemoryEntry {
    charter: String,
    updated: f64,
    /// The agent chose this name (huddle me --name, huddle rename, -n).
    named: bool,
    /// For a chosen name, the name huddle gives that agent by default: an
    /// agent that would get the default name gets the chosen one instead.
    default: String,
}

fn write_mains_map(path: &Path, data: &BTreeMap<String, MainMemoryEntry>) -> Result<(), String> {
    let mut root = Object::new();
    for (k, v) in data {
        let mut o = Object::new();
        put_str(&mut o, "charter", &v.charter);
        put_f64(&mut o, "updated", v.updated);
        if v.named {
            put_bool(&mut o, "named", true);
            put_str(&mut o, "default", &v.default);
        }
        root.insert(k.clone(), Value::Object(o));
    }
    let encoded = format!("{}\n", json::to_string(&Value::Object(root)));
    atomic_write_private(path, encoded.as_bytes())
}

fn read_mains_map(path: &Path) -> BTreeMap<String, MainMemoryEntry> {
    let Ok(raw) = fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    let Ok(Value::Object(root)) = json::from_str::<Value>(&raw) else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for (k, v) in root.iter() {
        if let Value::Object(o) = v {
            out.insert(
                k.clone(),
                MainMemoryEntry {
                    charter: get_str(o, "charter"),
                    updated: get_f64(o, "updated"),
                    named: get_bool(o, "named"),
                    default: get_str(o, "default"),
                },
            );
        }
    }
    out
}

#[derive(Clone)]
struct DeliveryItem {
    id: String,
    target_id: String,
    target_addr: String,
    text: String,
    op_id: Option<String>,
    /// The agent whose tell or ask this is. Each agent has at most one message
    /// waiting for a given target.
    sender: String,
    /// The question id when this is an agent's ask.
    qid: String,
    /// Messages from agents and huddle's notices share one prompt with the others
    /// waiting; messages from the user go alone.
    together: bool,
    /// Unix time the message was queued.
    queued: f64,
}

impl ToValue for DeliveryItem {
    fn to_value(&self) -> Value {
        let mut o = Object::new();
        put_str(&mut o, "id", &self.id);
        put_str(&mut o, "target_id", &self.target_id);
        put_str(&mut o, "target_addr", &self.target_addr);
        put_str(&mut o, "text", &self.text);
        put_opt_str(&mut o, "op_id", &self.op_id);
        put_str(&mut o, "sender", &self.sender);
        put_str(&mut o, "qid", &self.qid);
        put_bool(&mut o, "together", self.together);
        put_f64(&mut o, "queued", self.queued);
        Value::Object(o)
    }
}

impl FromValue for DeliveryItem {
    fn from_obj(o: &Object) -> Self {
        Self {
            id: get_str(o, "id"),
            target_id: get_str(o, "target_id"),
            target_addr: get_str(o, "target_addr"),
            text: get_str(o, "text"),
            op_id: get_opt_str(o, "op_id"),
            sender: get_str(o, "sender"),
            qid: get_str(o, "qid"),
            together: get_bool(o, "together"),
            queued: get_f64(o, "queued"),
        }
    }
}

/// What `enqueue_item` did with a message.
enum Queued {
    Added,
    /// It took the place of this earlier message from the same sender.
    Replaced(DeliveryItem),
    /// Not queued: this earlier message from the same sender is still waiting.
    Waiting(DeliveryItem),
}

pub(crate) struct WakeSignal {
    fired: Mutex<bool>,
    cvar: Condvar,
}

impl WakeSignal {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            fired: Mutex::new(false),
            cvar: Condvar::new(),
        })
    }

    pub(crate) fn notify(&self) {
        if let Ok(mut f) = self.fired.lock() {
            *f = true;
            self.cvar.notify_all();
        }
    }

    pub(crate) fn wait_timeout(&self, stop: &AtomicBool, dur: Duration) -> bool {
        let deadline = Instant::now() + dur;
        let mut f = self.fired.lock().unwrap();
        loop {
            if stop.load(Ordering::Relaxed) {
                return false;
            }
            if *f {
                *f = false;
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return true;
            }
            let step = (deadline - now).min(Duration::from_millis(200));
            let (guard, _) = self.cvar.wait_timeout(f, step).unwrap();
            f = guard;
        }
    }
}

struct TargetQueue {
    items: VecDeque<DeliveryItem>,
    /// Ids of the items being typed into the target right now.
    sending: Vec<String>,
    wake: Arc<WakeSignal>,
    running: bool,
}

impl TargetQueue {
    fn new() -> Self {
        Self {
            items: VecDeque::new(),
            sending: Vec::new(),
            wake: WakeSignal::new(),
            running: false,
        }
    }
}

#[derive(Clone)]
pub(crate) struct QuestionRecord {
    pub(crate) id: String,
    pub(crate) from: String,
    pub(crate) caller: Option<String>,
    pub(crate) to: String,
    pub(crate) body: String,
    pub(crate) asked: f64,
    pub(crate) reply: Option<String>,
    pub(crate) replied: Option<f64>,
}

impl ToValue for QuestionRecord {
    fn to_value(&self) -> Value {
        let mut o = Object::new();
        put_str(&mut o, "id", &self.id);
        put_str(&mut o, "from", &self.from);
        put_opt_str(&mut o, "caller", &self.caller);
        put_str(&mut o, "to", &self.to);
        put_str(&mut o, "body", &self.body);
        put_f64(&mut o, "asked", self.asked);
        put_opt_str(&mut o, "reply", &self.reply);
        put_opt_f64(&mut o, "replied", self.replied);
        Value::Object(o)
    }
}

impl FromValue for QuestionRecord {
    fn from_obj(o: &Object) -> Self {
        Self {
            id: get_str(o, "id"),
            from: get_str(o, "from"),
            caller: get_opt_str(o, "caller"),
            to: get_str(o, "to"),
            body: get_str(o, "body"),
            asked: get_f64(o, "asked"),
            reply: get_opt_str(o, "reply"),
            replied: get_opt_f64(o, "replied"),
        }
    }
}

struct QuestionWaiter {
    /// `Ok(reply)`, or `Err(by)` when a later message took the question's place
    /// before delivery (`by` is the new question's id, or "" for a plain message).
    slot: Mutex<Option<Result<String, String>>>,
    cvar: Condvar,
}

impl QuestionWaiter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            slot: Mutex::new(None),
            cvar: Condvar::new(),
        })
    }

    fn deliver(&self, outcome: Result<String, String>) {
        if let Ok(mut s) = self.slot.lock() {
            *s = Some(outcome);
            self.cvar.notify_all();
        }
    }
}

enum DeliveryOutcome {
    /// These items were typed in, together in one prompt.
    Sent(Vec<String>),
    Dropped,
    Interrupted,
}

/// The queue a delivery worker serves: its target's, or, after the target was
/// renamed, the same queue under the new name (found by its wake signal).
fn worker_queue<'a>(
    qs: &'a mut QueueState,
    target_id: &mut String,
    wake: &Arc<WakeSignal>,
) -> Option<&'a mut TargetQueue> {
    if !qs
        .queues
        .get(target_id.as_str())
        .is_some_and(|q| Arc::ptr_eq(&q.wake, wake))
    {
        *target_id = qs
            .queues
            .iter()
            .find(|(_, q)| Arc::ptr_eq(&q.wake, wake))?
            .0
            .clone();
    }
    qs.queues.get_mut(target_id.as_str())
}

fn new_delivery(
    target_id: &str,
    target_addr: &str,
    text: &str,
    op_id: Option<String>,
    together: bool,
) -> DeliveryItem {
    DeliveryItem {
        id: format!("d-{}", random_hex(6)),
        target_id: target_id.to_string(),
        target_addr: target_addr.to_string(),
        text: text.to_string(),
        op_id,
        sender: String::new(),
        qid: String::new(),
        together,
        queued: now_unix_f64(),
    }
}

// --- Hub ---

pub struct Hub {
    pub(crate) backend: Arc<dyn Backend>,
    mains_path: PathBuf,
    deliveries_path: PathBuf,
    pub(crate) questions_dir: PathBuf,
    pub(crate) turns_dir: PathBuf,
    pub(crate) results_dir: PathBuf,
    pub(crate) ops_dir: PathBuf,
    pub(crate) log: Arc<dyn Fn(&str) + Send + Sync>,
    pub(crate) stop: Arc<AtomicBool>,
    adopt_mu: Mutex<()>,
    pub(crate) terms: RwLock<BTreeMap<String, TermRecord>>,
    mains_mu: Mutex<()>,
    pub(crate) q_mu: Mutex<QueueState>,
    pub(crate) active_turns: Mutex<BTreeMap<String, Arc<ActiveTurn>>>,
    pub(crate) active_ops: Mutex<BTreeMap<String, Arc<ActiveOp>>>,
}

pub(crate) struct QueueState {
    queues: BTreeMap<String, TargetQueue>,
    waiters: BTreeMap<String, Arc<QuestionWaiter>>,
}

impl Hub {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        backend: Arc<dyn Backend>,
        mains_path: PathBuf,
        deliveries_path: PathBuf,
        questions_dir: PathBuf,
        turns_dir: PathBuf,
        results_dir: PathBuf,
        ops_dir: PathBuf,
        stop: Arc<AtomicBool>,
        log: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new(Self {
            backend,
            mains_path,
            deliveries_path,
            questions_dir,
            turns_dir,
            results_dir,
            ops_dir,
            log,
            stop,
            adopt_mu: Mutex::new(()),
            terms: RwLock::new(BTreeMap::new()),
            mains_mu: Mutex::new(()),
            q_mu: Mutex::new(QueueState {
                queues: BTreeMap::new(),
                waiters: BTreeMap::new(),
            }),
            active_turns: Mutex::new(BTreeMap::new()),
            active_ops: Mutex::new(BTreeMap::new()),
        })
    }

    pub fn start(self: &Arc<Self>) -> thread::JoinHandle<()> {
        if let Err(e) = self.sync_and_adopt() {
            (self.log)(&format!("initial adopt failed: {e}"));
        }
        self.load_and_start_deliveries();
        self.resume_subagent_turns();
        self.resume_op_turns();
        let hub = Arc::clone(self);
        crate::util::spawn_thread(Box::new(move || hub.watch_events_loop()))
    }

    pub fn default_backend(&self) -> &'static str {
        self.backend.default_backend()
    }

    pub fn ensure_herdr_session(&self, session: &str) -> bool {
        let s = session.trim();
        if s.is_empty() {
            return false;
        }
        let added = self.backend.ensure_herdr_session(s);
        if added {
            (self.log)(&format!("registered herdr session={s}"));
        }
        added
    }

    pub fn learn_caller_session(&self, from: &FromInfo) -> String {
        let mut sess = from.env_val("HUDDLE_HERDR_SESSION").trim().to_string();
        if sess.is_empty() {
            sess = parse_herdr_session_from_socket(from.env_val("HERDR_SOCKET_PATH"));
        }
        if sess.is_empty() && !from.env_val("HERDR_PANE_ID").is_empty() {
            sess = "default".to_string();
        }
        if !sess.is_empty() {
            self.ensure_herdr_session(&sess);
        }
        sess
    }

    pub fn handle_herdr_hook(
        &self,
        from: &FromInfo,
        args: HerdrEventArgs,
    ) -> Result<(), HubError> {
        let mut sess = self.learn_caller_session(from);
        if sess.is_empty() {
            if let Ok(v) = std::env::var("HUDDLE_HERDR_SESSION") {
                sess = v.trim().to_string();
            }
        }
        if sess.is_empty() {
            sess = "default".to_string();
        }
        self.ensure_herdr_session(&sess);

        match args.event.as_str() {
            "detected" => {
                if let Some(pane) = args.pane_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
                {
                    let addr = format_herdr_addr(&sess, pane);
                    if self.adopt_address(&addr).is_ok() {
                        return Ok(());
                    }
                }
                self.sync_and_adopt().map_err(HubError::Internal)
            }
            "closed" => {
                self.sync_and_adopt().map_err(HubError::Internal)?;
                self.close_orphans();
                Ok(())
            }
            _ => self.sync_and_adopt().map_err(HubError::Internal),
        }
    }

    fn watch_events_loop(self: Arc<Self>) {
        while !self.stop.load(Ordering::Relaxed) {
            let h = Arc::clone(&self);
            let handler: Arc<dyn Fn(Event) + Send + Sync> = Arc::new(move |ev| {
                h.handle_event(ev);
            });
            let res = self
                .backend
                .watch_events(Arc::clone(&self.stop), handler);
            if self.stop.load(Ordering::Relaxed) {
                break;
            }
            if let Err(e) = res {
                (self.log)(&format!("hc events disconnected ({e}); reconnecting"));
            }
            if !sleep_interruptible(&self.stop, 1000) {
                return;
            }
        }
    }

    fn handle_event(self: &Arc<Self>, ev: Event) {
        let mut adopt_addr: Option<String> = None;
        let mut wake_addr: Option<String> = None;
        let mut check_orphans = false;
        let is_snapshot = matches!(ev, Event::Snapshot { .. });

        {
            let mut terms = self.terms.write().unwrap();
            match ev {
                Event::Snapshot { backend, records } => {
                    let mut next = BTreeMap::new();
                    if !backend.is_empty() {
                        for (k, v) in terms.iter() {
                            if v.backend_kind() != backend {
                                next.insert(k.clone(), v.clone());
                            }
                        }
                    }
                    for r in records {
                        if r.state.is_empty() || r.state == "live" {
                            next.insert(r.address.clone(), r);
                        }
                    }
                    *terms = next;
                }
                Event::Created { terminal, record } => {
                    let need = needs_adoption(&record);
                    terms.insert(terminal.clone(), record);
                    if need {
                        adopt_addr = Some(terminal);
                    }
                }
                Event::Foreground {
                    terminal,
                    cwd,
                    name,
                    argv,
                } => {
                    if let Some(rec) = terms.get_mut(&terminal) {
                        rec.foreground_cwd = cwd;
                        rec.foreground_name = name;
                        rec.foreground_argv = argv;
                    }
                }
                Event::Status {
                    terminal,
                    reported,
                    has_status,
                    app,
                    state,
                    msg,
                    turn,
                    has_turn,
                } => {
                    let wake = matches!(state.as_str(), "idle" | "done" | "error" | "blocked");
                    if let Some(rec) = terms.get_mut(&terminal) {
                        rec.reported = reported;
                        rec.has_status = has_status;
                        rec.status_app = app;
                        rec.status_state = state;
                        rec.status_msg = msg;
                        if has_turn {
                            rec.turn = turn;
                        }
                        if needs_adoption(rec) {
                            adopt_addr = Some(terminal.clone());
                        }
                    } else if reported && has_status {
                        adopt_addr = Some(terminal.clone());
                    }
                    if wake {
                        wake_addr = Some(terminal);
                    }
                }
                Event::Labels { terminal, labels } => {
                    if let Some(rec) = terms.get_mut(&terminal) {
                        rec.labels = labels;
                        if needs_adoption(rec) {
                            adopt_addr = Some(terminal);
                        }
                    }
                }
                Event::Title { terminal, title } => {
                    if let Some(rec) = terms.get_mut(&terminal) {
                        rec.title = title;
                    }
                }
                Event::Finished { terminal } | Event::Removed { terminal } => {
                    if let Some(old) = terms.remove(&terminal) {
                        if old.backend_kind() == KIND_HERDR {
                            check_orphans = true;
                        }
                    }
                    wake_addr = Some(terminal);
                }
            }
        }

        if is_snapshot {
            let hub = Arc::clone(self);
            crate::util::spawn_thread(Box::new(move || {
                if let Err(e) = hub.sync_and_adopt() {
                    if !hub.stop.load(Ordering::Relaxed) {
                        (hub.log)(&format!("snapshot adopt error: {e}"));
                    }
                }
                hub.wake_all_deliveries();
                hub.wake_all_sub_turns();
                hub.wake_all_ops();
            }));
            return;
        }

        if let Some(addr) = adopt_addr {
            let hub = Arc::clone(self);
            crate::util::spawn_thread(Box::new(move || {
                if let Err(e) = hub.adopt_address(&addr) {
                    if !hub.stop.load(Ordering::Relaxed) {
                        (hub.log)(&format!("adopt {addr} error: {e}"));
                    }
                }
            }));
        }
        if check_orphans {
            let hub = Arc::clone(self);
            crate::util::spawn_thread(Box::new(move || hub.close_orphans()));
        }
        if let Some(addr) = wake_addr {
            self.wake_terminal(&addr);
        }
    }

    pub fn sync_and_adopt(&self) -> Result<(), String> {
        let _guard = self.adopt_mu.lock().unwrap();
        let recs = self
            .backend
            .list_detailed()
            .map_err(|e| e.to_string())?;

        let mut term_map: BTreeMap<String, TermRecord> = BTreeMap::new();
        for r in recs {
            term_map.insert(r.address.clone(), r);
        }

        let addrs: Vec<String> = term_map.keys().cloned().collect();
        for addr in addrs {
            let rec = match term_map.get(&addr) {
                Some(r) if needs_adoption(r) => r.clone(),
                _ => continue,
            };
            match self.adopt_one_locked(rec, &term_map) {
                Ok(updated) => {
                    term_map.insert(addr, updated);
                }
                Err(e) if e.is_not_found() => {
                    term_map.remove(&addr);
                }
                Err(e) => return Err(e.to_string()),
            }
        }

        *self.terms.write().unwrap() = term_map;
        self.close_orphans();
        Ok(())
    }

    fn close_orphans(&self) {
        let orphans: Vec<TermRecord> = {
            let terms = self.terms.read().unwrap();
            let mut live_mains = BTreeSet::new();
            let mut live_panes = BTreeSet::new();
            for (addr, rec) in terms.iter() {
                if !rec.state.is_empty() && rec.state != "live" {
                    continue;
                }
                live_panes.insert(addr.as_str());
                if let Some(a) = to_agent_record(rec) {
                    if a.tier == "main" {
                        live_mains.insert(a.id);
                    }
                }
            }
            let mut found = Vec::new();
            for rec in terms.values() {
                if rec.backend_kind() != KIND_HERDR {
                    continue;
                }
                if !rec.state.is_empty() && rec.state != "live" {
                    continue;
                }
                if rec.labels.get(LABEL_TIER).map(String::as_str) != Some("sub") {
                    continue;
                }
                let Some(parent_pane) = rec.labels.get(LABEL_PARENT_PANE).filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let parent_id = rec.labels.get(LABEL_PARENT).map(String::as_str).unwrap_or("");
                let parent_addr = format_herdr_addr(&rec.session, parent_pane);
                if !live_panes.contains(parent_addr.as_str())
                    || (!parent_id.is_empty() && !live_mains.contains(parent_id))
                {
                    found.push(rec.clone());
                }
            }
            found
        };

        for rec in orphans {
            let sub_id = rec.labels.get(LABEL_ID).map(String::as_str).unwrap_or("");
            self.finalize_orphan_turn(sub_id);
            let _ = self.kill_and_remove(&rec.address);
            self.terms.write().unwrap().remove(&rec.address);
            (self.log)(&format!(
                "closed orphan herdr subagent id={sub_id} addr={}",
                rec.address
            ));
        }
    }

    pub(crate) fn kill_and_remove(&self, addr: &str) -> Result<(), String> {
        if let Err(e) = self.backend.kill(addr) {
            if !e.is_not_found() && !e.is_finished() {
                return Err(e.to_string());
            }
        }
        for _ in 0..15 {
            match self.backend.remove(addr) {
                Ok(()) => return Ok(()),
                Err(e) if e.is_not_found() => return Ok(()),
                Err(_) => thread::sleep(Duration::from_millis(200)),
            }
        }
        Ok(())
    }

    fn adopt_address(&self, addr: &str) -> Result<(), String> {
        let _guard = self.adopt_mu.lock().unwrap();
        let fresh = match self.backend.get(addr) {
            Ok(r) => r,
            Err(e) if e.is_not_found() => return Ok(()),
            Err(e) => return Err(e.to_string()),
        };
        if !needs_adoption(&fresh) {
            self.terms
                .write()
                .unwrap()
                .insert(addr.to_string(), fresh);
            return Ok(());
        }

        let mut snapshot = self.terms.read().unwrap().clone();
        snapshot.insert(addr.to_string(), fresh.clone());

        let updated = match self.adopt_one_locked(fresh, &snapshot) {
            Ok(u) => u,
            Err(e) if e.is_not_found() => return Ok(()),
            Err(e) => return Err(e.to_string()),
        };
        self.terms
            .write()
            .unwrap()
            .insert(addr.to_string(), updated);
        Ok(())
    }

    fn adopt_one_locked(
        &self,
        mut rec: TermRecord,
        all: &BTreeMap<String, TermRecord>,
    ) -> Result<TermRecord, crate::backend::BackendError> {
        let kind = detect_kind(&rec);
        if !config::MAIN_KINDS.contains(&kind) {
            return Ok(rec);
        }

        let cwd = rec.folder().to_string();
        let project = project_root(&cwd);

        let mut taken = BTreeSet::new();
        for (addr, other) in all {
            if addr == &rec.address {
                continue;
            }
            if !other.state.is_empty() && other.state != "live" {
                continue;
            }
            if let Some(a) = to_agent_record(other) {
                if !a.id.is_empty() {
                    taken.insert(a.id);
                }
            }
        }

        let default_id = unique_main_id(&main_id(&project, kind), &taken);
        let agent_id = self
            .remembered_name(&default_id, &taken)
            .unwrap_or(default_id);
        let charter = self.remembered_charter(&agent_id);

        let mut labels = BTreeMap::new();
        labels.insert(LABEL_ID.to_string(), agent_id.clone());
        labels.insert(LABEL_TIER.to_string(), "main".to_string());
        labels.insert(LABEL_KIND.to_string(), kind.to_string());
        labels.insert(LABEL_PROJECT.to_string(), project.clone());
        labels.insert(LABEL_CHARTER.to_string(), charter.clone());
        labels.insert(LABEL_DOING.to_string(), String::new());
        if rec.backend_kind() == KIND_HERDR {
            labels.insert(
                LABEL_HERDR_AGENT.to_string(),
                rec.local_address().to_string(),
            );
        }

        self.backend.set_labels(&rec.address, &labels)?;

        for (k, v) in labels {
            if v.is_empty() {
                rec.labels.remove(&k);
            } else {
                rec.labels.insert(k, v);
            }
        }
        (self.log)(&format!(
            "adopted terminal={} id={agent_id} kind={kind} project={project}",
            rec.address
        ));
        Ok(rec)
    }

    pub(crate) fn remembered_charter(&self, agent_id: &str) -> String {
        if self.mains_path.as_os_str().is_empty() {
            return String::new();
        }
        let _guard = self.mains_mu.lock().unwrap();
        let data = read_mains_map(&self.mains_path);
        data.get(agent_id)
            .map(|e| e.charter.clone())
            .unwrap_or_default()
    }

    fn remember_charter(&self, agent_id: &str, charter: &str) -> Result<(), String> {
        if self.mains_path.as_os_str().is_empty() {
            return Ok(());
        }
        let _guard = self.mains_mu.lock().unwrap();
        let mut data = read_mains_map(&self.mains_path);
        if data
            .get(agent_id)
            .is_some_and(|cur| cur.charter == charter)
        {
            return Ok(());
        }
        let entry = data.entry(agent_id.to_string()).or_default();
        entry.charter = charter.to_string();
        entry.updated = now_unix_f64();
        write_mains_map(&self.mains_path, &data)
    }

    /// Whether the agent named `id` chose that name.
    pub(crate) fn has_chosen_name(&self, id: &str) -> bool {
        if self.mains_path.as_os_str().is_empty() {
            return false;
        }
        let _guard = self.mains_mu.lock().unwrap();
        read_mains_map(&self.mains_path)
            .get(id)
            .is_some_and(|e| e.named)
    }

    /// The name an agent chose before, for an agent whose default name is
    /// `default_id`, unless a live agent has it.
    pub(crate) fn remembered_name(&self, default_id: &str, taken: &BTreeSet<String>) -> Option<String> {
        if self.mains_path.as_os_str().is_empty() {
            return None;
        }
        let _guard = self.mains_mu.lock().unwrap();
        read_mains_map(&self.mains_path)
            .into_iter()
            .filter(|(id, e)| e.named && e.default == default_id && !taken.contains(id))
            .max_by(|a, b| a.1.updated.total_cmp(&b.1.updated))
            .map(|(id, _)| id)
    }

    /// Records that the agent now called `old_id` chose `new_id`, keeping its
    /// charter. `default_id` is its default name when `old_id` was not chosen.
    pub(crate) fn remember_name(&self, old_id: &str, new_id: &str, default_id: &str, charter: &str) -> Result<(), String> {
        if self.mains_path.as_os_str().is_empty() {
            return Ok(());
        }
        let _guard = self.mains_mu.lock().unwrap();
        let mut data = read_mains_map(&self.mains_path);
        let old = data.remove(old_id).unwrap_or_default();
        let default = if old.named { old.default } else { default_id.to_string() };
        data.insert(
            new_id.to_string(),
            MainMemoryEntry {
                charter: charter.to_string(),
                updated: now_unix_f64(),
                named: true,
                default,
            },
        );
        write_mains_map(&self.mains_path, &data)
    }

    /// Refuses a main agent's first message or subagent until it has chosen a
    /// name and said what it is doing, so others know who is asking.
    pub(crate) fn require_introduction(
        &self,
        caller: &AgentRecord,
        refused: &str,
    ) -> Result<(), HubError> {
        if caller.tier != "main" {
            return Ok(());
        }
        let named = self.has_chosen_name(&caller.id);
        let doing = !caller.doing.trim().is_empty();
        let fix = match (named, doing) {
            (true, true) => return Ok(()),
            (false, false) => "pick a name for this session and say what you are doing:\n  huddle me --name <name> --doing \"<what you are working on>\"",
            (false, true) => "pick a name for this session:\n  huddle me --name <name>",
            (true, false) => "say what you are doing:\n  huddle me --doing \"<what you are working on>\"",
        };
        let now = if named {
            String::new()
        } else {
            format!("\nYou are {}, the name huddle gave you.", caller.id)
        };
        Err(HubError::refused(format!(
            "{refused}: other agents should know who they are dealing with. First {fix}{now}\nThen try again."
        )))
    }

    /// Gives main agent `target` the name it chose. Its queued messages and
    /// open questions move with it. Refused while it has subagents, whose
    /// names carry their parent's.
    pub(crate) fn rename_main(&self, target: &AgentRecord, name: &str) -> Result<String, HubError> {
        if target.tier != "main" {
            return Err(HubError::refused(
                "a subagent keeps the name it was started with",
            ));
        }
        let new_id = trim_cap(&slug(name), 40);
        if name.trim().is_empty() || new_id.is_empty() {
            return Err(HubError::refused(format!("invalid agent name {name:?}")));
        }
        let old_id = target.id.clone();
        if new_id != old_id && !old_id.is_empty() && !self.list_subs_in(&old_id, "").is_empty() {
            return Err(HubError::refused(format!(
                "{old_id} has subagents; close them first (huddle ls, huddle close)"
            )));
        }
        let others: BTreeSet<String> = self
            .terms
            .read()
            .unwrap()
            .values()
            .filter_map(to_agent_record)
            .map(|a| a.id)
            .filter(|id| id != &old_id)
            .collect();
        if others.contains(&new_id) {
            return Err(HubError::refused(format!("the name {new_id} is taken")));
        }
        if new_id != old_id {
            let mut labels = BTreeMap::new();
            labels.insert(LABEL_ID.to_string(), new_id.clone());
            self.backend
                .set_labels(&target.terminal, &labels)
                .map_err(|e| HubError::Internal(e.to_string()))?;
            if let Some(rec) = self.terms.write().unwrap().get_mut(&target.terminal) {
                rec.labels.insert(LABEL_ID.to_string(), new_id.clone());
            }
            self.move_deliveries(&old_id, &new_id);
            self.move_questions(&old_id, &new_id);
        }
        // Until an agent chooses a name, it has the default one.
        self.remember_name(&old_id, &new_id, &old_id, &target.charter)
            .map_err(HubError::Internal)?;
        (self.log)(&format!("renamed {old_id} to {new_id}"));
        Ok(new_id)
    }

    /// Points queued messages for and from `old` at `new`.
    fn move_deliveries(&self, old: &str, new: &str) {
        let mut qs = self.q_mu.lock().unwrap();
        for tq in qs.queues.values_mut() {
            for it in tq.items.iter_mut() {
                if it.sender == old {
                    it.sender = new.to_string();
                }
            }
        }
        if let Some(mut tq) = qs.queues.remove(old) {
            for it in tq.items.iter_mut() {
                it.target_id = new.to_string();
            }
            if let Some(existing) = qs.queues.get_mut(new) {
                existing.items.extend(tq.items.drain(..));
                existing.wake.notify();
            } else {
                qs.queues.insert(new.to_string(), tq);
            }
        }
        if let Err(e) = self.persist_deliveries_locked(&qs) {
            (self.log)(&format!("persist deliveries after renaming {old} failed: {e}"));
        }
    }

    /// Points open questions asked by or of `old` at `new`.
    fn move_questions(&self, old: &str, new: &str) {
        if self.questions_dir.as_os_str().is_empty() {
            return;
        }
        let _qs = self.q_mu.lock().unwrap();
        let Ok(entries) = fs::read_dir(&self.questions_dir) else {
            return;
        };
        for e in entries.flatten() {
            let name = e.file_name();
            let Some(qid) = name.to_str().and_then(|n| n.strip_suffix(".json")) else {
                continue;
            };
            let Ok(mut q) = self.load_question_locked(qid) else {
                continue;
            };
            if q.reply.is_some() || (q.to != old && q.from != old) {
                continue;
            }
            if q.to == old {
                q.to = new.to_string();
            }
            if q.from == old {
                q.from = new.to_string();
            }
            let _ = self.save_question_locked(&q);
        }
    }

    // --- Persisted Delivery Queue (port of internal/hub/delivery.go) ---

    fn load_and_start_deliveries(self: &Arc<Self>) {
        if self.deliveries_path.as_os_str().is_empty() {
            return;
        }
        let Ok(raw) = fs::read_to_string(&self.deliveries_path) else {
            return;
        };
        let Ok(Value::Array(arr)) = json::from_str::<Value>(&raw) else {
            return;
        };
        let mut items = Vec::with_capacity(arr.len());
        for v in arr.iter() {
            if let Value::Object(o) = v {
                items.push(DeliveryItem::from_obj(o));
            }
        }
        if items.is_empty() {
            return;
        }
        let count = items.len();
        let mut to_spawn: Vec<(String, Arc<WakeSignal>)> = Vec::new();
        {
            let mut qs = self.q_mu.lock().unwrap();
            for it in items {
                let tq = qs
                    .queues
                    .entry(it.target_id.clone())
                    .or_insert_with(TargetQueue::new);
                tq.items.push_back(it);
            }
            for (target_id, tq) in qs.queues.iter_mut() {
                if !tq.items.is_empty() && !tq.running {
                    tq.running = true;
                    to_spawn.push((target_id.clone(), Arc::clone(&tq.wake)));
                }
            }
        }
        for (target_id, wake) in to_spawn {
            let hub = Arc::clone(self);
            crate::util::spawn_thread(Box::new(move || hub.run_target_worker(target_id, wake)));
        }
        (self.log)(&format!(
            "resumed {count} persisted pending delivery item(s)"
        ));
    }

    fn persist_deliveries_locked(&self, qs: &QueueState) -> Result<(), String> {
        if self.deliveries_path.as_os_str().is_empty() {
            return Ok(());
        }
        let mut arr = Array::new();
        for tq in qs.queues.values() {
            for item in &tq.items {
                arr.push(item.to_value());
            }
        }
        let encoded = format!("{}\n", json::to_string(&Value::Array(arr)));
        atomic_write_private(&self.deliveries_path, encoded.as_bytes())
    }

    /// Queues a notice for an agent: a reply to its question or news of its
    /// subagent. It shares a prompt with the other agent messages waiting.
    pub fn enqueue(
        self: &Arc<Self>,
        target_id: &str,
        target_addr: &str,
        text: &str,
    ) -> Result<(), String> {
        let item = new_delivery(target_id, target_addr, text, None, true);
        self.enqueue_item(item, false).map(|_| ())
    }

    /// Queues a message from the user (their terminal or a desktop app). It
    /// reaches the agent in a prompt of its own.
    pub fn enqueue_with_op(
        self: &Arc<Self>,
        target_id: &str,
        target_addr: &str,
        text: &str,
        op_id: Option<String>,
    ) -> Result<(), String> {
        let item = new_delivery(target_id, target_addr, text, op_id, false);
        self.enqueue_item(item, false).map(|_| ())
    }

    /// Queues `item`. An agent has at most one message waiting for each target:
    /// while one is, a new one takes its place when `replace` is set and is not
    /// queued otherwise. A message already being typed in no longer counts as
    /// waiting.
    fn enqueue_item(self: &Arc<Self>, item: DeliveryItem, replace: bool) -> Result<Queued, String> {
        let target_id = item.target_id.clone();
        let by = item.qid.clone();
        let outcome;
        let spawn_wake: Option<Arc<WakeSignal>>;
        {
            let mut qs = self.q_mu.lock().unwrap();
            let tq = qs
                .queues
                .entry(target_id.clone())
                .or_insert_with(TargetQueue::new);
            let waiting = if item.sender.is_empty() {
                None
            } else {
                tq.items
                    .iter()
                    .position(|o| o.sender == item.sender && !tq.sending.contains(&o.id))
            };
            let at = match waiting {
                Some(i) if !replace => return Ok(Queued::Waiting(tq.items[i].clone())),
                Some(i) => {
                    outcome = Queued::Replaced(std::mem::replace(&mut tq.items[i], item));
                    i
                }
                None => {
                    tq.items.push_back(item);
                    outcome = Queued::Added;
                    tq.items.len() - 1
                }
            };
            if let Err(e) = self.persist_deliveries_locked(&qs) {
                let tq = qs.queues.get_mut(&target_id).unwrap();
                match outcome {
                    Queued::Replaced(old) => tq.items[at] = old,
                    _ => {
                        tq.items.pop_back();
                    }
                }
                return Err(e);
            }
            // A replaced question never reached its target: drop it, and end a
            // `huddle ask` still waiting for its reply.
            if let Queued::Replaced(old) = &outcome {
                if !old.qid.is_empty() {
                    if let Some(w) = qs.waiters.remove(&old.qid) {
                        w.deliver(Err(by));
                    }
                    if !self.questions_dir.as_os_str().is_empty() {
                        let _ = fs::remove_file(self.question_path(&old.qid));
                    }
                }
            }
            let tq = qs.queues.get_mut(&target_id).unwrap();
            if !tq.running {
                tq.running = true;
                spawn_wake = Some(Arc::clone(&tq.wake));
            } else {
                tq.wake.notify();
                spawn_wake = None;
            }
        }

        if let Some(wake) = spawn_wake {
            let hub = Arc::clone(self);
            crate::util::spawn_thread(Box::new(move || hub.run_target_worker(target_id, wake)));
        }
        Ok(outcome)
    }

    /// The refusal for a message not queued because `old`, from the same
    /// sender, is still waiting.
    fn waiting_refusal(old: &DeliveryItem, verb: &str) -> HubError {
        let to = &old.target_id;
        let what = if old.qid.is_empty() { "message" } else { "question" };
        let body = old.text.split_once("\n\n").map_or(old.text.as_str(), |(_, b)| b);
        HubError::refused(format!(
            "not sent: your earlier {what} to {to} has not been delivered yet (waiting {}). It says:\n\n{body}\n\nTo send one message in its place: huddle {verb} --replace {to} …",
            fmt_wait(now_unix_f64() - old.queued)
        ))
    }

    fn wake_terminal(&self, addr: &str) {
        let matched_id = self
            .terms
            .read()
            .unwrap()
            .get(addr)
            .and_then(|r| r.labels.get(LABEL_ID))
            .cloned()
            .unwrap_or_default();

        let qs = self.q_mu.lock().unwrap();
        for (target_id, tq) in &qs.queues {
            if !matched_id.is_empty() && target_id == &matched_id {
                tq.wake.notify();
            } else if tq.items.front().is_some_and(|i| i.target_addr == addr) {
                tq.wake.notify();
            }
        }
        drop(qs);
        self.wake_sub_turn_by_addr(addr);
        self.wake_ops_by_addr(addr);
    }

    pub fn wake_all_deliveries(&self) {
        let qs = self.q_mu.lock().unwrap();
        for tq in qs.queues.values() {
            tq.wake.notify();
        }
    }

    fn run_target_worker(self: Arc<Self>, mut target_id: String, wake: Arc<WakeSignal>) {
        loop {
            let item = {
                let mut qs = self.q_mu.lock().unwrap();
                match worker_queue(&mut qs, &mut target_id, &wake) {
                    Some(tq) if !tq.items.is_empty() => tq.items.front().unwrap().clone(),
                    Some(tq) => {
                        tq.running = false;
                        return;
                    }
                    None => return,
                }
            };

            if self.stop.load(Ordering::Relaxed) {
                let mut qs = self.q_mu.lock().unwrap();
                if let Some(tq) = worker_queue(&mut qs, &mut target_id, &wake) {
                    tq.running = false;
                }
                return;
            }

            let (sent, done) = match self.deliver_one(&item, &wake) {
                DeliveryOutcome::Sent(ids) => (true, ids),
                DeliveryOutcome::Dropped => (false, vec![item.id.clone()]),
                DeliveryOutcome::Interrupted => {
                    let mut qs = self.q_mu.lock().unwrap();
                    if let Some(tq) = worker_queue(&mut qs, &mut target_id, &wake) {
                        tq.sending.clear();
                        tq.running = false;
                    }
                    return;
                }
            };

            let more = {
                let mut qs = self.q_mu.lock().unwrap();
                let mut persist_err = None;
                let more = if let Some(tq) = worker_queue(&mut qs, &mut target_id, &wake) {
                    tq.sending.clear();
                    let n = tq.items.len();
                    tq.items.retain(|i| !done.contains(&i.id));
                    if tq.items.len() != n {
                        if let Err(e) = self.persist_deliveries_locked(&qs) {
                            persist_err = Some(e);
                        }
                    }
                    qs.queues
                        .get(&target_id)
                        .is_some_and(|t| !t.items.is_empty())
                } else {
                    false
                };
                if let Some(e) = persist_err {
                    (self.log)(&format!("persist deliveries after {} failed: {e}", item.id));
                }
                more
            };

            if sent && more {
                if !sleep_interruptible(&self.stop, 500) {
                    let mut qs = self.q_mu.lock().unwrap();
                    if let Some(tq) = worker_queue(&mut qs, &mut target_id, &wake) {
                        tq.running = false;
                    }
                    return;
                }
            }
        }
    }

    fn deliver_one(self: &Arc<Self>, item: &DeliveryItem, wake: &WakeSignal) -> DeliveryOutcome {
        let op_id = item
            .op_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return DeliveryOutcome::Interrupted;
            }

            let addr = self.current_addr_for_target(&item.target_id, &item.target_addr);
            if addr.is_empty() {
                (self.log)(&format!(
                    "delivery dropped id={} to={}: target terminal unknown",
                    item.id, item.target_id
                ));
                if let Some(oid) = op_id {
                    self.on_op_message_dropped(oid, "The CLI exited before the message was delivered.");
                }
                return DeliveryOutcome::Dropped;
            }

            let rec = match self.backend.get(&addr) {
                Ok(r) => r,
                Err(e) => {
                    if self.stop.load(Ordering::Relaxed) {
                        return DeliveryOutcome::Interrupted;
                    }
                    if e.is_not_found() || e.is_finished() {
                        (self.log)(&format!(
                            "delivery dropped id={} to={} addr={addr}: target is gone",
                            item.id, item.target_id
                        ));
                        if let Some(oid) = op_id {
                            self.on_op_message_dropped(
                                oid,
                                "The CLI exited before the message was delivered.",
                            );
                        }
                        return DeliveryOutcome::Dropped;
                    }
                    (self.log)(&format!(
                        "delivery check failed id={} to={} addr={addr}: {e}",
                        item.id, item.target_id
                    ));
                    if !wake.wait_timeout(&self.stop, Duration::from_millis(1500)) {
                        return DeliveryOutcome::Interrupted;
                    }
                    continue;
                }
            };

            if !rec.state.is_empty() && rec.state != "live" {
                (self.log)(&format!(
                    "delivery dropped id={} to={} addr={addr}: target finished",
                    item.id, item.target_id
                ));
                if let Some(oid) = op_id {
                    self.on_op_message_dropped(oid, "The CLI exited before the message was delivered.");
                }
                return DeliveryOutcome::Dropped;
            }

            if !rec.has_status || !matches!(rec.status_state.as_str(), "idle" | "done" | "error") {
                if !wake.wait_timeout(&self.stop, Duration::from_secs(1)) {
                    return DeliveryOutcome::Interrupted;
                }
                continue;
            }

            if rec.backend_kind() == KIND_HERDR
                && rec.labels.get(LABEL_TIER).map(String::as_str) == Some("main")
            {
                if let Ok(ansi) = self.backend.read_ansi(&addr) {
                    if !screen::input_empty(&ansi) {
                        if !wake.wait_timeout(&self.stop, Duration::from_secs(2)) {
                            return DeliveryOutcome::Interrupted;
                        }
                        continue;
                    }
                }
            }

            let base_turn = rec.turn;
            let was_error = rec.status_state == "error";
            let if_status = if rec.status_state == "idle" {
                "idle"
            } else {
                ""
            };
            // Everything waiting from agents goes in one prompt; a message from the
            // user goes alone.
            let batch = self.take_batch(&item.target_id);
            let Some(first) = batch.first() else {
                return DeliveryOutcome::Sent(Vec::new());
            };
            let op_id = first
                .op_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let ids: Vec<String> = batch.iter().map(|i| i.id.clone()).collect();
            let now = now_unix_f64();
            let texts: Vec<String> = batch
                .iter()
                .map(|i| with_wait(&i.text, if i.queued > 0.0 { now - i.queued } else { 0.0 }))
                .collect();
            let text = format_batch(texts, &random_hex(3));
            match self.backend.send(&addr, &text, if_status) {
                Ok(()) => {
                    (self.log)(&format!(
                        "delivered id={} to={} addr={addr} chars={}",
                        ids.join(","),
                        item.target_id,
                        text.len()
                    ));
                    if let Some(oid) = op_id {
                        self.on_op_message_delivered(oid, &addr, base_turn, was_error);
                    } else if rec.backend_kind() == KIND_HERDR {
                        self.confirm_herdr_prompt_submitted(&addr, base_turn);
                    }
                    return DeliveryOutcome::Sent(ids);
                }
                Err(e) => {
                    if let Some(tq) = self.q_mu.lock().unwrap().queues.get_mut(&item.target_id) {
                        tq.sending.clear();
                    }
                    if self.stop.load(Ordering::Relaxed) {
                        return DeliveryOutcome::Interrupted;
                    }
                    if e.is_status_mismatch() || e.is_blocked() {
                        if !wake.wait_timeout(&self.stop, Duration::from_secs(1)) {
                            return DeliveryOutcome::Interrupted;
                        }
                        continue;
                    }
                    if e.is_not_found() || e.is_finished() {
                        (self.log)(&format!(
                            "delivery dropped id={} to={} addr={addr}: target exited during send",
                            item.id, item.target_id
                        ));
                        if let Some(oid) = op_id {
                            self.on_op_message_dropped(
                                oid,
                                "The CLI exited before the message was delivered.",
                            );
                        }
                        return DeliveryOutcome::Dropped;
                    }
                    (self.log)(&format!(
                        "delivery send error id={} to={} addr={addr}: {e} (retrying)",
                        item.id, item.target_id
                    ));
                    if !wake.wait_timeout(&self.stop, Duration::from_millis(1500)) {
                        return DeliveryOutcome::Interrupted;
                    }
                }
            }
        }
    }

    /// Picks what goes into the next prompt for `target_id` and marks it as
    /// being sent: the first waiting item alone if it is from the user, else it
    /// and every agent message after it up to the next one from the user.
    fn take_batch(&self, target_id: &str) -> Vec<DeliveryItem> {
        let mut qs = self.q_mu.lock().unwrap();
        let Some(tq) = qs.queues.get_mut(target_id) else {
            return Vec::new();
        };
        let mut batch: Vec<DeliveryItem> = Vec::new();
        for it in &tq.items {
            if !batch.is_empty() && !it.together {
                break;
            }
            batch.push(it.clone());
            if !it.together {
                break;
            }
        }
        tq.sending = batch.iter().map(|i| i.id.clone()).collect();
        batch
    }

    pub(crate) fn current_addr_for_target(&self, target_id: &str, fallback_addr: &str) -> String {
        let terms = self.terms.read().unwrap();
        for rec in terms.values() {
            if rec.labels.get(LABEL_ID).map(String::as_str) == Some(target_id) {
                return rec.address.clone();
            }
        }
        fallback_addr.to_string()
    }

    fn confirm_herdr_prompt_submitted(&self, addr: &str, base_seq: i64) {
        let check = |wait: Duration| -> bool {
            let deadline = Instant::now() + wait;
            while Instant::now() < deadline {
                if self.stop.load(Ordering::Relaxed) {
                    return true;
                }
                match self.backend.get(addr) {
                    Ok(r) => {
                        if r.turn > base_seq
                            || r.status_state == "working"
                            || r.status_state == "blocked"
                        {
                            return true;
                        }
                    }
                    Err(_) => return true,
                }
                if !sleep_interruptible(&self.stop, 300) {
                    return true;
                }
            }
            false
        };
        if check(Duration::from_secs(15)) {
            return;
        }
        let _ = self.backend.keys(addr, &["enter"]);
        let _ = check(Duration::from_secs(10));
    }

    // --- Messaging: Tell / Ask / Reply (port of internal/hub/questions.go) ---

    pub fn tell(
        self: &Arc<Self>,
        from: &FromInfo,
        via: &str,
        args: TellArgs,
    ) -> Result<TellResult, HubError> {
        self.sync_and_adopt().map_err(HubError::Internal)?;
        let caller = self.resolve_caller(from);
        let scope = self.caller_scope(from, caller.as_ref());
        let target = self.resolve_main_in_scope(&args.to, &scope)?;
        if let Some(ref c) = caller {
            if c.tier == "sub" {
                return Err(HubError::refused(REFUSE_SUB_MSG));
            }
            if c.id == target.id {
                return Err(HubError::refused("that is you"));
            }
            self.require_introduction(c, "not sent")?;
        }

        let msg = format_tell(caller.as_ref(), via, &args.text);
        let replace = args.replace.unwrap_or(false);
        let replaced = self.queue_from(caller.as_ref(), &target, &msg, "", replace, "tell")?;
        Ok(TellResult {
            to: target.id,
            replaced,
        })
    }

    /// Queues a tell or ask from `caller` (None: the user's own terminal), and
    /// says whether it took the place of the caller's earlier message.
    fn queue_from(
        self: &Arc<Self>,
        caller: Option<&AgentRecord>,
        target: &AgentRecord,
        text: &str,
        qid: &str,
        replace: bool,
        verb: &str,
    ) -> Result<bool, HubError> {
        let mut item = new_delivery(&target.id, &target.terminal, text, None, caller.is_some());
        item.sender = caller.map(|c| c.id.clone()).unwrap_or_default();
        item.qid = qid.to_string();
        match self.enqueue_item(item, replace).map_err(HubError::Internal)? {
            Queued::Added => Ok(false),
            Queued::Replaced(_) => Ok(true),
            Queued::Waiting(old) => Err(Self::waiting_refusal(&old, verb)),
        }
    }

    pub fn ask(
        self: &Arc<Self>,
        from: &FromInfo,
        via: &str,
        args: AskArgs,
        cancel: &AtomicBool,
    ) -> Result<AskResult, HubError> {
        self.sync_and_adopt().map_err(HubError::Internal)?;
        let caller = self.resolve_caller(from);
        let scope = self.caller_scope(from, caller.as_ref());
        let target = self.resolve_main_in_scope(&args.to, &scope)?;
        if let Some(ref c) = caller {
            if c.tier == "sub" {
                return Err(HubError::refused(REFUSE_SUB_MSG));
            }
            if c.id == target.id {
                return Err(HubError::refused("that is you"));
            }
            self.require_introduction(c, "not sent")?;
        }

        let from_id = caller.as_ref().map(|c| c.id.clone()).unwrap_or_default();
        let no_wait = args.no_wait.unwrap_or(false);
        let timeout_secs = args.timeout_seconds.unwrap_or(0.0);

        let (qid, waiter) = {
            let mut qs = self.q_mu.lock().unwrap();
            let qid = self.new_question_id_locked();
            let q = QuestionRecord {
                id: qid.clone(),
                from: from_id,
                caller: None,
                to: target.id.clone(),
                body: args.text.clone(),
                asked: now_unix_f64(),
                reply: None,
                replied: None,
            };
            self.save_question_locked(&q).map_err(HubError::Internal)?;
            let waiter = if !no_wait {
                let w = QuestionWaiter::new();
                qs.waiters.insert(qid.clone(), Arc::clone(&w));
                Some(w)
            } else {
                None
            };
            (qid, waiter)
        };

        let msg = format_ask(&qid, caller.as_ref(), via, &args.text);
        let replace = args.replace.unwrap_or(false);
        let replaced = match self.queue_from(caller.as_ref(), &target, &msg, &qid, replace, "ask") {
            Ok(r) => r,
            Err(e) => {
                if let Some(ref w) = waiter {
                    self.remove_waiter(&qid, w);
                }
                if !self.questions_dir.as_os_str().is_empty() {
                    let _ = fs::remove_file(self.question_path(&qid));
                }
                return Err(e);
            }
        };

        if no_wait {
            return Ok(AskResult {
                id: qid,
                to: target.id,
                queued: true,
                replaced,
                ..Default::default()
            });
        }

        let w = waiter.unwrap();
        let deadline = if timeout_secs > 0.0 {
            Some(Instant::now() + Duration::from_secs_f64(timeout_secs))
        } else {
            None
        };

        let result = {
            let mut slot = w.slot.lock().unwrap();
            loop {
                if let Some(outcome) = slot.take() {
                    let (reply, replaced_by) = match outcome {
                        Ok(reply) => (reply, None),
                        Err(by) => (String::new(), Some(by)),
                    };
                    break Ok(AskResult {
                        id: qid.clone(),
                        to: target.id.clone(),
                        reply,
                        replaced_by,
                        ..Default::default()
                    });
                }
                if cancel.load(Ordering::Relaxed) || self.stop.load(Ordering::Relaxed) {
                    break Err(HubError::Cancelled);
                }
                if let Some(dl) = deadline {
                    let now = Instant::now();
                    if now >= dl {
                        break Ok(AskResult {
                            id: qid.clone(),
                            to: target.id.clone(),
                            timed_out: true,
                            ..Default::default()
                        });
                    }
                    let step = (dl - now).min(Duration::from_millis(100));
                    let (g, _) = w.cvar.wait_timeout(slot, step).unwrap();
                    slot = g;
                } else {
                    let (g, _) = w
                        .cvar
                        .wait_timeout(slot, Duration::from_millis(100))
                        .unwrap();
                    slot = g;
                }
            }
        };

        self.remove_waiter(&qid, &w);
        result
    }

    pub fn reply(
        self: &Arc<Self>,
        from: &FromInfo,
        via: &str,
        args: ReplyArgs,
    ) -> Result<ReplyResult, HubError> {
        self.sync_and_adopt().map_err(HubError::Internal)?;
        let caller = self
            .resolve_caller(from)
            .ok_or_else(|| HubError::refused(REFUSE_NOT_AGENT))?;

        let qid = args.id.trim();
        if qid.is_empty() || qid.contains(['/', '\\']) {
            return Err(HubError::refused(format!("no question {:?}", args.id)));
        }

        let (q, delivered_to_waiter) = {
            let mut qs = self.q_mu.lock().unwrap();
            let mut q = match self.load_question_locked(qid) {
                Ok(loaded) => loaded,
                Err(LoadQErr::NotFound) => {
                    return Err(HubError::refused(format!("no question {qid:?}")));
                }
                Err(LoadQErr::Other(e)) => return Err(HubError::Internal(e)),
            };
            if q.to != caller.id {
                return Err(HubError::refused("that question was not addressed to you"));
            }
            if q.reply.is_some() {
                return Err(HubError::refused("that question already has a reply"));
            }
            q.reply = Some(args.text.clone());
            q.replied = Some(now_unix_f64());
            self.save_question_locked(&q).map_err(HubError::Internal)?;

            let delivered = if let Some(w) = qs.waiters.remove(qid) {
                w.deliver(Ok(args.text.clone()));
                true
            } else {
                false
            };
            (q, delivered)
        };

        if !delivered_to_waiter && !q.from.is_empty() {
            let notice = format_reply_notice(&q.id, &q.body, &caller, via, &args.text);
            let asker_addr = self.current_addr_for_target(&q.from, "");
            self.enqueue(&q.from, &asker_addr, &notice)
                .map_err(HubError::Internal)?;
        }

        Ok(ReplyResult {
            id: q.id,
            from: q.from,
        })
    }

    fn remove_waiter(&self, qid: &str, w: &Arc<QuestionWaiter>) {
        let mut qs = self.q_mu.lock().unwrap();
        if qs
            .waiters
            .get(qid)
            .is_some_and(|cur| Arc::ptr_eq(cur, w))
        {
            qs.waiters.remove(qid);
        }
    }

    pub(crate) fn question_path(&self, qid: &str) -> PathBuf {
        self.questions_dir.join(format!("{qid}.json"))
    }

    pub(crate) fn new_question_id_locked(&self) -> String {
        for _ in 0..64 {
            let cand = format!("q-{}", random_hex(2));
            if !self.question_path(&cand).exists() {
                return cand;
            }
        }
        format!("q-{}", random_hex(4))
    }

    pub(crate) fn save_question_locked(&self, q: &QuestionRecord) -> Result<(), String> {
        if self.questions_dir.as_os_str().is_empty() {
            return Ok(());
        }
        let encoded = format!("{}\n", json::to_string(&q.to_value()));
        atomic_write_private(&self.question_path(&q.id), encoded.as_bytes())
    }

    pub(crate) fn load_question_locked(&self, qid: &str) -> Result<QuestionRecord, LoadQErr> {
        let p = self.question_path(qid);
        let raw = match fs::read_to_string(&p) {
            Ok(s) => s,
            Err(e) if e.kind() == ErrorKind::NotFound => return Err(LoadQErr::NotFound),
            Err(e) => return Err(LoadQErr::Other(format!("read {}: {e}", p.display()))),
        };
        let val = json::from_str::<Value>(&raw)
            .map_err(|e| LoadQErr::Other(format!("parse {}: {e}", p.display())))?;
        QuestionRecord::from_value(Some(val))
            .map_err(|e| LoadQErr::Other(format!("parse {}: {e}", p.display())))
    }

    // --- Queries, `me`, `ls`, `close` ---

    pub fn list_terminals(&self) -> Result<Vec<Terminal>, HubError> {
        self.backend
            .list()
            .map_err(|e| HubError::Internal(e.to_string()))
    }

    pub fn profiles(&self) -> Result<ProfilesResult, HubError> {
        let cfg = config::load().map_err(HubError::Internal)?;
        let mut out = Vec::with_capacity(cfg.profile_order.len());
        for name in &cfg.profile_order {
            if let Some(p) = cfg.profiles.get(name) {
                if config::find_cli(&p.kind).is_some() {
                    out.push(p.to_dto());
                }
            }
        }
        Ok(ProfilesResult { profiles: out })
    }

    pub fn peers(&self, from: &FromInfo, query: &[String]) -> Result<PeersResult, HubError> {
        self.sync_and_adopt().map_err(HubError::Internal)?;
        let caller = self.resolve_caller(from);
        let you = caller.as_ref().map(|c| c.id.clone()).unwrap_or_default();
        let scope = self.caller_scope(from, caller.as_ref());

        let mains = self.list_mains_in(&scope);
        let words: Vec<String> = query
            .iter()
            .map(|w| w.trim().to_ascii_lowercase())
            .filter(|w| !w.is_empty())
            .collect();

        let filtered: Vec<AgentRecord> = mains
            .into_iter()
            .filter(|m| {
                if words.is_empty() {
                    return true;
                }
                let haystack = format!("{} {} {} {}", m.id, m.charter, m.doing, m.project)
                    .to_ascii_lowercase();
                words.iter().all(|w| haystack.contains(w.as_str()))
            })
            .collect();

        Ok(PeersResult {
            you,
            scope,
            agents: filtered,
        })
    }

    pub fn me(&self, from: &FromInfo, args: MeArgs) -> Result<AgentRecord, HubError> {
        self.sync_and_adopt().map_err(HubError::Internal)?;
        let mut caller = self
            .resolve_caller(from)
            .ok_or_else(|| HubError::refused(REFUSE_NOT_AGENT))?;

        if let Some(name) = args.name.as_deref() {
            caller.id = self.rename_main(&caller, name)?;
        }
        let mut updates = BTreeMap::new();
        let charter_changed = args.charter.is_some();
        if let Some(c) = args.charter {
            let trimmed = c.trim().to_string();
            updates.insert(LABEL_CHARTER.to_string(), trimmed.clone());
            caller.charter = trimmed;
        }
        if let Some(d) = args.doing {
            let trimmed = d.trim().to_string();
            updates.insert(LABEL_DOING.to_string(), trimmed.clone());
            caller.doing = trimmed;
        }

        if !updates.is_empty() {
            self.backend
                .set_labels(&caller.terminal, &updates)
                .map_err(|e| HubError::Internal(e.to_string()))?;
            if charter_changed && caller.tier == "main" {
                if let Err(e) = self.remember_charter(&caller.id, &caller.charter) {
                    (self.log)(&format!("remember charter failed for {}: {e}", caller.id));
                }
            }
            let mut terms = self.terms.write().unwrap();
            if let Some(rec) = terms.get_mut(&caller.terminal) {
                for (k, v) in updates {
                    if v.is_empty() {
                        rec.labels.remove(&k);
                    } else {
                        rec.labels.insert(k, v);
                    }
                }
            }
        }
        if caller.tier == "sub" {
            if let Some(tr) = self.load_turn(&caller.id) {
                caller.turn = Some(tr.to_turn_info());
            }
        }
        Ok(caller)
    }

    /// `huddle rename`: the user (or an agent, for itself) names a main agent.
    pub fn rename(&self, from: &FromInfo, args: RenameArgs) -> Result<AgentRecord, HubError> {
        self.sync_and_adopt().map_err(HubError::Internal)?;
        let caller = self.resolve_caller(from);
        let scope = self.caller_scope(from, caller.as_ref());
        let target = self.resolve_main_in_scope(&args.agent, &scope)?;
        if caller.as_ref().is_some_and(|c| c.id != target.id) {
            return Err(HubError::refused(
                "an agent chooses only its own name, with huddle me --name",
            ));
        }
        self.rename_main(&target, &args.name)?;
        self.agent_at(&target.terminal)
            .ok_or_else(|| HubError::Internal(format!("{} is gone", target.terminal)))
    }

    /// The agent record of the terminal at `addr`.
    pub(crate) fn agent_at(&self, addr: &str) -> Option<AgentRecord> {
        self.terms.read().unwrap().get(addr).and_then(to_agent_record)
    }

    pub fn list_subs(&self, from: &FromInfo) -> Result<LsResult, HubError> {
        self.sync_and_adopt().map_err(HubError::Internal)?;
        let caller = self.resolve_caller(from);
        let scope = self.caller_scope(from, caller.as_ref());
        let parent = caller.as_ref().map(|c| c.id.as_str()).unwrap_or("");
        let mut subagents = self.list_subs_in(parent, &scope);
        for s in &mut subagents {
            if let Some(tr) = self.load_turn(&s.id) {
                s.turn = Some(tr.to_turn_info());
            }
        }
        Ok(LsResult { subagents })
    }

    pub fn close(self: &Arc<Self>, from: &FromInfo, name: &str) -> Result<CloseResult, HubError> {
        self.sync_and_adopt().map_err(HubError::Internal)?;
        let caller = self.resolve_caller(from);
        let scope = self.caller_scope(from, caller.as_ref());
        let target = match caller {
            None => self
                .resolve_any_in_scope(name, &scope)
                .ok_or_else(|| HubError::refused(format!("no live agent {name:?}")))?,
            Some(ref c) => self.resolve_sub_of_caller(c, name)?,
        };
        if target.tier == "sub" {
            self.finalize_sub_turn_on_close(&target.id, "The subagent was closed.");
        }
        self.kill_and_remove(&target.terminal)
            .map_err(HubError::Internal)?;
        self.terms.write().unwrap().remove(&target.terminal);
        Ok(CloseResult { id: target.id })
    }

    pub(crate) fn list_mains_in(&self, scope: &str) -> Vec<AgentRecord> {
        let terms = self.terms.read().unwrap();
        let mut rows: Vec<AgentRecord> = terms
            .values()
            .filter_map(to_agent_record)
            .filter(|a| a.tier == "main" && in_scope(a, scope))
            .collect();
        rows.sort_by(|a, b| a.id.cmp(&b.id).then_with(|| a.terminal.cmp(&b.terminal)));
        rows
    }

    pub(crate) fn list_subs_in(&self, parent: &str, scope: &str) -> Vec<AgentRecord> {
        let terms = self.terms.read().unwrap();
        let mut rows: Vec<AgentRecord> = terms
            .values()
            .filter_map(to_agent_record)
            .filter(|a| {
                a.tier == "sub" && in_scope(a, scope) && (parent.is_empty() || a.parent == parent)
            })
            .collect();
        rows.sort_by(|a, b| a.id.cmp(&b.id));
        rows
    }

    fn resolve_main_in_scope(&self, id: &str, scope: &str) -> Result<AgentRecord, HubError> {
        for a in self.list_mains_in(scope) {
            if a.id == id {
                return Ok(a);
            }
        }
        if !scope.is_empty() {
            Err(HubError::refused(format!(
                "no running main agent {id:?} in this session; huddle peers lists them"
            )))
        } else {
            Err(HubError::refused(format!(
                "no running main agent {id:?}; huddle peers lists them"
            )))
        }
    }

    fn resolve_any_in_scope(&self, id: &str, scope: &str) -> Option<AgentRecord> {
        let terms = self.terms.read().unwrap();
        for rec in terms.values() {
            if let Some(a) = to_agent_record(rec) {
                if a.id == id && in_scope(&a, scope) {
                    return Some(a);
                }
            }
        }
        None
    }

    pub(crate) fn resolve_sub_of_caller(
        &self,
        caller: &AgentRecord,
        name: &str,
    ) -> Result<AgentRecord, HubError> {
        for s in self.list_subs_in(&caller.id, "") {
            if short_name(&s.id) == name || s.id == name {
                return Ok(s);
            }
        }
        Err(HubError::refused(format!(
            "no subagent {name:?} of yours; huddle ls lists them"
        )))
    }

    pub(crate) fn resolve_caller(&self, from: &FromInfo) -> Option<AgentRecord> {
        let pane_id = from.env_val("HERDR_PANE_ID");
        let term_id = from.env_val("HC_TERMINAL_ID");
        let huddle_id = from.env_val("HUDDLE_ID");

        let terms = self.terms.read().unwrap();
        if !pane_id.is_empty() {
            let explicit_sess = !from.env_val("HUDDLE_HERDR_SESSION").trim().is_empty()
                || !parse_herdr_session_from_socket(from.env_val("HERDR_SOCKET_PATH")).is_empty();
            let q_addr = format_herdr_addr(&herdr_session_from_env(from), pane_id);
            if let Some(rec) = terms.get(&q_addr) {
                return to_agent_record(rec);
            }
            if !explicit_sess {
                for rec in terms.values() {
                    if rec.backend_kind() == KIND_HERDR && rec.local_address() == pane_id {
                        if let Some(a) = to_agent_record(rec) {
                            return Some(a);
                        }
                    }
                }
            }
            return None;
        }
        if !term_id.is_empty() {
            if let Some(rec) = terms.get(term_id) {
                if let Some(a) = to_agent_record(rec) {
                    return Some(a);
                }
            }
        }
        if !huddle_id.is_empty() {
            for rec in terms.values() {
                if let Some(a) = to_agent_record(rec) {
                    if a.id == huddle_id {
                        return Some(a);
                    }
                }
            }
        }
        None
    }

    pub(crate) fn resolve_agent_by_id_or_addr(&self, ref_str: &str) -> Result<AgentRecord, HubError> {
        let r = ref_str.trim();
        if r.is_empty() {
            return Err(HubError::refused("agent name is required"));
        }
        let terms = self.terms.read().unwrap();
        if let Some(rec) = terms.get(r) {
            if let Some(a) = to_agent_record(rec) {
                return Ok(a);
            }
        }
        let mut matches: Vec<AgentRecord> = terms
            .values()
            .filter_map(to_agent_record)
            .filter(|a| a.id == r)
            .collect();
        match matches.len() {
            0 => Err(HubError::refused(format!("no live agent {r:?}"))),
            1 => Ok(matches.remove(0)),
            _ => {
                matches.sort_by(|a, b| a.terminal.cmp(&b.terminal));
                let where_list: Vec<String> = matches
                    .iter()
                    .map(|a| format!("{} in {}", a.terminal, a.scope))
                    .collect();
                Err(HubError::refused(format!(
                    "several agents are named {r:?} ({}); give the address instead",
                    where_list.join(", ")
                )))
            }
        }
    }

    pub(crate) fn caller_scope(&self, from: &FromInfo, caller: Option<&AgentRecord>) -> String {
        if let Some(c) = caller {
            return c.scope.clone();
        }
        if !from.env_val("HERDR_PANE_ID").is_empty()
            || !from.env_val("HERDR_SOCKET_PATH").is_empty()
            || !from.env_val("HUDDLE_HERDR_SESSION").is_empty()
        {
            return herdr_scope(&herdr_session_from_env(from));
        }
        if !from.env_val("HC_TERMINAL_ID").is_empty() {
            return SCOPE_HERDR_APP.to_string();
        }
        String::new()
    }
}

pub(crate) enum LoadQErr {
    NotFound,
    Other(String),
}

fn herdr_session_from_env(from: &FromInfo) -> String {
    let s = from.env_val("HUDDLE_HERDR_SESSION").trim();
    if !s.is_empty() {
        return s.to_string();
    }
    let s = parse_herdr_session_from_socket(from.env_val("HERDR_SOCKET_PATH"));
    if !s.is_empty() {
        return s;
    }
    "default".to_string()
}

fn in_scope(a: &AgentRecord, scope: &str) -> bool {
    scope.is_empty() || a.scope == scope
}

fn needs_adoption(rec: &TermRecord) -> bool {
    let kind = detect_kind(rec);
    if !config::MAIN_KINDS.contains(&kind) {
        return false;
    }
    let tier = rec.labels.get(LABEL_TIER).map(String::as_str).unwrap_or("");
    if !tier.is_empty() && tier != "main" {
        return false;
    }
    let id = rec.labels.get(LABEL_ID).map(String::as_str).unwrap_or("");
    let lbl_kind = rec.labels.get(LABEL_KIND).map(String::as_str).unwrap_or("");
    if !id.is_empty() && tier == "main" && lbl_kind == kind {
        return false;
    }
    true
}

pub fn to_agent_record(rec: &TermRecord) -> Option<AgentRecord> {
    if !rec.state.is_empty() && rec.state != "live" {
        return None;
    }
    let id = rec.labels.get(LABEL_ID)?.as_str();
    let tier = rec.labels.get(LABEL_TIER)?.as_str();
    if id.is_empty() || (tier != "main" && tier != "sub") {
        return None;
    }

    let mut kind = rec.labels.get(LABEL_KIND).cloned().unwrap_or_default();
    if tier == "main" {
        let detected = detect_kind(rec);
        if (!kind.is_empty() && !config::MAIN_KINDS.contains(&kind.as_str()))
            || (!detected.is_empty() && !config::MAIN_KINDS.contains(&detected)) {
            return None;
        }
        if detected.is_empty() {
            let managed = rec
                .labels
                .get(LABEL_MANAGED)
                .map(String::as_str)
                .unwrap_or("");
            if managed != "1" || kind.is_empty() || rec.reported {
                return None;
            }
        } else if kind.is_empty() {
            kind = detected.to_string();
        }
    }

    let project = rec
        .labels
        .get(LABEL_PROJECT)
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| rec.folder().to_string());
    let state = if rec.status_state.is_empty() {
        "starting".to_string()
    } else {
        rec.status_state.clone()
    };

    Some(AgentRecord {
        id: id.to_string(),
        backend: rec.backend_kind().to_string(),
        session: rec.session.clone(),
        scope: rec.scope(),
        tier: tier.to_string(),
        kind,
        profile: rec.labels.get(LABEL_PROFILE).cloned().unwrap_or_default(),
        parent: rec.labels.get(LABEL_PARENT).cloned().unwrap_or_default(),
        terminal: rec.address.clone(),
        project,
        cwd: rec.folder().to_string(),
        state,
        charter: rec.labels.get(LABEL_CHARTER).cloned().unwrap_or_default(),
        doing: rec.labels.get(LABEL_DOING).cloned().unwrap_or_default(),
        description: rec
            .labels
            .get(LABEL_DESCRIPTION)
            .cloned()
            .unwrap_or_default(),
        turn_count: rec.turn,
        turn: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{BackendError, RunOptions, KIND_HC};

    struct FakeBackend {
        terms: Mutex<BTreeMap<String, TermRecord>>,
        delivered: Mutex<Vec<(String, String)>>,
        killed: Mutex<Vec<String>>,
    }

    impl FakeBackend {
        fn new(list: Vec<TermRecord>) -> Arc<Self> {
            let mut map = BTreeMap::new();
            for r in list {
                map.insert(r.address.clone(), r);
            }
            Arc::new(Self {
                terms: Mutex::new(map),
                delivered: Mutex::new(Vec::new()),
                killed: Mutex::new(Vec::new()),
            })
        }
    }

    impl Backend for FakeBackend {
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
        fn read(&self, _addr: &str, _lines: usize) -> Result<String, BackendError> {
            Ok("❯ \n".into())
        }
        fn read_ansi(&self, _addr: &str) -> Result<String, BackendError> {
            Ok("❯ \x1b[2mAsk anything\x1b[0m\n".into())
        }
        fn send(&self, addr: &str, text: &str, _if_status: &str) -> Result<(), BackendError> {
            self.delivered
                .lock()
                .unwrap()
                .push((addr.to_string(), text.to_string()));
            // Advance turn so confirm_herdr_prompt_submitted returns immediately.
            if let Some(r) = self.terms.lock().unwrap().get_mut(addr) {
                r.turn += 1;
            }
            Ok(())
        }
        fn send_force(&self, addr: &str, text: &str) -> Result<(), BackendError> {
            self.send(addr, text, "")
        }
        fn keys(&self, _addr: &str, _keys: &[&str]) -> Result<(), BackendError> {
            Ok(())
        }
        fn interrupt(&self, _addr: &str) -> Result<(), BackendError> {
            Ok(())
        }
        fn kill(&self, addr: &str) -> Result<(), BackendError> {
            self.killed.lock().unwrap().push(addr.to_string());
            self.terms.lock().unwrap().remove(addr);
            Ok(())
        }
        fn remove(&self, _addr: &str) -> Result<(), BackendError> {
            Ok(())
        }
        fn run(&self, opts: &RunOptions) -> Result<TermRecord, BackendError> {
            let rec = TermRecord {
                backend: opts.backend.clone(),
                session: opts.session.clone(),
                address: format!("spawn-{}", opts.name),
                raw_address: format!("spawn-{}", opts.name),
                state: "live".into(),
                reported: true,
                has_status: true,
                status_app: opts.kind.clone(),
                status_state: "idle".into(),
                cwd: opts.cwd.clone(),
                labels: opts.labels.clone(),
                ..Default::default()
            };
            self.terms
                .lock()
                .unwrap()
                .insert(rec.address.clone(), rec.clone());
            Ok(rec)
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

    fn env_from(pairs: &[(&str, &str)]) -> FromInfo {
        let mut map = BTreeMap::new();
        for &(k, v) in pairs {
            map.insert(k.to_string(), v.to_string());
        }
        FromInfo {
            pid: 1234,
            cwd: None,
            env: if map.is_empty() { None } else { Some(map) },
        }
    }

    #[test]
    fn slug_and_main_id_rules() {
        assert_eq!(slug("My_Project 2"), "my-project-2");
        assert_eq!(slug("123app"), "w-123app");
        assert_eq!(slug("___"), "w");
        assert_eq!(main_id("/Users/dev/huddle", "claude"), "huddle-claude");
        assert_eq!(main_id("/Users/dev/huddle", "huddle-agy"), "huddle-agy");

        let mut taken = BTreeSet::new();
        taken.insert("huddle-claude".to_string());
        assert_eq!(unique_main_id("huddle-claude", &taken), "huddle-claude-2");
        let long = main_id("/w/matrix-runtime-rs-reborn-project", "claude");
        assert_eq!(long, "matrix-runtime-rs-reborn-project-claude");
        let taken: BTreeSet<String> = [long.clone()].into_iter().collect();
        assert_eq!(unique_main_id(&long, &taken), "matrix-runtime-rs-reborn-projec-claude-2");
    }

    #[test]
    fn cursor_is_only_visible_to_huddle_as_a_labeled_subagent() {
        let mut rec = TermRecord {
            state: "live".into(), reported: true, has_status: true,
            status_app: "cursor-agent".into(), ..Default::default()
        };
        assert!(!needs_adoption(&rec));
        assert!(to_agent_record(&rec).is_none());
        rec.labels.insert(LABEL_ID.into(), "probe".into());
        rec.labels.insert(LABEL_KIND.into(), "cursor".into());
        rec.labels.insert(LABEL_TIER.into(), "main".into());
        assert!(to_agent_record(&rec).is_none());
        rec.labels.insert(LABEL_TIER.into(), "sub".into());
        assert_eq!(to_agent_record(&rec).unwrap().kind, "cursor");
    }

    #[test]
    fn detect_kind_matches_status_app_and_argv() {
        let mut r = TermRecord {
            state: "live".into(),
            reported: true,
            has_status: true,
            status_app: "claude-code".into(),
            ..Default::default()
        };
        assert_eq!(detect_kind(&r), "claude");
        r.status_app = "kimi-code".into();
        assert_eq!(detect_kind(&r), "kimi");
        r.status_app = "antigravity".into();
        assert_eq!(detect_kind(&r), "agy");
        r.status_app = "unknown".into();
        r.foreground_argv = vec!["/opt/homebrew/bin/codex".into()];
        assert_eq!(detect_kind(&r), "codex");
        r.state = "finished".into();
        assert_eq!(detect_kind(&r), "");
    }

    #[test]
    fn session_scoping_tell_ask_reply_and_orphan_cleanup() {
        let dir = std::env::temp_dir().join(format!("huddle-hub-test-{}", random_hex(4)));
        fs::create_dir_all(&dir).unwrap();

        let hc_addr = "t1".to_string();
        let h_a1 = format_herdr_addr("sess-a", "w1:t1:p1");
        let h_a2 = format_herdr_addr("sess-a", "w2:t1:p1");
        let h_sub = format_herdr_addr("sess-a", "w1:t2:p2");

        let mut sub_labels = BTreeMap::new();
        sub_labels.insert(LABEL_ID.into(), "alpha-claude/s1".into());
        sub_labels.insert(LABEL_TIER.into(), "sub".into());
        sub_labels.insert(LABEL_PARENT.into(), "alpha-claude".into());
        sub_labels.insert(LABEL_PARENT_PANE.into(), "w1:t1:p1".into());
        sub_labels.insert(LABEL_KIND.into(), "claude".into());
        sub_labels.insert(LABEL_PROFILE.into(), "claude".into());
        sub_labels.insert(LABEL_PROJECT.into(), dir.join("alpha").display().to_string());

        let fb = FakeBackend::new(vec![
            TermRecord {
                backend: KIND_HC.into(),
                address: hc_addr.clone(),
                raw_address: hc_addr,
                state: "live".into(),
                reported: true,
                has_status: true,
                status_app: "claude-code".into(),
                status_state: "idle".into(),
                cwd: dir.join("hcproj").display().to_string(),
                ..Default::default()
            },
            TermRecord {
                backend: KIND_HERDR.into(),
                session: "sess-a".into(),
                address: h_a1.clone(),
                raw_address: "w1:t1:p1".into(),
                state: "live".into(),
                reported: true,
                has_status: true,
                status_app: "claude".into(),
                status_state: "idle".into(),
                cwd: dir.join("alpha").display().to_string(),
                ..Default::default()
            },
            TermRecord {
                backend: KIND_HERDR.into(),
                session: "sess-a".into(),
                address: h_a2.clone(),
                raw_address: "w2:t1:p1".into(),
                state: "live".into(),
                reported: true,
                has_status: true,
                status_app: "codex".into(),
                status_state: "idle".into(),
                cwd: dir.join("beta").display().to_string(),
                ..Default::default()
            },
            TermRecord {
                backend: KIND_HERDR.into(),
                session: "sess-a".into(),
                address: h_sub.clone(),
                raw_address: "w1:t2:p2".into(),
                state: "live".into(),
                reported: true,
                has_status: true,
                status_app: "claude".into(),
                status_state: "idle".into(),
                cwd: dir.join("alpha").display().to_string(),
                labels: sub_labels,
                ..Default::default()
            },
        ]);

        let stop = Arc::new(AtomicBool::new(false));
        let hub = Hub::new(
            fb.clone(),
            dir.join("mains.json"),
            dir.join("deliveries.json"),
            dir.join("questions"),
            dir.join("turns"),
            dir.join("results"),
            dir.join("ops"),
            Arc::clone(&stop),
            Arc::new(|_| {}),
        );
        let handle = hub.start();

        // Stale HC_TERMINAL_ID is ignored when HERDR_PANE_ID is present.
        let herdr_caller = env_from(&[
            ("HC_TERMINAL_ID", "t1"),
            ("HERDR_PANE_ID", "w1:t1:p1"),
            ("HERDR_SOCKET_PATH", "/tmp/xdg/herdr/sessions/sess-a/herdr.sock"),
        ]);
        let hc_shell = env_from(&[("HC_TERMINAL_ID", "t9")]);
        let plain = env_from(&[]);

        let p_herdr = hub.peers(&herdr_caller, &[]).unwrap();
        assert_eq!(p_herdr.scope, "herdr:sess-a");
        assert_eq!(p_herdr.agents.len(), 2);

        let p_hc = hub.peers(&hc_shell, &[]).unwrap();
        assert_eq!(p_hc.scope, SCOPE_HERDR_APP);
        assert_eq!(p_hc.agents.len(), 1);
        assert_eq!(p_hc.agents[0].id, "hcproj-claude");

        let p_plain = hub.peers(&plain, &[]).unwrap();
        assert_eq!(p_plain.scope, "");
        assert_eq!(p_plain.agents.len(), 3);

        // A plain shell in sess-b with the same local pane ID ("w2:t1:p1") as beta-codex in sess-a
        // must NOT resolve to sess-a's agent and must stay scoped to herdr:sess-b.
        let sess_b_shell = env_from(&[
            ("HERDR_PANE_ID", "w2:t1:p1"),
            ("HERDR_SOCKET_PATH", "/tmp/xdg/herdr/sessions/sess-b/herdr.sock"),
        ]);
        let p_b = hub.peers(&sess_b_shell, &[]).unwrap();
        assert_eq!(p_b.scope, "herdr:sess-b");
        assert_eq!(p_b.you, "");
        assert!(p_b.agents.is_empty());

        // Cross-session tell is refused with Go's exact wording.
        match hub.tell(
            &herdr_caller,
            "cli",
            TellArgs {
                to: "hcproj-claude".into(),
                text: "cross".into(),
                replace: None,
            },
        ) {
            Err(HubError::Refused(m)) => assert!(m.contains("in this session"), "got: {m}"),
            Err(other) => panic!("expected refused, got {other:?}"),
            Ok(r) => panic!("expected refused, got Ok({})", r.to),
        }

        // An agent says who it is before it asks anything.
        let cancel = AtomicBool::new(false);
        let unintroduced = hub.ask(
            &herdr_caller,
            "cli",
            AskArgs {
                to: "beta-codex".into(),
                text: "ping?".into(),
                no_wait: Some(true),
                ..Default::default()
            },
            &cancel,
        );
        match unintroduced {
            Err(HubError::Refused(m)) => assert!(m.contains("huddle me --name"), "got: {m}"),
            _ => panic!("expected the introduction refusal"),
        }
        // Keeping its name is a choice too, and allowed while it has a subagent.
        let me = hub
            .me(
                &herdr_caller,
                MeArgs {
                    name: Some("alpha-claude".into()),
                    doing: Some("testing".into()),
                    charter: None,
                },
            )
            .unwrap();
        assert_eq!(me.id, "alpha-claude");

        // Same-session ask (--no-wait) + reply delivers async reply notice.
        let ask_res = hub
            .ask(
                &herdr_caller,
                "cli",
                AskArgs {
                    to: "beta-codex".into(),
                    text: "ping?".into(),
                    no_wait: Some(true),
                    timeout_seconds: None,
                    replace: None,
                },
                &cancel,
            )
            .unwrap();
        assert!(ask_res.queued);
        let qid = ask_res.id;

        let beta_caller = env_from(&[
            ("HERDR_PANE_ID", "w2:t1:p1"),
            ("HUDDLE_HERDR_SESSION", "sess-a"),
        ]);
        hub.reply(
            &beta_caller,
            "cli",
            ReplyArgs {
                id: qid.clone(),
                text: "pong".into(),
            },
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if fb.delivered.lock().unwrap().len() >= 2 {
                break;
            }
            thread::sleep(Duration::from_millis(30));
        }
        let msgs = fb.delivered.lock().unwrap().clone();
        assert!(msgs.len() >= 2, "expected question + reply notice, got {}", msgs.len());
        assert!(msgs.iter().any(|(a, m)| a == &h_a2 && m.contains(&qid)));
        assert!(msgs.iter().any(|(a, m)| a == &h_a1 && m.contains("pong")));

        // Removing parent pane triggers close_orphans for herdr subagent.
        fb.terms.lock().unwrap().remove(&h_a1);
        hub.sync_and_adopt().unwrap();
        assert_eq!(*fb.killed.lock().unwrap(), vec![h_sub]);

        stop.store(true, Ordering::SeqCst);
        hub.wake_all_deliveries();
        let _ = handle.join();
        let _ = fs::remove_dir_all(&dir);
    }
}
