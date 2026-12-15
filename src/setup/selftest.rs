use super::{first_line, non_empty, run_quick_cmd};
use crate::backend::hc::{find_hc, HcBackend};
use crate::backend::herdr::find_herdr;
use crate::backend::{Backend, RunOptions, KIND_HC, KIND_HERDR};
use crate::client;
use crate::config::{self, Config};
use crate::ipc::{
    AgentRecord, EmptyResult, FromInfo, LsResult, MeArgs, NameArgs, SpawnArgs, TurnOutcome,
    OP_CLOSE, OP_LS, OP_ME, OP_SPAWN,
};
use crate::paths;
use crate::util;
use miniserde::json::{self, Value};
use std::collections::{BTreeMap, VecDeque};
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct SelftestOptions {
    pub kinds: Vec<String>,
    pub backend: String,
    pub keep: bool,
    pub timeout_secs: f64,
}

#[derive(Clone, Default)]
struct SelftestRow {
    kind: String,
    profile: String,
    passed: bool,
    skipped: bool,
    took: Duration,
    detail: String,
}

#[derive(Clone)]
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
struct SelftestTarget {
    kind: String,
    profile: String,
    skip: bool,
    fail_msg: String,
}

fn find_profile_for_kind(cfg: &Config, kind: &str) -> String {
    if let Some(p) = cfg.profiles.get(kind) {
        if p.kind == kind {
            return kind.to_string();
        }
    }
    for name in &cfg.profile_order {
        if let Some(p) = cfg.profiles.get(name) {
            if p.kind == kind {
                return name.clone();
            }
        }
    }
    String::new()
}

fn plan_selftest<F: Fn(&str) -> bool>(
    cfg: &Config,
    explicit_kinds: &[String],
    cli_installed: F,
) -> Result<Vec<SelftestTarget>, (i32, String)> {
    let explicit = !explicit_kinds.is_empty();
    let mut wanted: Vec<String> = Vec::new();
    if !explicit {
        for &k in config::KINDS {
            if cli_installed(k) {
                wanted.push(k.to_string());
            }
        }
        if wanted.is_empty() {
            return Err((
                1,
                "huddle selftest: none of claude, codex, kimi, grok, agy, cursor-agent or dsh is installed".into(),
            ));
        }
    } else {
        for k in explicit_kinds {
            if !config::KINDS.contains(&k.as_str()) {
                return Err((
                    2,
                    format!(
                        "huddle selftest: unknown CLI {k:?}; choose from {}",
                        config::KINDS.join(", ")
                    ),
                ));
            }
            if !cli_installed(k) {
                return Err((1, format!("huddle selftest: {k} is not installed")));
            }
            wanted.push(k.clone());
        }
    }

    let mut targets = Vec::with_capacity(wanted.len());
    for k in wanted {
        let prof = find_profile_for_kind(cfg, &k);
        if prof.is_empty() {
            if !explicit {
                targets.push(SelftestTarget {
                    kind: k,
                    profile: String::new(),
                    skip: true,
                    fail_msg: String::new(),
                });
            } else {
                targets.push(SelftestTarget {
                    kind: k,
                    profile: String::new(),
                    skip: false,
                    fail_msg: "no profile in agents.json".into(),
                });
            }
        } else {
            targets.push(SelftestTarget {
                kind: k,
                profile: prof,
                skip: false,
                fail_msg: String::new(),
            });
        }
    }
    Ok(targets)
}

pub fn run_selftest(
    opts: SelftestOptions,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let cfg = match config::load() {
        Ok(c) => c,
        Err(e) => {
            let _ = writeln!(stderr, "huddle selftest: load agents.json: {e}");
            return 1;
        }
    };

    let targets = match plan_selftest(&cfg, &opts.kinds, |k| config::find_cli(k).is_some()) {
        Ok(t) => t,
        Err((code, msg)) => {
            let _ = writeln!(stderr, "{msg}");
            return code;
        }
    };

    let mut rows: Vec<SelftestRow> = vec![SelftestRow::default(); targets.len()];
    let mut to_run: Vec<usize> = Vec::new();
    let mut run_kinds: Vec<String> = Vec::new();
    let mut skip_kinds: Vec<String> = Vec::new();

    for (i, tgt) in targets.iter().enumerate() {
        if tgt.skip {
            rows[i] = SelftestRow {
                kind: tgt.kind.clone(),
                profile: String::new(),
                passed: false,
                skipped: true,
                took: Duration::ZERO,
                detail: "no profile in agents.json".into(),
            };
            skip_kinds.push(tgt.kind.clone());
        } else if !tgt.fail_msg.is_empty() {
            rows[i] = SelftestRow {
                kind: tgt.kind.clone(),
                profile: String::new(),
                passed: false,
                skipped: false,
                took: Duration::ZERO,
                detail: tgt.fail_msg.clone(),
            };
        } else {
            to_run.push(i);
            run_kinds.push(tgt.kind.clone());
        }
    }

    let mut kept_dir: Option<PathBuf> = None;

    if !to_run.is_empty() {
        let backend_kind = match choose_selftest_backend(&opts.backend) {
            Ok(b) => b,
            Err(e) => {
                let _ = writeln!(stderr, "huddle selftest: {e}");
                return 1;
            }
        };

        util::install_stop_signal();
        if let Err(e) = client::ensure_daemon() {
            let _ = writeln!(stderr, "huddle selftest: daemon unavailable: {e}");
            return 1;
        }

        let tmp_dir = match create_selftest_dir() {
            Ok(d) => d,
            Err(e) => {
                let _ = writeln!(stderr, "huddle selftest: create temp dir: {e}");
                return 1;
            }
        };

        let mut header = format!(
            "huddle selftest: backend={backend_kind}, dir={}, CLIs={}",
            tmp_dir.display(),
            run_kinds.join(", ")
        );
        if !skip_kinds.is_empty() {
            header.push_str(" (skipped: ");
            header.push_str(&skip_kinds.join(", "));
            header.push(')');
        }
        let _ = writeln!(stdout, "{header}");
        let _ = writeln!(
            stdout,
            "Starting a throwaway main agent and running one subagent turn per CLI..."
        );

        let parent = match start_throwaway_parent(backend_kind, &tmp_dir, opts.keep) {
            Ok(p) => p,
            Err(e) => {
                if !opts.keep {
                    let _ = fs::remove_dir_all(&tmp_dir);
                }
                let _ = writeln!(stderr, "huddle selftest: start throwaway parent: {e}");
                return 1;
            }
        };

        // Both backends assign an ID, but only an explicit name and activity
        // satisfy the same introduction requirement as an interactive parent.
        let intro = MeArgs {
            name: Some(parent.from.env_val("HUDDLE_ID").to_string()),
            doing: Some("Running huddle selftest".into()),
            charter: None,
        };
        if let Err(e) = client::call_as::<_, AgentRecord>(
            parent.from.clone(),
            OP_ME,
            Some(&intro),
            Some(Duration::from_secs(20)),
            true,
        ) {
            parent.cleanup();
            if !opts.keep {
                let _ = fs::remove_dir_all(&tmp_dir);
            }
            let _ = writeln!(stderr, "huddle selftest: introduce throwaway parent: {e}");
            return 1;
        }

        let mut max_par = cfg.limits.max_children.clamp(1, 3) as usize;
        if max_par > to_run.len() {
            max_par = to_run.len();
        }
        let timeout_secs = if opts.timeout_secs > 0.0 {
            opts.timeout_secs
        } else {
            360.0
        };

        let queue = Arc::new(Mutex::new(VecDeque::from(to_run)));
        let results = Arc::new(Mutex::new(rows));
        let targets = Arc::new(targets);
        let parent_from = parent.from.clone();
        let tmp_str = tmp_dir.to_string_lossy().into_owned();
        let keep = opts.keep;

        let mut handles = Vec::with_capacity(max_par);
        for _ in 0..max_par {
            let q = Arc::clone(&queue);
            let res = Arc::clone(&results);
            let tgts = Arc::clone(&targets);
            let pf = parent_from.clone();
            let dir = tmp_str.clone();
            handles.push(util::spawn_thread(Box::new(move || loop {
                let next_idx = q.lock().unwrap().pop_front();
                let Some(idx) = next_idx else { break };
                let tgt = &tgts[idx];
                let row = if util::stop_signaled() {
                    SelftestRow {
                        kind: tgt.kind.clone(),
                        profile: tgt.profile.clone(),
                        passed: false,
                        skipped: false,
                        took: Duration::ZERO,
                        detail: "cancelled".into(),
                    }
                } else {
                    run_one_cli(&pf, &dir, &tgt.kind, &tgt.profile, timeout_secs, keep)
                };
                res.lock().unwrap()[idx] = row;
            })));
        }
        for h in handles {
            let _ = h.join();
        }

        rows = Arc::try_unwrap(results)
            .ok()
            .map(|m| m.into_inner().unwrap())
            .unwrap_or_default();

        parent.cleanup();
        if opts.keep {
            kept_dir = Some(tmp_dir);
        } else {
            let _ = fs::remove_dir_all(&tmp_dir);
        }
    }

    let code = render_summary(&rows, stdout);
    if let Some(dir) = kept_dir {
        let _ = writeln!(stdout, "kept temp dir: {}", dir.display());
    }
    code
}

fn create_selftest_dir() -> Result<PathBuf, String> {
    let dir = env::temp_dir().join(format!("huddle-selftest-{}", util::random_hex(4)));
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let resolved = fs::canonicalize(&dir).unwrap_or(dir);
    let _ = Command::new("git")
        .args(["init", "-q"])
        .arg(&resolved)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = fs::write(resolved.join("README.md"), "# huddle selftest\n");
    Ok(resolved)
}

fn format_secs(d: Duration) -> String {
    let s = d.as_secs() + u64::from(d.subsec_millis() >= 500);
    if s >= 60 {
        format!("{}m{}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

fn render_summary(rows: &[SelftestRow], stdout: &mut dyn Write) -> i32 {
    let _ = writeln!(stdout);
    let mut table: Vec<Vec<String>> = Vec::with_capacity(rows.len() + 1);
    table.push(vec![
        "CLI".into(),
        "PROFILE".into(),
        "STATUS".into(),
        "TIME".into(),
        "DETAIL".into(),
    ]);
    let (mut passed, mut tested, mut skipped) = (0usize, 0usize, 0usize);
    for row in rows {
        let (st, took) = if row.skipped {
            skipped += 1;
            ("SKIP", "-".to_string())
        } else if row.passed {
            passed += 1;
            tested += 1;
            ("PASS", format_secs(row.took))
        } else {
            tested += 1;
            let t = if row.took.is_zero() {
                "-".to_string()
            } else {
                format_secs(row.took)
            };
            ("FAIL", t)
        };
        table.push(vec![
            row.kind.clone(),
            non_empty(&row.profile, "-").to_string(),
            st.into(),
            took,
            row.detail.clone(),
        ]);
    }
    util::print_table(stdout, &table);
    if skipped > 0 {
        let _ = writeln!(stdout, "\n{passed}/{tested} passed ({skipped} skipped)");
    } else {
        let _ = writeln!(stdout, "\n{passed}/{tested} passed");
    }
    if passed == tested {
        0
    } else {
        1
    }
}

fn run_one_cli(
    parent_from: &FromInfo,
    tmp_dir: &str,
    kind: &str,
    profile: &str,
    timeout_secs: f64,
    keep: bool,
) -> SelftestRow {
    let start = Instant::now();
    if profile.is_empty() {
        return SelftestRow {
            kind: kind.into(),
            profile: String::new(),
            passed: false,
            skipped: false,
            took: Duration::ZERO,
            detail: "no matching profile in agents.json".into(),
        };
    }

    let name = format!("st-{kind}");
    let token = format!("SELFTEST-{}-OK", kind.to_ascii_uppercase());
    let prompt = format!("Reply with exactly one line: {token}");

    let args = SpawnArgs {
        profile: profile.into(),
        name: name.clone(),
        description: Some("huddle selftest".into()),
        dir: Some(tmp_dir.into()),
        prompt,
        no_wait: None,
        timeout_seconds: Some(timeout_secs),
    };
    let call_timeout = Duration::from_secs_f64(timeout_secs + 30.0);
    let call_res: Result<TurnOutcome, _> = client::call_as(
        parent_from.clone(),
        OP_SPAWN,
        Some(&args),
        Some(call_timeout),
        true,
    );
    let took = start.elapsed();

    if !keep {
        let _ = client::call_as::<_, EmptyResult>(
            parent_from.clone(),
            OP_CLOSE,
            Some(&NameArgs { name }),
            Some(Duration::from_secs(20)),
            false,
        );
    }

    let out = match call_res {
        Ok(o) => o,
        Err(e) => {
            return SelftestRow {
                kind: kind.into(),
                profile: profile.into(),
                passed: false,
                skipped: false,
                took,
                detail: e.to_string(),
            };
        }
    };

    if out.status != "done" {
        let mut msg = out.status;
        let detail = summarize_note(out.note.as_deref().unwrap_or(""));
        if !detail.is_empty() {
            msg.push_str(": ");
            msg.push_str(&detail);
        }
        return SelftestRow {
            kind: kind.into(),
            profile: profile.into(),
            passed: false,
            skipped: false,
            took,
            detail: msg,
        };
    }

    let text = out.text.as_deref().unwrap_or("");
    if !text.contains(&token) {
        let mut excerpt = first_line(text);
        if excerpt.chars().count() > 80 {
            excerpt = format!("{}...", excerpt.chars().take(77).collect::<String>());
        }
        return SelftestRow {
            kind: kind.into(),
            profile: profile.into(),
            passed: false,
            skipped: false,
            took,
            detail: format!("missing {token} (got {excerpt:?})"),
        };
    }

    SelftestRow {
        kind: kind.into(),
        profile: profile.into(),
        passed: true,
        skipped: false,
        took,
        detail: token,
    }
}

fn summarize_note(note: &str) -> String {
    let mut fallback = String::new();
    for raw in note.lines() {
        let ln = raw.trim();
        if ln.is_empty() || ln.trim_matches(['-', '─', '═', '│', '|', ' ']).is_empty() {
            continue;
        }
        let lower = ln.to_ascii_lowercase();
        if lower.contains("error") || lower.contains("failed") || lower.contains("denied") {
            return truncate_chars(ln, 100);
        }
        if fallback.is_empty() {
            fallback = ln.to_string();
        }
    }
    truncate_chars(&fallback, 100)
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}...", s.chars().take(max.saturating_sub(3)).collect::<String>())
    }
}

fn choose_selftest_backend(explicit: &str) -> Result<&'static str, String> {
    let norm = explicit.trim().to_ascii_lowercase();
    if !norm.is_empty() {
        return match norm.as_str() {
            KIND_HC => Ok(KIND_HC),
            KIND_HERDR => Ok(KIND_HERDR),
            _ => Err(format!("unknown backend {explicit:?} (choose hc or herdr)")),
        };
    }
    if let Ok(hc_bin) = find_hc() {
        let (code, _) = run_quick_cmd(Duration::from_secs(8), None, &hc_bin, &["ls", "--json"]);
        if code == 0 {
            return Ok(KIND_HC);
        }
    }
    if find_herdr().is_ok() {
        return Ok(KIND_HERDR);
    }
    Err("neither hc (reachable) nor herdr is available".into())
}

enum ParentCleanup {
    Hc {
        addr: String,
    },
    Herdr {
        bin: PathBuf,
        sess: String,
        pane_id: String,
        started_own_server: bool,
    },
}

struct ThrowawayParent {
    from: FromInfo,
    keep: bool,
    kind: ParentCleanup,
}

impl ThrowawayParent {
    fn cleanup(self) {
        if self.keep {
            return;
        }
        if let Ok(ls) = client::call_as::<(), LsResult>(
            self.from.clone(),
            OP_LS,
            None,
            Some(Duration::from_secs(20)),
            false,
        ) {
            for sub in ls.subagents {
                let short = sub
                    .id
                    .split_once('/')
                    .map(|(_, a)| a)
                    .unwrap_or(&sub.id)
                    .to_string();
                let _ = client::call_as::<_, EmptyResult>(
                    self.from.clone(),
                    OP_CLOSE,
                    Some(&NameArgs { name: short }),
                    Some(Duration::from_secs(20)),
                    false,
                );
            }
        }
        match self.kind {
            ParentCleanup::Hc { addr } => {
                let hc = HcBackend::default();
                let _ = hc.kill(&addr);
                let _ = hc.remove(&addr);
            }
            ParentCleanup::Herdr {
                bin,
                sess,
                pane_id,
                started_own_server,
            } => {
                let _ = Command::new(&bin)
                    .args(["--session", &sess, "pane", "close", &pane_id])
                    .stdin(Stdio::null())
                    .output();
                if started_own_server {
                    let _ = Command::new(&bin)
                        .args(["--session", &sess, "server", "stop"])
                        .stdin(Stdio::null())
                        .output();
                }
            }
        }
    }
}

fn start_throwaway_parent(
    backend_kind: &str,
    tmp_dir: &Path,
    keep: bool,
) -> Result<ThrowawayParent, String> {
    let parent_id = format!("selftest-{}", util::random_hex(3));
    let tmp_str = tmp_dir.to_string_lossy().into_owned();

    if backend_kind == KIND_HC {
        let hc = HcBackend::default();
        let mut labels = BTreeMap::new();
        labels.insert("huddle.id".into(), parent_id.clone());
        labels.insert("huddle.tier".into(), "main".into());
        labels.insert("huddle.kind".into(), "claude".into());
        labels.insert("huddle.managed".into(), "1".into());
        labels.insert("huddle.project".into(), tmp_str.clone());

        let rec = hc
            .run(&RunOptions {
                name: parent_id.clone(),
                cwd: tmp_str.clone(),
                argv: if cfg!(windows) {
                    vec!["powershell.exe".into(), "-NoProfile".into(), "-Command".into(), "Start-Sleep 1800".into()]
                } else {
                    vec!["/bin/sh".into(), "-c".into(), "sleep 1800".into()]
                },
                no_notify: true,
                labels,
                ..Default::default()
            })
            .map_err(|e| format!("hc run throwaway parent: {e}"))?;

        let mut env_map = BTreeMap::new();
        env_map.insert("HC_TERMINAL_ID".into(), rec.address.clone());
        env_map.insert("HUDDLE_ID".into(), parent_id);
        let from = FromInfo {
            pid: std::process::id(),
            cwd: Some(tmp_str),
            env: Some(env_map),
        };
        return Ok(ThrowawayParent {
            from,
            keep,
            kind: ParentCleanup::Hc { addr: rec.address },
        });
    }

    let herdr_bin = find_herdr()?;
    let mut sess = env::var("HUDDLE_HERDR_SESSION")
        .ok()
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let mut started_own_server = false;
    if sess.is_empty() {
        sess = "huddle-selftest".into();
        started_own_server = true;
        Command::new(&herdr_bin)
            .args(["--session", &sess, "server"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("start herdr selftest server: {e}"))?;
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            let (code, _) = run_quick_cmd(
                Duration::from_secs(3),
                None,
                &herdr_bin,
                &["--session", &sess, "workspace", "list"],
            );
            if code == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(300));
        }
    }

    let out = Command::new(&herdr_bin)
        .args([
            "--session",
            &sess,
            "workspace",
            "create",
            "--cwd",
            &tmp_str,
            "--label",
            &parent_id,
            "--no-focus",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("herdr workspace create: {e}"))?;
    if !out.status.success() {
        if started_own_server && !keep {
            let _ = Command::new(&herdr_bin)
                .args(["--session", &sess, "server", "stop"])
                .stdin(Stdio::null())
                .output();
        }
        let msg = String::from_utf8_lossy(&out.stderr);
        return Err(format!("herdr workspace create: {}", msg.trim()));
    }
    let stdout_text = String::from_utf8_lossy(&out.stdout);
    let pane_id = parse_herdr_root_pane(&stdout_text)
        .ok_or_else(|| format!("parse herdr workspace create: {}", stdout_text.trim()))?;

    let _ = Command::new(&herdr_bin)
        .args([
            "--session",
            &sess,
            "pane",
            "report-metadata",
            &pane_id,
            "--source",
            "huddle",
            "--display-agent",
            &parent_id,
            "--token",
            "huddle=1",
            "--token",
            &format!("huddle_id={parent_id}"),
            "--token",
            "huddle_tier=main",
            "--token",
            "huddle_kind=claude",
            "--token",
            "huddle_managed=1",
            "--token",
            &format!("huddle_project={tmp_str}"),
            "--token",
            &format!("huddle_agent={pane_id}"),
        ])
        .stdin(Stdio::null())
        .output();

    let cfg_root = env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            paths::home_dir()
                .unwrap_or_default()
                .join(".config")
        });
    let sock_path = if sess == "default" {
        cfg_root.join("herdr").join("herdr.sock")
    } else {
        cfg_root
            .join("herdr")
            .join("sessions")
            .join(&sess)
            .join("herdr.sock")
    };

    let mut env_map = BTreeMap::new();
    env_map.insert("HERDR_PANE_ID".into(), pane_id.clone());
    env_map.insert(
        "HERDR_SOCKET_PATH".into(),
        sock_path.to_string_lossy().into_owned(),
    );
    env_map.insert("HUDDLE_HERDR_SESSION".into(), sess.clone());
    env_map.insert("HUDDLE_ID".into(), parent_id);

    Ok(ThrowawayParent {
        from: FromInfo {
            pid: std::process::id(),
            cwd: Some(tmp_str),
            env: Some(env_map),
        },
        keep,
        kind: ParentCleanup::Herdr {
            bin: herdr_bin,
            sess,
            pane_id,
            started_own_server,
        },
    })
}

fn parse_herdr_root_pane(raw: &str) -> Option<String> {
    let Value::Object(root) = json::from_str::<Value>(raw).ok()? else {
        return None;
    };
    let Value::Object(res) = root.get("result")? else {
        return None;
    };
    let Value::Object(rp) = res.get("root_pane")? else {
        return None;
    };
    match rp.get("pane_id")? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Limits, Profile};

    fn sample_cfg() -> Config {
        let mut profiles = BTreeMap::new();
        profiles.insert(
            "claude".into(),
            Profile {
                name: "claude".into(),
                kind: "claude".into(),
                args: vec![],
                after_start: vec![],
                use_note: "c".into(),
            },
        );
        profiles.insert(
            "codex-xhigh".into(),
            Profile {
                name: "codex-xhigh".into(),
                kind: "codex".into(),
                args: vec![],
                after_start: vec![],
                use_note: "x".into(),
            },
        );
        Config {
            profiles,
            profile_order: vec!["claude".into(), "codex-xhigh".into()],
            mains: BTreeMap::new(),
            limits: Limits {
                max_children: 4,
                max_subagents: 10,
            },
            source: PathBuf::from("agents.json"),
        }
    }

    #[test]
    fn plan_selftest_skips_unprofiled_when_implicit_and_fails_when_explicit() {
        let cfg = sample_cfg();
        let installed = |k: &str| matches!(k, "claude" | "codex" | "grok");

        let implicit = plan_selftest(&cfg, &[], installed).unwrap();
        assert_eq!(implicit.len(), 3);
        assert_eq!(implicit[0].profile, "claude");
        assert_eq!(implicit[1].profile, "codex-xhigh");
        assert!(implicit[2].skip && implicit[2].kind == "grok");

        let explicit = plan_selftest(&cfg, &["grok".into()], installed).unwrap();
        assert_eq!(explicit.len(), 1);
        assert!(!explicit[0].skip);
        assert!(explicit[0].fail_msg.contains("agents.json"));
    }
}
