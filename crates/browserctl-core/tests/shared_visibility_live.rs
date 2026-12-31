//! Live verification that multiple panels sharing one Chromium `SharedBrowserSession`
//! each get their own browser window so earlier panels remain `visible` with active
//! `requestAnimationFrame`, working wheel scrolling, and live screencast frames on reload.
//!
//! Ignored in CI; run with
//! `cargo test -p browserctl-core --test shared_visibility_live -- --ignored`.

#![cfg(unix)]

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use browserctl_core::session::{SharedBrowserSession, start_shared_session};
use browserctl_core::{
    AgentAction, AgentActionResult, BackendKind, BrowserActionOutcome, BrowserCommand, BrowserConfig,
    BrowserControlAction, BrowserControlValue, BrowserCoordination, BrowserEvent, BrowserInput, BrowserModifiers,
    BrowserSession, BrowserSessionConfig, CoordinationSignals, CoordinationState, FrameSlot, VideoCaptureHandle,
};

const SCROLL_FIXTURE: &str = r#"<!doctype html><title>shared visibility live</title>
<style>
  html, body { margin: 0; padding: 0; }
  .tall {
    height: 5000px;
    background: repeating-linear-gradient(180deg, #1b3a57 0px, #1b3a57 80px, #d9e6f2 80px, #d9e6f2 160px);
  }
</style>
<body><div class="tall"><h1>Panel</h1></div>
<script>
  window.__rafCount = 0;
  function tick() {
    window.__rafCount += 1;
    requestAnimationFrame(tick);
  }
  requestAnimationFrame(tick);
</script>
</body>"#;

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

#[derive(Debug, Default)]
struct EvalHarness {
    next_id: AtomicU64,
    pending: Mutex<VecDeque<AgentAction>>,
    results: Mutex<Vec<AgentActionResult>>,
}

impl EvalHarness {
    fn evaluate(&self, expression: &str) -> serde_json::Value {
        let id = format!("eval-{}", self.next_id.fetch_add(1, Ordering::Relaxed) + 1);
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back(AgentAction {
                action_id: id.clone(),
                actor: "live-test".to_string(),
                requested_at_millis: now_millis(),
                action: BrowserControlAction::Evaluate {
                    expression: expression.to_string(),
                    timeout_millis: Some(5_000),
                },
            });
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            let found = self
                .results
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .find(|r| r.action_id == id)
                .cloned();
            if let Some(result) = found {
                match result.outcome {
                    BrowserActionOutcome::Completed {
                        value: BrowserControlValue::Json { value },
                    } => return value,
                    other => panic!("unexpected evaluate outcome for {id}: {other:?}"),
                }
            }
            thread::sleep(Duration::from_millis(25));
        }
        panic!("timed out waiting for evaluate {id}");
    }
}

impl BrowserCoordination for EvalHarness {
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
        let actions = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect();
        Ok(CoordinationSignals {
            owner: Some("live-test".to_string()),
            handoff: None,
            actions,
        })
    }

    fn acknowledge_handoff(&self, _panel_local_id: &str, _request_id: &str) -> std::io::Result<bool> {
        Ok(false)
    }

    fn record_action(&self, _panel_local_id: &str, _entry: &browserctl_core::BrowserAuditEntry) -> std::io::Result<()> {
        Ok(())
    }

    fn complete_action(&self, _panel_local_id: &str, result: &AgentActionResult) -> std::io::Result<()> {
        self.results
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(result.clone());
        Ok(())
    }

    fn retain_action_result_on_remove(&self, _panel_local_id: &str, _action_id: &str) {}

    fn prepare_network_capture(
        &self,
        _panel_local_id: &str,
        _directory: &std::path::Path,
        _requested_max_file_bytes: u64,
    ) -> std::io::Result<()> {
        Ok(())
    }

    fn prepare_video_capture(
        &self,
        _panel_local_id: &str,
        _directory: &std::path::Path,
        _requested_max_file_bytes: u64,
    ) -> std::io::Result<()> {
        Ok(())
    }

    fn remove(&self, _panel_local_id: &str, _timeout: Duration) -> bool {
        true
    }
}

#[test]
#[ignore = "requires a local Chromium browser"]
fn shared_chromium_panels_stay_visible_scrollable_and_stream_frames_on_reload() {
    let url = serve(SCROLL_FIXTURE.to_string());
    let temp = tempfile::tempdir().expect("tempdir");
    let group = SharedBrowserSession::new("default".to_string());
    let browser = BrowserConfig {
        backend: BackendKind::ChromiumCdp,
        profile_root: Some(temp.path().join("profiles")),
        ..BrowserConfig::default()
    };

    let slot_a = Arc::new(FrameSlot::new());
    let eval_a = Arc::new(EvalHarness::default());
    let panel_a = start_shared_session(
        BrowserSessionConfig {
            browser: browser.clone(),
            panel_local_id: "panel-a".to_string(),
            initial_url: Some(url.clone()),
            width: 800,
            height: 600,
            frame_slot: Arc::clone(&slot_a),
            coordination: Some(Arc::clone(&eval_a) as Arc<dyn BrowserCoordination>),
            capture_directory: None,
            video: Arc::new(VideoCaptureHandle::default()),
            remote: None,
        },
        group.clone(),
    )
    .expect("start panel-a");
    wait_ready_and_frame(&panel_a, &slot_a, 1);

    // Open a second panel in the same shared Chromium process, mirroring a home restart
    // that restores multiple shared-profile panels.
    let slot_b = Arc::new(FrameSlot::new());
    let eval_b = Arc::new(EvalHarness::default());
    let panel_b = start_shared_session(
        BrowserSessionConfig {
            browser,
            panel_local_id: "panel-b".to_string(),
            initial_url: Some(url),
            width: 800,
            height: 600,
            frame_slot: Arc::clone(&slot_b),
            coordination: Some(Arc::clone(&eval_b) as Arc<dyn BrowserCoordination>),
            capture_directory: None,
            video: Arc::new(VideoCaptureHandle::default()),
            remote: None,
        },
        group,
    )
    .expect("start panel-b");
    wait_ready_and_frame(&panel_b, &slot_b, 1);

    for (label, eval) in [("panel-a", &eval_a), ("panel-b", &eval_b)] {
        let vis = eval.evaluate("document.visibilityState");
        assert_eq!(vis, serde_json::json!("visible"), "{label} became hidden");
        let raf_before = eval.evaluate("window.__rafCount").as_u64().expect("raf count");
        thread::sleep(Duration::from_millis(250));
        let raf_after = eval.evaluate("window.__rafCount").as_u64().expect("raf count");
        assert!(
            raf_after > raf_before,
            "{label} stopped running requestAnimationFrame ({raf_before} -> {raf_after})"
        );
    }

    // Wheel scrolling on the first panel must move scrollY and deliver a new screencast frame.
    let seq_before_scroll = slot_a.latest().expect("initial frame").seq;
    assert!(panel_a.send(BrowserCommand::Input(BrowserInput::Wheel {
        x: 200.0,
        y: 200.0,
        delta_x: 0.0,
        delta_y: 640.0,
        modifiers: BrowserModifiers::none(),
    })));
    wait_for_frame_after(&panel_a, &slot_a, seq_before_scroll, "wheel scroll on panel-a");
    let scroll_y = eval_a.evaluate("window.scrollY").as_f64().unwrap_or(0.0);
    assert!(scroll_y > 100.0, "expected panel-a to scroll, got scrollY={scroll_y}");

    // Reloading the first panel while the second panel remains open must also deliver new frames.
    let seq_before_reload = slot_a.latest().expect("scrolled frame").seq;
    assert!(panel_a.send(BrowserCommand::Reload));
    wait_for_frame_after(&panel_a, &slot_a, seq_before_reload, "reload on panel-a");

    assert!(panel_a.shutdown_signal().wait(Duration::from_secs(10)));
    assert!(panel_b.shutdown_signal().wait(Duration::from_secs(10)));
}

fn wait_ready_and_frame(session: &BrowserSession, slot: &FrameSlot, min_seq: u64) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut ready = false;
    while Instant::now() < deadline {
        while let Ok(ev) = session.event_rx.try_recv() {
            match ev {
                BrowserEvent::Ready => ready = true,
                BrowserEvent::Frame { .. } => slot.release_notification(),
                BrowserEvent::Warning(msg) => panic!("unexpected browser warning: {msg}"),
                _ => {}
            }
        }
        if ready && slot.latest().is_some_and(|f| f.seq >= min_seq) {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for ready + frame >= {min_seq}");
}

fn wait_for_frame_after(session: &BrowserSession, slot: &FrameSlot, prev_seq: u64, context: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        while let Ok(ev) = session.event_rx.try_recv() {
            if matches!(ev, BrowserEvent::Frame { .. }) {
                slot.release_notification();
            }
        }
        if slot.latest().is_some_and(|f| f.seq > prev_seq) {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for new frame after seq {prev_seq} ({context})");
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
