//! Chromium sampling of the focused field, on the cadence of painted frames.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::FieldFocus;
use crate::cdp::CdpLink;
use crate::field_focus::FIELD_FOCUS_EXPRESSION;
use crate::frames::FrameSlot;

use super::{BrowserEventSender, DriverState};

/// Shortest time between two samples of one page.
const SAMPLE_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Default)]
pub(super) struct FieldFocusState {
    request_id: Option<u64>,
    refresh_at: Option<Instant>,
}

impl DriverState {
    /// A focus change paints a caret or a focus ring, so a painted frame is
    /// the signal to sample again.
    pub(super) fn schedule_field_focus(&mut self) {
        self.field_focus
            .refresh_at
            .get_or_insert_with(|| Instant::now() + SAMPLE_INTERVAL);
    }

    /// Forgets the field of the page that went away. A late reply has an old
    /// connection-global id, so it cannot answer for the next page.
    pub(super) fn reset_field_focus(&mut self, event_tx: &BrowserEventSender) {
        self.field_focus = FieldFocusState {
            request_id: None,
            refresh_at: Some(Instant::now()),
        };
        if self.config.frame_slot.publish_field_focus(FieldFocus::None) {
            event_tx.wake_ui();
        }
    }

    pub(super) fn tick_field_focus(&mut self, link: &mut CdpLink) {
        if self.field_focus.request_id.is_some() || self.field_focus.refresh_at.is_none_or(|due| Instant::now() < due) {
            return;
        }
        let Some(session) = self.session_id.clone() else {
            return;
        };
        self.field_focus.refresh_at = None;
        match link.send_request(
            "Runtime.evaluate",
            &json!({ "expression": FIELD_FOCUS_EXPRESSION, "returnByValue": true, "silent": true }),
            Some(session.as_str()),
        ) {
            Ok(id) => self.field_focus.request_id = Some(id),
            Err(error) => {
                self.schedule_field_focus();
                tracing::debug!(target: "browser", "field focus request failed: {error}");
            }
        }
    }

    pub(super) fn handle_field_focus_response(
        &mut self,
        id: u64,
        result: Option<&Value>,
        frame_slot: &FrameSlot,
        event_tx: &BrowserEventSender,
    ) -> bool {
        if self.field_focus.request_id != Some(id) {
            return false;
        }
        self.field_focus.request_id = None;
        let focus = result
            .and_then(|reply| reply.pointer("/result/value"))
            .map_or(FieldFocus::None, FieldFocus::from_page_value);
        if frame_slot.publish_field_focus(focus) {
            event_tx.wake_ui();
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use super::super::commands::tests::{driver_state, test_events};
    use crate::FieldFocus;

    #[test]
    fn a_reply_publishes_the_kind_and_a_new_page_forgets_it() {
        let mut state = driver_state();
        let events = test_events();
        let slot = Arc::clone(&state.config.frame_slot);
        let reply = json!({ "result": { "type": "string", "value": "password" } });

        state.field_focus.request_id = Some(7);
        assert!(!state.handle_field_focus_response(6, Some(&reply), &slot, &events));
        assert!(state.handle_field_focus_response(7, Some(&reply), &slot, &events));
        assert_eq!(slot.field_focus(), FieldFocus::Password);

        state.field_focus.request_id = Some(8);
        state.reset_field_focus(&events);
        assert_eq!(slot.field_focus(), FieldFocus::None);
        assert!(!state.handle_field_focus_response(8, Some(&reply), &slot, &events));
        assert_eq!(slot.field_focus(), FieldFocus::None);
    }

    #[test]
    fn a_rejected_request_does_not_keep_an_old_kind() {
        let mut state = driver_state();
        let events = test_events();
        let slot = Arc::clone(&state.config.frame_slot);
        assert!(slot.publish_field_focus(FieldFocus::Password));

        state.field_focus.request_id = Some(9);
        assert!(state.handle_field_focus_response(9, None, &slot, &events));
        assert_eq!(slot.field_focus(), FieldFocus::None);
    }
}
