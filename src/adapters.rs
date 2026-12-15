use crate::paths;
use crate::util::{format_compact_utc, now_unix_secs};
use miniserde::json;
use std::fs;
use std::path::PathBuf;

const AGY_LOGIN_DONE_MARKER: &str = "Experiments refreshed after login";
const CODEX_HOOK_BLOCKER: &str = "Codex asks to trust a hook; your user opens codex once in a terminal and chooses to trust it";
const KIMI_FALLBACK_MODEL: &str = "kimi-code/k3.1-pro";

pub fn instructions_flag(kind: &str) -> bool {
    !matches!(kind, "kimi" | "agy" | "cursor" | "dsh")
}

pub fn needs_marker(kind: &str) -> bool {
    kind != "claude"
}

pub fn task_commands(kind: &str) -> &'static [&'static str] {
    if kind == "agy" {
        &["/boost", "/swarm"]
    } else {
        &[]
    }
}

pub fn launch_args(
    kind: &str,
    base: &[String],
    identity: &str,
    session_id: &str,
    log_path: &str,
) -> Vec<String> {
    match kind {
        "claude" => {
            let mut args = base.to_vec();
            if !session_id.is_empty() {
                args.push("--session-id".into());
                args.push(session_id.into());
            }
            if !identity.is_empty() {
                args.push("--append-system-prompt".into());
                args.push(identity.into());
            }
            args
        }
        "codex" => {
            let mut args = Vec::with_capacity(base.len() + 3);
            if !base.iter().any(|a| a == "--no-daemon") {
                args.push("--no-daemon".into());
            }
            args.extend_from_slice(base);
            if !identity.is_empty() {
                args.push("-c".into());
                args.push(format!("developer_instructions={}", json::to_string(&identity)));
            }
            args
        }
        "kimi" => {
            let mut args = base.to_vec();
            let has_model = args
                .iter()
                .any(|a| a == "-m" || a == "--model" || a.starts_with("--model="));
            if !has_model {
                // Keep argv long enough that Kimi's process-title rewrite ("kimi-code") isn't truncated.
                args.push("-m".into());
                args.push(kimi_default_model());
            }
            args
        }
        "grok" => {
            let mut args = base.to_vec();
            if !identity.is_empty() {
                args.push("--rules".into());
                args.push(identity.into());
            }
            args
        }
        "agy" => {
            let mut args = base.to_vec();
            if !log_path.is_empty() {
                args.push("--log-file".into());
                args.push(log_path.into());
            }
            args
        }
        _ => base.to_vec(),
    }
}

pub fn startup_gate(
    kind: &str,
    screen: &str,
    trusted: bool,
) -> Option<(&'static str, &'static [&'static [&'static str]])> {
    match kind {
        "claude" => {
            if trusted && screen.contains("Yes, I trust this folder") {
                return Some(("trust", &[&["down"], &["enter"]]));
            }
        }
        "codex" => {
            if screen.contains("Update now") && screen.contains("Skip") {
                return Some(("upgrade", &[&["2"], &["enter"]]));
            }
            if trusted
                && (screen.contains("Trust this folder?")
                    || screen.contains("Do you trust the contents"))
                && screen.contains("Trust and continue")
            {
                return Some(("trust", &[&["1"], &["enter"]]));
            }
        }
        "kimi" => {
            if trusted
                && screen.contains("Trust this folder?")
                && screen.contains("Trust and continue")
            {
                return Some(("trust", &[&["enter"]]));
            }
        }
        "grok" => {
            if trusted && screen.contains("Do you trust the contents of this directory?") {
                return Some(("trust", &[&["y"]]));
            }
        }
        "agy" => {
            if trusted
                && screen.contains("Do you trust the contents of this project?")
                && screen.contains("Yes, I trust this folder")
            {
                return Some(("trust", &[&["enter"]]));
            }
        }
        _ => {}
    }
    None
}

// Before Cursor signs in it does not emit the lifecycle hooks that hc waits for.
pub fn cursor_login_required(screen: &str) -> bool {
    screen.lines().rev().filter(|line| !line.trim().is_empty()).take(4).any(|line| {
        matches!(line.trim(), "Press any key to log in..." | "Press any key to log in…")
    })
}

pub fn blocker(kind: &str, screen: &str) -> &'static str {
    if kind == "codex" {
        let lc = screen.to_ascii_lowercase();
        if lc.contains("hook needs review")
            || lc.contains("hooks need review")
            || lc.contains("hook need review")
            || lc.contains("hooks needs review")
        {
            return CODEX_HOOK_BLOCKER;
        }
    }
    ""
}

pub fn wanted_mode(kind: &str, args: &[String]) -> String {
    if kind != "agy" {
        return String::new();
    }
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--mode" && i + 1 < args.len() {
            return args[i + 1].clone();
        }
        if let Some(v) = args[i].strip_prefix("--mode=") {
            return v.to_string();
        }
        i += 1;
    }
    String::new()
}

pub fn startup_log_path(kind: &str, agent_id: &str) -> Option<PathBuf> {
    if kind != "agy" {
        return None;
    }
    let home = paths::home_dir().ok()?;
    let stamp = format_compact_utc(now_unix_secs());
    Some(
        home.join(".gemini")
            .join("antigravity-cli")
            .join("log")
            .join(format!("cli-huddle-{}-{stamp}.log", paths::agent_key(agent_id))),
    )
}

pub fn startup_done(kind: &str, log_path: &str) -> bool {
    if kind != "agy" || log_path.is_empty() {
        return true;
    }
    fs::read_to_string(log_path)
        .map(|s| s.contains(AGY_LOGIN_DONE_MARKER))
        .unwrap_or(false)
}

pub fn mode_step(kind: &str, screen: &str, wanted: &str) -> (&'static [&'static str], bool) {
    if kind != "agy" || wanted.is_empty() {
        return (&[], true);
    }
    let mut rows: Vec<&str> = Vec::new();
    for raw in screen.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if !line.trim().is_empty() {
            rows.push(line);
        }
    }
    let start = rows.len().saturating_sub(3);
    for &row in rows[start..].iter().rev() {
        if let Some((_, right)) = row.split_once("for shortcuts") {
            let right = right.trim();
            if right.is_empty() {
                return (&[], false);
            }
            let first = right.split(" · ").next().unwrap_or("").trim();
            let cur = match first {
                "plan" | "accept-edits" | "auto" => first,
                _ => "default",
            };
            if cur == wanted {
                return (&[], true);
            }
            return (&["shift+tab"], true);
        }
    }
    (&[], false)
}

/// Reports whether agy's screen shows running background subagents or an
/// unfinished `/swarm` row. Used on the herdr backend only.
pub fn busy(kind: &str, screen: &str) -> bool {
    if kind != "agy" {
        return false;
    }
    for raw in screen.split('\n') {
        let row = raw.strip_suffix('\r').unwrap_or(raw);
        if has_agy_subagents_row(row) || has_agy_active_swarm_row(row) {
            return true;
        }
    }
    false
}

/// Matches `·\s*[1-9]\d*\s+subagent(s)`.
fn has_agy_subagents_row(row: &str) -> bool {
    let mut rest = row;
    while let Some(idx) = rest.find('·') {
        let after = &rest[idx + '·'.len_utf8()..];
        let trimmed = after.trim_start();
        let digits: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.as_bytes().first().is_some_and(|&b| (b'1'..=b'9').contains(&b)) {
            let after_num = &trimmed[digits.len()..];
            if after_num.starts_with(char::is_whitespace)
                && after_num.trim_start().starts_with("subagent(s)")
            {
                return true;
            }
        }
        rest = after;
    }
    false
}

/// Matches `\bSwarm(.*?)\s{2,}(\S.*?) · \d+ posts?\b` where status does not start with `Done`.
fn has_agy_active_swarm_row(row: &str) -> bool {
    let mut offset = 0;
    while let Some(rel) = row[offset..].find("Swarm(") {
        let pos = offset + rel;
        let word_boundary = pos == 0
            || !row[..pos]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let after_open = &row[pos + "Swarm(".len()..];
        if word_boundary {
            if let Some(close_rel) = after_open.find(')') {
                let after_close = &after_open[close_rel + 1..];
                let ws_len = after_close
                    .bytes()
                    .take_while(|b| b.is_ascii_whitespace())
                    .count();
                if ws_len >= 2 {
                    let after_ws = &after_close[ws_len..];
                    if let Some((status, tail)) = after_ws.split_once(" · ") {
                        if !status.is_empty() && has_posts_suffix(tail) && !status.starts_with("Done")
                        {
                            return true;
                        }
                    }
                }
            }
        }
        offset = pos + "Swarm(".len();
    }
    false
}

fn has_posts_suffix(s: &str) -> bool {
    let n_digits = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if n_digits == 0 {
        return false;
    }
    let Some(rest) = s[n_digits..].strip_prefix(" post") else {
        return false;
    };
    let rest = rest.strip_prefix('s').unwrap_or(rest);
    rest.is_empty()
        || !rest
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Constructs the first prompt sent to a subagent, including its transcript marker,
/// inline identity (for CLIs without an instructions flag), and task-leading
/// `after_start` slash commands (`/boost`, `/swarm`).
pub fn first_message(
    kind: &str,
    identity: &str,
    marker_line: &str,
    prompt: &str,
    after_start: &[String],
) -> String {
    let mut body = prompt.to_string();
    if !instructions_flag(kind) && !identity.is_empty() {
        body = format!("{identity}\n\n---\n\n{body}");
    }
    if needs_marker(kind) && !marker_line.is_empty() {
        body = format!("{marker_line}\n\n{body}");
    }
    let task_cmds = task_commands(kind);
    for raw in after_start.iter().rev() {
        let cmd = raw.trim();
        if task_cmds.contains(&cmd) {
            body = format!("{cmd} {body}");
        }
    }
    body
}

/// Returns `after_start` commands that should be typed before the first prompt.
pub fn non_task_after_start(kind: &str, after_start: &[String]) -> Vec<String> {
    let task_cmds = task_commands(kind);
    let mut out = Vec::new();
    for raw in after_start {
        let cmd = raw.trim();
        if !cmd.is_empty() && !task_cmds.contains(&cmd) {
            out.push(cmd.to_string());
        }
    }
    out
}

/// Trims blank/chrome-only lines and keeps the bottom `max_lines` lines.
pub fn excerpt(screen: &str, max_lines: usize) -> String {
    let cap = if max_lines == 0 { 14 } else { max_lines };
    let mut kept: Vec<&str> = Vec::new();
    for raw in screen.split('\n') {
        let trimmed = raw.strip_suffix('\r').unwrap_or(raw).trim_end_matches([' ', '\t']);
        if !is_chrome_line(trimmed) {
            kept.push(trimmed);
        }
    }
    let start = kept.len().saturating_sub(cap);
    kept[start..].join("\n")
}

fn is_chrome_line(s: &str) -> bool {
    s.chars().all(|c| {
        c.is_whitespace()
            || ('─'..='╿').contains(&c)
            || ('▀'..='▟').contains(&c)
            || matches!(c, '●' | '○' | '•' | '·' | '◆' | '◈' | '❙' | '❘' | '✨' | '✹')
    })
}

pub fn text_to_keys(s: &str) -> Vec<String> {
    let mut out = Vec::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            ' ' => out.push("space".into()),
            '\n' => out.push("enter".into()),
            '\t' => out.push("tab".into()),
            other => out.push(other.to_string()),
        }
    }
    out
}

/// Plain line scan of `~/.kimi-code/config.toml` for a top-level
/// `default_model = "<value>"` (before any `[table]` header), without TOML parsing.
pub fn scan_kimi_default_model(text: &str) -> Option<String> {
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            break;
        }
        let Some((key, rest)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "default_model" {
            continue;
        }
        let val_part = rest.trim_start();
        if let Some(after_q) = val_part.strip_prefix('"') {
            if let Some(end) = after_q.find('"') {
                let v = after_q[..end].trim();
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

pub fn kimi_default_model() -> String {
    if let Ok(home) = paths::home_dir() {
        let p = home.join(".kimi-code").join("config.toml");
        if let Ok(raw) = fs::read_to_string(p) {
            if let Some(m) = scan_kimi_default_model(&raw) {
                return m;
            }
        }
    }
    KIMI_FALLBACK_MODEL.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_login_screen_is_not_an_idle_agent() {
        assert!(cursor_login_required("v2026.12.10\n    Press any key to log in...  \n\n"));
        assert!(cursor_login_required("Press any key to log in…"));
        assert!(!cursor_login_required("Explain the phrase Press any key to log in..."));
        assert!(!cursor_login_required("Press any key to log in...\na\nb\nc\nd"));
        assert!(!cursor_login_required("Ready"));
    }

    #[test]
    fn launch_args_gates_and_first_message() {
        let c_args = launch_args(
            "claude",
            &["--permission-mode".into(), "auto".into()],
            "id-text",
            "1111-2222",
            "",
        );
        let joined = c_args.join(" ");
        assert!(joined.contains("--session-id 1111-2222"));
        assert!(joined.contains("--append-system-prompt id-text"));

        let x_args = launch_args("codex", &["--approve-for-me".into()], "id-text", "", "");
        assert_eq!(x_args[0], "--no-daemon");
        assert!(x_args.join(" ").contains(r#"developer_instructions="id-text""#));

        // Codex update dialog must always choose "2. Skip".
        let (gate, keys) = startup_gate("codex", "Update available\n1. Update now\n2. Skip", true)
            .expect("upgrade gate");
        assert_eq!(gate, "upgrade");
        assert_eq!(keys, &[&["2"][..], &["enter"][..]]);

        // Agy /boost leads the first prompt and embeds marker + identity.
        let msg = first_message(
            "agy",
            "You are 'w'",
            "[huddle] subagent w of p (m-abcd)",
            "count files",
            &["/boost".into()],
        );
        assert!(msg.starts_with(
            "/boost [huddle] subagent w of p (m-abcd)\n\nYou are 'w'\n\n---\n\ncount files"
        ));

        // Agy mode step detection.
        assert_eq!(
            mode_step("agy", "foo\n? for shortcuts   plan · Gemini 4", "auto"),
            (&["shift+tab"][..], true)
        );
        assert_eq!(
            mode_step("agy", "foo\n? for shortcuts   auto · Gemini 4", "auto"),
            (&[][..], true)
        );
    }

    #[test]
    fn agy_busy_detection() {
        let running = "  ● Swarm(Count README.md lines and words)  Waiting for posts... · 0 posts · alt+s board\n? for shortcuts                                    auto · Gemini 4 Neon · xhigh";
        let workers = "  ● Swarm(Count README.md lines)  coordinator: @words You are respon… · 2 posts · alt+s board\n? for shortcuts                       auto · Gemini 4 Neon · xhigh · 2 subagent(s)";
        let done = "  ● Swarm(Count README.md lines and words)  Done · 6 posts · alt+s board · alt+x dismiss\n? for shortcuts                                    auto · Gemini 4 Neon · xhigh";
        let idle = "? for shortcuts      auto · Gemini 4 Neon · xhigh";

        assert!(busy("agy", running));
        assert!(busy("agy", workers));
        assert!(!busy("agy", done));
        assert!(!busy("agy", idle));
        assert!(!busy("claude", workers));
    }

    #[test]
    fn kimi_default_model_line_scan() {
        assert_eq!(
            scan_kimi_default_model("# header\ndefault_model = \"kimi-code/k2.5\" # comment\n[providers]\ndefault_model = \"ignored\"\n"),
            Some("kimi-code/k2.5".to_string())
        );
        assert_eq!(
            scan_kimi_default_model("default_model=\"kimi-code/custom\"\n"),
            Some("kimi-code/custom".to_string())
        );
        // Must ignore default_model inside a [table] section.
        assert_eq!(
            scan_kimi_default_model("[models]\ndefault_model = \"wrong\"\n"),
            None
        );
        // Empty value or missing key -> None (caller falls back to KIMI_FALLBACK_MODEL).
        assert_eq!(scan_kimi_default_model("default_model = \"\"\n"), None);
        assert_eq!(scan_kimi_default_model("other = \"x\"\n"), None);
    }
}
