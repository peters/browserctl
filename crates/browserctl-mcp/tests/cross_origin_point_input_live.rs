//! Live cross-origin and nested cross-origin viewport pointer, wheel, and keyboard
//! verification across public MCP `browser_act` point clicks and direct
//! `BrowserCommand::Input` user/mirrored steering.
//!
//! Ignored in CI; run with
//! `cargo test -p browserctl-mcp --test cross_origin_point_input_live -- --ignored --nocapture`.

#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use browserctl_control::manifest::ManifestCoordination;
use browserctl_core::session::{SharedSessionGroup, start_shared_session};
use browserctl_core::{
    BackendKind, BrowserButton, BrowserCommand, BrowserConfig, BrowserEvent, BrowserInput, BrowserKey,
    BrowserModifiers, BrowserSession, BrowserSessionConfig, FrameSlot, start_session,
};
use serde_json::{Value, json};

const TOP_PAGE: &str = r#"<!doctype html><title>top-point-fixture</title>
<style>
  body { margin: 0; font: 16px sans-serif; }
  #top-btn { position: absolute; left: 20px; top: 16px; width: 140px; height: 36px; }
  #top-word { position: absolute; left: 180px; top: 16px; width: 160px; height: 36px; line-height: 36px; user-select: text; }
  #top-drag { position: absolute; left: 360px; top: 16px; width: 200px; height: 36px; background: #ddd; user-select: none; }
  #outer { position: absolute; left: 20px; top: 70px; width: 800px; height: 520px; border: 0; }
</style>
<button id="top-btn" type="button">top button</button>
<div id="top-word">AlphaBravo</div>
<div id="top-drag">top drag</div>
<iframe id="outer" src="http://localhost:__OUTER_PORT__/outer.html"></iframe>
<div style="height: 3000px"></div>
<script>
window.state = {
  iframeClicks: 0,
  topClicks: 0,
  topDblClicks: 0,
  topContextMenus: 0,
  topSelection: "",
  topDragDelta: 0,
  topDragButtons: 0,
  outer: null,
  nested: null,
  events: []
};
let dragStart = null;
for (const type of ["pointerdown", "mousedown", "mouseup", "click"]) {
  addEventListener(type, (e) => {
    if (e.target && e.target.id === "outer" && type === "click") {
      window.state.iframeClicks += 1;
    }
  }, true);
}
const topBtn = document.getElementById("top-btn");
topBtn.addEventListener("click", (e) => { if (e.isTrusted) window.state.topClicks += 1; });
topBtn.addEventListener("contextmenu", (e) => {
  e.preventDefault();
  if (e.isTrusted && e.button === 2) window.state.topContextMenus += 1;
});
const topWord = document.getElementById("top-word");
topWord.addEventListener("dblclick", (e) => {
  if (e.isTrusted) {
    window.state.topDblClicks += 1;
    window.state.topSelection = String(window.getSelection());
  }
});
const topDrag = document.getElementById("top-drag");
topDrag.addEventListener("mousedown", (e) => { if (e.isTrusted) dragStart = e.clientX; });
addEventListener("mousemove", (e) => {
  if (dragStart !== null && e.isTrusted && (e.buttons & 1) === 1) {
    window.state.topDragButtons += 1;
  }
});
addEventListener("mouseup", (e) => {
  if (dragStart !== null && e.isTrusted) {
    window.state.topDragDelta = e.clientX - dragStart;
    dragStart = null;
  }
});
addEventListener("message", (e) => {
  const data = e.data || {};
  if (data.source === "outer") {
    window.state.outer = data.snapshot;
    if (data.event) window.state.events.push(["outer", data.event]);
    if (data.snapshot && data.snapshot.ready) document.body.setAttribute("data-outer-ready", "");
  } else if (data.source === "nested") {
    window.state.nested = data.snapshot;
    if (data.event) window.state.events.push(["nested", data.event]);
    if (data.snapshot && data.snapshot.ready) document.body.setAttribute("data-nested-ready", "");
  }
});
</script>"#;

const OUTER_PAGE: &str = r#"<!doctype html><title>outer-frame</title>
<style>
  body { margin: 0; font: 16px sans-serif; overflow: hidden; }
  #outer-label { position: absolute; left: 20px; top: 16px; width: 160px; height: 40px; display: flex; align-items: center; background: #eef; }
  #outer-input { position: absolute; left: 200px; top: 16px; width: 180px; height: 36px; box-sizing: border-box; }
  #outer-action { position: absolute; left: 400px; top: 16px; width: 160px; height: 40px; line-height: 40px; user-select: text; background: #efe; }
  #outer-drag { position: absolute; left: 580px; top: 16px; width: 190px; height: 40px; background: #fee; user-select: none; }
  #outer-scroll { position: absolute; left: 20px; top: 80px; width: 340px; height: 120px; overflow-y: auto; background: #f5f5ff; }
  #nested { position: absolute; left: 20px; top: 220px; width: 740px; height: 260px; border: 0; }
</style>
<label id="outer-label"><input type="checkbox" id="outer-check"> check</label>
<input type="text" id="outer-input" value="">
<div id="outer-action">FrameWord</div>
<div id="outer-drag">drag</div>
<div id="outer-scroll"><div style="height: 1200px">scroll box</div></div>
<iframe id="nested" src="http://127.0.0.1:__NESTED_PORT__/nested.html"></iframe>
<script>
const crossOrigin = (() => {
  try { return !Boolean(window.parent.document.title); } catch (_) { return true; }
})();
const snapshot = {
  ready: true,
  crossOrigin,
  checked: false,
  pointerdowns: 0,
  mousedowns: 0,
  clicks: 0,
  changes: 0,
  dblclicks: 0,
  contextmenus: 0,
  selection: "",
  dragDelta: 0,
  dragButtons: 0,
  wheels: 0,
  scrollTop: 0,
  value: ""
};
function report(event) {
  snapshot.checked = document.getElementById("outer-check").checked;
  snapshot.scrollTop = document.getElementById("outer-scroll").scrollTop;
  snapshot.value = document.getElementById("outer-input").value;
  const sel = String(window.getSelection());
  if (sel.length > 0) snapshot.selection = sel;
  window.top.postMessage({ source: "outer", event, snapshot: { ...snapshot } }, "*");
}
const check = document.getElementById("outer-check");
const label = document.getElementById("outer-label");
label.addEventListener("pointerdown", (e) => { if (e.isTrusted) { snapshot.pointerdowns += 1; report("pointerdown"); } }, true);
label.addEventListener("mousedown", (e) => { if (e.isTrusted) { snapshot.mousedowns += 1; report("mousedown"); } }, true);
label.addEventListener("click", (e) => { if (e.isTrusted) { snapshot.clicks += 1; report("click"); } }, true);
check.addEventListener("change", (e) => { if (e.isTrusted) { snapshot.changes += 1; report("change"); } }, true);

const input = document.getElementById("outer-input");
input.addEventListener("focus", () => report("focus"));
input.addEventListener("input", () => report("input"));

const action = document.getElementById("outer-action");
action.addEventListener("dblclick", (e) => {
  if (e.isTrusted) {
    snapshot.dblclicks += 1;
    snapshot.selection = String(window.getSelection());
    report("dblclick");
  }
});
action.addEventListener("mouseup", () => {
  const sel = String(window.getSelection());
  if (sel.length > 0) {
    snapshot.selection = sel;
    report("selection");
  }
});
action.addEventListener("contextmenu", (e) => {
  e.preventDefault();
  if (e.isTrusted && e.button === 2) {
    snapshot.contextmenus += 1;
    report("contextmenu");
  }
});

let dragStart = null;
const dragBox = document.getElementById("outer-drag");
dragBox.addEventListener("mousedown", (e) => { if (e.isTrusted) dragStart = e.clientX; });
addEventListener("mousemove", (e) => {
  if (dragStart !== null && e.isTrusted && (e.buttons & 1) === 1) {
    snapshot.dragButtons += 1;
  }
});
addEventListener("mouseup", (e) => {
  if (dragStart !== null && e.isTrusted) {
    snapshot.dragDelta = e.clientX - dragStart;
    dragStart = null;
    report("drag");
  }
});

const scroller = document.getElementById("outer-scroll");
scroller.addEventListener("wheel", (e) => { if (e.isTrusted) { snapshot.wheels += 1; report("wheel"); } }, { passive: true });
scroller.addEventListener("scroll", () => report("scroll"), { passive: true });
report("ready");
</script>"#;

const NESTED_PAGE: &str = r#"<!doctype html><title>nested-frame</title>
<style>
  body { margin: 0; height: 1500px; font: 16px sans-serif; background: #fffdf5; }
  #nested-label { position: absolute; left: 20px; top: 16px; width: 160px; height: 40px; display: flex; align-items: center; background: #ffe; }
  #nested-input { position: absolute; left: 200px; top: 16px; width: 180px; height: 36px; box-sizing: border-box; }
</style>
<label id="nested-label"><input type="checkbox" id="nested-check"> nested</label>
<input type="text" id="nested-input" value="">
<script>
const crossOriginParent = (() => {
  try { return !Boolean(window.parent.document.title); } catch (_) { return true; }
})();
const crossOriginTop = (() => {
  try { return !Boolean(window.top.document.title); } catch (_) { return true; }
})();
const snapshot = {
  ready: true,
  crossOriginParent,
  crossOriginTop,
  checked: false,
  clicks: 0,
  changes: 0,
  wheels: 0,
  scrollY: 0,
  value: ""
};
function report(event) {
  snapshot.checked = document.getElementById("nested-check").checked;
  snapshot.scrollY = window.scrollY;
  snapshot.value = document.getElementById("nested-input").value;
  window.top.postMessage({ source: "nested", event, snapshot: { ...snapshot } }, "*");
}
const label = document.getElementById("nested-label");
const check = document.getElementById("nested-check");
label.addEventListener("click", (e) => { if (e.isTrusted) { snapshot.clicks += 1; report("click"); } }, true);
check.addEventListener("change", (e) => { if (e.isTrusted) { snapshot.changes += 1; report("change"); } }, true);
const input = document.getElementById("nested-input");
input.addEventListener("input", () => report("input"));
addEventListener("wheel", (e) => { if (e.isTrusted) { snapshot.wheels += 1; report("wheel"); } }, { passive: true });
addEventListener("scroll", () => report("scroll"), { passive: true });
report("ready");
</script>"#;

const SECOND_PAGE: &str = r#"<!doctype html><title>second-wheel-page</title>
<style>
  body { margin: 0; font: 16px sans-serif; }
  #second-frame { position: absolute; left: 20px; top: 20px; width: 400px; height: 180px; border: 0; }
</style>
<iframe id="second-frame" src="http://localhost:__OUTER_PORT__/second-frame.html"></iframe>
<div style="height: 2400px"></div>
<script>
window.secondFrameScroll = 0;
addEventListener("message", (e) => {
  if (e.data && e.data.secondReady) document.body.setAttribute("data-second-ready", "");
  if (e.data && typeof e.data.secondScrollY === "number") {
    window.secondFrameScroll = e.data.secondScrollY;
    if (e.data.secondScrollY > 0) document.title = "second-scrolled";
  }
});
</script>"#;

const SECOND_FRAME: &str = r#"<!doctype html><title>second-frame</title>
<body style="margin:0;height:1400px;background:#eef">
<script>
addEventListener("scroll", () => parent.postMessage({ secondScrollY: window.scrollY }, "*"), { passive: true });
parent.postMessage({ secondReady: true, secondScrollY: 0 }, "*");
</script></body>"#;

struct FixtureServers {
    top_port: u16,
    stop: Arc<AtomicBool>,
    workers: Vec<thread::JoinHandle<()>>,
}

impl FixtureServers {
    fn start() -> Self {
        let primary = TcpListener::bind("127.0.0.1:0").expect("bind primary");
        let nested = TcpListener::bind("127.0.0.1:0").expect("bind nested");
        let top_port = primary.local_addr().expect("primary addr").port();
        let nested_port = nested.local_addr().expect("nested addr").port();
        primary.set_nonblocking(true).expect("nonblocking primary");
        nested.set_nonblocking(true).expect("nonblocking nested");

        let top_html = TOP_PAGE.replace("__OUTER_PORT__", &top_port.to_string());
        let outer_html = OUTER_PAGE.replace("__NESTED_PORT__", &nested_port.to_string());
        let second_html = SECOND_PAGE.replace("__OUTER_PORT__", &top_port.to_string());
        let stop = Arc::new(AtomicBool::new(false));

        let stop_primary = Arc::clone(&stop);
        let primary_worker = thread::spawn(move || {
            serve_loop(&primary, &stop_primary, |path| match path {
                "/outer.html" => &outer_html,
                "/second.html" => &second_html,
                "/second-frame.html" => SECOND_FRAME,
                _ => &top_html,
            });
        });

        let stop_nested = Arc::clone(&stop);
        let nested_worker = thread::spawn(move || {
            serve_loop(&nested, &stop_nested, |_| NESTED_PAGE);
        });

        Self {
            top_port,
            stop,
            workers: vec![primary_worker, nested_worker],
        }
    }

    fn top_url(&self) -> String {
        format!("http://127.0.0.1:{}/top.html", self.top_port)
    }

    fn second_url(&self) -> String {
        format!("http://127.0.0.1:{}/second.html", self.top_port)
    }
}

impl Drop for FixtureServers {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

fn serve_loop<'a>(listener: &TcpListener, stop: &AtomicBool, route: impl Fn(&str) -> &'a str) {
    while !stop.load(Ordering::Acquire) {
        let Ok((mut stream, _)) = listener.accept() else {
            thread::sleep(Duration::from_millis(10));
            continue;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut request = [0_u8; 4096];
        let size = stream.read(&mut request).unwrap_or(0);
        if size == 0 {
            continue;
        }
        let line = String::from_utf8_lossy(&request[..size]);
        let path = line.split_whitespace().nth(1).unwrap_or("/top.html");
        let body = route(path);
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    }
}

struct McpProcess {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    panel_id: String,
}

impl McpProcess {
    fn start(root: &Path, panel_id: &str) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_browserctl-mcp"))
            .env("HORIZON_BROWSER_ROOT", root)
            .env("HORIZON_BROWSER_ACTOR", "point-frame-test")
            .env_remove("HORIZON_BROWSER_HOST_INSTANCE")
            .env("RUST_LOG", "off")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn browserctl-mcp");
        let mut process = Self {
            stdin: child.stdin.take(),
            stdout: BufReader::new(child.stdout.take().expect("mcp stdout")),
            child,
            next_id: 1,
            panel_id: panel_id.to_string(),
        };
        process.request(
            "initialize",
            &json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "point-frame-test", "version": "1" }
            }),
        );
        process.write(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        process
    }

    fn write(&mut self, message: &Value) {
        let stdin = self.stdin.as_mut().expect("mcp stdin");
        serde_json::to_writer(&mut *stdin, message).expect("serialize jsonrpc");
        stdin.write_all(b"\n").expect("newline");
        stdin.flush().expect("flush");
    }

    fn request(&mut self, method: &str, params: &Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.write(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let mut response = String::new();
        self.stdout.read_line(&mut response).expect("read jsonrpc");
        let response: Value = serde_json::from_str(&response).expect("parse jsonrpc");
        assert_eq!(response["id"], id);
        response["result"].clone()
    }

    fn call(&mut self, tool: &str, mut arguments: Value) -> Result<Value, String> {
        arguments["panel_id"] = json!(self.panel_id);
        let result = self.request("tools/call", &json!({ "name": tool, "arguments": arguments }));
        if result["isError"] == true {
            return Err(format!("{tool}: {result}"));
        }
        Ok(result["structuredContent"].clone())
    }

    fn eval(&mut self, expression: &str) -> Value {
        self.call("browser_evaluate", json!({ "expression": expression }))
            .unwrap_or_else(|error| panic!("evaluate `{expression}`: {error}"))["value"]
            .clone()
    }
}

impl Drop for McpProcess {
    fn drop(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
#[ignore = "requires local Chromium, Firefox, geckodriver and loopback sockets"]
fn mcp_point_click_and_typing_reach_cross_origin_and_nested_frames_on_both_backends() {
    let fixture = FixtureServers::start();
    let root = shared_runtime_root();
    let profiles = session_tempdir();

    // Seed the Firefox profile with stale `false` async preferences so the live
    // launch proves `moz:firefoxOptions.prefs` overrides an older profile too.
    let firefox_config = BrowserConfig {
        backend: BackendKind::FirefoxBidi,
        headless: true,
        profile_root: Some(profiles.path().join("profiles")),
        ..BrowserConfig::default()
    };
    let seeded_dir = firefox_config.profile_dir("point-mcp-firefox");
    std::fs::create_dir_all(&seeded_dir).expect("create seeded firefox dir");
    std::fs::write(
        seeded_dir.join("prefs.js"),
        "// Mozilla User Preferences\nuser_pref(\"remote.events.async.mouse.enabled\", false);\nuser_pref(\"remote.events.async.wheel.enabled\", false);\n",
    )
    .expect("seed prefs.js");

    for (backend, panel_id) in [
        (BackendKind::ChromiumCdp, "point-mcp-chromium"),
        (BackendKind::FirefoxBidi, "point-mcp-firefox"),
    ] {
        run_mcp_point_checks(backend, root, &profiles.path().join("profiles"), panel_id, &fixture);
    }
}

fn run_mcp_point_checks(
    backend: BackendKind,
    root: &Path,
    profile_root: &Path,
    panel_id: &str,
    fixture: &FixtureServers,
) {
    with_fixture_session(backend, root, profile_root, panel_id, fixture, |_, _, mcp| {
        verify_mcp_point_clicks(backend, mcp);
        verify_mcp_point_focus_and_typing(backend, mcp);
    });
}

fn verify_mcp_point_clicks(backend: BackendKind, mcp: &mut McpProcess) {
    let initial = mcp.eval("window.state");
    assert_eq!(
        initial["outer"]["crossOrigin"], true,
        "{backend:?}: outer must be cross-origin"
    );
    assert_eq!(
        initial["nested"]["crossOriginParent"], true,
        "{backend:?}: nested must be cross-origin to outer"
    );
    assert_eq!(
        initial["nested"]["crossOriginTop"], true,
        "{backend:?}: nested must be cross-origin to top"
    );

    mcp.call("browser_act", json!({ "action": "click", "x": 90.0, "y": 106.0 }))
        .unwrap_or_else(|error| panic!("{backend:?}: outer point click: {error}"));
    let state = wait_for_eval(mcp, "window.state", |s| s["outer"]["checked"] == true);
    assert_eq!(
        state["iframeClicks"], 0,
        "{backend:?}: parent <iframe> must not swallow the cross-origin point click: {state}"
    );
    assert!(
        state["outer"]["pointerdowns"].as_u64().unwrap_or(0) >= 1,
        "{backend:?}: {state}"
    );
    assert!(
        state["outer"]["mousedowns"].as_u64().unwrap_or(0) >= 1,
        "{backend:?}: {state}"
    );
    assert!(
        state["outer"]["clicks"].as_u64().unwrap_or(0) >= 1,
        "{backend:?}: {state}"
    );
    assert_eq!(state["outer"]["changes"], 1, "{backend:?}: {state}");

    mcp.call("browser_act", json!({ "action": "click", "x": 110.0, "y": 326.0 }))
        .unwrap_or_else(|error| panic!("{backend:?}: nested point click: {error}"));
    let state = wait_for_eval(mcp, "window.state", |s| s["nested"]["checked"] == true);
    assert_eq!(state["iframeClicks"], 0, "{backend:?}: {state}");
    assert_eq!(state["nested"]["changes"], 1, "{backend:?}: {state}");

    mcp.call(
        "browser_act",
        json!({ "action": "click", "x": 455.0, "y": 106.0, "count": 2 }),
    )
    .unwrap_or_else(|error| panic!("{backend:?}: outer double point click: {error}"));
    let state = wait_for_eval(mcp, "window.state", |s| {
        s["outer"]["dblclicks"].as_u64().unwrap_or(0) >= 1
    });
    assert!(
        state["outer"]["selection"]
            .as_str()
            .unwrap_or_default()
            .contains("FrameWord"),
        "{backend:?}: double point click should select FrameWord: {state}"
    );
}

fn verify_mcp_point_focus_and_typing(backend: BackendKind, mcp: &mut McpProcess) {
    mcp.call("browser_act", json!({ "action": "click", "x": 310.0, "y": 104.0 }))
        .unwrap_or_else(|error| panic!("{backend:?}: outer input point click: {error}"));
    for key in ["O", "k"] {
        mcp.call("browser_act", json!({ "action": "press", "key": key }))
            .unwrap_or_else(|error| panic!("{backend:?}: outer press {key}: {error}"));
    }
    let state = wait_for_eval(mcp, "window.state", |s| s["outer"]["value"] == "Ok");
    assert_eq!(state["outer"]["value"], "Ok", "{backend:?}: {state}");

    mcp.call("browser_act", json!({ "action": "click", "x": 330.0, "y": 324.0 }))
        .unwrap_or_else(|error| panic!("{backend:?}: nested input point click: {error}"));
    for key in ["H", "i"] {
        mcp.call("browser_act", json!({ "action": "press", "key": key }))
            .unwrap_or_else(|error| panic!("{backend:?}: nested press {key}: {error}"));
    }
    let state = wait_for_eval(mcp, "window.state", |s| s["nested"]["value"] == "Hi");
    assert_eq!(state["nested"]["value"], "Hi", "{backend:?}: {state}");
}

#[test]
#[ignore = "requires local Chromium, Firefox, geckodriver and loopback sockets"]
fn user_mouse_and_wheel_steering_reach_cross_origin_and_nested_frames_on_both_backends() {
    let fixture = FixtureServers::start();
    let root = shared_runtime_root();
    let profiles = session_tempdir();

    for (backend, panel_id) in [
        (BackendKind::ChromiumCdp, "steer-chromium"),
        (BackendKind::FirefoxBidi, "steer-firefox"),
    ] {
        run_user_steering_checks(backend, root, &profiles.path().join("profiles"), panel_id, &fixture);
    }

    run_shared_firefox_multi_window_wheel_check(root, &profiles.path().join("shared-profiles"), &fixture);
}

fn run_user_steering_checks(
    backend: BackendKind,
    root: &Path,
    profile_root: &Path,
    panel_id: &str,
    fixture: &FixtureServers,
) {
    with_fixture_session(backend, root, profile_root, panel_id, fixture, |session, slot, mcp| {
        dispatch_user_steering_inputs(session);
        verify_user_steering_state(backend, session, mcp);
        verify_scrollbar_and_navigation_wheel(backend, session, slot, mcp, fixture);
    });
}

fn dispatch_user_steering_inputs(session: &BrowserSession) {
    send_mouse_click(session, 90.0, 106.0, BrowserButton::Left, 1);
    send_mouse_click(session, 110.0, 326.0, BrowserButton::Left, 1);
    send_double_click(session, 215.0, 34.0);
    send_double_click(session, 455.0, 106.0);
    send_mouse_click(session, 90.0, 34.0, BrowserButton::Right, 1);
    send_mouse_click(session, 455.0, 106.0, BrowserButton::Right, 1);
    send_drag(session, (380.0, 34.0), (520.0, 34.0));
    send_drag(session, (620.0, 106.0), (760.0, 106.0));

    send_mouse_click(session, 310.0, 104.0, BrowserButton::Left, 1);
    thread::sleep(Duration::from_millis(80));
    send_key_char(session, 'a');
    assert!(session.send(BrowserCommand::Input(BrowserInput::InsertText {
        text: "bc".to_string(),
    })));
    send_mouse_click(session, 330.0, 324.0, BrowserButton::Left, 1);
    thread::sleep(Duration::from_millis(80));
    assert!(session.send(BrowserCommand::Input(BrowserInput::InsertText {
        text: "xyz".to_string(),
    })));

    send_wheel(session, 200.0, 210.0, 240.0);
}

fn verify_user_steering_state(backend: BackendKind, session: &BrowserSession, mcp: &mut McpProcess) {
    let _ = wait_for_eval_allowing_user_active(mcp, "window.state", |s| {
        s["outer"]["checked"] == true
            && s["nested"]["checked"] == true
            && s["topDblClicks"].as_u64().unwrap_or(0) >= 1
            && s["outer"]["dblclicks"].as_u64().unwrap_or(0) >= 1
            && s["topContextMenus"].as_u64().unwrap_or(0) >= 1
            && s["outer"]["contextmenus"].as_u64().unwrap_or(0) >= 1
            && s["topDragDelta"].as_i64().unwrap_or(0) >= 100
            && s["outer"]["dragDelta"].as_i64().unwrap_or(0) >= 100
            && s["outer"]["value"] == "abc"
            && s["nested"]["value"] == "xyz"
            && s["outer"]["scrollTop"].as_f64().unwrap_or(0.0) > 0.0
    });

    send_wheel(session, 540.0, 410.0, 260.0);
    let state = wait_for_eval_allowing_user_active(mcp, "({ state: window.state, scrollY: window.scrollY })", |v| {
        v["state"]["nested"]["scrollY"].as_f64().unwrap_or(0.0) > 0.0
    });

    assert_eq!(
        state["scrollY"].as_f64().unwrap_or(-1.0),
        0.0,
        "{backend:?}: wheel inside cross-origin frames must not scroll top document: {state}"
    );
    assert_eq!(state["state"]["iframeClicks"], 0, "{backend:?}: {state}");
    assert!(
        state["state"]["topSelection"]
            .as_str()
            .unwrap_or_default()
            .contains("AlphaBravo"),
        "{backend:?}: top word selection: {state}"
    );
    assert!(
        state["state"]["outer"]["selection"]
            .as_str()
            .unwrap_or_default()
            .contains("FrameWord"),
        "{backend:?}: cross-origin word selection: {state}"
    );
    assert!(
        state["state"]["topDragButtons"].as_u64().unwrap_or(0) >= 1,
        "{backend:?}: {state}"
    );
    assert!(
        state["state"]["outer"]["dragButtons"].as_u64().unwrap_or(0) >= 1,
        "{backend:?}: {state}"
    );
    assert!(
        state["state"]["outer"]["wheels"].as_u64().unwrap_or(0) >= 1,
        "{backend:?}: {state}"
    );
    assert!(
        state["state"]["nested"]["wheels"].as_u64().unwrap_or(0) >= 1,
        "{backend:?}: {state}"
    );
}

fn verify_scrollbar_and_navigation_wheel(
    backend: BackendKind,
    session: &BrowserSession,
    slot: &FrameSlot,
    mcp: &mut McpProcess,
    fixture: &FixtureServers,
) {
    wait_for_page_scroll_state(session, slot);
    send_drag(session, (895.0, 40.0), (895.0, 260.0));
    let top_scrolled = wait_for_eval_allowing_user_active(mcp, "window.scrollY", |v| v.as_f64().unwrap_or(0.0) > 400.0);
    assert!(
        top_scrolled.as_f64().unwrap_or(0.0) > 400.0,
        "{backend:?}: top-level panel scrollbar drag must scroll the root page: {top_scrolled}"
    );

    assert!(session.send(BrowserCommand::Navigate(fixture.second_url())));
    let _ = wait_for_eval_allowing_user_active(
        mcp,
        "document.body && document.body.hasAttribute('data-second-ready')",
        |v| *v == Value::Bool(true),
    );
    send_wheel(session, 120.0, 100.0, 240.0);
    let second_scroll =
        wait_for_eval_allowing_user_active(mcp, "window.secondFrameScroll", |v| v.as_f64().unwrap_or(0.0) > 0.0);
    assert!(
        second_scroll.as_f64().unwrap_or(0.0) > 0.0,
        "{backend:?}: wheel scroll after navigation must scroll the new page's cross-origin frame"
    );
}

fn with_fixture_session(
    backend: BackendKind,
    root: &Path,
    profile_root: &Path,
    panel_id: &str,
    fixture: &FixtureServers,
    check: impl FnOnce(&BrowserSession, &FrameSlot, &mut McpProcess),
) {
    let slot = Arc::new(FrameSlot::new());
    let session = start_session(BrowserSessionConfig {
        browser: BrowserConfig {
            backend,
            headless: true,
            profile_root: Some(profile_root.to_path_buf()),
            ..BrowserConfig::default()
        },
        panel_local_id: panel_id.to_string(),
        initial_url: Some(fixture.top_url()),
        width: 900,
        height: 700,
        frame_slot: Arc::clone(&slot),
        coordination: Some(Arc::new(ManifestCoordination::default())),
        capture_directory: None,
        video: Arc::default(),
        remote: None,
    })
    .expect("start session");

    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        wait_for_first_frame(&session, &slot);
        let mut mcp = McpProcess::start(root, panel_id);
        mcp.call(
            "browser_wait",
            json!({
                "selector": "body[data-outer-ready][data-nested-ready]",
                "state": "present",
                "timeout_millis": 15_000
            }),
        )
        .unwrap_or_else(|error| panic!("{backend:?}: wait for cross-origin frames: {error}"));
        check(&session, &slot, &mut mcp);
    }));

    assert!(session.send(BrowserCommand::Stop));
    assert!(session.shutdown_signal().wait(Duration::from_secs(15)));
    if let Err(error) = outcome {
        std::panic::resume_unwind(error);
    }
}

fn run_shared_firefox_multi_window_wheel_check(root: &Path, profile_root: &Path, fixture: &FixtureServers) {
    let group = SharedSessionGroup::new_firefox("shared-firefox-wheel".to_string());
    let slot_a = Arc::new(FrameSlot::new());
    let slot_b = Arc::new(FrameSlot::new());
    let make_config = |panel_id: &str, slot: Arc<FrameSlot>| BrowserSessionConfig {
        browser: BrowserConfig {
            backend: BackendKind::FirefoxBidi,
            headless: true,
            profile_root: Some(profile_root.to_path_buf()),
            ..BrowserConfig::default()
        },
        panel_local_id: panel_id.to_string(),
        initial_url: Some(fixture.second_url()),
        width: 900,
        height: 700,
        frame_slot: slot,
        coordination: Some(Arc::new(ManifestCoordination::default())),
        capture_directory: None,
        video: Arc::default(),
        remote: None,
    };

    let page_a = start_shared_session(make_config("shared-a", Arc::clone(&slot_a)), group.clone())
        .expect("start shared firefox page A");
    let page_b =
        start_shared_session(make_config("shared-b", Arc::clone(&slot_b)), group).expect("start shared firefox page B");

    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        wait_for_first_frame(&page_a, &slot_a);
        wait_for_first_frame(&page_b, &slot_b);
        let mut mcp_a = McpProcess::start(root, "shared-a");
        let mut mcp_b = McpProcess::start(root, "shared-b");
        for mcp in [&mut mcp_a, &mut mcp_b] {
            mcp.call(
                "browser_wait",
                json!({
                    "selector": "body[data-second-ready]",
                    "state": "present",
                    "timeout_millis": 15_000
                }),
            )
            .expect("shared firefox second-page ready");
        }

        send_wheel(&page_a, 120.0, 100.0, 200.0);
        let scroll_a1 = wait_for_eval_allowing_user_active(&mut mcp_a, "window.secondFrameScroll", |v| {
            v.as_f64().unwrap_or(0.0) > 0.0
        })
        .as_f64()
        .unwrap_or(0.0);

        send_wheel(&page_b, 120.0, 100.0, 200.0);
        let scroll_b = wait_for_eval_allowing_user_active(&mut mcp_b, "window.secondFrameScroll", |v| {
            v.as_f64().unwrap_or(0.0) > 0.0
        })
        .as_f64()
        .unwrap_or(0.0);
        assert!(scroll_b > 0.0, "shared Firefox window B must wheel-scroll after A");

        send_wheel(&page_a, 120.0, 100.0, 200.0);
        let scroll_a2 = wait_for_eval_allowing_user_active(&mut mcp_a, "window.secondFrameScroll", |v| {
            v.as_f64().unwrap_or(0.0) > scroll_a1
        })
        .as_f64()
        .unwrap_or(0.0);
        assert!(
            scroll_a2 > scroll_a1,
            "shared Firefox window A must continue wheel-scrolling after window B"
        );
    }));

    assert!(page_a.shutdown_signal().wait(Duration::from_secs(15)));
    assert!(page_b.shutdown_signal().wait(Duration::from_secs(15)));
    if let Err(error) = outcome {
        std::panic::resume_unwind(error);
    }
}

fn send_mouse_click(session: &BrowserSession, x: f64, y: f64, button: BrowserButton, click_count: u32) {
    let modifiers = BrowserModifiers::none();
    let mask = match button {
        BrowserButton::Left => 1,
        BrowserButton::Right => 2,
        BrowserButton::Middle => 4,
    };
    if click_count == 1 {
        assert!(session.send(BrowserCommand::Input(BrowserInput::MouseMove {
            x,
            y,
            buttons: 0,
            modifiers,
        })));
    }
    assert!(session.send(BrowserCommand::Input(BrowserInput::MousePress {
        x,
        y,
        button,
        click_count,
        buttons: mask,
        modifiers,
    })));
    assert!(session.send(BrowserCommand::Input(BrowserInput::MouseRelease {
        x,
        y,
        button,
        click_count,
        buttons: 0,
        modifiers,
    })));
}

fn send_double_click(session: &BrowserSession, x: f64, y: f64) {
    send_mouse_click(session, x, y, BrowserButton::Left, 1);
    send_mouse_click(session, x, y, BrowserButton::Left, 2);
}

fn send_drag(session: &BrowserSession, from: (f64, f64), to: (f64, f64)) {
    let modifiers = BrowserModifiers::none();
    assert!(session.send(BrowserCommand::Input(BrowserInput::MouseMove {
        x: from.0,
        y: from.1,
        buttons: 0,
        modifiers,
    })));
    assert!(session.send(BrowserCommand::Input(BrowserInput::MousePress {
        x: from.0,
        y: from.1,
        button: BrowserButton::Left,
        click_count: 1,
        buttons: 1,
        modifiers,
    })));
    for step in 1..=5 {
        let ratio = f64::from(step) / 5.0;
        let x = from.0 + (to.0 - from.0) * ratio;
        let y = from.1 + (to.1 - from.1) * ratio;
        assert!(session.send(BrowserCommand::Input(BrowserInput::MouseMove {
            x,
            y,
            buttons: 1,
            modifiers,
        })));
        thread::sleep(Duration::from_millis(20));
    }
    assert!(session.send(BrowserCommand::Input(BrowserInput::MouseRelease {
        x: to.0,
        y: to.1,
        button: BrowserButton::Left,
        click_count: 1,
        buttons: 0,
        modifiers,
    })));
}

fn send_key_char(session: &BrowserSession, ch: char) {
    let modifiers = BrowserModifiers::none();
    assert!(session.send(BrowserCommand::Input(BrowserInput::KeyDown {
        physical_key: Some(BrowserKey::Char(ch)),
        key: BrowserKey::Char(ch),
        text: Some(ch.to_string()),
        modifiers,
        repeat: false,
        edit_command: None,
    })));
    assert!(session.send(BrowserCommand::Input(BrowserInput::KeyUp {
        physical_key: Some(BrowserKey::Char(ch)),
        key: BrowserKey::Char(ch),
        text: None,
        modifiers,
    })));
}

fn send_wheel(session: &BrowserSession, x: f64, y: f64, delta_y: f64) {
    let modifiers = BrowserModifiers::none();
    assert!(session.send(BrowserCommand::Input(BrowserInput::MouseMove {
        x,
        y,
        buttons: 0,
        modifiers,
    })));
    assert!(session.send(BrowserCommand::Input(BrowserInput::Wheel {
        x,
        y,
        delta_x: 0.0,
        delta_y,
        modifiers,
    })));
}

fn wait_for_first_frame(session: &BrowserSession, slot: &FrameSlot) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut ready = false;
    while Instant::now() < deadline {
        while let Ok(event) = session.event_rx.try_recv() {
            if matches!(event, BrowserEvent::Ready) {
                ready = true;
            }
        }
        if ready && slot.latest().is_some() {
            return;
        }
        thread::sleep(Duration::from_millis(40));
    }
    panic!("session did not become ready with a decoded frame");
}

fn wait_for_page_scroll_state(session: &BrowserSession, slot: &FrameSlot) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if slot.page_scroll_state().is_some() {
            return;
        }
        let _ = session.event_rx.try_recv();
        thread::sleep(Duration::from_millis(40));
    }
    panic!("page scroll state was not sampled");
}

fn wait_for_eval(mcp: &mut McpProcess, expression: &str, accept: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut last = Value::Null;
    while Instant::now() < deadline {
        last = mcp.eval(expression);
        if accept(&last) {
            return last;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("condition on `{expression}` timed out; last value: {last}");
}

fn wait_for_eval_allowing_user_active(
    mcp: &mut McpProcess,
    expression: &str,
    accept: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut last = Value::Null;
    while Instant::now() < deadline {
        match mcp.call("browser_evaluate", json!({ "expression": expression })) {
            Ok(result) => {
                last = result["value"].clone();
                if accept(&last) {
                    return last;
                }
            }
            Err(error) if error.contains("user_active") || error.contains("user is steering") => {}
            Err(error) => panic!("evaluate `{expression}` failed: {error}"),
        }
        thread::sleep(Duration::from_millis(80));
    }
    panic!("condition on `{expression}` timed out; last value: {last}");
}

fn shared_runtime_root() -> &'static Path {
    static ROOT: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    let dir = ROOT.get_or_init(|| {
        let dir = tempfile::tempdir().expect("runtime root");
        browserctl_control::paths::configure_runtime_root(dir.path()).expect("configure runtime root");
        dir
    });
    dir.path()
}

fn session_tempdir() -> tempfile::TempDir {
    let base = std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| home.join("Horizon"))
        .filter(|base| std::fs::create_dir_all(base).is_ok())
        .unwrap_or_else(std::env::temp_dir);
    tempfile::tempdir_in(base).expect("session tempdir")
}
