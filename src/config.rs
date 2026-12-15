use crate::ipc::ProfileDto;
use crate::paths;
use crate::util::shorten_home;
use miniserde::json::{self, Number, Object, Value};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

pub const MAIN_KINDS: &[&str] = &["claude", "codex", "kimi", "grok", "agy"];
pub const KINDS: &[&str] = &["claude", "codex", "kimi", "grok", "agy", "cursor", "dsh"];
pub const DEFAULT_MAX_CHILDREN: i64 = 4;
pub const DEFAULT_MAX_SUBAGENTS: i64 = 10;

#[derive(Clone, PartialEq, Eq)]
#[cfg_attr(test, derive(Debug))]
pub struct Profile {
    pub name: String,
    pub kind: String,
    pub args: Vec<String>,
    pub after_start: Vec<String>,
    pub use_note: String,
}

impl Profile {
    pub fn to_dto(&self) -> ProfileDto {
        ProfileDto {
            name: self.name.clone(),
            kind: self.kind.clone(),
            args: self.args.clone(),
            after_start: self.after_start.clone(),
            r#use: self.use_note.clone(),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
#[cfg_attr(test, derive(Debug))]
pub struct Limits {
    pub max_children: i64,
    pub max_subagents: i64,
}

#[derive(Clone)]
#[cfg_attr(test, derive(Debug))]
pub struct Config {
    pub profiles: BTreeMap<String, Profile>,
    pub profile_order: Vec<String>,
    #[allow(dead_code)]
    pub mains: BTreeMap<String, Profile>,
    #[allow(dead_code)]
    pub limits: Limits,
    #[allow(dead_code)]
    pub source: PathBuf,
}

/// Returns `<config_dir>/agents.json` when that file exists, otherwise
/// `<skill_dir>/agents.json` when present, or `None` if neither exists.
pub fn resolve_path(skill_dir: Option<&Path>, config_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = config_dir {
        let p = dir.join("agents.json");
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(dir) = skill_dir {
        let p = dir.join("agents.json");
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// Returns the legacy-TOML warning line if `<config>/agents.toml` exists while
/// `<config>/agents.json` does not.
pub fn legacy_toml_notice() -> Option<String> {
    let cfg_dir = paths::config_dir().ok()?;
    legacy_toml_notice_in(&cfg_dir)
}

pub fn legacy_toml_notice_in(config_dir: &Path) -> Option<String> {
    let toml_path = config_dir.join("agents.toml");
    let json_path = config_dir.join("agents.json");
    if toml_path.is_file() && !json_path.is_file() {
        let shown = shorten_home(&toml_path.to_string_lossy());
        return Some(format!(
            "{shown} is from an earlier huddle and is no longer read; convert it to agents.json (same fields, JSON) or delete it."
        ));
    }
    None
}

/// Loads `<config>/agents.json` as the whole config when it exists, falling back
/// to `<skill>/agents.json` only when there is no user file.
pub fn load() -> Result<Config, String> {
    let cfg_dir = paths::config_dir()?;
    let skill = paths::skill_dir();
    load_from(skill.as_deref(), Some(cfg_dir.as_path()))
}

pub fn load_from(skill_dir: Option<&Path>, config_dir: Option<&Path>) -> Result<Config, String> {
    let path = resolve_path(skill_dir, config_dir).ok_or_else(|| {
        "agents.json not found (set HUDDLE_SKILL_DIR or create <config>/agents.json)".to_string()
    })?;
    load_file(&path)
}

pub fn load_file(path: &Path) -> Result<Config, String> {
    let raw_text =
        fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let root = match json::from_str::<Value>(&raw_text) {
        Ok(Value::Object(o)) => o,
        Ok(_) => return Err(format!("parse {}: top-level value must be a JSON object", path.display())),
        Err(e) => return Err(format!("parse {}: invalid JSON ({e})", path.display())),
    };

    let mut limits = Limits {
        max_children: DEFAULT_MAX_CHILDREN,
        max_subagents: DEFAULT_MAX_SUBAGENTS,
    };
    if let Some(val) = root.get("limits") {
        let Value::Object(obj) = val else {
            return Err(format!("parse {}: \"limits\" must be an object", path.display()));
        };
        if let Some(v) = obj.get("max_children") {
            limits.max_children = expect_i64(v, path, "limits.max_children")?;
        }
        if let Some(v) = obj.get("max_subagents") {
            limits.max_subagents = expect_i64(v, path, "limits.max_subagents")?;
        }
    }

    let mut mains = BTreeMap::new();
    for &k in MAIN_KINDS {
        mains.insert(
            k.to_string(),
            Profile {
                name: format!("main.{k}"),
                kind: k.to_string(),
                args: Vec::new(),
                after_start: Vec::new(),
                use_note: String::new(),
            },
        );
    }

    if let Some(val) = root.get("main") {
        let Value::Object(obj) = val else {
            return Err(format!("parse {}: \"main\" must be an object", path.display()));
        };
        for (kind, entry) in obj.iter() {
            if !MAIN_KINDS.contains(&kind.as_str()) {
                return Err(format!(
                    "{}: main.{kind}: kind must be one of {}",
                    path.display(),
                    MAIN_KINDS.join(", ")
                ));
            }
            let Value::Object(pt) = entry else {
                return Err(format!(
                    "parse {}: main.{kind} must be an object",
                    path.display()
                ));
            };
            let ctx = format!("main.{kind}");
            if let Some(p) = mains.get_mut(kind) {
                if let Some(args) = opt_str_array(pt, "args", path, &ctx)? {
                    p.args = args;
                }
                if let Some(after) = opt_str_array(pt, "after_start", path, &ctx)? {
                    p.after_start = after;
                }
                if let Some(u) = opt_str(pt, "use", path, &ctx)? {
                    let t = u.trim();
                    if !t.is_empty() {
                        p.use_note = t.to_string();
                    }
                }
            }
        }
    }

    let mut profiles = BTreeMap::new();
    let mut profile_order = Vec::new();
    if let Some(val) = root.get("profiles") {
        let Value::Array(arr) = val else {
            return Err(format!(
                "parse {}: \"profiles\" must be an array",
                path.display()
            ));
        };
        for (idx, item) in arr.iter().enumerate() {
            let Value::Object(pt) = item else {
                return Err(format!(
                    "parse {}: profiles[{idx}] must be an object",
                    path.display()
                ));
            };
            let idx_ctx = format!("profiles[{idx}]");
            let name = opt_str(pt, "name", path, &idx_ctx)?
                .unwrap_or_default()
                .trim()
                .to_string();
            if name.is_empty() {
                return Err(format!(
                    "{}: profiles[{idx}]: \"name\" is required",
                    path.display()
                ));
            }
            if profiles.contains_key(&name) {
                return Err(format!(
                    "{}: duplicate profile {name:?}",
                    path.display()
                ));
            }
            let ctx = format!("profile {name:?}");
            let kind = opt_str(pt, "kind", path, &ctx)?.unwrap_or_default();
            if !KINDS.contains(&kind.as_str()) {
                return Err(format!(
                    "{}: profile {name:?}: kind must be one of {}",
                    path.display(),
                    KINDS.join(", ")
                ));
            }
            let use_note = opt_str(pt, "use", path, &ctx)?
                .unwrap_or_default()
                .trim()
                .to_string();
            if use_note.is_empty() {
                return Err(format!(
                    "{}: profile {name:?}: \"use\" is required",
                    path.display()
                ));
            }
            let args = opt_str_array(pt, "args", path, &ctx)?.unwrap_or_default();
            let after_start = opt_str_array(pt, "after_start", path, &ctx)?.unwrap_or_default();

            profile_order.push(name.clone());
            profiles.insert(
                name.clone(),
                Profile {
                    name,
                    kind,
                    args,
                    after_start,
                    use_note,
                },
            );
        }
    }

    Ok(Config {
        profiles,
        profile_order,
        mains,
        limits,
        source: path.to_path_buf(),
    })
}

#[inline(never)]
fn parse_err(path: &Path, detail: &str) -> String {
    format!("parse {}: {detail}", path.display())
}

fn expect_i64(v: &Value, path: &Path, ctx: &str) -> Result<i64, String> {
    match v {
        Value::Number(Number::I64(n)) => Ok(*n),
        Value::Number(Number::U64(n)) => Ok(*n as i64),
        _ => Err(parse_err(path, &format!("{ctx} must be an integer"))),
    }
}

fn opt_str(obj: &Object, key: &str, path: &Path, ctx: &str) -> Result<Option<String>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        _ => Err(parse_err(path, &format!("{ctx}.{key} must be a string"))),
    }
}

fn opt_str_array(
    obj: &Object,
    key: &str,
    path: &Path,
    ctx: &str,
) -> Result<Option<Vec<String>>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr.iter() {
                match item {
                    Value::String(s) => out.push(s.clone()),
                    _ => {
                        return Err(parse_err(
                            path,
                            &format!("{ctx}.{key} elements must be strings"),
                        ));
                    }
                }
            }
            Ok(Some(out))
        }
        _ => Err(parse_err(
            path,
            &format!("{ctx}.{key} must be an array of strings"),
        )),
    }
}

/// Locates the executable for a supported CLI kind on PATH or known user install dirs.
pub fn find_cli(kind: &str) -> Option<PathBuf> {
    if kind == "dsh" {
        if cfg!(windows) {
            return None;
        }
        // Allow a separately installed adapter. Never auto-run a hook from the project cwd.
        if let Some(bin) = look_path("huddle-dsh") {
            return Some(bin);
        }
        look_path("dsh")?;
        look_path("python3")?;
        let exe = env::current_exe().ok()?;
        let bin = exe.parent()?;
        let mut candidates = Vec::new();
        // Installed: <skill>/bin/[platform/]huddle. Cargo: <repo>/target/[triple/]debug/huddle.
        for dir in bin.ancestors().take(3) {
            if let Some(root) = dir.parent() {
                if dir.ends_with("bin") {
                    candidates.push(root.join("hooks/huddle-dsh"));
                } else if dir.ends_with("target") {
                    candidates.push(root.join("huddle/hooks/huddle-dsh"));
                }
            }
        }
        if let Ok(home) = paths::home_dir() {
            candidates.push(home.join(".agents/skills/huddle/hooks/huddle-dsh"));
        }
        return candidates.into_iter().find(|path| is_executable(path));
    }
    if kind == "cursor" {
        return ["cursor-agent", "agent"].iter()
            .filter_map(|name| find_executable(name))
            .filter_map(|path| path.canonicalize().ok())
            .find(|real| is_cursor_executable(real));
    }
    find_executable(kind)
}

// Cursor installs both aliases into cursor-agent/versions/<version>/cursor-agent.
fn is_cursor_executable(real: &Path) -> bool {
    matches!(real.file_name().and_then(|s| s.to_str()), Some("cursor-agent" | "cursor-agent.exe"))
        && real.parent().and_then(Path::parent)
            .is_some_and(|dir| dir.ends_with(Path::new("cursor-agent").join("versions")))
}

fn find_executable(kind: &str) -> Option<PathBuf> {
    if let Some(found) = look_path(kind) {
        return Some(found);
    }
    let bin_name = if cfg!(windows) {
        format!("{kind}.exe")
    } else {
        kind.to_string()
    };
    let mut candidates = Vec::new();
    if let Ok(home) = paths::home_dir() {
        if kind == "kimi" {
            candidates.push(home.join(".kimi-code").join("bin").join(&bin_name));
        }
        candidates.push(home.join(".local").join("bin").join(&bin_name));
    }
    if cfg!(target_os = "macos") {
        candidates.push(PathBuf::from("/opt/homebrew/bin").join(&bin_name));
    }
    for c in candidates {
        if c.is_file() {
            return Some(c);
        }
    }
    None
}

pub fn look_path(name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    let bin_name = if cfg!(windows) && !name.ends_with(".exe") {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    for dir in env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let cand = dir.join(&bin_name);
        if is_executable(&cand) {
            return Some(cand);
        }
        #[cfg(windows)]
        if Path::new(name).extension().is_none() {
            for ext in ["cmd", "bat", "com"] {
                let shim = dir.join(name).with_extension(ext);
                if is_executable(&shim) {
                    return Some(shim);
                }
            }
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::random_hex;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = env::temp_dir().join(format!("huddle-cfg-{tag}-{}", random_hex(4)));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn recognizes_only_cursor_install_layout() {
        assert!(is_cursor_executable(Path::new("share/cursor-agent/versions/v1/cursor-agent")));
        assert!(!is_cursor_executable(Path::new("bin/cursor-agent")));
        assert!(!is_cursor_executable(Path::new(".grok/bin/agent-host")));
    }

    #[test]
    fn user_file_is_whole_config_with_builtin_fallbacks() {
        let skill = temp_dir("skill");
        let cfg_dir = temp_dir("user");

        fs::write(
            skill.join("agents.json"),
            r#"{
  "limits": {"max_children": 6, "max_subagents": 12},
  "main": {"grok": {"args": ["--allow", "Bash(huddle *)"]}},
  "profiles": [
    {"name": "claude", "kind": "claude", "args": ["--permission-mode", "auto"], "use": "skill claude"},
    {"name": "kimi", "kind": "kimi", "args": ["-y"], "use": "skill kimi"}
  ]
}"#,
        )
        .unwrap();

        // Legacy agents.toml without agents.json is ignored and triggers notice.
        fs::write(cfg_dir.join("agents.toml"), "[profile.old]\nkind = \"claude\"\n").unwrap();
        let notice = legacy_toml_notice_in(&cfg_dir).expect("expected legacy TOML notice");
        assert!(notice.contains("agents.toml is from an earlier huddle and is no longer read"));

        // Without user agents.json -> skill defaults load (TOML ignored).
        let fallback = load_from(Some(&skill), Some(&cfg_dir)).unwrap();
        assert_eq!(fallback.source, skill.join("agents.json"));
        assert_eq!(fallback.profile_order, vec!["claude", "kimi"]);
        assert_eq!(fallback.limits.max_children, 6);

        // With user agents.json -> user file is the whole config; legacy notice clears.
        let user_path = cfg_dir.join("agents.json");
        fs::write(
            &user_path,
            r#"{
  "main": {"claude": {"args": ["--model", "sonnet"]}},
  "profiles": [
    {"name": "codex-xhigh", "kind": "codex", "args": ["--no-alt-screen"], "use": "user codex"},
    {"name": "claude", "kind": "claude", "use": "user claude"}
  ]
}"#,
        )
        .unwrap();

        assert!(legacy_toml_notice_in(&cfg_dir).is_none());

        let user = load_from(Some(&skill), Some(&cfg_dir)).unwrap();
        assert_eq!(user.source, user_path);
        assert_eq!(user.profile_order, vec!["codex-xhigh", "claude"]);
        assert!(!user.profiles.contains_key("kimi"));
        assert!(user.profiles["claude"].args.is_empty());
        assert!(user.profiles["claude"].after_start.is_empty());
        assert_eq!(user.limits.max_children, DEFAULT_MAX_CHILDREN);
        assert_eq!(user.limits.max_subagents, DEFAULT_MAX_SUBAGENTS);
        assert!(user.mains["grok"].args.is_empty());
        assert!(user.mains["kimi"].args.is_empty());
        assert_eq!(user.mains["claude"].args, vec!["--model", "sonnet"]);

        // Missing `use` fails clearly naming the file.
        let bad = cfg_dir.join("bad.json");
        fs::write(&bad, r#"{"profiles":[{"name":"x","kind":"claude"}]}"#).unwrap();
        let err = load_file(&bad).unwrap_err();
        assert!(err.contains("bad.json") && err.contains("\"use\" is required"), "got: {err}");

        let _ = fs::remove_dir_all(&skill);
        let _ = fs::remove_dir_all(&cfg_dir);
    }

    #[test]
    fn repo_skill_agents_json_parses_cleanly() {
        let p = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("huddle")
            .join("agents.json");
        let cfg = load_file(&p).expect("huddle/agents.json must load cleanly");
        assert_eq!(
            cfg.profile_order,
            vec!["claude", "codex", "cursor", "dsh", "dsh-review", "kimi", "kimi-scan", "grok", "agy", "agy-boost", "agy-swarm"]
        );
        assert!(!cfg.mains.contains_key("dsh"));
        assert_eq!(cfg.profiles["dsh"].args, ["execute"]);
        assert_eq!(cfg.profiles["dsh-review"].args, ["review"]);
        assert!(!cfg.mains.contains_key("cursor"));
        assert!(cfg.profiles["cursor"].args.is_empty());
        for (cli, profile) in [("cursor", ""), ("", "cursor"), ("dsh", ""), ("", "dsh-review")] {
            assert!(crate::command_layer::resolve_main_start_profile(&cfg, cli, profile).is_err());
        }
        assert_eq!(cfg.limits.max_children, 4);
        assert_eq!(cfg.limits.max_subagents, 10);
        assert_eq!(cfg.mains["grok"].args, vec!["--allow", "Bash(huddle *)"]);
        assert_eq!(cfg.profiles["agy-boost"].after_start, vec!["/boost"]);
    }
}
