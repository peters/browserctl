use serde_json::{Value, json};

use crate::webdriver::session::viewport::tests::{bidi_fixture, events, fixture_driver};
use crate::webdriver::test_server::{Reply, Server};
use crate::{AgentAction, BrowserControlAction, BrowserControlValue, BrowserKey, BrowserModifiers};

fn shift_tab(count: u32) -> AgentAction {
    AgentAction {
        action_id: "press".into(),
        actor: "agent".into(),
        requested_at_millis: crate::navigation::now_millis(),
        action: BrowserControlAction::Press {
            key: BrowserKey::Tab,
            modifiers: BrowserModifiers {
                shift: true,
                ..BrowserModifiers::none()
            },
            count,
        },
    }
}

fn key_actions(payload: &Value) -> Vec<(String, String)> {
    assert_eq!(payload["actions"].as_array().map(Vec::len), Some(1), "one key source");
    payload["actions"][0]["actions"]
        .as_array()
        .expect("key actions")
        .iter()
        .map(|action| {
            (
                action["type"].as_str().expect("type").to_string(),
                action["value"].as_str().expect("value").to_string(),
            )
        })
        .collect()
}

#[test]
fn remote_press_sends_every_chord_in_one_sequence_and_releases_its_modifiers() {
    // The fixture driver is a remote session, so presses travel as classic
    // Perform Actions; local Firefox sends the same payload over BiDi.
    let classic = Server::start((0..4).map(|_| Reply::json(200, &json!({"value": null}))).collect());
    let (link, worker) = bidi_fixture(false, true);
    let mut driver = fixture_driver(&classic, link);
    let result = driver.execute_agent_action(&shift_tab(2), &events());
    assert_eq!(result, Ok(BrowserControlValue::Accepted));
    drop(driver);
    worker.join().expect("fixture");
    let performed = classic
        .recorded()
        .into_iter()
        .filter(|request| request.path == "/session/test/actions")
        .map(|request| {
            assert_eq!(request.method, "POST");
            serde_json::from_str::<Value>(&request.body).expect("actions payload")
        })
        .collect::<Vec<_>>();
    let (shift, tab) = ("\u{e008}".to_string(), "\u{e004}".to_string());
    let press = vec![
        ("keyDown".to_string(), shift.clone()),
        ("keyDown".to_string(), tab.clone()),
        ("keyUp".to_string(), tab),
        ("keyUp".to_string(), shift),
    ];
    assert_eq!(
        performed.iter().map(key_actions).collect::<Vec<_>>(),
        vec![[press.clone(), press].concat()]
    );
}

#[test]
fn a_refused_press_releases_the_input_state() {
    let classic = Server::start(vec![
        Reply::json(500, &json!({"value": {"error": "unknown error", "message": "refused"}})),
        Reply::json(200, &json!({"value": null})),
    ]);
    let (link, worker) = bidi_fixture(false, true);
    let mut driver = fixture_driver(&classic, link);
    let error = driver
        .execute_agent_action(&shift_tab(1), &events())
        .expect_err("refused press");
    assert_eq!(error.code, "input_failed");
    drop(driver);
    worker.join().expect("fixture");
    let requests = classic
        .recorded()
        .into_iter()
        .map(|request| (request.method, request.path))
        .collect::<Vec<_>>();
    assert_eq!(
        requests,
        [
            ("POST".to_string(), "/session/test/actions".to_string()),
            ("DELETE".to_string(), "/session/test/actions".to_string()),
        ]
    );
}

fn spawn_nested_focus_bidi_mock() -> (std::net::SocketAddr, std::thread::JoinHandle<Vec<String>>) {
    use std::net::TcpListener;
    use std::time::Duration;
    use tungstenite::Message;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock bidi");
    let address = listener.local_addr().expect("mock bidi addr");
    let worker = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept mock bidi");
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("read timeout");
        let mut socket = tungstenite::accept(stream).expect("ws handshake");
        let mut action_contexts = Vec::new();
        while let Ok(Message::Text(text)) = socket.read() {
            let command: Value = serde_json::from_str(&text).expect("command json");
            let result = match command["method"].as_str().unwrap_or_default() {
                "browsingContext.getTree" => json!({
                    "contexts": [{
                        "context": "first",
                        "children": [{ "context": "outer", "children": [{ "context": "nested", "children": null }] }]
                    }]
                }),
                "script.evaluate" => {
                    let ctx = command["params"]["target"]["context"].as_str().unwrap_or_default();
                    let focus_json = match ctx {
                        "first" | "outer" => r#"{"focused":true,"activeIsFrame":true,"hasActiveElement":true}"#,
                        "nested" => r#"{"focused":true,"activeIsFrame":false,"hasActiveElement":true}"#,
                        _ => r#"{"focused":false,"activeIsFrame":false,"hasActiveElement":false}"#,
                    };
                    json!({ "type": "success", "realm": format!("{ctx}-realm"), "result": { "type": "string", "value": focus_json } })
                }
                "input.performActions" => {
                    action_contexts.push(format!(
                        "perform:{}",
                        command["params"]["context"].as_str().unwrap_or_default()
                    ));
                    json!({})
                }
                "input.releaseActions" => {
                    action_contexts.push(format!(
                        "release:{}",
                        command["params"]["context"].as_str().unwrap_or_default()
                    ));
                    json!({})
                }
                _ => json!({}),
            };
            let reply = json!({ "id": command["id"], "type": "success", "result": result });
            socket
                .send(Message::Text(reply.to_string().into()))
                .expect("send reply");
        }
        action_contexts
    });
    (address, worker)
}

#[test]
fn firefox_keyboard_input_discovers_nested_focused_frame_without_prior_snapshot() {
    use crate::BrowserInput;
    use crate::webdriver::host::DriverHost;
    use crate::webdriver::shared::SharedFirefoxPage;
    use crate::websocket::JsonWsLink;

    let (address, worker) = spawn_nested_focus_bidi_mock();
    let classic = Server::start(Vec::new());
    let link = JsonWsLink::connect(&format!("ws://{address}/")).expect("connect ws");
    let mut driver = fixture_driver(&classic, link);
    driver.host = DriverHost::Shared(SharedFirefoxPage::test_fixture(address.port(), "first"));

    driver
        .perform_firefox_bidi_input(
            BrowserInput::KeyDown {
                physical_key: Some(BrowserKey::Char('x')),
                key: BrowserKey::Char('x'),
                text: Some("x".to_string()),
                modifiers: BrowserModifiers::none(),
                repeat: false,
                edit_command: None,
            },
            &events(),
        )
        .expect("key down in nested frame");
    driver
        .perform_firefox_bidi_input(
            BrowserInput::MouseMove {
                x: 40.0,
                y: 50.0,
                buttons: 0,
                modifiers: BrowserModifiers::none(),
            },
            &events(),
        )
        .expect("mouse move during key chord stays on top without releasing nested");
    driver
        .perform_firefox_bidi_input(
            BrowserInput::KeyUp {
                physical_key: Some(BrowserKey::Char('x')),
                key: BrowserKey::Char('x'),
                text: None,
                modifiers: BrowserModifiers::none(),
            },
            &events(),
        )
        .expect("key up stays paired with nested frame");
    assert_eq!(
        driver.execute_agent_action(&shift_tab(1), &events()),
        Ok(BrowserControlValue::Accepted)
    );

    drop(driver);
    let contexts = worker.join().expect("bidi worker");
    assert_eq!(
        contexts,
        ["perform:nested", "perform:first", "perform:nested", "perform:nested"]
    );
}
