//! Live checks that a session reports the kind of the focused field, so a host
//! can hide a password while the person types it in an entry field of the host.
//! Ignored in CI; run with `cargo test -p browserctl-core --test field_focus_live -- --ignored`.

#![cfg(unix)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use browserctl_core::{
    BackendKind, BrowserButton, BrowserCommand, BrowserConfig, BrowserInput, BrowserModifiers, BrowserSession,
    BrowserSessionConfig, FieldFocus, FrameSlot, start_session,
};

/// Each target is a 40 px row. `FRAME` is an origin that the page cannot read.
/// The field in a frame is small, so that no scrollbar takes the click.
const FIXTURE: &str = r#"<!doctype html><title>field focus live</title>
<style>body{margin:0}body>*{position:absolute;left:0;width:300px;height:30px;box-sizing:border-box;border:1px solid}</style>
<input id="text" style="top:0">
<input id="password" type="password" style="top:40px">
<div id="host" style="top:80px"></div>
<iframe src="FRAME" style="top:120px"></iframe>
<iframe srcdoc="<style>body{margin:0}</style><input type=password style='width:200px;height:14px'>" style="top:160px"></iframe>
<input type="checkbox" style="top:200px">
<button style="top:240px" onclick="document.getElementById('password').type='text';document.getElementById('password').focus()">show</button>
<closed-field id="closed" style="top:280px"></closed-field>
<script>document.getElementById('closed').attachShadow({mode:'closed'}).innerHTML =
'<input type="password" style="width:290px;height:24px;border:0">';
document.getElementById('host').attachShadow({mode:'open'}).innerHTML =
'<input type="password" style="width:290px;height:24px;border:0">';</script>"#;
const FRAME: &str = "<!doctype html><style>body{margin:0}</style><input type=password style='width:200px;height:14px'>";

#[test]
#[ignore = "requires a local Chromium browser"]
fn chromium_reports_the_kind_of_the_focused_field() {
    check_backend(BackendKind::ChromiumCdp);
}

#[test]
#[ignore = "requires a local Firefox browser and geckodriver"]
fn firefox_reports_the_kind_of_the_focused_field() {
    check_backend(BackendKind::FirefoxBidi);
}

fn check_backend(backend: BackendKind) {
    let frame = serve(FRAME.to_string());
    let page = serve(FIXTURE.replace("FRAME", &frame));
    let temp = tempfile::tempdir().expect("temp");
    let slot = Arc::new(FrameSlot::new());
    let session = start_session(BrowserSessionConfig {
        browser: BrowserConfig {
            backend,
            profile_root: Some(temp.path().join("profiles")),
            ..BrowserConfig::default()
        },
        panel_local_id: "field-focus-live".into(),
        initial_url: Some(page.clone()),
        width: 800,
        height: 600,
        frame_slot: Arc::clone(&slot),
        coordination: None,
        capture_directory: None,
        video: Arc::new(browserctl_core::VideoCaptureHandle::default()),
        remote: None,
    })
    .expect("start");

    click_until(&session, &slot, "text", 15.0, FieldFocus::Text, Duration::from_secs(20));
    for (name, y, expected) in [
        ("password", 55.0, FieldFocus::Password),
        ("checkbox", 215.0, FieldFocus::None),
        ("password in a shadow root", 95.0, FieldFocus::Password),
        ("frame of another origin", 135.0, FieldFocus::Embedded),
        ("text after the frame", 15.0, FieldFocus::Text),
        ("password in a closed component", 295.0, FieldFocus::Embedded),
        ("password in a readable frame", 175.0, FieldFocus::Password),
        ("password that the page shows", 255.0, FieldFocus::Text),
    ] {
        click_until(&session, &slot, name, y, expected, Duration::from_secs(8));
    }

    click_until(
        &session,
        &slot,
        "frame",
        135.0,
        FieldFocus::Embedded,
        Duration::from_secs(8),
    );
    assert!(session.send(BrowserCommand::Navigate(page)));
    assert!(
        wait_for(&slot, FieldFocus::None, Duration::from_secs(10)),
        "a new page starts without a field"
    );
    assert!(session.send(BrowserCommand::Stop));
}

fn click_until(session: &BrowserSession, slot: &FrameSlot, name: &str, y: f64, expected: FieldFocus, limit: Duration) {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        click(session, 20.0, y);
        if wait_for(slot, expected, Duration::from_secs(2)) {
            return;
        }
        while session.event_rx.try_recv().is_ok() {}
    }
    panic!("{name}: expected {expected:?}, got {:?}", slot.field_focus());
}

fn wait_for(slot: &FrameSlot, expected: FieldFocus, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if slot.field_focus() == expected {
            return true;
        }
        thread::sleep(Duration::from_millis(25));
    }
    false
}

fn click(session: &BrowserSession, x: f64, y: f64) {
    let modifiers = BrowserModifiers::none();
    let button = BrowserButton::Left;
    for input in [
        BrowserInput::MouseMove {
            x,
            y,
            buttons: 0,
            modifiers,
        },
        BrowserInput::MousePress {
            x,
            y,
            button,
            click_count: 1,
            buttons: 1,
            modifiers,
        },
        BrowserInput::MouseRelease {
            x,
            y,
            button,
            click_count: 1,
            buttons: 0,
            modifiers,
        },
    ] {
        assert!(session.send(BrowserCommand::Input(input)));
    }
}

fn serve(body: String) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture");
    let address = listener.local_addr().expect("address");
    thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    format!("http://{address}/")
}
