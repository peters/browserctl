//! A standalone remote host against a loopback `WebDriver` provider: it opens a
//! session for a configured target, answers usage and allocations, releases
//! the session on close and on stdin end, and never shows a credential value.
// Unix only: the host checks the modes of the host file and the credential files, and the
// recovery test kills the host with SIGKILL.
#![cfg(unix)]

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const USER: &str = "fixture-user";
const KEY: &str = "fixture-key-0d9f";
/// A 1x1 PNG.
const PIXEL: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==";

#[derive(Clone, Debug)]
struct Seen {
    method: String,
    path: String,
    authorization: Option<String>,
}

/// How the fixture provider answers the release request of one exact session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Release {
    /// Accepted, as a W3C grid answers a delete.
    Accepted,
    /// Refused with a server error after the session ended, as a grid under
    /// load answers a delete of a session it already stopped.
    Refused,
}

/// A loopback provider. Sessions in `ended` answer as gone, as after the
/// provider's own idle timeout.
struct Provider {
    endpoint: String,
    seen: Arc<Mutex<Vec<Seen>>>,
    ended: Arc<Mutex<BTreeSet<String>>>,
}

fn provider() -> Provider {
    provider_answering(Release::Accepted)
}

fn provider_answering(release: Release) -> Provider {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind provider");
    let endpoint = format!("http://{}/wd/hub", listener.local_addr().expect("address"));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let ended = Arc::new(Mutex::new(BTreeSet::new()));
    let (record, gone) = (Arc::clone(&seen), Arc::clone(&ended));
    std::thread::spawn(move || {
        let mut sessions = 0;
        for stream in listener.incoming().flatten() {
            let Some(request) = read_request(&stream) else { continue };
            let (status, body) = answer(&request, &mut sessions, &mut gone.lock().expect("ended"), release);
            record.lock().expect("record").push(request);
            let body = body.to_string();
            let _ = write!(
                &stream,
                "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    Provider { endpoint, seen, ended }
}

fn read_request(stream: &TcpStream) -> Option<Seen> {
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();
    let mut length = 0;
    let mut authorization = None;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).ok()?;
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        let (name, value) = header.split_once(':')?;
        match name.to_ascii_lowercase().as_str() {
            "content-length" => length = value.trim().parse().ok()?,
            "authorization" => authorization = Some(value.trim().to_owned()),
            _ => {}
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    Some(Seen {
        method,
        path,
        authorization,
    })
}

fn answer(request: &Seen, sessions: &mut u32, ended: &mut BTreeSet<String>, release: Release) -> (u16, Value) {
    let path = request.path.as_str();
    if request.method == "POST" && path == "/wd/hub/session" {
        *sessions += 1;
        return (
            200,
            json!({"value": {"sessionId": format!("fixture-{sessions}"), "capabilities": {
                "browserName": "chrome", "platformName": "linux", "browserVersion": "1"
            }}}),
        );
    }
    let session = path
        .strip_prefix("/wd/hub/session/")
        .map(|rest| rest.split('/').next().unwrap_or_default().to_owned());
    if let Some(session) = session {
        if ended.contains(&session) {
            return (
                404,
                json!({"value": {"error": "invalid session id", "message": "gone"}}),
            );
        }
        if request.method == "DELETE" && !path.ends_with("/window") {
            ended.insert(session);
            if release == Release::Refused {
                return (
                    500,
                    json!({"value": {"error": "unknown error", "message": "fixture release refused"}}),
                );
            }
        }
    }
    let value = if path.ends_with("/screenshot") {
        json!(PIXEL)
    } else if path.ends_with("/window/rect") {
        json!({"x": 0, "y": 0, "width": 1280, "height": 800})
    } else if path.ends_with("/window/handles") {
        json!(["window-1"])
    } else if path.ends_with("/window") && request.method == "GET" {
        json!("window-1")
    } else if path.ends_with("/url") && request.method == "GET" {
        json!("about:blank")
    } else if path.ends_with("/title") {
        json!("")
    } else {
        Value::Null
    };
    (200, json!({ "value": value }))
}

fn private(path: &Path, text: &str, mode: u32) {
    std::fs::write(path, text).expect("write");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("mode");
}

struct Host {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next: u64,
}

impl Host {
    fn start(root: &Path, endpoint: &str) -> Self {
        Self::start_with_allocation_timeout(root, endpoint, 120)
    }

    fn start_with_allocation_timeout(root: &Path, endpoint: &str, allocation_timeout_seconds: u32) -> Self {
        private(&root.join("user"), &format!("{USER}\n"), 0o600);
        private(&root.join("key"), KEY, 0o600);
        let host_file = format!(
            "browser:\n  remote:\n    providers:\n      grid:\n        adapter: webdriver\n        endpoint: {endpoint}\n        \
             authentication: {{ kind: basic, username_ref: user, password_ref: key }}\n        \
             limits: {{ allocation_timeout_seconds: {allocation_timeout_seconds} }}\n    targets:\n      desktop:\n        \
             provider: grid\n        browser_name: chrome\n        platform_name: linux\n        \
             device: {{ kind: any }}\ncredential_files:\n  grid:\n    \
             user: {}\n    key: {}\n",
            root.join("user").display(),
            root.join("key").display()
        );
        private(&root.join("host.yaml"), &host_file, 0o600);
        let mut child = Command::new(env!("CARGO_BIN_EXE_browserctl"))
            .args(["mcp", "--standalone", "--config"])
            .arg(root.join("host.yaml"))
            .env("HOME", root)
            .env("HORIZON_BROWSER_ROOT", root.join(".horizon"))
            .env_remove("HORIZON_BROWSER_ACTOR")
            .env_remove("HORIZON_BROWSER_CONFIG")
            .env("RUST_LOG", "warn")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start the standalone host");
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        let mut host = Self {
            child,
            stdin,
            stdout,
            next: 1,
        };
        host.call(
            "initialize",
            &json!({"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}),
        );
        host.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        host
    }

    fn send(&mut self, message: &Value) {
        let stdin = self.stdin.as_mut().expect("stdin");
        writeln!(stdin, "{message}").expect("write");
        stdin.flush().expect("flush");
    }

    fn call(&mut self, method: &str, params: &Value) -> Value {
        let id = self.next;
        self.next += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let mut line = String::new();
            assert!(
                self.stdout.read_line(&mut line).expect("read") > 0,
                "host closed stdout"
            );
            let message: Value = serde_json::from_str(&line).expect("json-rpc");
            if message["id"] == id {
                return message;
            }
        }
    }

    /// The tool's structured result, or its error text.
    fn tool(&mut self, name: &str, arguments: &Value) -> Result<Value, String> {
        let reply = self.call("tools/call", &json!({"name": name, "arguments": arguments}));
        let result = &reply["result"];
        let text = result["content"][0]["text"].as_str().unwrap_or_default().to_owned();
        if result["isError"] == true {
            return Err(text);
        }
        Ok(serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    /// Close stdin and wait for the exit; returns the success and stderr.
    fn finish(mut self) -> (bool, String) {
        self.stdin.take();
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = self.child.try_wait().expect("wait") {
                break status;
            }
            assert!(Instant::now() < deadline, "the host did not exit after stdin closed");
            std::thread::sleep(Duration::from_millis(50));
        };
        let mut stderr = String::new();
        self.child
            .stderr
            .take()
            .expect("stderr")
            .read_to_string(&mut stderr)
            .expect("stderr");
        (status.success(), stderr)
    }
}

fn deletes(seen: &Mutex<Vec<Seen>>) -> Vec<Seen> {
    seen.lock()
        .expect("seen")
        .iter()
        .filter(|seen| {
            seen.method == "DELETE"
                && seen
                    .path
                    .strip_prefix("/wd/hub/session/")
                    .is_some_and(|session| !session.contains('/'))
        })
        .cloned()
        .collect()
}

#[test]
fn a_configured_target_opens_answers_and_is_released_on_close_and_on_exit() {
    let root = tempfile::tempdir().expect("root");
    let Provider { endpoint, seen, .. } = provider();
    let mut host = Host::start(root.path(), &endpoint);

    let created = host
        .tool("browser_create", &json!({"target": "desktop"}))
        .expect("create");
    let panel = created["panel"]["panel_id"].as_str().expect("panel id").to_owned();
    let new_session = seen.lock().expect("seen")[0].clone();
    assert_eq!(
        (new_session.method.as_str(), new_session.path.as_str()),
        ("POST", "/wd/hub/session")
    );
    assert_eq!(
        new_session.authorization.as_deref(),
        Some("Basic Zml4dHVyZS11c2VyOmZpeHR1cmUta2V5LTBkOWY="),
        "the header comes from the credential files, without the final line break"
    );
    let listed = host.tool("browser_list", &json!({})).expect("list");
    assert!(listed.to_string().contains(&panel), "{listed}");

    let usage = host.tool("browser_provider_usage", &json!({})).expect("usage");
    assert_eq!(usage["providers"][0]["provider"], "grid", "{usage}");
    assert_eq!(usage["providers"][0]["local_session_limit"], 1, "{usage}");
    let held = host
        .tool("browser_remote_allocations", &json!({"operation": "list"}))
        .expect("allocations");
    assert_eq!(held["allocations"][0]["provider"], "grid", "{held}");
    assert_eq!(held["allocations"][0]["status"], "in_use", "{held}");
    assert!(
        held["allocations"][0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("close the panel first")),
        "{held}"
    );

    let refused = host
        .tool("browser_create", &json!({"allow_additional": true}))
        .unwrap_err();
    assert!(refused.contains("target_required"), "{refused}");

    host.tool("browser_close", &json!({"panel_id": panel})).expect("close");
    let released = deletes(&seen);
    assert_eq!(released.len(), 1, "close releases the session once: {released:?}");
    assert_eq!(released[0].path, "/wd/hub/session/fixture-1");
    let after = host
        .tool("browser_remote_allocations", &json!({"operation": "list"}))
        .expect("allocations after close");
    assert_eq!(after["allocations"][0]["status"], "released", "{after}");

    host.tool("browser_create", &json!({"target": "desktop"}))
        .expect("second create");
    let (success, stderr) = host.finish();
    assert!(success, "{stderr}");
    let released = deletes(&seen);
    assert_eq!(released.len(), 2, "stdin end releases the open session: {released:?}");
    assert_eq!(released[1].path, "/wd/hub/session/fixture-2");
    assert!(!stderr.contains(KEY) && !stderr.contains(USER), "{stderr}");
    let holds = root.path().join(".horizon").join("standalone-remote-holds");
    let left: Vec<_> = walk(&holds);
    assert!(
        left.is_empty(),
        "a host that released everything leaves no files: {left:?}"
    );
}

#[test]
fn a_release_the_provider_refused_is_closed_when_its_session_record_proves_absence() {
    let root = tempfile::tempdir().expect("root");
    let Provider { endpoint, seen, .. } = provider_answering(Release::Refused);
    let mut host = Host::start(root.path(), &endpoint);

    let created = host
        .tool("browser_create", &json!({"target": "desktop"}))
        .expect("create");
    let panel = created["panel"]["panel_id"].as_str().expect("panel id").to_owned();
    // The provider refuses the release request of a session it already ended.
    host.tool("browser_close", &json!({"panel_id": panel}))
        .expect("the close is confirmed by the exact session record");

    let released = deletes(&seen);
    assert_eq!(released.len(), 1, "the release request was sent once: {released:?}");
    let recorded = seen.lock().expect("seen").clone();
    assert!(
        recorded
            .iter()
            .any(|seen| seen.method == "GET" && seen.path == "/wd/hub/session/fixture-1/url"),
        "the exact session record decided the close: {recorded:?}"
    );
    let after = host
        .tool("browser_remote_allocations", &json!({"operation": "list"}))
        .expect("allocations after close");
    assert_eq!(after["allocations"][0]["status"], "released", "{after}");

    let (success, stderr) = host.finish();
    assert!(success, "{stderr}");
    let holds = root.path().join(".horizon").join("standalone-remote-holds");
    assert!(walk(&holds).is_empty(), "the released hold leaves no files");
}

fn walk(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            files.extend(walk(&path));
        } else {
            files.push(path);
        }
    }
    files
}

#[test]
fn a_host_after_a_killed_host_checks_its_session_at_the_provider() {
    let root = tempfile::tempdir().expect("root");
    let provider = provider();
    let mut first = Host::start(root.path(), &provider.endpoint);
    first
        .tool("browser_create", &json!({"target": "desktop"}))
        .expect("create");
    first.child.kill().expect("kill the first host");
    first.child.wait().expect("reap the first host");

    let mut second = Host::start(root.path(), &provider.endpoint);
    let held = settled(&mut second);
    assert_eq!(held["provider"], "grid", "{held}");
    assert_eq!(held["status"], "active", "the provider still runs the session: {held}");

    // The provider ends the idle session itself; reconciling then releases the hold.
    provider.ended.lock().expect("ended").insert("fixture-1".into());
    let reference = held["reference"].as_str().expect("reference").to_owned();
    second
        .tool(
            "browser_remote_allocations",
            &json!({"operation": "reconcile", "reference": reference}),
        )
        .expect("reconcile");
    let held = settled(&mut second);
    assert_eq!(held["status"], "released", "{held}");
    let (success, stderr) = second.finish();
    assert!(success, "{stderr}");
    let holds = root.path().join(".horizon").join("standalone-remote-holds");
    assert!(walk(&holds).is_empty(), "the released hold leaves no files");
}

/// The first allocation once its check at the provider finished.
fn settled(host: &mut Host) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let listed = host
            .tool("browser_remote_allocations", &json!({"operation": "list"}))
            .expect("allocations");
        let first = listed["allocations"][0].clone();
        if first.is_object() && first["status"] != "reconciling" {
            return first;
        }
        assert!(
            Instant::now() < deadline,
            "the allocation check did not finish: {listed}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Start a provider whose first `POST /wd/hub/session` waits on `gate` before
/// answering, while every subsequent request (such as `DELETE /session/{id}`)
/// runs immediately on its own thread.
fn gated_provider(gate: mpsc::Receiver<()>) -> (String, Arc<Mutex<Vec<Seen>>>, mpsc::Receiver<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind gated provider");
    let endpoint = format!("http://{}/wd/hub", listener.local_addr().expect("address"));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let ended = Arc::new(Mutex::new(BTreeSet::new()));
    let sessions = Arc::new(Mutex::new(0u32));
    let (arrived_tx, arrived_rx) = mpsc::channel();
    let gate = Arc::new(Mutex::new(Some(gate)));
    let arrived = Arc::new(Mutex::new(Some(arrived_tx)));
    let record = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let record = Arc::clone(&record);
            let ended = Arc::clone(&ended);
            let sessions = Arc::clone(&sessions);
            let gate = Arc::clone(&gate);
            let arrived = Arc::clone(&arrived);
            std::thread::spawn(move || {
                let Some(request) = read_request(&stream) else { return };
                record.lock().expect("record").push(request.clone());
                if request.method == "POST"
                    && request.path == "/wd/hub/session"
                    && let Some(waiter) = gate.lock().expect("gate").take()
                {
                    if let Some(tx) = arrived.lock().expect("arrived").take() {
                        let _ = tx.send(());
                    }
                    if waiter.recv().is_err() {
                        return;
                    }
                }
                let mut count = sessions.lock().expect("sessions");
                let mut gone = ended.lock().expect("ended");
                let (status, body) = answer(&request, &mut count, &mut gone, Release::Accepted);
                drop(gone);
                drop(count);
                let body = body.to_string();
                let _ = write!(
                    &stream,
                    "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    (endpoint, seen, arrived_rx)
}

#[test]
fn create_timeout_during_allocation_reports_pending_then_identity_unavailable_without_close_prompt() {
    let root = tempfile::tempdir().expect("root");
    let (release_tx, release_rx) = mpsc::channel();
    let (endpoint, seen, arrived_rx) = gated_provider(release_rx);
    let mut host = Host::start_with_allocation_timeout(root.path(), &endpoint, 10);

    let error = host
        .tool("browser_create", &json!({"target": "desktop", "timeout_millis": 5000}))
        .unwrap_err();
    arrived_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("provider received New Session");
    assert!(error.contains("remote_allocation_pending"), "{error}");
    assert!(error.contains("browser_remote_allocations"), "{error}");

    let panels = host.tool("browser_list", &json!({})).expect("list");
    assert_eq!(panels["panels"].as_array().map(Vec::len), Some(0), "{panels}");

    let listed = host
        .tool("browser_remote_allocations", &json!({"operation": "list"}))
        .expect("allocations while pending");
    let allocations = listed["allocations"].as_array().expect("array");
    assert_eq!(allocations.len(), 1, "{listed}");
    let reference = allocations[0]["reference"].as_str().expect("reference").to_owned();
    assert!(
        error.contains(&reference),
        "create error must name the safe reference {reference}: {error}"
    );
    assert_eq!(allocations[0]["status"], "pending", "{listed}");
    let message = allocations[0]["message"].as_str().expect("message");
    assert!(
        !message.to_ascii_lowercase().contains("close the panel first"),
        "pending allocation without a panel must not instruct closing a panel: {message}"
    );
    assert!(message.contains("waiting for a provider response"), "{message}");

    // Hold remains counted while allocation is pending, and New Session is not replayed.
    let second = host
        .tool("browser_create", &json!({"target": "desktop", "timeout_millis": 5000}))
        .unwrap_err();
    assert!(second.contains("remote_session_limit_reached"), "{second}");

    // Wait past the 10s provider allocation timeout; no identity arrived so hold stays.
    let deadline = Instant::now() + Duration::from_secs(12);
    let after = loop {
        let current = host
            .tool(
                "browser_remote_allocations",
                &json!({"operation": "reconcile", "reference": reference}),
            )
            .expect("reconcile");
        if current["allocations"][0]["status"] != "pending" {
            break current;
        }
        assert!(
            Instant::now() < deadline,
            "allocation did not reach identity_unavailable: {current}"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(after["allocations"][0]["status"], "identity_unavailable", "{after}");
    let new_sessions = seen
        .lock()
        .expect("seen")
        .iter()
        .filter(|request| request.method == "POST" && request.path == "/wd/hub/session")
        .count();
    assert_eq!(new_sessions, 1, "New Session must never be replayed");

    drop(release_tx);
    let (success, _stderr) = host.finish();
    assert!(!success, "host with an unconfirmed hold exits non-zero");
}

#[test]
fn late_session_response_after_create_timeout_releases_exact_session_and_frees_capacity() {
    let root = tempfile::tempdir().expect("root");
    let (release_tx, release_rx) = mpsc::channel();
    let (endpoint, seen, arrived_rx) = gated_provider(release_rx);
    let mut host = Host::start_with_allocation_timeout(root.path(), &endpoint, 15);

    let error = host
        .tool("browser_create", &json!({"target": "desktop", "timeout_millis": 5000}))
        .unwrap_err();
    arrived_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("provider received New Session");
    assert!(error.contains("remote_allocation_pending"), "{error}");

    let panels = host.tool("browser_list", &json!({})).expect("list");
    assert_eq!(panels["panels"].as_array().map(Vec::len), Some(0), "{panels}");

    let pending = host
        .tool("browser_remote_allocations", &json!({"operation": "list"}))
        .expect("allocations while pending");
    assert_eq!(pending["allocations"][0]["status"], "pending", "{pending}");
    let reference = pending["allocations"][0]["reference"]
        .as_str()
        .expect("reference")
        .to_owned();
    assert!(error.contains(&reference), "{error}");

    // Deliver the late successful session response after create already timed out.
    release_tx.send(()).expect("deliver late response");
    let deadline = Instant::now() + Duration::from_secs(10);
    let after = loop {
        let current = host
            .tool("browser_remote_allocations", &json!({"operation": "list"}))
            .expect("allocations after late response");
        if current["allocations"][0]["status"] == "released" {
            break current;
        }
        assert!(Instant::now() < deadline, "late session was not released: {current}");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(after["allocations"][0]["reference"], reference, "{after}");
    let released = deletes(&seen);
    assert_eq!(
        released.len(),
        1,
        "late session must be deleted exactly once: {released:?}"
    );
    assert_eq!(released[0].path, "/wd/hub/session/fixture-1");
    let new_sessions = seen
        .lock()
        .expect("seen")
        .iter()
        .filter(|request| request.method == "POST" && request.path == "/wd/hub/session")
        .count();
    assert_eq!(new_sessions, 1, "New Session must not be replayed");

    // Once exact release is confirmed, capacity is available for a new create.
    let created = host
        .tool("browser_create", &json!({"target": "desktop"}))
        .expect("second create after confirmed release");
    let panel = created["panel"]["panel_id"].as_str().expect("panel id").to_owned();
    host.tool("browser_close", &json!({"panel_id": panel})).expect("close");
    let (success, stderr) = host.finish();
    assert!(success, "{stderr}");
}
