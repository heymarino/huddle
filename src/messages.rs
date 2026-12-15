use crate::ipc::{AgentRecord, VIA_RELAY};
use crate::util::shorten_home;
use miniserde::json;

pub fn display_name(kind: &str) -> &str {
    match kind {
        "claude" => "Claude Code",
        "codex" => "Codex",
        "kimi" => "Kimi",
        "grok" => "Grok",
        "agy" => "Antigravity",
        "cursor" => "Cursor Agent",
        "dsh" => "DSH",
        _ => kind,
    }
}

fn via_label(via: &str) -> &'static str {
    if via == VIA_RELAY {
        "huddle's relay"
    } else {
        "huddle's command line"
    }
}

/// Formats a one-way message matching `internal/hub/messages.go` `FormatTell`.
pub fn format_tell(sender: Option<&AgentRecord>, via: &str, body: &str) -> String {
    let entry = via_label(via);
    match sender {
        None => format!(
            "[huddle] message through {entry}, sent from a terminal with no agent in it.\n\n{body}"
        ),
        Some(s) => format!(
            "[huddle] message from {} ({}, {}) through {entry}.\n\n{body}",
            s.id,
            display_name(&s.kind),
            shorten_home(&s.project),
        ),
    }
}

/// Formats a question message matching `internal/hub/messages.go` `FormatAsk`.
pub fn format_ask(qid: &str, sender: Option<&AgentRecord>, via: &str, body: &str) -> String {
    let entry = via_label(via);
    let first = match sender {
        None => format!(
            "[huddle] question {qid} through {entry}, sent from a terminal with no agent in it."
        ),
        Some(s) => format!(
            "[huddle] question {qid} from {} ({}, {}) through {entry}.",
            s.id,
            display_name(&s.kind),
            shorten_home(&s.project),
        ),
    };
    format!("{first}\nReply with: huddle reply {qid} <<'EOF' … EOF\n\n{body}")
}

/// Formats an asynchronous reply notice matching `internal/hub/messages.go` `FormatReplyNotice`.
pub fn format_reply_notice(
    qid: &str,
    question_body: &str,
    responder: &AgentRecord,
    via: &str,
    reply_body: &str,
) -> String {
    let excerpt = collapse_excerpt(question_body, 160);
    let quoted = json::to_string(&excerpt);
    let suffix = if via == VIA_RELAY {
        " through huddle's relay."
    } else {
        "."
    };
    format!(
        "[huddle] reply to your question {qid} ({quoted}) from {} ({}, {}){suffix}\n\n{reply_body}",
        responder.id,
        display_name(&responder.kind),
        shorten_home(&responder.project),
    )
}

fn collapse_excerpt(s: &str, max_chars: usize) -> String {
    let mut collapsed = String::new();
    for word in s.split_whitespace() {
        if !collapsed.is_empty() {
            collapsed.push(' ');
        }
        collapsed.push_str(word);
    }
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let mut out: String = collapsed.chars().take(max_chars.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

pub fn normalize_caller_label(label: &str) -> &str {
    let s = label.trim();
    if s.is_empty() {
        "unknown"
    } else {
        s
    }
}

pub fn mcp_message_marker(id: &str) -> String {
    format!("message {id} through huddle's MCP entry.")
}

pub fn format_mcp_message(id: &str, caller_label: &str, body: &str) -> String {
    format!(
        "[huddle] message {id} through huddle's MCP entry.\nCaller: {}.\n\n{body}",
        normalize_caller_label(caller_label)
    )
}

pub fn format_mcp_ask(qid: &str, caller_label: &str, body: &str) -> String {
    format!(
        "[huddle] question {qid} through huddle's MCP entry.\nCaller: {}.\nReply with: huddle reply {qid} <<'EOF' … EOF\n\n{body}",
        normalize_caller_label(caller_label)
    )
}

/// "under a minute" or "12 min".
pub fn fmt_wait(secs: f64) -> String {
    match (secs / 60.0) as u64 {
        0 => "under a minute".into(),
        m => format!("{m} min"),
    }
}

/// Adds how long a message waited to the end of its first line, when that was
/// a minute or more and the line ends with a full stop.
pub fn with_wait(text: &str, secs: f64) -> String {
    let end = text.find('\n').unwrap_or(text.len());
    if secs < 60.0 || !text[..end].ends_with('.') {
        return text.to_string();
    }
    format!("{} Waited {}.{}", &text[..end], fmt_wait(secs), &text[end..])
}

/// Joins messages that reach an agent in one prompt. Each starts after a line
/// carrying `tag`, a random value no message text can know in advance, so text
/// inside a message cannot pass for the start of another one.
pub fn format_batch(mut texts: Vec<String>, tag: &str) -> String {
    let n = texts.len();
    if n <= 1 {
        return texts.pop().unwrap_or_default();
    }
    let mut out = format!(
        "[huddle] {n} messages, delivered together. Each starts after its own line \"--- huddle {tag} 1/{n} ---\", \"--- huddle {tag} 2/{n} ---\" and so on."
    );
    for (i, t) in texts.iter().enumerate() {
        out.push_str(&format!("\n\n--- huddle {tag} {}/{n} ---\n{t}", i + 1));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_agent(id: &str, kind: &str, project: &str) -> AgentRecord {
        AgentRecord {
            id: id.into(),
            kind: kind.into(),
            project: project.into(),
            ..Default::default()
        }
    }

    #[test]
    fn message_formats_match_go() {
        let sender = sample_agent("api-claude", "claude", "/tmp/api");
        assert_eq!(
            format_tell(Some(&sender), "cli", "hello"),
            "[huddle] message from api-claude (Claude Code, /tmp/api) through huddle's command line.\n\nhello"
        );
        assert_eq!(
            format_tell(None, "relay", "ping"),
            "[huddle] message through huddle's relay, sent from a terminal with no agent in it.\n\nping"
        );
        assert_eq!(
            format_ask("q-ab12", Some(&sender), "cli", "ready?"),
            "[huddle] question q-ab12 from api-claude (Claude Code, /tmp/api) through huddle's command line.\nReply with: huddle reply q-ab12 <<'EOF' … EOF\n\nready?"
        );
        let resp = sample_agent("db-codex", "codex", "/tmp/db");
        assert_eq!(
            format_reply_notice("q-ab12", "what   version\nis it?", &resp, "relay", "v42"),
            "[huddle] reply to your question q-ab12 (\"what version is it?\") from db-codex (Codex, /tmp/db) through huddle's relay.\n\nv42"
        );
    }
}
