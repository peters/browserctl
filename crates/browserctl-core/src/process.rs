//! Headless Chrome lifecycle: binary discovery, spawn, ws-url capture, kill.

mod control;
#[cfg(target_os = "linux")]
pub(crate) mod linux_gpu;
#[cfg(target_os = "linux")]
mod locale;
#[cfg(unix)]
mod parent_death;
#[cfg(target_os = "linux")]
pub(crate) mod private_x11;

use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::process::{ChildStderr, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use thiserror::Error;

use crate::AutomationDisclosurePolicy;
use crate::cdp::parse_devtools_ws_url;

pub(crate) use control::{ChromeProcessControl, ProcessLifecycle, ServiceProcess};

/// Bounded wait for a browser to flush cookies, `SQLite` WAL, `localStorage`, and
/// `IndexedDB` after an in-band close request (`Browser.close`) before escalating
/// to `SIGTERM`.
pub(crate) const GRACEFUL_EXIT_WAIT: Duration = Duration::from_secs(5);
/// Bounded wait after `SIGTERM` before falling back to `SIGKILL`.
pub(crate) const GRACEFUL_SIGTERM_WAIT: Duration = Duration::from_secs(2);
pub(super) const GRACEFUL_POLL_INTERVAL: Duration = Duration::from_millis(20);

pub(super) struct ProcessChild {
    child: Child,
    #[cfg(unix)]
    watchdog: Option<parent_death::ParentDeathWatchdog>,
}

impl ProcessChild {
    pub(super) fn id(&self) -> u32 {
        self.child.id()
    }

    pub(super) fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }

    pub(super) fn kill(&mut self) -> std::io::Result<()> {
        self.child.kill()
    }

    pub(super) fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    pub(super) fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    #[cfg(unix)]
    pub(super) fn stop_watchdog(&mut self) {
        if let Some(watchdog) = self.watchdog.as_mut() {
            watchdog.stop();
        }
    }

    #[cfg(all(test, unix))]
    pub(super) fn watchdog_id(&self) -> Option<u32> {
        self.watchdog.as_ref().map(parent_death::ParentDeathWatchdog::id)
    }

    #[cfg(all(test, unix))]
    pub(super) fn close_watchdog_pipe_for_test(&mut self) {
        if let Some(watchdog) = self.watchdog.as_mut() {
            watchdog.close_pipe_for_test();
        }
    }

    #[cfg(all(test, unix))]
    pub(super) fn try_wait_watchdog_for_test(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        match self.watchdog.as_mut() {
            Some(watchdog) => watchdog.try_wait_for_test(),
            None => Ok(None),
        }
    }
}

#[derive(Error, Debug)]
pub enum ChromeError {
    #[error("no Chrome/Chromium binary found (set browser.command in the config)")]
    NoBinary,
    #[error("failed to spawn chrome: {0}")]
    Spawn(#[from] std::io::Error),
    #[error("chrome exited before its DevTools endpoint appeared (stderr: {0})")]
    NoDevtools(String),
    #[error("timed out waiting for the DevTools endpoint (stderr: {0})")]
    DevtoolsTimeout(String),
    #[error("browser.extra_args cannot override engine-managed Chrome switch `{0}`")]
    ProtectedExtraArg(String),
}

impl ChromeError {
    pub(crate) fn is_devtools_port_conflict(&self) -> bool {
        match self {
            Self::NoDevtools(stderr) | Self::DevtoolsTimeout(stderr) => stderr_reports_devtools_port_conflict(stderr),
            Self::NoBinary | Self::Spawn(_) | Self::ProtectedExtraArg(_) => false,
        }
    }
}

pub type Result<T> = std::result::Result<T, ChromeError>;

/// Candidate binary names, in preference order, scanned on `PATH`.
pub const BINARY_CANDIDATES: &[&str] = &[
    "google-chrome",
    "google-chrome-stable",
    "chromium",
    "chromium-browser",
    "brave-browser",
    "microsoft-edge",
];

/// Parameters for launching one Chrome instance.
#[derive(Clone)]
pub struct ChromeLaunch {
    /// Executable to run (absolute path or bare name resolved on PATH).
    pub command: String,
    /// Per-panel profile directory. Created if missing.
    pub profile_dir: PathBuf,
    pub width: u32,
    pub height: u32,
    pub headless: bool,
    /// Extra CLI arguments appended verbatim (config `browser.extra_args`).
    /// Engine-managed profile, `DevTools`, and disclosure switches are rejected.
    pub extra_args: Vec<String>,
    pub automation_disclosure: AutomationDisclosurePolicy,
    /// A headed browser starts with no window (`BrowserConfig::background_windows`).
    pub background_windows: bool,
    /// Local X11 display (`DISPLAY`) for a headed Linux Chromium launch.
    pub x11_display: Option<String>,
}

/// A running `Chrome` process plus its captured `DevTools` endpoint.
pub struct ChromeProcess {
    child: Arc<Mutex<ProcessChild>>,
    control: ChromeProcessControl,
    /// Cached once the child has been reaped, so repeated
    /// [`ChromeProcess::child_status`]/[`ChromeProcess::kill`] calls stay cheap.
    exit_status: Option<std::process::ExitStatus>,
    ws_url_rx: mpsc::Receiver<String>,
    ws_url: Option<String>,
    stderr_tail: std::sync::Arc<std::sync::Mutex<String>>,
}

impl ChromeProcess {
    /// Spawn the configured browser with a private profile dir.
    ///
    /// # Errors
    /// Fails when the binary is missing or the process cannot start.
    pub(crate) fn spawn(launch: &ChromeLaunch, control: ChromeProcessControl) -> Result<Self> {
        let command = resolve_binary(&launch.command)?;
        prepare_profile_dir(&launch.profile_dir)?;
        // Chromium treats `--remote-debugging-port=0` as an automation signal.
        // Reserve a concrete loopback port only for the policy that minimizes
        // common signals; browser-default mode must preserve Chromium's native
        // port-zero behavior.
        let devtools_listener = (launch.automation_disclosure == AutomationDisclosurePolicy::MinimizeCommonSignals)
            .then(|| TcpListener::bind((Ipv4Addr::LOCALHOST, 0)))
            .transpose()
            .map_err(|error| devtools_port_error(&error))?;
        let devtools_port = devtools_listener
            .as_ref()
            .map(TcpListener::local_addr)
            .transpose()
            .map_err(|error| devtools_port_error(&error))?
            .map_or(0, |address| address.port());
        let args = launch_args(launch, devtools_port)?;

        let mut command = Command::new(command);
        command.args(&args).stdout(Stdio::null()).stderr(Stdio::piped());
        apply_launch_environment(&mut command, launch);
        // Chromium must bind the socket itself. Release immediately before
        // spawn; startup detects the documented DevTools bind failure and
        // retries with a fresh reservation if another process wins this gap.
        drop(devtools_listener);
        let mut child = spawn_process(command)?;
        let Some(stderr) = take_stderr(&mut child) else {
            let _ = kill_and_reap(&mut child, Duration::from_secs(3));
            return Err(std::io::Error::other("failed to capture chrome stderr").into());
        };

        let (ws_url_tx, ws_url_rx) = mpsc::channel();
        let tail = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let stderr_tail = tail.clone();
        let stderr_reader = std::thread::Builder::new().name("chrome-stderr".into()).spawn(move || {
            use std::io::{BufRead, BufReader};
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else {
                    break;
                };
                if let Some(ws) = parse_devtools_ws_url(&line) {
                    if ws_url_tx.send(ws).is_err() {
                        break;
                    }
                    continue;
                }
                // Keep a short stderr tail for diagnostics.
                let mut tail = tail.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                tail.push_str(&line);
                tail.push('\n');
                if tail.len() > 8 * 1024 {
                    // Keep the *newest* half, cut on a char boundary
                    // (a blind byte split can panic on UTF-8).
                    let cut = tail.floor_char_boundary(4 * 1024);
                    tail.drain(..cut);
                }
            }
        });
        if let Err(error) = stderr_reader {
            let _ = kill_and_reap(&mut child, Duration::from_secs(3));
            return Err(error.into());
        }

        let child = Arc::new(Mutex::new(child));
        control.register(&child);
        Ok(Self {
            child,
            control,
            exit_status: None,
            ws_url_rx,
            ws_url: None,
            stderr_tail,
        })
    }

    /// Block until the browser reports its `DevTools` endpoint, the caller
    /// cancels startup, or `timeout` elapses.
    ///
    /// # Errors
    /// Fails on timeout or when the process exits before reporting.
    pub fn wait_ws_url(&mut self, timeout: Duration, mut cancelled: impl FnMut() -> bool) -> Result<Option<String>> {
        let started = Instant::now();
        while started.elapsed() < timeout {
            if cancelled() {
                return Ok(None);
            }
            if let Some(url) = self.ws_url.clone() {
                return Ok(Some(url));
            }
            match self.ws_url_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(url) => {
                    self.ws_url = Some(url.clone());
                    return Ok(Some(url));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let stderr = self.stderr_tail_snapshot();
                    if stderr_reports_devtools_port_conflict(&stderr) {
                        return Err(ChromeError::NoDevtools(stderr));
                    }
                    if self.child_status().is_some() {
                        return Err(ChromeError::NoDevtools(stderr));
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(ChromeError::NoDevtools(self.stderr_tail_snapshot()));
                }
            }
        }
        Err(ChromeError::DevtoolsTimeout(self.stderr_tail_snapshot()))
    }

    /// Poll the child for exit without blocking.
    #[must_use]
    pub fn child_status(&mut self) -> Option<std::process::ExitStatus> {
        if self.exit_status.is_some() {
            return self.exit_status;
        }
        let status = {
            let mut child = self.child.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            poll_and_cleanup_exited_tree(&mut child).ok().flatten()
        };
        self.exit_status = status;
        status
    }

    /// Wait for the browser to exit cleanly after an in-band close request,
    /// escalate to `SIGTERM` on the browser leader process (so Chromium flushes
    /// its network/storage services before tearing them down), and fall back to
    /// `SIGKILL` on the process tree if it still does not exit.
    ///
    /// Never holds the child mutex across sleeps so emergency
    /// [`ChromeProcessControl::terminate`] stays bounded.
    #[must_use]
    pub fn graceful_shutdown(&mut self, exit_wait: Duration, sigterm_wait: Duration) -> bool {
        if self.wait_for_exit(exit_wait) {
            self.control.clear(&self.child);
            return true;
        }
        if !self.control.is_force_requested() && !sigterm_wait.is_zero() {
            let signalled = {
                let child = self.child.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                signal_leader_term(&child)
            };
            if signalled && self.wait_for_exit(sigterm_wait) {
                self.control.clear(&self.child);
                return true;
            }
        }
        let reaped = self.kill();
        if reaped {
            self.control.clear(&self.child);
        }
        reaped
    }

    fn wait_for_exit(&mut self, timeout: Duration) -> bool {
        if self.child_status().is_some() {
            return true;
        }
        if timeout.is_zero() {
            return false;
        }
        let deadline = Instant::now() + timeout;
        loop {
            if self.control.is_force_requested() {
                return self.child_status().is_some();
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            std::thread::sleep(remaining.min(GRACEFUL_POLL_INTERVAL));
            if self.child_status().is_some() {
                return true;
            }
        }
    }

    /// Kill the browser. Chrome's child processes (zygotes, GPU, network
    /// service) exit with their parent; a short reap wait follows.
    #[must_use]
    pub fn kill(&mut self) -> bool {
        if self.child_status().is_some() {
            return true;
        }
        let mut child = self.child.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let pid = child.id();
        match kill_and_reap(&mut child, Duration::from_secs(3)) {
            Ok(Some(status)) => {
                self.exit_status = Some(status);
                true
            }
            Ok(None) => {
                tracing::warn!(pid, "Chrome did not exit within the reap deadline");
                false
            }
            Err(error) => {
                tracing::warn!(pid, "failed to kill or reap Chrome: {error}");
                false
            }
        }
    }

    #[cfg(test)]
    fn from_child_for_test(child: ProcessChild, control: ChromeProcessControl) -> Self {
        let child = Arc::new(Mutex::new(child));
        control.register(&child);
        let (_ws_url_tx, ws_url_rx) = mpsc::channel();
        Self {
            child,
            control,
            exit_status: None,
            ws_url_rx,
            ws_url: None,
            stderr_tail: Arc::new(Mutex::new(String::new())),
        }
    }

    fn stderr_tail_snapshot(&self) -> String {
        self.stderr_tail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .to_string()
    }
}

fn prepare_profile_dir(profile_dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(profile_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        std::fs::set_permissions(profile_dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn devtools_port_error(error: &std::io::Error) -> ChromeError {
    ChromeError::Spawn(std::io::Error::new(
        error.kind(),
        format!("failed to reserve a loopback Chrome DevTools port: {error}"),
    ))
}

fn stderr_reports_devtools_port_conflict(stderr: &str) -> bool {
    let stderr = stderr.to_ascii_lowercase();
    [
        "address already in use",
        "cannot start http server for devtools",
        "only one usage of each socket address",
        "wsaeaddrinuse",
    ]
    .iter()
    .any(|message| stderr.contains(message))
}

fn apply_launch_environment(command: &mut Command, launch: &ChromeLaunch) {
    #[cfg(target_os = "linux")]
    if !launch.headless
        && let Some(display) = launch.x11_display.as_deref()
    {
        command.env("DISPLAY", display);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (command, launch);
}

fn launch_args(launch: &ChromeLaunch, devtools_port: u16) -> Result<Vec<String>> {
    validate_extra_args(&launch.extra_args, launch.automation_disclosure)?;
    let mut args = vec![
        format!("--remote-debugging-port={devtools_port}"),
        "--remote-debugging-address=127.0.0.1".to_string(),
        format!("--user-data-dir={}", launch.profile_dir.display()),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        format!("--window-size={},{}", launch.width, launch.height),
        "--disable-features=TranslateUI".to_string(),
    ];
    if launch.headless {
        args.insert(0, "--headless=new".to_string());
    } else if launch.background_windows {
        // Each page then opens in its own window in the background.
        args.push("--no-startup-window".to_string());
    }
    if launch.automation_disclosure == AutomationDisclosurePolicy::MinimizeCommonSignals {
        args.push("--disable-blink-features=AutomationControlled".to_string());
    }
    // A disposable per-panel profile must never block startup on a macOS
    // keychain creation prompt.
    #[cfg(target_os = "macos")]
    args.push("--use-mock-keychain".to_string());
    args.extend(launch.extra_args.iter().cloned());
    args.push("about:blank".to_string());
    Ok(args)
}

fn validate_extra_args(extra_args: &[String], automation_disclosure: AutomationDisclosurePolicy) -> Result<()> {
    for argument in extra_args {
        let Some(switch) = argument
            .strip_prefix("--")
            .or_else(|| argument.strip_prefix('-'))
            .or_else(|| argument.strip_prefix('/'))
        else {
            continue;
        };
        let name = switch.split(['=', ':']).next().unwrap_or(switch).to_ascii_lowercase();
        let overrides_disclosure = automation_disclosure == AutomationDisclosurePolicy::MinimizeCommonSignals
            && matches!(
                name.as_str(),
                "enable-automation" | "disable-blink-features" | "enable-blink-features"
            );
        if name.starts_with("remote-debugging-")
            || matches!(name.as_str(), "remote-allow-origins" | "user-data-dir")
            || overrides_disclosure
        {
            return Err(ChromeError::ProtectedExtraArg(argument.clone()));
        }
    }
    Ok(())
}

pub(super) fn spawn_process(command: Command) -> std::io::Result<ProcessChild> {
    let mut command = command;
    #[cfg(target_os = "linux")]
    locale::apply(&mut command);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Give each launched browser or service an isolated process group so
        // teardown and the parent-death watchdog can terminate its whole tree.
        command.process_group(0);
    }
    let child = command.spawn()?;
    #[cfg(unix)]
    let watchdog = match parent_death::ParentDeathWatchdog::arm(child.id()) {
        Ok(watchdog) => Some(watchdog),
        Err(error) => {
            tracing::warn!(
                pid = child.id(),
                "failed to arm parent-death watchdog; continuing without it: {error}"
            );
            None
        }
    };
    Ok(ProcessChild {
        child,
        #[cfg(unix)]
        watchdog,
    })
}

pub(super) fn take_stderr(child: &mut ProcessChild) -> Option<ChildStderr> {
    child.take_stderr()
}

/// Kill and reap a child with deadline-bounded status polling.
pub(super) fn kill_and_reap(
    child: &mut ProcessChild,
    timeout: Duration,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    if let Some(status) = poll_and_cleanup_exited_tree(child)? {
        return Ok(Some(status));
    }
    terminate_process_tree(child)?;
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = poll_and_cleanup_exited_tree(child)? {
            return Ok(Some(status));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Reap an exited process leader and immediately terminate any descendants
/// still living in its owned process tree. `WebDriver` services can exit before
/// the browser they launched, leaving a locked profile behind unless the
/// process group is cleaned at the point the exit is observed.
pub(super) fn poll_and_cleanup_exited_tree(
    child: &mut ProcessChild,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    let status = child.try_wait()?;
    if status.is_some() {
        cleanup_reaped_process_tree(child)?;
    }
    Ok(status)
}

#[cfg(unix)]
pub(super) fn signal_leader_term(child: &ProcessChild) -> bool {
    let pid = child.id().to_string();
    Command::new("/bin/kill")
        .args(["-TERM", "--", pid.as_str()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(unix)]
pub(super) fn signal_process_group_term(child: &mut ProcessChild) -> bool {
    let process_group = format!("-{}", child.id());
    let signalled = Command::new("/bin/kill")
        .args(["-TERM", "--", process_group.as_str()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if signalled {
        // SIGTERM was delivered to the watchdog in this group as well; reap it
        // now so process-group liveness polling observes only real descendants.
        child.stop_watchdog();
    }
    signalled
}

#[cfg(unix)]
pub(super) fn process_group_alive(pgid: u32) -> bool {
    let process_group = format!("-{pgid}");
    Command::new("/bin/kill")
        .args(["-0", "--", process_group.as_str()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(unix)]
pub(super) fn cleanup_reaped_process_tree(child: &mut ProcessChild) -> std::io::Result<()> {
    // This runs immediately after reaping the exact retained child handle.
    // The Unix process group remains addressable while an owned descendant is
    // alive, even after its leader has exited.
    terminate_process_tree(child)
}

#[cfg(unix)]
fn terminate_process_tree(child: &mut ProcessChild) -> std::io::Result<()> {
    let process_group = format!("-{}", child.id());
    let tree_killed = Command::new("/bin/kill")
        // GNU kill otherwise accepts a negative PID as another option and
        // can report success without signaling the process group.
        .args(["-KILL", "--", process_group.as_str()])
        // The status drives the exact-child fallback below. Do not leak a
        // partial process-group diagnostic when that fallback still reaps the
        // owned Chrome tree successfully.
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    let result = if tree_killed {
        Ok(())
    } else {
        match child.try_wait() {
            Ok(Some(_)) => Ok(()),
            Ok(None) => child.kill(),
            Err(error) => Err(error),
        }
    };
    if result.is_ok() {
        // Stop the watchdog only after a kill was sent. If no kill could be
        // sent, it stays armed and still ends the tree when this process dies.
        child.stop_watchdog();
    }
    result
}

impl Drop for ChromeProcess {
    fn drop(&mut self) {
        if self.kill() {
            self.control.clear(&self.child);
        }
    }
}

/// Resolve a configured command (absolute path or PATH name) or fall back to
/// the standard candidate list.
///
/// # Errors
/// Returns `ChromeError::NoBinary` when no candidate resolves.
pub fn resolve_binary(command: &str) -> Result<PathBuf> {
    let path = Path::new(command);
    if path.is_absolute() {
        if path.is_file() {
            return Ok(path.to_path_buf());
        }
        return Err(ChromeError::NoBinary);
    }
    if path.is_file() {
        return Ok(path.to_path_buf());
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return Err(ChromeError::NoBinary);
    };
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(command);
        if is_executable_file(&candidate) {
            return Ok(candidate);
        }
    }
    Err(ChromeError::NoBinary)
}

/// Resolve using an explicit command or the standard candidate list.
///
/// # Errors
/// Returns `ChromeError::NoBinary` when no candidate resolves.
pub fn resolve_binary_or_default(command: &Option<String>) -> Result<PathBuf> {
    if let Some(command) = command
        && !command.trim().is_empty()
    {
        return resolve_binary(command);
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for name in BINARY_CANDIDATES {
            for dir in std::env::split_paths(&path_var) {
                let candidate = dir.join(name);
                if is_executable_file(&candidate) {
                    return Ok(candidate);
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    for candidate in standard_installations() {
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(ChromeError::NoBinary)
}

/// Standard macOS install locations (browsers installed as `.app` bundles
/// are not on `PATH`), in preference order.
#[cfg(target_os = "macos")]
fn standard_installations() -> Vec<PathBuf> {
    vec![
        PathBuf::from("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
        PathBuf::from("/Applications/Chromium.app/Contents/MacOS/Chromium"),
        PathBuf::from("/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"),
        PathBuf::from("/Applications/Brave Browser.app/Contents/MacOS/Brave Browser"),
        PathBuf::from("/Applications/Arc.app/Contents/MacOS/Arc"),
    ]
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.is_file() && path.metadata().is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_existing_binary() {
        // The running test binary always exists and is portable.
        let exe = std::env::current_exe().unwrap();
        let resolved = resolve_binary(exe.to_str().unwrap()).unwrap();
        assert_eq!(resolved, exe);
    }

    #[cfg(unix)]
    #[test]
    fn resolves_unix_shell() {
        // /bin/sh is present on every supported Unix platform.
        let resolved = resolve_binary("/bin/sh").unwrap();
        assert_eq!(resolved, PathBuf::from("/bin/sh"));
    }

    #[test]
    fn rejects_missing_binary() {
        assert!(matches!(
            resolve_binary("/definitely/not/a/real/binary"),
            Err(ChromeError::NoBinary)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn profile_directory_permissions_are_private_and_existing_modes_are_tightened() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().expect("temp dir");
        let profile_dir = root.path().join("profile");
        std::fs::create_dir(&profile_dir).expect("profile dir");
        std::fs::set_permissions(&profile_dir, std::fs::Permissions::from_mode(0o755))
            .expect("permissive profile mode");

        prepare_profile_dir(&profile_dir).expect("private profile dir");

        let mode = std::fs::metadata(&profile_dir)
            .expect("profile metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn process_control_force_terminates_and_reaps_the_exact_child() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 30"]);
        let child = spawn_process(command).unwrap_or_else(|error| panic!("spawn test child: {error}"));
        let child = Arc::new(Mutex::new(child));
        let control = ChromeProcessControl::default();
        control.register(&child);

        assert!(!control.is_reaped());
        assert!(control.terminate(Duration::from_secs(2)));
        assert!(control.is_reaped());
        assert!(
            child
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .try_wait()
                .is_ok_and(|status| status.is_some())
        );
    }

    #[cfg(unix)]
    #[test]
    fn process_control_force_honors_deadline_while_child_handle_is_busy() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 30"]);
        let child = Arc::new(Mutex::new(
            spawn_process(command).unwrap_or_else(|error| panic!("spawn test child: {error}")),
        ));
        let control = ChromeProcessControl::default();
        control.register(&child);
        let child_guard = child.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let worker_control = control.clone();
        let worker = std::thread::spawn(move || {
            let started = Instant::now();
            let terminated = worker_control.terminate(Duration::from_millis(20));
            (terminated, started.elapsed())
        });

        let (terminated, elapsed) = worker.join().unwrap_or_else(|error| std::panic::resume_unwind(error));
        assert!(!terminated);
        assert!(elapsed < Duration::from_millis(500));
        drop(child_guard);
        assert!(control.terminate(Duration::from_secs(2)));
    }

    #[cfg(unix)]
    #[test]
    fn process_control_waits_for_late_child_registration_before_succeeding() {
        let control = ChromeProcessControl::default();
        let worker_control = control.clone();
        let (started_tx, started_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _ = started_tx.send(());
            let _ = result_tx.send(worker_control.terminate(Duration::from_secs(2)));
        });
        started_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap_or_else(|error| panic!("wait for cleanup worker: {error}"));
        assert!(matches!(
            result_rx.recv_timeout(Duration::from_millis(50)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));

        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 30"]);
        let child = Arc::new(Mutex::new(
            spawn_process(command).unwrap_or_else(|error| panic!("spawn late test child: {error}")),
        ));
        control.register(&child);

        assert!(
            result_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap_or_else(|error| panic!("wait for forced cleanup: {error}"))
        );
        worker.join().unwrap_or_else(|error| std::panic::resume_unwind(error));
        assert!(control.is_reaped());
        assert!(
            child
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .try_wait()
                .is_ok_and(|status| status.is_some())
        );
    }

    #[test]
    fn process_control_succeeds_after_spawn_settles_without_a_child() {
        let control = ChromeProcessControl::default();
        let worker_control = control.clone();
        let (started_tx, started_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _ = started_tx.send(());
            let _ = result_tx.send(worker_control.terminate(Duration::from_secs(2)));
        });
        started_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap_or_else(|error| panic!("wait for cleanup worker: {error}"));
        assert!(matches!(
            result_rx.recv_timeout(Duration::from_millis(50)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));

        control.mark_registration_settled();

        assert!(
            result_rx
                .recv_timeout(Duration::from_secs(1))
                .unwrap_or_else(|error| panic!("wait for settled cleanup: {error}"))
        );
        worker.join().unwrap_or_else(|error| std::panic::resume_unwind(error));
    }

    #[test]
    fn parses_ws_url_variants() {
        assert_eq!(
            parse_devtools_ws_url("DevTools listening on ws://127.0.0.1:37677/devtools/browser/70f45c84-x"),
            Some("ws://127.0.0.1:37677/devtools/browser/70f45c84-x".to_string())
        );
        assert_eq!(parse_devtools_ws_url("something else"), None);
    }

    #[test]
    fn rejects_extra_args_that_override_managed_browser_switches() {
        for arguments in [
            vec!["--remote-debugging-port=9222".to_string()],
            vec!["-remote-debugging-address=0.0.0.0".to_string()],
            vec!["/remote-debugging-address=0.0.0.0".to_string()],
            vec!["/remote-debugging-port:9222".to_string()],
            vec!["--remote-debugging-address".to_string(), "0.0.0.0".to_string()],
            vec!["--remote-debugging-pipe".to_string()],
            vec!["--remote-allow-origins=https://example.com".to_string()],
            vec!["-remote-allow-origins=https://example.com".to_string()],
            vec!["--user-data-dir".to_string(), "/tmp/shared".to_string()],
            vec!["/user-data-dir=C:\\shared".to_string()],
            vec!["--REMOTE-DEBUGGING-ADDRESS=0.0.0.0".to_string()],
            vec!["--Remote-Allow-Origins=https://example.com".to_string()],
            vec!["/USER-DATA-DIR:C:\\shared".to_string()],
            vec!["--enable-automation".to_string()],
            vec!["--disable-blink-features=Foo".to_string()],
            vec!["--enable-blink-features=AutomationControlled".to_string()],
        ] {
            assert!(matches!(
                validate_extra_args(&arguments, AutomationDisclosurePolicy::MinimizeCommonSignals),
                Err(ChromeError::ProtectedExtraArg(_))
            ));
        }
    }

    #[test]
    fn accepts_unmanaged_extra_args() {
        assert!(
            validate_extra_args(
                &[
                    "--force-device-scale-factor=2".to_string(),
                    "--disable-extensions".to_string(),
                    "--disable-gpu".to_string(),
                ],
                AutomationDisclosurePolicy::MinimizeCommonSignals,
            )
            .is_ok()
        );
    }

    #[test]
    fn default_launch_uses_gpu_negotiation_and_minimizes_common_disclosure() {
        let launch = ChromeLaunch {
            command: "chrome".to_string(),
            profile_dir: PathBuf::from("profile"),
            width: 1280,
            height: 800,
            headless: true,
            extra_args: Vec::new(),
            automation_disclosure: AutomationDisclosurePolicy::MinimizeCommonSignals,
            background_windows: false,
            x11_display: None,
        };
        let args = launch_args(&launch, 49_152).unwrap_or_default();

        assert!(args.iter().any(|argument| argument == "--headless=new"));
        assert!(args.iter().any(|argument| argument == "--remote-debugging-port=49152"));
        assert!(!args.iter().any(|argument| argument == "--disable-gpu"));
        assert!(
            args.iter()
                .any(|argument| argument == "--disable-blink-features=AutomationControlled")
        );
        assert_eq!(args.last().map(String::as_str), Some("about:blank"));
    }

    #[test]
    fn browser_default_launch_preserves_the_port_zero_signal() {
        let launch = ChromeLaunch {
            command: "chrome".to_string(),
            profile_dir: PathBuf::from("profile"),
            width: 1280,
            height: 800,
            headless: false,
            extra_args: Vec::new(),
            automation_disclosure: AutomationDisclosurePolicy::BrowserDefault,
            background_windows: false,
            x11_display: None,
        };
        let args = launch_args(&launch, 0).unwrap_or_default();

        assert!(!args.iter().any(|argument| argument == "--headless=new"));
        assert!(args.iter().any(|argument| argument == "--remote-debugging-port=0"));
        assert!(!args.iter().any(|argument| argument == "--no-startup-window"));
    }

    #[test]
    fn a_headed_launch_with_background_windows_opens_no_window_of_its_own() {
        let mut launch = ChromeLaunch {
            command: "chrome".to_string(),
            profile_dir: PathBuf::from("profile"),
            width: 1280,
            height: 800,
            headless: false,
            extra_args: Vec::new(),
            automation_disclosure: AutomationDisclosurePolicy::BrowserDefault,
            background_windows: true,
            x11_display: None,
        };
        let args = launch_args(&launch, 0).unwrap_or_default();
        assert!(args.iter().any(|argument| argument == "--no-startup-window"));
        launch.headless = true;
        let args = launch_args(&launch, 0).unwrap_or_default();
        assert!(!args.iter().any(|argument| argument == "--no-startup-window"));
    }

    #[test]
    fn devtools_port_conflicts_are_retryable_startup_errors() {
        assert!(
            ChromeError::NoDevtools("bind() failed: Address already in use".to_string()).is_devtools_port_conflict()
        );
        assert!(
            ChromeError::DevtoolsTimeout("Only one usage of each socket address is permitted".to_string())
                .is_devtools_port_conflict()
        );
        assert!(
            ChromeError::NoDevtools("Cannot start http server for devtools.".to_string()).is_devtools_port_conflict()
        );
        assert!(!ChromeError::NoDevtools("profile is locked".to_string()).is_devtools_port_conflict());
    }

    #[test]
    fn browser_default_disclosure_allows_caller_owned_blink_switches() {
        let launch = ChromeLaunch {
            command: "chrome".to_string(),
            profile_dir: PathBuf::from("profile"),
            width: 1280,
            height: 800,
            headless: true,
            extra_args: vec!["--enable-blink-features=ExperimentalFoo".to_string()],
            automation_disclosure: AutomationDisclosurePolicy::BrowserDefault,
            background_windows: false,
            x11_display: None,
        };
        let args = launch_args(&launch, 0).unwrap_or_default();

        assert!(args.iter().any(|argument| argument == "--remote-debugging-port=0"));
        assert!(
            args.iter()
                .all(|argument| argument != "--disable-blink-features=AutomationControlled")
        );
        assert!(
            args.iter()
                .any(|argument| argument == "--enable-blink-features=ExperimentalFoo")
        );
        assert_eq!(args.last().map(String::as_str), Some("about:blank"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn headed_launch_applies_x11_display_only_to_child_command() {
        let mut launch = ChromeLaunch {
            command: "chrome".to_string(),
            profile_dir: PathBuf::from("profile"),
            width: 1280,
            height: 800,
            headless: false,
            extra_args: Vec::new(),
            automation_disclosure: AutomationDisclosurePolicy::MinimizeCommonSignals,
            background_windows: false,
            x11_display: Some(":97".to_string()),
        };
        let mut headed = Command::new("chrome");
        apply_launch_environment(&mut headed, &launch);
        assert!(
            headed
                .get_envs()
                .any(|(key, value)| key == "DISPLAY" && value == Some(std::ffi::OsStr::new(":97")))
        );

        launch.headless = true;
        let mut headless = Command::new("chrome");
        apply_launch_environment(&mut headless, &launch);
        assert!(headless.get_envs().all(|(key, _)| key != "DISPLAY"));
    }

    #[cfg(unix)]
    #[test]
    fn graceful_shutdown_waits_for_clean_exit_before_sigterm_or_sigkill() {
        let root = tempfile::tempdir().expect("tempdir");
        let marker = root.path().join("flushed");
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            "sleep 0.15; printf 'clean' > \"$1\"",
            "graceful-clean-test",
            &marker.display().to_string(),
        ]);
        let child = spawn_process(command).expect("spawn child");
        let control = ChromeProcessControl::default();
        let mut process = ChromeProcess::from_child_for_test(child, control.clone());

        assert!(process.graceful_shutdown(Duration::from_secs(2), Duration::from_secs(1)));
        assert!(control.is_reaped());
        assert_eq!(std::fs::read_to_string(&marker).expect("marker"), "clean");
    }

    #[cfg(unix)]
    #[test]
    fn graceful_shutdown_escalates_to_leader_sigterm_and_allows_flush() {
        let root = tempfile::tempdir().expect("tempdir");
        let ready = root.path().join("ready");
        let flushed = root.path().join("flushed");
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            "trap 'sleep 0.15; printf flushed > \"$2\"; exit 0' TERM; printf ready > \"$1\"; while :; do sleep 0.05; done",
            "graceful-term-test",
            &ready.display().to_string(),
            &flushed.display().to_string(),
        ]);
        let child = spawn_process(command).expect("spawn child");
        let control = ChromeProcessControl::default();
        let mut process = ChromeProcess::from_child_for_test(child, control.clone());

        let ready_deadline = Instant::now() + Duration::from_secs(2);
        while !ready.is_file() && Instant::now() < ready_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(ready.is_file(), "child did not install SIGTERM handler");

        assert!(process.graceful_shutdown(Duration::from_millis(50), Duration::from_secs(2)));
        assert!(control.is_reaped());
        assert_eq!(std::fs::read_to_string(&flushed).expect("flushed"), "flushed");
    }

    #[cfg(unix)]
    #[test]
    fn graceful_shutdown_falls_back_to_sigkill_when_sigterm_is_ignored() {
        let root = tempfile::tempdir().expect("tempdir");
        let ready = root.path().join("ready");
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            "trap '' TERM; printf ready > \"$1\"; sleep 30",
            "graceful-kill-test",
            &ready.display().to_string(),
        ]);
        let child = spawn_process(command).expect("spawn child");
        let control = ChromeProcessControl::default();
        let mut process = ChromeProcess::from_child_for_test(child, control.clone());

        let ready_deadline = Instant::now() + Duration::from_secs(2);
        while !ready.is_file() && Instant::now() < ready_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(ready.is_file());

        assert!(process.graceful_shutdown(Duration::from_millis(50), Duration::from_millis(150)));
        assert!(control.is_reaped());
    }

    #[cfg(unix)]
    #[test]
    fn emergency_terminate_preempts_graceful_shutdown_without_waiting_for_flush_window() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 30"]);
        let child = spawn_process(command).expect("spawn child");
        let control = ChromeProcessControl::default();
        let mut process = ChromeProcess::from_child_for_test(child, control.clone());

        let worker_control = control.clone();
        let worker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            let started = Instant::now();
            let reaped = worker_control.terminate(Duration::from_secs(2));
            (reaped, started.elapsed())
        });

        let started = Instant::now();
        assert!(process.graceful_shutdown(Duration::from_secs(10), Duration::from_secs(5)));
        let graceful_elapsed = started.elapsed();
        let (terminated, terminate_elapsed) = worker.join().expect("worker");

        assert!(terminated);
        assert!(
            terminate_elapsed < Duration::from_secs(1),
            "terminate took {terminate_elapsed:?}"
        );
        assert!(
            graceful_elapsed < Duration::from_secs(2),
            "graceful wait was not preempted: {graceful_elapsed:?}"
        );
        assert!(control.is_reaped());
    }
}
