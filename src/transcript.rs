use crate::backend::obj_str;
use crate::paths;
use miniserde::json::{self, Value};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Locates the transcript file for a subagent or main agent.
/// - Claude: `~/.claude/projects/*/<session_id>.jsonl` (or marker scan).
/// - Codex/Kimi/Grok/Agy: files modified since `launched_at` whose user input contains `marker`.
///   For Agy, delegate conversations (`SYSTEM_MESSAGE` only, no `USER_INPUT`) never match.
pub fn find_transcript(kind: &str, session_id: &str, marker: &str, launched_at_secs: f64) -> String {
    let Ok(home) = paths::home_dir() else {
        return String::new();
    };
    find_transcript_in_home(&home, kind, session_id, marker, launched_at_secs)
}

pub fn find_transcript_in_home(
    home: &Path,
    kind: &str,
    session_id: &str,
    marker: &str,
    launched_at_secs: f64,
) -> String {
    match kind {
        "claude" => {
            let proj_root = home.join(".claude").join("projects");
            if !session_id.is_empty() {
                let target_name = format!("{session_id}.jsonl");
                for dir in child_dirs(&proj_root) {
                    let cand = dir.join(&target_name);
                    if cand.is_file() {
                        return cand.to_string_lossy().into_owned();
                    }
                }
            }
            if !marker.is_empty() {
                let mut hits = Vec::new();
                for dir in child_dirs(&proj_root) {
                    for p in child_files_matching(&dir, "", ".jsonl") {
                        hits.push(p);
                    }
                }
                return find_recent_matching(hits, launched_at_secs, |p| {
                    file_has_user_marker("claude", p, marker)
                });
            }
            String::new()
        }
        "dsh" => {
            if marker.is_empty() { return String::new(); }
            let files = child_files_matching(&home.join(".local/state/huddle-dsh/turns"), "", ".jsonl");
            find_recent_matching(files, launched_at_secs, |p| file_has_user_marker("dsh", p, marker))
        }
        "cursor" => {
            let mut candidates = Vec::new();
            for project in child_dirs(&home.join(".cursor").join("projects")) {
                for chat in child_dirs(&project.join("agent-transcripts")) {
                    let Some(id) = chat.file_name().and_then(|s| s.to_str()) else { continue };
                    if !session_id.is_empty() && session_id != id { continue; }
                    let path = chat.join(format!("{id}.jsonl"));
                    if path.is_file() { candidates.push(path); }
                }
            }
            if !marker.is_empty() {
                return find_recent_matching(candidates, launched_at_secs, |p| file_has_user_marker("cursor", p, marker));
            }
            if !session_id.is_empty() && candidates.len() == 1 {
                return candidates[0].to_string_lossy().into_owned();
            }
            String::new()
        }
        "codex" => {
            if marker.is_empty() {
                return String::new();
            }
            let mut hits = Vec::new();
            let root = home.join(".codex").join("sessions");
            for y in child_dirs(&root) {
                for m in child_dirs(&y) {
                    for d in child_dirs(&m) {
                        for p in child_files_matching(&d, "rollout-", ".jsonl") {
                            hits.push(p);
                        }
                    }
                }
            }
            find_recent_matching(hits, launched_at_secs, |p| {
                file_has_user_marker("codex", p, marker)
            })
        }
        "kimi" => {
            if marker.is_empty() {
                return String::new();
            }
            let mut hits = Vec::new();
            let root = home.join(".kimi-code").join("sessions");
            for wd in child_dirs(&root) {
                for s in child_dirs(&wd) {
                    let cand = s.join("agents").join("main").join("wire.jsonl");
                    if cand.is_file() {
                        hits.push(cand);
                    }
                }
            }
            find_recent_matching(hits, launched_at_secs, |p| {
                file_has_user_marker("kimi", p, marker)
            })
        }
        "grok" => {
            if marker.is_empty() {
                return String::new();
            }
            let mut hits = Vec::new();
            let root = home.join(".grok").join("sessions");
            for wd in child_dirs(&root) {
                for s in child_dirs(&wd) {
                    let cand = s.join("chat_history.jsonl");
                    if cand.is_file() {
                        hits.push(cand);
                    }
                }
            }
            find_recent_matching(hits, launched_at_secs, |p| {
                file_has_user_marker("grok", p, marker)
            })
        }
        "agy" => {
            if marker.is_empty() {
                return String::new();
            }
            let mut candidates = Vec::new();
            let root = home.join(".gemini").join("antigravity-cli").join("brain");
            for conv in child_dirs(&root) {
                let logs = conv.join(".system_generated").join("logs");
                let full = logs.join("transcript_full.jsonl");
                if full.is_file() {
                    candidates.push(full);
                } else {
                    let short = logs.join("transcript.jsonl");
                    if short.is_file() {
                        candidates.push(short);
                    }
                }
            }
            find_recent_matching(candidates, launched_at_secs, |p| {
                file_has_user_marker("agy", p, marker)
            })
        }
        _ => String::new(),
    }
}

fn child_dirs(root: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            out.push(p);
        }
    }
    out
}

fn child_files_matching(dir: &Path, prefix: &str, suffix: &str) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if (prefix.is_empty() || name.starts_with(prefix)) && name.ends_with(suffix) {
            out.push(p);
        }
    }
    out
}

fn find_recent_matching(
    paths: Vec<PathBuf>,
    launched_at_secs: f64,
    matches_fn: impl Fn(&Path) -> bool,
) -> String {
    let cutoff = if launched_at_secs > 0.0 {
        let secs = (launched_at_secs - 3.0).max(0.0);
        Some(UNIX_EPOCH + Duration::from_secs_f64(secs))
    } else {
        None
    };

    let mut recent: Vec<(PathBuf, SystemTime)> = Vec::new();
    for p in paths {
        let Ok(meta) = fs::metadata(&p) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
        if let Some(c) = cutoff {
            if mtime < c {
                continue;
            }
        }
        recent.push((p, mtime));
    }
    recent.sort_by(|a, b| b.1.cmp(&a.1));
    for (p, _) in recent {
        if matches_fn(&p) {
            return p.to_string_lossy().into_owned();
        }
    }
    String::new()
}

pub fn effective_transcript_path(kind: &str, path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    if kind == "agy" {
        if let Some(dir) = Path::new(path).parent() {
            let full = dir.join("transcript_full.jsonl");
            if full.is_file() {
                return full.to_string_lossy().into_owned();
            }
        }
    }
    path.to_string()
}

pub fn file_size(kind: &str, path: &str) -> i64 {
    let eff = effective_transcript_path(kind, path);
    if eff.is_empty() {
        return 0;
    }
    fs::metadata(&eff).map(|m| m.len() as i64).unwrap_or(0)
}

pub fn last_answer(kind: &str, path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    match kind {
        "claude" => assistant_message_tail(path, 0, "type"),
        "codex" => codex_tail(path, 0),
        "kimi" => kimi_turn_end(path, 0).0,
        "grok" => grok_tail(path, 0),
        "cursor" | "dsh" => assistant_message_tail(path, 0, "role"),
        "agy" => agy_tail(path, 0),
        _ => String::new(),
    }
}

/// Extracts the final answer written after `offset` (or differing from `prev_text`
/// when `offset == 0`). Returns `(answer, found, new_offset)`.
pub fn answer_after(kind: &str, path: &str, offset: i64, prev_text: &str) -> (String, bool, i64) {
    if path.is_empty() {
        return (String::new(), false, offset);
    }
    if kind == "kimi" {
        return kimi_turn_end(path, offset);
    }
    let eff = effective_transcript_path(kind, path);
    let text = match kind {
        "claude" => assistant_message_tail(&eff, offset, "type"),
        "codex" => codex_tail(&eff, offset),
        "grok" => grok_tail(&eff, offset),
        "cursor" | "dsh" => assistant_message_tail(&eff, offset, "role"),
        "agy" => agy_tail(&eff, offset),
        _ => String::new(),
    };
    if !text.is_empty() && (offset > 0 || text != prev_text) {
        return (text, true, file_size(kind, &eff));
    }
    (String::new(), false, offset)
}

/// Returns the byte offset immediately after the last user-input JSONL record
/// containing `marker` in `path`.
#[allow(dead_code)]
pub fn find_marker_offset(kind: &str, path: &str, marker: &str) -> Option<i64> {
    if path.is_empty() || marker.is_empty() {
        return None;
    }
    let eff = effective_transcript_path(kind, path);
    let mut last_end: Option<i64> = None;
    for_each_jsonl_line(Path::new(&eff), 0, |line, end_offset| {
        if line.contains(marker) && line_has_user_marker(kind, line, marker) {
            last_end = Some(end_offset);
        }
        true
    });
    last_end
}

fn for_each_jsonl_line(path: &Path, offset: i64, mut f: impl FnMut(&str, i64) -> bool) {
    let Ok(mut file) = File::open(path) else {
        return;
    };
    if offset > 0 && file.seek(SeekFrom::Start(offset as u64)).is_err() {
        return;
    }
    let mut pos = offset.max(0);
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let Ok(n) = reader.read_until(b'\n', &mut buf) else {
            return;
        };
        if n == 0 {
            return;
        }
        pos += n as i64;
        let line = String::from_utf8_lossy(&buf);
        let trimmed = line.trim();
        if !trimmed.is_empty() && !f(trimmed, pos) {
            return;
        }
    }
}

fn file_has_user_marker(kind: &str, path: &Path, marker: &str) -> bool {
    let mut matched = false;
    for_each_jsonl_line(path, 0, |line, _| {
        if line.contains(marker) && line_has_user_marker(kind, line, marker) {
            matched = true;
            return false;
        }
        true
    });
    matched
}

fn line_has_user_marker(kind: &str, line: &str, marker: &str) -> bool {
    let Ok(Value::Object(root)) = json::from_str::<Value>(line) else {
        return false;
    };
    let row_type = obj_str(&root, "type").unwrap_or_default();
    match kind {
        "claude" | "cursor" | "dsh" => {
            let user = if matches!(kind, "cursor" | "dsh") { obj_str(&root, "role").as_deref() == Some("user") } else { row_type == "user" };
            if !user {
                return false;
            }
            let Some(Value::Object(msg)) = root.get("message") else {
                return false;
            };
            let role = obj_str(msg, "role").unwrap_or_default();
            if !role.is_empty() && role != "user" {
                return false;
            }
            msg.get("content")
                .is_some_and(|c| extract_text_content(c).contains(marker))
        }
        "codex" => {
            let Some(Value::Object(payload)) = root.get("payload") else {
                return false;
            };
            if row_type == "response_item" && obj_str(payload, "role").as_deref() == Some("user") {
                return payload
                    .get("content")
                    .is_some_and(|c| extract_text_content(c).contains(marker));
            }
            if row_type == "event_msg"
                && obj_str(payload, "type").as_deref() == Some("user_message")
            {
                return obj_str(payload, "message")
                    .is_some_and(|m| m.contains(marker));
            }
            false
        }
        "kimi" => {
            if row_type == "turn.prompt" {
                if root
                    .get("input")
                    .is_some_and(|v| extract_text_content(v).contains(marker))
                {
                    return true;
                }
            }
            if row_type == "context.append_message" {
                if let Some(Value::Object(msg)) = root.get("message") {
                    if obj_str(msg, "role").as_deref() == Some("user") {
                        return msg
                            .get("content")
                            .is_some_and(|c| extract_text_content(c).contains(marker));
                    }
                }
            }
            false
        }
        "grok" => {
            row_type == "user"
                && root
                    .get("content")
                    .is_some_and(|c| extract_text_content(c).contains(marker))
        }
        "agy" => {
            // Only USER_INPUT matches; delegate conversations start with SYSTEM_MESSAGE.
            row_type == "USER_INPUT"
                && root
                    .get("content")
                    .is_some_and(|c| extract_text_content(c).contains(marker))
        }
        _ => false,
    }
}

fn assistant_message_tail(path: &str, offset: i64, role_key: &str) -> String {
    let mut last = String::new();
    for_each_jsonl_line(Path::new(path), offset, |line, _| {
        let Ok(Value::Object(root)) = json::from_str::<Value>(line) else {
            return true;
        };
        if obj_str(&root, role_key).as_deref() != Some("assistant") {
            return true;
        }
        let Some(Value::Object(msg)) = root.get("message") else {
            return true;
        };
        let Some(Value::Array(parts)) = msg.get("content") else {
            return true;
        };
        let mut joined = String::new();
        for p in parts.iter() {
            if let Value::Object(po) = p {
                if obj_str(po, "type").as_deref() == Some("text") {
                    if let Some(t) = obj_str(po, "text") {
                        joined.push_str(&t);
                    }
                }
            }
        }
        if !joined.is_empty() {
            last = joined;
        }
        true
    });
    last
}

fn codex_tail(path: &str, offset: i64) -> String {
    let mut last = String::new();
    for_each_jsonl_line(Path::new(path), offset, |line, _| {
        if !line.contains("\"task_complete\"") {
            return true;
        }
        let Ok(Value::Object(root)) = json::from_str::<Value>(line) else {
            return true;
        };
        if let Some(Value::Object(payload)) = root.get("payload") {
            if obj_str(payload, "type").as_deref() == Some("task_complete") {
                if let Some(m) = obj_str(payload, "last_agent_message") {
                    if !m.is_empty() {
                        last = m;
                    }
                }
            }
        }
        true
    });
    last
}

fn kimi_turn_end(path: &str, offset: i64) -> (String, bool, i64) {
    let Ok(mut f) = File::open(path) else {
        return (String::new(), false, offset);
    };
    if offset > 0 && f.seek(SeekFrom::Start(offset as u64)).is_err() {
        return (String::new(), false, offset);
    }
    let mut data = Vec::new();
    if f.read_to_end(&mut data).is_err() {
        return (String::new(), false, offset);
    }
    let Some(end) = data.iter().rposition(|&b| b == b'\n') else {
        return (String::new(), false, offset);
    };
    let slice = String::from_utf8_lossy(&data[..=end]);

    let mut texts: BTreeMap<(String, String), String> = BTreeMap::new();
    let mut final_text = String::new();
    let mut ended = false;

    for raw in slice.split('\n') {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(Value::Object(root)) = json::from_str::<Value>(trimmed) else {
            continue;
        };
        if obj_str(&root, "type").as_deref() != Some("context.append_loop_event") {
            continue;
        }
        let Some(Value::Object(ev)) = root.get("event") else {
            continue;
        };
        let turn_id = ev.get("turnId").map(json::to_string).unwrap_or_default();
        let step = ev.get("step").map(json::to_string).unwrap_or_default();
        let key = (turn_id, step);
        match obj_str(ev, "type").as_deref() {
            Some("content.part") => {
                if let Some(Value::Object(part)) = ev.get("part") {
                    if obj_str(part, "type").as_deref() == Some("text") {
                        if let Some(t) = obj_str(part, "text") {
                            texts.entry(key).or_default().push_str(&t);
                        }
                    }
                }
            }
            Some("step.end") => {
                if obj_str(ev, "finishReason").as_deref() == Some("end_turn") {
                    final_text = texts.get(&key).cloned().unwrap_or_default();
                    ended = true;
                }
            }
            _ => {}
        }
    }
    (final_text, ended, offset + (end as i64) + 1)
}

fn grok_tail(path: &str, offset: i64) -> String {
    let mut last = String::new();
    for_each_jsonl_line(Path::new(path), offset, |line, _| {
        let Ok(Value::Object(root)) = json::from_str::<Value>(line) else {
            return true;
        };
        if obj_str(&root, "type").as_deref() != Some("assistant") {
            return true;
        }
        if let Some(content) = root.get("content") {
            let text = extract_text_content(content);
            if !text.trim().is_empty() {
                last = text;
            }
        }
        true
    });
    last
}

fn agy_tail(path: &str, offset: i64) -> String {
    let eff = effective_transcript_path("agy", path);
    let mut last = String::new();
    for_each_jsonl_line(Path::new(&eff), offset, |line, _| {
        let Ok(Value::Object(root)) = json::from_str::<Value>(line) else {
            return true;
        };
        match obj_str(&root, "type").as_deref() {
            Some("USER_INPUT") => last.clear(),
            Some("PLANNER_RESPONSE") => {
                if let Some(s) = obj_str(&root, "content") {
                    if !s.trim().is_empty() {
                        last = s;
                    }
                }
            }
            _ => {}
        }
        true
    });
    last
}

fn extract_text_content(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Array(arr) => {
            let mut out = String::new();
            for item in arr.iter() {
                if let Value::Object(o) = item {
                    if let Some(t) = obj_str(o, "text") {
                        out.push_str(&t);
                    }
                }
            }
            out
        }
        other => json::to_string(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::{now_unix_f64, random_hex};
    use std::io::Write;

    fn must_write(path: &Path, content: &str) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    #[test]
    fn transcript_discovery_and_parsers_for_supported_clis() {
        let home = std::env::temp_dir().join(format!("huddle-tr-test-{}", random_hex(4)));
        let now = now_unix_f64();
        let marker = "[huddle] subagent test of api-claude (m-deadbeef)";

        // 1. Claude (by session UUID).
        let claude_file = home.join(".claude/projects/proj/uuid-1.jsonl");
        must_write(
            &claude_file,
            "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"CLAUDE-ANS\"}]}}\n",
        );
        let got = find_transcript_in_home(&home, "claude", "uuid-1", "", now);
        assert_eq!(Path::new(&got), claude_file);
        let (ans, ok, _) = answer_after("claude", &got, 0, "");
        assert!(ok && ans == "CLAUDE-ANS");

        let dsh_file = home.join(".local/state/huddle-dsh/turns/demo.jsonl");
        let cursor_file = home.join(".cursor/projects/project/agent-transcripts/chat/chat.jsonl");
        let earlier = r#"{"role":"assistant","message":{"content":[{"type":"text","text":"old"}]}}"#;
        let request = r#"{"role":"user","message":{"content":[{"type":"text","text":"unique-marker"}]}}"#;
        let reply = r#"{"role":"assistant","message":{"content":[{"type":"text","text":"CURSOR-ANS"}]}}"#;
        must_write(&dsh_file, &format!("{earlier}\n{request}\n{reply}\n"));
        let ds = find_transcript_in_home(&home, "dsh", "", "unique-marker", now);
        assert_eq!(Path::new(&ds), dsh_file);
        assert!(find_transcript_in_home(&home, "dsh", "", "CURSOR-ANS", now).is_empty());
        assert_eq!(answer_after("dsh", &ds, 0, "").0, "CURSOR-ANS");
        must_write(&cursor_file, &format!("{earlier}\n{request}\n{reply}\n"));
        let got = find_transcript_in_home(&home, "cursor", "", "unique-marker", now);
        assert_eq!(Path::new(&got), cursor_file);
        assert!(find_transcript_in_home(&home, "cursor", "", "CURSOR-ANS", now).is_empty());
        let offset = find_marker_offset("cursor", &got, "unique-marker").unwrap();
        let (answer, ok, _) = answer_after("cursor", &got, offset, "old");
        assert!(ok && answer == "CURSOR-ANS");

        // 2. Codex (by marker + task_complete).
        let codex_file = home.join(".codex/sessions/2026/11/26/rollout-1.jsonl");
        must_write(
            &codex_file,
            &format!(
                "{{\"type\":\"response_item\",\"payload\":{{\"role\":\"user\",\"content\":[{{\"type\":\"input_text\",\"text\":\"{marker}\\n\\nhi\"}}]}}}}\n\
                 {{\"type\":\"event_msg\",\"payload\":{{\"type\":\"task_complete\",\"last_agent_message\":\"CODEX-ANS\"}}}}\n"
            ),
        );
        let got = find_transcript_in_home(&home, "codex", "", marker, now);
        assert_eq!(Path::new(&got), codex_file);
        let (ans, ok, _) = answer_after("codex", &got, 0, "");
        assert!(ok && ans == "CODEX-ANS");

        // 3. Kimi (by marker + wire step.end finishReason=end_turn).
        let kimi_file = home.join(".kimi-code/sessions/wd_1/session_1/agents/main/wire.jsonl");
        must_write(
            &kimi_file,
            &format!(
                "{{\"type\":\"turn.prompt\",\"input\":\"{marker} hi\"}}\n\
                 {{\"type\":\"context.append_loop_event\",\"event\":{{\"type\":\"content.part\",\"turnId\":\"1\",\"step\":1,\"part\":{{\"type\":\"text\",\"text\":\"KIMI-\"}}}}}}\n\
                 {{\"type\":\"context.append_loop_event\",\"event\":{{\"type\":\"content.part\",\"turnId\":\"1\",\"step\":1,\"part\":{{\"type\":\"text\",\"text\":\"ANS\"}}}}}}\n\
                 {{\"type\":\"context.append_loop_event\",\"event\":{{\"type\":\"step.end\",\"turnId\":\"1\",\"step\":1,\"finishReason\":\"end_turn\"}}}}\n"
            ),
        );
        let got = find_transcript_in_home(&home, "kimi", "", marker, now);
        assert_eq!(Path::new(&got), kimi_file);
        let (ans, ok, _) = answer_after("kimi", &got, 0, "");
        assert!(ok && ans == "KIMI-ANS");

        // 4. Grok (by marker + assistant content).
        let grok_file = home.join(".grok/sessions/wd/s1/chat_history.jsonl");
        must_write(
            &grok_file,
            &format!(
                "{{\"type\":\"user\",\"content\":\"{marker} hi\"}}\n\
                 {{\"type\":\"assistant\",\"content\":\"GROK-ANS\"}}\n"
            ),
        );
        let got = find_transcript_in_home(&home, "grok", "", marker, now);
        assert_eq!(Path::new(&got), grok_file);
        let (ans, ok, _) = answer_after("grok", &got, 0, "");
        assert!(ok && ans == "GROK-ANS");

        // 5. Agy: delegate conversation (SYSTEM_MESSAGE only) must be ignored; USER_INPUT matches.
        let del_file =
            home.join(".gemini/antigravity-cli/brain/del-1/.system_generated/logs/transcript_full.jsonl");
        must_write(
            &del_file,
            &format!(
                "{{\"type\":\"SYSTEM_MESSAGE\",\"content\":\"delegated {marker}\"}}\n\
                 {{\"type\":\"PLANNER_RESPONSE\",\"content\":\"DELEGATE-WRONG\"}}\n"
            ),
        );
        let main_file =
            home.join(".gemini/antigravity-cli/brain/main-1/.system_generated/logs/transcript_full.jsonl");
        must_write(
            &main_file,
            &format!(
                "{{\"type\":\"USER_INPUT\",\"content\":\"/boost {marker}\"}}\n\
                 {{\"type\":\"PLANNER_RESPONSE\",\"content\":\"intermediate\"}}\n\
                 {{\"type\":\"PLANNER_RESPONSE\",\"content\":\"AGY-FINAL\"}}\n"
            ),
        );
        let got = find_transcript_in_home(&home, "agy", "", marker, now);
        assert_eq!(Path::new(&got), main_file);
        let (ans, ok, _) = answer_after("agy", &got, 0, "");
        assert!(ok && ans == "AGY-FINAL");

        // 6. Claude marker discovery + FindMarkerOffset skipping earlier turns.
        let m2 = "message m-9a9b through huddle's MCP entry.";
        let claude_main = home.join(".claude/projects/proj/main-session.jsonl");
        must_write(
            &claude_main,
            &format!(
                "{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":\"earlier\"}}}}\n\
                 {{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"OLD-ANSWER\"}}]}}}}\n\
                 {{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":\"[huddle] {m2}\\n\\nnew\"}}}}\n"
            ),
        );
        let got = find_transcript_in_home(&home, "claude", "", m2, now);
        assert_eq!(Path::new(&got), claude_main);
        let off = find_marker_offset("claude", &got, m2).expect("marker offset");
        assert!(off > 0);
        let (ans, found, _) = answer_after("claude", &got, off, "");
        assert!(!found && ans.is_empty());

        let mut f = fs::OpenOptions::new().append(true).open(&claude_main).unwrap();
        writeln!(
            f,
            "{{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"NEW-ANSWER\"}}]}}}}"
        )
        .unwrap();
        drop(f);
        let (ans, found, _) = answer_after("claude", &got, off, "");
        assert!(found && ans == "NEW-ANSWER");

        let _ = fs::remove_dir_all(&home);
    }
}
