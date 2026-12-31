//! Key presses and Firefox `BiDi` keyboard context routing across child frames.

use std::time::Instant;

use serde_json::{Value, json};

use crate::semantic::MAX_SEMANTIC_FRAMES;
use crate::session::BrowserEventSender;
use crate::webdriver::actions::ActionState;
use crate::{BrowserControlFailure, BrowserControlValue, BrowserInput, BrowserKey, BrowserModifiers};

use super::super::Driver;

#[derive(Clone, Copy)]
struct DocumentFocus {
    focused: bool,
    active_is_frame: bool,
    has_active_element: bool,
}

impl Driver {
    /// Send every press of the action in one key-action sequence: `BiDi`
    /// `input.performActions` on local Firefox, classic Perform Actions on
    /// Safari and remote targets. One request keeps a large count within the
    /// action bound, and Safari's text coalescing cannot drop the modifiers.
    /// A failed request releases the input state, so no key stays held.
    pub(in crate::webdriver::session) fn semantic_press(
        &mut self,
        key: BrowserKey,
        modifiers: BrowserModifiers,
        count: u32,
        event_tx: &BrowserEventSender,
    ) -> Result<BrowserControlValue, BrowserControlFailure> {
        let inputs = (0..count).flat_map(|_| crate::semantic_keys::press_inputs(key, modifiers));
        self.pending_classic_history_start = None;
        let result = if self.firefox_bidi() {
            let context = self.press_context(event_tx);
            self.switch_firefox_keyboard_context(&context, event_tx);
            let mut payload = self.actions.key_sequence_payload(inputs);
            payload["context"] = json!(context);
            let result = self.call_bidi("input.performActions", &payload, event_tx).map(|_| ());
            if result.is_err() {
                let context = json!({ "context": context });
                let _ = self.call_bidi("input.releaseActions", &context, event_tx);
                self.actions = ActionState::default();
            }
            result
        } else if self.safari.is_some() {
            self.flush_safari_input(event_tx)
                .and_then(|()| self.perform_safari_keys(inputs, event_tx))
        } else {
            let payload = self.actions.key_sequence_payload(inputs);
            let result = self.classic_post("actions", &payload).map(|_| ());
            if result.is_err() {
                let _ = self.classic_delete("actions");
                self.actions = ActionState::default();
            }
            result
        };
        if !self.retain_frame_during_navigation {
            self.scrollbar.refresh_at = Instant::now();
            self.frames.demand();
        }
        result
            .map(|()| BrowserControlValue::Accepted)
            .map_err(|error| BrowserControlFailure::new("input_failed", error))
    }

    /// Dispatch one `BrowserInput` over Firefox `BiDi`, routing pointer and
    /// wheel actions to the top-level context (where parent-process async
    /// widget hit-testing crosses out-of-process frames) and routing keyboard
    /// actions to whichever document currently owns focus, while keeping each
    /// `KeyUp` paired with the context that received its `KeyDown`.
    pub(in crate::webdriver::session) fn perform_firefox_bidi_input(
        &mut self,
        input: BrowserInput,
        event_tx: &BrowserEventSender,
    ) -> Result<(), String> {
        let top = self.context_id.clone().unwrap_or_default();
        self.actions.set_top_context(self.context_id.as_deref());
        let is_keyboard = matches!(
            input,
            BrowserInput::KeyDown { .. } | BrowserInput::KeyUp { .. } | BrowserInput::InsertText { .. }
        );
        let context = match &input {
            BrowserInput::KeyDown { key, .. } => {
                let existing = if self.actions.has_down_keys() {
                    self.actions.keyboard_context().map(str::to_owned)
                } else {
                    None
                };
                let target = match existing {
                    Some(active) => active,
                    None => self.press_context(event_tx),
                };
                self.switch_firefox_keyboard_context(&target, event_tx);
                self.actions.note_key_down(*key);
                target
            }
            BrowserInput::KeyUp { key, .. } => {
                let target = self
                    .actions
                    .keyboard_context()
                    .map_or_else(|| top.clone(), str::to_owned);
                self.actions.note_key_up(*key);
                target
            }
            BrowserInput::InsertText { .. } => {
                let target = self.press_context(event_tx);
                self.switch_firefox_keyboard_context(&target, event_tx);
                target
            }
            BrowserInput::MouseMove { .. }
            | BrowserInput::MousePress { .. }
            | BrowserInput::MouseRelease { .. }
            | BrowserInput::Wheel { .. } => top,
        };
        let mut payload = self.actions.payload(input);
        payload["context"] = json!(context);
        let result = self.call_bidi("input.performActions", &payload, event_tx).map(|_| ());
        if result.is_err() && is_keyboard {
            let _ = self.call_bidi("input.releaseActions", &json!({ "context": context }), event_tx);
            self.actions = ActionState::default();
        }
        result
    }

    pub(in crate::webdriver::session) fn switch_firefox_keyboard_context(
        &mut self,
        target: &str,
        events: &BrowserEventSender,
    ) {
        self.actions.set_top_context(self.context_id.as_deref());
        if self.actions.keyboard_context() == Some(target) {
            return;
        }
        let release_previous = self
            .actions
            .keyboard_context()
            .filter(|_| self.actions.has_held_keyboard_state())
            .map(str::to_owned);
        if let Some(previous) = release_previous {
            let _ = self.call_bidi("input.releaseActions", &json!({ "context": previous }), events);
            self.actions.set_keyboard_context(target, true);
        } else {
            self.actions.set_keyboard_context(target, false);
        }
    }

    /// The browsing context that owns the document focus. `BiDi` key actions
    /// name one context, and key events sent to the top document do not reach
    /// a focused child frame, so keyboard input follows the focus left by a
    /// `ref` click, a point click, or user mouse steering.
    pub(in crate::webdriver::session) fn press_context(&mut self, events: &BrowserEventSender) -> String {
        let Some(top) = self.context_id.clone() else {
            return String::new();
        };
        if self
            .inspect_context_focus(&top, events)
            .is_none_or(|state| !state.active_is_frame)
        {
            return top;
        }
        let mut checked = Vec::new();
        let mut fallback = None;
        let cached = self
            .semantic
            .bidi_scan_contexts()
            .iter()
            .take(MAX_SEMANTIC_FRAMES)
            .cloned()
            .collect::<Vec<_>>();
        for context in cached {
            if let Some(state) = self.inspect_context_focus(&context, events)
                && !state.active_is_frame
            {
                if state.focused {
                    return context;
                }
                if fallback.is_none() && state.has_active_element {
                    fallback = Some(context.clone());
                }
            }
            checked.push(context);
        }
        let discovered = self
            .call_bidi("browsingContext.getTree", &json!({ "root": top }), events)
            .ok()
            .map_or_else(Vec::new, |tree| descendant_contexts(&tree, &top));
        for context in discovered {
            if checked.contains(&context) {
                continue;
            }
            if let Some(state) = self.inspect_context_focus(&context, events)
                && !state.active_is_frame
            {
                if state.focused {
                    return context;
                }
                if fallback.is_none() && state.has_active_element {
                    fallback = Some(context);
                }
            }
        }
        fallback.unwrap_or(top)
    }

    fn inspect_context_focus(&mut self, context: &str, events: &BrowserEventSender) -> Option<DocumentFocus> {
        let result = self
            .call_bidi(
                "script.evaluate",
                &json!({
                    "expression": format!(
                        "(async () => JSON.stringify(await ({})))()",
                        crate::semantic::focused_document_expression()
                    ),
                    "target": {"context": context},
                    "awaitPromise": true,
                }),
                events,
            )
            .ok()?;
        let value = super::frames::json_result(&result).ok()?;
        Some(DocumentFocus {
            focused: value.get("focused") == Some(&Value::Bool(true)),
            active_is_frame: value.get("activeIsFrame") == Some(&Value::Bool(true)),
            has_active_element: value.get("hasActiveElement") == Some(&Value::Bool(true)),
        })
    }
}

fn descendant_contexts(tree: &Value, root: &str) -> Vec<String> {
    let Some(roots) = tree.get("contexts").and_then(Value::as_array) else {
        return Vec::new();
    };
    let Some(root_entry) = roots.iter().find(|entry| entry["context"].as_str() == Some(root)) else {
        return Vec::new();
    };
    let mut pending = vec![root_entry];
    let mut output = Vec::new();
    while let Some(entry) = pending.pop() {
        if let Some(children) = entry.get("children").and_then(Value::as_array) {
            for child in children.iter().rev() {
                if let Some(context) = child.get("context").and_then(Value::as_str) {
                    output.push(context.to_owned());
                    if output.len() >= MAX_SEMANTIC_FRAMES {
                        return output;
                    }
                    pending.push(child);
                }
            }
        }
    }
    output
}
