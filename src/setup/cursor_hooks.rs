use super::backup_file;
use crate::util;
use miniserde::json::{self, Array, Object, Value};
use std::{fs, io, path::Path};

const EVENTS: &[(&str, &str)] = &[
    ("sessionStart", "idle"),
    ("beforeSubmitPrompt", "working"),
    ("stop", "done"),
    ("sessionEnd", "clear"),
];

// Compare during planning, and re-read during installation so new user hooks survive.
pub(super) fn update(path: &Path, install: bool, apply: bool) -> Result<bool, String> {
    let mut root = match fs::read_to_string(path) {
        Ok(raw) => match json::from_str::<Value>(&raw) {
            Ok(Value::Object(root)) => root,
            _ => return Err(format!("{} must contain a JSON object", path.display())),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound && install => Object::new(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    if !install && !root.contains_key("hooks") {
        return Ok(false);
    }
    let mut changed = false;
    if install && !root.contains_key("version") {
        root.insert(
            "version".into(),
            Value::Number(miniserde::json::Number::U64(1)),
        );
        changed = true;
    }
    let Value::Object(hooks) = root
        .entry("hooks".into())
        .or_insert_with(|| Value::Object(Object::new()))
    else {
        return Err(format!("{}: hooks must be an object", path.display()));
    };
    for &(event, state) in EVENTS {
        if !install && !hooks.contains_key(event) {
            continue;
        }
        let Value::Array(entries) = hooks
            .entry(event.into())
            .or_insert_with(|| Value::Array(Array::new()))
        else {
            return Err(format!(
                "{}: hooks.{event} must be an array",
                path.display()
            ));
        };
        let command =
            format!(r#"sh "$HOME/.agents/skills/huddle/hooks/cursor-hc-status.sh" {state}"#);
        let ours = |item: &Value| {
            matches!(item, Value::Object(o)
            if matches!(o.get("command"), Some(Value::String(s)) if s == &command))
        };
        if install && !entries.iter().any(ours) {
            let mut item = Object::new();
            item.insert("command".into(), Value::String(command));
            entries.push(Value::Object(item));
            changed = true;
        } else if !install && entries.iter().any(ours) {
            entries.retain(|item| !ours(item));
            if entries.is_empty() {
                hooks.remove(event);
            }
            changed = true;
        }
    }
    if changed && apply {
        backup_file(path)?;
        util::atomic_write_private(
            path,
            format!("{}\n", util::pretty_json(&Value::Object(root))).as_bytes(),
        )?;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_existing_hooks_and_rejects_malformed_settings() {
        let dir = std::env::temp_dir().join(format!("huddle-cursor-{}", util::random_hex(4)));
        fs::create_dir(&dir).unwrap();
        let p = dir.join("hooks.json");
        let previous = r#"{"version":1,"hooks":{"sessionStart":[{"command":"my-hook"}]}}"#;
        fs::write(&p, previous).unwrap();
        assert!(update(&p, true, true).unwrap());
        assert!(!update(&p, true, true).unwrap());
        assert!(update(&p, false, true).unwrap());
        let normalized = |s: &str| json::to_string(&json::from_str::<Value>(s).unwrap());
        assert_eq!(
            normalized(&fs::read_to_string(&p).unwrap()),
            normalized(previous)
        );
        fs::write(&p, "broken").unwrap();
        assert!(update(&p, true, true).is_err());
        assert_eq!(fs::read_to_string(&p).unwrap(), "broken");
        fs::remove_dir_all(dir).unwrap();
    }
}
