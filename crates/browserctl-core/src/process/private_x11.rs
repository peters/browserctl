//! A process-owned private X11 server for local Linux Firefox panels.
//!
//! One Xvfb server is shared by the local Firefox sessions of this process.
//! It listens only on the local socket, uses a private wildcard cookie in a
//! file that only the owner can read, and lets Xvfb pick a free display number.
//! The parent-death watchdog of `spawn_process` terminates the server if the
//! owning process dies.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::{ChildStdout, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::{ProcessChild, kill_and_reap, resolve_binary, spawn_process};

const XAUTHORITY_NAME: &[u8] = b"MIT-MAGIC-COOKIE-1";
const FAMILY_WILD: u16 = 0xFFFF;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PrivateX11Display {
    pub(crate) display: String,
    pub(crate) authority: PathBuf,
}

struct RunningPrivateX11 {
    display: PrivateX11Display,
    child: ProcessChild,
    _stdout: ChildStdout,
}

static PRIVATE_X11: OnceLock<Mutex<Option<RunningPrivateX11>>> = OnceLock::new();

/// Return the shared private display, starting Xvfb when it is not running.
///
/// # Errors
///
/// Returns why a private display could not be started. The caller can then
/// keep the configured headless launch.
pub(crate) fn acquire_private_x11() -> Result<PrivateX11Display, String> {
    let mut guard = PRIVATE_X11
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(running) = guard.as_mut() {
        match running.child.try_wait() {
            Ok(None) => return Ok(running.display.clone()),
            Ok(Some(_)) | Err(_) => {
                if let Some(mut old) = guard.take() {
                    discard(&mut old);
                }
            }
        }
    }
    let started = start_private_x11()?;
    let display = started.display.clone();
    *guard = Some(started);
    Ok(display)
}

fn discard(running: &mut RunningPrivateX11) {
    let _ = kill_and_reap(&mut running.child, Duration::from_secs(2));
    let _ = std::fs::remove_file(&running.display.authority);
}

fn start_private_x11() -> Result<RunningPrivateX11, String> {
    let binary = resolve_binary("Xvfb").map_err(|error| format!("private X11 display requires Xvfb: {error}"))?;
    let authority = write_authority_file()?;
    let mut command = Command::new(binary);
    command
        .args(["-displayfd", "1", "-auth"])
        .arg(&authority)
        .args(["-screen", "0", "1600x1000x24", "-nolisten", "tcp"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = match spawn_process(command) {
        Ok(child) => child,
        Err(error) => {
            let _ = std::fs::remove_file(&authority);
            return Err(format!("failed to start Xvfb: {error}"));
        }
    };
    let Some(mut stdout) = child.take_stdout() else {
        let _ = kill_and_reap(&mut child, Duration::from_secs(2));
        let _ = std::fs::remove_file(&authority);
        return Err("Xvfb did not expose its display number pipe".to_string());
    };
    let mut line = Vec::new();
    let mut byte = [0_u8; 1];
    let read = loop {
        match stdout.read(&mut byte) {
            Ok(0) => break Err("Xvfb exited before announcing its display".to_string()),
            Ok(_) if byte[0] == b'\n' => break Ok(()),
            Ok(_) => line.push(byte[0]),
            Err(error) => break Err(format!("failed to read the Xvfb display number: {error}")),
        }
    };
    if let Err(error) = read {
        let _ = kill_and_reap(&mut child, Duration::from_secs(2));
        let _ = std::fs::remove_file(&authority);
        return Err(error);
    }
    let Ok(number) = String::from_utf8(line)
        .ok()
        .and_then(|value| value.trim().parse::<u16>().ok())
        .ok_or_else(|| "Xvfb returned an invalid display number".to_string())
    else {
        let _ = kill_and_reap(&mut child, Duration::from_secs(2));
        let _ = std::fs::remove_file(&authority);
        return Err("Xvfb returned an invalid display number".to_string());
    };
    Ok(RunningPrivateX11 {
        display: PrivateX11Display {
            display: format!(":{number}"),
            authority,
        },
        child,
        _stdout: stdout,
    })
}

fn write_authority_file() -> Result<PathBuf, String> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| std::path::Path::new(value).is_absolute() && std::path::Path::new(value).is_dir())
        .map(PathBuf::from);
    if let Some(runtime) = runtime.as_deref() {
        remove_stale_authority_files(runtime);
    }
    let base = runtime.unwrap_or_else(std::env::temp_dir);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    // Snap-confined Firefox can read only the Xauthority names that its
    // AppArmor profile allows in the user runtime directory.
    let path = base.join(format!("xauth_browserctl-{}-{nonce}", std::process::id()));
    let mut cookie = [0_u8; 16];
    File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut cookie))
        .map_err(|error| format!("failed to read the X11 cookie: {error}"))?;
    let bytes = authority_bytes(&cookie);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|error| format!("failed to create the X11 authority file: {error}"))?;
    file.write_all(&bytes)
        .map_err(|error| format!("failed to write the X11 authority file: {error}"))?;
    Ok(path)
}

fn remove_stale_authority_files(runtime: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(runtime) else {
        return;
    };
    let current = std::process::id();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(rest) = name.strip_prefix("xauth_browserctl-") else {
            continue;
        };
        let Some(pid) = rest.split('-').next().and_then(|value| value.parse::<u32>().ok()) else {
            continue;
        };
        if pid != current && !std::path::Path::new("/proc").join(pid.to_string()).exists() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn authority_bytes(cookie: &[u8; 16]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(2 + 2 + 2 + 2 + XAUTHORITY_NAME.len() + 2 + cookie.len());
    bytes.extend_from_slice(&FAMILY_WILD.to_be_bytes());
    bytes.extend_from_slice(&0_u16.to_be_bytes());
    bytes.extend_from_slice(&0_u16.to_be_bytes());
    bytes.extend_from_slice(&u16::try_from(XAUTHORITY_NAME.len()).unwrap_or(u16::MAX).to_be_bytes());
    bytes.extend_from_slice(XAUTHORITY_NAME);
    bytes.extend_from_slice(&u16::try_from(cookie.len()).unwrap_or(u16::MAX).to_be_bytes());
    bytes.extend_from_slice(cookie);
    bytes
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn authority_file_holds_one_private_wildcard_cookie() {
        let cookie = [0x5a_u8; 16];
        let bytes = authority_bytes(&cookie);
        assert_eq!(&bytes[0..2], &[0xFF, 0xFF]);
        assert_eq!(&bytes[2..6], &[0, 0, 0, 0]);
        assert_eq!(&bytes[6..8], &[0, 18]);
        assert_eq!(&bytes[8..26], XAUTHORITY_NAME);
        assert_eq!(&bytes[26..28], &[0, 16]);
        assert_eq!(&bytes[28..], &cookie);
    }

    #[test]
    fn an_available_private_display_is_reused() {
        if resolve_binary("Xvfb").is_err() {
            return;
        }
        let first = acquire_private_x11().unwrap_or_else(|error| panic!("start private Xvfb: {error}"));
        let second = acquire_private_x11().unwrap_or_else(|error| panic!("reuse private Xvfb: {error}"));
        assert_eq!(first, second);
        assert!(first.display.starts_with(':'));
        let metadata = std::fs::metadata(&first.authority).expect("authority metadata");
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    }
}
