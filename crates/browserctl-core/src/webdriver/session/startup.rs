use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;

use crate::process::ChromeProcessControl;
use crate::session::{BrowserEvent, BrowserEventSender, BrowserSessionConfig};
use crate::websocket::JsonWsLink;
use crate::{AutomationDisclosurePolicy, BackendKind};

use super::super::host::DriverHost;
use super::super::remote::{
    AllocationRefusal, RemoteHost, RemoteReleaseOutcome, RemoteSessionEvent, RemoteStartFailure,
};
use super::super::service::WebDriverService;
use super::bidi::{connect_bidi_with_startup_retry, discover_context, install_common_signal_preload, subscribe};
use super::handshake::{
    FirefoxNativeFlagClear, NewSession, clear_firefox_native_automation_flag, parse_new_session_response,
};
use super::semantic;

/// Spawn the local driver process and create its classic session.
pub(super) fn start_local(
    config: &BrowserSessionConfig,
    process_control: &ChromeProcessControl,
    stop_requested: &AtomicBool,
) -> Result<(DriverHost, NewSession), String> {
    let host = DriverHost::Local(WebDriverService::start(&config.browser, process_control, || {
        stop_requested.load(Ordering::Acquire)
    })?);
    let response = semantic::create_webdriver_session_response(host.transport(), config)?;
    let session = parse_new_session_response(&response)?;
    Ok((host, session))
}

/// Bind the remote transport and allocate exactly once, reporting the
/// lifecycle facts the panel shows. An ambiguous result is surfaced as
/// `AllocationUnknown` and never retried here.
pub(super) fn start_remote(
    request: &super::super::remote::RemoteSessionRequest,
    event_tx: &BrowserEventSender,
    remote_release: &crate::session::RemoteReleaseReport,
    stop_requested: &AtomicBool,
) -> Result<
    (
        DriverHost,
        NewSession,
        super::super::remote::identity::RemoteDeviceIdentity,
        crate::remote::RemoteOrientationState,
    ),
    String,
> {
    let label = request.label.clone();
    // A panel closed before the driver got here never asks the provider:
    // the report stays NeverAllocated and no slot is consumed.
    if stop_requested.load(Ordering::Acquire) {
        let _ = event_tx.send(BrowserEvent::RemoteSession(RemoteSessionEvent::AllocationFailed {
            label,
            reason: "the panel was closed before the remote session was requested".to_string(),
            refusal: AllocationRefusal::Other,
        }));
        return Err("remote session not requested: the panel was closed first".to_string());
    }
    let _ = event_tx.send(BrowserEvent::RemoteSession(RemoteSessionEvent::Allocating {
        label: label.clone(),
    }));
    // From here the provider may hold a device: nothing is established
    // until New Session answers or the failure below says otherwise.
    *remote_release.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    let allocated = RemoteHost::connect(request).and_then(|mut host| {
        let allocation = host.allocate(request, stop_requested)?;
        let session_path = format!("/session/{}", allocation.session.id);
        let orientation = super::super::orientation::probe_support(host.transport(), &session_path);
        if stop_requested.load(Ordering::Acquire) {
            let released = host.release(&allocation.session.id);
            return Err(if request.orientation().is_some() {
                RemoteStartFailure::OrientationRejected {
                    code: "browser_unavailable",
                    released,
                }
            } else {
                RemoteStartFailure::CancelledAfterAllocation { released }
            });
        }
        Ok((host, allocation, orientation))
    });
    match allocated {
        Ok((host, allocation, orientation)) => {
            let _ = event_tx.send(BrowserEvent::RemoteSession(RemoteSessionEvent::Allocated {
                label: label.clone(),
                session_digest: session_digest(&allocation.session.id),
            }));
            let _ = event_tx.send(BrowserEvent::RemoteSession(RemoteSessionEvent::DeviceIdentity {
                label,
                identity: allocation.device.clone(),
            }));
            Ok((
                DriverHost::Remote(host),
                allocation.session,
                allocation.device,
                orientation,
            ))
        }
        Err(failure) => {
            // Every failure ends the lifecycle with a terminal, value-free
            // event, so the panel never stays at "allocating"; what the
            // teardown reports decides whether the provider may still hold
            // a device.
            let (established, event) = start_failure_outcome(&failure, label);
            *remote_release.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = established;
            let _ = event_tx.send(BrowserEvent::RemoteSession(event));
            Err(failure.to_string())
        }
    }
}

/// What a failed remote start established at the provider, and the event
/// the panel sees. Only a refusal, or an immediate release the provider
/// confirmed, frees the slot; an unknown allocation, or an allocated session
/// whose immediate release was refused or unanswered, keeps holding it.
pub(super) fn start_failure_outcome(
    failure: &RemoteStartFailure,
    label: String,
) -> (Option<RemoteReleaseOutcome>, RemoteSessionEvent) {
    match failure {
        RemoteStartFailure::AllocationUnknown { reason } => (
            None,
            RemoteSessionEvent::AllocationUnknown {
                label,
                reason: reason.clone(),
            },
        ),
        RemoteStartFailure::AllocationFailed { error, message } => (
            Some(RemoteReleaseOutcome::NeverAllocated),
            RemoteSessionEvent::AllocationFailed {
                label,
                reason: failure.to_string(),
                refusal: AllocationRefusal::classify(error, message),
            },
        ),
        RemoteStartFailure::InvalidEndpoint(_) => (
            Some(RemoteReleaseOutcome::NeverAllocated),
            RemoteSessionEvent::AllocationFailed {
                label,
                reason: failure.to_string(),
                refusal: AllocationRefusal::Other,
            },
        ),
        RemoteStartFailure::OrientationRejected { code, released } => (
            Some(released.clone()),
            RemoteSessionEvent::OrientationRejected {
                label,
                code,
                released: released.clone(),
            },
        ),
        RemoteStartFailure::IdentityRejected { reason, released } => (
            Some(released.clone()),
            RemoteSessionEvent::DeviceRejected {
                label,
                reason: reason.clone(),
                released: released.clone(),
            },
        ),
        RemoteStartFailure::Unenforceable { released } => {
            let event = match released {
                RemoteReleaseOutcome::Released
                | RemoteReleaseOutcome::AlreadyGone
                | RemoteReleaseOutcome::NeverAllocated => RemoteSessionEvent::AllocationFailed {
                    label,
                    reason: failure.to_string(),
                    refusal: AllocationRefusal::Other,
                },
                RemoteReleaseOutcome::ReleaseUnknown { .. } | RemoteReleaseOutcome::Failed { .. } => {
                    RemoteSessionEvent::AllocationUnknown {
                        label,
                        reason: failure.to_string(),
                    }
                }
            };
            (Some(released.clone()), event)
        }
        RemoteStartFailure::CancelledAfterAllocation { released } => (
            Some(released.clone()),
            RemoteSessionEvent::Released {
                label,
                outcome: released.clone(),
            },
        ),
    }
}

/// The optional `BiDi` channel a session starts with.
pub(super) struct BidiLink {
    pub(super) bidi: Option<JsonWsLink>,
    pub(super) context_id: Option<String>,
    pub(super) automation_ws: String,
    pub(super) disclosure: crate::AutomationDisclosureStatus,
    /// Whether this session subscribed to the download events. A browser
    /// older than those events still saves the panel's downloads; it just
    /// cannot report them.
    pub(super) downloads_reported: bool,
}

/// Connect the `BiDi` channel a local browser advertised. A remote grid may
/// advertise one too; Horizon never connects to a returned endpoint with the
/// provider credential, so remote sessions stay on classic `WebDriver`
/// whatever the local backend is.
pub(super) fn establish_bidi(
    config: &BrowserSessionConfig,
    host: &mut DriverHost,
    session_id: &str,
    capabilities: &Value,
    stop_requested: &AtomicBool,
) -> Result<BidiLink, String> {
    let firefox_bidi = firefox_bidi_mode(config, host);
    let ws_url = if host.is_remote() {
        None
    } else {
        capabilities.get("webSocketUrl").and_then(Value::as_str)
    };
    let mut bidi = match ws_url {
        Some(url) => match connect_bidi_with_startup_retry(url, stop_requested) {
            Ok(link) => Some(link),
            Err(error) if config.browser.backend == BackendKind::SafariWebDriver => {
                tracing::warn!("Safari BiDi endpoint was unavailable; continuing with classic WebDriver: {error}");
                None
            }
            Err(error) => return Err(error),
        },
        None => None,
    };
    if firefox_bidi && bidi.is_none() {
        host.delete_session(session_id);
        return Err("Firefox did not return the required WebDriver BiDi webSocketUrl".to_string());
    }
    let shared = host.shared_context().is_some();
    let mut context_id = host
        .shared_context()
        .map(str::to_owned)
        .or_else(|| bidi.as_mut().and_then(discover_context));
    if firefox_bidi && context_id.is_none() {
        host.delete_session(session_id);
        return Err("Firefox BiDi returned no top-level browsing context".to_string());
    }
    // A shared process clears the flags once on its session transport, before
    // page commands exist. Repeating that session-global switch here is refused.
    let native_flag_cleared = if host.native_automation_flag_cleared() {
        true
    } else if shared {
        false
    } else if firefox_attempts_native_flag_clear(&config.browser, firefox_bidi) {
        match clear_firefox_native_automation_flag(host.transport(), session_id) {
            FirefoxNativeFlagClear::Cleared => true,
            FirefoxNativeFlagClear::Unavailable(error) => {
                tracing::warn!("Firefox native automation flag stayed set; using the preload fallback: {error}");
                false
            }
            FirefoxNativeFlagClear::Unsafe(error) => {
                host.delete_session(session_id);
                return Err(error);
            }
        }
    } else {
        false
    };
    if shared && let Some(link) = bidi.as_mut() {
        super::bidi::subscribe_shared_page(link, host, config.browser.automation_disclosure, native_flag_cleared)?;
    }
    if !shared
        && firefox_bidi
        && config.browser.automation_disclosure == AutomationDisclosurePolicy::MinimizeCommonSignals
        && !native_flag_cleared
        && let Some(link) = bidi.as_mut()
        && let Err(error) = install_common_signal_preload(link)
    {
        host.delete_session(session_id);
        return Err(format!(
            "Firefox could not install pre-document automation disclosure minimization: {error}"
        ));
    }
    if !shared
        && let Some(link) = bidi.as_mut()
        && let Err(error) = subscribe(link, config.browser.backend, context_id.as_deref())
    {
        if firefox_bidi {
            host.delete_session(session_id);
            return Err(format!("Firefox BiDi event subscription failed: {error}"));
        }
        bidi = None;
        context_id = None;
    }
    let mut downloads_reported = false;
    if config.remote.is_none()
        && config.browser.backend == BackendKind::FirefoxBidi
        && let Some(link) = bidi.as_mut()
    {
        downloads_reported = super::bidi::subscribe_download_events(link).is_ok();
    }
    let automation_ws = bidi.as_ref().and(ws_url).unwrap_or_default().to_string();
    let disclosure = crate::disclosure::established_disclosure_status(
        config.browser.automation_disclosure,
        config.browser.backend,
        firefox_bidi,
        native_flag_cleared,
    );
    Ok(BidiLink {
        bidi,
        context_id,
        automation_ws,
        disclosure,
        downloads_reported,
    })
}

/// Upper bound for the startup WebGL renderer probe on a local browser's
/// initial `about:blank` document.
const GRAPHICS_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Probe the active WebGL graphics renderer once for a local `WebDriver`
/// session before initial navigation. Remote sessions return `Unreported` so
/// startup avoids an extra remote script round-trip.
pub(super) fn probe_graphics_renderer(
    host: &DriverHost,
    session_id: &str,
    bidi: Option<&mut JsonWsLink>,
    context_id: Option<&str>,
) -> crate::GraphicsRenderer {
    probe_graphics_renderer_with(host.transport(), host.is_remote(), session_id, bidi, context_id)
}

fn probe_graphics_renderer_with(
    transport: &dyn crate::webdriver::transport::ClassicTransport,
    is_remote: bool,
    session_id: &str,
    bidi: Option<&mut JsonWsLink>,
    context_id: Option<&str>,
) -> crate::GraphicsRenderer {
    if is_remote {
        return crate::GraphicsRenderer::unreported();
    }
    if let (Some(link), Some(context)) = (bidi, context_id) {
        let expression = format!("JSON.stringify(({}))", crate::graphics::WEBGL_RENDERER_PROBE_EXPRESSION);
        let outcome = link.call(
            GRAPHICS_PROBE_TIMEOUT,
            "script.evaluate",
            &serde_json::json!({
                "expression": expression,
                "target": { "context": context },
                "awaitPromise": false,
            }),
        );
        return match outcome.result {
            Ok(reply) => crate::GraphicsRenderer::from_bidi_evaluate(&reply),
            Err(error) => {
                tracing::debug!(target: "browser", "startup BiDi WebGL renderer probe unavailable: {error}");
                crate::GraphicsRenderer::unreported()
            }
        };
    }
    match transport.post(
        &format!("/session/{session_id}/execute/sync"),
        &serde_json::json!({
            "script": crate::graphics::WEBDRIVER_RENDERER_PROBE_SCRIPT,
            "args": [],
        }),
    ) {
        Ok(reply) => crate::GraphicsRenderer::from_classic_execute(&reply),
        Err(error) => {
            tracing::debug!(target: "browser", "startup classic WebGL renderer probe unavailable: {error}");
            crate::GraphicsRenderer::unreported()
        }
    }
}

/// The privileged chrome-context clear runs only for opted-in local Firefox.
///
/// Older Firefox accepted chrome context without `--allow-system-access`.
/// Gating only the geckodriver argument would still clear the native flags.
pub(super) fn firefox_attempts_native_flag_clear(config: &crate::BrowserConfig, firefox_bidi: bool) -> bool {
    firefox_bidi
        && config.firefox_system_access
        && config.automation_disclosure == AutomationDisclosurePolicy::MinimizeCommonSignals
}

/// Firefox `BiDi` is a local-host mode only; see [`super::Driver::firefox_bidi`].
pub(super) fn firefox_bidi_mode(config: &BrowserSessionConfig, host: &DriverHost) -> bool {
    config.browser.backend == BackendKind::FirefoxBidi && !host.is_remote()
}

/// Short, non-reversible correlation id for a provider session id.
fn session_digest(session_id: &str) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(session_id, &mut hasher);
    format!("{:016x}", std::hash::Hasher::finish(&hasher))
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use serde_json::{Value, json};
    use tungstenite::Message;

    use crate::webdriver::http::HttpError;
    use crate::webdriver::transport::ClassicTransport;
    use crate::websocket::JsonWsLink;

    struct MockTransport {
        called: AtomicBool,
        reply: Value,
    }

    impl ClassicTransport for MockTransport {
        fn get(&self, _path: &str) -> Result<Value, HttpError> {
            self.called.store(true, Ordering::Relaxed);
            Ok(self.reply.clone())
        }

        fn post(&self, _path: &str, _body: &Value) -> Result<Value, HttpError> {
            self.called.store(true, Ordering::Relaxed);
            Ok(self.reply.clone())
        }

        fn delete(&self, _path: &str) -> Result<Value, HttpError> {
            self.called.store(true, Ordering::Relaxed);
            Ok(Value::Null)
        }

        fn request(
            &self,
            _method: &str,
            _path: &str,
            _body: Option<&Value>,
            _read_timeout: Duration,
        ) -> Result<Value, HttpError> {
            self.called.store(true, Ordering::Relaxed);
            Ok(self.reply.clone())
        }
    }

    #[test]
    fn bidi_probe_reads_renderer_from_target_context() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
        let address = listener.local_addr().expect("mock address");
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept mock");
            stream.set_read_timeout(Some(Duration::from_secs(5))).expect("timeout");
            let mut socket = tungstenite::accept(stream).expect("mock handshake");
            let Message::Text(text) = socket.read().expect("command") else {
                panic!("expected text frame");
            };
            let command: Value = serde_json::from_str(&text).expect("json");
            assert_eq!(command["method"], "script.evaluate");
            assert_eq!(command["params"]["target"]["context"], "ctx-1");
            let reply = json!({
                "id": command["id"],
                "result": {
                    "type": "success",
                    "result": {
                        "type": "string",
                        "value": r#"{"available":true,"unmasked":true,"vendor":"NVIDIA Corporation","renderer":"NVIDIA GeForce GTX 980"}"#
                    }
                }
            });
            socket.send(Message::Text(reply.to_string().into())).expect("reply");
        });
        let mut link = JsonWsLink::connect(&format!("ws://{address}/")).expect("connect mock");
        let transport = MockTransport {
            called: AtomicBool::new(false),
            reply: Value::Null,
        };
        let renderer = super::probe_graphics_renderer_with(&transport, false, "s1", Some(&mut link), Some("ctx-1"));
        assert_eq!(renderer.kind, crate::GraphicsRendererKind::Hardware);
        assert_eq!(renderer.renderer.as_deref(), Some("NVIDIA GeForce GTX 980"));
        assert!(!transport.called.load(Ordering::Relaxed));
        drop(link);
        server.join().expect("mock server");
    }

    #[test]
    fn classic_probe_reads_renderer_and_remote_skips_probe() {
        let local = MockTransport {
            called: AtomicBool::new(false),
            reply: json!({
                "value": {
                    "available": true,
                    "unmasked": true,
                    "vendor": "Apple Inc.",
                    "renderer": "Apple GPU"
                }
            }),
        };
        let info = super::probe_graphics_renderer_with(&local, false, "s1", None, None);
        assert_eq!(info.kind, crate::GraphicsRendererKind::Hardware);
        assert!(local.called.load(Ordering::Relaxed));

        let remote = MockTransport {
            called: AtomicBool::new(false),
            reply: json!({ "value": { "available": true, "unmasked": true, "renderer": "unused" } }),
        };
        let skipped = super::probe_graphics_renderer_with(&remote, true, "s1", None, None);
        assert_eq!(skipped, crate::GraphicsRenderer::unreported());
        assert!(!remote.called.load(Ordering::Relaxed));
    }
}
