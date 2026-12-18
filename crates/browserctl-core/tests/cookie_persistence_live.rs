//! Live verification that persistent cookies, `localStorage`, and `IndexedDB`
//! survive clean browser close + relaunch on the same profile directory, and
//! that shared-session tabs share both persistent and session cookies live.
//!
//! Ignored in CI; run with
//! `cargo test -p browserctl-core --test cookie_persistence_live -- --ignored`.

#![cfg(unix)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use browserctl_core::session::{SharedBrowserSession, start_shared_session};
use browserctl_core::{
    AgentAction, AgentActionResult, BackendKind, BrowserActionOutcome, BrowserConfig, BrowserControlAction,
    BrowserControlValue, BrowserCoordination, BrowserEvent, BrowserSession, BrowserSessionConfig, CoordinationSignals,
    CoordinationState, FrameSlot, VideoCaptureHandle, start_session,
};

const SET_PAGE: &str = r"<!doctype html><title>cookie-set</title><body><script>
localStorage.setItem('ls_key', 'ls_val');
const req = indexedDB.open('persist_db', 1);
req.onupgradeneeded = () => req.result.createObjectStore('kv');
req.onsuccess = () => {
  const tx = req.result.transaction('kv', 'readwrite');
  tx.objectStore('kv').put('idb_val', 'idb_key');
  tx.oncomplete = () => { window.__PERSIST_RESULT = { set_done: true }; };
};
</script></body>";

fn check_page(http_cookie: &str) -> String {
    let encoded_cookie = serde_json::to_string(http_cookie).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        r"<!doctype html><title>cookie-check</title><body><script>
const req = indexedDB.open('persist_db', 1);
req.onupgradeneeded = () => req.result.createObjectStore('kv');
req.onsuccess = () => {{
  const tx = req.result.transaction('kv', 'readonly');
  const get = tx.objectStore('kv').get('idb_key');
  get.onsuccess = () => {{
    window.__PERSIST_RESULT = {{
      http_cookie: {encoded_cookie},
      doc_cookie: document.cookie,
      local_storage: localStorage.getItem('ls_key'),
      indexed_db: get.result ?? null
    }};
  }};
}};
</script></body>"
    )
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

#[derive(Debug, Default)]
struct EvalQueue {
    served: AtomicU64,
    armed: AtomicBool,
    results: Mutex<Vec<AgentActionResult>>,
}

impl EvalQueue {
    fn arm(&self) {
        self.armed.store(true, Ordering::Release);
    }

    fn wait_for_json(&self) -> serde_json::Value {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            let found = self
                .results
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .rev()
                .find_map(|result| match &result.outcome {
                    BrowserActionOutcome::Completed {
                        value: BrowserControlValue::Json { value },
                    } if !value.is_null() => Some(value.clone()),
                    _ => None,
                });
            if let Some(value) = found {
                return value;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let snapshot = self
            .results
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        panic!("evaluation result did not arrive; observed results: {snapshot:?}");
    }
}

impl BrowserCoordination for EvalQueue {
    fn prepare(&self, _panel_local_id: &str, _timeout: Duration) -> bool {
        true
    }

    fn initialize(&self, _panel_local_id: &str, _state: &CoordinationState) -> std::io::Result<()> {
        Ok(())
    }

    fn update(&self, _panel_local_id: &str, _state: &CoordinationState) -> std::io::Result<()> {
        Ok(())
    }

    fn set_user_active(&self, _panel_local_id: &str, _active: bool) -> std::io::Result<()> {
        Ok(())
    }

    fn signals(&self, _panel_local_id: &str) -> std::io::Result<CoordinationSignals> {
        if !self.armed.load(Ordering::Acquire) {
            return Ok(CoordinationSignals::default());
        }
        let seq = self.served.fetch_add(1, Ordering::AcqRel);
        Ok(CoordinationSignals {
            owner: None,
            handoff: None,
            actions: vec![AgentAction {
                action_id: format!("eval-{seq}"),
                actor: "live-test".to_string(),
                requested_at_millis: now_millis(),
                action: BrowserControlAction::Evaluate {
                    expression: "window.__PERSIST_RESULT ?? null".to_string(),
                    timeout_millis: Some(5_000),
                },
            }],
        })
    }

    fn acknowledge_handoff(&self, _panel_local_id: &str, _request_id: &str) -> std::io::Result<bool> {
        Ok(false)
    }

    fn complete_action(&self, _panel_local_id: &str, result: &AgentActionResult) -> std::io::Result<()> {
        self.results
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(result.clone());
        Ok(())
    }

    fn remove(&self, _panel_local_id: &str, _timeout: Duration) -> bool {
        true
    }
}

#[test]
#[ignore = "requires a local Chromium browser"]
fn chromium_exclusive_session_persists_cookies_and_storage_across_relaunch() {
    assert_exclusive_persistence(BackendKind::ChromiumCdp);
}

#[test]
#[ignore = "requires a local Firefox browser and geckodriver"]
fn firefox_exclusive_session_persists_cookies_and_storage_across_relaunch() {
    assert_exclusive_persistence(BackendKind::FirefoxBidi);
}

#[test]
#[ignore = "requires a local Chromium browser"]
fn chromium_shared_session_shares_live_cookies_and_persists_across_relaunch() {
    let addr = start_fixture_server();
    let temp = session_tempdir();
    let profile_root = temp.path().join("profiles");
    let downloads_root = temp.path().join("downloads");

    // 1. Open page 1 in a shared Chromium session and set persistent + session cookies + localStorage.
    let shared = SharedBrowserSession::new("shared-profile".to_string());
    let (page1, _slot1, queue1) = launch_shared(
        &shared,
        "page-1",
        &profile_root,
        &downloads_root,
        format!("http://{addr}/set"),
    );
    wait_for_ready(&page1);
    queue1.arm();
    assert_eq!(queue1.wait_for_json()["set_done"], true);

    // 2. Open page 2 in the SAME shared session and verify BOTH persistent and session cookies are shared live.
    let (page2, _slot2, queue2) = launch_shared(
        &shared,
        "page-2",
        &profile_root,
        &downloads_root,
        format!("http://{addr}/check"),
    );
    wait_for_ready(&page2);
    queue2.arm();
    let live_result = queue2.wait_for_json();
    let live_http = live_result["http_cookie"].as_str().unwrap_or_default();
    assert!(
        live_http.contains("persist_cookie=p_value"),
        "shared sibling must see persistent cookie live: {live_result}"
    );
    assert!(
        live_http.contains("session_cookie=s_value"),
        "shared sibling must see session cookie live: {live_result}"
    );
    assert_eq!(live_result["local_storage"], "ls_val", "{live_result}");
    assert_eq!(live_result["indexed_db"], "idb_val", "{live_result}");

    // 3. Cleanly close both pages so the shared browser flushes and exits.
    assert!(page1.shutdown_signal().wait(Duration::from_secs(15)));
    assert!(page2.shutdown_signal().wait(Duration::from_secs(15)));
    assert!(shared.is_idle());

    // 4. Relaunch a fresh shared session on the same profile directory and verify persistent state survived.
    let relaunched = SharedBrowserSession::new("shared-profile".to_string());
    let (page3, _slot3, queue3) = launch_shared(
        &relaunched,
        "page-3",
        &profile_root,
        &downloads_root,
        format!("http://{addr}/check"),
    );
    wait_for_ready(&page3);
    queue3.arm();
    let after_restart = queue3.wait_for_json();
    let restart_http = after_restart["http_cookie"].as_str().unwrap_or_default();
    assert!(
        restart_http.contains("persist_cookie=p_value"),
        "persistent cookie must survive shared-browser restart: {after_restart}"
    );
    assert_eq!(after_restart["local_storage"], "ls_val", "{after_restart}");
    assert_eq!(after_restart["indexed_db"], "idb_val", "{after_restart}");
    assert!(page3.shutdown_signal().wait(Duration::from_secs(15)));
}

fn assert_exclusive_persistence(backend: BackendKind) {
    let addr = start_fixture_server();
    let temp = session_tempdir();
    let profile_root = temp.path().join("profiles");
    let downloads_root = temp.path().join("downloads");

    // 1. First run: set persistent cookie, session cookie, localStorage, and IndexedDB, then shut down cleanly.
    let (first, _slot1, queue1) = launch_exclusive(
        backend,
        "persist-panel",
        &profile_root,
        &downloads_root,
        format!("http://{addr}/set"),
    );
    wait_for_ready(&first);
    queue1.arm();
    assert_eq!(queue1.wait_for_json()["set_done"], true);
    assert!(first.shutdown_signal().wait(Duration::from_secs(15)));

    // 2. Second run on the exact same profile: verify persistent cookie, localStorage, and IndexedDB survived.
    let (second, _slot2, queue2) = launch_exclusive(
        backend,
        "persist-panel",
        &profile_root,
        &downloads_root,
        format!("http://{addr}/check"),
    );
    wait_for_ready(&second);
    queue2.arm();
    let result = queue2.wait_for_json();
    let http_cookie = result["http_cookie"].as_str().unwrap_or_default();
    assert!(
        http_cookie.contains("persist_cookie=p_value"),
        "persistent cookie must survive close + relaunch ({backend:?}): {result}"
    );
    assert_eq!(result["local_storage"], "ls_val", "{backend:?}: {result}");
    assert_eq!(result["indexed_db"], "idb_val", "{backend:?}: {result}");
    assert!(second.shutdown_signal().wait(Duration::from_secs(15)));
}

fn launch_exclusive(
    backend: BackendKind,
    panel_id: &str,
    profile_root: &std::path::Path,
    downloads_root: &std::path::Path,
    url: String,
) -> (BrowserSession, Arc<FrameSlot>, Arc<EvalQueue>) {
    let frame_slot = Arc::new(FrameSlot::new());
    let queue = Arc::new(EvalQueue::default());
    let session = start_session(BrowserSessionConfig {
        browser: BrowserConfig {
            backend,
            profile_root: Some(profile_root.to_path_buf()),
            downloads_root: Some(downloads_root.to_path_buf()),
            ..BrowserConfig::default()
        },
        panel_local_id: panel_id.to_string(),
        initial_url: Some(url),
        width: 800,
        height: 600,
        frame_slot: Arc::clone(&frame_slot),
        coordination: Some(queue.clone()),
        capture_directory: None,
        video: Arc::new(VideoCaptureHandle::default()),
        remote: None,
    })
    .expect("start exclusive session");
    (session, frame_slot, queue)
}

fn launch_shared(
    group: &SharedBrowserSession,
    panel_id: &str,
    profile_root: &std::path::Path,
    downloads_root: &std::path::Path,
    url: String,
) -> (BrowserSession, Arc<FrameSlot>, Arc<EvalQueue>) {
    let frame_slot = Arc::new(FrameSlot::new());
    let queue = Arc::new(EvalQueue::default());
    let session = start_shared_session(
        BrowserSessionConfig {
            browser: BrowserConfig {
                backend: BackendKind::ChromiumCdp,
                profile_root: Some(profile_root.to_path_buf()),
                downloads_root: Some(downloads_root.to_path_buf()),
                ..BrowserConfig::default()
            },
            panel_local_id: panel_id.to_string(),
            initial_url: Some(url),
            width: 800,
            height: 600,
            frame_slot: Arc::clone(&frame_slot),
            coordination: Some(queue.clone()),
            capture_directory: None,
            video: Arc::new(VideoCaptureHandle::default()),
            remote: None,
        },
        group.clone(),
    )
    .expect("start shared session");
    (session, frame_slot, queue)
}

fn session_tempdir() -> tempfile::TempDir {
    let base = std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| home.join("Horizon"))
        .filter(|base| std::fs::create_dir_all(base).is_ok())
        .unwrap_or_else(std::env::temp_dir);
    tempfile::tempdir_in(base).expect("tempdir")
}

fn start_fixture_server() -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture");
    let addr = listener.local_addr().expect("addr");
    thread::spawn(move || serve_fixture(&listener));
    addr
}

fn serve_fixture(listener: &TcpListener) {
    let _ = listener.set_nonblocking(false);
    while let Ok((mut stream, _)) = listener.accept() {
        let mut buf = [0_u8; 4096];
        let read = stream.read(&mut buf).unwrap_or(0);
        let request = String::from_utf8_lossy(&buf[..read]);
        let path = request.split_whitespace().nth(1).unwrap_or("/");
        let cookie_header = request
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("cookie").then(|| value.trim().to_string())
            })
            .unwrap_or_default();
        if path == "/set" {
            let body = SET_PAGE.as_bytes();
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: text/html; charset=utf-8\r\n\
                 Set-Cookie: persist_cookie=p_value; Path=/; Max-Age=86400\r\n\
                 Set-Cookie: session_cookie=s_value; Path=/\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(body);
        } else {
            let page = check_page(&cookie_header);
            let body = page.as_bytes();
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: text/html; charset=utf-8\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(body);
        }
    }
}

fn wait_for_ready(session: &BrowserSession) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut warnings = Vec::new();
    while Instant::now() < deadline {
        while let Ok(event) = session.event_rx.try_recv() {
            match event {
                BrowserEvent::Ready => return,
                BrowserEvent::Warning(message) => warnings.push(message),
                BrowserEvent::Stopped { code } => {
                    panic!("session stopped before ready (code={code:?}, warnings={warnings:?})")
                }
                _ => {}
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("session did not become ready (warnings={warnings:?})");
}
