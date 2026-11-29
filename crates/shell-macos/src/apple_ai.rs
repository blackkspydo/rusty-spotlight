//! On-device Apple Intelligence backend (`FoundationModels`) via the bundled
//! one-shot helper executable `Contents/MacOS/rusty-spotlight-ai`.
//!
//! Keeping `FoundationModels` in a small Swift child process preserves
//! `LSMinimumSystemVersion = 14.0`, keeps the main Rust binary pure and
//! universal (`arm64` + `x86_64`), isolates crashes, and reuses `ask.rs`'s
//! spawn/poll/cancel-on-`Drop` lifecycle.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::ask::{AskError, ErrorKind, Request};

pub const PROVIDER_ID: &str = "apple";
pub const DISPLAY_NAME: &str = "Apple Intelligence";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Available,
    Unavailable { code: String, reason: String },
}

impl Status {
    pub fn is_available(&self) -> bool {
        matches!(self, Status::Available)
    }

    pub fn summary(&self) -> String {
        match self {
            Status::Available => "Ready on-device".to_string(),
            Status::Unavailable { reason, .. } => reason.clone(),
        }
    }
}

static CACHED: Mutex<Option<Status>> = Mutex::new(None);

#[derive(Deserialize)]
struct AvailabilityPayload {
    available: bool,
    reason: Option<String>,
}

#[derive(Serialize)]
struct GeneratePayload<'a> {
    instructions: &'a str,
    prompt: &'a str,
}

#[derive(Deserialize)]
struct GenerateResponse {
    text: Option<String>,
    error: Option<String>,
    message: Option<String>,
}

/// Return the cached availability status, probing once on first call.
/// Never spawns on every keystroke.
pub fn status() -> Status {
    if let Ok(guard) = CACHED.lock() {
        if let Some(s) = guard.as_ref() {
            return s.clone();
        }
    }
    refresh_status()
}

/// Re-probe availability and update the cache. Called when Settings or the
/// model picker opens so transient states (`modelNotReady`, toggling Apple
/// Intelligence in System Settings) update live.
pub fn refresh_status() -> Status {
    let s = probe_availability();
    if let Ok(mut guard) = CACHED.lock() {
        *guard = Some(s.clone());
    }
    s
}

/// Locate the bundled `rusty-spotlight-ai` helper binary.
pub fn helper_path() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("RS_APPLE_AI_HELPER") {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("rusty-spotlight-ai");
            if sibling.is_file() {
                return Some(sibling);
            }
            // Dev fallback when running from target/debug or target/release.
            if let Some(target_dir) = dir.parent() {
                let dev = target_dir.join("rusty-spotlight-ai");
                if dev.is_file() {
                    return Some(dev);
                }
            }
        }
    }
    None
}

fn unavailable(code: &str, reason: &str) -> Status {
    Status::Unavailable { code: code.to_string(), reason: reason.to_string() }
}

pub fn reason_message(code: &str) -> &'static str {
    match code {
        "osTooOld" => "Needs macOS 26 or later",
        "deviceNotEligible" => "Needs Apple silicon (M1 or later)",
        "appleIntelligenceNotEnabled" => "Turn on Apple Intelligence in System Settings",
        "modelNotReady" => "Apple Intelligence is still preparing its on-device model",
        "helperMissing" => "Apple Intelligence helper is not bundled",
        _ => "Apple Intelligence is unavailable on this Mac",
    }
}

/// Read a NUL-terminated string from macOS `sysctlbyname`.
fn sysctl_string(name: &std::ffi::CStr) -> Option<String> {
    unsafe extern "C" {
        fn sysctlbyname(
            name: *const std::ffi::c_char,
            oldp: *mut std::ffi::c_void,
            oldlenp: *mut usize,
            newp: *const std::ffi::c_void,
            newlen: usize,
        ) -> std::ffi::c_int;
    }
    let mut len: usize = 0;
    let rc = unsafe { sysctlbyname(name.as_ptr(), std::ptr::null_mut(), &mut len, std::ptr::null(), 0) };
    if rc != 0 || len == 0 {
        return None;
    }
    let mut buf = vec![0u8; len];
    let rc = unsafe { sysctlbyname(name.as_ptr(), buf.as_mut_ptr().cast(), &mut len, std::ptr::null(), 0) };
    if rc != 0 {
        return None;
    }
    if let Some(pos) = buf.iter().position(|&b| b == 0) {
        buf.truncate(pos);
    }
    String::from_utf8(buf).ok()
}

/// Read an `i32` from macOS `sysctlbyname`.
#[cfg(target_arch = "x86_64")]
fn sysctl_i32(name: &std::ffi::CStr) -> Option<i32> {
    unsafe extern "C" {
        fn sysctlbyname(
            name: *const std::ffi::c_char,
            oldp: *mut std::ffi::c_void,
            oldlenp: *mut usize,
            newp: *const std::ffi::c_void,
            newlen: usize,
        ) -> std::ffi::c_int;
    }
    let mut val: i32 = 0;
    let mut len = std::mem::size_of::<i32>();
    let rc = unsafe { sysctlbyname(name.as_ptr(), (&mut val as *mut i32).cast(), &mut len, std::ptr::null(), 0) };
    (rc == 0).then_some(val)
}

/// Parse the major version number from a `kern.osproductversion` string like `"26.1"` or `"15.4.1"`.
fn parse_major_version(ver: &str) -> Option<u32> {
    ver.trim().split('.').next()?.parse::<u32>().ok()
}

/// Gate on macOS >= 26 and Apple silicon (including Rosetta detection) before
/// ever touching the Swift helper.
fn platform_gate() -> Option<Status> {
    let major = sysctl_string(c"kern.osproductversion")
        .as_deref()
        .and_then(parse_major_version)
        .unwrap_or(0);
    if major < 26 {
        return Some(unavailable("osTooOld", reason_message("osTooOld")));
    }
    #[cfg(target_arch = "x86_64")]
    {
        // Under Rosetta on Apple silicon `sysctl.proc_translated` is 1; on real Intel it is 0 or absent.
        let translated = sysctl_i32(c"sysctl.proc_translated").unwrap_or(0);
        if translated == 0 {
            return Some(unavailable("deviceNotEligible", reason_message("deviceNotEligible")));
        }
    }
    None
}

/// Build a `Command` targeting the native `arm64` slice of `helper`.
/// Under Rosetta (`x86_64` on Apple silicon), invoking a universal binary directly
/// inherits Rosetta and runs its `x86_64` stub; `/usr/bin/arch -arm64` selects the
/// native `arm64` slice where `FoundationModels` is available.
fn helper_command(helper: &std::path::Path) -> Command {
    #[cfg(target_arch = "x86_64")]
    {
        if sysctl_i32(c"sysctl.proc_translated") == Some(1) {
            let mut cmd = Command::new("/usr/bin/arch");
            cmd.arg("-arm64").arg(helper);
            return cmd;
        }
    }
    Command::new(helper)
}

fn probe_availability() -> Status {
    if let Some(blocked) = platform_gate() {
        return blocked;
    }
    let Some(helper) = helper_path() else {
        return unavailable("helperMissing", reason_message("helperMissing"));
    };
    let mut child = match helper_command(&helper)
        .arg("availability")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return unavailable("helperMissing", reason_message("helperMissing")),
    };
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() > Duration::from_millis(1500) => {
                let _ = child.kill();
                let _ = child.wait();
                return unavailable("timeout", "Apple Intelligence did not respond in time");
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(15)),
            Err(_) => return unavailable("unavailable", reason_message("unavailable")),
        }
    }
    let mut out = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        let _ = stdout.read_to_string(&mut out);
    }
    parse_availability_json(&out)
}

fn parse_availability_json(raw: &str) -> Status {
    let line = raw.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    match serde_json::from_str::<AvailabilityPayload>(line) {
        Ok(p) if p.available => Status::Available,
        Ok(p) => {
            let code = p.reason.unwrap_or_else(|| "unavailable".to_string());
            let reason = reason_message(&code).to_string();
            Status::Unavailable { code, reason }
        }
        Err(_) => unavailable("unavailable", reason_message("unavailable")),
    }
}

fn map_error(code: &str, message: Option<&str>) -> AskError {
    match code {
        "exceededContextWindowSize" => AskError {
            kind: ErrorKind::ContextOverflow,
            message: "Too long for Apple Intelligence’s ~4,000-token on-device window. Switch to Claude, Codex, or Grok, or shorten the script.".to_string(),
        },
        "guardrailViolation" => AskError {
            kind: ErrorKind::Guardrail,
            message: "Apple Intelligence declined this request under its on-device safety rules.".to_string(),
        },
        "modelNotReady" => AskError {
            kind: ErrorKind::ModelNotReady,
            message: reason_message("modelNotReady").to_string(),
        },
        "unsupportedLanguageOrLocale" => AskError {
            kind: ErrorKind::UnsupportedLanguage,
            message: "Apple Intelligence does not support this language or locale yet.".to_string(),
        },
        "osTooOld" | "deviceNotEligible" | "appleIntelligenceNotEnabled" => AskError {
            kind: ErrorKind::Other,
            message: reason_message(code).to_string(),
        },
        _ => AskError {
            kind: ErrorKind::Other,
            message: message
                .filter(|m| !m.trim().is_empty())
                .unwrap_or("Apple Intelligence could not answer")
                .to_string(),
        },
    }
}

/// Start an on-device Apple Intelligence generation, sending `{instructions, prompt}`
/// over stdin JSON so prompts never appear in `ps`.
pub fn start_generate(instructions: &str, prompt: &str) -> Result<Request, AskError> {
    if let Some(Status::Unavailable { code, .. }) = platform_gate() {
        return Err(map_error(&code, None));
    }
    let Some(helper) = helper_path() else {
        return Err(AskError::other(reason_message("helperMissing")));
    };
    let payload = serde_json::to_vec(&GeneratePayload { instructions, prompt })
        .map_err(|e| AskError::other(e.to_string()))?;

    let scratch = std::env::temp_dir().join("rusty-spotlight-ask");
    let _ = std::fs::create_dir_all(&scratch);

    let mut child = helper_command(&helper)
        .arg("generate")
        .current_dir(&scratch)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| AskError::other(format!("could not start Apple Intelligence helper: {e}")))?;

    let mut stdin = child.stdin.take().ok_or_else(|| AskError::other("no input pipe"))?;
    let mut stdout = child.stdout.take().ok_or_else(|| AskError::other("no output pipe"))?;
    let mut stderr = child.stderr.take().ok_or_else(|| AskError::other("no error pipe"))?;

    let child_arc: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(Some(child)));
    let (tx, rx): (_, Receiver<Result<String, AskError>>) = channel();
    let for_thread = child_arc.clone();

    std::thread::spawn(move || {
        // Write payload and close stdin so the helper sees EOF immediately.
        let _ = stdin.write_all(&payload);
        drop(stdin);

        let err_thread = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = stderr.read_to_string(&mut s);
            s
        });
        let mut out = String::new();
        let _ = stdout.read_to_string(&mut out);
        let err_text = err_thread.join().unwrap_or_default();
        let status = for_thread.lock().ok().and_then(|mut c| c.take()).map(|mut c| c.wait());
        let Some(status) = status else {
            return; // cancelled
        };
        let result = parse_generate_output(&out, &err_text, status);
        let _ = tx.send(result);
    });

    Ok(Request::from_parts(child_arc, rx))
}

fn parse_generate_output(
    stdout: &str,
    stderr: &str,
    status: std::io::Result<std::process::ExitStatus>,
) -> Result<String, AskError> {
    let line = stdout.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    if let Ok(resp) = serde_json::from_str::<GenerateResponse>(line) {
        if let Some(err_code) = resp.error.as_deref() {
            return Err(map_error(err_code, resp.message.as_deref()));
        }
        if let Some(text) = resp.text {
            let trimmed = text.trim().to_string();
            if !trimmed.is_empty() {
                return Ok(trimmed);
            }
        }
    }
    match status {
        Ok(s) if s.success() => Err(AskError::other("Apple Intelligence returned an empty answer")),
        Ok(s) => {
            let detail = stderr.lines().last().unwrap_or("no output").trim();
            Err(AskError::other(format!("{detail} (exit {})", s.code().unwrap_or(-1))))
        }
        Err(e) => Err(AskError::other(e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_macos_major_version() {
        assert_eq!(parse_major_version("26.0"), Some(26));
        assert_eq!(parse_major_version("27.2.1\n"), Some(27));
        assert_eq!(parse_major_version("15.4.1"), Some(15));
        assert_eq!(parse_major_version(""), None);
    }

    #[test]
    fn parses_availability_payloads() {
        assert_eq!(parse_availability_json(r#"{"available":true}"#), Status::Available);
        assert_eq!(
            parse_availability_json(r#"{"available":false,"reason":"modelNotReady"}"#),
            Status::Unavailable {
                code: "modelNotReady".into(),
                reason: "Apple Intelligence is still preparing its on-device model".into(),
            }
        );
        assert_eq!(
            parse_availability_json(r#"{"available":false,"reason":"appleIntelligenceNotEnabled"}"#),
            Status::Unavailable {
                code: "appleIntelligenceNotEnabled".into(),
                reason: "Turn on Apple Intelligence in System Settings".into(),
            }
        );
    }

    #[test]
    fn maps_structured_generation_errors() {
        let e = map_error("exceededContextWindowSize", Some("overflow"));
        assert_eq!(e.kind, ErrorKind::ContextOverflow);
        assert!(e.message.contains("4,000-token"));

        let g = map_error("guardrailViolation", None);
        assert_eq!(g.kind, ErrorKind::Guardrail);

        let m = map_error("modelNotReady", None);
        assert_eq!(m.kind, ErrorKind::ModelNotReady);
    }
}
