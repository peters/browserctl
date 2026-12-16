//! Active WebGL graphics renderer reporting and classification.
//!
//! Captures the renderer that the browser exposes to page scripts once at
//! startup on the initial `about:blank` document so callers can distinguish
//! hardware rendering from software rasterisers (such as `SwiftShader` or
//! llvmpipe) before running a protected flow.

use serde_json::Value;

/// Maximum length of a reported WebGL vendor or renderer string in Unicode
/// scalar values.
pub const MAX_GRAPHICS_STRING_CHARS: usize = 256;

/// Classification of the active WebGL graphics renderer.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphicsRendererKind {
    /// Hardware GPU renderer (for example NVIDIA, AMD, Intel, or Apple).
    Hardware,
    /// Software rasteriser (for example `SwiftShader`, llvmpipe, or softpipe).
    Software,
    /// The browser could not create a WebGL context.
    Unavailable,
    /// Renderer was not probed, could not be classified from masked values, or
    /// an older manifest omitted the field.
    #[default]
    Unreported,
}

impl GraphicsRendererKind {
    /// Stable public name. UI, CLI, and MCP use this spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hardware => "hardware",
            Self::Software => "software",
            Self::Unavailable => "unavailable",
            Self::Unreported => "unreported",
        }
    }
}

/// Active WebGL graphics renderer reported by a browser session.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct GraphicsRenderer {
    pub kind: GraphicsRendererKind,
    /// WebGL vendor reported by the browser (`UNMASKED_VENDOR_WEBGL` when
    /// available, otherwise `VENDOR`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    /// WebGL renderer reported by the browser (`UNMASKED_RENDERER_WEBGL` when
    /// available, otherwise `RENDERER`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renderer: Option<String>,
}

impl GraphicsRenderer {
    /// No renderer result was established.
    #[must_use]
    pub const fn unreported() -> Self {
        Self {
            kind: GraphicsRendererKind::Unreported,
            vendor: None,
            renderer: None,
        }
    }

    /// The browser could not create a WebGL 1 or WebGL 2 context.
    #[must_use]
    pub const fn unavailable() -> Self {
        Self {
            kind: GraphicsRendererKind::Unavailable,
            vendor: None,
            renderer: None,
        }
    }

    /// Classify and sanitize a WebGL probe result.
    #[must_use]
    pub fn from_webgl_strings(vendor: Option<&str>, renderer: Option<&str>, unmasked: bool) -> Self {
        let vendor = vendor.and_then(sanitize_graphics_string);
        let renderer = renderer.and_then(sanitize_graphics_string);
        let kind = classify_renderer(vendor.as_deref(), renderer.as_deref(), unmasked);
        Self { kind, vendor, renderer }
    }

    /// Sanitize strings from an untrusted or persisted manifest record.
    #[must_use]
    pub fn sanitized(&self) -> Self {
        Self {
            kind: self.kind,
            vendor: self.vendor.as_deref().and_then(sanitize_graphics_string),
            renderer: self.renderer.as_deref().and_then(sanitize_graphics_string),
        }
    }

    /// Parse the JSON object returned by the WebGL probe script.
    #[must_use]
    pub(crate) fn from_probe_object(value: &Value) -> Self {
        let Some(object) = value.as_object() else {
            return Self::unreported();
        };
        let Some(available) = object.get("available").and_then(Value::as_bool) else {
            return Self::unreported();
        };
        if !available {
            return Self::unavailable();
        }
        let unmasked = object.get("unmasked").and_then(Value::as_bool).unwrap_or(false);
        let vendor = object.get("vendor").and_then(Value::as_str);
        let renderer = object.get("renderer").and_then(Value::as_str);
        Self::from_webgl_strings(vendor, renderer, unmasked)
    }

    /// Parse a CDP `Runtime.evaluate` (`returnByValue: true`) reply.
    #[must_use]
    pub(crate) fn from_cdp_evaluate(reply: &Value) -> Self {
        if reply.get("exceptionDetails").is_some() {
            return Self::unreported();
        }
        reply
            .pointer("/result/value")
            .map_or_else(Self::unreported, Self::from_probe_object)
    }

    /// Parse a `WebDriver` `BiDi` `script.evaluate` reply whose expression
    /// returns `JSON.stringify(...)`.
    #[must_use]
    pub(crate) fn from_bidi_evaluate(reply: &Value) -> Self {
        if reply.get("type").and_then(Value::as_str) != Some("success") {
            return Self::unreported();
        }
        let Some(raw) = reply.pointer("/result/value").and_then(Value::as_str) else {
            return Self::unreported();
        };
        serde_json::from_str::<Value>(raw).map_or_else(|_| Self::unreported(), |value| Self::from_probe_object(&value))
    }

    /// Parse a classic `WebDriver` `/execute/sync` reply.
    #[must_use]
    pub(crate) fn from_classic_execute(reply: &Value) -> Self {
        reply
            .get("value")
            .map_or_else(Self::unreported, Self::from_probe_object)
    }
}

/// Read-only JavaScript expression evaluated once on `about:blank` before
/// initial navigation to detect the active WebGL renderer.
///
/// Immediately releases the probe context via `WEBGL_lose_context` so it does
/// not retain GPU resources.
pub(crate) const WEBGL_RENDERER_PROBE_EXPRESSION: &str = r#"(() => {
    try {
        const canvas = document.createElement("canvas");
        const gl = canvas.getContext("webgl2") || canvas.getContext("webgl");
        if (!gl) {
            return { available: false };
        }
        const debug = gl.getExtension("WEBGL_debug_renderer_info");
        const unmasked = Boolean(debug);
        const vendor = debug ? gl.getParameter(debug.UNMASKED_VENDOR_WEBGL) : gl.getParameter(gl.VENDOR);
        const renderer = debug ? gl.getParameter(debug.UNMASKED_RENDERER_WEBGL) : gl.getParameter(gl.RENDERER);
        const lose = gl.getExtension("WEBGL_lose_context");
        if (lose) {
            lose.loseContext();
        }
        return {
            available: true,
            unmasked,
            vendor: typeof vendor === "string" ? vendor : null,
            renderer: typeof renderer === "string" ? renderer : null
        };
    } catch (_error) {
        return { available: false };
    }
})()"#;

/// Classic `WebDriver` `/execute/sync` wrapper for [`WEBGL_RENDERER_PROBE_EXPRESSION`].
pub(crate) const WEBDRIVER_RENDERER_PROBE_SCRIPT: &str = r#"return (() => {
    try {
        const canvas = document.createElement("canvas");
        const gl = canvas.getContext("webgl2") || canvas.getContext("webgl");
        if (!gl) {
            return { available: false };
        }
        const debug = gl.getExtension("WEBGL_debug_renderer_info");
        const unmasked = Boolean(debug);
        const vendor = debug ? gl.getParameter(debug.UNMASKED_VENDOR_WEBGL) : gl.getParameter(gl.VENDOR);
        const renderer = debug ? gl.getParameter(debug.UNMASKED_RENDERER_WEBGL) : gl.getParameter(gl.RENDERER);
        const lose = gl.getExtension("WEBGL_lose_context");
        if (lose) {
            lose.loseContext();
        }
        return {
            available: true,
            unmasked,
            vendor: typeof vendor === "string" ? vendor : null,
            renderer: typeof renderer === "string" ? renderer : null
        };
    } catch (_error) {
        return { available: false };
    }
})();"#;

const SOFTWARE_RENDERER_MARKERS: &[&str] = &[
    "swiftshader",
    "subzero",
    "llvmpipe",
    "softpipe",
    "swrast",
    "microsoft basic render driver",
    "direct3d11 warp",
    "apple software renderer",
    "osmesa",
    "mesa offscreen",
];

fn classify_renderer(vendor: Option<&str>, renderer: Option<&str>, unmasked: bool) -> GraphicsRendererKind {
    if is_software_renderer(vendor, renderer) {
        return GraphicsRendererKind::Software;
    }
    if unmasked && (renderer.is_some() || vendor.is_some()) {
        return GraphicsRendererKind::Hardware;
    }
    GraphicsRendererKind::Unreported
}

fn is_software_renderer(vendor: Option<&str>, renderer: Option<&str>) -> bool {
    [vendor, renderer].into_iter().flatten().any(|text| {
        let lower = text.to_ascii_lowercase();
        SOFTWARE_RENDERER_MARKERS.iter().any(|marker| lower.contains(marker))
    })
}

fn sanitize_graphics_string(raw: &str) -> Option<String> {
    let mut sanitized = String::new();
    let mut count = 0usize;
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !sanitized.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            if count >= MAX_GRAPHICS_STRING_CHARS {
                break;
            }
            sanitized.push(' ');
            count += 1;
            pending_space = false;
        }
        if count >= MAX_GRAPHICS_STRING_CHARS {
            break;
        }
        sanitized.push(ch);
        count += 1;
    }
    (!sanitized.is_empty()).then_some(sanitized)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn hardware_renderers_are_classified_as_hardware() {
        for (vendor, renderer) in [
            ("NVIDIA Corporation", "NVIDIA GeForce GTX 980/PCIe/SSE2"),
            (
                "Google Inc. (NVIDIA)",
                "ANGLE (NVIDIA, Vulkan 1.3.277 (NVIDIA GeForce RTX 4090 (0x00002684)), NVIDIA)",
            ),
            (
                "Google Inc. (AMD)",
                "ANGLE (AMD, Radeon RX 7900 XTX (RADV NAVI31), OpenGL 4.6)",
            ),
            (
                "Google Inc. (Intel)",
                "ANGLE (Intel, Mesa Intel(R) UHD Graphics 630 (CFL GT2), OpenGL 4.6)",
            ),
            (
                "Google Inc. (Apple)",
                "ANGLE (Apple, ANGLE Metal Renderer: Apple M3 Max, Unspecified Version)",
            ),
            ("Apple Inc.", "Apple GPU"),
        ] {
            let info = GraphicsRenderer::from_webgl_strings(Some(vendor), Some(renderer), true);
            assert_eq!(info.kind, GraphicsRendererKind::Hardware, "{vendor} / {renderer}");
            assert_eq!(info.vendor.as_deref(), Some(vendor));
            assert_eq!(info.renderer.as_deref(), Some(renderer));
        }
    }

    #[test]
    fn software_renderers_are_classified_as_software() {
        for (vendor, renderer) in [
            (
                "Google Inc. (Google)",
                "ANGLE (Google, Vulkan 1.3.0 (SwiftShader Device (Subzero) (0x0000C0DE)), SwiftShader driver)",
            ),
            ("Google Inc.", "Google SwiftShader"),
            (
                "Google Inc. (Mesa)",
                "ANGLE (Mesa, Vulkan 1.4.354 (llvmpipe (LLVM 22.1.2 256 bits) (0x00000000)), llvmpipe)",
            ),
            ("Mesa", "llvmpipe (LLVM 18.1.3, 256 bits)"),
            ("Mesa/X.org", "softpipe"),
            ("Mesa", "Gallium 0.4 on swrast"),
            (
                "Google Inc. (Microsoft)",
                "ANGLE (Microsoft, Microsoft Basic Render Driver Direct3D11 vs_5_0 ps_5_0, D3D11)",
            ),
            ("Microsoft", "Direct3D11 WARP"),
            ("Apple Inc.", "Apple Software Renderer"),
            ("Brian Paul", "Mesa OffScreen"),
        ] {
            let info = GraphicsRenderer::from_webgl_strings(Some(vendor), Some(renderer), true);
            assert_eq!(info.kind, GraphicsRendererKind::Software, "{vendor} / {renderer}");
        }
    }

    #[test]
    fn masked_strings_do_not_falsely_claim_hardware() {
        let masked = GraphicsRenderer::from_webgl_strings(Some("Mozilla"), Some("Mozilla"), false);
        assert_eq!(masked.kind, GraphicsRendererKind::Unreported);
        assert_eq!(masked.vendor.as_deref(), Some("Mozilla"));
        assert_eq!(masked.renderer.as_deref(), Some("Mozilla"));

        let masked_software =
            GraphicsRenderer::from_webgl_strings(Some("Google Inc."), Some("Google SwiftShader"), false);
        assert_eq!(masked_software.kind, GraphicsRendererKind::Software);
    }

    #[test]
    fn probe_parsers_handle_cdp_bidi_classic_unavailable_and_malformed_replies() {
        let cdp = json!({
            "result": {
                "type": "object",
                "value": {
                    "available": true,
                    "unmasked": true,
                    "vendor": "Google Inc. (Google)",
                    "renderer": "ANGLE (Google, Vulkan 1.3.0 (SwiftShader Device (Subzero) (0x0000C0DE)), SwiftShader driver)"
                }
            }
        });
        assert_eq!(
            GraphicsRenderer::from_cdp_evaluate(&cdp).kind,
            GraphicsRendererKind::Software
        );
        assert_eq!(
            GraphicsRenderer::from_cdp_evaluate(&json!({"exceptionDetails": {"text": "boom"}})),
            GraphicsRenderer::unreported()
        );

        let bidi = json!({
            "type": "success",
            "result": {
                "type": "string",
                "value": r#"{"available":true,"unmasked":true,"vendor":"NVIDIA Corporation","renderer":"NVIDIA GeForce GTX 980"}"#
            }
        });
        let bidi_info = GraphicsRenderer::from_bidi_evaluate(&bidi);
        assert_eq!(bidi_info.kind, GraphicsRendererKind::Hardware);
        assert_eq!(bidi_info.renderer.as_deref(), Some("NVIDIA GeForce GTX 980"));
        assert_eq!(
            GraphicsRenderer::from_bidi_evaluate(&json!({"type": "exception"})),
            GraphicsRenderer::unreported()
        );

        let classic = json!({
            "value": {
                "available": false
            }
        });
        assert_eq!(
            GraphicsRenderer::from_classic_execute(&classic),
            GraphicsRenderer::unavailable()
        );
        assert_eq!(
            GraphicsRenderer::from_classic_execute(&json!({"value": "unexpected"})),
            GraphicsRenderer::unreported()
        );
    }

    #[test]
    fn sanitization_strips_controls_and_bounds_length() {
        let long = "A".repeat(MAX_GRAPHICS_STRING_CHARS + 50);
        let info = GraphicsRenderer::from_webgl_strings(Some("  NVIDIA\n\tCorp\x00 "), Some(&long), true);
        assert_eq!(info.vendor.as_deref(), Some("NVIDIA Corp"));
        assert_eq!(
            info.renderer.as_deref().map(|s| s.chars().count()),
            Some(MAX_GRAPHICS_STRING_CHARS)
        );
        assert_eq!(
            GraphicsRenderer::from_webgl_strings(Some(" \t\r\n "), Some("\x1b"), true),
            GraphicsRenderer::unreported()
        );
    }
}
