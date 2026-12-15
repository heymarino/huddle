use crate::backend::{
    obj_bool, obj_i64, obj_str, obj_str_map, obj_str_vec, Backend, BackendError, Event, RunOptions,
    TermRecord, KIND_HC,
};
use crate::config;
use crate::paths;
use miniserde::json::{self, Object, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Default)]
pub struct HcBackend {
    pub bin: Option<PathBuf>,
}

impl HcBackend {
    pub fn with_bin(bin: PathBuf) -> Self {
        Self { bin: Some(bin) }
    }

    fn resolve_bin(&self) -> Result<PathBuf, BackendError> {
        if let Some(ref p) = self.bin {
            return Ok(p.clone());
        }
        find_hc().map_err(BackendError::Other)
    }
}

pub fn find_hc() -> Result<PathBuf, String> {
    if let Some(p) = config::look_path("hc") {
        return Ok(p);
    }
    let home = paths::home_dir()?;
    let name = if cfg!(windows) { "hc.exe" } else { "hc" };
    let cand = home.join(".local").join("bin").join(name);
    if cand.is_file() {
        return Ok(cand);
    }
    Err(format!(
        "hc executable not found on PATH or at {}",
        cand.display()
    ))
}

// Huddle owns only local hc terminals. Remote addresses are machine/tN.
// Keep the GUI and the user's hc CLI federated; reject nonlocal operations here.
fn local_id(addr: &str) -> bool {
    addr.strip_prefix('t').is_some_and(|id| {
        !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    })
}

fn require_local(addr: &str) -> Result<(), BackendError> {
    if local_id(addr) {
        Ok(())
    } else {
        Err(BackendError::Other(
            "Huddle requires a local hc terminal ID".into(),
        ))
    }
}

fn run_hc(bin: &PathBuf, args: &[&str]) -> Result<String, BackendError> {
    let out = Command::new(bin)
        .env_remove("HC_MACHINE")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| {
            BackendError::Other(format!("hc {}: {e}", args.first().copied().unwrap_or("")))
        })?;
    if !out.status.success() {
        let code = out.status.code().unwrap_or(-1);
        return Err(classify_hc_error(code, &out.stderr));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn classify_hc_error(exit_code: i32, stderr: &[u8]) -> BackendError {
    let trimmed = String::from_utf8_lossy(stderr).trim().to_string();
    let mut kind = String::new();
    let mut msg = trimmed.clone();
    if let Ok(Value::Object(root)) = json::from_str::<Value>(&trimmed) {
        if let Some(Value::Object(err_obj)) = root.get("error") {
            if let Some(k) = obj_str(err_obj, "kind") {
                kind = k;
            }
            if let Some(m) = obj_str(err_obj, "message") {
                msg = m;
            }
        }
    }
    let detail = if msg.is_empty() {
        format!("hc exited with status {exit_code}")
    } else {
        msg
    };
    if kind == "not_found" || exit_code == 3 {
        BackendError::NotFound(format!("terminal not found: {detail}"))
    } else if kind == "blocked" || exit_code == 9 {
        BackendError::Blocked(format!("terminal is blocked: {detail}"))
    } else if kind == "status_mismatch" || exit_code == 10 {
        BackendError::StatusMismatch(format!("terminal status mismatch: {detail}"))
    } else if kind == "finished" || exit_code == 11 {
        BackendError::Finished(format!("terminal has finished: {detail}"))
    } else {
        BackendError::Other(detail)
    }
}

impl Backend for HcBackend {
    fn list_detailed(&self) -> Result<Vec<TermRecord>, BackendError> {
        let bin = self.resolve_bin()?;
        let raw = run_hc(&bin, &["ls", "--json"])?;
        let root = match json::from_str::<Value>(&raw) {
            Ok(Value::Object(o)) => o,
            _ => {
                return Err(BackendError::Other(
                    "parse hc ls --json: expected JSON object".into(),
                ))
            }
        };
        let terms = match root.get("terminals") {
            Some(Value::Array(arr)) => arr,
            _ => return Ok(Vec::new()),
        };

        let mut live_items = Vec::new();
        for v in terms.iter() {
            let Value::Object(obj) = v else { continue };
            let state = obj_str(obj, "state").unwrap_or_default();
            if !state.is_empty() && state != "live" {
                continue;
            }
            let addr = obj_str(obj, "address").unwrap_or_default();
            if !local_id(&addr) {
                continue;
            }
            live_items.push((
                addr,
                obj_str(obj, "agent").unwrap_or_default(),
                obj_str(obj, "name").unwrap_or_default(),
                obj_str(obj, "parent").unwrap_or_default(),
                obj_str(obj, "cwd").unwrap_or_default(),
                obj_str(obj, "status").unwrap_or_default(),
            ));
        }

        let mut out = Vec::with_capacity(live_items.len());
        for (addr, agent_hint, name, parent, cwd, status) in live_items {
            match run_hc(&bin, &["get", &addr, "--json"]) {
                Ok(raw_get) => {
                    let Value::Object(g) = json::from_str::<Value>(&raw_get).map_err(|e| {
                        BackendError::Other(format!("parse hc get {addr} --json: {e}"))
                    })?
                    else {
                        continue;
                    };
                    let mut rec = map_get_object(&g);
                    if !rec.state.is_empty() && rec.state != "live" {
                        continue;
                    }
                    if rec.address.is_empty() {
                        rec.address = addr.clone();
                        rec.raw_address = addr.clone();
                    }
                    if rec.address != addr {
                        continue;
                    }
                    if rec.name.is_empty() {
                        rec.name = name;
                    }
                    if rec.parent.is_empty() {
                        rec.parent = parent;
                    }
                    if rec.cwd.is_empty() {
                        rec.cwd = cwd;
                    }
                    if rec.status_state.is_empty() {
                        rec.status_state = status;
                    }
                    rec.agent_hint = agent_hint;
                    out.push(rec);
                }
                Err(e) if e.is_not_found() => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    fn get(&self, addr: &str) -> Result<TermRecord, BackendError> {
        require_local(addr)?;
        let bin = self.resolve_bin()?;
        let raw = run_hc(&bin, &["get", addr, "--json"])?;
        match json::from_str::<Value>(&raw) {
            Ok(Value::Object(g)) => {
                let mut rec = map_get_object(&g);
                if rec.address != addr {
                    return Err(BackendError::Other(
                        "hc returned a mismatched terminal".into(),
                    ));
                }
                // Cursor has no lifecycle event for entering a shell approval dialog.
                if rec.status_state == "working" && rec.status_app == "cursor-agent"
                    && rec.labels.get("huddle.tier").is_some_and(|tier| tier == "sub")
                    && self.read(addr, 0).is_ok_and(|screen| cursor_shell_approval(&screen))
                {
                    rec.status_state = "blocked".into();
                }
                Ok(rec)
            }
            _ => Err(BackendError::Other(format!(
                "parse hc get {addr} --json: expected JSON object"
            ))),
        }
    }

    fn set_labels(
        &self,
        addr: &str,
        labels: &BTreeMap<String, String>,
    ) -> Result<(), BackendError> {
        if labels.is_empty() {
            return Ok(());
        }
        require_local(addr)?;
        let bin = self.resolve_bin()?;
        let pairs: Vec<String> = labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let mut args: Vec<&str> = Vec::with_capacity(4 + pairs.len());
        args.push("label");
        args.push("--json");
        args.push("--");
        args.push(addr);
        for p in &pairs {
            args.push(p.as_str());
        }
        run_hc(&bin, &args)?;
        Ok(())
    }

    fn read(&self, addr: &str, lines: usize) -> Result<String, BackendError> {
        require_local(addr)?;
        let bin = self.resolve_bin()?;
        let lines_str = lines.to_string();
        let raw = run_hc(&bin, &["read", "--lines", &lines_str, "--", addr])?;
        Ok(raw.replace("\r\n", "\n"))
    }

    fn read_ansi(&self, addr: &str) -> Result<String, BackendError> {
        self.read(addr, 0)
    }

    fn send(&self, addr: &str, text: &str, if_status: &str) -> Result<(), BackendError> {
        require_local(addr)?;
        let bin = self.resolve_bin()?;
        let mut args = vec!["send", "--json"];
        if !if_status.is_empty() {
            args.push("--if");
            args.push(if_status);
        }
        args.push("--");
        args.push(addr);
        args.push(text);
        run_hc(&bin, &args)?;
        Ok(())
    }

    fn send_force(&self, addr: &str, text: &str) -> Result<(), BackendError> {
        require_local(addr)?;
        let bin = self.resolve_bin()?;
        run_hc(&bin, &["send", "--json", "--force", "--", addr, text])?;
        Ok(())
    }

    fn keys(&self, addr: &str, keys: &[&str]) -> Result<(), BackendError> {
        if keys.is_empty() {
            return Ok(());
        }
        require_local(addr)?;
        let bin = self.resolve_bin()?;
        let mut args = Vec::with_capacity(4 + keys.len());
        args.push("keys");
        args.push("--json");
        args.push("--");
        args.push(addr);
        args.extend_from_slice(keys);
        run_hc(&bin, &args)?;
        Ok(())
    }

    fn interrupt(&self, addr: &str) -> Result<(), BackendError> {
        require_local(addr)?;
        let bin = self.resolve_bin()?;
        run_hc(&bin, &["interrupt", "--json", "--", addr])?;
        Ok(())
    }

    fn kill(&self, addr: &str) -> Result<(), BackendError> {
        require_local(addr)?;
        let bin = self.resolve_bin()?;
        run_hc(&bin, &["kill", "--json", "--", addr])?;
        Ok(())
    }

    fn remove(&self, addr: &str) -> Result<(), BackendError> {
        require_local(addr)?;
        let bin = self.resolve_bin()?;
        run_hc(&bin, &["rm", "--json", "--", addr])?;
        Ok(())
    }

    fn run(&self, opts: &RunOptions) -> Result<TermRecord, BackendError> {
        let bin = self.resolve_bin()?;
        let mut owned: Vec<String> = vec!["run".into(), "--json".into(), "--bg".into()];
        if opts.no_notify {
            owned.push("--no-notify".into());
        }
        if opts.keep {
            owned.push("--keep".into());
        }
        if !opts.parent.is_empty() {
            require_local(&opts.parent)?;
            owned.push("--parent".into());
            owned.push(opts.parent.clone());
        } else {
            owned.push("--no-parent".into());
        }
        if !opts.name.is_empty() {
            owned.push("--name".into());
            owned.push(opts.name.clone());
        }
        if !opts.cwd.is_empty() {
            owned.push("--cwd".into());
            owned.push(opts.cwd.clone());
        }
        for (k, v) in &opts.labels {
            if !v.is_empty() {
                owned.push("--label".into());
                owned.push(format!("{k}={v}"));
            }
        }
        owned.push("--".into());
        if !opts.env.is_empty() && !cfg!(windows) {
            owned.push("env".into());
            for (k, v) in &opts.env {
                owned.push(format!("{k}={v}"));
            }
        }
        owned.extend(opts.argv.iter().cloned());

        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        let raw = run_hc(&bin, &refs)?;
        let Value::Object(o) = json::from_str::<Value>(&raw)
            .map_err(|e| BackendError::Other(format!("parse hc run --json: {e}")))?
        else {
            return Err(BackendError::Other(
                "parse hc run --json: expected object".into(),
            ));
        };
        let addr = obj_str(&o, "address").unwrap_or_default();
        require_local(&addr)?;
        Ok(TermRecord {
            backend: KIND_HC.to_string(),
            address: addr.clone(),
            raw_address: addr,
            name: obj_str(&o, "name").unwrap_or_default(),
            parent: obj_str(&o, "parent").unwrap_or_default(),
            cwd: obj_str(&o, "cwd").unwrap_or_default(),
            state: obj_str(&o, "state").unwrap_or_default(),
            turn: obj_i64(&o, "turn").unwrap_or(0),
            labels: opts.labels.clone(),
            ..Default::default()
        })
    }

    fn watch_events(
        &self,
        stop: Arc<AtomicBool>,
        on_event: Arc<dyn Fn(Event) + Send + Sync>,
    ) -> Result<(), BackendError> {
        let bin = self.resolve_bin()?;
        let mut child = Command::new(&bin)
            .env_remove("HC_MACHINE")
            .args(["events", "--json"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| BackendError::Other(format!("start hc events: {e}")))?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| BackendError::Other("hc events stdout unavailable".into()))?;
        let child_slot = Arc::new(Mutex::new(Some(child)));
        let killer_slot = Arc::clone(&child_slot);
        let killer_stop = Arc::clone(&stop);
        let done_flag = Arc::new(AtomicBool::new(false));
        let killer_done = Arc::clone(&done_flag);

        let killer = crate::util::spawn_thread(Box::new(move || {
            while !killer_done.load(Ordering::Relaxed) {
                if killer_stop.load(Ordering::Relaxed) {
                    if let Ok(mut guard) = killer_slot.lock() {
                        if let Some(ref mut c) = *guard {
                            let _ = c.kill();
                        }
                    }
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
        }));

        let reader = BufReader::new(stdout);
        for line_res in reader.lines() {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            match line_res {
                Ok(line) => {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        if let Some(ev) = parse_event_line(trimmed) {
                            on_event(ev);
                        }
                    }
                }
                Err(_) => break,
            }
        }

        done_flag.store(true, Ordering::Relaxed);
        let status = child_slot
            .lock()
            .ok()
            .and_then(|mut g| g.take())
            .and_then(|mut c| {
                if stop.load(Ordering::Relaxed) {
                    let _ = c.kill();
                }
                c.wait().ok()
            });
        let _ = killer.join();

        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        match status {
            Some(st) if st.success() => Ok(()),
            Some(st) => Err(BackendError::Other(format!(
                "hc events ended with status {}",
                st.code().unwrap_or(-1)
            ))),
            None => Err(BackendError::Other("hc events stream ended".into())),
        }
    }
}

pub fn parse_event_line(line: &str) -> Option<Event> {
    let Value::Object(root) = json::from_str::<Value>(line).ok()? else {
        return None;
    };

    let method = obj_str(&root, "method").unwrap_or_default();
    if method.is_empty() {
        if let Some(Value::Array(terms)) = root.get("terminals") {
            let mut records = Vec::with_capacity(terms.len());
            for v in terms.iter() {
                if let Value::Object(o) = v {
                    let rec = map_get_object(o);
                    if local_id(&rec.address) {
                        records.push(rec);
                    }
                }
            }
            return Some(Event::Snapshot {
                backend: KIND_HC.to_string(),
                records,
            });
        }
        return None;
    }

    if method != "event" {
        return None;
    }
    let Value::Object(params) = root.get("params")? else {
        return None;
    };
    let terminal = obj_str(params, "terminal")?;
    if !local_id(&terminal) {
        return None;
    }
    let ev_type = obj_str(params, "type")?;
    let data = params.get("data");

    match ev_type.as_str() {
        "created" => {
            let Value::Object(o) = data? else {
                return None;
            };
            let mut record = map_get_object(o);
            if !record.address.is_empty() && record.address != terminal {
                return None;
            }
            record.address = terminal.clone();
            record.raw_address = terminal.clone();
            Some(Event::Created { terminal, record })
        }
        "foreground" => {
            let Value::Object(o) = data? else {
                return None;
            };
            Some(Event::Foreground {
                terminal,
                cwd: obj_str(o, "cwd").unwrap_or_default(),
                name: obj_str(o, "name").unwrap_or_default(),
                argv: obj_str_vec(o, "argv"),
            })
        }
        "status" => {
            let Value::Object(o) = data? else {
                return None;
            };
            let reported = obj_bool(o, "reported").unwrap_or(false);
            let (has_status, app, state, msg) = match o.get("status") {
                Some(Value::Object(st)) => (
                    true,
                    obj_str(st, "app").unwrap_or_default(),
                    obj_str(st, "state").unwrap_or_default(),
                    obj_str(st, "msg").unwrap_or_default(),
                ),
                _ => (false, String::new(), String::new(), String::new()),
            };
            Some(Event::Status {
                terminal,
                reported,
                has_status,
                app,
                state,
                msg,
                turn: 0,
                has_turn: false,
            })
        }
        "labels" => {
            let Value::Object(o) = data? else {
                return None;
            };
            let labels = match o.get("labels") {
                Some(Value::Object(lo)) => obj_str_map(lo),
                _ => BTreeMap::new(),
            };
            Some(Event::Labels { terminal, labels })
        }
        "title" => {
            let Value::Object(o) = data? else {
                return None;
            };
            Some(Event::Title {
                terminal,
                title: obj_str(o, "title").unwrap_or_default(),
            })
        }
        "finished" => Some(Event::Finished { terminal }),
        "removed" => Some(Event::Removed { terminal }),
        _ => None,
    }
}

fn map_get_object(g: &Object) -> TermRecord {
    let addr = obj_str(g, "address").unwrap_or_default();
    let mut rec = TermRecord {
        backend: KIND_HC.to_string(),
        session: String::new(),
        address: addr.clone(),
        raw_address: addr,
        name: obj_str(g, "name").unwrap_or_default(),
        parent: obj_str(g, "parent").unwrap_or_default(),
        state: obj_str(g, "state").unwrap_or_default(),
        cwd: obj_str(g, "cwd").unwrap_or_default(),
        argv: obj_str_vec(g, "argv"),
        reported: obj_bool(g, "reported").unwrap_or(false),
        title: obj_str(g, "title").unwrap_or_default(),
        turn: obj_i64(g, "turn").unwrap_or(0),
        labels: match g.get("labels") {
            Some(Value::Object(lo)) => obj_str_map(lo),
            _ => BTreeMap::new(),
        },
        ..Default::default()
    };
    if let Some(Value::Object(fg)) = g.get("foreground") {
        rec.foreground_cwd = obj_str(fg, "cwd").unwrap_or_default();
        rec.foreground_name = obj_str(fg, "name").unwrap_or_default();
        rec.foreground_argv = obj_str_vec(fg, "argv");
    }
    if let Some(Value::Object(st)) = g.get("status") {
        rec.has_status = true;
        rec.status_app = obj_str(st, "app").unwrap_or_default();
        rec.status_state = obj_str(st, "state").unwrap_or_default();
        rec.status_msg = obj_str(st, "msg").unwrap_or_default();
    }
    rec
}

fn cursor_shell_approval(screen: &str) -> bool {
    let mut question = false;
    for line in screen.lines().rev().take(10) {
        let line = line.trim().trim_start_matches('→').trim_start();
        if line == "Run (once) (y)" {
            question = true;
        } else if question && line == "Run this command?" {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_requires_a_visible_approval_menu() {
        let dialog = "Run this command?\n Not in allowlist: ./probe\n → Run (once) (y)\n  Skip & tell the agent what to do instead (esc or n)";
        assert!(cursor_shell_approval(dialog));
        assert!(!cursor_shell_approval("Run this command?"));
        assert!(!cursor_shell_approval(&format!("{dialog}\n{}", "output\n".repeat(12))));
    }

    #[test]
    fn parse_hc_snapshot_and_events() {
        let snap = r#"{"terminals":[{"address":"t1","state":"live","cwd":"/tmp/a","reported":true,"status":{"app":"claude-code","state":"idle","msg":""},"labels":{"huddle.id":"a-claude"},"turn":3}]}"#;
        match parse_event_line(snap) {
            Some(Event::Snapshot { records, .. }) => {
                assert_eq!(records.len(), 1);
                assert_eq!(records[0].address, "t1");
                assert_eq!(records[0].status_app, "claude-code");
                assert_eq!(records[0].turn, 3);
                assert_eq!(
                    records[0].labels.get("huddle.id").map(String::as_str),
                    Some("a-claude")
                );
            }
            other => panic!("expected Snapshot, got {other:?}"),
        }

        let st = r#"{"method":"event","params":{"terminal":"t1","type":"status","data":{"reported":true,"status":{"app":"antigravity","state":"working","msg":"thinking"}}}}"#;
        match parse_event_line(st) {
            Some(Event::Status {
                terminal,
                reported,
                has_status,
                app,
                state,
                msg,
                ..
            }) => {
                assert_eq!(terminal, "t1");
                assert!(reported && has_status);
                assert_eq!(app, "antigravity");
                assert_eq!(state, "working");
                assert_eq!(msg, "thinking");
            }
            other => panic!("expected Status, got {other:?}"),
        }

        let lb = r#"{"method":"event","params":{"terminal":"t1","type":"labels","data":{"labels":{"huddle.doing":"testing"}}}}"#;
        match parse_event_line(lb) {
            Some(Event::Labels { terminal, labels }) => {
                assert_eq!(terminal, "t1");
                assert_eq!(
                    labels.get("huddle.doing").map(String::as_str),
                    Some("testing")
                );
            }
            other => panic!("expected Labels, got {other:?}"),
        }
    }

    #[test]
    fn local_only_snapshot_and_live_events() {
        let raw =
            r#"{"terminals":[{"address":"t1q"},{"address":"lab/t1q"},{"address":"mac/t1q"}]}"#;
        let Some(Event::Snapshot { records, .. }) = parse_event_line(raw) else {
            panic!()
        };
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].address, "t1q");
        for kind in [
            "created",
            "labels",
            "foreground",
            "status",
            "closed",
            "exited",
        ] {
            let raw = r#"{"method":"event","params":{"terminal":"lab/t1","type":"KIND","data":{"address":"t1"}}}"#.replace("KIND",kind);
            assert!(parse_event_line(&raw).is_none());
        }
        assert!(parse_event_line(r#"{"method":"event","params":{"terminal":"t1","type":"created","data":{"address":"lab/t1"}}}"#).is_none());
    }

    #[test]
    fn reject_qualified_targets_before_invoking_hc() {
        for bad in ["lab/t1q", "t2/t1", "", "dev", "t", "--on", "t1\n"] {
            assert!(require_local(bad).is_err());
        }
        for good in ["t1", "t1q", "t20", "tzz"] {
            assert!(require_local(good).is_ok());
        }
        let hc = HcBackend::with_bin(PathBuf::from("/unused"));
        let check = |e: BackendError| assert!(e.to_string().contains("local hc terminal"));
        check(hc.send("lab/t1", "hi", "").unwrap_err());
        check(hc.send_force("lab/t1", "hi").unwrap_err());
        check(hc.kill("lab/t1").unwrap_err());
        check(hc.keys("lab/t1", &["enter"]).unwrap_err());
        check(hc.remove("lab/t1").unwrap_err());
        check(hc.interrupt("lab/t1").unwrap_err());
        check(hc.read("lab/t1", 0).unwrap_err());
        check(hc.get("lab/t1").unwrap_err());
        check(
            hc.run(&RunOptions {
                parent: "lab/t1".into(),
                ..Default::default()
            })
            .unwrap_err(),
        );
    }
}
