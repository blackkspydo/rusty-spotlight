//! Homebrew: search every formula and cask, browse installed and outdated
//! packages, manage services and taps, inspect info, and run any brew command
//! from the panel.
//!
//! The catalogue is Homebrew's public JSON (about 50 MB for formulae and
//! casks, plus 30-day install counts). It is fetched and boiled down to a
//! small index file by a short-lived copy of this program (`--brew-index`),
//! so the launcher itself never holds those 50 MB. The index is read when a
//! `brew` search starts and dropped when the panel closes.
//!
//! Nothing here runs unless the brew plugin is on and a `brew` search is typed.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use launcher_core::brew::{Filter, Package, ServiceAction, parse_count, parse_index, valid_spec, valid_tap, valid_token};
use serde::Deserialize;

/// The index is rebuilt when it is older than this.
const MAX_AGE: Duration = Duration::from_secs(7 * 86_400);
const API: &str = "https://formulae.brew.sh/api";
/// Maximum captured output per job so memory stays bounded.
const MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// The `brew` program, where Homebrew installs it.
pub fn program() -> Option<PathBuf> {
    ["/opt/homebrew/bin/brew", "/usr/local/bin/brew"].into_iter().map(PathBuf::from).find(|p| p.is_file())
}

fn prefix() -> Option<PathBuf> {
    program().and_then(|p| p.parent().and_then(Path::parent).map(Path::to_path_buf))
}

fn index_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Application Support/rusty-spotlight/brew-index.tsv"))
}

/// `brew` or `brew <words>` → the words. `brewery` is an ordinary search.
pub fn keyword(query: &str) -> Option<String> {
    let text = query.trim_start();
    let (word, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    word.eq_ignore_ascii_case("brew").then(|| rest.trim().to_string())
}

// ---------------------------------------------------------------- the index

#[derive(Deserialize)]
struct Formula {
    name: String,
    desc: Option<String>,
    homepage: Option<String>,
    versions: Option<Versions>,
    #[serde(default)]
    disabled: bool,
}

#[derive(Deserialize)]
struct Versions {
    stable: Option<String>,
}

#[derive(Deserialize)]
struct Cask {
    token: String,
    #[serde(default)]
    name: Vec<String>,
    desc: Option<String>,
    homepage: Option<String>,
    version: Option<String>,
    #[serde(default)]
    disabled: bool,
}

#[derive(Deserialize)]
struct Analytics {
    items: Vec<Count>,
}

#[derive(Deserialize)]
struct Count {
    formula: Option<String>,
    cask: Option<String>,
    count: String,
}

fn download(url: &str, to: &Path) -> Result<Vec<u8>, String> {
    let status = Command::new("/usr/bin/curl")
        .args(["-fsSL", "--compressed", "--max-time", "180", "-o"])
        .arg(to)
        .arg(url)
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("curl: {e}"))?;
    if !status.success() {
        return Err(format!("could not fetch {url}"));
    }
    let bytes = std::fs::read(to).map_err(|e| e.to_string());
    let _ = std::fs::remove_file(to);
    bytes
}

fn counts(bytes: &[u8]) -> HashMap<String, u64> {
    let Ok(parsed) = serde_json::from_slice::<Analytics>(bytes) else { return HashMap::new() };
    let mut map = HashMap::new();
    for item in parsed.items {
        if let Some(name) = item.formula.or(item.cask) {
            // Options such as `node --HEAD` are counted separately; add them up.
            let name = name.split_whitespace().next().unwrap_or("").to_string();
            *map.entry(name).or_insert(0) += parse_count(&item.count);
        }
    }
    map
}

/// Fetch Homebrew's catalogue and write the index. Run as `--brew-index`, in
/// a process of its own. Returns how many packages were written.
pub fn build_index() -> Result<usize, String> {
    let path = index_path().ok_or("no home folder")?;
    let dir = path.parent().ok_or("no folder")?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let tmp = |name: &str| dir.join(format!("brew-{name}.{}.tmp", std::process::id()));

    let mut packages: Vec<Package> = Vec::new();
    {
        let installs = counts(&download(&format!("{API}/analytics/install-on-request/30d.json"), &tmp("fa"))?);
        let bytes = download(&format!("{API}/formula.json"), &tmp("f"))?;
        let formulae: Vec<Formula> = serde_json::from_slice(&bytes).map_err(|e| format!("formula.json: {e}"))?;
        for f in formulae.into_iter().filter(|f| !f.disabled) {
            let version = f.versions.and_then(|v| v.stable).unwrap_or_default();
            let n = installs.get(&f.name).copied().unwrap_or(0);
            packages.push(Package::new(&f.name, "", f.desc.as_deref().unwrap_or(""), f.homepage.as_deref().unwrap_or(""), &version, false, n));
        }
    }
    {
        let installs = counts(&download(&format!("{API}/analytics/cask-install/30d.json"), &tmp("ca"))?);
        let bytes = download(&format!("{API}/cask.json"), &tmp("c"))?;
        let casks: Vec<Cask> = serde_json::from_slice(&bytes).map_err(|e| format!("cask.json: {e}"))?;
        for c in casks.into_iter().filter(|c| !c.disabled) {
            let n = installs.get(&c.token).copied().unwrap_or(0);
            let name = c.name.first().map(String::as_str).unwrap_or("");
            packages.push(Package::new(&c.token, name, c.desc.as_deref().unwrap_or(""), c.homepage.as_deref().unwrap_or(""), c.version.as_deref().unwrap_or(""), true, n));
        }
    }
    if packages.len() < 1000 {
        return Err(format!("only {} packages came back; keeping the old index", packages.len()));
    }
    let text: String = packages.iter().map(|p| p.to_line() + "\n").collect();
    let partial = tmp("index");
    std::fs::write(&partial, text).map_err(|e| e.to_string())?;
    std::fs::rename(&partial, &path).map_err(|e| e.to_string())?;
    Ok(packages.len())
}

thread_local! {
    /// The `--brew-index` child, while one runs.
    static BUILDING: RefCell<Option<Child>> = const { RefCell::new(None) };
    /// When the index was last found fresh, or a fetch last failed: until a
    /// little later, nothing is checked and nothing is fetched again.
    static SETTLED_UNTIL: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// A fetch that failed is not tried again for this long.
const RETRY_AFTER: Duration = Duration::from_secs(60);
/// A fresh index is not looked at again for this long.
const RECHECK_AFTER: Duration = Duration::from_secs(600);

fn index_is_fresh() -> bool {
    index_path()
        .and_then(|p| std::fs::metadata(p).ok())
        .and_then(|m| m.modified().ok())
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age < MAX_AGE)
}

/// Whether the index is being built right now. Reaps the child when it ends.
pub fn building() -> bool {
    BUILDING.with_borrow_mut(|slot| {
        let ended = match slot {
            Some(child) => match child.try_wait() {
                Ok(None) => return true,
                Ok(Some(status)) => status.success(),
                Err(_) => false,
            },
            None => return false,
        };
        *slot = None;
        if !ended {
            eprintln!("[rs] brew: the catalogue fetch failed");
            SETTLED_UNTIL.set(Some(Instant::now() + RETRY_AFTER));
        }
        false
    })
}

fn spawn_index_build() -> bool {
    let Ok(me) = std::env::current_exe() else { return false };
    match Command::new(me).arg("--brew-index").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
        Ok(child) => {
            eprintln!("[rs] brew: fetching the catalogue");
            BUILDING.set(Some(child));
            true
        }
        Err(e) => {
            eprintln!("[rs] brew: could not start the catalogue fetch: {e}");
            false
        }
    }
}

/// Start rebuilding the index if it is missing or over a week old and no
/// rebuild is running. Returns whether one is running afterwards.
pub fn refresh_if_stale() -> bool {
    if building() {
        return true;
    }
    // Called for every presentation of a brew search: keep it to a compare.
    if SETTLED_UNTIL.get().is_some_and(|until| Instant::now() < until) {
        return false;
    }
    if index_is_fresh() {
        SETTLED_UNTIL.set(Some(Instant::now() + RECHECK_AFTER));
        return false;
    }
    spawn_index_build()
}

/// Force a catalogue rebuild (e.g. after `brew update`).
pub fn force_refresh() -> bool {
    if building() {
        return true;
    }
    SETTLED_UNTIL.set(None);
    spawn_index_build()
}

/// Stop a fetch in progress (the plugin was switched off).
pub fn cancel_fetch() {
    if let Some(mut child) = BUILDING.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

// ---------------------------------------------------------------- local state

/// One formula or cask installed on this Mac, read straight from Cellar / Caskroom.
#[derive(Clone, Debug)]
pub struct InstalledPkg {
    pub token: String,
    pub cask: bool,
    pub versions: Vec<String>,
    pub pinned: bool,
    pub path: PathBuf,
}

impl InstalledPkg {
    pub fn latest_version(&self) -> Option<&str> {
        self.versions.last().map(String::as_str)
    }
}

/// One third-party tap under `<prefix>/Library/Taps`.
#[derive(Clone, Debug)]
pub struct Tap {
    pub name: String,
    pub path: PathBuf,
    pub url: String,
}

/// The packages, and what is installed on this Mac.
pub struct Catalogue {
    pub packages: Vec<Package>,
    /// The most installed, for an empty search; worked out once.
    pub popular: Vec<usize>,
    by_key: HashMap<(bool, String), usize>,
    pub installed: Vec<InstalledPkg>,
    installed_map: HashMap<(bool, String), usize>,
    pub pinned: HashSet<String>,
    pub taps: Vec<Tap>,
}

impl Catalogue {
    pub fn installed(&self, p: &Package) -> bool {
        self.installed_map.contains_key(&(p.cask, p.token.clone()))
    }

    pub fn installed_info(&self, cask: bool, token: &str) -> Option<&InstalledPkg> {
        self.installed_map.get(&(cask, token.to_string())).map(|&i| &self.installed[i])
    }

    pub fn catalogue_pkg(&self, cask: bool, token: &str) -> Option<&Package> {
        self.by_key.get(&(cask, token.to_string())).map(|&i| &self.packages[i])
    }

    pub fn is_pinned(&self, token: &str) -> bool {
        self.pinned.contains(token)
    }

    /// `(formulae_count, casks_count)` currently installed.
    pub fn installed_counts(&self) -> (usize, usize) {
        let casks = self.installed.iter().filter(|p| p.cask).count();
        (self.installed.len() - casks, casks)
    }

    /// Look again at what is installed, pinned, and tapped, after a brew job.
    pub fn rescan(&mut self) {
        let (installed, pinned) = scan_installed();
        self.installed_map = installed.iter().enumerate().map(|(i, p)| ((p.cask, p.token.clone()), i)).collect();
        self.installed = installed;
        self.pinned = pinned;
        self.taps = scan_taps();
    }
}

/// Read the index. `None` until it has been built once.
pub fn load() -> Option<Catalogue> {
    let text = std::fs::read_to_string(index_path()?).ok()?;
    // The index is a file anyone running as this user could have edited, and
    // its text came off the network. A token is later shown as a command to
    // copy, and a home page is opened: only plain names and web addresses
    // get past this point.
    let packages: Vec<Package> = parse_index(&text)
        .into_iter()
        .filter(|p| valid_token(&p.token))
        .map(|mut p| {
            if !web_address(&p.homepage) {
                p.homepage.clear();
            }
            p
        })
        .collect();
    if packages.is_empty() {
        return None;
    }
    let popular = launcher_core::brew::popular(&packages, 50);
    let by_key = packages.iter().enumerate().map(|(i, p)| ((p.cask, p.token.clone()), i)).collect();
    let (installed, pinned) = scan_installed();
    let installed_map = installed.iter().enumerate().map(|(i, p)| ((p.cask, p.token.clone()), i)).collect();
    let taps = scan_taps();
    Some(Catalogue { packages, popular, by_key, installed, installed_map, pinned, taps })
}

/// Local installed state even before the remote catalogue has been downloaded.
pub fn load_local_only() -> Catalogue {
    let (installed, pinned) = scan_installed();
    let installed_map = installed.iter().enumerate().map(|(i, p)| ((p.cask, p.token.clone()), i)).collect();
    let taps = scan_taps();
    Catalogue {
        packages: Vec::new(),
        popular: Vec::new(),
        by_key: HashMap::new(),
        installed,
        installed_map,
        pinned,
        taps,
    }
}

fn child_versions(dir: &Path) -> Vec<String> {
    let mut versions = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with('.') {
                versions.push(name);
            }
        }
    }
    versions.sort();
    versions
}

/// What is installed and pinned: reading Cellar, Caskroom, and pinned is ~1 ms
/// versus ~350 ms for `brew list`.
fn scan_installed() -> (Vec<InstalledPkg>, HashSet<String>) {
    let mut list = Vec::new();
    let mut pinned = HashSet::new();
    let Some(prefix) = prefix() else { return (list, pinned) };

    if let Ok(entries) = std::fs::read_dir(prefix.join("var/homebrew/pinned")) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with('.') {
                pinned.insert(name);
            }
        }
    }

    for (folder, cask) in [("Cellar", false), ("Caskroom", true)] {
        let base = prefix.join(folder);
        if let Ok(entries) = std::fs::read_dir(&base) {
            for entry in entries.flatten() {
                let token = entry.file_name().to_string_lossy().into_owned();
                if token.starts_with('.') || !valid_token(&token) {
                    continue;
                }
                let path = entry.path();
                let versions = child_versions(&path);
                let is_pinned = !cask && pinned.contains(&token);
                list.push(InstalledPkg { token, cask, versions, pinned: is_pinned, path });
            }
        }
    }
    list.sort_by(|a, b| a.token.cmp(&b.token).then_with(|| a.cask.cmp(&b.cask)));
    (list, pinned)
}

/// Installed third-party taps under `<prefix>/Library/Taps/<user>/homebrew-<repo>`.
fn scan_taps() -> Vec<Tap> {
    let mut taps = Vec::new();
    let Some(prefix) = prefix() else { return taps };
    let root = prefix.join("Library/Taps");
    let Ok(users) = std::fs::read_dir(&root) else { return taps };
    for user_entry in users.flatten() {
        let user = user_entry.file_name().to_string_lossy().into_owned();
        if user.starts_with('.') || !user_entry.path().is_dir() {
            continue;
        }
        let Ok(repos) = std::fs::read_dir(user_entry.path()) else { continue };
        for repo_entry in repos.flatten() {
            let dir_name = repo_entry.file_name().to_string_lossy().into_owned();
            if dir_name.starts_with('.') || !repo_entry.path().is_dir() {
                continue;
            }
            let repo = dir_name.strip_prefix("homebrew-").unwrap_or(&dir_name);
            let name = format!("{user}/{repo}");
            if valid_tap(&name) {
                let url = format!("https://github.com/{user}/{dir_name}");
                taps.push(Tap { name, path: repo_entry.path(), url });
            }
        }
    }
    taps.sort_by(|a, b| a.name.cmp(&b.name));
    taps
}

// ---------------------------------------------------------------- live CLI queries

#[derive(Clone, Debug)]
pub struct OutdatedItem {
    pub name: String,
    pub cask: bool,
    pub installed_versions: Vec<String>,
    pub current_version: String,
    pub pinned: bool,
}

#[derive(Deserialize)]
struct OutdatedJson {
    #[serde(default)]
    formulae: Vec<OutdatedEntry>,
    #[serde(default)]
    casks: Vec<OutdatedEntry>,
}

#[derive(Deserialize)]
struct OutdatedEntry {
    name: String,
    #[serde(default)]
    installed_versions: Vec<String>,
    #[serde(default)]
    current_version: String,
    #[serde(default)]
    pinned: bool,
}

fn parse_outdated_json(bytes: &[u8]) -> Result<Vec<OutdatedItem>, String> {
    let parsed: OutdatedJson = serde_json::from_slice(bytes).map_err(|e| format!("could not read outdated list: {e}"))?;
    let mut items = Vec::with_capacity(parsed.formulae.len() + parsed.casks.len());
    for f in parsed.formulae {
        items.push(OutdatedItem {
            name: f.name,
            cask: false,
            installed_versions: f.installed_versions,
            current_version: f.current_version,
            pinned: f.pinned,
        });
    }
    for c in parsed.casks {
        items.push(OutdatedItem {
            name: c.name,
            cask: true,
            installed_versions: c.installed_versions,
            current_version: c.current_version,
            pinned: c.pinned,
        });
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(items)
}

/// Query `brew outdated --json=v2` on a background thread.
pub fn fetch_outdated(greedy: bool) -> Receiver<Result<Vec<OutdatedItem>, String>> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let res = (|| {
            let brew = program().ok_or_else(|| "Homebrew is not installed".to_string())?;
            let mut cmd = Command::new(brew);
            cmd.args(["outdated", "--json=v2"]);
            if greedy {
                cmd.arg("--greedy");
            }
            let out = cmd
                .env("HOMEBREW_NO_AUTO_UPDATE", "1")
                .env("HOMEBREW_NO_ENV_HINTS", "1")
                .env("HOMEBREW_NO_COLOR", "1")
                .env("NONINTERACTIVE", "1")
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("could not run brew outdated: {e}"))?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                return Err(if err.is_empty() { "brew outdated failed".to_string() } else { err });
            }
            parse_outdated_json(&out.stdout)
        })();
        let _ = tx.send(res);
    });
    rx
}

#[derive(Clone, Debug, Deserialize)]
pub struct ServiceItem {
    pub name: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub file: Option<String>,
}

impl ServiceItem {
    pub fn is_running(&self) -> bool {
        matches!(self.status.as_str(), "started" | "running" | "scheduled")
    }
}

fn parse_services_json(bytes: &[u8]) -> Result<Vec<ServiceItem>, String> {
    let mut items: Vec<ServiceItem> = serde_json::from_slice(bytes).map_err(|e| format!("could not read services: {e}"))?;
    items.sort_by(|a, b| b.is_running().cmp(&a.is_running()).then_with(|| a.name.cmp(&b.name)));
    Ok(items)
}

/// Query `brew services list --json` on a background thread.
pub fn fetch_services() -> Receiver<Result<Vec<ServiceItem>, String>> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let res = (|| {
            let brew = program().ok_or_else(|| "Homebrew is not installed".to_string())?;
            let out = Command::new(brew)
                .args(["services", "list", "--json"])
                .env("HOMEBREW_NO_AUTO_UPDATE", "1")
                .env("HOMEBREW_NO_ENV_HINTS", "1")
                .env("HOMEBREW_NO_COLOR", "1")
                .env("NONINTERACTIVE", "1")
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("could not run brew services: {e}"))?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                return Err(if err.is_empty() { "brew services failed".to_string() } else { err });
            }
            parse_services_json(&out.stdout)
        })();
        let _ = tx.send(res);
    });
    rx
}

/// Query `brew leaves` on a background thread.
pub fn fetch_leaves() -> Receiver<Result<Vec<String>, String>> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let res = (|| {
            let brew = program().ok_or_else(|| "Homebrew is not installed".to_string())?;
            let out = Command::new(brew)
                .arg("leaves")
                .env("HOMEBREW_NO_AUTO_UPDATE", "1")
                .env("HOMEBREW_NO_ENV_HINTS", "1")
                .env("HOMEBREW_NO_COLOR", "1")
                .env("NONINTERACTIVE", "1")
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("could not run brew leaves: {e}"))?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                return Err(if err.is_empty() { "brew leaves failed".to_string() } else { err });
            }
            let leaves: Vec<String> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(ToString::to_string)
                .collect();
            Ok(leaves)
        })();
        let _ = tx.send(res);
    });
    rx
}

// ---------------------------------------------------------------- jobs & terminal

/// Shell-quote one argument safely for display and Terminal.app execution.
pub fn shell_quote(arg: &str) -> String {
    if !arg.is_empty() && arg.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | '@' | '+' | ':' | '=')) {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

/// Format a `brew` invocation cleanly for display, clipboard copy, or Terminal.app.
pub fn format_command(args: &[String]) -> String {
    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push("brew".to_string());
    for arg in args {
        parts.push(shell_quote(arg));
    }
    parts.join(" ")
}

/// Open Terminal.app and run the exact `brew` command interactively (for sudo / `.pkg` casks).
pub fn run_in_terminal(args: &[String]) -> Result<(), String> {
    let brew = program().ok_or("Homebrew is not installed")?;
    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push(shell_quote(&brew.to_string_lossy()));
    for arg in args {
        parts.push(shell_quote(arg));
    }
    let shell_cmd = parts.join(" ");
    let escaped = shell_cmd.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!("tell application \"Terminal\"\nactivate\ndo script \"{escaped}\"\nend tell");
    let status = Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("could not open Terminal: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err("Terminal could not run the command".to_string())
    }
}

/// Specification for any background `brew` command.
#[derive(Clone, Debug)]
pub struct JobSpec {
    pub args: Vec<String>,
    pub doing_title: String,
    pub done_title: String,
    pub fail_title: String,
    pub show_output: bool,
    pub refresh_catalogue: bool,
    pub no_auto_update: bool,
    pub invalidates_services: bool,
    pub invalidates_outdated: bool,
}

impl JobSpec {
    pub fn display_command(&self) -> String {
        format_command(&self.args)
    }

    pub fn install(spec: &str, title: &str, cask: bool, extra_flags: &[String]) -> Self {
        let mut args = vec!["install".into()];
        if cask {
            args.push("--cask".into());
        }
        for flag in extra_flags {
            if flag.starts_with('-') && !flag.contains(char::is_whitespace) {
                args.push(flag.clone());
            }
        }
        args.push(spec.into());
        Self {
            args,
            doing_title: format!("Installing {title}…"),
            done_title: format!("Installed {title}"),
            fail_title: format!("Could not install {title}"),
            show_output: false,
            refresh_catalogue: false,
            no_auto_update: false,
            invalidates_services: true,
            invalidates_outdated: true,
        }
    }

    pub fn uninstall(token: &str, title: &str, cask: bool, zap: bool, force: bool) -> Self {
        let mut args = vec!["uninstall".into()];
        if cask {
            args.push("--cask".into());
            if zap {
                args.push("--zap".into());
            }
        }
        if force {
            args.push("--force".into());
        }
        args.push(token.into());
        let verb_doing = if zap { "Zapping" } else { "Uninstalling" };
        let verb_done = if zap { "Uninstalled & zapped" } else { "Uninstalled" };
        Self {
            args,
            doing_title: format!("{verb_doing} {title}…"),
            done_title: format!("{verb_done} {title}"),
            fail_title: format!("Could not uninstall {title}"),
            show_output: false,
            refresh_catalogue: false,
            no_auto_update: true,
            invalidates_services: true,
            invalidates_outdated: true,
        }
    }

    pub fn reinstall(token: &str, title: &str, cask: bool) -> Self {
        let mut args = vec!["reinstall".into()];
        if cask {
            args.push("--cask".into());
        }
        args.push(token.into());
        Self {
            args,
            doing_title: format!("Reinstalling {title}…"),
            done_title: format!("Reinstalled {title}"),
            fail_title: format!("Could not reinstall {title}"),
            show_output: false,
            refresh_catalogue: false,
            no_auto_update: false,
            invalidates_services: true,
            invalidates_outdated: true,
        }
    }

    pub fn upgrade(token: &str, title: &str, cask: bool, greedy: bool) -> Self {
        let mut args = vec!["upgrade".into()];
        if cask {
            args.push("--cask".into());
            if greedy {
                args.push("--greedy".into());
            }
        }
        args.push(token.into());
        Self {
            args,
            doing_title: format!("Upgrading {title}…"),
            done_title: format!("Upgraded {title}"),
            fail_title: format!("Could not upgrade {title}"),
            show_output: false,
            refresh_catalogue: false,
            no_auto_update: false,
            invalidates_services: true,
            invalidates_outdated: true,
        }
    }

    pub fn upgrade_all(filter: Filter, greedy: bool) -> Self {
        let mut args = vec!["upgrade".into()];
        match filter {
            Filter::Cask => args.push("--cask".into()),
            Filter::Formula => args.push("--formula".into()),
            Filter::All => {}
        }
        if greedy {
            args.push("--greedy".into());
        }
        let what = match filter {
            Filter::Cask => "all casks",
            Filter::Formula => "all formulae",
            Filter::All => "all packages",
        };
        Self {
            args,
            doing_title: format!("Upgrading {what}…"),
            done_title: format!("Upgraded {what}"),
            fail_title: format!("Could not upgrade {what}"),
            show_output: false,
            refresh_catalogue: false,
            no_auto_update: false,
            invalidates_services: true,
            invalidates_outdated: true,
        }
    }

    pub fn update() -> Self {
        Self {
            args: vec!["update".into()],
            doing_title: "Updating Homebrew…".into(),
            done_title: "Updated Homebrew".into(),
            fail_title: "Could not update Homebrew".into(),
            show_output: false,
            refresh_catalogue: true,
            no_auto_update: false,
            invalidates_services: false,
            invalidates_outdated: true,
        }
    }

    pub fn info(token: &str, title: &str, cask: bool) -> Self {
        let mut args = vec!["info".into()];
        if cask {
            args.push("--cask".into());
        }
        args.push(token.into());
        Self {
            args,
            doing_title: format!("Fetching info for {title}…"),
            done_title: format!("Info · {title}"),
            fail_title: format!("Could not get info for {title}"),
            show_output: true,
            refresh_catalogue: false,
            no_auto_update: true,
            invalidates_services: false,
            invalidates_outdated: false,
        }
    }

    pub fn pin(token: &str, title: &str, unpin: bool) -> Self {
        let verb = if unpin { "unpin" } else { "pin" };
        Self {
            args: vec![verb.into(), token.into()],
            doing_title: format!("{} {title}…", if unpin { "Unpinning" } else { "Pinning" }),
            done_title: format!("{} {title}", if unpin { "Unpinned" } else { "Pinned" }),
            fail_title: format!("Could not {verb} {title}"),
            show_output: false,
            refresh_catalogue: false,
            no_auto_update: true,
            invalidates_services: false,
            invalidates_outdated: true,
        }
    }

    pub fn tap(name: &str, untap: bool) -> Self {
        let verb = if untap { "untap" } else { "tap" };
        Self {
            args: vec![verb.into(), name.into()],
            doing_title: format!("{} {name}…", if untap { "Untapping" } else { "Tapping" }),
            done_title: format!("{} {name}", if untap { "Untapped" } else { "Tapped" }),
            fail_title: format!("Could not {verb} {name}"),
            show_output: false,
            refresh_catalogue: false,
            no_auto_update: true,
            invalidates_services: false,
            invalidates_outdated: false,
        }
    }

    pub fn service(action: ServiceAction, name: Option<&str>) -> Self {
        let mut args = vec!["services".into(), action.as_arg().into()];
        if let Some(name) = name {
            args.push(name.into());
        }
        let target = name.unwrap_or("services");
        Self {
            args,
            doing_title: format!("{} {target}…", action.doing()),
            done_title: format!("{} {target}", action.done()),
            fail_title: format!("Could not {} {target}", action.as_arg()),
            show_output: false,
            refresh_catalogue: false,
            no_auto_update: true,
            invalidates_services: true,
            invalidates_outdated: false,
        }
    }

    pub fn cleanup(token: Option<&str>, dry_run: bool) -> Self {
        let mut args = vec!["cleanup".into()];
        if dry_run {
            args.push("-n".into());
        }
        if let Some(t) = token {
            args.push(t.into());
        }
        let target = token.unwrap_or("Homebrew cache");
        Self {
            args,
            doing_title: if dry_run { format!("Previewing cleanup for {target}…") } else { format!("Cleaning up {target}…") },
            done_title: if dry_run { format!("Cleanup preview · {target}") } else { format!("Cleaned up {target}") },
            fail_title: format!("Could not clean up {target}"),
            show_output: dry_run,
            refresh_catalogue: false,
            no_auto_update: true,
            invalidates_services: false,
            invalidates_outdated: false,
        }
    }

    pub fn autoremove(dry_run: bool) -> Self {
        let mut args = vec!["autoremove".into()];
        if dry_run {
            args.push("-n".into());
        }
        Self {
            args,
            doing_title: if dry_run { "Checking unused dependencies…".into() } else { "Autoremoving unused dependencies…".into() },
            done_title: if dry_run { "Autoremove preview".into() } else { "Autoremoved unused dependencies".into() },
            fail_title: "Could not autoremove dependencies".into(),
            show_output: true,
            refresh_catalogue: false,
            no_auto_update: true,
            invalidates_services: true,
            invalidates_outdated: true,
        }
    }

    pub fn doctor() -> Self {
        Self {
            args: vec!["doctor".into()],
            doing_title: "Running brew doctor…".into(),
            done_title: "Homebrew doctor".into(),
            fail_title: "Homebrew doctor found issues".into(),
            show_output: true,
            refresh_catalogue: false,
            no_auto_update: true,
            invalidates_services: false,
            invalidates_outdated: false,
        }
    }

    pub fn deps(token: &str, title: &str, cask: bool) -> Self {
        let mut args = vec!["deps".into(), "--tree".into()];
        if cask {
            args.push("--cask".into());
        }
        args.push(token.into());
        Self {
            args,
            doing_title: format!("Checking dependencies for {title}…"),
            done_title: format!("Dependencies · {title}"),
            fail_title: format!("Could not check dependencies for {title}"),
            show_output: true,
            refresh_catalogue: false,
            no_auto_update: true,
            invalidates_services: false,
            invalidates_outdated: false,
        }
    }

    pub fn uses(token: &str, title: &str) -> Self {
        Self {
            args: vec!["uses".into(), "--installed".into(), token.into()],
            doing_title: format!("Checking dependents of {title}…"),
            done_title: format!("Installed dependents · {title}"),
            fail_title: format!("Could not check dependents of {title}"),
            show_output: true,
            refresh_catalogue: false,
            no_auto_update: true,
            invalidates_services: false,
            invalidates_outdated: false,
        }
    }

    pub fn config() -> Self {
        Self {
            args: vec!["config".into()],
            doing_title: "Reading Homebrew config…".into(),
            done_title: "Homebrew config".into(),
            fail_title: "Could not read Homebrew config".into(),
            show_output: true,
            refresh_catalogue: false,
            no_auto_update: true,
            invalidates_services: false,
            invalidates_outdated: false,
        }
    }

    pub fn passthrough(args: Vec<String>) -> Self {
        let cmd = format_command(&args);
        Self {
            args,
            doing_title: format!("Running {cmd}…"),
            done_title: cmd.clone(),
            fail_title: format!("Failed · {cmd}"),
            show_output: true,
            refresh_catalogue: false,
            no_auto_update: true,
            invalidates_services: true,
            invalidates_outdated: true,
        }
    }
}

/// One `brew` command running in the background.
/// It is not stopped when the panel closes: a half-finished install is worse
/// than one that completes unseen. Users can explicitly cancel it from the panel.
pub struct Job {
    pub spec: JobSpec,
    last: Arc<Mutex<String>>,
    output: Arc<Mutex<String>>,
    needs_sudo: Arc<AtomicBool>,
    child_pid: Arc<AtomicU32>,
    cancelled: Arc<AtomicBool>,
    rx: Receiver<bool>,
}

impl Job {
    /// The latest line `brew` printed.
    pub fn last_line(&self) -> String {
        self.last.lock().map(|l| l.clone()).unwrap_or_default()
    }

    /// Full captured output (capped at 64 KB).
    pub fn output(&self) -> String {
        self.output.lock().map(|o| o.clone()).unwrap_or_default()
    }

    /// Whether the failure looked like a sudo / interactive password requirement.
    pub fn needs_sudo(&self) -> bool {
        self.needs_sudo.load(Ordering::Relaxed)
    }

    pub fn was_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    /// Ask the running `brew` process to terminate.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        let pid = self.child_pid.load(Ordering::Relaxed);
        if pid != 0 {
            let _ = Command::new("/bin/kill")
                .args(["-TERM", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    /// `Some(succeeded)` once `brew` has finished.
    pub fn finished(&self) -> Option<bool> {
        match self.rx.try_recv() {
            Ok(ok) => Some(ok),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(false),
        }
    }
}

/// Only http and https addresses are ever opened.
pub fn web_address(url: &str) -> bool {
    (url.starts_with("https://") || url.starts_with("http://")) && !url.contains(char::is_whitespace)
}

fn validate_args(args: &[String]) -> Result<(), String> {
    if args.is_empty() {
        return Err("no brew command provided".into());
    }
    if args.iter().any(|a| a.is_empty() || a.contains('\0')) {
        return Err("invalid brew argument".into());
    }
    // For single-package verbs, sanity check the package/tap operand.
    match args[0].as_str() {
        "install" | "uninstall" | "reinstall" | "pin" | "unpin" => {
            for arg in &args[1..] {
                if !arg.starts_with('-') && !valid_spec(arg) {
                    return Err(format!("{arg:?} is not a valid package name"));
                }
            }
        }
        "tap" | "untap" => {
            for arg in &args[1..] {
                if !arg.starts_with('-') && !valid_tap(arg) {
                    return Err(format!("{arg:?} is not a valid tap (expected user/repo)"));
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn append_bounded(buf: &Arc<Mutex<String>>, line: &str) {
    if let Ok(mut out) = buf.lock()
        && out.len() < MAX_OUTPUT_BYTES
    {
        if !out.is_empty() {
            out.push('\n');
        }
        let remaining = MAX_OUTPUT_BYTES - out.len();
        if line.len() <= remaining {
            out.push_str(line);
        } else {
            let cut = line.floor_char_boundary(remaining);
            out.push_str(&line[..cut]);
        }
    }
}

pub fn start(spec: JobSpec) -> Result<Job, String> {
    let brew = program().ok_or("Homebrew is not installed")?;
    validate_args(&spec.args)?;

    let mut command = Command::new(brew);
    command.args(&spec.args);
    if spec.no_auto_update {
        command.env("HOMEBREW_NO_AUTO_UPDATE", "1");
    }
    // No terminal: a step that would ask for a password fails instead of hanging.
    let mut child = command
        .env("NONINTERACTIVE", "1")
        .env("HOMEBREW_NO_ENV_HINTS", "1")
        .env("HOMEBREW_NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not run brew: {e}"))?;

    let child_pid = Arc::new(AtomicU32::new(child.id()));
    let last = Arc::new(Mutex::new(String::new()));
    let output = Arc::new(Mutex::new(String::new()));
    let needs_sudo = Arc::new(AtomicBool::new(false));
    let cancelled = Arc::new(AtomicBool::new(false));
    let (tx, rx) = channel();
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());

    let note = |last: &Arc<Mutex<String>>, line: &str| {
        let cleaned = line.trim().trim_start_matches("==> ").to_string();
        if !cleaned.is_empty()
            && let Ok(mut slot) = last.lock()
        {
            *slot = cleaned;
        }
    };

    // Errors are what matter when it fails, so stderr is kept apart and wins.
    let errors = Arc::new(Mutex::new(String::new()));
    if let Some(stderr) = stderr {
        let errors = errors.clone();
        let output = output.clone();
        let needs_sudo = needs_sudo.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                append_bounded(&output, &line);
                let lower = line.to_ascii_lowercase();
                if lower.contains("sudo:")
                    || lower.contains("a password is required")
                    || lower.contains("terminal is required")
                    || lower.contains("noninteractive")
                {
                    needs_sudo.store(true, Ordering::Relaxed);
                }
                if line.trim_start().starts_with("Error")
                    || line.trim_start().starts_with("Warning")
                    || line.trim_start().starts_with("sudo")
                {
                    note(&errors, &line);
                }
            }
        });
    }

    let for_thread = last.clone();
    let out_thread = output.clone();
    let pid_thread = child_pid.clone();
    std::thread::spawn(move || {
        if let Some(stdout) = stdout {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                append_bounded(&out_thread, &line);
                note(&for_thread, &line);
            }
        }
        let ok = child.wait().is_ok_and(|status| status.success());
        pid_thread.store(0, Ordering::Relaxed);
        if !ok {
            let error = errors.lock().map(|e| e.clone()).unwrap_or_default();
            if !error.is_empty()
                && let Ok(mut slot) = for_thread.lock()
            {
                *slot = error;
            }
        }
        let _ = tx.send(ok);
    });

    Ok(Job { spec, last, output, needs_sudo, child_pid, cancelled, rx })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brew_is_a_keyword_and_brewery_is_not() {
        assert_eq!(keyword("brew").as_deref(), Some(""));
        assert_eq!(keyword("  Brew  ripgrep ").as_deref(), Some("ripgrep"));
        assert_eq!(keyword("brew visual studio").as_deref(), Some("visual studio"));
        assert_eq!(keyword("brewery"), None);
        assert_eq!(keyword("homebrew"), None);
    }

    #[test]
    fn only_package_names_and_taps_pass_validation() {
        for ok in ["ripgrep", "node@20", "visual-studio-code", "gtk+3", "python@3.13", "blackkspydo/tap/rusty-spotlight"] {
            assert!(valid_spec(ok), "{ok}");
        }
        for bad in ["", "--force", "-v", "a b", "x;rm -rf /", "$(id)", "a/b"] {
            assert!(!valid_spec(bad), "{bad}");
        }
        assert!(web_address("https://git-scm.com") && web_address("http://x.test/a"));
        for bad in ["file:///etc/passwd", "javascript:alert(1)", "", "https://a b", "ssh://host"] {
            assert!(!web_address(bad), "{bad}");
        }
        assert_eq!(JobSpec::install("iterm2", "iTerm2", true, &[]).display_command(), "brew install --cask iterm2");
        assert_eq!(JobSpec::uninstall("slack", "Slack", true, true, false).display_command(), "brew uninstall --cask --zap slack");
        assert_eq!(JobSpec::upgrade("git", "git", false, false).display_command(), "brew upgrade git");
        assert_eq!(JobSpec::service(ServiceAction::Restart, Some("postgresql@17")).display_command(), "brew services restart postgresql@17");
    }

    #[test]
    fn shell_quoting_escapes_unsafe_characters() {
        assert_eq!(shell_quote("ripgrep"), "ripgrep");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn parses_outdated_and_services_json() {
        let outdated = br#"{"formulae":[{"name":"git","installed_versions":["2.49"],"current_version":"2.50","pinned":false}],"casks":[{"name":"iterm2","installed_versions":["3.5.0"],"current_version":"3.5.1","pinned":false}]}"#;
        let items = parse_outdated_json(outdated).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!((items[0].name.as_str(), items[0].cask), ("git", false));
        assert_eq!((items[1].name.as_str(), items[1].cask), ("iterm2", true));

        let services = br#"[{"name":"redis","status":"none","user":null,"file":null},{"name":"postgresql@17","status":"started","user":"spydo","file":"/opt/homebrew/opt/postgresql@17/plist"}]"#;
        let list = parse_services_json(services).unwrap();
        assert_eq!(list[0].name, "postgresql@17");
        assert!(list[0].is_running());
        assert_eq!(list[1].name, "redis");
        assert!(!list[1].is_running());
    }

    #[test]
    fn install_counts_are_read_and_options_added_up() {
        let json = br#"{"items":[{"number":1,"formula":"gh","count":"333,609"},{"number":2,"formula":"node --HEAD","count":"10"},{"number":3,"formula":"node","count":"246,376"},{"number":4,"cask":"codex","count":"5"}]}"#;
        let map = counts(json);
        assert_eq!((map["gh"], map["node"], map["codex"]), (333_609, 246_386, 5));
        assert!(counts(b"not json").is_empty());
    }

    #[test]
    fn the_catalogue_shapes_parse() {
        let f: Vec<Formula> = serde_json::from_str(r#"[{"name":"git","desc":"VCS","homepage":"https://git-scm.com","versions":{"stable":"2.50","head":"HEAD"},"disabled":false,"extra":[1,2]},{"name":"old","desc":null,"homepage":null,"versions":null,"disabled":true}]"#).unwrap();
        assert_eq!((f[0].name.as_str(), f[0].versions.as_ref().unwrap().stable.as_deref(), f[1].disabled), ("git", Some("2.50"), true));
        let c: Vec<Cask> = serde_json::from_str(r#"[{"token":"0-ad","name":["0 A.D."],"desc":"Game","homepage":"https://play0ad.com/","version":"0.28.0","artifacts":[]}]"#).unwrap();
        assert_eq!((c[0].token.as_str(), c[0].name[0].as_str(), c[0].disabled), ("0-ad", "0 A.D.", false));
    }
}
