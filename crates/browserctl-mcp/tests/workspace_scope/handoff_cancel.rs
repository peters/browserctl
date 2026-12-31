use super::*;
use browserctl_control::manifest::{ManifestMirror, OWNER_TTL_MILLIS, now_millis};

#[test]
fn browser_handoff_cancel_ends_unwatched_handoff_and_records_audit_while_keeping_panel() {
    let home = tempfile::tempdir().expect("isolated home");
    seed_home(home.path());
    let mut agent = McpProcess::start(home.path(), AGENT_A, Some(HOST_A));

    let started = agent.call(
        "browser_handoff",
        &json!({
            "panel_id": SAME_WORKSPACE_PANEL,
            "reason": "complete security check",
            "wait": false
        }),
    );
    assert_eq!(started["isError"], false, "{started}");
    let request_id = started["structuredContent"]["request_id"]
        .as_str()
        .expect("request id")
        .to_string();
    assert_eq!(started["structuredContent"]["handoff_pending"], true);

    // Expire the owner lease as happens after an agent stops waiting.
    let path = manifest_path_for_root(&horizon_root(home.path()), SAME_WORKSPACE_PANEL);
    let mut snapshot = read_at(&path).expect("manifest");
    snapshot.owner.as_mut().expect("owner").updated_at = now_millis() - OWNER_TTL_MILLIS - 1_000;
    write_at(&path, &snapshot).expect("expire lease");

    // Cancel without passing reason; panel URL/target/session stay intact and ownership renews.
    let cancelled = agent.call(
        "browser_handoff",
        &json!({
            "panel_id": SAME_WORKSPACE_PANEL,
            "resume_request_id": request_id,
            "cancel": true
        }),
    );
    assert_eq!(cancelled["isError"], false, "{cancelled}");
    assert_eq!(cancelled["structuredContent"]["handoff_pending"], false);
    assert_eq!(cancelled["structuredContent"]["request_id"], request_id);

    let panel = agent.call("browser_panel", &json!({ "panel_id": SAME_WORKSPACE_PANEL }));
    assert_eq!(panel["isError"], false, "{panel}");
    assert_eq!(panel["structuredContent"]["handoff_pending"], false);
    assert_eq!(panel["structuredContent"]["owned_by_caller"], true);
    assert_eq!(panel["structuredContent"]["url"], "https://example.test/");

    let audit = agent.call("browser_audit", &json!({ "panel_id": SAME_WORKSPACE_PANEL }));
    assert_eq!(audit["isError"], false, "{audit}");
    assert!(
        audit["structuredContent"]["entries"]
            .as_array()
            .is_some_and(|entries| entries.iter().any(|entry| {
                entry["action_id"] == request_id
                    && entry["status"] == "completed"
                    && entry["action"]["type"] == "handoff_cancelled"
            })),
        "expected handoff_cancelled audit record: {audit}"
    );
    agent.close();
}

#[test]
fn browser_handoff_cancel_refuses_while_mirror_watched_or_user_active() {
    let home = tempfile::tempdir().expect("isolated home");
    seed_home(home.path());
    let mut agent = McpProcess::start(home.path(), AGENT_A, Some(HOST_A));

    let started = agent.call(
        "browser_handoff",
        &json!({
            "panel_id": SAME_WORKSPACE_PANEL,
            "reason": "sign in on mirror",
            "wait": false
        }),
    );
    assert_eq!(started["isError"], false, "{started}");

    // Stamp an active mirror watcher (`watchers: 1`).
    let path = manifest_path_for_root(&horizon_root(home.path()), SAME_WORKSPACE_PANEL);
    let mut snapshot = read_at(&path).expect("manifest");
    snapshot.mirror = Some(ManifestMirror {
        watchers: 1,
        picture_format: "H.264".to_string(),
        reason: None,
    });
    write_at(&path, &snapshot).expect("stamp mirror watcher");

    let refused_watched = agent.call(
        "browser_handoff",
        &json!({
            "panel_id": SAME_WORKSPACE_PANEL,
            "cancel": true
        }),
    );
    assert_eq!(refused_watched["isError"], true, "{refused_watched}");
    let watched_text = refused_watched["content"][0]["text"].as_str().unwrap_or_default();
    assert!(
        watched_text.contains("handoff_active") && watched_text.contains("1 mirrored device watches"),
        "{watched_text}"
    );
    assert!(
        read_at(&path).expect("manifest").handoff_pending().is_some(),
        "watched handoff must stay pending"
    );

    // Clear mirror watchers, but assert fresh user_active.
    let mut snapshot = read_at(&path).expect("manifest");
    snapshot.mirror = None;
    snapshot.user_active = true;
    snapshot.user_active_at = now_millis();
    write_at(&path, &snapshot).expect("stamp user_active");

    let refused_active = agent.call(
        "browser_handoff",
        &json!({
            "panel_id": SAME_WORKSPACE_PANEL,
            "cancel": true
        }),
    );
    assert_eq!(refused_active["isError"], true, "{refused_active}");
    let active_text = refused_active["content"][0]["text"].as_str().unwrap_or_default();
    assert!(
        active_text.contains("handoff_active") && active_text.contains("user is steering"),
        "{active_text}"
    );

    // Once user_active expires and watchers == 0, cancel succeeds.
    let mut snapshot = read_at(&path).expect("manifest");
    snapshot.user_active = false;
    write_at(&path, &snapshot).expect("clear user_active");

    let cancelled = agent.call(
        "browser_handoff",
        &json!({
            "panel_id": SAME_WORKSPACE_PANEL,
            "cancel": true
        }),
    );
    assert_eq!(cancelled["isError"], false, "{cancelled}");
    assert_eq!(cancelled["structuredContent"]["handoff_pending"], false);
    agent.close();
}

#[test]
fn browser_handoff_new_request_still_requires_non_empty_reason_without_claiming_panel() {
    let home = tempfile::tempdir().expect("isolated home");
    seed_home(home.path());
    let mut agent = McpProcess::start(home.path(), AGENT_A, Some(HOST_A));

    let missing_reason = agent.call(
        "browser_handoff",
        &json!({
            "panel_id": SAME_WORKSPACE_PANEL,
            "wait": false
        }),
    );
    assert_eq!(missing_reason["isError"], true, "{missing_reason}");
    let path = manifest_path_for_root(&horizon_root(home.path()), SAME_WORKSPACE_PANEL);
    assert!(
        read_at(&path).expect("manifest").owner.is_none(),
        "invalid handoff request must not claim an unowned panel"
    );
    agent.close();
}
