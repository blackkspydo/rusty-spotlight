//! Scripts: AppleScripts kept under an alias, and written with the help of an
//! assistant tool that is already installed (the ones Ask uses).
//!
//! They are made in Settings › Plugins › Scripts, in a conversation: each
//! message goes to the assistant with the script as it stands, and it either
//! writes the script (new, mended, or written again) or answers in words, as
//! when asked to review it. Nothing an assistant prints is run as it
//! arrives: a script is compiled, never run, before it is saved.
//! Saved scripts are files in `~/.config/rusty-spotlight/scripts`, one per
//! alias, and typing the alias in the launcher runs the file with `osascript`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const KEYWORD: &str = "script";
const EXTENSION: &str = "applescript";
const BUILTIN_KEYWORDS: &[&str] = &["script", "quit", "file", "folder", "clip", "brew"];

static CHECK_SEQ: AtomicU64 = AtomicU64::new(0);
static SAVE_SEQ: AtomicU64 = AtomicU64::new(0);
static LAST_FAILURE: Mutex<Option<(String, String)>> = Mutex::new(None);

/// `script …`: what follows the keyword, to list the saved scripts by.
pub fn keyword(query: &str) -> Option<&str> {
    let text = query.trim();
    let (word, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    word.eq_ignore_ascii_case(KEYWORD).then(|| rest.trim())
}

// ---------------------------------------------------------------- saved scripts

#[derive(Clone, Debug, PartialEq)]
pub struct Saved {
    pub alias: String,
    pub path: PathBuf,
    /// What it does, in a line: shown under the alias wherever it is listed.
    pub description: String,
    /// Its `-- icon:` line, when it has one: see `icon`.
    pub icon: Option<String>,
    /// Its `-- card:` line, when it has one: see `card`.
    pub card: Option<String>,
    /// Its `-- return: card` line: Return keeps its card open in a window
    /// rather than running it. See `keeps`.
    pub keep: bool,
}

pub fn folder() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join(".config/rusty-spotlight/scripts"))
}

/// The saved scripts, by alias.
pub fn list() -> Vec<Saved> {
    folder().map(|f| list_in(&f)).unwrap_or_default()
}

fn list_in(folder: &Path) -> Vec<Saved> {
    let Ok(entries) = std::fs::read_dir(folder) else { return Vec::new() };
    let mut saved: Vec<Saved> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == EXTENSION))
        .filter_map(|path| {
            let alias = alias(path.file_stem()?.to_str()?)?;
            let code = std::fs::read_to_string(&path).unwrap_or_default();
            Some(Saved { alias, path, description: description(&code), icon: icon(&code), card: card(&code), keep: keeps(&code) })
        })
        .collect();
    saved.sort_by(|a, b| a.alias.cmp(&b.alias));
    saved
}

/// What a script does, in a line: its opening comment (`-- Opens the
/// mail digest`), which is where the assistant is asked to say it. A
/// script without one is described by its first line that does something.
/// Leading `#!` shebang lines are skipped.
pub fn description(code: &str) -> String {
    let mut lines = code.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("#!") && !is_tag(l));
    let first = lines.clone().next().unwrap_or("");
    if let Some(comment) = first.strip_prefix("--").or_else(|| first.strip_prefix('#')) {
        let comment = comment.trim_start_matches(['-', '#']).trim();
        if !comment.is_empty() {
            return comment.to_string();
        }
    }
    let scaffolding = |l: &str| {
        let l = l.to_lowercase();
        l.starts_with("--") || l.starts_with('#') || l.starts_with("on run") || l.starts_with("use ") || l.starts_with("end")
    };
    lines.find(|l| !scaffolding(l)).unwrap_or(first).to_string()
}

/// The value of a `-- <key>: …` comment line, `key` being `icon`, `card` or
/// `return`.
fn tag_line<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let comment = line.trim().strip_prefix("--")?.trim();
    let n = key.len();
    let named = comment.get(..n).is_some_and(|k| k.eq_ignore_ascii_case(key)) && comment[n..].starts_with(':');
    let value = named.then(|| comment[n + 1..].trim())?;
    (!value.is_empty()).then_some(value)
}

/// Whether a comment line sets something rather than describing the script.
fn is_tag(line: &str) -> bool {
    ["icon", "card", "return"].iter().any(|key| tag_line(line, key).is_some())
}

fn tag(code: &str, key: &str) -> Option<String> {
    code.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .skip_while(|l| l.starts_with("#!"))
        .take_while(|l| l.starts_with("--"))
        .find_map(|l| tag_line(l, key))
        .map(str::to_string)
}

/// The icon a script asks for, in a comment among its opening ones:
/// `-- icon: Google Chrome` (that app's icon), `-- icon: creditcard` (an
/// SF Symbol), or `-- icon: ~/Pictures/digest.png` (a picture).
pub fn icon(code: &str) -> Option<String> {
    tag(code, "icon")
}

/// Where a script's card comes from, from `-- card: https://…` (an
/// address) or `-- card: disk.sh` (a card program) among its opening
/// comments: see `cards`.
pub fn card(code: &str) -> Option<String> {
    tag(code, "card")
}

/// What an `icon:` value names.
#[derive(Debug, PartialEq)]
pub enum Icon {
    /// An app, whose icon is used, or a picture file.
    File(PathBuf),
    /// An SF Symbol, if there is one by that name.
    Symbol(String),
}

pub fn icon_named(value: &str) -> Icon {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    if let Some(rest) = value.strip_prefix("~/") {
        return Icon::File(home.join(rest));
    }
    if value.starts_with('/') {
        return Icon::File(PathBuf::from(value));
    }
    let app = format!("{}.app", value.trim_end_matches(".app"));
    let folders = [
        PathBuf::from("/Applications"),
        PathBuf::from("/System/Applications"),
        PathBuf::from("/System/Applications/Utilities"),
        PathBuf::from("/Applications/Utilities"),
        home.join("Applications"),
    ];
    match folders.iter().map(|f| f.join(&app)).find(|p| p.exists()) {
        Some(path) => Icon::File(path),
        None => Icon::Symbol(value.to_string()),
    }
}

/// Whether `saved` is one the typed words ask for by what it does: every
/// word, three letters or more, is in its description.
pub fn described_by(saved: &Saved, typed: &str) -> bool {
    let description = saved.description.to_lowercase();
    let mut words = typed.split_whitespace().peekable();
    words.peek().is_some() && words.all(|word| word.chars().count() >= 3 && description.contains(&word.to_lowercase()))
}

/// An alias accepted when reading existing files from disk: one lower-case word
/// of letters, digits, `-` and `_`, at most 32 long. Legacy 1-character files
/// remain readable so they can be renamed or deleted.
pub fn alias(typed: &str) -> Option<String> {
    let alias = typed.trim().to_lowercase();
    let ok = !alias.is_empty()
        && alias.len() <= 32
        && alias != KEYWORD
        && alias.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    ok.then_some(alias)
}

/// Stricter alias validation for newly saved or renamed scripts: 2 to 32 chars
/// with at least one letter or digit, so it is always reachable in search and
/// never collapses to empty under `plain()`.
pub fn new_alias(typed: &str) -> Option<String> {
    let alias = alias(typed)?;
    let ok = alias.len() >= 2 && alias.chars().any(|c| c.is_ascii_alphanumeric());
    ok.then_some(alias)
}

/// Whether `alias` (ignoring `-` and `_`) shadows a built-in launcher keyword
/// like `quit`, `file`, `clip`, or `brew`.
pub fn shadows_keyword(alias: &str) -> Option<&'static str> {
    let normalized = plain(alias);
    BUILTIN_KEYWORDS.iter().copied().find(|kw| *kw == normalized)
}

/// Whether two aliases invoke the same command once `-` and `_` are ignored.
pub fn same_invocation(a: &str, b: &str) -> bool {
    let pa = plain(a);
    !pa.is_empty() && pa == plain(b)
}

pub fn save(alias: &str, code: &str) -> Result<PathBuf, String> {
    save_in(&folder().ok_or("no home folder")?, alias, code)
}

fn save_in(folder: &Path, typed: &str, code: &str) -> Result<PathBuf, String> {
    let alias = new_alias(typed).ok_or("an alias is 2–32 chars of letters, digits, - and _ (with at least one letter or digit)")?;
    std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    let path = folder.join(format!("{alias}.{EXTENSION}"));
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() {
            return Err(format!("{alias}.{EXTENSION} is a symlink and will not be overwritten"));
        }
    }
    let seq = SAVE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = folder.join(format!(".tmp-{alias}-{}-{seq}", std::process::id()));
    let write_res = (|| -> Result<(), String> {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp).map_err(|e| e.to_string())?;
        file.write_all(format!("{}\n", code.trim_end()).as_bytes()).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.to_string());
    }
    Ok(path)
}

pub fn read(saved: &Saved) -> Option<String> {
    std::fs::read_to_string(&saved.path).ok().map(|text| text.trim_end().to_string())
}

/// Move a saved script to the Trash, and its card program when no other script
/// references it.
pub fn delete(saved: &Saved) {
    crate::cards::move_to_trash(&saved.path);
    trash_card_if_unreferenced(saved.card.as_deref());
}

/// Move a card program to the Trash if no saved script currently references it.
pub fn trash_card_if_unreferenced(card: Option<&str>) {
    if let Some(name) = card_program(card) {
        if !list().iter().any(|other| other.card.as_deref() == card) {
            crate::cards::delete_program(&name);
        }
    }
}

/// Whether Return on the script keeps its card open in a window instead of
/// running it: `-- return: card` among its opening comments, on a script
/// that has a card. Running it is then one of its Command-K actions.
pub fn keeps(code: &str) -> bool {
    card(code).is_some() && tag(code, "return").is_some_and(|value| value.eq_ignore_ascii_case("card"))
}

/// The card program a `-- card:` line names, if it names one.
pub fn card_program(card: Option<&str>) -> Option<String> {
    match crate::cards::source(card?) {
        Some(crate::cards::Source::Program(name)) => Some(name),
        _ => None,
    }
}

/// Saved scripts other than `except_alias` that reference the same card source.
pub fn other_scripts_using_card(card: &str, except_alias: Option<&str>) -> Vec<String> {
    list()
        .into_iter()
        .filter(|s| s.card.as_deref() == Some(card) && except_alias != Some(s.alias.as_str()))
        .map(|s| s.alias)
        .collect()
}

// ---------------------------------------------------------------- what the assistant is asked

/// How many earlier messages go along with a new one.
const REMEMBERED: usize = 8;

/// What the assistant is sent for one message: how to answer, the script as
/// it stands, its card program (name and text) if it has one, the
/// conversation so far (`true` marks what the user said), and the message.
pub fn prompt(code: &str, program: Option<(&str, &str)>, earlier: &[(bool, String)], message: &str) -> String {
    let mut text = String::from(
        "You are helping someone make an AppleScript for their Mac, in a conversation inside Rusty Spotlight, a \
keyboard launcher. The script will be saved there under an alias: one lower-case word of letters, digits, - and _ \
(for example quitall). Typing the alias in the launcher and pressing Return runs the script with osascript; \
anything typed after the alias is passed to `on run argv` as one string, item 1 of argv, and there is no item \
when nothing was typed. So a script that needs a name or a value takes it from argv rather than asking in a \
dialog. The launcher lists the script by its alias with one line under it saying what it does, and that line is \
the script's first line: a comment such as `-- Opens the mail digest`, plain words, at most 60 characters, \
no alias in it. Every script you write starts with that comment; to change what the list shows, change it. \
A second comment line may set the icon shown beside it: `-- icon: Google Chrome` uses that app's icon, \
`-- icon: creditcard` an SF Symbol, `-- icon: ~/Pictures/x.png` a picture; add one naming the main app the \
script controls, and change it when asked for another icon. \
A script may also show a card under its row: a headline, a few figures and a line chart, drawn while the alias \
is typed, before Return. Add one only when they ask to see information in the launcher. The comment line \
`-- card: https://example.com/summary.json` names a web address that returns the card as JSON. \
`-- card: disk.sh` names a card program instead: a file you write that prints that JSON, for figures no \
address serves (a command's output, a file, an API that needs a key). The launcher runs the program by itself, \
with no arguments, whenever the row leads the list, at most once a minute, and stops it after 10 seconds; the \
script is not run for the card. Clicking the card keeps it open in a window of its own, brought up to date every \
five seconds; a further comment line `-- return: card` makes Return do that too, for a script that is mostly its \
card, and running the script is then one of its Command-K actions. So a card program only reads, never changes anything, is quick, and prints \
nothing but the JSON. It starts with a #! line; prefer /bin/sh or /bin/zsh with what every Mac has (curl, awk, \
sed, plutil, `osascript -l JavaScript`), and use python3 or jq only if they say they have it. Never write a \
password or key into it: read one from the keychain with `security find-generic-password -w -s NAME` and say \
how to store it. The JSON is one object, every part optional: \
{\"title\": headline figure, \"note\": a few words beside it, \"text\": one line under it, \"updated\": when, \
\"stats\": up to three of {\"label\", \"value\", \"note\", \"tone\": \"up\" or \"down\"}, \
\"chart\": {\"prefix\": put before axis figures, \"points\": how many points span it, \"labels\": along the \
bottom, \"band\": {\"low\": [numbers], \"high\": [numbers]}, \"series\": up to six of {\"name\", \"style\": \
\"main\", \"faint\", \"dashed\" or \"dotted\", \"values\": [numbers or null]}}}. Chart values are non-negative \
numbers. Everything but the chart's numbers is a string already worded for reading (\"1,204\", \"82%\"). \
Script Editor, exporting an app, and the Dock are not involved; never suggest them. If asked what to \
call it, suggest an alias of that form. Answer their newest message in one of two ways.\n\
1. If it asks for a script, or for a fix or change to the current one, reply with the whole script inside one \
fenced block that starts with ```applescript, and at most two plain sentences before it saying what you did. \
A fix or change keeps everything else in the current script as it is; a different task gets a new script. \
When the script has a card program that is new or changed, add a second fenced block after the script that \
starts with ```card and the file name from the card line (```card disk.sh), holding the whole program. \
The script must compile with osacompile on macOS. Prefer scripting the apps directly over pressing keys through \
System Events. Do not use `do shell script` unless the task cannot be done without it, and never ask for \
administrator privileges.\n\
2. If it asks a question, or asks for a review, reply concisely in at most twelve short lines (light Markdown such as \
**bold**, `inline code`, bullet lists, and ```sh blocks for terminal commands is fine, but do not wrap a script in \
```applescript unless changing the script). A review says: what the script does, step by step; which apps it controls; \
anything that deletes, overwrites, closes without saving, sends, or runs shell commands; what its card program reads \
and whether it changes anything; any mistake that would stop it working; and ends with one line, **SAFE TO RUN**, or \
**CHANGE FIRST** and what to change.\n\
Do not run tools or modify anything yourself.\n",
    );
    if code.trim().is_empty() {
        text.push_str("\nThere is no script yet.\n");
    } else {
        text.push_str(&format!("\nThe current script:\n```applescript\n{}\n```\n", code.trim()));
    }
    if let Some((name, program)) = program {
        text.push_str(&format!("\nIts card program:\n```card {name}\n{}\n```\n", program.trim()));
    }
    let from = earlier.len().saturating_sub(REMEMBERED);
    if !earlier[from..].is_empty() {
        text.push_str("\nThe conversation so far:\n");
        for (user, said) in &earlier[from..] {
            text.push_str(&format!("{}: {}\n", if *user { "They" } else { "You" }, said.trim()));
        }
    }
    text.push_str(&format!("\nTheir newest message: {message}"));
    text
}

/// Target character ceiling (~2,400–2,500 tokens) for Apple Intelligence's
/// ~4,096-token on-device context window, leaving headroom for the reply.
pub const APPLE_BUDGET_CHARS: usize = 9_600;

const COMPACT_INSTRUCTIONS: &str = "\
You write and review macOS AppleScripts for Rusty Spotlight, a keyboard launcher.
Rules:
- Scripts run via osascript under a short lowercase alias; arguments after the alias arrive in `on run argv` as `item 1 of argv` (check `count of argv`).
- Line 1 MUST be a short description comment (`-- Opens mail digest`, <= 60 chars).
- Optional line 2: `-- icon: App Name` or `-- icon: sf.symbol.name`.
- Script Editor, exporting apps, and the Dock are never involved.
- Prefer scripting apps directly over System Events keystrokes; avoid `do shell script` unless necessary; never request administrator privileges.
- Must compile cleanly with `osacompile`.
Reply format:
1. To write/edit a script: at most two short sentences, then the COMPLETE script inside ONE closed ```applescript fenced block. Preserve existing behavior on small edits.
2. For questions or reviews: concise bullets (<= 10 lines), no ```applescript block; reviews end with **SAFE TO RUN** or **CHANGE FIRST**.";

const COMPACT_CARD_ADDENDUM: &str = "\n\
Cards: `-- card: name.sh` runs a quick read-only script printing JSON \
{\"title\",\"note\",\"text\",\"updated\",\"stats\":[{\"label\",\"value\",\"note\",\"tone\"}]}. \
When writing/editing a card program, put it in a second closed ```card name.sh block.";

/// Strip fenced code blocks from a chat turn and cap its length for compact history.
fn compact_turn(text: &str) -> String {
    let mut out = String::new();
    let mut in_fence = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            if !in_fence {
                in_fence = true;
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str("[code omitted]");
            } else {
                in_fence = false;
            }
            continue;
        }
        if !in_fence {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(trimmed);
            }
        }
    }
    if out.chars().count() > 360 {
        out = out.chars().take(359).chain(['…']).collect();
    }
    out
}

/// Compact `(instructions, prompt)` tailored for Apple Intelligence's ~4,096-token
/// context window. Never silently truncates the active script: if the script and
/// message alone exceed the budget, returns `Err` advising the user to switch models.
pub fn prompt_compact(
    code: &str,
    program: Option<(&str, &str)>,
    earlier: &[(bool, String)],
    message: &str,
    include_history: bool,
) -> Result<(String, String), String> {
    let low_msg = message.to_lowercase();
    let card_related = card(code).is_some()
        || program.is_some()
        || low_msg.contains("card")
        || low_msg.contains("chart");

    let mut instructions = String::from(COMPACT_INSTRUCTIONS);
    if card_related {
        instructions.push_str(COMPACT_CARD_ADDENDUM);
    }

    let build_body = |with_history: bool| -> String {
        let mut body = String::new();
        if code.trim().is_empty() {
            body.push_str("Current script: (none yet)\n");
        } else {
            body.push_str(&format!("Current script:\n```applescript\n{}\n```\n", code.trim()));
        }
        if let Some((name, prog)) = program {
            body.push_str(&format!("\nCard program ({name}):\n```card {name}\n{}\n```\n", prog.trim()));
        }
        if with_history {
            let from = earlier.len().saturating_sub(2);
            let recent: Vec<(bool, String)> = earlier[from..]
                .iter()
                .map(|(u, s)| (*u, compact_turn(s)))
                .filter(|(_, s)| !s.is_empty())
                .collect();
            if !recent.is_empty() {
                body.push_str("\nRecent messages:\n");
                for (u, s) in recent {
                    body.push_str(&format!("{}: {s}\n", if u { "User" } else { "Assistant" }));
                }
            }
        }
        body.push_str(&format!("\nRequest: {message}"));
        body
    };

    let body = build_body(include_history);
    if instructions.len() + body.len() <= APPLE_BUDGET_CHARS {
        return Ok((instructions, body));
    }
    if include_history {
        let trimmed = build_body(false);
        if instructions.len() + trimmed.len() <= APPLE_BUDGET_CHARS {
            return Ok((instructions, trimmed));
        }
    }
    Err("This script is too long for Apple Intelligence’s ~4,000-token on-device window. Switch to Claude, Codex, or Grok in the model picker above the chat box.".to_string())
}

/// What an assistant printed, taken apart.
#[derive(Debug, Default, PartialEq)]
pub struct Reply {
    /// The script: the first closed ```applescript block (or bare ``` block if none is tagged).
    pub script: Option<String>,
    /// A card program, from a closed block opened with ```card <filename>.
    pub program: Option<(String, String)>,
    /// The words around them, including any non-script fenced blocks verbatim.
    pub said: String,
}

/// Parse fenced blocks line-by-line:
/// - Only a line whose trimmed text is ` ``` ` closes a fence (inline backticks inside code are preserved).
/// - Unclosed fences are treated as truncated and kept in `said` rather than replacing executable code.
/// - Explicit ` ```applescript ` blocks take precedence; bare ` ``` ` is only used as fallback if no
///   tagged `applescript` block appeared; other languages (`sh`, `json`, etc.) stay verbatim in `said`.
pub fn split(output: &str) -> Reply {
    let mut reply = Reply::default();
    let mut bare_script: Option<String> = None;
    let mut said_parts: Vec<String> = Vec::new();
    let mut prose: Vec<&str> = Vec::new();

    let flush_prose = |prose: &mut Vec<&str>, said_parts: &mut Vec<String>| {
        let joined = prose.join("\n");
        let trimmed = joined.trim();
        if !trimmed.is_empty() {
            said_parts.push(trimmed.to_string());
        }
        prose.clear();
    };

    let lines: Vec<&str> = output.trim().lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let trimmed_start = lines[i].trim_start();
        if let Some(after_ticks) = trimmed_start.strip_prefix("```") {
            let opening = after_ticks.trim();
            let start = i;
            i += 1;
            let mut body_lines: Vec<&str> = Vec::new();
            let mut closed = false;
            while i < lines.len() {
                if lines[i].trim() == "```" {
                    closed = true;
                    i += 1;
                    break;
                }
                body_lines.push(lines[i]);
                i += 1;
            }
            if !closed {
                // Truncated/unclosed fence: never overwrite executable code.
                for line in &lines[start..i] {
                    prose.push(line);
                }
                continue;
            }
            let code = body_lines.join("\n").trim().to_string();
            let mut words = opening.split_whitespace();
            let lang = words.next().unwrap_or("");
            if lang.eq_ignore_ascii_case("card") {
                flush_prose(&mut prose, &mut said_parts);
                let name = words.next().unwrap_or("");
                if reply.program.is_none() && !code.is_empty() && crate::cards::program_name(name) {
                    reply.program = Some((name.to_string(), code));
                }
            } else if lang.eq_ignore_ascii_case("applescript") {
                flush_prose(&mut prose, &mut said_parts);
                if reply.script.is_none() && !code.is_empty() {
                    reply.script = Some(code);
                }
            } else if lang.is_empty() {
                flush_prose(&mut prose, &mut said_parts);
                if bare_script.is_none() && !code.is_empty() {
                    bare_script = Some(code);
                }
            } else {
                // Non-AppleScript block (e.g. ```sh keychain setup): preserve verbatim in chat.
                for line in &lines[start..i] {
                    prose.push(line);
                }
            }
        } else {
            prose.push(lines[i]);
            i += 1;
        }
    }
    flush_prose(&mut prose, &mut said_parts);
    if reply.script.is_none() {
        reply.script = bare_script;
    }
    reply.said = said_parts.join("\n");
    reply
}

/// Things in a script worth saying before it is saved.
/// Comment lines are ignored and whitespace is collapsed before matching.
pub fn risks(code: &str) -> Vec<&'static str> {
    let text: String = code
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("--") && !l.starts_with('#'))
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("\n")
        .to_lowercase();
    let mut found = Vec::new();
    if text.contains("administrator privileges") {
        found.push("asks for your password");
    }
    if text.contains("do shell script") {
        found.push("runs shell commands");
    }
    if text.contains("do script") {
        found.push("runs terminal commands");
    }
    if text.contains("run script") || text.contains("load script") {
        found.push("runs another script");
    }
    if text.contains("do javascript") {
        found.push("runs JavaScript in a browser");
    }
    if text.contains("delete ") || text.contains("empty trash") || text.contains("empty the trash") {
        found.push("deletes things");
    }
    if text.contains("keystroke") || text.contains("key code") || text.contains("click ") {
        found.push("presses keys or clicks (needs Accessibility)");
    }
    if card_program(card(code).as_deref()).is_some() {
        found.push("has a card program, which runs whenever its row is shown");
    }
    found
}

// ---------------------------------------------------------------- checking and running

/// Compile `code` without running it, off the main thread. The receiver gets
/// `Ok` or the compiler's message.
pub fn check_in_background(code: &str) -> Receiver<Result<(), String>> {
    let (tx, rx) = channel();
    let code = code.to_string();
    std::thread::spawn(move || {
        let _ = tx.send(check(&code));
    });
    rx
}

fn check(code: &str) -> Result<(), String> {
    let seq = CHECK_SEQ.fetch_add(1, Ordering::Relaxed);
    let folder = std::env::temp_dir().join(format!("rusty-spotlight-check-{}-{seq}", std::process::id()));
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let source = folder.join("check.applescript");
    let compiled = folder.join("check.scpt");
    let result = (|| {
        std::fs::write(&source, code).map_err(|e| e.to_string())?;
        let mut child = Command::new("/usr/bin/osacompile")
            .arg("-o")
            .arg(&compiled)
            .arg(&source)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        // Compiling may wait on an app's dictionary; it is not waited for long.
        let started = Instant::now();
        loop {
            match child.try_wait().map_err(|e| e.to_string())? {
                Some(_) => break,
                None if started.elapsed() > Duration::from_secs(15) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("checking took too long".to_string());
                }
                None => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        let output = child.wait_with_output().map_err(|e| e.to_string())?;
        if output.status.success() {
            return Ok(());
        }
        Err(compiler_message(&String::from_utf8_lossy(&output.stderr)))
    })();
    let _ = std::fs::remove_dir_all(&folder);
    result
}

/// `…/check.applescript:3: error: Expected … (-2741)` as `line 3: Expected …`.
fn compiler_message(stderr: &str) -> String {
    let line = stderr.lines().find(|l| !l.trim().is_empty()).unwrap_or("does not compile").trim();
    let Some((before, message)) = line.split_once(": error: ") else { return line.to_string() };
    let message = message.rsplit_once(" (-").map(|(m, _)| m).unwrap_or(message);
    match before.rsplit_once(':').and_then(|(_, n)| n.parse::<u32>().ok()) {
        Some(n) => format!("line {n}: {message}"),
        None => message.to_string(),
    }
}

/// What was typed after `alias`, if `query` is the alias, alone or followed
/// by words: the words go to the script as its argument.
pub fn invocation<'a>(alias: &str, query: &'a str) -> Option<&'a str> {
    let text = query.trim();
    let (word, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let target = plain(alias);
    (!target.is_empty() && plain(word) == target).then(|| rest.trim())
}

/// An alias, or what was typed for one, as it is compared: lower case, with
/// the hyphens and underscores left out, so `maildig` finds `mail-digest`.
pub fn plain(text: &str) -> String {
    text.to_lowercase().chars().filter(|c| !matches!(c, '-' | '_')).collect()
}

/// Whether `typed` is the start of `alias`, hyphens and underscores aside.
pub fn alias_starts(alias: &str, typed: &str) -> bool {
    let typed = plain(typed.trim());
    !typed.is_empty() && plain(alias).starts_with(&typed)
}

/// An alias from whatever was typed in the alias field: lower case, with
/// spaces as hyphens. `None` if that still is not a valid new alias.
pub fn tidy_alias(typed: &str) -> Option<String> {
    new_alias(&typed.split_whitespace().collect::<Vec<_>>().join("-"))
}

/// Turn an `osascript` stderr string into a concise user-facing message, or
/// `None` when the user cancelled the script (`-128`).
fn runtime_error(stderr: &str) -> Option<String> {
    let first = stderr.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    if first.contains("(-128)") {
        return None;
    }
    if first.contains("(-1743)") || first.to_lowercase().contains("not authorized to send apple events") {
        return Some("Allow Rusty Spotlight in System Settings › Privacy › Automation".to_string());
    }
    if first.is_empty() {
        return Some("script exited with an error".to_string());
    }
    let trimmed = first.split_once(": execution error: ").map(|(_, m)| m).unwrap_or(first);
    let mut msg = trimmed.to_string();
    if msg.chars().count() > 140 {
        msg = msg.chars().take(139).chain(['…']).collect();
    }
    Some(msg)
}

fn record_failure(alias: &str, message: String) {
    if let Ok(mut slot) = LAST_FAILURE.lock() {
        *slot = Some((alias.to_string(), message));
    }
}

/// The most recent runtime script failure, if any, without clearing it.
pub fn last_failure() -> Option<(String, String)> {
    LAST_FAILURE.lock().ok().and_then(|slot| slot.clone())
}

/// Clear the stored runtime script failure once shown to the user.
pub fn clear_last_failure() {
    if let Ok(mut slot) = LAST_FAILURE.lock() {
        *slot = None;
    }
}

/// Run a saved script, with `argument` as item 1 of its `argv` unless it is
/// empty. Returns at once; completion logs directly off-thread (never calling
/// AppKit's `NSWorkspace` off the main thread) and records any failure for the
/// next time the launcher opens.
pub fn run(saved: &Saved, argument: &str, log: fn(&str)) {
    let mut command = Command::new("/usr/bin/osascript");
    command.arg(&saved.path);
    if !argument.is_empty() {
        command.arg(argument);
    }
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn();
    let alias = saved.alias.clone();
    match child {
        Err(error) => {
            log(&format!("script {alias}: could not start: {error}"));
            record_failure(&alias, format!("could not start: {error}"));
        }
        Ok(child) => {
            log(&format!("script {alias}: started"));
            std::thread::spawn(move || match child.wait_with_output() {
                Ok(output) if output.status.success() => eprintln!("[rs] script {alias}: finished"),
                Ok(output) => {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    let first = stderr.lines().next().unwrap_or("").trim();
                    eprintln!("[rs] script {alias}: failed: {first}");
                    if let Some(reason) = runtime_error(&stderr) {
                        record_failure(&alias, reason);
                    }
                }
                Err(error) => {
                    eprintln!("[rs] script {alias}: {error}");
                    record_failure(&alias, error.to_string());
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_keyword_and_what_follows() {
        assert_eq!(keyword("script"), Some(""));
        assert_eq!(keyword("Script  quit "), Some("quit"));
        assert_eq!(keyword("scripts"), None);
        assert_eq!(keyword("terminal"), None);
    }

    #[test]
    fn a_script_is_described_by_its_opening_comment() {
        assert_eq!(description("-- Opens the mail digest\nopen location \"http://x\""), "Opens the mail digest");
        // A leading shebang is skipped rather than becoming the description.
        assert_eq!(description("\n#!/usr/bin/osascript\n-- Opens mail\nreturn 1"), "Opens mail");
        assert_eq!(description("\n#!/usr/bin/osascript\nreturn 1"), "return 1");
        // With no comment, the first line that does something.
        assert_eq!(description("on run argv\n\topen location \"http://x/\"\nend run"), "open location \"http://x/\"");
        assert_eq!(description("--\nuse scripting additions\nreturn 1"), "return 1");
        assert_eq!(description(""), "");
        let saved = Saved { alias: "maildigest".into(), path: PathBuf::new(), description: "Opens the mail digest".into(), icon: None, card: None, keep: false };
        assert!(described_by(&saved, "digest"));
        assert!(described_by(&saved, "MAIL dig"));
        assert!(!described_by(&saved, "di"));
        assert!(!described_by(&saved, "digest chrome"));
        assert!(!described_by(&saved, ""));
    }

    #[test]
    fn words_after_an_alias_are_its_argument() {
        assert_eq!(invocation("quitapp", "quitapp"), Some(""));
        assert_eq!(invocation("quitapp", " QuitApp  Google Chrome "), Some("Google Chrome"));
        assert_eq!(invocation("quitapp", "quitapps"), None);
        assert_eq!(invocation("quitapp", "quit"), None);
        // Punctuation-only aliases never match.
        assert_eq!(invocation("--", "--"), None);
        // Hyphens and underscores need not be typed.
        assert_eq!(invocation("mail-digest", "maildigest"), Some(""));
        assert_eq!(invocation("mail-digest", "Mail-Digest today"), Some("today"));
        assert!(alias_starts("mail-digest", "maildig"));
        assert!(alias_starts("mail-digest", "mail-d"));
        assert!(alias_starts("maildigest", "mail_dig"));
        assert!(!alias_starts("mail-digest", "digest"));
        assert!(!alias_starts("mail-digest", "-"));
        assert_eq!(tidy_alias(" Quit Apps "), Some("quit-apps".into()));
        assert_eq!(tidy_alias("a/b"), None);
        assert_eq!(tidy_alias("a"), None);
        assert_eq!(tidy_alias("--"), None);
    }

    #[test]
    fn an_alias_is_one_safe_word() {
        assert_eq!(alias(" QuitAll "), Some("quitall".into()));
        assert_eq!(alias("dark-mode_2"), Some("dark-mode_2".into()));
        // Legacy 1-char files still read, while new_alias requires >= 2 with alphanumeric.
        assert_eq!(alias("p"), Some("p".into()));
        assert_eq!(new_alias("p"), None);
        assert_eq!(new_alias("--"), None);
        assert_eq!(new_alias("__"), None);
        assert_eq!(new_alias("ab"), Some("ab".into()));
        assert!(same_invocation("mail-digest", "mail_digest"));
        assert!(!same_invocation("--", "__"));
        assert_eq!(shadows_keyword("file"), Some("file"));
        assert_eq!(shadows_keyword("clip"), Some("clip"));
        assert_eq!(shadows_keyword("quitall"), None);
        for bad in ["", "quit all", "../x", "a/b", "script", "x.applescript", &"a".repeat(33)] {
            assert_eq!(alias(bad), None, "{bad}");
        }
    }

    #[test]
    fn saved_scripts_are_files_named_by_alias() {
        let folder = std::env::temp_dir().join(format!("rs-scripts-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        assert!(list_in(&folder).is_empty());
        let path = save_in(&folder, "QuitAll", "return 1\n\n").unwrap();
        save_in(&folder, "alpha", "return 2").unwrap();
        assert!(save_in(&folder, "../escape", "x").is_err());
        assert!(save_in(&folder, "x", "return 1").is_err());
        std::fs::write(folder.join("notes.txt"), "x").unwrap();
        let saved = list_in(&folder);
        assert_eq!(saved.iter().map(|s| s.alias.as_str()).collect::<Vec<_>>(), ["alpha", "quitall"]);
        assert_eq!(saved[1].path, path);
        assert_eq!(saved[1].description, "return 1");
        assert_eq!(read(&saved[1]).as_deref(), Some("return 1"));
        let _ = std::fs::remove_file(&saved[0].path);
        assert_eq!(list_in(&folder).len(), 1);
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn a_reply_is_a_script_or_words() {
        let words = |said: &str| Reply { said: said.into(), ..Reply::default() };
        let script = |code: &str, said: &str| Reply { script: Some(code.into()), said: said.into(), ..Reply::default() };
        assert_eq!(split("  It lists the apps.\nSAFE TO RUN\n"), words("It lists the apps.\nSAFE TO RUN"));
        assert_eq!(split("Terminal now stays open.\n```applescript\nreturn 1\nreturn 2\n```\n"), script("return 1\nreturn 2", "Terminal now stays open."));
        assert_eq!(split("```\nreturn 1\n```"), script("return 1", ""));
        // Unclosed/truncated fences stay in prose rather than overwriting executable code.
        assert_eq!(split("```applescript\nreturn 1"), words("```applescript\nreturn 1"));
        assert_eq!(split("Sorry.\n```applescript\n```"), words("Sorry."));
        // Inline triple backticks inside a script do not close the fence early.
        let inline = split("```applescript\nset s to \"```\"\nreturn s\n```");
        assert_eq!(inline.script.as_deref(), Some("set s to \"```\"\nreturn s"));
        // Non-AppleScript fences (like ```sh keychain setup) stay in `said` and do not hijack `script`.
        let keychain = split("Store the key:\n```sh\nsecurity add-generic-password -s foo -w bar\n```\n```applescript\nreturn 1\n```");
        assert_eq!(keychain.script.as_deref(), Some("return 1"));
        assert!(keychain.said.contains("security add-generic-password -s foo -w bar"));
        let only_sh = split("Run this:\n```sh\nsecurity add-generic-password -s foo -w bar\n```");
        assert_eq!(only_sh.script, None);
        assert!(only_sh.said.contains("security add-generic-password"));
        // Explicit applescript tag wins over an earlier bare fence.
        let tagged = split("```\nignore me\n```\n```applescript\nreturn 2\n```");
        assert_eq!(tagged.script.as_deref(), Some("return 2"));
        // A card program comes in a block of its own, named.
        let both = split("Added a card.\n```applescript\n-- card: disk.sh\nreturn 1\n```\n```card disk.sh\n#!/bin/sh\necho '{}'\n```\nDone.");
        assert_eq!(both.script.as_deref(), Some("-- card: disk.sh\nreturn 1"));
        assert_eq!(both.program, Some(("disk.sh".into(), "#!/bin/sh\necho '{}'".into())));
        assert_eq!(both.said, "Added a card.\nDone.");
        // One with a name that is not a file name in the cards folder is left out.
        assert_eq!(split("```card ../x.sh\nrm -rf /\n```").program, None);
        assert_eq!(split("```card ../x.sh\nrm -rf /\n```").script, None);
    }

    #[test]
    fn risks_are_named() {
        assert!(risks("tell application \"Safari\" to activate").is_empty());
        // Comments do not trigger false positives.
        assert!(risks("-- Does not delete anything or do shell script\nreturn 1").is_empty());
        assert_eq!(risks("do  shell   script \"ls\""), ["runs shell commands"]);
        assert_eq!(
            risks("do shell script \"x\" with administrator privileges"),
            ["asks for your password", "runs shell commands"]
        );
        assert_eq!(risks("tell application \"Terminal\" to do script \"ls\""), ["runs terminal commands"]);
        assert_eq!(risks("run script file \"x\""), ["runs another script"]);
        assert_eq!(risks("tell application \"Safari\" to do JavaScript \"1+1\""), ["runs JavaScript in a browser"]);
        assert_eq!(risks("tell application \"Finder\" to empty trash"), ["deletes things"]);
        assert_eq!(risks("tell application \"System Events\" to keystroke \"q\""), ["presses keys or clicks (needs Accessibility)"]);
    }

    #[test]
    fn runtime_errors_map_permission_and_cancel() {
        assert_eq!(runtime_error("x.applescript: execution error: User canceled. (-128)"), None);
        assert_eq!(
            runtime_error("x.applescript: execution error: Not authorized to send Apple events to Finder. (-1743)"),
            Some("Allow Rusty Spotlight in System Settings › Privacy › Automation".into())
        );
        assert_eq!(
            runtime_error("x.applescript:12:34: execution error: Finder got an error: Can’t get disk. (-1728)"),
            Some("Finder got an error: Can’t get disk. (-1728)".into())
        );
    }

    #[test]
    fn a_message_carries_the_script_and_the_conversation() {
        let earlier = [(true, "quit every app".to_string()), (false, "Done.".to_string())];
        let text = prompt("return 1", None, &earlier, "review it");
        assert!(text.contains("The current script:\n```applescript\nreturn 1\n```"));
        assert!(text.contains("They: quit every app\nYou: Done.\n"));
        assert!(text.ends_with("Their newest message: review it"));
        let first = prompt("", None, &[], "quit every app");
        assert!(first.contains("There is no script yet."));
        assert!(!first.contains("The conversation so far"));
        // Only the last few messages go along.
        let long: Vec<(bool, String)> = (0..20).map(|i| (true, format!("message {i}"))).collect();
        let text = prompt("", None, &long, "x");
        assert!(!text.contains("message 11\n") && text.contains("message 12\n"));
    }

    // Compiles two scripts that talk to no app; nothing is run.
    #[test]
    fn checking_compiles_without_running() {
        assert_eq!(check("set x to 1 + 1\nreturn x"), Ok(()));
        let error = check("set x to to 1").unwrap_err();
        assert!(error.starts_with("line 1: Expected expression"), "{error}");
    }

    #[test]
    fn compiler_messages_are_shortened() {
        assert_eq!(compiler_message("/tmp/c.applescript:3: error: Expected “end” but found end of script. (-2741)\n"), "line 3: Expected “end” but found end of script.");
        assert_eq!(compiler_message(""), "does not compile");
    }

    #[test]
    fn an_icon_line_sets_the_icon_and_is_not_the_description() {
        let code = "-- Opens the panel\n-- Icon: Google Chrome\non run argv\nend run";
        assert_eq!(icon(code).as_deref(), Some("Google Chrome"));
        assert_eq!(description(code), "Opens the panel");
        assert_eq!(description("-- icon: creditcard\n-- Pays\n"), "Pays");
        assert_eq!(icon("on run\n-- icon: x\nend run"), None);
        assert_eq!(icon("-- icon:\n"), None);
        // Leading shebang does not hide metadata comments.
        let with_shebang = "#!/usr/bin/osascript\n-- Opens the panel\n-- icon: banknote\n-- card: http://10.0.0.1:8090/summary.json\n-- return: card\non run\nend run";
        assert_eq!(card(with_shebang).as_deref(), Some("http://10.0.0.1:8090/summary.json"));
        assert_eq!(icon(with_shebang).as_deref(), Some("banknote"));
        assert!(keeps(with_shebang));
        let code = "-- Opens the panel\n-- icon: banknote\n-- card: http://10.0.0.1:8090/summary.json\non run\nend run";
        assert_eq!(card(code).as_deref(), Some("http://10.0.0.1:8090/summary.json"));
        assert_eq!(icon(code).as_deref(), Some("banknote"));
        assert_eq!(description("-- card: http://a/b\n-- Pays\n"), "Pays");
        assert_eq!(card("-- cardboard: x\n"), None);
        // Return keeps the card open only when asked to, and only with a card.
        assert!(!keeps(code));
        assert!(keeps("-- Shows it\n-- card: disk.sh\n-- return: card\nreturn 1"));
        assert!(!keeps("-- Shows it\n-- return: card\nreturn 1"));
        assert_eq!(description("-- return: card\n-- Pays\n"), "Pays");
    }

    #[test]
    fn an_icon_is_a_file_an_app_or_a_symbol() {
        assert_eq!(icon_named("/tmp/a.png"), Icon::File(PathBuf::from("/tmp/a.png")));
        assert!(matches!(icon_named("Finder Is Not Here"), Icon::Symbol(_)));
        assert!(matches!(icon_named("Calculator"), Icon::File(p) if p.ends_with("Calculator.app")));
        assert_eq!(icon_named("creditcard"), Icon::Symbol("creditcard".into()));
    }

    #[test]
    fn compact_prompt_fits_budget_and_never_silently_truncates() {
        let earlier = [
            (true, "first msg".to_string()),
            (false, "first reply".to_string()),
            (true, "second msg".to_string()),
            (false, "Updated.\n```applescript\nreturn 1\n```\nIt compiles.".to_string()),
        ];
        let (inst, body) = prompt_compact("-- Test\nreturn 1", None, &earlier, "add sound", true).unwrap();
        assert!(!inst.contains("Cards:"), "card addendum omitted when not card-related");
        assert!(!body.contains("first msg"), "keeps at most last 2 turns");
        assert!(body.contains("[code omitted]"), "strips fenced blocks from history");
        assert!(body.contains("return 1"));

        let (card_inst, _) = prompt_compact("-- Test\nreturn 1", None, &[], "add a card chart", true).unwrap();
        assert!(card_inst.contains("Cards:"), "includes card addendum when asked about cards");

        let huge = "x".repeat(APPLE_BUDGET_CHARS + 500);
        let err = prompt_compact(&huge, None, &[], "fix it", true).unwrap_err();
        assert!(err.contains("4,000-token"));
    }
}
