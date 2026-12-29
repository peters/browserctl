//! Kind of the editable field that has the keyboard focus on the page.
//!
//! An embedder with its own text entry uses it to hide a password while the
//! person types. Only the kind leaves the page, never the value of the field.

use serde_json::Value;

/// Page expression that returns the wire name of a [`FieldFocus`].
pub(crate) const FIELD_FOCUS_EXPRESSION: &str = include_str!("field_focus.js");

/// Kind of the focused field, sampled alongside the frames of a page.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldFocus {
    /// No editable field has the focus, or the page gave no answer.
    #[default]
    None,
    /// A field that shows its text.
    Text,
    /// A field that hides its text.
    Password,
    /// The focus is in a frame or a closed component that the page cannot read,
    /// so the kind is unknown.
    Embedded,
}

impl FieldFocus {
    pub(crate) fn from_page_value(value: &Value) -> Self {
        serde_json::from_value(value.clone()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::FieldFocus;

    #[test]
    fn page_values_map_to_a_kind_and_other_values_to_none() {
        for (value, expected) in [
            (json!("none"), FieldFocus::None),
            (json!("text"), FieldFocus::Text),
            (json!("password"), FieldFocus::Password),
            (json!("embedded"), FieldFocus::Embedded),
            (json!("PASSWORD"), FieldFocus::None),
            (json!({ "password": true }), FieldFocus::None),
            (json!(null), FieldFocus::None),
        ] {
            assert_eq!(FieldFocus::from_page_value(&value), expected, "{value}");
        }
    }
}
