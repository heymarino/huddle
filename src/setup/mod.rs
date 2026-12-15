mod cursor_hooks;
pub mod doctor;
pub mod selftest;
pub mod service;
pub mod toml_edit;
#[cfg(windows)]
mod windows_path;

use crate::backend::hc::find_hc;
use crate::backend::herdr::find_herdr;
use crate::client;
use crate::config;
use crate::mcp;
use crate::paths;
use crate::util;
use crate::version;
use miniserde::json::{self, Array, Object, Value};
use std::collections::BTreeMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub const CLAUDE_RULE: &str = "Bash(huddle:*)";
pub const AGY_RULE: &str = "command(huddle)";

fn herdr_integration_name(kind: &str) -> &'static str {
    match kind {
        "claude" => "claude",
        "codex" => "codex",
        "kimi" => "kimi",
        "grok" => "grok",
        "agy" => "antigravity-cli",
        "cursor" => "cursor",
        _ => "",
    }
}

pub struct Env {
    pub home: PathBuf,
    pub os: String,
    pub arch: String,
    pub xdg_config_home: String,
    pub config_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub mcp_port: u16,
    pub path_env: String,
    pub service_mode: String,
    pub skill_source: Option<PathBuf>,
    pub version: String,
    pub isolate_apps: bool,
    #[cfg(test)]
    pub test_clis: Option<Vec<&'static str>>,
    #[cfg(test)]
    pub test_hc: Option<Option<PathBuf>>,
    #[cfg(test)]
    pub test_herdr: Option<Option<PathBuf>>,
}

fn current_go_os() -> &'static str {
    match env::consts::OS {
        "macos" => "darwin",
        other => other,
    }
}

fn current_go_arch() -> &'static str {
    match env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => other,
    }
}

impl Env {
    pub fn from_process() -> Result<Self, String> {
        let home = paths::home_dir()?;
        let config_dir = paths::config_dir()?;
        let runtime_dir = paths::runtime_dir()?;
        let mcp_port = paths::mcp_port()?;
        Ok(Self {
            home,
            os: current_go_os().to_string(),
            arch: current_go_arch().to_string(),
            xdg_config_home: env::var("XDG_CONFIG_HOME").unwrap_or_default(),
            config_dir,
            runtime_dir,
            mcp_port,
            path_env: env::var("PATH").unwrap_or_default(),
            service_mode: env::var("HUDDLE_SERVICE")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase(),
            skill_source: paths::skill_dir(),
            version: version::version().to_string(),
            isolate_apps: false,
            #[cfg(test)]
            test_clis: None,
            #[cfg(test)]
            test_hc: None,
            #[cfg(test)]
            test_herdr: None,
        })
    }

    pub fn skip_service_control(&self) -> bool {
        self.service_mode == "none"
    }

    pub fn skill_home(&self) -> PathBuf {
        self.home.join(".agents").join("skills").join("huddle")
    }

    pub fn local_bin_link(&self) -> PathBuf {
        if self.os == "windows" {
            return self.target_binary();
        }
        self.home.join(".local").join("bin").join("huddle")
    }

    pub fn claude_skill_path(&self) -> PathBuf {
        self.home.join(".claude").join("skills").join("huddle")
    }

    pub fn agy_skill_path(&self) -> PathBuf {
        self.home
            .join(".gemini")
            .join("config")
            .join("skills")
            .join("huddle")
    }

    pub fn claude_settings_path(&self) -> PathBuf {
        self.home.join(".claude").join("settings.json")
    }

    pub fn agy_settings_path(&self) -> PathBuf {
        self.home
            .join(".gemini")
            .join("antigravity-cli")
            .join("settings.json")
    }

    pub fn codex_config_path(&self) -> PathBuf {
        self.home.join(".codex").join("config.toml")
    }

    pub fn roaming_dir(&self) -> PathBuf {
        if !self.isolate_apps {
            if let Some(dir) = env::var_os("APPDATA").filter(|s| !s.is_empty()) {
                return dir.into();
            }
        }
        self.home.join("AppData").join("Roaming")
    }

    pub fn claude_desktop_config_path(&self) -> PathBuf {
        if self.os == "windows" {
            self.roaming_dir().join("Claude").join("claude_desktop_config.json")
        } else if self.os == "darwin" {
            self.home
                .join("Library")
                .join("Application Support")
                .join("Claude")
                .join("claude_desktop_config.json")
        } else {
            let base = if self.xdg_config_home.trim().is_empty() {
                self.home.join(".config")
            } else {
                PathBuf::from(self.xdg_config_home.trim())
            };
            base.join("Claude").join("claude_desktop_config.json")
        }
    }

    pub fn token_path(&self) -> PathBuf {
        self.config_dir.join("mcp-token")
    }

    pub fn platform_dir_name(&self) -> String {
        format!("{}-{}", self.os, self.arch)
    }

    pub fn launcher_in(&self, skill: &Path) -> PathBuf {
        skill.join("bin").join(if self.os == "windows" { "huddle.cmd" } else { "huddle" })
    }

    pub fn platform_binary_in(&self, skill_dir: &Path) -> PathBuf {
        skill_dir
            .join("bin")
            .join(self.platform_dir_name())
            .join(if self.os == "windows" { "huddle.exe" } else { "huddle" })
    }

    pub fn target_binary(&self) -> PathBuf {
        self.platform_binary_in(&self.skill_home())
    }

    pub fn find_cli(&self, kind: &str) -> Option<PathBuf> {
        #[cfg(test)]
        if let Some(ref list) = self.test_clis {
            return if list.contains(&kind) {
                Some(PathBuf::from(format!("/fake/bin/{kind}")))
            } else {
                None
            };
        }
        config::find_cli(kind)
    }

    pub fn cli_installed(&self, kind: &str) -> bool {
        self.find_cli(kind).is_some()
    }

    pub fn find_hc(&self) -> Option<PathBuf> {
        #[cfg(test)]
        if let Some(ref ov) = self.test_hc {
            return ov.clone();
        }
        find_hc().ok()
    }

    pub fn find_herdr(&self) -> Option<PathBuf> {
        #[cfg(test)]
        if let Some(ref ov) = self.test_herdr {
            return ov.clone();
        }
        find_herdr().ok()
    }

    fn local_app_data(&self) -> PathBuf {
        if !self.isolate_apps {
            if let Some(dir) = env::var_os("LOCALAPPDATA").filter(|s| !s.is_empty()) {
                return dir.into();
            }
        }
        self.home.join("AppData/Local")
    }

    pub fn chatgpt_desktop_installed(&self) -> bool {
        if self.os == "windows" {
            let packages = self.local_app_data().join("Packages");
            return packages.join("OpenAI.ChatGPT-Desktop_2p2nqsd0c76g0").is_dir();
        }
        if self.os == "darwin" {
            if self.home.join("Applications").join("ChatGPT.app").is_dir()
                || self
                    .home
                    .join("Library")
                    .join("Application Support")
                    .join("com.openai.chat")
                    .is_dir()
            {
                return true;
            }
            return !self.isolate_apps && Path::new("/Applications/ChatGPT.app").is_dir();
        }
        if self
            .home
            .join(".local")
            .join("share")
            .join("applications")
            .join("chatgpt.desktop")
            .is_file()
        {
            return true;
        }
        !self.isolate_apps && Path::new("/usr/share/applications/chatgpt.desktop").is_file()
    }

    pub fn claude_desktop_installed(&self) -> bool {
        if self
            .claude_desktop_config_path()
            .parent()
            .is_some_and(|p| p.is_dir())
        {
            return true;
        }
        if self.os == "darwin" {
            if self.home.join("Applications").join("Claude.app").is_dir() {
                return true;
            }
            return !self.isolate_apps && Path::new("/Applications/Claude.app").is_dir();
        }
        if self
            .home
            .join(".local")
            .join("share")
            .join("applications")
            .join("claude.desktop")
            .is_file()
        {
            return true;
        }
        !self.isolate_apps && Path::new("/usr/share/applications/claude.desktop").is_file()
    }

    pub fn desired_mcp_url(&self, read_only: bool) -> Result<(String, bool), String> {
        let tok_path = self.token_path();
        if let Ok(raw) = fs::read_to_string(&tok_path) {
            let tok = raw.trim();
            if !tok.is_empty() {
                return Ok((format!("http://127.0.0.1:{}/mcp/{tok}", self.mcp_port), true));
            }
        }
        if read_only {
            return Ok((
                format!("http://127.0.0.1:{}/mcp/<token>", self.mcp_port),
                false,
            ));
        }
        let tok = mcp::load_or_create_token(&tok_path)?;
        Ok((format!("http://127.0.0.1:{}/mcp/{tok}", self.mcp_port), true))
    }

    pub fn codex_daemon_on(&self) -> bool {
        if !self.cli_installed("codex") {
            return false;
        }
        let Ok(raw) = fs::read_to_string(self.codex_config_path()) else {
            return true;
        };
        toml_edit::read_toml_bool(&raw, "features", "daemon_auto_start").unwrap_or(true)
    }

    pub fn codex_daemon_off(&self) -> Result<(), String> {
        let cfg_path = self.codex_config_path();
        edit_text_with_backup(&cfg_path, |old| {
            Ok(Some(toml_edit::set_toml_key(
                old,
                "features",
                "daemon_auto_start",
                "false",
            )))
        })?;
        if self.codex_daemon_on() {
            return Err(format!(
                "could not set features.daemon_auto_start in {}; set it to false by hand",
                cfg_path.display()
            ));
        }
        Ok(())
    }

    pub fn codex_daemon_running(&self) -> bool {
        if self.skip_service_control() {
            return false;
        }
        let Some(codex_bin) = self.find_cli("codex") else {
            return false;
        };
        let (code, out) = run_quick_cmd(
            Duration::from_secs(10),
            Some(self),
            &codex_bin,
            &["app-server", "daemon", "version"],
        );
        if code != 0 {
            return false;
        }
        if let Ok(Value::Object(obj)) = json::from_str::<Value>(&out) {
            if let Some(Value::String(st)) = obj.get("status") {
                return st == "running";
            }
        }
        false
    }

    pub fn missing_herdr_integrations(&self, herdr_bin: &Path) -> Vec<&'static str> {
        let (code, out) = run_quick_cmd(
            Duration::from_secs(15),
            Some(self),
            herdr_bin,
            &["integration", "status"],
        );
        let mut current: Vec<String> = Vec::new();
        if code == 0 {
            for line in out.lines() {
                if line.contains(": current") {
                    if let Some((name, _)) = line.split_once(':') {
                        current.push(name.trim().to_string());
                    }
                }
            }
        }
        let mut missing = Vec::new();
        for &kind in config::KINDS {
            let name = herdr_integration_name(kind);
            if !name.is_empty() && self.cli_installed(kind) && !current.iter().any(|c| c == name) {
                missing.push(kind);
            }
        }
        missing
    }

    pub fn install_herdr_integration(&self, herdr_bin: &Path, kind: &str) -> Option<String> {
        let name = herdr_integration_name(kind);
        let (code, out) = run_quick_cmd(
            Duration::from_secs(20),
            Some(self),
            herdr_bin,
            &["integration", "install", name],
        );
        if code == 0 {
            return None;
        }
        let reason = out
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("command failed");
        Some(format!(
            "herdr could not: {reason}. Start {kind} once, then run huddle install again."
        ))
    }

    pub fn herdr_plugin_path(&self, herdr_bin: &Path) -> Option<String> {
        let (code, out) = run_quick_cmd(
            Duration::from_secs(15),
            Some(self),
            herdr_bin,
            &["plugin", "list", "--json"],
        );
        if code != 0 {
            return None;
        }
        let Value::Object(root) = json::from_str::<Value>(&out).ok()? else {
            return None;
        };
        let Value::Object(res) = root.get("result")? else {
            return None;
        };
        let Value::Array(plugins) = res.get("plugins")? else {
            return None;
        };
        for item in plugins.iter() {
            let Value::Object(p) = item else { continue };
            let id = match p.get("plugin_id") {
                Some(Value::String(s)) => s.as_str(),
                _ => "",
            };
            let enabled = match p.get("enabled") {
                Some(Value::Bool(b)) => *b,
                _ => true,
            };
            if id == "huddle" && enabled {
                let root_str = match p.get("plugin_root") {
                    Some(Value::String(s)) => s.clone(),
                    _ => String::new(),
                };
                return Some(root_str);
            }
        }
        None
    }

    pub fn herdr_plugin_linked(&self, herdr_bin: &Path) -> bool {
        let Some(root) = self.herdr_plugin_path(herdr_bin) else {
            return false;
        };
        root.is_empty() || same_place(Path::new(&root), &self.skill_home())
    }

    pub fn relink_herdr_plugin(&self, herdr_bin: &Path) -> Result<(), String> {
        if self.herdr_plugin_path(herdr_bin).is_some() {
            let _ = run_quick_cmd(
                Duration::from_secs(15),
                Some(self),
                herdr_bin,
                &["plugin", "unlink", "huddle"],
            );
        }
        let home = self.skill_home();
        let home_str = home.to_string_lossy();
        let (code, out) = run_quick_cmd(
            Duration::from_secs(15),
            Some(self),
            herdr_bin,
            &["plugin", "link", &home_str],
        );
        if code != 0 {
            return Err(format!("herdr plugin link: {out}"));
        }
        Ok(())
    }

    pub fn unlink_herdr_plugin(&self, herdr_bin: &Path) -> Option<String> {
        let (code, out) = run_quick_cmd(
            Duration::from_secs(15),
            Some(self),
            herdr_bin,
            &["plugin", "unlink", "huddle"],
        );
        if code == 0 {
            return None;
        }
        if out.contains("server_not_running") {
            return Some(
                "herdr is not running. Start herdr, then run: herdr plugin unlink huddle".into(),
            );
        }
        Some(format!("herdr could not: {out}"))
    }

    pub fn skill_copies(&self) -> Vec<SkillTarget> {
        let mut out = Vec::new();
        let claude = self.claude_skill_path();
        if self.cli_installed("claude") || claude.parent().is_some_and(|p| p.is_dir()) {
            out.push(SkillTarget {
                path: claude,
                is_link: true,
                cli: "Claude Code",
            });
        }
        let agy = self.agy_skill_path();
        if self.cli_installed("agy") || agy.parent().is_some_and(|p| p.is_dir()) {
            out.push(SkillTarget {
                path: agy,
                is_link: false,
                cli: "agy",
            });
        }
        out
    }

    pub fn claude_copy_owned_elsewhere(&self) -> bool {
        let p = self.claude_skill_path();
        p.is_dir() && !is_symlink(&p)
    }

    pub fn other_newer_copy(&self, source: &Path) -> Option<PathBuf> {
        let mut mine = version_of(source);
        if mine.is_empty() {
            mine = self.version.clone();
        }
        let mut candidates = vec![self.skill_home()];
        for sc in self.skill_copies() {
            candidates.push(sc.path);
        }
        for p in candidates {
            if p.is_dir() && !same_place(&p, source) && version_newer(&version_of(&p), &mine) {
                return Some(p);
            }
        }
        None
    }

    fn install_skill_home(&self) -> Result<(), String> {
        let src = self
            .skill_source
            .as_deref()
            .ok_or_else(|| "skill source not set".to_string())?;
        copy_tree(src, &self.skill_home())
    }
}

pub struct SkillTarget {
    pub path: PathBuf,
    pub is_link: bool,
    pub cli: &'static str,
}

pub enum StepAction {
    InstallSkillHome,
    LinkSkill(PathBuf),
    CopySkill(PathBuf),
    LinkLocalBin,
    #[cfg(windows)]
    SetUserPath { dir: PathBuf, add: bool },
    WriteDefaultAgentsJson,
    InstallHerdrIntegration {
        herdr_bin: PathBuf,
        kind: &'static str,
    },
    RelinkHerdrPlugin(PathBuf),
    CursorHooks { path: PathBuf, install: bool },
    CodexDaemonOff,
    StopCodexDaemon(PathBuf),
    AddRule {
        path: PathBuf,
        rule: &'static str,
    },
    InstallService,
    SetCodexMcp,
    SetClaudeDesktopMcp,
    UninstallService,
    StopDaemon {
        pid: u32,
        sock: PathBuf,
    },
    UnlinkHerdrPlugin(PathBuf),
    RemoveCodexMcp,
    RemoveClaudeDesktopMcp,
    RemoveFile(PathBuf),
    RemoveDir(PathBuf),
    RemoveRule {
        path: PathBuf,
        rule: &'static str,
    },
}

pub struct Step {
    pub description: String,
    pub action: StepAction,
}

#[derive(Default)]
pub struct PlanResult {
    pub steps: Vec<Step>,
    pub not_applicable: Vec<String>,
    pub notes: Vec<String>,
}

impl PlanResult {
    #[inline(never)]
    fn push(&mut self, description: String, action: StepAction) {
        self.steps.push(Step {
            description,
            action,
        });
    }
}

// --- Version & tree helpers ---

pub fn version_of(folder: &Path) -> String {
    if let Ok(raw) = fs::read_to_string(folder.join("herdr-plugin.toml")) {
        for line in raw.lines() {
            if let Some(rest) = line.strip_prefix("version") {
                if let Some(v) = parse_quoted_eq(rest) {
                    return v;
                }
            }
        }
    }
    if let Ok(raw) = fs::read_to_string(folder.join("lib").join("huddle").join("__init__.py")) {
        for line in raw.lines() {
            if let Some(idx) = line.find("__version__") {
                if let Some(v) = parse_quoted_eq(&line[idx + "__version__".len()..]) {
                    return v;
                }
            }
        }
    }
    String::new()
}

fn parse_quoted_eq(rest: &str) -> Option<String> {
    let after_eq = rest.trim_start().strip_prefix('=')?.trim_start();
    let inner = after_eq.strip_prefix('"')?;
    let end = inner.find('"')?;
    let v = &inner[..end];
    if v.is_empty() {
        None
    } else {
        Some(v.to_string())
    }
}

pub fn version_newer(a: &str, b: &str) -> bool {
    let pa = version_parts(a);
    let pb = version_parts(b);
    let n = pa.len().max(pb.len());
    for i in 0..n {
        let va = pa.get(i).copied().unwrap_or(0);
        let vb = pb.get(i).copied().unwrap_or(0);
        if va != vb {
            return va > vb;
        }
    }
    false
}

fn version_parts(v: &str) -> Vec<u64> {
    let mut out = Vec::new();
    let mut cur: Option<u64> = None;
    for b in v.bytes() {
        if b.is_ascii_digit() {
            let d = (b - b'0') as u64;
            cur = Some(cur.unwrap_or(0).saturating_mul(10).saturating_add(d));
        } else if let Some(n) = cur.take() {
            out.push(n);
        }
    }
    if let Some(n) = cur {
        out.push(n);
    }
    if out.is_empty() {
        out.push(0);
    }
    out
}

pub fn same_place(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ra), Ok(rb)) => ra == rb,
        _ => a == b,
    }
}

fn ignore_tree_entry(name: &str) -> bool {
    name == "__pycache__"
        || name == ".git"
        || name == ".DS_Store"
        || name.ends_with(".pyc")
}

pub fn same_tree(a: &Path, b: &Path) -> bool {
    match (collect_tree(a), collect_tree(b)) {
        (Ok(fa), Ok(fb)) => fa == fb,
        _ => false,
    }
}

fn collect_tree(root: &Path) -> Result<BTreeMap<String, Vec<u8>>, String> {
    if !root.is_dir() {
        return Err("not a dir".into());
    }
    let mut out = BTreeMap::new();
    walk_collect(root, root, &mut out)?;
    Ok(out)
}

fn walk_collect(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|e| e.to_string())?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if ignore_tree_entry(&name_str) {
            continue;
        }
        let path = entry.path();
        let ft = entry.file_type().map_err(|e| e.to_string())?;
        if ft.is_dir() {
            walk_collect(root, &path, out)?;
        } else if ft.is_file() {
            let rel = path.strip_prefix(root).map_err(|e| e.to_string())?;
            let key = rel.to_string_lossy().replace('\\', "/");
            let data = fs::read(&path).map_err(|e| e.to_string())?;
            out.insert(key, data);
        }
    }
    Ok(())
}

pub fn copy_tree(src: &Path, dst: &Path) -> Result<(), String> {
    let staging = PathBuf::from(format!("{}.installing", dst.display()));
    let replaced = PathBuf::from(format!("{}.replaced", dst.display()));
    let _ = fs::remove_dir_all(&staging);
    let _ = fs::remove_dir_all(&replaced);

    if let Err(e) = copy_dir_recursive(src, &staging) {
        let _ = fs::remove_dir_all(&staging);
        return Err(e);
    }
    if let Some(parent) = dst.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            let _ = fs::remove_dir_all(&staging);
            return Err(e.to_string());
        }
    }
    if let Ok(meta) = fs::symlink_metadata(dst) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            let _ = fs::remove_file(dst);
        } else if let Err(e) = fs::rename(dst, &replaced) {
            let _ = fs::remove_dir_all(&staging);
            return Err(e.to_string());
        }
    }
    if let Err(e) = fs::rename(&staging, dst) {
        if replaced.exists() {
            let _ = fs::rename(&replaced, dst);
        }
        let _ = fs::remove_dir_all(&staging);
        return Err(e.to_string());
    }
    let _ = fs::remove_dir_all(&replaced);
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    let entries = fs::read_dir(src).map_err(|e| e.to_string())?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if ignore_tree_entry(&name_str) {
            continue;
        }
        let src_p = entry.path();
        let dst_p = dst.join(&name);
        let ft = entry.file_type().map_err(|e| e.to_string())?;
        if ft.is_dir() {
            copy_dir_recursive(&src_p, &dst_p)?;
        } else if ft.is_file() {
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                let m = entry.metadata().map_err(|e| e.to_string())?.permissions().mode() & 0o777;
                if m == 0 { 0o644 } else { m }
            };
            #[cfg(not(unix))]
            let mode = 0o644;
            copy_file(&src_p, &dst_p, mode)?;
        }
    }
    Ok(())
}

pub fn create_symlink(target: &Path, at: &Path) -> Result<(), String> {
    if let Some(parent) = at.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    if fs::symlink_metadata(at).is_ok() {
        remove_link(at).map_err(|e| e.to_string())?;
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, at).map_err(|e| e.to_string())
    }
    #[cfg(windows)]
    {
        junction::create(target, at).map_err(|e| e.to_string())
    }
}

fn remove_link(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt;
        if junction::exists(path).unwrap_or(false) {
            return junction::delete(path);
        }
        if fs::symlink_metadata(path)?.file_type().is_symlink_dir() {
            return fs::remove_dir(path);
        }
    }
    fs::remove_file(path)
}

pub fn is_symlink(path: &Path) -> bool {
    #[cfg(windows)]
    if junction::exists(path).unwrap_or(false) {
        return true;
    }
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

pub fn copy_file(src: &Path, dst: &Path, mode: u32) -> Result<(), String> {
    let data = fs::read(src).map_err(|e| format!("read {}: {e}", src.display()))?;
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::write(dst, data).map_err(|e| format!("write {}: {e}", dst.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dst, fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    let _ = mode;
    Ok(())
}

// --- Shared backup + file edit helpers ---

fn backup_file(path: &Path) -> Result<(), String> {
    if !path.is_file() {
        return Ok(());
    }
    let data = fs::read(path).map_err(|e| e.to_string())?;
    let bak = PathBuf::from(format!("{}.bak-huddle", path.display()));
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&bak).map_err(|e| e.to_string())?;
    f.write_all(&data).map_err(|e| e.to_string())
}

fn edit_text_with_backup<F>(path: &Path, edit: F) -> Result<(), String>
where
    F: FnOnce(&str) -> Result<Option<String>, String>,
{
    let old = fs::read_to_string(path).unwrap_or_default();
    let Some(new_text) = edit(&old)? else {
        return Ok(());
    };
    backup_file(path)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::write(path, new_text).map_err(|e| e.to_string())
}

fn read_json_object(path: &Path) -> Object {
    let Ok(raw) = fs::read_to_string(path) else {
        return Object::new();
    };
    match json::from_str::<Value>(&raw) {
        Ok(Value::Object(o)) => o,
        _ => Object::new(),
    }
}

fn edit_json_object<F>(path: &Path, edit: F) -> Result<(), String>
where
    F: FnOnce(&mut Object) -> bool,
{
    let mut obj = read_json_object(path);
    if !edit(&mut obj) {
        return Ok(());
    }
    backup_file(path)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut text = util::pretty_json(&Value::Object(obj));
    text.push('\n');
    fs::write(path, text).map_err(|e| e.to_string())
}

// --- Permission rules & desktop MCP helpers ---

pub fn rule_present(path: &Path, rule: &str) -> bool {
    let obj = read_json_object(path);
    let Some(Value::Object(perms)) = obj.get("permissions") else {
        return false;
    };
    let Some(Value::Array(allow)) = perms.get("allow") else {
        return false;
    };
    allow
        .iter()
        .any(|v| matches!(v, Value::String(s) if s == rule))
}

pub fn add_rule(path: &Path, rule: &str) -> Result<(), String> {
    edit_json_object(path, |obj| {
        if !matches!(obj.get("permissions"), Some(Value::Object(_))) {
            obj.insert("permissions".into(), Value::Object(Object::new()));
        }
        let Some(Value::Object(perms)) = obj.get_mut("permissions") else {
            return false;
        };
        if !matches!(perms.get("allow"), Some(Value::Array(_))) {
            perms.insert("allow".into(), Value::Array(Array::new()));
        }
        let Some(Value::Array(allow)) = perms.get_mut("allow") else {
            return false;
        };
        if allow
            .iter()
            .any(|v| matches!(v, Value::String(s) if s == rule))
        {
            return false;
        }
        allow.push(Value::String(rule.to_string()));
        true
    })
}

pub fn remove_rule(path: &Path, rule: &str) -> Result<(), String> {
    if !rule_present(path, rule) {
        return Ok(());
    }
    edit_json_object(path, |obj| {
        let Some(Value::Object(perms)) = obj.get_mut("permissions") else {
            return false;
        };
        let Some(Value::Array(allow)) = perms.get_mut("allow") else {
            return false;
        };
        let mut kept = Array::new();
        for item in allow.iter() {
            if matches!(item, Value::String(s) if s == rule) {
                continue;
            }
            kept.push(item.clone());
        }
        *allow = kept;
        true
    })
}

pub fn codex_mcp_url(codex_config_path: &Path) -> String {
    let Ok(raw) = fs::read_to_string(codex_config_path) else {
        return String::new();
    };
    toml_edit::read_toml_string(&raw, "mcp_servers.huddle", "url")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

pub fn set_codex_mcp_url(codex_config_path: &Path, mcp_url: &str) -> Result<(), String> {
    let val = toml_edit::format_toml_string(mcp_url);
    edit_text_with_backup(codex_config_path, |old| {
        Ok(Some(toml_edit::set_toml_key(
            old,
            "mcp_servers.huddle",
            "url",
            &val,
        )))
    })
}

pub fn remove_codex_mcp_server(codex_config_path: &Path) -> Result<(), String> {
    if !codex_config_path.is_file() {
        return Ok(());
    }
    edit_text_with_backup(codex_config_path, |old| {
        let (updated, removed) = toml_edit::remove_toml_table(old, "mcp_servers.huddle");
        Ok(if removed { Some(updated) } else { None })
    })
}

pub fn claude_desktop_mcp_config(path: &Path) -> Option<(String, Vec<String>)> {
    let obj = read_json_object(path);
    let Value::Object(servers) = obj.get("mcpServers")? else {
        return None;
    };
    let Value::Object(entry) = servers.get("huddle")? else {
        return None;
    };
    let cmd = match entry.get("command") {
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    };
    let mut args = Vec::new();
    if let Some(Value::Array(arr)) = entry.get("args") {
        for item in arr.iter() {
            if let Value::String(s) = item {
                args.push(s.clone());
            }
        }
    }
    Some((cmd, args))
}

pub fn set_claude_desktop_mcp(path: &Path, binary_path: &Path) -> Result<(), String> {
    edit_json_object(path, |obj| {
        if !matches!(obj.get("mcpServers"), Some(Value::Object(_))) {
            obj.insert("mcpServers".into(), Value::Object(Object::new()));
        }
        let Some(Value::Object(servers)) = obj.get_mut("mcpServers") else {
            return false;
        };
        let mut entry = Object::new();
        crate::ipc::put_str(&mut entry, "command", &binary_path.to_string_lossy());
        crate::ipc::put_str_vec(&mut entry, "args", &["mcp".into()]);
        servers.insert("huddle".into(), Value::Object(entry));
        true
    })
}

pub fn remove_claude_desktop_mcp(path: &Path) -> Result<(), String> {
    if claude_desktop_mcp_config(path).is_none() {
        return Ok(());
    }
    edit_json_object(path, |obj| {
        let Some(Value::Object(servers)) = obj.get_mut("mcpServers") else {
            return false;
        };
        servers.remove("huddle").is_some()
    })
}

pub fn path_contains_dir(path_env: &str, dir: &Path) -> bool {
    env::split_paths(path_env).any(|p| {
        !p.as_os_str().is_empty() && (p == dir || (cfg!(windows) && same_place(&p, dir)))
    })
}

// --- Install planning & execution ---

pub fn plan_install(env: &Env) -> PlanResult {
    let mut res = PlanResult::default();
    let home = env.skill_home();
    let mut skill_will_update = false;

    // 1. Skill home copy (~/.agents/skills/huddle)
    if let Some(ref source) = env.skill_source {
        if !same_place(source, &home) && !same_tree(source, &home) {
            skill_will_update = true;
            res.push(
                format!(
                    "copy this skill folder ({}) to {}, the installed copy: Codex, Kimi and Grok read skills there",
                    source.display(),
                    home.display()
                ),
                StepAction::InstallSkillHome,
            );
        }
    }

    // 2. Per-CLI skill copies or links
    let (mut claude_found, mut agy_found) = (false, false);
    for sc in env.skill_copies() {
        if sc.cli == "Claude Code" {
            claude_found = true;
        }
        if sc.cli == "agy" {
            agy_found = true;
        }
        if same_place(&sc.path, &home)
            || env
                .skill_source
                .as_ref()
                .is_some_and(|s| same_place(&sc.path, s))
        {
            continue;
        }
        if sc.is_link {
            if env.claude_copy_owned_elsewhere() {
                res.not_applicable.push(format!(
                    "Claude Code skill ({}): owned by another skill installer, leaving untouched",
                    sc.path.display()
                ));
                continue;
            }
            if !(is_symlink(&sc.path) && same_place(&sc.path, &home)) {
                res.push(
                    format!(
                        "link {} -> {}, so {} reads the skill",
                        sc.path.display(),
                        home.display(),
                        sc.cli
                    ),
                    StepAction::LinkSkill(sc.path),
                );
            }
        } else {
            let up_to_date = match env.skill_source.as_ref() {
                Some(src) => same_tree(src, &sc.path),
                None => same_tree(&home, &sc.path),
            };
            if !up_to_date {
                res.push(
                    format!("copy the skill to {} for {}", sc.path.display(), sc.cli),
                    StepAction::CopySkill(sc.path),
                );
            }
        }
    }
    if !claude_found {
        res.not_applicable
            .push("Claude Code skill link & allow rule: claude is not installed".into());
    }
    if !agy_found {
        res.not_applicable
            .push("agy skill copy & allow rule: agy is not installed".into());
    }

    // 3. PATH binary link (~/.local/bin/huddle -> installed binary)
    let target_bin = env.target_binary();
    let link_path = env.local_bin_link();
    if env.os != "windows" && !(is_symlink(&link_path) && same_place(&link_path, &target_bin)) {
        res.push(
            format!(
                "link {} -> {}, so every agent can run huddle",
                link_path.display(),
                target_bin.display()
            ),
            StepAction::LinkLocalBin,
        );
    }

    #[cfg(windows)]
    if let Some(dir) = target_bin.parent() {
        if !env.isolate_apps && std::env::var("HUDDLE_MANAGE_PATH").as_deref() != Ok("0")
            && !windows_path::installed(dir).unwrap_or(false)
        {
            res.push(
                format!("add {} to the Windows user Path for new herdr sessions and terminals", dir.display()),
                StepAction::SetUserPath { dir: dir.to_owned(), add: true },
            );
        }
    }

    // 4. Default agents.json in config dir (unless user has legacy agents.toml without agents.json)
    let user_cfg = env.config_dir.join("agents.json");
    if let Some(notice) = config::legacy_toml_notice_in(&env.config_dir) {
        res.notes.push(notice);
    } else if !user_cfg.is_file() {
        if let Some(ref src) = env.skill_source {
            if src.join("agents.json").is_file() {
                res.push(
                    format!(
                        "write the default subagent profiles to {} (edit them there)",
                        user_cfg.display()
                    ),
                    StepAction::WriteDefaultAgentsJson,
                );
            }
        }
    }

    // 5. herdr integrations & plugin link
    if let Some(herdr_bin) = env.find_herdr() {
        for kind in env.missing_herdr_integrations(&herdr_bin) {
            let name = herdr_integration_name(kind);
            res.push(
                format!(
                    "install herdr's {name} integration (herdr integration install {name}): it tells herdr which conversation {kind} runs in each pane"
                ),
                StepAction::InstallHerdrIntegration {
                    herdr_bin: herdr_bin.clone(),
                    kind,
                },
            );
        }
        if !env.herdr_plugin_linked(&herdr_bin) {
            res.push(
                format!(
                    "link {} as a herdr plugin (herdr plugin link): herdr notifies huddle when agents start or close",
                    home.display()
                ),
                StepAction::RelinkHerdrPlugin(herdr_bin),
            );
        }
    } else {
        res.not_applicable
            .push("herdr integrations & plugin link: herdr is not installed".into());
    }

    // 6. Codex background server off
    if env.cli_installed("codex") {
        if env.codex_daemon_on() {
            res.push(
                format!(
                    "set features.daemon_auto_start = false in {} (a backup is written first): by default Codex runs sessions in a shared background server, whose commands cannot see the agent terminal",
                    env.codex_config_path().display()
                ),
                StepAction::CodexDaemonOff,
            );
        }
        if env.codex_daemon_running() {
            if let Some(codex_bin) = env.find_cli("codex") {
                res.push(
                    "stop Codex's running background server (codex app-server daemon stop): while it runs, new Codex windows attach to it even with daemon_auto_start off".into(),
                    StepAction::StopCodexDaemon(codex_bin),
                );
            }
        }
    } else {
        res.not_applicable
            .push("Codex background server setting: codex is not installed".into());
    }

    let cursor_hooks = env.home.join(".cursor/hooks.json");
    if env.os != "windows" && env.find_hc().is_some() && env.cli_installed("cursor")
        && cursor_hooks::update(&cursor_hooks, true, false).unwrap_or(true)
    {
        res.push(format!("register Cursor status hooks for herdr-app in {}", cursor_hooks.display()),
            StepAction::CursorHooks { path: cursor_hooks, install: true });
    }

    // 7. Permission allow rules
    if env.cli_installed("claude") && !rule_present(&env.claude_settings_path(), CLAUDE_RULE) {
        let p = env.claude_settings_path();
        res.push(
            format!(
                "allow {CLAUDE_RULE} in {} (a backup is written first), so Claude Code in auto mode may run huddle; Grok reads this rule too",
                p.display()
            ),
            StepAction::AddRule {
                path: p,
                rule: CLAUDE_RULE,
            },
        );
    }
    if env.cli_installed("agy") && !rule_present(&env.agy_settings_path(), AGY_RULE) {
        let p = env.agy_settings_path();
        res.push(
            format!(
                "allow {AGY_RULE} in {} (a backup is written first): huddle runs outside agy's command sandbox, which would otherwise ask every time",
                p.display()
            ),
            StepAction::AddRule {
                path: p,
                rule: AGY_RULE,
            },
        );
    }

    // 8. Daemon service (macOS LaunchAgent / Linux systemd user unit)
    let svc_st = service::check_service(env, &target_bin);
    let running_old_daemon = !env.skip_service_control()
        && client::probe_daemon_status(&env.runtime_dir)
            .is_ok_and(|st| st.version != env.version);
    let need_svc = !svc_st.file_matches
        || (!env.skip_service_control()
            && (!svc_st.loaded || skill_will_update || running_old_daemon));
    if need_svc {
        let desc = match env.os.as_str() {
            "darwin" if env.skip_service_control() => format!(
                "write LaunchAgent plist to {} (HUDDLE_SERVICE=none: write file without loading into launchd)",
                svc_st.file_path.display()
            ),
            "darwin" => format!(
                "install and start macOS LaunchAgent {} ({} daemon --service, RunAtLoad + KeepAlive)",
                svc_st.file_path.display(),
                target_bin.display()
            ),
            "linux" if env.skip_service_control() => format!(
                "write systemd user unit to {} (HUDDLE_SERVICE=none: write file without enabling)",
                svc_st.file_path.display()
            ),
            "linux" => format!(
                "install and start Linux systemd user unit {} ({} daemon --service)",
                svc_st.file_path.display(),
                target_bin.display()
            ),
            "windows" => format!("create the sign-in shortcut {}", svc_st.file_path.display()),
            _ => format!("install daemon service for {}", target_bin.display()),
        };
        res.push(desc, StepAction::InstallService);
    }

    #[cfg(windows)]
    service::plan_legacy_startup_removal(env, &mut res);

    // 9. Desktop app MCP entries
    if env.chatgpt_desktop_installed() {
        let (want_url, has_tok) = env.desired_mcp_url(true).unwrap_or_default();
        let cur_url = codex_mcp_url(&env.codex_config_path());
        if !has_tok || cur_url != want_url {
            res.push(
                format!(
                    "configure ChatGPT desktop MCP in {} ([mcp_servers.huddle] url = {want_url}; a backup is written first, other servers untouched)",
                    env.codex_config_path().display()
                ),
                StepAction::SetCodexMcp,
            );
        }
    } else {
        res.not_applicable.push(
            "ChatGPT desktop MCP ([mcp_servers.huddle] in ~/.codex/config.toml): ChatGPT desktop is not installed".into(),
        );
    }

    if env.claude_desktop_installed() {
        let cfg_path = env.claude_desktop_config_path();
        let target_str = target_bin.to_string_lossy();
        let matches = claude_desktop_mcp_config(&cfg_path)
            .is_some_and(|(cmd, args)| cmd == target_str && args.len() == 1 && args[0] == "mcp");
        if !matches {
            res.push(
                format!(
                    "configure Claude Desktop MCP in {} (mcpServers.huddle -> {} mcp; a backup is written first, other servers untouched)",
                    cfg_path.display(),
                    target_bin.display()
                ),
                StepAction::SetClaudeDesktopMcp,
            );
        }
    } else {
        res.not_applicable.push(format!(
            "Claude Desktop MCP ({}): Claude Desktop is not installed",
            env.claude_desktop_config_path().display()
        ));
    }

    res
}

pub fn run_install(
    env: &Env,
    yes: bool,
    is_tty: bool,
    stdin: &mut dyn BufRead,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let Some(ref src) = env.skill_source else {
        let _ = writeln!(
            stderr,
            "huddle install: cannot locate skill folder containing agents.json (set HUDDLE_SKILL_DIR or run from the huddle skill folder)."
        );
        return 1;
    };
    #[cfg(windows)]
    if !env.platform_binary_in(src).with_file_name("huddle-startup.exe").is_file() {
        let _ = writeln!(stderr, "huddle install: missing huddle-startup.exe. Extract the Windows release ZIP or build with --features windows-startup.");
        return 1;
    }
    if env.find_hc().is_none() && env.find_herdr().is_none() {
        let _ = writeln!(
            stderr,
            "huddle install: neither hc (herdr-app) nor herdr is installed. Install herdr-app or herdr first."
        );
        return 1;
    }
    if !config::KINDS.iter().any(|k| env.cli_installed(k)) {
        let _ = writeln!(
            stderr,
            "huddle install: none of claude, codex, kimi, grok, agy, cursor-agent or dsh is installed; install a coding agent first."
        );
        return 1;
    }
    if let Some(newer) = env.other_newer_copy(src) {
        let _ = writeln!(
            stderr,
            "huddle install: {} holds a newer huddle ({}) than this one ({}); run {} install instead.",
            newer.display(),
            version_of(&newer),
            env.version,
            env.launcher_in(&newer).display()
        );
        return 1;
    }

    let before = version_of(&env.skill_home());
    let plan = plan_install(env);

    if plan.steps.is_empty() {
        let _ = writeln!(stdout, "huddle {} is installed; nothing to do.", env.version);
        print_list(stdout, "Note:", &plan.notes);
        print_not_applicable(stdout, &plan.not_applicable);
        return 0;
    }

    let task = if !before.is_empty() && before != env.version {
        format!("update huddle {before} to {}", env.version)
    } else {
        format!("install huddle {}", env.version)
    };
    let _ = writeln!(stdout, "huddle install will {task}:");
    for (i, s) in plan.steps.iter().enumerate() {
        let _ = writeln!(stdout, "  {}. {}", i + 1, s.description);
    }
    print_list(stdout, "Note:", &plan.notes);
    print_not_applicable(stdout, &plan.not_applicable);

    if !confirm_prompt(yes, is_tty, stdin, stdout, stderr) {
        return 2;
    }
    let code = run_steps(env, plan.steps, stdout, stderr);
    if code != 0 {
        return code;
    }

    let on_path = env
        .local_bin_link()
        .parent()
        .is_some_and(|d| path_contains_dir(&env.path_env, d));
    if !before.is_empty() && on_path {
        if before != env.version {
            let _ = writeln!(
                stdout,
                "\nhuddle is updated to {}. Your profiles, charters, and MCP token are kept. Check with: huddle doctor",
                env.version
            );
        }
        return 0;
    }
    let _ = writeln!(stdout, "\nNext:");
    if !on_path {
        if env.os == "windows" {
            let _ = writeln!(stdout, "  - Reopen your terminal and herdr to pick up the user Path.");
        } else if let Some(dir) = env.local_bin_link().parent() {
            let _ = writeln!(
                stdout,
                "  - {} is not on your PATH. Add it in your shell profile, e.g.\n      echo 'export PATH=\"$HOME/.local/bin:$PATH\"' >> ~/.zshrc\n    then open a new terminal.",
                dir.display()
            );
        }
    }
    let _ = writeln!(
        stdout,
        "  - Open herdr-app (or herdr) and restart any already-running coding agents so they pick up the updated skill."
    );
    let _ = writeln!(stdout, "  - Check everything with: huddle doctor");
    0
}

// --- Uninstall planning & execution ---

pub fn plan_uninstall(env: &Env, purge: bool) -> PlanResult {
    let mut res = PlanResult::default();

    // 1. Daemon service
    if let Some(svc_file) = service::service_file_path(env) {
        if svc_file.is_file() {
            let desc = if env.skip_service_control() {
                format!(
                    "remove daemon service file {} (HUDDLE_SERVICE=none)",
                    svc_file.display()
                )
            } else {
                format!("unload and remove daemon service {}", svc_file.display())
            };
            res.push(desc, StepAction::UninstallService);
        }
    }

    #[cfg(windows)]
    service::plan_legacy_startup_removal(env, &mut res);

    // 2. Running daemon in RuntimeDir
    if let Ok(st) = client::probe_daemon_status(&env.runtime_dir) {
        if st.pid > 0 {
            res.push(
                format!("stop running huddle daemon (pid {})", st.pid),
                StepAction::StopDaemon {
                    pid: st.pid,
                    sock: env.runtime_dir.join("huddle.sock"),
                },
            );
        }
    }

    // 3. herdr plugin unlink
    if let Some(herdr_bin) = env.find_herdr() {
        if env.herdr_plugin_path(&herdr_bin).is_some() {
            res.push(
                "unlink the herdr plugin huddle".into(),
                StepAction::UnlinkHerdrPlugin(herdr_bin),
            );
        }
    }

    // 4. Desktop MCP entries
    if !codex_mcp_url(&env.codex_config_path()).is_empty() {
        res.push(
            format!(
                "remove [mcp_servers.huddle] from {} (leaving other servers and [features] untouched)",
                env.codex_config_path().display()
            ),
            StepAction::RemoveCodexMcp,
        );
    }
    if claude_desktop_mcp_config(&env.claude_desktop_config_path()).is_some() {
        res.push(
            format!(
                "remove mcpServers.huddle from {} (leaving other servers untouched)",
                env.claude_desktop_config_path().display()
            ),
            StepAction::RemoveClaudeDesktopMcp,
        );
    }

    // 5. PATH binary link
    let link_path = env.local_bin_link();
    if is_symlink(&link_path) {
        res.push(
            format!("remove {}", link_path.display()),
            StepAction::RemoveFile(link_path),
        );
    }

    #[cfg(windows)]
    if let Some(dir) = env.target_binary().parent() {
        if !env.isolate_apps && windows_path::owned(dir).unwrap_or(true) {
            res.push(
                format!("remove the huddle-installed entry {} from the Windows user Path", dir.display()),
                StepAction::SetUserPath { dir: dir.to_owned(), add: false },
            );
        }
    }

    // 6. Per-CLI skill links/copies
    let claude_skill = env.claude_skill_path();
    if is_symlink(&claude_skill) {
        res.push(
            format!("remove the link {}", claude_skill.display()),
            StepAction::RemoveFile(claude_skill),
        );
    }
    let agy_skill = env.agy_skill_path();
    if agy_skill.is_dir() && !is_symlink(&agy_skill) {
        res.push(
            format!("remove agy's copy {}", agy_skill.display()),
            StepAction::RemoveDir(agy_skill),
        );
    }

    let cursor_hooks = env.home.join(".cursor/hooks.json");
    if cursor_hooks::update(&cursor_hooks, false, false).unwrap_or(false) {
        res.push(format!("remove huddle's Cursor status hooks from {}", cursor_hooks.display()),
            StepAction::CursorHooks { path: cursor_hooks, install: false });
    }

    // 7. Permission allow rules
    if rule_present(&env.claude_settings_path(), CLAUDE_RULE) {
        let p = env.claude_settings_path();
        res.push(
            format!("remove {CLAUDE_RULE} from {}", p.display()),
            StepAction::RemoveRule {
                path: p,
                rule: CLAUDE_RULE,
            },
        );
    }
    if rule_present(&env.agy_settings_path(), AGY_RULE) {
        let p = env.agy_settings_path();
        res.push(
            format!("remove {AGY_RULE} from {}", p.display()),
            StepAction::RemoveRule {
                path: p,
                rule: AGY_RULE,
            },
        );
    }

    // 8. Runtime dir
    if env.runtime_dir.is_dir() {
        res.push(
            format!("remove huddle's runtime folder {}", env.runtime_dir.display()),
            StepAction::RemoveDir(env.runtime_dir.clone()),
        );
    }

    // 9. Config dir (--purge only)
    if purge && env.config_dir.is_dir() {
        res.push(
            format!(
                "remove your profiles, charters, and MCP token in {}",
                env.config_dir.display()
            ),
            StepAction::RemoveDir(env.config_dir.clone()),
        );
    }

    // 10. Skill home copy
    let home = env.skill_home();
    if home.is_dir() && !is_symlink(&home) {
        res.push(
            format!("remove the installed copy {}", home.display()),
            StepAction::RemoveDir(home),
        );
    }

    res
}

pub fn run_uninstall(
    env: &Env,
    yes: bool,
    purge: bool,
    is_tty: bool,
    stdin: &mut dyn BufRead,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let plan = plan_uninstall(env, purge);
    if plan.steps.is_empty() {
        let _ = writeln!(stdout, "huddle is not installed; nothing to do.");
        return 0;
    }

    let _ = writeln!(stdout, "huddle uninstall will:");
    for (i, s) in plan.steps.iter().enumerate() {
        let _ = writeln!(stdout, "  {}. {}", i + 1, s.description);
    }
    if !confirm_prompt(yes, is_tty, stdin, stdout, stderr) {
        return 2;
    }
    let code = run_steps(env, plan.steps, stdout, stderr);

    let _ = writeln!(stdout, "\nLeft in place:");
    if env.claude_copy_owned_elsewhere() {
        let _ = writeln!(
            stdout,
            "  - {}: your skill installer put it there; remove it the same way.",
            env.claude_skill_path().display()
        );
    }
    if !purge && env.config_dir.is_dir() {
        let _ = writeln!(
            stdout,
            "  - {} (your profiles, charters, and MCP token); --purge removes it.",
            env.config_dir.display()
        );
    }
    if env.find_herdr().is_some() {
        let _ = writeln!(
            stdout,
            "  - herdr's integrations for your CLIs (herdr integration uninstall <cli> removes one)."
        );
    }
    if env.cli_installed("codex") && !env.codex_daemon_on() {
        let _ = writeln!(
            stdout,
            "  - features.daemon_auto_start = false in {}; delete that line to restore Codex's default.",
            env.codex_config_path().display()
        );
    }
    code
}

// --- Action executor & helpers ---

fn execute_action(env: &Env, action: StepAction) -> Result<Option<String>, String> {
    match action {
        StepAction::InstallSkillHome => {
            #[cfg(windows)]
            if let Ok(st) = client::probe_daemon_status(&env.runtime_dir) {
                stop_daemon_pid(st.pid, &env.runtime_dir.join("huddle.sock"))?;
            }
            env.install_skill_home()?;
            Ok(None)
        }
        StepAction::LinkSkill(p) => {
            create_symlink(&env.skill_home(), &p)?;
            Ok(None)
        }
        StepAction::CopySkill(p) => {
            copy_tree(&env.skill_home(), &p)?;
            Ok(None)
        }
        #[cfg(windows)]
        StepAction::SetUserPath { dir, add } => {
            windows_path::apply(&dir, add)?;
            Ok(None)
        }
        StepAction::LinkLocalBin => {
            create_symlink(&env.target_binary(), &env.local_bin_link())?;
            Ok(None)
        }
        StepAction::WriteDefaultAgentsJson => {
            let src = env
                .skill_source
                .as_ref()
                .ok_or_else(|| "skill source not found".to_string())?
                .join("agents.json");
            fs::create_dir_all(&env.config_dir).map_err(|e| e.to_string())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&env.config_dir, fs::Permissions::from_mode(0o700));
            }
            copy_file(&src, &env.config_dir.join("agents.json"), 0o644)?;
            Ok(None)
        }
        StepAction::InstallHerdrIntegration { herdr_bin, kind } => {
            Ok(env.install_herdr_integration(&herdr_bin, kind))
        }
        StepAction::RelinkHerdrPlugin(herdr_bin) => {
            env.relink_herdr_plugin(&herdr_bin)?;
            Ok(None)
        }
        StepAction::CodexDaemonOff => {
            env.codex_daemon_off()?;
            Ok(None)
        }
        StepAction::StopCodexDaemon(codex_bin) => {
            let (code, out) = run_quick_cmd(
                Duration::from_secs(15),
                Some(env),
                &codex_bin,
                &["app-server", "daemon", "stop"],
            );
            if code != 0 {
                return Err(format!("codex daemon stop: {out}"));
            }
            Ok(None)
        }
        StepAction::CursorHooks { path, install } => {
            cursor_hooks::update(&path, install, true)?;
            Ok(None)
        }
        StepAction::AddRule { path, rule } => {
            add_rule(&path, rule)?;
            Ok(None)
        }
        StepAction::InstallService => service::install_service(env, &env.target_binary()),
        StepAction::SetCodexMcp => {
            let (url, _) = env.desired_mcp_url(false)?;
            set_codex_mcp_url(&env.codex_config_path(), &url)?;
            Ok(None)
        }
        StepAction::SetClaudeDesktopMcp => {
            set_claude_desktop_mcp(&env.claude_desktop_config_path(), &env.target_binary())?;
            Ok(None)
        }
        StepAction::UninstallService => service::uninstall_service(env),
        StepAction::StopDaemon { pid, sock } => {
            stop_daemon_pid(pid, &sock)?;
            Ok(None)
        }
        StepAction::UnlinkHerdrPlugin(herdr_bin) => Ok(env.unlink_herdr_plugin(&herdr_bin)),
        StepAction::RemoveCodexMcp => {
            remove_codex_mcp_server(&env.codex_config_path())?;
            Ok(None)
        }
        StepAction::RemoveClaudeDesktopMcp => {
            remove_claude_desktop_mcp(&env.claude_desktop_config_path())?;
            Ok(None)
        }
        StepAction::RemoveFile(p) => {
            remove_link(&p).map_err(|e| e.to_string())?;
            Ok(None)
        }
        StepAction::RemoveDir(p) => {
            #[cfg(windows)]
            if let (Ok(exe), Ok(dir)) = (env::current_exe().and_then(fs::canonicalize), fs::canonicalize(&p)) {
                if exe.starts_with(&dir) {
                    self_replace::self_delete_outside_path(&dir).map_err(|e| e.to_string())?;
                }
            }
            fs::remove_dir_all(&p).map_err(|e| e.to_string())?;
            Ok(None)
        }
        StepAction::RemoveRule { path, rule } => {
            remove_rule(&path, rule)?;
            Ok(None)
        }
    }
}

pub fn stop_daemon_pid(pid: u32, sock_path: &Path) -> Result<(), String> {
    if pid == 0 {
        return Ok(());
    }
    #[cfg(unix)]
    {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        unsafe {
            kill(pid as i32, 15); // SIGTERM
        }
    }
    #[cfg(windows)]
    client::shutdown_daemon(sock_path, pid)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !sock_path.exists() && !util::pid_exists(pid) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    #[cfg(windows)]
    return Err(format!("daemon {pid} did not stop"));
    #[cfg(unix)]
    Ok(())
}

fn spawn_pipe_drain(
    pipe: Option<Box<dyn Read + Send>>,
    dst: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
) -> thread::JoinHandle<()> {
    util::spawn_thread(Box::new(move || {
        if let Some(mut r) = pipe {
            let mut buf = Vec::new();
            let _ = r.read_to_end(&mut buf);
            *dst.lock().unwrap() = buf;
        }
    }))
}

pub fn run_quick_cmd(
    timeout: Duration,
    env_override: Option<&Env>,
    bin: &Path,
    args: &[&str],
) -> (i32, String) {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(env::temp_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(e) = env_override {
        cmd.env("HOME", &e.home);
        if !e.xdg_config_home.is_empty() {
            cmd.env("XDG_CONFIG_HOME", &e.xdg_config_home);
        } else {
            cmd.env("XDG_CONFIG_HOME", e.home.join(".config"));
        }
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (127, e.to_string()),
    };

    let out_buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let err_buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let t_out = spawn_pipe_drain(child.stdout.take().map(|r| Box::new(r) as Box<dyn Read + Send>), std::sync::Arc::clone(&out_buf));
    let t_err = spawn_pipe_drain(child.stderr.take().map(|r| Box::new(r) as Box<dyn Read + Send>), std::sync::Arc::clone(&err_buf));

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    let _ = t_out.join();
    let _ = t_err.join();
    let out_bytes = out_buf.lock().unwrap().clone();
    let err_bytes = err_buf.lock().unwrap().clone();
    let mut combined = String::from_utf8_lossy(&out_bytes).into_owned();
    if !err_bytes.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&String::from_utf8_lossy(&err_bytes));
    }
    let text = combined.trim().to_string();
    match status {
        Some(st) => (st.code().unwrap_or(1), text),
        None => (124, if text.is_empty() { "timed out".into() } else { text }),
    }
}

pub fn first_line(s: &str) -> String {
    s.trim().lines().next().unwrap_or("").trim().to_string()
}

pub fn non_empty<'a>(a: &'a str, b: &'a str) -> &'a str {
    if a.trim().is_empty() {
        b
    } else {
        a
    }
}

fn print_not_applicable(w: &mut dyn Write, items: &[String]) {
    print_list(w, "Skipped (not applicable):", items);
}

fn print_list(w: &mut dyn Write, title: &str, items: &[String]) {
    if items.is_empty() {
        return;
    }
    let _ = writeln!(w, "\n{title}");
    for s in items {
        let _ = writeln!(w, "  - {s}");
    }
}

fn confirm_prompt(
    yes: bool,
    is_tty: bool,
    stdin: &mut dyn BufRead,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> bool {
    if yes {
        return true;
    }
    if !is_tty {
        let _ = writeln!(stderr, "\nRe-run with --yes to apply.");
        return false;
    }
    let _ = write!(stdout, "\nProceed? [y/N] ");
    let _ = stdout.flush();
    let mut line = String::new();
    let _ = stdin.read_line(&mut line);
    let ans = line.trim().to_ascii_lowercase();
    if ans != "y" && ans != "yes" {
        let _ = writeln!(stdout, "Nothing changed.");
        return false;
    }
    true
}

fn run_steps(env: &Env, steps: Vec<Step>, stdout: &mut dyn Write, stderr: &mut dyn Write) -> i32 {
    for s in steps {
        match execute_action(env, s.action) {
            Err(e) => {
                let _ = writeln!(stderr, "failed: {}\n  {e}", s.description);
                return 1;
            }
            Ok(Some(note)) => {
                let _ = writeln!(stdout, "skipped: {}\n  {note}", s.description);
            }
            Ok(None) => {
                let _ = writeln!(stdout, "done: {}", s.description);
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = env::temp_dir().join(format!("huddle-setup-{tag}-{}", util::random_hex(4)));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn make_fake_skill(os: &str, arch: &str, ver: &str) -> PathBuf {
        let src = temp_dir("skill");
        fs::write(
            src.join("herdr-plugin.toml"),
            format!("id = \"huddle\"\nversion = \"{ver}\"\n"),
        )
        .unwrap();
        fs::write(
            src.join("agents.json"),
            r#"{"limits":{"max_children":4,"max_subagents":10},"profiles":[{"name":"claude","kind":"claude","args":[],"use":"test"}]}"#,
        )
        .unwrap();
        fs::write(src.join("SKILL.md"), "# huddle\n").unwrap();
        let bin_dir = src.join("bin").join(format!("{os}-{arch}"));
        fs::create_dir_all(&bin_dir).unwrap();
        if os == "windows" {
            fs::write(bin_dir.join("huddle-startup.exe"), b"fake-gui-launcher").unwrap();
        }
        let exe = if os == "windows" { "huddle.exe" } else { "huddle" };
        fs::write(bin_dir.join(exe), format!("fake-binary-{ver}")).unwrap();
        fs::write(src.join("bin").join("huddle"), "#!/bin/sh\n").unwrap();
        fs::write(src.join("bin").join("huddle.cmd"), "@echo off\r\n").unwrap();
        src
    }

    #[test]
    fn install_update_doctor_uninstall() {
        #[cfg(unix)]
        let platforms = &[("darwin", "arm64"), ("linux", "amd64")][..];
        #[cfg(windows)]
        let platforms = &[("windows", "amd64")][..];
        for &(os, arch) in platforms {
            let root = temp_dir(os);
            let home = root.join("home");
            fs::create_dir_all(&home).unwrap();
            let src = make_fake_skill(os, arch, "2.1.0");

            let mut env = Env {
                home: home.clone(),
                os: os.into(),
                arch: arch.into(),
                xdg_config_home: home.join(".config").to_string_lossy().into_owned(),
                config_dir: home.join(".config").join("huddle"),
                runtime_dir: home.join("run"),
                mcp_port: 47699,
                path_env: home.join(".local").join("bin").to_string_lossy().into_owned(),
                service_mode: "none".into(),
                skill_source: Some(src.clone()),
                version: "2.1.0".into(),
                isolate_apps: true,
                test_clis: Some(vec!["claude", "codex", "agy"]),
                test_hc: Some(Some(PathBuf::from("/fake/bin/hc"))),
                test_herdr: Some(None),
            };

            // Create fake desktop app markers and unrelated entries.
            if os == "windows" {
                fs::create_dir_all(home.join("AppData/Local/Packages/OpenAI.ChatGPT-Desktop_2p2nqsd0c76g0")).unwrap();
            } else if os == "darwin" {
                fs::create_dir_all(home.join("Applications").join("ChatGPT.app")).unwrap();
            } else {
                let apps = home.join(".local").join("share").join("applications");
                fs::create_dir_all(&apps).unwrap();
                fs::write(apps.join("chatgpt.desktop"), "[Desktop Entry]\n").unwrap();
            }
            fs::create_dir_all(env.claude_desktop_config_path().parent().unwrap()).unwrap();
            fs::create_dir_all(env.codex_config_path().parent().unwrap()).unwrap();
            fs::write(
                env.codex_config_path(),
                "[mcp_servers.keepme]\nurl = \"http://localhost:1234\"\n",
            )
            .unwrap();
            fs::write(
                env.claude_desktop_config_path(),
                "{\"mcpServers\":{\"keepme\":{\"command\":\"echo\"}}}\n",
            )
            .unwrap();

            // 1. Plan without --yes exits 2 and writes nothing.
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = run_install(&env, false, false, &mut Cursor::new(""), &mut out, &mut err);
            assert_eq!(code, 2);
            assert!(!env.skill_home().exists());
            assert!(String::from_utf8_lossy(&out).contains("Skipped (not applicable):"));

            // 2. Apply with --yes.
            out.clear();
            err.clear();
            let code = run_install(&env, true, false, &mut Cursor::new(""), &mut out, &mut err);
            assert_eq!(code, 0, "err: {}", String::from_utf8_lossy(&err));

            assert!(env.target_binary().is_file());
            assert!(env.config_dir.join("agents.json").is_file());
            assert!(rule_present(&env.claude_settings_path(), CLAUDE_RULE));
            assert!(rule_present(&env.agy_settings_path(), AGY_RULE));
            assert!(!env.codex_daemon_on());
            let (want_url, has_tok) = env.desired_mcp_url(true).unwrap();
            assert!(has_tok && codex_mcp_url(&env.codex_config_path()) == want_url);
            let (cmd, args) = claude_desktop_mcp_config(&env.claude_desktop_config_path()).unwrap();
            assert_eq!(cmd, env.target_binary().to_string_lossy());
            assert_eq!(args, vec!["mcp"]);

            // 3. Idempotent re-run reports nothing to do.
            out.clear();
            let code = run_install(&env, true, false, &mut Cursor::new(""), &mut out, &mut err);
            assert_eq!(code, 0);
            assert!(String::from_utf8_lossy(&out).contains("nothing to do"));

            // 4. Uninstall without --purge preserves config_dir and keepme servers.
            out.clear();
            let code =
                run_uninstall(&env, true, false, false, &mut Cursor::new(""), &mut out, &mut err);
            assert_eq!(code, 0);
            assert!(!env.skill_home().exists());
            assert!(!env.agy_skill_path().exists());
            assert!(!is_symlink(&env.local_bin_link()));
            assert!(!rule_present(&env.claude_settings_path(), CLAUDE_RULE));
            assert!(codex_mcp_url(&env.codex_config_path()).is_empty());
            let codex_after = fs::read_to_string(env.codex_config_path()).unwrap();
            assert_eq!(
                toml_edit::read_toml_string(&codex_after, "mcp_servers.keepme", "url").as_deref(),
                Some("http://localhost:1234")
            );
            assert!(env.config_dir.is_dir());

            // 5. Upgrade over fake Go 2.0.0 with legacy agents.toml (no agents.json).
            let old = make_fake_skill(os, arch, "2.0.0");
            copy_tree(&old, &env.skill_home()).unwrap();
            let _ = fs::remove_file(env.config_dir.join("agents.json"));
            fs::write(env.config_dir.join("agents.toml"), "[profile.old]\nkind = \"claude\"\n")
                .unwrap();

            let new_src = make_fake_skill(os, arch, "2.1.0");
            env.skill_source = Some(new_src.clone());

            out.clear();
            let code = run_install(&env, true, false, &mut Cursor::new(""), &mut out, &mut err);
            assert_eq!(code, 0);
            let up_text = String::from_utf8_lossy(&out);
            assert!(up_text.contains("update huddle 2.0.0 to 2.1.0"));
            assert_eq!(fs::read(env.target_binary()).unwrap(), b"fake-binary-2.1.0");
            // Legacy agents.toml kept and agents.json NOT silently created over it.
            assert!(!env.config_dir.join("agents.json").exists());

            // Doctor prints legacy TOML warning.
            let mut doc_out = Vec::new();
            let _ = doctor::run_doctor(&env, &mut doc_out);
            let doc_text = String::from_utf8_lossy(&doc_out);
            assert!(
                doc_text.contains("agents.toml is from an earlier huddle and is no longer read"),
                "doctor output:\n{doc_text}"
            );

            // 6. Uninstall --purge removes config_dir.
            out.clear();
            let code =
                run_uninstall(&env, true, true, false, &mut Cursor::new(""), &mut out, &mut err);
            assert_eq!(code, 0);
            assert!(!env.config_dir.exists());

            let _ = fs::remove_dir_all(&root);
            let _ = fs::remove_dir_all(&src);
            let _ = fs::remove_dir_all(&old);
            let _ = fs::remove_dir_all(&new_src);
        }
    }

    #[test]
    fn version_of_and_newer_guard() {
        let dir = temp_dir("ver");
        let v1 = dir.join("v1");
        let v2 = dir.join("v2");
        let v3 = dir.join("v3");
        fs::create_dir_all(v1.join("lib").join("huddle")).unwrap();
        fs::write(v1.join("lib").join("huddle").join("__init__.py"), "__version__ = \"1.1.2\"\n").unwrap();
        fs::create_dir_all(&v2).unwrap();
        fs::write(v2.join("herdr-plugin.toml"), "version = \"2.0.0\"\n").unwrap();
        fs::create_dir_all(&v3).unwrap();
        fs::write(v3.join("herdr-plugin.toml"), "version = \"2.1.0\"\n").unwrap();

        assert_eq!(version_of(&v1), "1.1.2");
        assert_eq!(version_of(&v2), "2.0.0");
        assert!(version_newer("2.0.0", "1.1.2"));
        assert!(version_newer("2.1.0", "2.0.0"));
        assert!(!version_newer("2.0.0", "2.0.0"));

        let _ = fs::remove_dir_all(&dir);
    }
}
