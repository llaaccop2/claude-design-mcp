//! Finding, launching and closing the per-account Chrome.
//!
//! The default mode is headless (`--headless=new`) with the headed user agent of the same Chrome
//! build; `CLAUDE_DESIGN_HEADLESS=0` uses an off-screen window instead, and login uses a visible one.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::accounts::LocalChrome;
use crate::cdp::{Browser, local_json};
use crate::util::env_ms;

pub const HOME_URL: &str = "https://claude.ai/artifacts/design";
const MODE_FILE: &str = ".claude-design-chrome-mode";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Headless,
    Offscreen,
    Visible,
}

impl Mode {
    fn as_str(self) -> &'static str {
        match self {
            Mode::Headless => "headless",
            Mode::Offscreen => "offscreen",
            Mode::Visible => "visible",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "headless" => Some(Mode::Headless),
            "offscreen" => Some(Mode::Offscreen),
            "visible" => Some(Mode::Visible),
            _ => None,
        }
    }
}

/// Headless unless `CLAUDE_DESIGN_HEADLESS` is `0|false|off|no`.
pub fn headless_enabled() -> bool {
    let value = std::env::var("CLAUDE_DESIGN_HEADLESS").unwrap_or_default();
    !matches!(value.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no")
}

fn default_chrome_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if cfg!(target_os = "windows") {
        for var in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            if let Ok(base) = std::env::var(var) {
                candidates.push(Path::new(&base).join("Google").join("Chrome").join("Application").join("chrome.exe"));
            }
        }
    } else if cfg!(target_os = "macos") {
        candidates.push(PathBuf::from("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"));
        if let Some(home) = dirs::home_dir() {
            candidates.push(home.join("Applications/Google Chrome.app/Contents/MacOS/Google Chrome"));
        }
    } else {
        let path = std::env::var_os("PATH").unwrap_or_default();
        for dir in std::env::split_paths(&path) {
            for name in ["google-chrome", "google-chrome-stable", "chromium", "chromium-browser"] {
                candidates.push(dir.join(name));
            }
        }
    }
    candidates
}

/// `CLAUDE_DESIGN_CHROME`, or the first installed Google Chrome in the usual places.
pub fn chrome_bin() -> Result<PathBuf> {
    if let Ok(configured) = std::env::var("CLAUDE_DESIGN_CHROME")
        && !configured.trim().is_empty()
    {
        return Ok(PathBuf::from(configured.trim()));
    }
    default_chrome_candidates().into_iter().find(|candidate| candidate.is_file()).context("Google Chrome not found; set CLAUDE_DESIGN_CHROME to its executable")
}

/// Chrome's reduced user agent string for a major version on this platform.
pub fn reduced_user_agent(major: &str) -> String {
    let os = if cfg!(target_os = "windows") {
        "Windows NT 10.0; Win64; x64"
    } else if cfg!(target_os = "macos") {
        "Macintosh; Intel Mac OS X 10_15_7"
    } else {
        "X11; Linux x86_64"
    };
    format!("Mozilla/5.0 ({os}) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36")
}

fn major_of(version: &str) -> Option<String> {
    let mut parts = version.split('.');
    let major = parts.next()?;
    (parts.count() == 3 && !major.is_empty() && major.chars().all(|c| c.is_ascii_digit())).then(|| major.to_string())
}

/// The Chrome major version without launching it: the macOS bundle plist, the Windows version
/// folder beside `chrome.exe`, else `chrome --version`.
pub fn chrome_major_version(bin: &Path) -> Result<String> {
    if let Some(contents) = bin.parent().and_then(|dir| std::fs::read_to_string(dir.join("../Info.plist")).ok()) {
        let pattern = regex::Regex::new(r"<key>CFBundleShortVersionString</key>\s*<string>(\d+)\.").unwrap();
        if let Some(found) = pattern.captures(&contents) {
            return Ok(found[1].to_string());
        }
    }
    if let Some(dir) = bin.parent()
        && let Ok(entries) = std::fs::read_dir(dir)
    {
        let mut versions: Vec<(Vec<u32>, String)> = entries
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter_map(|name| {
                let numbers: Vec<u32> = name.split('.').map(|part| part.parse().ok()).collect::<Option<_>>()?;
                (numbers.len() == 4).then_some((numbers, name))
            })
            .collect();
        versions.sort();
        if let Some(major) = versions.last().and_then(|(_, name)| major_of(name)) {
            return Ok(major);
        }
    }
    let output = std::process::Command::new(bin).arg("--version").output().with_context(|| format!("run {} --version", bin.display()))?;
    let text = String::from_utf8_lossy(&output.stdout);
    text.split_whitespace()
        .find_map(major_of)
        .with_context(|| format!("Cannot read the Chrome version from {}; set CLAUDE_DESIGN_USER_AGENT or CLAUDE_DESIGN_HEADLESS=0", bin.display()))
}

/// `CLAUDE_DESIGN_USER_AGENT`, or the headed reduced UA of the installed build.
pub fn headless_user_agent(bin: &Path) -> Result<String> {
    match std::env::var("CLAUDE_DESIGN_USER_AGENT") {
        Ok(value) if !value.trim().is_empty() => Ok(value.trim().to_string()),
        _ => Ok(reduced_user_agent(&chrome_major_version(bin)?)),
    }
}

pub fn read_mode(profile: &Path) -> Option<Mode> {
    std::fs::read_to_string(profile.join(MODE_FILE)).ok().and_then(|text| Mode::parse(&text))
}

fn write_mode(profile: &Path, mode: Mode) -> Result<()> {
    std::fs::write(profile.join(MODE_FILE), format!("{}\n", mode.as_str())).context("write chrome mode file")
}

/// Is a DevTools endpoint answering on this port?
pub async fn is_up(port: u16) -> bool {
    local_json(port, "/json/version", Duration::from_millis(500)).await.is_some()
}

fn mode_args(mode: Mode, bin: &Path) -> Result<Vec<String>> {
    const BACKGROUND: [&str; 3] = ["--disable-backgrounding-occluded-windows", "--disable-renderer-backgrounding", "--disable-background-timer-throttling"];
    Ok(match mode {
        Mode::Visible => vec!["--new-window".into()],
        Mode::Offscreen => {
            let mut args = vec!["--window-position=-2400,-2400".to_string(), "--window-size=1200,840".to_string()];
            args.extend(BACKGROUND.iter().map(|arg| arg.to_string()));
            args
        }
        Mode::Headless => {
            let mut args = vec![
                "--headless=new".to_string(),
                format!("--user-agent={}", headless_user_agent(bin)?),
                "--screen-info={1440x900}".to_string(),
                "--window-size=1200,840".to_string(),
            ];
            args.extend(BACKGROUND.iter().map(|arg| arg.to_string()));
            args
        }
    })
}

/// Start Chrome for an account and wait until its DevTools endpoint answers.
pub async fn launch(config: &LocalChrome, visible: bool) -> Result<()> {
    let bin = chrome_bin()?;
    std::fs::create_dir_all(&config.profile).with_context(|| format!("create profile {}", config.profile.display()))?;
    let mode = if visible {
        Mode::Visible
    } else if headless_enabled() {
        Mode::Headless
    } else {
        Mode::Offscreen
    };
    let mut args = vec![
        format!("--user-data-dir={}", config.profile.display()),
        format!("--remote-debugging-port={}", config.port),
        "--disable-blink-features=AutomationControlled".to_string(),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
    ];
    args.extend(mode_args(mode, &bin)?);
    args.push(HOME_URL.to_string());

    let mut command = std::process::Command::new(&bin);
    command.args(&args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    detach(&mut command);
    let mut child = command.spawn().with_context(|| format!("start {}", bin.display()))?;

    let deadline = Instant::now() + Duration::from_millis(env_ms("CLAUDE_DESIGN_LAUNCH_TIMEOUT_MS", 15_000));
    while Instant::now() < deadline {
        if is_up(config.port).await {
            write_mode(&config.profile, mode)?;
            // The child is detached; reap it in the background so it never lingers as a zombie.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            return Ok(());
        }
        if let Ok(Some(status)) = child.try_wait()
            && !status.success()
        {
            bail!("Chrome exited with {status} before DevTools opened on {}", config.port);
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    bail!("Chrome CDP did not open on {} within the launch timeout", config.port)
}

#[cfg(windows)]
fn detach(command: &mut std::process::Command) {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    keep_std_handles_private();
}

/// Make this process's stdin, stdout and stderr handles non-inheritable.
///
/// `CreateProcess` runs with handle inheritance on, so a child inherits every inheritable handle
/// of this process even when its own stdio is null. A shell passes its pipes to this process as
/// inheritable handles, so a detached Chrome, which outlives this process by up to the idle close,
/// would keep the write end of `claude-design-mcp measure … | jq` open and the reader would never
/// see end of file. Children that ask to inherit stdio still get it: Rust duplicates those handles
/// as inheritable for that one child.
#[cfg(windows)]
fn keep_std_handles_private() {
    use std::os::windows::io::{AsRawHandle, RawHandle};
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetHandleInformation(handle: RawHandle, mask: u32, flags: u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 0x1;
    for handle in [std::io::stdin().as_raw_handle(), std::io::stdout().as_raw_handle(), std::io::stderr().as_raw_handle()] {
        if !handle.is_null() {
            // SAFETY: the handle is one of this process's standard handles (or an invalid value,
            // which the call rejects); only its inherit flag changes.
            unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
        }
    }
}

#[cfg(unix)]
fn detach(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

/// Chrome's profile lock: `SingletonLock` (a dangling symlink) on macOS/Linux, `lockfile` on Windows.
fn profile_locked(profile: &Path) -> bool {
    std::fs::symlink_metadata(profile.join("SingletonLock")).is_ok()
        || (cfg!(windows) && profile.join("lockfile").exists() && std::fs::remove_file(profile.join("lockfile")).is_err())
}

/// Close Chrome and wait until both the port and the profile lock are released, so a relaunch on
/// the same profile cannot hand off to the exiting instance.
pub async fn close(browser: &Browser, config: &LocalChrome) -> Result<()> {
    browser.close_browser().await?;
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if !is_up(config.port).await && !profile_locked(&config.profile) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    bail!("Chrome did not exit within 15000ms; the profile lock in {} is still present", config.profile.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_major_versions() {
        assert_eq!(major_of("159.0.8154.58").as_deref(), Some("159"));
        assert_eq!(major_of("Chromium"), None);
        assert!(reduced_user_agent("159").contains("Chrome/159.0.0.0"));
    }
}
