//! Homebrew package search: an index of formulae and casks, and a ranking
//! that weighs how well a package matches the query against how many people
//! install it. No I/O here; the shell fetches and stores the index.

use crate::text::fold;

/// One formula or cask.
#[derive(Clone, Debug, PartialEq)]
pub struct Package {
    /// What `brew install` takes: `ripgrep`, `visual-studio-code`.
    pub token: String,
    /// A cask's display name ("Visual Studio Code"); empty for a formula.
    pub name: String,
    pub desc: String,
    pub homepage: String,
    pub version: String,
    pub cask: bool,
    /// Installs over the last 30 days, from Homebrew's public analytics.
    pub installs: u64,
    /// The folded text the search runs on, built once.
    folded: Folded,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Folded {
    token: String,
    name: String,
    desc: String,
}

impl Package {
    pub fn new(token: &str, name: &str, desc: &str, homepage: &str, version: &str, cask: bool, installs: u64) -> Self {
        Self {
            token: token.to_string(),
            name: name.to_string(),
            desc: desc.to_string(),
            homepage: homepage.to_string(),
            version: version.to_string(),
            cask,
            installs,
            folded: Folded { token: fold(token), name: fold(name), desc: fold(desc) },
        }
    }

    /// What to call it in a list: a cask's display name, else the token.
    pub fn title(&self) -> &str {
        if self.name.is_empty() { &self.token } else { &self.name }
    }

    /// One line of the index file. Tabs and newlines in the text become spaces.
    pub fn to_line(&self) -> String {
        let clean = |s: &str| s.replace(['\t', '\n', '\r'], " ");
        format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}",
            if self.cask { 'c' } else { 'f' },
            clean(&self.token),
            clean(&self.name),
            clean(&self.desc),
            clean(&self.homepage),
            clean(&self.version),
            self.installs
        )
    }

    fn from_line(line: &str) -> Option<Self> {
        let f: Vec<&str> = line.split('\t').collect();
        let [kind, token, name, desc, homepage, version, installs] = f.as_slice() else { return None };
        if token.is_empty() {
            return None;
        }
        Some(Self::new(token, name, desc, homepage, version, *kind == "c", installs.parse().unwrap_or(0)))
    }
}

/// Read an index file; lines that do not parse are skipped.
pub fn parse_index(text: &str) -> Vec<Package> {
    text.lines().filter_map(Package::from_line).collect()
}

/// A count as Homebrew's analytics write it: `"333,609"`.
pub fn parse_count(text: &str) -> u64 {
    text.chars().filter(char::is_ascii_digit).collect::<String>().parse().unwrap_or(0)
}

/// How well one query word matches one package, 0 when it does not.
fn word_relevance(word: &str, p: &Folded) -> u32 {
    let starts_a_word = |text: &str, separators: &[char]| {
        text.split(|c: char| separators.contains(&c)).skip(1).any(|part| part.starts_with(word))
    };
    if p.token == word || p.name == word {
        100
    } else if p.token.starts_with(word) || p.name.starts_with(word) {
        75
    } else if starts_a_word(&p.token, &['-', '@', '_', '.']) || starts_a_word(&p.name, &[' ', '-']) {
        // Nearly as good as the name starting with it: "chrome" should find
        // google-chrome ahead of a little-used chrome-something.
        68
    } else if p.token.contains(word) || p.name.contains(word) {
        45
    } else if p.desc.contains(word) && p.desc.split(|c: char| !c.is_alphanumeric()).any(|part| part.starts_with(word)) {
        25
    } else {
        0
    }
}

/// Relevance first, popularity second: every query word must match, the
/// weakest word sets the tier, and installs lift a package by at most one tier.
fn score(words: &[&str], whole: &str, p: &Package) -> Option<f64> {
    let mut tier = u32::MAX;
    for word in words {
        match word_relevance(word, &p.folded) {
            0 => return None,
            r => tier = tier.min(r),
        }
    }
    // The whole query naming the package beats any single-word match.
    if p.folded.token == whole || p.folded.name == whole {
        tier = 120;
    }
    // 10 installs → 5, 1,000 → 15, 100,000 → 25: a far more popular package
    // rises above a slightly better match, but never above an exact one.
    let popularity = ((p.installs as f64 + 1.0).log10() * 5.0).min(30.0);
    Some(tier as f64 + popularity)
}

/// Filter packages by type (`--formula` or `--cask`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Filter {
    #[default]
    All,
    Formula,
    Cask,
}

impl Filter {
    pub fn matches(self, cask: bool) -> bool {
        match self {
            Filter::All => true,
            Filter::Formula => !cask,
            Filter::Cask => cask,
        }
    }
}

/// Actions supported by `brew services`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceAction {
    Start,
    Stop,
    Restart,
    Run,
    Cleanup,
}

impl ServiceAction {
    pub fn as_arg(self) -> &'static str {
        match self {
            ServiceAction::Start => "start",
            ServiceAction::Stop => "stop",
            ServiceAction::Restart => "restart",
            ServiceAction::Run => "run",
            ServiceAction::Cleanup => "cleanup",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ServiceAction::Start => "Start",
            ServiceAction::Stop => "Stop",
            ServiceAction::Restart => "Restart",
            ServiceAction::Run => "Run",
            ServiceAction::Cleanup => "Cleanup",
        }
    }

    pub fn doing(self) -> &'static str {
        match self {
            ServiceAction::Start => "Starting",
            ServiceAction::Stop => "Stopping",
            ServiceAction::Restart => "Restarting",
            ServiceAction::Run => "Running",
            ServiceAction::Cleanup => "Cleaning up",
        }
    }

    pub fn done(self) -> &'static str {
        match self {
            ServiceAction::Start => "Started",
            ServiceAction::Stop => "Stopped",
            ServiceAction::Restart => "Restarted",
            ServiceAction::Run => "Started",
            ServiceAction::Cleanup => "Cleaned up",
        }
    }
}

/// What the user asked for after `brew` (or directly in Homebrew shortcut mode).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// Empty query: quick-action dashboard + popular packages.
    Home,
    /// Package search (`brew ripgrep`, `brew --cask docker`, `brew cask firefox`, `brew search git`).
    Search { query: String, filter: Filter },
    /// `brew install [--cask|--formula] [flags...] <query>`
    Install { query: String, filter: Filter, extra_flags: Vec<String> },
    /// `brew uninstall [--cask|--formula] [--zap] [--force] [query]`
    Uninstall { query: String, filter: Filter, zap: bool, force: bool },
    /// `brew reinstall [--cask|--formula] [query]`
    Reinstall { query: String, filter: Filter },
    /// `brew upgrade [--cask|--formula] [--greedy] [query]`
    Upgrade { query: String, filter: Filter, greedy: bool },
    /// `brew update`
    Update,
    /// `brew list [--cask|--formula] [query]` (aliases: `ls`, `installed`)
    List { query: String, filter: Filter },
    /// `brew outdated [--cask|--formula] [--greedy] [query]`
    Outdated { query: String, filter: Filter, greedy: bool },
    /// `brew info [--cask|--formula] [query]`
    Info { query: String, filter: Filter },
    /// `brew services [start|stop|restart|run|cleanup] [query]`
    Services { action: Option<ServiceAction>, query: String },
    /// `brew tap [user/repo]`
    Tap { query: String },
    /// `brew untap [user/repo]`
    Untap { query: String },
    /// `brew pin [query]`
    Pin { query: String },
    /// `brew unpin [query]`
    Unpin { query: String },
    /// `brew leaves [query]`
    Leaves { query: String },
    /// `brew cleanup [-n|--dry-run] [query]`
    Cleanup { query: String, dry_run: bool },
    /// `brew autoremove [-n|--dry-run]`
    Autoremove { dry_run: bool },
    /// `brew doctor`
    Doctor,
    /// `brew deps [query]`
    Deps { query: String },
    /// `brew uses [query]`
    Uses { query: String },
    /// `brew config`
    Config,
    /// `brew run <args...>` or another recognized brew CLI subcommand (`link`, `unlink`, `fetch`, `cat`, `log`, `missing`, `bundle`, etc.).
    Passthrough { args: Vec<String> },
}

/// A discoverable brew subcommand shown on the dashboard or when its prefix is typed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommandHint {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub title: &'static str,
    pub subtitle: &'static str,
    /// Text placed after `brew ` when selected (empty if directly executed without navigating).
    pub fill: &'static str,
    pub symbol: &'static str,
    /// Whether this command appears on the empty `brew` dashboard.
    pub on_home: bool,
}

pub const COMMAND_HINTS: &[CommandHint] = &[
    CommandHint {
        name: "list",
        aliases: &["ls", "installed"],
        title: "Installed Packages",
        subtitle: "Browse, upgrade, or uninstall your formulae and casks",
        fill: "list ",
        symbol: "list.bullet",
        on_home: true,
    },
    CommandHint {
        name: "outdated",
        aliases: &[],
        title: "Outdated Packages",
        subtitle: "Check for available formula and cask updates",
        fill: "outdated",
        symbol: "arrow.up.circle",
        on_home: true,
    },
    CommandHint {
        name: "upgrade",
        aliases: &[],
        title: "Upgrade All Packages",
        subtitle: "brew upgrade · update all outdated formulae and casks",
        fill: "upgrade",
        symbol: "arrow.up.circle.fill",
        on_home: true,
    },
    CommandHint {
        name: "uninstall",
        aliases: &["remove", "rm"],
        title: "Uninstall Package",
        subtitle: "Remove an installed formula or cask",
        fill: "uninstall ",
        symbol: "trash",
        on_home: true,
    },
    CommandHint {
        name: "update",
        aliases: &[],
        title: "Update Homebrew",
        subtitle: "brew update · fetch latest formulae, casks, and catalogue",
        fill: "update",
        symbol: "arrow.triangle.2.circlepath",
        on_home: true,
    },
    CommandHint {
        name: "services",
        aliases: &[],
        title: "Services",
        subtitle: "Start, stop, and restart Homebrew background services",
        fill: "services",
        symbol: "gearshape.2",
        on_home: true,
    },
    CommandHint {
        name: "cleanup",
        aliases: &[],
        title: "Cleanup Cache & Old Versions",
        subtitle: "brew cleanup · free disk space from stale downloads",
        fill: "cleanup",
        symbol: "sparkles",
        on_home: true,
    },
    CommandHint {
        name: "autoremove",
        aliases: &[],
        title: "Autoremove Unused Dependencies",
        subtitle: "brew autoremove · uninstall formulae no longer needed",
        fill: "autoremove",
        symbol: "minus.circle",
        on_home: true,
    },
    CommandHint {
        name: "doctor",
        aliases: &[],
        title: "Homebrew Doctor",
        subtitle: "brew doctor · check your system for potential problems",
        fill: "doctor",
        symbol: "stethoscope",
        on_home: true,
    },
    CommandHint {
        name: "tap",
        aliases: &[],
        title: "Taps",
        subtitle: "List, add, or remove third-party Homebrew repositories",
        fill: "tap",
        symbol: "tray.and.arrow.down",
        on_home: true,
    },
    CommandHint {
        name: "install",
        aliases: &[],
        title: "Install Package",
        subtitle: "brew install [--cask] <name> · search or install from a tap",
        fill: "install ",
        symbol: "arrow.down.circle",
        on_home: false,
    },
    CommandHint {
        name: "cask",
        aliases: &["casks"],
        title: "Search Casks",
        subtitle: "Browse macOS desktop applications (casks) only",
        fill: "cask ",
        symbol: "macwindow",
        on_home: false,
    },
    CommandHint {
        name: "formula",
        aliases: &["formulae"],
        title: "Search Formulae",
        subtitle: "Browse command-line formulae only",
        fill: "formula ",
        symbol: "shippingbox",
        on_home: false,
    },
    CommandHint {
        name: "reinstall",
        aliases: &[],
        title: "Reinstall Package",
        subtitle: "Reinstall an installed formula or cask",
        fill: "reinstall ",
        symbol: "arrow.clockwise",
        on_home: false,
    },
    CommandHint {
        name: "info",
        aliases: &[],
        title: "Package Info",
        subtitle: "Inspect version, homepage, dependencies, and caveats",
        fill: "info ",
        symbol: "info.circle",
        on_home: false,
    },
    CommandHint {
        name: "leaves",
        aliases: &[],
        title: "Top-Level Formulae (Leaves)",
        subtitle: "Installed formulae not required by another formula",
        fill: "leaves",
        symbol: "leaf",
        on_home: false,
    },
    CommandHint {
        name: "pin",
        aliases: &[],
        title: "Pin Formula",
        subtitle: "Prevent a formula from being upgraded",
        fill: "pin ",
        symbol: "pin",
        on_home: false,
    },
    CommandHint {
        name: "unpin",
        aliases: &[],
        title: "Unpin Formula",
        subtitle: "Allow a pinned formula to be upgraded again",
        fill: "unpin ",
        symbol: "pin.slash",
        on_home: false,
    },
    CommandHint {
        name: "untap",
        aliases: &[],
        title: "Untap Repository",
        subtitle: "Remove a third-party Homebrew tap",
        fill: "untap ",
        symbol: "trash",
        on_home: false,
    },
    CommandHint {
        name: "deps",
        aliases: &[],
        title: "Package Dependencies",
        subtitle: "Show dependencies for a formula or cask",
        fill: "deps ",
        symbol: "list.bullet.indent",
        on_home: false,
    },
    CommandHint {
        name: "uses",
        aliases: &[],
        title: "Reverse Dependencies (Uses)",
        subtitle: "Show installed packages that depend on a formula",
        fill: "uses ",
        symbol: "arrow.turn.up.right",
        on_home: false,
    },
    CommandHint {
        name: "config",
        aliases: &[],
        title: "Homebrew Configuration",
        subtitle: "brew config · show Homebrew and system paths/versions",
        fill: "config",
        symbol: "wrench.and.screwdriver",
        on_home: false,
    },
];

/// Command suggestions whose name or alias starts with `word` (at least 2 chars).
pub fn matching_commands(word: &str, limit: usize) -> Vec<&'static CommandHint> {
    let w = word.trim().to_ascii_lowercase();
    if w.len() < 2 || w.contains(char::is_whitespace) {
        return Vec::new();
    }
    COMMAND_HINTS
        .iter()
        .filter(|h| h.name.starts_with(&w) || h.aliases.iter().any(|a| a.starts_with(&w)))
        .take(limit)
        .collect()
}

/// Known `brew` subcommands that we forward as `Command::Passthrough`.
const PASSTHROUGH_VERBS: &[&str] = &[
    "link",
    "unlink",
    "fetch",
    "desc",
    "cat",
    "log",
    "options",
    "missing",
    "bundle",
    "analytics",
    "postinstall",
    "migrate",
    "tap-info",
    "which-formula",
    "alias",
    "unalias",
    "trust",
    "untrust",
    "vulns",
    "home",
    "--version",
    "--prefix",
    "--cellar",
    "--caskroom",
    "--cache",
    "--repository",
];

/// Parse the text after `brew` (or the whole field in `Mode::Brew`).
pub fn parse_command(input: &str) -> Command {
    let tokens: Vec<&str> = input.split_whitespace().collect();
    if tokens.is_empty() {
        return Command::Home;
    }

    let first = tokens[0].to_ascii_lowercase();
    let rest = &tokens[1..];

    // Helper to split `--cask`/`--formula` flags from query terms.
    fn parse_filter_and_rest<'a>(args: &[&'a str]) -> (Filter, Vec<&'a str>) {
        let mut filter = Filter::All;
        let mut kept = Vec::new();
        for &arg in args {
            match arg {
                "--cask" | "--casks" => filter = Filter::Cask,
                "--formula" | "--formulae" => filter = Filter::Formula,
                other => kept.push(other),
            }
        }
        (filter, kept)
    }

    match first.as_str() {
        "install" => {
            let (filter, rem) = parse_filter_and_rest(rest);
            let mut extra_flags = Vec::new();
            let mut terms = Vec::new();
            for arg in rem {
                if arg.starts_with('-') {
                    extra_flags.push(arg.to_string());
                } else {
                    terms.push(arg);
                }
            }
            Command::Install { query: terms.join(" "), filter, extra_flags }
        }
        "i" | "add" if !rest.is_empty() => {
            let (filter, rem) = parse_filter_and_rest(rest);
            let mut extra_flags = Vec::new();
            let mut terms = Vec::new();
            for arg in rem {
                if arg.starts_with('-') {
                    extra_flags.push(arg.to_string());
                } else {
                    terms.push(arg);
                }
            }
            Command::Install { query: terms.join(" "), filter, extra_flags }
        }
        "uninstall" | "remove" | "rm" => {
            let (filter, rem) = parse_filter_and_rest(rest);
            let mut zap = false;
            let mut force = false;
            let mut terms = Vec::new();
            for arg in rem {
                match arg {
                    "--zap" => zap = true,
                    "--force" | "-f" => force = true,
                    other if other.starts_with('-') => {}
                    other => terms.push(other),
                }
            }
            Command::Uninstall { query: terms.join(" "), filter, zap, force }
        }
        "reinstall" => {
            let (filter, rem) = parse_filter_and_rest(rest);
            let terms: Vec<&str> = rem.into_iter().filter(|a| !a.starts_with('-')).collect();
            Command::Reinstall { query: terms.join(" "), filter }
        }
        "upgrade" => {
            let (filter, rem) = parse_filter_and_rest(rest);
            let mut greedy = false;
            let mut terms = Vec::new();
            for arg in rem {
                match arg {
                    "--greedy" | "-g" => greedy = true,
                    other if other.starts_with('-') => {}
                    other => terms.push(other),
                }
            }
            Command::Upgrade { query: terms.join(" "), filter, greedy }
        }
        "update" => Command::Update,
        "list" | "ls" | "installed" => {
            let (filter, rem) = parse_filter_and_rest(rest);
            let terms: Vec<&str> = rem.into_iter().filter(|a| !a.starts_with('-')).collect();
            Command::List { query: terms.join(" "), filter }
        }
        "outdated" => {
            let (filter, rem) = parse_filter_and_rest(rest);
            let mut greedy = false;
            let mut terms = Vec::new();
            for arg in rem {
                match arg {
                    "--greedy" | "-g" => greedy = true,
                    other if other.starts_with('-') => {}
                    other => terms.push(other),
                }
            }
            Command::Outdated { query: terms.join(" "), filter, greedy }
        }
        "info" => {
            let (filter, rem) = parse_filter_and_rest(rest);
            let terms: Vec<&str> = rem.into_iter().filter(|a| !a.starts_with('-')).collect();
            Command::Info { query: terms.join(" "), filter }
        }
        "services" | "service" => {
            let (action, terms) = match rest.first().map(|s| s.to_ascii_lowercase()).as_deref() {
                Some("start") => (Some(ServiceAction::Start), &rest[1..]),
                Some("stop") => (Some(ServiceAction::Stop), &rest[1..]),
                Some("restart") => (Some(ServiceAction::Restart), &rest[1..]),
                Some("run") => (Some(ServiceAction::Run), &rest[1..]),
                Some("cleanup") => (Some(ServiceAction::Cleanup), &rest[1..]),
                Some("list" | "ls") => (None, &rest[1..]),
                _ => (None, rest),
            };
            Command::Services { action, query: terms.join(" ") }
        }
        "tap" | "taps" => Command::Tap { query: rest.join(" ") },
        "untap" => Command::Untap { query: rest.join(" ") },
        "pin" => Command::Pin { query: rest.join(" ") },
        "unpin" => Command::Unpin { query: rest.join(" ") },
        "leaves" => Command::Leaves { query: rest.join(" ") },
        "cleanup" => {
            let mut dry_run = false;
            let mut terms = Vec::new();
            for &arg in rest {
                if matches!(arg, "-n" | "--dry-run") {
                    dry_run = true;
                } else if !arg.starts_with('-') {
                    terms.push(arg);
                }
            }
            Command::Cleanup { query: terms.join(" "), dry_run }
        }
        "autoremove" => {
            let dry_run = rest.iter().any(|&a| matches!(a, "-n" | "--dry-run"));
            Command::Autoremove { dry_run }
        }
        "doctor" => Command::Doctor,
        "deps" => Command::Deps { query: rest.iter().copied().filter(|a| !a.starts_with('-')).collect::<Vec<_>>().join(" ") },
        "uses" => Command::Uses { query: rest.iter().copied().filter(|a| !a.starts_with('-')).collect::<Vec<_>>().join(" ") },
        "config" => Command::Config,
        "cask" | "casks" => Command::Search { query: rest.join(" "), filter: Filter::Cask },
        "formula" | "formulae" => Command::Search { query: rest.join(" "), filter: Filter::Formula },
        "search" => {
            let (filter, rem) = parse_filter_and_rest(rest);
            let terms: Vec<&str> = rem.into_iter().filter(|a| !a.starts_with('-')).collect();
            Command::Search { query: terms.join(" "), filter }
        }
        "run" if !rest.is_empty() => Command::Passthrough { args: rest.iter().map(|s| (*s).to_string()).collect() },
        v if PASSTHROUGH_VERBS.contains(&v) => {
            let mut args = vec![first];
            args.extend(rest.iter().map(|s| (*s).to_string()));
            Command::Passthrough { args }
        }
        "--cask" | "--casks" => Command::Search { query: rest.join(" "), filter: Filter::Cask },
        "--formula" | "--formulae" => Command::Search { query: rest.join(" "), filter: Filter::Formula },
        _ => {
            let (filter, rem) = parse_filter_and_rest(&tokens);
            Command::Search { query: rem.join(" "), filter }
        }
    }
}

/// Only names Homebrew itself could have given: `ripgrep`, `node@20`, `gtk+3`.
pub fn valid_token(token: &str) -> bool {
    !token.is_empty()
        && !token.starts_with('-')
        && token.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@' | '+'))
}

/// A tap name like `blackkspydo/tap` or `homebrew/cask-fonts`.
pub fn valid_tap(tap: &str) -> bool {
    let mut parts = tap.split('/');
    let (Some(user), Some(repo), None) = (parts.next(), parts.next(), parts.next()) else { return false };
    !user.is_empty()
        && !repo.is_empty()
        && !user.starts_with('-')
        && !repo.starts_with('-')
        && !user.contains("..")
        && !repo.contains("..")
        && user.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && repo.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Either a plain package token (`ripgrep`) or a tap-qualified spec (`blackkspydo/tap/rusty-spotlight`).
pub fn valid_spec(spec: &str) -> bool {
    if valid_token(spec) {
        return true;
    }
    let parts: Vec<&str> = spec.split('/').collect();
    parts.len() == 3 && valid_tap(&format!("{}/{}", parts[0], parts[1])) && valid_token(parts[2])
}

/// Score arbitrary package metadata against `query` using the same rules as `search`.
pub fn score_text(query: &str, token: &str, name: &str, desc: &str) -> Option<f64> {
    let whole = fold(query);
    let whole = whole.trim();
    let words: Vec<&str> = whole.split(' ').filter(|w| !w.is_empty()).collect();
    if words.is_empty() {
        return Some(0.0);
    }
    let folded = Folded { token: fold(token), name: fold(name), desc: fold(desc) };
    let mut tier = u32::MAX;
    for word in &words {
        match word_relevance(word, &folded) {
            0 => return None,
            r => tier = tier.min(r),
        }
    }
    if folded.token == whole || folded.name == whole {
        tier = 120;
    }
    Some(tier as f64)
}

/// The best `limit` packages for `query`, as indexes into `packages`.
pub fn search(query: &str, packages: &[Package], limit: usize) -> Vec<usize> {
    search_filtered(query, packages, Filter::All, limit)
}

/// The best `limit` packages for `query` matching `filter`, as indexes into `packages`.
pub fn search_filtered(query: &str, packages: &[Package], filter: Filter, limit: usize) -> Vec<usize> {
    let whole = fold(query);
    let whole = whole.trim();
    let words: Vec<&str> = whole.split(' ').filter(|w| !w.is_empty()).collect();
    if words.is_empty() {
        return Vec::new();
    }
    let mut scored: Vec<(f64, usize)> = packages
        .iter()
        .enumerate()
        .filter(|(_, p)| filter.matches(p.cask))
        .filter_map(|(i, p)| score(&words, whole, p).map(|s| (s, i)))
        .collect();
    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| packages[a.1].token.len().cmp(&packages[b.1].token.len()))
            .then_with(|| packages[a.1].token.cmp(&packages[b.1].token))
    });
    scored.into_iter().take(limit).map(|(_, i)| i).collect()
}

/// The most installed packages, for when nothing has been typed yet.
pub fn popular(packages: &[Package], limit: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..packages.len()).collect();
    order.sort_by(|a, b| packages[*b].installs.cmp(&packages[*a].installs).then_with(|| packages[*a].token.cmp(&packages[*b].token)));
    order.truncate(limit);
    order
}

/// `1234567` → `1.2M`, `45300` → `45K`, `812` → `812`.
pub fn short_count(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=9_999 => format!("{:.1}K", n as f64 / 1000.0),
        10_000..=999_999 => format!("{:.0}K", n as f64 / 1000.0),
        _ => format!("{:.1}M", n as f64 / 1_000_000.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packages() -> Vec<Package> {
        vec![
            Package::new("git", "", "Distributed revision control system", "https://git-scm.com", "2.50", false, 134_583),
            Package::new("gh", "", "GitHub command-line tool", "https://cli.github.com", "2.60", false, 333_609),
            Package::new("git-lfs", "", "Git extension for versioning large files", "", "3.6", false, 30_000),
            Package::new("lazygit", "", "Simple terminal UI for git commands", "", "0.44", false, 25_000),
            Package::new("gitui", "", "Blazing fast terminal-ui for git written in rust", "", "0.26", false, 4_000),
            Package::new("legit", "", "Command-line interface for Git, optimized for workflow simplicity", "", "1.2", false, 12),
            Package::new("ripgrep", "", "Search tool like grep and The Silver Searcher", "", "14.1", false, 40_000),
            Package::new("visual-studio-code", "Microsoft Visual Studio Code", "Open-source code editor", "", "1.99", true, 60_000),
            Package::new("github", "GitHub Desktop", "Desktop client for GitHub repositories", "", "3.4", true, 9_000),
            Package::new("node", "", "Platform built on V8 to build network applications", "", "23", false, 246_376),
            Package::new("node@20", "", "Platform built on V8 to build network applications", "", "20", false, 20_000),
            Package::new("nodenv", "", "Manage multiple NodeJS versions", "", "1.5", false, 3_000),
        ]
    }

    fn found(query: &str) -> Vec<String> {
        let all = packages();
        search(query, &all, 8).into_iter().map(|i| all[i].token.clone()).collect()
    }

    #[test]
    fn an_exact_name_comes_first_however_popular_the_others_are() {
        assert_eq!(found("git")[0], "git");
        assert_eq!(found("node")[0], "node");
        // gh is installed far more than git, and is not what "git" names.
        assert!(!found("git").contains(&"gh".to_string()) || found("git").iter().position(|t| t == "gh") > Some(0));
    }

    #[test]
    fn a_prefix_beats_a_substring_and_popularity_orders_within_a_tier() {
        let order = found("git");
        let at = |t: &str| order.iter().position(|x| x == t).unwrap_or(99);
        // Prefix matches: git-lfs (30K), github cask (9K), gitui (4K).
        assert!(at("git-lfs") < at("gitui"), "{order:?}");
        // Substring matches rank below prefixes; lazygit (25K) above legit (12).
        assert!(at("gitui") < at("legit"), "{order:?}");
        assert!(at("lazygit") < at("legit"), "{order:?}");
    }

    #[test]
    fn far_more_installs_can_lift_a_weaker_match_one_tier() {
        // "lazygit" only contains "git" (45) but is installed 25,000 times
        // (+22); "gitui" starts with it (75) with 4,000 (+18). The prefix
        // still wins: popularity never jumps two tiers.
        let order = found("git");
        let at = |t: &str| order.iter().position(|x| x == t).unwrap();
        assert!(at("gitui") < at("lazygit"), "{order:?}");
    }

    #[test]
    fn casks_are_found_by_display_name_and_descriptions_are_searched_last() {
        assert_eq!(found("visual studio")[0], "visual-studio-code");
        assert_eq!(found("github desktop")[0], "github");
        assert_eq!(found("code")[0], "visual-studio-code");
        // Only the description mentions grep's rival.
        assert_eq!(found("silver searcher"), ["ripgrep"]);
        assert_eq!(found("revision control"), ["git"]);
        assert!(found("zzzz").is_empty());
        assert!(found("  ").is_empty());
    }

    #[test]
    fn a_much_used_package_beats_a_little_used_one_whose_name_starts_with_the_word() {
        let all = vec![
            Package::new("chrome-remote-desktop-host", "Chrome Remote Desktop", "Remote access", "", "1", true, 300),
            Package::new("google-chrome", "Google Chrome", "Web browser", "", "1", true, 38_332),
            Package::new("chrome-cli", "", "Control Google Chrome from the command-line", "", "1", false, 55),
        ];
        let order: Vec<&str> = search("chrome", &all, 8).into_iter().map(|i| all[i].token.as_str()).collect();
        assert_eq!(order, ["google-chrome", "chrome-remote-desktop-host", "chrome-cli"]);
    }

    #[test]
    fn every_word_must_match() {
        assert_eq!(found("git large"), ["git-lfs"]);
        assert!(found("git banana").is_empty());
    }

    #[test]
    fn versions_after_an_at_sign_match_as_words() {
        let order = found("node");
        assert_eq!(&order[..2], ["node", "node@20"]);
        assert_eq!(found("20"), ["node@20"]);
    }

    #[test]
    fn the_index_round_trips() {
        let all = packages();
        let text: String = all.iter().map(|p| p.to_line() + "\n").collect();
        assert_eq!(parse_index(&text), all);
        let odd = Package::new("x", "A\tB", "line\none", "", "1", true, 5);
        let back = parse_index(&odd.to_line());
        assert_eq!((back[0].name.as_str(), back[0].desc.as_str()), ("A B", "line one"));
        assert!(parse_index("garbage\n\tno token\n").is_empty());
    }

    #[test]
    fn counts_and_popular() {
        assert_eq!(parse_count("333,609"), 333_609);
        assert_eq!(parse_count(""), 0);
        assert_eq!((short_count(812), short_count(4_000), short_count(45_300), short_count(1_234_567)), ("812".into(), "4.0K".into(), "45K".into(), "1.2M".into()));
        let all = packages();
        let top: Vec<&str> = popular(&all, 3).into_iter().map(|i| all[i].token.as_str()).collect();
        assert_eq!(top, ["gh", "node", "git"]);
    }

    #[test]
    fn parses_all_brew_cli_subcommands_and_flags() {
        assert_eq!(parse_command(""), Command::Home);
        assert_eq!(parse_command("   "), Command::Home);
        assert_eq!(
            parse_command("ripgrep"),
            Command::Search { query: "ripgrep".into(), filter: Filter::All }
        );
        assert_eq!(
            parse_command("install --cask visual-studio-code"),
            Command::Install { query: "visual-studio-code".into(), filter: Filter::Cask, extra_flags: vec![] }
        );
        assert_eq!(
            parse_command("install --HEAD neovim"),
            Command::Install { query: "neovim".into(), filter: Filter::All, extra_flags: vec!["--HEAD".into()] }
        );
        assert_eq!(
            parse_command("i ripgrep"),
            Command::Install { query: "ripgrep".into(), filter: Filter::All, extra_flags: vec![] }
        );
        // Bare "i" stays a package search rather than jumping into empty install.
        assert_eq!(parse_command("i"), Command::Search { query: "i".into(), filter: Filter::All });
        assert_eq!(
            parse_command("uninstall --cask --zap slack"),
            Command::Uninstall { query: "slack".into(), filter: Filter::Cask, zap: true, force: false }
        );
        assert_eq!(
            parse_command("rm -f git"),
            Command::Uninstall { query: "git".into(), filter: Filter::All, zap: false, force: true }
        );
        assert_eq!(
            parse_command("reinstall --formula node"),
            Command::Reinstall { query: "node".into(), filter: Filter::Formula }
        );
        assert_eq!(
            parse_command("upgrade --greedy"),
            Command::Upgrade { query: String::new(), filter: Filter::All, greedy: true }
        );
        assert_eq!(parse_command("update"), Command::Update);
        assert_eq!(parse_command("ls --cask"), Command::List { query: String::new(), filter: Filter::Cask });
        assert_eq!(
            parse_command("installed chrome"),
            Command::List { query: "chrome".into(), filter: Filter::All }
        );
        assert_eq!(
            parse_command("outdated --greedy"),
            Command::Outdated { query: String::new(), filter: Filter::All, greedy: true }
        );
        assert_eq!(
            parse_command("info --cask firefox"),
            Command::Info { query: "firefox".into(), filter: Filter::Cask }
        );
        assert_eq!(
            parse_command("services restart postgres"),
            Command::Services { action: Some(ServiceAction::Restart), query: "postgres".into() }
        );
        assert_eq!(
            parse_command("services"),
            Command::Services { action: None, query: String::new() }
        );
        assert_eq!(parse_command("tap blackkspydo/tap"), Command::Tap { query: "blackkspydo/tap".into() });
        assert_eq!(parse_command("untap foo/bar"), Command::Untap { query: "foo/bar".into() });
        assert_eq!(parse_command("pin node"), Command::Pin { query: "node".into() });
        assert_eq!(parse_command("unpin node"), Command::Unpin { query: "node".into() });
        assert_eq!(parse_command("leaves"), Command::Leaves { query: String::new() });
        assert_eq!(parse_command("cleanup -n"), Command::Cleanup { query: String::new(), dry_run: true });
        assert_eq!(parse_command("autoremove --dry-run"), Command::Autoremove { dry_run: true });
        assert_eq!(parse_command("doctor"), Command::Doctor);
        assert_eq!(parse_command("deps git"), Command::Deps { query: "git".into() });
        assert_eq!(parse_command("uses openssl"), Command::Uses { query: "openssl".into() });
        assert_eq!(parse_command("config"), Command::Config);
        assert_eq!(parse_command("cask chrome"), Command::Search { query: "chrome".into(), filter: Filter::Cask });
        assert_eq!(parse_command("--cask chrome"), Command::Search { query: "chrome".into(), filter: Filter::Cask });
        assert_eq!(parse_command("search --formula git"), Command::Search { query: "git".into(), filter: Filter::Formula });
        assert_eq!(
            parse_command("run link --overwrite python"),
            Command::Passthrough { args: vec!["link".into(), "--overwrite".into(), "python".into()] }
        );
        assert_eq!(
            parse_command("link python"),
            Command::Passthrough { args: vec!["link".into(), "python".into()] }
        );
    }

    #[test]
    fn filtered_search_and_command_hints_and_specs() {
        let all = packages();
        let casks: Vec<&str> = search_filtered("git", &all, Filter::Cask, 10).into_iter().map(|i| all[i].token.as_str()).collect();
        assert_eq!(casks, ["github"]);
        let formulae: Vec<&str> = search_filtered("git", &all, Filter::Formula, 10).into_iter().map(|i| all[i].token.as_str()).collect();
        assert!(!formulae.contains(&"github") && formulae[0] == "git");

        assert!(matching_commands("u", 3).is_empty());
        let un: Vec<&str> = matching_commands("un", 5).into_iter().map(|h| h.name).collect();
        assert!(un.contains(&"uninstall") && un.contains(&"unpin") && un.contains(&"untap"));

        assert!(valid_tap("blackkspydo/tap"));
        assert!(!valid_tap("blackkspydo"));
        assert!(!valid_tap("a/b/c"));
        assert!(!valid_tap("../etc"));

        assert!(valid_spec("ripgrep"));
        assert!(valid_spec("blackkspydo/tap/rusty-spotlight"));
        assert!(!valid_spec("a/b"));
        assert!(!valid_spec("--force"));
        assert!(!valid_spec("x;rm -rf /"));
    }
}
