//! Ask (FR-34): hand a typed question (or Scripts chat prompt) to an installed
//! assistant CLI (`claude`, `codex`, `grok`, custom) or on-device Apple
//! Intelligence (`FoundationModels`) and show what it prints.
//!
//! External CLIs receive the prompt as one argument, never through a shell,
//! inside an empty scratch directory with no terminal attached. Apple
//! Intelligence receives JSON over stdin so prompts never appear in `ps`.
//! Nothing printed is ever executed automatically.

use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::apple_ai;
use crate::config;

pub const ASK_INSTRUCTIONS: &str = "Answer the question below briefly, as plain text with no Markdown formatting, \
in at most twelve short lines. If the answer is a shell command, put the command alone on the first line \
and explain it in one or two lines after. Do not run tools or modify anything; just answer.";

const CLI_INSTRUCTION_PREFIX: &str = "Answer the question below briefly, as plain text with no Markdown formatting, \
in at most twelve short lines. If the answer is a shell command, put the command alone on the first line \
and explain it in one or two lines after. Do not run tools or modify anything; just answer.\n\nQuestion: ";

pub const DEADLINE: Duration = Duration::from_secs(90);

/// Built-in default provider priority when `[ask].priority` is unset:
/// installed CLIs lead (`claude` -> `codex` -> `grok` -> custom `[ask.tools]`),
/// and Apple Intelligence serves as the automatic on-device fallback when no
/// CLI is installed.
pub const BUILTIN_CLI_ORDER: &[&str] = &["claude", "codex", "grok"];

// ---------------------------------------------------------------- errors & request handle

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    ContextOverflow,
    Guardrail,
    ModelNotReady,
    UnsupportedLanguage,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AskError {
    pub kind: ErrorKind,
    pub message: String,
}

impl AskError {
    pub fn other(msg: impl Into<String>) -> Self {
        Self { kind: ErrorKind::Other, message: msg.into() }
    }
}

impl fmt::Display for AskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

pub struct Request {
    child: Arc<Mutex<Option<Child>>>,
    result: Receiver<Result<String, AskError>>,
    pub started: Instant,
}

impl Request {
    pub(crate) fn from_parts(child: Arc<Mutex<Option<Child>>>, result: Receiver<Result<String, AskError>>) -> Self {
        Self { child, result, started: Instant::now() }
    }

    /// The answer, if the tool has finished.
    pub fn poll(&self) -> Option<Result<String, AskError>> {
        self.result.try_recv().ok()
    }

    pub fn cancel(&self) {
        if let Some(mut child) = self.child.lock().ok().and_then(|mut c| c.take()) {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        self.cancel();
    }
}

// ---------------------------------------------------------------- dynamic agent model catalog

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffortOption {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredModel {
    pub id: String,
    pub label: String,
    pub efforts: Vec<EffortOption>,
}

static MODEL_CACHE: Mutex<Option<std::collections::HashMap<String, Vec<DiscoveredModel>>>> = Mutex::new(None);

/// Refresh cached model lists from installed agents' own local catalogs / CLIs.
/// Fast (~1–5 ms reading local JSON caches) and called when Settings or the
/// picker opens.
pub fn refresh_model_catalogs() {
    let mut map = std::collections::HashMap::new();
    for provider in ["claude", "codex", "grok", "apple"] {
        map.insert(provider.to_string(), discover_models_fresh(provider));
    }
    if let Ok(mut guard) = MODEL_CACHE.lock() {
        *guard = Some(map);
    }
}

/// Return the models discovered from the agent itself (cached; refreshes once
/// on first access).
pub fn models_for(provider: &str) -> Vec<DiscoveredModel> {
    let low = provider.trim().to_lowercase();
    if let Ok(guard) = MODEL_CACHE.lock() {
        if let Some(map) = guard.as_ref() {
            if let Some(list) = map.get(&low) {
                return list.clone();
            }
        }
    }
    let fresh = discover_models_fresh(&low);
    if let Ok(mut guard) = MODEL_CACHE.lock() {
        guard
            .get_or_insert_with(std::collections::HashMap::new)
            .insert(low, fresh.clone());
    }
    fresh
}

fn discover_models_fresh(provider: &str) -> Vec<DiscoveredModel> {
    match provider {
        "apple" => vec![DiscoveredModel {
            id: String::new(),
            label: "On-device (System)".to_string(),
            efforts: Vec::new(),
        }],
        "claude" => discover_claude_models(),
        "codex" => discover_codex_models(),
        "grok" => discover_grok_models(),
        _ => vec![DiscoveredModel {
            id: String::new(),
            label: "Default".to_string(),
            efforts: Vec::new(),
        }],
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

fn default_entry_with_efforts(models: &[DiscoveredModel]) -> DiscoveredModel {
    let efforts = models
        .iter()
        .find(|m| !m.efforts.is_empty())
        .map(|m| m.efforts.clone())
        .unwrap_or_default();
    DiscoveredModel {
        id: String::new(),
        label: "Default".to_string(),
        efforts,
    }
}

fn pretty_effort_label(id: &str) -> String {
    match id.trim().to_lowercase().as_str() {
        "" => "Default".to_string(),
        "low" => "Low".to_string(),
        "medium" => "Medium".to_string(),
        "high" => "High".to_string(),
        "xhigh" | "extra" => "Extra".to_string(),
        "max" => "Max".to_string(),
        "ultra" => "Ultra".to_string(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => "Default".to_string(),
            }
        }
    }
}

fn effort_rank(id: &str) -> usize {
    match id.trim().to_lowercase().as_str() {
        "low" => 0,
        "medium" => 1,
        "high" => 2,
        "xhigh" | "extra" => 3,
        "max" => 4,
        "ultra" => 5,
        _ => 10,
    }
}

fn discover_claude_models() -> Vec<DiscoveredModel> {
    let Some(home) = home_dir() else {
        return vec![DiscoveredModel { id: String::new(), label: "Default".into(), efforts: Vec::new() }];
    };
    let mut models = Vec::new();

    // 1. Read Claude Code's own cached model catalog (~/.claude/cache/model-catalog/*-cc.json).
    let dir = home.join(".claude/cache/model-catalog");
    if let Ok(entries) = std::fs::read_dir(&dir) {
        let mut files: Vec<(bool, std::time::SystemTime, PathBuf)> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .map(|p| {
                let is_cc = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with("-cc.json"));
                let mtime = std::fs::metadata(&p)
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                (is_cc, mtime, p)
            })
            .collect();
        files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        if let Some((_, _, path)) = files.first() {
            if let Ok(text) = std::fs::read_to_string(path) {
                models = parse_claude_catalog_json(&text);
            }
        }
    }

    // 2. Merge any extra models from ~/.claude.json (`additionalModelOptionsCache`).
    if let Ok(text) = std::fs::read_to_string(home.join(".claude.json")) {
        for extra in parse_claude_additional_json(&text) {
            if !models.iter().any(|m| m.id.eq_ignore_ascii_case(&extra.id)) {
                models.push(extra);
            }
        }
    }

    let mut out = vec![default_entry_with_efforts(&models)];
    out.extend(models);
    out
}

fn parse_claude_catalog_json(text: &str) -> Vec<DiscoveredModel> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(text) else {
        return Vec::new();
    };
    let Some(arr) = val
        .pointer("/catalog/config/models")
        .and_then(|v| v.as_array())
    else {
        return Vec::new();
    };
    let mut main_models = Vec::new();
    let mut other_models = Vec::new();
    for item in arr {
        let Some(id) = item.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
            continue;
        };
        let label = item
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(id)
            .to_string();
        let mut efforts: Vec<EffortOption> = item
            .pointer("/thinking/effort_options")
            .and_then(|v| v.as_array())
            .map(|opts| {
                opts.iter()
                    .filter_map(|o| {
                        let oid = o.get("id").and_then(|v| v.as_str())?.trim();
                        if oid.is_empty() {
                            return None;
                        }
                        let name = o
                            .get("name")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .unwrap_or_else(|| pretty_effort_label(oid));
                        Some(EffortOption { id: oid.to_string(), label: name })
                    })
                    .collect()
            })
            .unwrap_or_default();
        if efforts.is_empty() {
            if let Some(levels) = item.pointer("/runtime/effort_levels").and_then(|v| v.as_array()) {
                efforts = levels
                    .iter()
                    .filter_map(|v| v.as_str())
                    .map(|oid| EffortOption { id: oid.to_string(), label: pretty_effort_label(oid) })
                    .collect();
            }
        }
        let m = DiscoveredModel { id: id.to_string(), label, efforts };
        let section = item.get("section").and_then(|v| v.as_str()).unwrap_or("");
        if section == "main" {
            main_models.push(m);
        } else {
            other_models.push(m);
        }
    }
    main_models.extend(other_models);
    main_models
}

fn parse_claude_additional_json(text: &str) -> Vec<DiscoveredModel> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(text) else {
        return Vec::new();
    };
    let Some(arr) = val.get("additionalModelOptionsCache").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let id = item.get("value").and_then(|v| v.as_str())?.trim();
            if id.is_empty() {
                return None;
            }
            let label = item
                .get("label")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(id)
                .to_string();
            Some(DiscoveredModel { id: id.to_string(), label, efforts: Vec::new() })
        })
        .collect()
}

fn discover_codex_models() -> Vec<DiscoveredModel> {
    let models = home_dir()
        .and_then(|h| std::fs::read_to_string(h.join(".codex/models_cache.json")).ok())
        .map(|text| parse_codex_cache_json(&text))
        .unwrap_or_default();
    let mut out = vec![default_entry_with_efforts(&models)];
    out.extend(models);
    out
}

fn parse_codex_cache_json(text: &str) -> Vec<DiscoveredModel> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(text) else {
        return Vec::new();
    };
    let Some(arr) = val.get("models").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let vis = item.get("visibility").and_then(|v| v.as_str()).unwrap_or("list");
            if vis == "hide" {
                return None;
            }
            let slug = item.get("slug").and_then(|v| v.as_str())?.trim();
            if slug.is_empty() {
                return None;
            }
            let label = item
                .get("display_name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(slug)
                .to_string();
            let efforts = item
                .get("supported_reasoning_levels")
                .and_then(|v| v.as_array())
                .map(|levels| {
                    levels
                        .iter()
                        .filter_map(|lvl| lvl.get("effort").and_then(|v| v.as_str()))
                        .map(|eid| EffortOption { id: eid.to_string(), label: pretty_effort_label(eid) })
                        .collect()
                })
                .unwrap_or_default();
            Some(DiscoveredModel { id: slug.to_string(), label, efforts })
        })
        .collect()
}

static GROK_FETCHING: AtomicBool = AtomicBool::new(false);

fn discover_grok_models() -> Vec<DiscoveredModel> {
    let models = home_dir()
        .and_then(|h| std::fs::read_to_string(h.join(".grok/models_cache.json")).ok())
        .map(|text| parse_grok_cache_json(&text))
        .unwrap_or_default();

    // If ~/.grok/models_cache.json doesn't exist yet and grok is installed,
    // populate MODEL_CACHE off the main thread with a bounded timeout so the UI
    // never blocks on a subprocess.
    if models.is_empty()
        && command_installed(&["grok".to_string()])
        && !GROK_FETCHING.swap(true, Ordering::AcqRel)
    {
        std::thread::spawn(|| {
            let mut fetched = Vec::new();
            if let Ok(mut child) = Command::new("grok")
                .arg("models")
                .env("PATH", augmented_path())
                .env("NO_COLOR", "1")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            {
                let started = Instant::now();
                let mut finished = false;
                loop {
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            finished = status.success();
                            break;
                        }
                        Ok(None) if started.elapsed() > Duration::from_secs(4) => {
                            let _ = child.kill();
                            let _ = child.wait();
                            break;
                        }
                        Ok(None) => std::thread::sleep(Duration::from_millis(25)),
                        Err(_) => break,
                    }
                }
                if finished {
                    if let Some(mut stdout) = child.stdout.take() {
                        let mut out = String::new();
                        if stdout.read_to_string(&mut out).is_ok() {
                            fetched = parse_grok_cli_output(&out);
                        }
                    }
                }
            }
            if !fetched.is_empty() {
                let mut full = vec![default_entry_with_efforts(&fetched)];
                full.extend(fetched);
                if let Ok(mut guard) = MODEL_CACHE.lock() {
                    guard
                        .get_or_insert_with(std::collections::HashMap::new)
                        .insert("grok".to_string(), full);
                }
            }
            GROK_FETCHING.store(false, Ordering::Release);
        });
    }

    let mut out = vec![default_entry_with_efforts(&models)];
    out.extend(models);
    out
}

fn parse_grok_cache_json(text: &str) -> Vec<DiscoveredModel> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(text) else {
        return Vec::new();
    };
    let Some(obj) = val.get("models").and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    let mut models: Vec<DiscoveredModel> = obj
        .iter()
        .filter_map(|(key, entry)| {
            let info = entry.get("info")?;
            if info.get("hidden").and_then(|v| v.as_bool()).unwrap_or(false) {
                return None;
            }
            let id = info.get("id").and_then(|v| v.as_str()).unwrap_or(key).trim();
            if id.is_empty() {
                return None;
            }
            let label = info
                .get("name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(id)
                .to_string();
            let mut efforts: Vec<EffortOption> = info
                .get("reasoning_efforts")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|e| {
                            let eid = e
                                .get("value")
                                .or_else(|| e.get("id"))
                                .and_then(|v| v.as_str())?
                                .trim();
                            if eid.is_empty() {
                                return None;
                            }
                            let elabel = e
                                .get("label")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                                .unwrap_or_else(|| pretty_effort_label(eid));
                            Some(EffortOption { id: eid.to_string(), label: elabel })
                        })
                        .collect()
                })
                .unwrap_or_default();
            efforts.sort_by_key(|e| effort_rank(&e.id));
            Some(DiscoveredModel { id: id.to_string(), label, efforts })
        })
        .collect();
    // Newest Grok versions first, main variant before `-fast`.
    models.sort_by(|a, b| {
        let base_a = a.id.split('-').take(2).collect::<Vec<_>>().join("-");
        let base_b = b.id.split('-').take(2).collect::<Vec<_>>().join("-");
        base_b.cmp(&base_a).then_with(|| a.id.len().cmp(&b.id.len())).then_with(|| a.id.cmp(&b.id))
    });
    models
}

fn parse_grok_cli_output(stdout: &str) -> Vec<DiscoveredModel> {
    let mut models = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        let rest = trimmed
            .strip_prefix("* ")
            .or_else(|| trimmed.strip_prefix("- "));
        let Some(rest) = rest else { continue };
        let id = rest.split_whitespace().next().unwrap_or("").trim();
        if !id.is_empty() && !models.iter().any(|m: &DiscoveredModel| m.id == id) {
            models.push(DiscoveredModel {
                id: id.to_string(),
                label: id.to_string(),
                efforts: vec![
                    EffortOption { id: "low".into(), label: "Low".into() },
                    EffortOption { id: "medium".into(), label: "Medium".into() },
                    EffortOption { id: "high".into(), label: "High".into() },
                    EffortOption { id: "xhigh".into(), label: "Extra High".into() },
                ],
            });
        }
    }
    models
}

pub fn supports_effort(provider: &str) -> bool {
    matches!(provider, "claude" | "codex" | "grok")
}

/// Per-model effort options returned by the agent's catalog (always prefixed with `Default`).
pub fn effort_options_for(provider: &str, model_id: &str) -> Vec<EffortOption> {
    if !supports_effort(provider) {
        return Vec::new();
    }
    let list = models_for(provider);
    let efforts = list
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(model_id.trim()))
        .or_else(|| list.first())
        .map(|m| m.efforts.clone())
        .unwrap_or_default();
    if efforts.is_empty() {
        return Vec::new();
    }
    let mut out = vec![EffortOption { id: String::new(), label: "Default".to_string() }];
    out.extend(efforts);
    out
}

pub fn effort_label(effort: &str) -> String {
    pretty_effort_label(effort)
}

fn effort_cli_token(effort: &str) -> Option<String> {
    let trimmed = effort.trim().to_lowercase();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "extra" {
        return Some("xhigh".to_string());
    }
    Some(trimmed)
}

pub fn model_display_label(provider: &str, model: &str) -> String {
    let m = model.trim();
    if m.is_empty() {
        return String::new();
    }
    models_for(provider)
        .into_iter()
        .find(|opt| opt.id.eq_ignore_ascii_case(m))
        .map(|opt| opt.label)
        .unwrap_or_else(|| m.to_string())
}

pub fn provider_display_name(provider: &str) -> String {
    match provider.trim().to_lowercase().as_str() {
        "" | "auto" => "Auto".to_string(),
        "apple" => apple_ai::DISPLAY_NAME.to_string(),
        "claude" => "Claude".to_string(),
        "codex" => "Codex".to_string(),
        "grok" => "Grok".to_string(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        }
    }
}

/// Short monogram / badge label for provider icon rails.
pub fn provider_monogram(provider: &str) -> String {
    match provider.trim().to_lowercase().as_str() {
        "" | "auto" => "★".to_string(),
        "apple" => "AI".to_string(),
        "claude" => "Cl".to_string(),
        "codex" => "Cx".to_string(),
        "grok" => "Gk".to_string(),
        other => other.chars().take(2).collect::<String>().to_uppercase(),
    }
}

// ---------------------------------------------------------------- PATH & installation detection

pub fn augmented_path() -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    format!(
        "{home}/.local/bin:/opt/homebrew/bin:/usr/local/bin:{}",
        std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into())
    )
}

fn expand_home(program: &str) -> PathBuf {
    if let Some(rest) = program.strip_prefix("~/") {
        let home = std::env::var("HOME").unwrap_or_default();
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(program)
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
}

/// Whether the executable named by `command[0]` exists on disk or in the
/// augmented GUI `PATH`.
pub fn command_installed(command: &[String]) -> bool {
    let Some(program) = command.first().filter(|p| !p.trim().is_empty()) else {
        return false;
    };
    if program.contains('/') || program.starts_with("~/") {
        return is_executable_file(&expand_home(program));
    }
    let path_var = augmented_path();
    std::env::split_paths(&path_var).any(|dir| is_executable_file(&dir.join(program)))
}

/// Case-insensitive lookup in `[ask.tools]`, returning the canonical configured key and command.
fn find_tool<'a>(ask: &'a config::Ask, provider: &str) -> Option<(&'a str, &'a Vec<String>)> {
    ask.tools
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(provider.trim()))
        .map(|(k, v)| (k.as_str(), v))
}

pub fn is_provider_installed(ask: &config::Ask, provider: &str, apple: &apple_ai::Status) -> bool {
    if provider.eq_ignore_ascii_case(apple_ai::PROVIDER_ID) {
        return apple.is_available();
    }
    find_tool(ask, provider).is_some_and(|(_, cmd)| command_installed(cmd))
}

/// All known provider IDs in canonical base order (built-in CLIs, custom tools, Apple Intelligence).
pub fn all_provider_ids(ask: &config::Ask) -> Vec<String> {
    let mut ids = Vec::new();
    for &b in BUILTIN_CLI_ORDER {
        if let Some((canonical, _)) = find_tool(ask, b) {
            ids.push(canonical.to_string());
        }
    }
    for k in ask.tools.keys() {
        if !k.eq_ignore_ascii_case(apple_ai::PROVIDER_ID)
            && !ids.iter().any(|x| x.eq_ignore_ascii_case(k))
        {
            ids.push(k.clone());
        }
    }
    ids.push(apple_ai::PROVIDER_ID.to_string());
    ids
}

/// Ordered list of currently installed/available providers:
/// saved `[ask].priority` entries first (if available), followed by any
/// remaining installed CLIs (`claude`, `codex`, `grok`, custom), and finally
/// Apple Intelligence (if available).
pub fn effective_priority_with(ask: &config::Ask, available: impl Fn(&str) -> bool) -> Vec<String> {
    let known = all_provider_ids(ask);
    let mut out: Vec<String> = Vec::new();
    for entry in &ask.priority {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(canonical) = known.iter().find(|k| k.eq_ignore_ascii_case(trimmed)) {
            if !out.iter().any(|x| x.eq_ignore_ascii_case(canonical)) && available(canonical) {
                out.push(canonical.clone());
            }
        }
    }
    for id in known {
        if !out.iter().any(|x| x.eq_ignore_ascii_case(&id)) && available(&id) {
            out.push(id);
        }
    }
    out
}

pub fn effective_priority(ask: &config::Ask, apple: &apple_ai::Status) -> Vec<String> {
    effective_priority_with(ask, |id| is_provider_installed(ask, id, apple))
}

/// Provider rail order for the 3-column picker: installed providers in
/// effective priority order, followed by unavailable/uninstalled providers.
pub fn picker_provider_order(ask: &config::Ask, apple: &apple_ai::Status) -> Vec<String> {
    let mut order = effective_priority(ask, apple);
    for id in all_provider_ids(ask) {
        if !order.iter().any(|x| x.eq_ignore_ascii_case(&id)) {
            order.push(id);
        }
    }
    order
}

// ---------------------------------------------------------------- resolution & flag injection

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Ask,
    Scripts,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Backend {
    Cli(Vec<String>),
    AppleIntelligence,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub provider: String,
    pub model: String,
    pub effort: String,
    pub backend: Backend,
    /// Present when a configured CLI was missing and we fell back down priority.
    pub fallback_note: Option<String>,
}

impl Resolved {
    pub fn is_apple(&self) -> bool {
        matches!(self.backend, Backend::AppleIntelligence)
    }

    /// Compact label for subtitles, buttons, and composer chips, e.g.
    /// `"Claude · Sonnet · High"` or `"Apple Intelligence · On-device"`.
    pub fn display_label(&self) -> String {
        let mut parts = vec![provider_display_name(&self.provider)];
        if self.is_apple() {
            parts.push("On-device".to_string());
        } else {
            let model = model_display_label(&self.provider, &self.model);
            if !model.is_empty() {
                parts.push(model);
            }
            if supports_effort(&self.provider) && !self.effort.trim().is_empty() {
                parts.push(effort_label(&self.effort));
            }
        }
        parts.join(" · ")
    }

    /// Label shown on the `?` Ask row title/heading, including any transparent fallback note.
    pub fn ask_heading(&self) -> String {
        let name = provider_display_name(&self.provider);
        match &self.fallback_note {
            Some(note) => format!("{name} ({note})"),
            None => name,
        }
    }
}

fn no_provider_error(apple: &apple_ai::Status) -> String {
    format!(
        "No assistant available. Install claude, codex, or grok, or enable Apple Intelligence ({}).",
        apple.summary()
    )
}

/// Resolve which backend, provider, model, and effort to run for a given scope
/// and optional explicit provider override (e.g. `?apple` or `?codex`).
pub fn resolve(ask: &config::Ask, scope: Scope, explicit: Option<&str>) -> Result<Resolved, String> {
    let apple = apple_ai::status();
    resolve_with(ask, scope, explicit, &apple, |id| is_provider_installed(ask, id, &apple))
}

pub fn resolve_with(
    ask: &config::Ask,
    scope: Scope,
    explicit: Option<&str>,
    apple: &apple_ai::Status,
    available: impl Fn(&str) -> bool,
) -> Result<Resolved, String> {
    let scripts_mode = scope == Scope::Scripts;

    // Helper to build a Resolved for a specific available provider.
    let build = |provider: &str, model: &str, effort: &str, fallback_note: Option<String>| -> Result<Resolved, String> {
        if provider.eq_ignore_ascii_case(apple_ai::PROVIDER_ID) {
            if !apple.is_available() {
                return Err(apple.summary());
            }
            return Ok(Resolved {
                provider: apple_ai::PROVIDER_ID.to_string(),
                model: String::new(),
                effort: String::new(),
                backend: Backend::AppleIntelligence,
                fallback_note,
            });
        }
        let (canonical, base_cmd) = find_tool(ask, provider)
            .ok_or_else(|| format!("{} is not configured under [ask.tools]", provider_display_name(provider)))?;
        if !available(canonical) {
            return Err(format!("{} is not installed", provider_display_name(canonical)));
        }
        // Drop effort if the explicitly selected model is known in the agent's catalog
        // to have no effort support (e.g. Claude Haiku 4.5).
        let effective_effort = if !effort.trim().is_empty() && !model.trim().is_empty() {
            let catalog = models_for(canonical);
            match catalog.iter().find(|m| m.id.eq_ignore_ascii_case(model.trim())) {
                Some(m) if m.efforts.is_empty() => "",
                _ => effort.trim(),
            }
        } else {
            effort.trim()
        };
        let cmd = apply_cli_flags(canonical, base_cmd, model, effective_effort, scripts_mode);
        Ok(Resolved {
            provider: canonical.to_string(),
            model: model.trim().to_string(),
            effort: effective_effort.to_string(),
            backend: Backend::Cli(cmd),
            fallback_note,
        })
    };

    // 1. Explicit invocation (`?apple`, `?codex`, Command-K `AskWith`).
    if let Some(raw) = explicit.map(str::trim).filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto")) {
        let inherit_ask = scope == Scope::Ask && ask.default.trim().eq_ignore_ascii_case(raw);
        let model = if inherit_ask { ask.model.as_str() } else { "" };
        let effort = if inherit_ask { ask.effort.as_str() } else { "" };
        return build(raw, model, effort, None);
    }

    // 2. Scope-specific desired selection (Scripts override if set, else Ask default).
    let (wanted_raw, wanted_model, wanted_effort) = if scripts_mode && !ask.scripts.provider.trim().is_empty() {
        (ask.scripts.provider.trim(), ask.scripts.model.as_str(), ask.scripts.effort.as_str())
    } else {
        (ask.default.trim(), ask.model.as_str(), ask.effort.as_str())
    };

    // 3. Auto mode (`""` or `"auto"`): pick the first available provider in effective priority.
    if wanted_raw.is_empty() || wanted_raw.eq_ignore_ascii_case("auto") {
        let order = effective_priority_with(ask, &available);
        let Some(first) = order.first() else {
            return Err(no_provider_error(apple));
        };
        return build(first, "", "", None);
    }

    // 4. Pinned Apple Intelligence: NEVER silently escalate to a cloud CLI.
    if wanted_raw.eq_ignore_ascii_case(apple_ai::PROVIDER_ID) {
        return build(apple_ai::PROVIDER_ID, "", "", None);
    }

    // 5. Saved default CLI: use it if installed; otherwise fall back down effective priority.
    if let Some((canonical, _)) = find_tool(ask, wanted_raw) {
        if available(canonical) {
            return build(canonical, wanted_model, wanted_effort, None);
        }
    }
    let order = effective_priority_with(ask, &available);
    if let Some(fallback) = order.into_iter().find(|p| !p.eq_ignore_ascii_case(wanted_raw)) {
        let note = format!("{} not found", provider_display_name(wanted_raw));
        return build(&fallback, "", "", Some(note));
    }
    Err(no_provider_error(apple))
}

/// Strip existing model/effort flags for known CLIs and inject the chosen
/// overrides at spawn time (leaving `[ask.tools]` untouched on disk).
pub fn apply_cli_flags(
    provider: &str,
    base: &[String],
    model: &str,
    effort: &str,
    scripts_mode: bool,
) -> Vec<String> {
    let cmd = base.to_vec();
    if cmd.is_empty() {
        return cmd;
    }
    let model = model.trim();
    let effort_tok = effort_cli_token(effort);

    let bin_name = Path::new(&cmd[0])
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_lowercase();
    let kind = if provider == "claude" || bin_name == "claude" {
        "claude"
    } else if provider == "codex" || bin_name == "codex" {
        "codex"
    } else if provider == "grok" || bin_name == "grok" {
        "grok"
    } else {
        "custom"
    };

    if kind == "custom" {
        return cmd;
    }

    // Strip flags we are overriding.
    let mut out = vec![cmd[0].clone()];
    let mut i = 1;
    while i < cmd.len() {
        let a = &cmd[i];
        let strip_model = !model.is_empty()
            && match kind {
                "claude" => a == "--model" || a.starts_with("--model="),
                "codex" | "grok" => a == "-m" || a == "--model" || a.starts_with("--model="),
                _ => false,
            };
        if strip_model {
            if !a.contains('=') && i + 1 < cmd.len() {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        let strip_effort = effort_tok.is_some()
            && match kind {
                "claude" => a == "--effort" || a.starts_with("--effort="),
                "grok" => {
                    a == "--reasoning-effort"
                        || a.starts_with("--reasoning-effort=")
                        || a == "--effort"
                        || a.starts_with("--effort=")
                }
                "codex" => {
                    a.starts_with("--config=model_reasoning_effort=")
                        || a.starts_with("-c=model_reasoning_effort=")
                        || ((a == "-c" || a == "--config")
                            && cmd.get(i + 1).is_some_and(|v| v.starts_with("model_reasoning_effort=")))
                }
                _ => false,
            };
        if strip_effort {
            if !a.contains('=') && i + 1 < cmd.len() {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        out.push(a.clone());
        i += 1;
    }

    // Build flags to inject before `{question}` (or at the end).
    let mut extra: Vec<String> = Vec::new();
    if !model.is_empty() {
        match kind {
            "claude" => {
                extra.push("--model".into());
                extra.push(model.into());
            }
            "codex" | "grok" => {
                extra.push("-m".into());
                extra.push(model.into());
            }
            _ => {}
        }
    }
    if let Some(tok) = effort_tok {
        match kind {
            "claude" => {
                extra.push("--effort".into());
                extra.push(tok);
            }
            "codex" => {
                extra.push("-c".into());
                extra.push(format!("model_reasoning_effort={tok}"));
            }
            "grok" => {
                extra.push("--reasoning-effort".into());
                extra.push(tok);
            }
            _ => {}
        }
    }
    if scripts_mode && kind == "claude" && !out.iter().any(|a| a == "--tools" || a.starts_with("--tools=")) {
        extra.push("--tools".into());
        extra.push(String::new());
    }

    if !extra.is_empty() {
        // Respect `--` end-of-options separator and value-taking flags before `{question}`.
        let q_pos = out.iter().position(|a| a.contains("{question}"));
        let dd_pos = out.iter().position(|a| a == "--");
        let insert_at = match (dd_pos, q_pos) {
            (Some(dd), Some(pos)) if dd < pos => dd,
            (Some(dd), None) => dd,
            (_, Some(pos))
                if pos >= 1
                    && matches!(
                        out[pos - 1].as_str(),
                        "-p" | "--prompt" | "-m" | "--model" | "--effort" | "--reasoning-effort" | "-c" | "--config"
                    ) =>
            {
                pos + 1
            }
            (_, Some(pos)) => pos,
            (_, None) => out.len(),
        };
        out.splice(insert_at..insert_at, extra);
    }

    out
}

// ---------------------------------------------------------------- starting requests

/// Start an Ask (`? question`) request for a resolved backend.
pub fn start_resolved_ask(resolved: &Resolved, question: &str) -> Result<Request, AskError> {
    match &resolved.backend {
        Backend::AppleIntelligence => apple_ai::start_generate(ASK_INSTRUCTIONS, question),
        Backend::Cli(command) => start_prompt(command, &format!("{CLI_INSTRUCTION_PREFIX}{question}")),
    }
}

/// Start a Scripts chat request for a resolved backend.
/// For Apple Intelligence, `instructions` and `prompt` are passed separately via stdin JSON.
/// For external CLIs, they are concatenated cleanly into the single prompt argument.
pub fn start_resolved_scripts(resolved: &Resolved, instructions: &str, prompt: &str) -> Result<Request, AskError> {
    match &resolved.backend {
        Backend::AppleIntelligence => apple_ai::start_generate(instructions, prompt),
        Backend::Cli(command) => {
            let combined = if instructions.trim().is_empty() {
                prompt.to_string()
            } else {
                format!("{instructions}\n{prompt}")
            };
            start_prompt(command, &combined)
        }
    }
}

/// Start `command` (program followed by arguments; `{question}` marks where
/// the question goes) and return a handle to poll from the main thread.
#[allow(dead_code)]
pub fn start(command: &[String], question: &str) -> Result<Request, AskError> {
    start_prompt(command, &format!("{CLI_INSTRUCTION_PREFIX}{question}"))
}

/// As `start`, with the whole prompt given.
pub fn start_prompt(command: &[String], prompt: &str) -> Result<Request, AskError> {
    let (program, args) = command.split_first().ok_or_else(|| AskError::other("no command configured"))?;
    let args: Vec<String> = args.iter().map(|a| a.replace("{question}", prompt)).collect();

    let scratch = std::env::temp_dir().join("rusty-spotlight-ask");
    std::fs::create_dir_all(&scratch).map_err(|e| AskError::other(e.to_string()))?;
    let path = augmented_path();
    let program_path = expand_home(program);

    let mut child = Command::new(&program_path)
        .args(&args)
        .current_dir(&scratch)
        .env("PATH", path)
        .env("NO_COLOR", "1")
        .env("TERM", "dumb")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| AskError::other(format!("could not start {program}: {e}")))?;

    let mut stdout = child.stdout.take().ok_or_else(|| AskError::other("no output pipe"))?;
    let mut stderr = child.stderr.take().ok_or_else(|| AskError::other("no error pipe"))?;
    let child = Arc::new(Mutex::new(Some(child)));
    let (tx, rx) = channel();

    let for_thread = child.clone();
    std::thread::spawn(move || {
        // Drain stderr on its own thread so a chatty tool cannot block on it.
        let errors = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        });
        let mut output = String::new();
        let _ = stdout.read_to_string(&mut output);
        let errors = errors.join().unwrap_or_default();
        let status = for_thread.lock().ok().and_then(|mut c| c.take()).map(|mut c| c.wait());
        let answer = clean(&output);
        let result = match status {
            None => return, // cancelled: nobody is waiting
            Some(Ok(s)) if s.success() && !answer.is_empty() => Ok(answer),
            Some(Ok(s)) => {
                let detail = clean(&errors);
                let last = detail.lines().last().unwrap_or("no output").to_string();
                let msg = if answer.is_empty() {
                    format!("{last} (exit {})", s.code().unwrap_or(-1))
                } else {
                    answer
                };
                Err(AskError::other(msg))
            }
            Some(Err(e)) => Err(AskError::other(e.to_string())),
        };
        let _ = tx.send(result);
    });

    Ok(Request::from_parts(child, rx))
}

/// Strip terminal colour codes and surrounding blank lines.
fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for d in chars.by_ref() {
                    if d.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        if c != '\r' {
            out.push(c);
        }
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apple_ok() -> apple_ai::Status {
        apple_ai::Status::Available
    }

    fn apple_off() -> apple_ai::Status {
        apple_ai::Status::Unavailable {
            code: "osTooOld".into(),
            reason: "Needs macOS 26 or later".into(),
        }
    }

    #[test]
    fn strips_colour_codes() {
        assert_eq!(clean("\u{1b}[1mls -la\u{1b}[0m\r\n\n"), "ls -la");
    }

    #[test]
    fn question_is_one_argument_and_is_never_run_by_a_shell() {
        let request = start(&["/bin/echo".into(), "{question}".into()], "what is $(whoami); rm -rf x").unwrap();
        let answer = loop {
            if let Some(r) = request.poll() {
                break r.unwrap();
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(answer.ends_with("Question: what is $(whoami); rm -rf x"));
    }

    #[test]
    fn a_missing_tool_is_reported() {
        assert!(start(&["/nonexistent/tool".into()], "q").is_err());
    }

    #[test]
    fn default_priority_prefers_installed_clis_then_apple_intelligence() {
        let ask = config::Ask::default();
        // When claude + codex + apple are all available, built-in default priority is claude -> codex -> apple.
        let r = resolve_with(&ask, Scope::Ask, None, &apple_ok(), |id| matches!(id, "claude" | "codex" | "apple")).unwrap();
        assert_eq!(r.provider, "claude");
        assert!(r.fallback_note.is_none());

        // When only grok + apple are available, grok leads.
        let r = resolve_with(&ask, Scope::Ask, None, &apple_ok(), |id| matches!(id, "grok" | "apple")).unwrap();
        assert_eq!(r.provider, "grok");

        // When NO CLI is installed, automatically falls back to Apple Intelligence!
        let r = resolve_with(&ask, Scope::Ask, None, &apple_ok(), |id| id == "apple").unwrap();
        assert_eq!(r.provider, "apple");
        assert!(r.is_apple());
    }

    #[test]
    fn custom_priority_order_is_respected() {
        let mut ask = config::Ask::default();
        ask.priority = vec!["grok".into(), "apple".into(), "claude".into()];
        let order = effective_priority_with(&ask, |id| matches!(id, "claude" | "grok" | "apple"));
        assert_eq!(order, ["grok", "apple", "claude"]);

        let r = resolve_with(&ask, Scope::Ask, None, &apple_ok(), |id| matches!(id, "claude" | "grok" | "apple")).unwrap();
        assert_eq!(r.provider, "grok");

        // If grok isn't installed, moves to apple next per user's priority.
        let r = resolve_with(&ask, Scope::Ask, None, &apple_ok(), |id| matches!(id, "claude" | "apple")).unwrap();
        assert_eq!(r.provider, "apple");
    }

    #[test]
    fn missing_saved_cli_falls_back_with_note_while_pinned_apple_never_escalates() {
        let mut ask = config::Ask::default();
        ask.default = "claude".into();
        let r = resolve_with(&ask, Scope::Ask, None, &apple_ok(), |id| id == "apple").unwrap();
        assert_eq!(r.provider, "apple");
        assert_eq!(r.fallback_note.as_deref(), Some("Claude not found"));

        // Pinned Apple Intelligence never silently sends prompts to a cloud CLI.
        ask.default = "apple".into();
        let err = resolve_with(&ask, Scope::Ask, None, &apple_off(), |id| id == "claude").unwrap_err();
        assert!(err.contains("macOS 26"));
    }

    #[test]
    fn explicit_provider_never_silently_reroutes() {
        let ask = config::Ask::default();
        let err = resolve_with(&ask, Scope::Ask, Some("codex"), &apple_ok(), |id| id == "apple").unwrap_err();
        assert!(err.contains("Codex is not installed"));

        let err = resolve_with(&ask, Scope::Ask, Some("apple"), &apple_off(), |id| id == "claude").unwrap_err();
        assert!(err.contains("macOS 26"));
    }

    #[test]
    fn scripts_override_and_inheritance() {
        let mut ask = config::Ask::default();
        ask.default = "claude".into();
        ask.model = "sonnet".into();
        ask.effort = "high".into();

        // Empty [ask.scripts] inherits Ask + adds --tools "".
        let r = resolve_with(&ask, Scope::Scripts, None, &apple_ok(), |id| matches!(id, "claude" | "apple")).unwrap();
        assert_eq!(r.provider, "claude");
        let Backend::Cli(cmd) = r.backend else { panic!() };
        assert!(cmd.windows(2).any(|w| w == ["--model", "sonnet"]));
        assert!(cmd.windows(2).any(|w| w == ["--effort", "high"]));
        assert!(cmd.windows(2).any(|w| w == ["--tools", ""]));
        assert!(!cmd.iter().any(|a| a == "haiku"), "baked --model haiku must be replaced");

        // Explicit [ask.scripts] override selects Apple Intelligence independently.
        ask.scripts.provider = "apple".into();
        let r = resolve_with(&ask, Scope::Scripts, None, &apple_ok(), |id| matches!(id, "claude" | "apple")).unwrap();
        assert!(r.is_apple());
    }

    #[test]
    fn cli_flag_injection_for_codex_and_grok() {
        let ask = config::Ask::default();
        let codex = apply_cli_flags("codex", &ask.tools["codex"], "gpt-6.2-astra", "ultra", false);
        assert_eq!(codex.last().map(String::as_str), Some("{question}"));
        assert!(codex.windows(2).any(|w| w == ["-m", "gpt-6.2-astra"]));
        assert!(codex.windows(2).any(|w| w == ["-c", "model_reasoning_effort=ultra"]));

        let grok = apply_cli_flags("grok", &ask.tools["grok"], "grok-4.7", "xhigh", false);
        assert!(grok.windows(2).any(|w| w == ["-m", "grok-4.7"]));
        assert!(grok.windows(2).any(|w| w == ["--reasoning-effort", "xhigh"]));

        // Legacy "extra" still maps cleanly to xhigh.
        let legacy = apply_cli_flags("claude", &ask.tools["claude"], "claude-fable-5-2", "extra", false);
        assert!(legacy.windows(2).any(|w| w == ["--model", "claude-fable-5-2"]));
        assert!(legacy.windows(2).any(|w| w == ["--effort", "xhigh"]));

        // End-of-options `--`, `--prompt {question}`, and `--config=model_reasoning_effort=...`.
        let codex_dd = apply_cli_flags(
            "codex",
            &[
                "codex".into(),
                "exec".into(),
                "--config=model_reasoning_effort=low".into(),
                "--".into(),
                "{question}".into(),
            ],
            "gpt-6.2-astra",
            "high",
            false,
        );
        let dd_idx = codex_dd.iter().position(|a| a == "--").unwrap();
        let m_idx = codex_dd.iter().position(|a| a == "-m").unwrap();
        assert!(m_idx < dd_idx, "injected flags must appear before `--`");
        assert!(!codex_dd.iter().any(|a| a.contains("=low")));

        let grok_long = apply_cli_flags(
            "grok",
            &["grok".into(), "--prompt".into(), "{question}".into()],
            "grok-4.7",
            "high",
            false,
        );
        assert_eq!(grok_long[1], "--prompt");
        assert_eq!(grok_long[2], "{question}");
        assert!(grok_long.windows(2).any(|w| w == ["-m", "grok-4.7"]));
    }

    #[test]
    fn mixed_case_custom_tool_resolves_and_prioritizes_cleanly() {
        let mut ask = config::Ask::default();
        ask.tools.insert("Ollama".into(), vec!["ollama".into(), "run".into(), "llama3".into(), "{question}".into()]);
        ask.default = "Ollama".into();
        ask.priority = vec!["ollama".into(), "apple".into()];

        let order = effective_priority_with(&ask, |id| id.eq_ignore_ascii_case("ollama") || id == "apple");
        assert_eq!(order, ["Ollama", "apple"]);

        let r = resolve_with(&ask, Scope::Ask, None, &apple_ok(), |id| id.eq_ignore_ascii_case("ollama")).unwrap();
        assert_eq!(r.provider, "Ollama");

        let explicit = resolve_with(&ask, Scope::Ask, Some("ollama"), &apple_ok(), |id| id.eq_ignore_ascii_case("ollama")).unwrap();
        assert_eq!(explicit.provider, "Ollama");
    }

    #[test]
    fn parses_real_agent_model_catalogs() {
        let claude = parse_claude_catalog_json(r#"{
            "catalog": {"config": {"models": [
                {"id": "claude-fable-5-2", "name": "Fable 5.2", "section": "main",
                 "thinking": {"effort_options": [{"id": "low", "name": "Low"}, {"id": "max", "name": "Max"}]}},
                {"id": "claude-haiku-4-5", "name": "Haiku 4.5", "section": "overflow"}
            ]}}
        }"#);
        assert_eq!(claude.len(), 2);
        assert_eq!(claude[0].id, "claude-fable-5-2");
        assert_eq!(claude[0].label, "Fable 5.2");
        assert_eq!(claude[0].efforts.len(), 2);
        assert!(claude[1].efforts.is_empty());

        let codex = parse_codex_cache_json(r#"{
            "models": [
                {"slug": "gpt-6.2-astra", "display_name": "GPT-6.2-Astra", "visibility": "list",
                 "supported_reasoning_levels": [{"effort": "low"}, {"effort": "ultra"}]},
                {"slug": "gpt-hidden", "display_name": "Hidden", "visibility": "hide"}
            ]
        }"#);
        assert_eq!(codex.len(), 1);
        assert_eq!(codex[0].id, "gpt-6.2-astra");
        assert_eq!(codex[0].efforts.last().map(|e| e.id.as_str()), Some("ultra"));

        let grok = parse_grok_cache_json(r#"{
            "models": {
                "grok-4.7": {"info": {"id": "grok-4.7", "name": "Grok 4.7", "hidden": false,
                    "reasoning_efforts": [{"value": "xhigh", "label": "Extra High"}, {"value": "low", "label": "Low"}]}},
                "grok-secret": {"info": {"id": "grok-secret", "name": "Secret", "hidden": true}}
            }
        }"#);
        assert_eq!(grok.len(), 1);
        assert_eq!(grok[0].id, "grok-4.7");
        assert_eq!(grok[0].efforts[0].id, "low");
        assert_eq!(grok[0].efforts[1].id, "xhigh");

        let cli = parse_grok_cli_output("Available models:\n  * grok-4.7 (default)\n  - grok-4.7-build-fast\n");
        assert_eq!(cli.len(), 2);
        assert_eq!(cli[0].id, "grok-4.7");
    }
}
