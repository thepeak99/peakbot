//! `view_image` — load a local image file into the model's vision context.
//! Anthropic-only: no other provider's tool-result channel carries images, so
//! registration is gated to that provider.

use crate::image_cache::{self, ImageRef};
use crate::tools::image_fit::{self, fit_under_ceiling};
use crate::vision::{AttachmentError, load_image_from_path, media_type_from_mime};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rig_core::completion::ToolDefinition;
use rig_core::completion::message::MimeType;
use rig_core::tool::Tool;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::Path;

/// Also `Tool::NAME` below — kept as one source of truth so other modules
/// (e.g. T4) can reference `view_image::NAME` without risking drift.
pub const NAME: &str = "view_image";

#[derive(Debug, thiserror::Error)]
pub enum ViewImageError {
    #[error(transparent)]
    Load(#[from] AttachmentError),
    /// `auto_resize: false` on an image whose base64 payload exceeds the
    /// endpoint's ceiling (§A1/A2). Model-visible: rig feeds `e.to_string()`
    /// back as the tool result, so the model can read this and retry.
    #[error(
        "image is too large for this endpoint: {path} encodes to {base64_bytes} base64 bytes, \
         over the {ceiling} byte limit. Re-run with auto_resize true (the default) to downscale \
         it automatically."
    )]
    TooLarge {
        path: String,
        base64_bytes: usize,
        ceiling: usize,
    },
    /// `fit_under_ceiling` gave up (unsupported format, undecodable bytes,
    /// codec failure, or an unattainable ceiling). Model-visible so it can
    /// see the concrete reason instead of a generic failure.
    #[error("could not fit image under this endpoint's ceiling: {0}")]
    Fit(#[from] image_fit::FitError),
}

#[derive(Deserialize)]
pub struct ViewImageArgs {
    /// Path to the image file. Supports `/abs`, `./rel`, and `~/home` forms.
    path: String,
    /// Models routinely omit optional params, so the serde default and the
    /// schema default must both be `true` — see `auto_resize_defaults_to_true_in_serde_and_in_the_schema`.
    #[serde(default = "default_true")]
    auto_resize: bool,
}

/// `#[serde(default)]` on a `bool` yields `false`; this named fn is what
/// actually makes the default `true`.
const fn default_true() -> bool {
    true
}

/// rig parses two shapes (`ToolResultContent::from_tool_output`). `Plain`
/// yields exactly one Image block — today's contract, byte-identical.
/// `Resized` yields `[Text, Image]`, the only channel through which a
/// notice actually reaches the model (an extra field bolted onto `Plain`
/// is silently dropped by rig, never seen by the model).
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum ViewImageOutput {
    Plain(PlainImage),
    Resized(ResizedImage),
}

/// These field names and the `type: "image"` tag are the exact contract
/// `from_tool_output` parses.
#[derive(Debug, Serialize)]
pub struct PlainImage {
    #[serde(rename = "type")]
    kind: &'static str,
    data: String,
    #[serde(rename = "mimeType")]
    mime_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_ref: Option<ImageRef>,
}

/// `response` becomes rig's Text block; `parts[0]` becomes the Image block.
#[derive(Debug, Serialize)]
pub struct ResizedImage {
    response: String,
    parts: [PlainImage; 1],
    #[serde(skip_serializing_if = "Option::is_none")]
    image_ref: Option<ImageRef>,
}

/// Test-only ergonomic accessors — production code builds/matches the enum
/// directly (`call`), but the fixtures below read it back a lot.
#[cfg(test)]
impl ViewImageOutput {
    fn kind(&self) -> &'static str {
        match self {
            Self::Plain(p) => p.kind,
            Self::Resized(r) => r.parts[0].kind,
        }
    }

    fn data(&self) -> &str {
        match self {
            Self::Plain(p) => &p.data,
            Self::Resized(r) => &r.parts[0].data,
        }
    }

    fn mime_type(&self) -> &str {
        match self {
            Self::Plain(p) => &p.mime_type,
            Self::Resized(r) => &r.parts[0].mime_type,
        }
    }

    fn image_ref(&self) -> Option<ImageRef> {
        match self {
            Self::Plain(p) => p.image_ref.clone(),
            Self::Resized(r) => r.image_ref.clone(),
        }
    }
}

/// The tool's construction site (`providers/mod.rs`) is the only place that
/// ever builds one, and nothing (de)serialises it — a bare struct held only
/// long enough to satisfy `Tool`.
pub struct ViewImageTool {
    max_image_base64_bytes: usize,
}

impl ViewImageTool {
    pub fn new(max_image_base64_bytes: usize) -> Self {
        Self {
            max_image_base64_bytes,
        }
    }
}

impl Tool for ViewImageTool {
    const NAME: &'static str = NAME;
    type Error = ViewImageError;
    type Args = ViewImageArgs;
    type Output = ViewImageOutput;

    async fn definition(&self, _prompt: String) -> ToolDefinition {
        ToolDefinition {
            name: Self::NAME.to_string(),
            description: "Load a local image file so you can SEE it. Use this when you need to \
                visually inspect an image on disk — a screenshot, diagram, photo, chart, or UI \
                capture — rather than reading its raw bytes as text. Supported formats: PNG, JPEG, \
                GIF, WEBP (max 10 MB). Provide a filesystem path (`/abs/path.png`, `./rel.png`, or \
                `~/path.png`). The image is fed directly into your vision context. It is loaded \
                for the current turn only; call this tool again later if you need to see it again. \
                Oversized images are downscaled to fit automatically; pass auto_resize:false to \
                send the original unmodified."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Filesystem path to the image (e.g. /tmp/shot.png, ./diagram.jpg, ~/pics/ui.webp)."
                    },
                    "auto_resize": {
                        "type": "boolean",
                        "default": true,
                        "description": "Downscale the image if it would exceed this endpoint's image size limit (default true). Set false to send the file untouched; an oversized file then fails with an error instead."
                    }
                },
                "required": ["path"]
            }),
        }
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, Self::Error> {
        // Reuse the user-attachment loader: path resolution, the 10 MB cap,
        // media-type inference, and the format allowlist all live there.
        let loaded = load_image_from_path(Path::new(&args.path))?;
        let (bytes, media_type) = (loaded.bytes, loaded.media_type);

        // auto_resize:false must refuse an oversized image without ever
        // decoding it; fit_under_ceiling has no notion of auto_resize, so
        // the gate that turns "over ceiling" into a hard error lives here.
        if !args.auto_resize
            && let Some(base64_bytes) = base64::encoded_len(bytes.len(), true)
            && base64_bytes > self.max_image_base64_bytes
        {
            return Err(ViewImageError::TooLarge {
                path: args.path,
                base64_bytes,
                ceiling: self.max_image_base64_bytes,
            });
        }

        let mime_type = media_type.to_mime_type().to_string();
        let fitted = fit_under_ceiling(bytes, media_type.clone(), self.max_image_base64_bytes)?;

        // Construct minimal args JSON for display_name extraction.
        let args_json = serde_json::json!({ "path": args.path });
        let display_name = display_name_for(&args_json.to_string());
        // image_ref.id is a content address (sha256) of these bytes: spill
        // over the bytes we're about to send, not the source file, or the
        // id would address a payload nobody — model or GET /images/{id} —
        // ever actually sees (§A5). A spill failure must never fail the
        // call — the model still gets the image.
        let image_ref = image_cache::spill(&fitted.bytes, media_type, &display_name);
        let data = STANDARD.encode(&fitted.bytes);

        tracing::info!(
            target: "peakbot",
            tool_type = "view_image",
            path = args.path,
            "view_image tool executed"
        );

        let output = match fitted.resize {
            None => ViewImageOutput::Plain(PlainImage {
                kind: "image",
                data,
                mime_type,
                image_ref,
            }),
            Some(report) => ViewImageOutput::Resized(ResizedImage {
                response: resize_notice(&report, self.max_image_base64_bytes, &mime_type),
                parts: [PlainImage {
                    kind: "image",
                    data,
                    mime_type,
                    image_ref: None,
                }],
                image_ref,
            }),
        };

        Ok(output)
    }
}

/// The exact wording is specified verbatim (§A4): one line, no `"` and no
/// newline — rig does `response.to_string()` on the JSON string, so any
/// quote or newline here would arrive escaped in front of the model.
fn resize_notice(report: &image_fit::ResizeReport, ceiling: usize, mime_type: &str) -> String {
    let format_name = mime_type.strip_prefix("image/").unwrap_or(mime_type);
    format!(
        "Auto-resized to fit this endpoint's image ceiling ({}): {}x{} {format_name}, {} -> \
         {}x{} {format_name}, {}. Fine detail may be lost; pass auto_resize false to send the \
         original unmodified.",
        format_mb_base64(ceiling),
        report.from.0,
        report.from.1,
        format_mb_base64(report.from_b64),
        report.to.0,
        report.to.1,
        format_mb_base64(report.to_b64),
    )
}

fn format_mb_base64(bytes: usize) -> String {
    format!("{:.2} MB base64", bytes as f64 / (1024.0 * 1024.0))
}

/// Mirrors only the fields we need from a serialized `ViewImageOutput`.
/// `data` is typed `IgnoredAny` so serde skips its (potentially multi-MB)
/// base64 bytes without allocating a `String` for them.
#[derive(Deserialize)]
struct PartialViewImageOutput {
    #[serde(default, rename = "data")]
    _data: serde::de::IgnoredAny,
    #[serde(default, rename = "parts")]
    _parts: serde::de::IgnoredAny,
    #[serde(default)]
    image_ref: Option<ImageRef>,
}

/// Extracts the `image_ref` from a tool's serialized JSON output, or `None`
/// if it isn't a `view_image` output (or carries no ref). Never panics.
/// Also covers `PartialViewImageOutput`, which is only reachable through
/// this fn. Called by `ui::app_state` (T4) to populate `ChatMessage.images`.
pub fn image_ref_from_output(json: &str) -> Option<ImageRef> {
    serde_json::from_str::<PartialViewImageOutput>(json)
        .ok()?
        .image_ref
}

/// Re-derive an [`ImageRef`] from a persisted `view_image` tool result.
///
/// Parses both output shapes (Plain top-level `data`/`mimeType` and Resized
/// `parts[0].data`/`parts[0].mimeType`), decodes the base64 payload, and
/// spills it via `image_cache::spill`. The returned ref's `id` is the
/// content address (sha256 of decoded bytes + extension) and `display_name`
/// is the basename of `arguments.path`. Returns `None` for non-`view_image`
/// outputs, elided notices, invalid JSON/base64, unsupported media types,
/// or spill failure — never panics. Used by `ui::app_state` to heal stale
/// view_image rows whose cached image file is missing or zero-byte.
pub fn spill_ref_from_output(args_json: &str, result_json: &str) -> Option<ImageRef> {
    // Parse the payload shape and extract base64 data + mime type.
    let (data_b64, mime) = match serde_json::from_str::<serde_json::Value>(result_json) {
        Ok(value) => {
            // Plain shape: top-level data + mimeType.
            if value.get("type").and_then(|v| v.as_str()) == Some("image") {
                let data = value.get("data").and_then(|v| v.as_str())?.to_string();
                let mime = value.get("mimeType").and_then(|v| v.as_str())?.to_string();
                (data, mime)
            } else {
                // Resized shape: parts[0].data + parts[0].mimeType.
                let parts = value.get("parts").and_then(|v| v.as_array())?;
                let part = parts.first()?;
                let data = part.get("data").and_then(|v| v.as_str())?.to_string();
                let mime = part.get("mimeType").and_then(|v| v.as_str())?.to_string();
                (data, mime)
            }
        }
        Err(_) => return None,
    };

    // Convert mime string to ImageMediaType via the existing conversion;
    // unsupported types (svg/tiff/heic/…) return None.
    let media_type = media_type_from_mime(&mime)?;

    // Decode base64 payload; invalid base64 returns None.
    let bytes = match STANDARD.decode(&data_b64) {
        Ok(bytes) => bytes,
        Err(_) => return None,
    };

    // Display name is the basename of arguments.path, or "image" if unknown.
    let display_name = display_name_for(args_json);

    // Spill the decoded bytes (idempotent via content address).
    image_cache::spill(&bytes, media_type, &display_name)
}

/// Extract the display name from view_image tool arguments — the basename of
/// `arguments.path`, or "image" if the path has no basename or is unparseable.
/// Shared by live calls and transcript healing to ensure consistency.
fn display_name_for(args_json: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(args_json) {
        Ok(value) => {
            if let Some(path) = value.get("path").and_then(|p| p.as_str()) {
                Path::new(path)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "image".to_string())
            } else {
                "image".to_string()
            }
        }
        Err(_) => "image".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig_core::completion::message::ToolResultContent;
    use sha2::{Digest, Sha256};
    use std::io::Write;
    use std::path::{Path, PathBuf};

    /// Matches `AnthropicConfig`'s default (`config::mod.rs`) — none of
    /// these fixtures approach it, so its exact value is irrelevant to them.
    const TEST_CEILING: usize = 5 * 1024 * 1024;

    fn write_png(bytes: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "peakbot-view-image-{}-{}.png",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let mut f = std::fs::File::create(&path).expect("create tempfile");
        f.write_all(bytes).expect("write tempfile");
        path
    }

    #[tokio::test]
    async fn loads_image_as_image_json() {
        let path = write_png(b"fake png bytes");
        let out = ViewImageTool::new(TEST_CEILING)
            .call(ViewImageArgs {
                path: path.to_string_lossy().into_owned(),
                auto_resize: true,
            })
            .await
            .expect("should load");
        assert_eq!(out.kind(), "image");
        assert_eq!(out.mime_type(), "image/png");
        assert_eq!(STANDARD.decode(out.data()).unwrap(), b"fake png bytes");
        let _ = std::fs::remove_file(&path);
    }

    /// Pin our output to rig's contract: the serialized JSON must round-trip
    /// through `from_tool_output` into an actual image tool-result. If a rig
    /// upgrade changes the convention, this fails loudly.
    #[tokio::test]
    async fn output_roundtrips_into_rig_image_tool_result() {
        let path = write_png(b"x");
        let out = ViewImageTool::new(TEST_CEILING)
            .call(ViewImageArgs {
                path: path.to_string_lossy().into_owned(),
                auto_resize: true,
            })
            .await
            .expect("should load");
        let json = serde_json::to_string(&out).expect("serialize");
        let content = ToolResultContent::from_tool_output(json);
        assert_eq!(content.len(), 1);
        assert!(
            matches!(content.first(), ToolResultContent::Image(_)),
            "expected rig to parse our output as an Image tool result"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// THE load-bearing test (TEST PLAN #11). rig's `from_tool_output` drops
    /// any extra field bolted onto the plain `{type, data, mimeType}` shape
    /// (message.rs:913-988) — a `notice` field there would silently never
    /// reach the model. Only the `[response, parts]` hybrid shape does. This
    /// test proves a `Resized` output actually produces `[Text, Image]`
    /// model-visible content, not just JSON that happens to contain the
    /// right words. A `notice` field bolted onto the plain shape fails here
    /// with `content.len() == 1`.
    #[test]
    fn resized_output_reaches_the_model_as_text_plus_image() {
        let notice = "Auto-resized to fit this endpoint's image ceiling (5.00 MB base64): \
            4128x2208 png, 11.12 MB base64 -> 1568x839 png, 1.61 MB base64. Fine detail may be \
            lost; pass auto_resize false to send the original unmodified."
            .to_string();
        let out = ViewImageOutput::Resized(ResizedImage {
            response: notice,
            parts: [PlainImage {
                kind: "image",
                data: STANDARD.encode(b"resized png bytes"),
                mime_type: "image/png".to_string(),
                image_ref: None,
            }],
            image_ref: None,
        });
        let json = serde_json::to_string(&out).expect("serialize");

        let content = ToolResultContent::from_tool_output(json);
        assert_eq!(
            content.len(),
            2,
            "a Resized output must reach the model as exactly two blocks: Text then Image"
        );

        let ToolResultContent::Text(text) = content.first() else {
            panic!(
                "content[0] must be a Text block, got: {:?}",
                content.first()
            );
        };
        assert!(
            text.text.contains("4128x2208"),
            "notice must carry the original dimensions: {}",
            text.text
        );
        assert!(
            text.text.contains("1568x839"),
            "notice must carry the new dimensions: {}",
            text.text
        );
        assert!(
            text.text.contains("5.00 MB"),
            "notice must carry the ceiling: {}",
            text.text
        );
        assert!(
            text.text.contains("auto_resize"),
            "notice must mention the auto_resize off-switch: {}",
            text.text
        );

        let rest = content.rest();
        let second = rest.first().expect("a second content block");
        assert!(
            matches!(second, ToolResultContent::Image(_)),
            "content[1] must be an Image block, got: {second:?}"
        );
    }

    /// Pin the wire shape: rig 0.36 flattened the source as a duplicate
    /// `type` key; rig 0.38 nests it under `source`. A regression fails here.
    #[test]
    fn anthropic_image_tool_result_wire_shape_has_nested_source() {
        use rig_core::completion::message::{
            ImageMediaType, Message as GenericMessage, ToolResult, ToolResultContent, UserContent,
        };
        use rig_core::one_or_many::OneOrMany;
        use rig_core::providers::anthropic::completion::Message as AnthropicMessage;

        let generic = GenericMessage::User {
            content: OneOrMany::one(UserContent::ToolResult(ToolResult {
                id: "call_1".into(),
                call_id: None,
                content: OneOrMany::one(ToolResultContent::image_base64(
                    "AAAA",
                    Some(ImageMediaType::PNG),
                    None,
                )),
            })),
        };

        let wire = AnthropicMessage::try_from(generic).expect("convert to anthropic message");
        let value = serde_json::to_value(&wire).expect("serialize anthropic message");

        // content[0] is the tool_result block; its content[0] is the image block.
        let image_block = &value["content"][0]["content"][0];
        assert_eq!(
            image_block["type"], "image",
            "image tool-result block must be tagged `image`, got: {image_block}"
        );
        assert_eq!(
            image_block["source"]["type"], "base64",
            "image source must nest under `source`, not flatten a duplicate `type` key: {image_block}"
        );
        assert_eq!(image_block["source"]["data"], "AAAA");
    }

    #[tokio::test]
    async fn missing_file_errors() {
        let err = ViewImageTool::new(TEST_CEILING)
            .call(ViewImageArgs {
                path: "/does/not/exist-view-image-xyz.png".to_string(),
                auto_resize: true,
            })
            .await
            .expect_err("should error");
        assert!(matches!(
            err,
            ViewImageError::Load(AttachmentError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn unsupported_extension_errors() {
        let path = std::env::temp_dir().join(format!(
            "peakbot-view-image-{}-{}.txt",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&path, b"hi").unwrap();
        let err = ViewImageTool::new(TEST_CEILING)
            .call(ViewImageArgs {
                path: path.to_string_lossy().into_owned(),
                auto_resize: true,
            })
            .await
            .expect_err("should error");
        assert!(matches!(
            err,
            ViewImageError::Load(AttachmentError::UnsupportedMediaType(_))
        ));
        let _ = std::fs::remove_file(&path);
    }

    // -- TEST PLAN #10: auto_resize: false on an oversized image must fail
    //    fast with a model-readable, actionable error (§A1).
    //
    // NOT driven through ViewImageTool::call: the ceiling check needs a
    // configured ceiling (ViewImageTool::new(max_image_base64_bytes), §A6),
    // and wiring that into call()/providers/mod.rs is explicitly out of
    // scope for this RED-tests pass. This pins the error type's contract
    // directly — see GAPS in the report for the full end-to-end version.

    #[test]
    fn auto_resize_false_on_oversized_image_errors_without_calling_the_model() {
        let err = ViewImageError::TooLarge {
            path: "/tmp/x.png".to_string(),
            base64_bytes: 11_663_068,
            ceiling: 5 * 1024 * 1024,
        };
        let msg = err.to_string();
        assert!(
            msg.contains("auto_resize"),
            "error must mention auto_resize as the off-switch/retry path: {msg}"
        );
        assert!(
            msg.contains("11663068"),
            "error must contain the actual base64 byte count: {msg}"
        );
        assert!(
            msg.contains("5242880"),
            "error must contain the ceiling byte count: {msg}"
        );
        assert!(matches!(err, ViewImageError::TooLarge { .. }));
    }

    // ==================================================================
    // T3: `NAME` const, image_cache spill integration, `image_ref_from_output`.
    //
    // Isolation: `image_cache::spill` writes into the real, process-wide
    // `<temp>/peakbot/images/` — the injectable `spill_in`/`path_for_in`
    // seam lives inside `image_cache` and is not visible from here. Every
    // image payload below is therefore made content-unique (process id +
    // a monotonically increasing counter + a fresh UUID baked into the
    // bytes) so no two tests — in this file, under a parallel test run, or
    // against a developer's real cache — can ever collide on the same
    // content address. Spilled files and temp source files/dirs are
    // removed best-effort at the end of each test.
    // ==================================================================

    use crate::image_cache::{self, ImageRef};
    use std::sync::atomic::{AtomicU64, Ordering};

    static UNIQUE_COUNTER: AtomicU64 = AtomicU64::new(0);

    /// Bytes that can never collide with any other spill in the system:
    /// pid + a monotonic counter + a fresh UUID, padded (with a
    /// non-repeating tail) up to `min_len`.
    fn unique_bytes(tag: &str, min_len: usize) -> Vec<u8> {
        let n = UNIQUE_COUNTER.fetch_add(1, Ordering::SeqCst);
        let mut bytes = format!(
            "peakbot-view-image-test-{tag}-{}-{}-{n}\n",
            std::process::id(),
            uuid::Uuid::new_v4()
        )
        .into_bytes();
        let mut filler: u8 = 0;
        let target = min_len.max(bytes.len());
        bytes.resize_with(target, || {
            filler = filler.wrapping_add(1);
            filler
        });
        bytes
    }

    /// Write `bytes` to a fresh, uniquely-named temp file named
    /// `<file_stem>.<ext>`. When `nested` is true the file is placed under
    /// a freshly created, uniquely-named subdirectory of the system temp
    /// dir, so tests can prove `display_name` is a *basename* and not the
    /// full path (the subdir name never matches the file's basename).
    fn write_temp_image(bytes: &[u8], ext: &str, nested: bool, file_stem: &str) -> PathBuf {
        let mut dir = std::env::temp_dir();
        if nested {
            dir = dir.join(format!(
                "peakbot-view-image-nested-{}",
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&dir).expect("mkdir nested temp dir");
        }
        let path = dir.join(format!("{file_stem}.{ext}"));
        let mut f = std::fs::File::create(&path).expect("create tempfile");
        f.write_all(bytes).expect("write tempfile");
        path
    }

    /// Best-effort cleanup of a temp source file (and, if `write_temp_image`
    /// created a nested dir for it, that dir too).
    fn cleanup_source(path: &Path) {
        let _ = std::fs::remove_file(path);
        if let Some(parent) = path.parent()
            && parent
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("peakbot-view-image-nested-"))
        {
            let _ = std::fs::remove_dir(parent);
        }
    }

    /// Best-effort cleanup of whatever `image_cache::spill` wrote for `id`.
    fn cleanup_spill(id: &str) {
        if let Some(p) = image_cache::path_for(id) {
            let _ = std::fs::remove_file(p);
        }
    }

    // -- 1. NAME const, no drift from the trait impl ---------------------

    #[test]
    fn name_const_equals_view_image() {
        assert_eq!(super::NAME, "view_image");
    }

    #[test]
    fn tool_name_trait_matches_name_const() {
        assert_eq!(
            <ViewImageTool as Tool>::NAME,
            super::NAME,
            "Tool::NAME must not drift from the module-level NAME const that other \
             modules (e.g. T4) will reference"
        );
    }

    // -- 2. spilled bytes are byte-identical to the source file ----------

    #[tokio::test]
    async fn call_spills_bytes_byte_identical_to_source_file() {
        let bytes = unique_bytes("byte-identical", 4096);
        let path = write_temp_image(
            &bytes,
            "png",
            false,
            &format!("byte-identical-{}", uuid::Uuid::new_v4()),
        );

        let out = ViewImageTool::new(TEST_CEILING)
            .call(ViewImageArgs {
                path: path.to_string_lossy().into_owned(),
                auto_resize: true,
            })
            .await
            .expect("should load");

        let image_ref = out
            .image_ref()
            .expect("expected image_ref to be Some after a successful spill");
        let spilled_path = image_cache::path_for(&image_ref.id)
            .expect("image_cache::path_for should resolve the id the tool just spilled");
        let on_disk = std::fs::read(&spilled_path).expect("read spilled file");
        assert_eq!(
            on_disk, bytes,
            "spilled bytes must be byte-identical to the source file"
        );

        cleanup_spill(&image_ref.id);
        cleanup_source(&path);
    }

    // -- 3. adding image_ref must not change the existing data/type/mimeType

    #[tokio::test]
    async fn call_output_still_carries_full_base64_data_type_and_mime_type() {
        let bytes = unique_bytes("full-payload-unchanged", 8192);
        let path = write_temp_image(
            &bytes,
            "jpg",
            false,
            &format!("full-payload-{}", uuid::Uuid::new_v4()),
        );

        let out = ViewImageTool::new(TEST_CEILING)
            .call(ViewImageArgs {
                path: path.to_string_lossy().into_owned(),
                auto_resize: true,
            })
            .await
            .expect("should load");

        assert_eq!(out.kind(), "image");
        assert_eq!(out.mime_type(), "image/jpeg");
        assert_eq!(
            STANDARD.decode(out.data()).expect("base64 decode"),
            bytes,
            "data must still carry the FULL image, unabridged, after adding image_ref"
        );

        if let Some(r) = out.image_ref() {
            cleanup_spill(&r.id);
        }
        cleanup_source(&path);
    }

    // -- 4. image_ref: Some, display_name is a basename, id resolves -----

    #[tokio::test]
    async fn call_output_image_ref_has_basename_display_name_and_resolvable_id() {
        let bytes = unique_bytes("basename-check", 2048);
        // nested=true: the source path has extra directory components, so a
        // display_name equal to the *full path* (a bug) is distinguishable
        // from one equal to just the basename (correct).
        let path = write_temp_image(&bytes, "png", true, "shot");

        let out = ViewImageTool::new(TEST_CEILING)
            .call(ViewImageArgs {
                path: path.to_string_lossy().into_owned(),
                auto_resize: true,
            })
            .await
            .expect("should load");

        let image_ref = out.image_ref().expect("expected image_ref to be Some");
        assert_eq!(
            image_ref.display_name, "shot.png",
            "display_name must be the source file's basename, not the full path"
        );
        assert_ne!(
            image_ref.display_name,
            path.to_string_lossy(),
            "display_name must not be the full path"
        );
        assert!(
            image_cache::path_for(&image_ref.id).is_some(),
            "image_cache::path_for must resolve the id to an existing spilled file"
        );

        cleanup_spill(&image_ref.id);
        cleanup_source(&path);
    }

    #[tokio::test]
    async fn call_output_image_ref_display_name_is_basename_for_unicode_filename() {
        let bytes = unique_bytes("unicode-basename", 2048);
        let stem = "\u{30b9}\u{30af}\u{30ea}\u{30fc}\u{30f3}\u{30b7}\u{30e7}\u{30c3}\u{30c8} 001";
        let path = write_temp_image(&bytes, "png", true, stem);
        let expected_basename = path.file_name().unwrap().to_string_lossy().into_owned();

        let out = ViewImageTool::new(TEST_CEILING)
            .call(ViewImageArgs {
                path: path.to_string_lossy().into_owned(),
                auto_resize: true,
            })
            .await
            .expect("should load");

        let image_ref = out.image_ref().expect("expected image_ref to be Some");
        assert_eq!(
            image_ref.display_name, expected_basename,
            "unicode basenames must pass through to display_name unmodified"
        );

        cleanup_spill(&image_ref.id);
        cleanup_source(&path);
    }

    // -- 5. calling the tool twice on the same file dedupes end-to-end ---

    #[tokio::test]
    async fn calling_tool_twice_on_same_file_dedupes_to_same_image_ref_id() {
        let bytes = unique_bytes("dedupe-through-tool", 4096);
        let path = write_temp_image(
            &bytes,
            "gif",
            false,
            &format!("dedupe-{}", uuid::Uuid::new_v4()),
        );

        let first = ViewImageTool::new(TEST_CEILING)
            .call(ViewImageArgs {
                path: path.to_string_lossy().into_owned(),
                auto_resize: true,
            })
            .await
            .expect("first call should load");
        let second = ViewImageTool::new(TEST_CEILING)
            .call(ViewImageArgs {
                path: path.to_string_lossy().into_owned(),
                auto_resize: true,
            })
            .await
            .expect("second call should load");

        let first_ref = first
            .image_ref()
            .expect("first call's image_ref should be Some");
        let second_ref = second
            .image_ref()
            .expect("second call's image_ref should be Some");
        assert_eq!(
            first_ref.id, second_ref.id,
            "calling the tool twice on identical bytes must dedupe to the same content address"
        );

        cleanup_spill(&first_ref.id);
        cleanup_source(&path);
    }

    // -- 6. image_ref_from_output on a real, large (>=1MB) output ---------

    #[tokio::test]
    async fn image_ref_from_output_extracts_ref_from_large_serialized_output() {
        // 2 MB raw -> well over 1 MB of output once base64-encoded, plus
        // the JSON envelope.
        let bytes = unique_bytes("large-output", 2 * 1024 * 1024);
        let path = write_temp_image(
            &bytes,
            "webp",
            false,
            &format!("large-{}", uuid::Uuid::new_v4()),
        );

        let out = ViewImageTool::new(TEST_CEILING)
            .call(ViewImageArgs {
                path: path.to_string_lossy().into_owned(),
                auto_resize: true,
            })
            .await
            .expect("should load");
        let expected_ref = out.image_ref().expect("expected image_ref to be Some");

        let json = serde_json::to_string(&out).expect("serialize output");
        assert!(
            json.len() >= 1_000_000,
            "test setup sanity check: serialized output should be at least 1 MB, was {} bytes",
            json.len()
        );

        let extracted = super::image_ref_from_output(&json).expect(
            "image_ref_from_output should extract the ref from a real, large serialized output",
        );
        assert_eq!(extracted, expected_ref);

        cleanup_spill(&expected_ref.id);
        cleanup_source(&path);
    }

    // -- 7. image_ref_from_output: None for everything that isn't a
    //       view_image output carrying an image_ref -----------------------

    #[test]
    fn image_ref_from_output_returns_none_for_bash_style_output() {
        // `bash`'s Tool::Output is a plain String; rig serializes that as a
        // bare JSON string scalar, not an object with an `image_ref` key.
        let bash_output = "total 4\ndrwxr-xr-x  2 user user 4096 Jan  1 00:00 .\n";
        let json = serde_json::to_string(bash_output).expect("serialize");
        assert!(super::image_ref_from_output(&json).is_none());
    }

    #[test]
    fn image_ref_from_output_returns_none_for_non_json_text() {
        assert!(super::image_ref_from_output("not json at all {{{").is_none());
        assert!(super::image_ref_from_output("").is_none());
        assert!(super::image_ref_from_output("   ").is_none());
    }

    #[test]
    fn image_ref_from_output_returns_none_for_unrelated_json_object() {
        let json = r#"{"foo":"bar","baz":42}"#;
        assert!(super::image_ref_from_output(json).is_none());
    }

    #[test]
    fn image_ref_from_output_returns_none_when_image_ref_field_absent() {
        // A well-formed view_image output from BEFORE image_ref existed, or
        // one produced on a spill failure with the field omitted.
        let json = r#"{"type":"image","data":"AAAA","mimeType":"image/png"}"#;
        assert!(super::image_ref_from_output(json).is_none());
    }

    // -- 8. image_ref is OMITTED (not null) when None ---------------------

    #[test]
    fn image_ref_omitted_from_json_when_none_not_serialized_as_null() {
        let out = ViewImageOutput::Plain(PlainImage {
            kind: "image",
            data: "AAAA".to_string(),
            mime_type: "image/png".to_string(),
            image_ref: None,
        });
        let json = serde_json::to_string(&out).expect("serialize");
        assert!(
            !json.contains("image_ref"),
            "image_ref must be omitted entirely when None, not serialized as \
             `\"image_ref\":null`; got: {json}"
        );
    }

    #[test]
    fn image_ref_present_in_json_with_id_and_display_name_when_some() {
        let out = ViewImageOutput::Plain(PlainImage {
            kind: "image",
            data: "AAAA".to_string(),
            mime_type: "image/png".to_string(),
            image_ref: Some(ImageRef {
                id: format!("{}.png", "ab".repeat(32)),
                display_name: "shot.png".to_string(),
            }),
        });
        let value: serde_json::Value = serde_json::to_value(&out).expect("to_value");
        assert_eq!(
            value["image_ref"]["display_name"].as_str(),
            Some("shot.png")
        );
        assert!(value["image_ref"]["id"].as_str().unwrap().ends_with(".png"));
    }

    // -- 9. definition() tells the model re-loading is the recovery path --

    #[tokio::test]
    async fn definition_description_mentions_reloading_for_current_turn() {
        let def = ViewImageTool::new(TEST_CEILING)
            .definition(String::new())
            .await;
        assert!(
            def.description.contains("current turn"),
            "description should tell the model the image is loaded for the current turn \
             and that it can call the tool again later to re-load it; got: {}",
            def.description
        );
    }

    // -- TEST PLAN #9: auto_resize defaults to true in BOTH serde and the
    //    schema. Two sources of truth, deliberately duplicated (serde
    //    cannot emit JSON Schema) — this is the anti-drift pin holding
    //    them together.

    #[tokio::test]
    async fn auto_resize_defaults_to_true_in_serde_and_in_the_schema() {
        let args: ViewImageArgs =
            serde_json::from_str(r#"{"path":"x"}"#).expect("path alone must parse");
        assert!(
            args.auto_resize,
            "auto_resize must default to true when the model omits it — \
             #[serde(default)] on a bool defaults to false, so the named \
             default_true fn is mandatory"
        );

        let def = ViewImageTool::new(TEST_CEILING)
            .definition(String::new())
            .await;
        assert_eq!(
            def.parameters["properties"]["auto_resize"]["default"],
            serde_json::json!(true),
            "schema must declare the same default the serde side uses, got: {}",
            def.parameters
        );
        let required = def.parameters["required"]
            .as_array()
            .expect("required must be an array");
        assert!(
            !required.iter().any(|v| v.as_str() == Some("auto_resize")),
            "auto_resize must be optional (defaultable), not required: {:?}",
            required
        );
    }

    // -- 10. a spill failure must not fail the tool call -------------------
    //
    // We cannot honestly force `image_cache::spill` to fail from outside
    // this module — the injectable `spill_in` seam is private to
    // `image_cache`, and there is no way from here to make the real,
    // process-wide cache dir unwritable without racing every other test in
    // this binary. So this pins the equivalent contract at the type level:
    // a `ViewImageOutput` shaped exactly as `call` would build it after a
    // spill failure (`image_ref: None`) must still be a well-formed, fully
    // usable tool output. The true I/O-failure path through `call` itself
    // is NOT directly covered by this suite — flagged in the report.

    #[test]
    fn output_with_none_image_ref_still_serializes_and_round_trips_and_extracts_none() {
        let out = ViewImageOutput::Plain(PlainImage {
            kind: "image",
            data: STANDARD.encode(b"still a real image payload"),
            mime_type: "image/png".to_string(),
            image_ref: None,
        });
        let json = serde_json::to_string(&out).expect("serialize");

        let content = ToolResultContent::from_tool_output(json.clone());
        assert_eq!(content.len(), 1);
        assert!(
            matches!(content.first(), ToolResultContent::Image(_)),
            "a spill-failure output (image_ref: None) must still parse as a valid image tool result"
        );
        assert!(
            super::image_ref_from_output(&json).is_none(),
            "image_ref_from_output must return None for an output with no image_ref, not error"
        );
    }

    // -- TEST PLAN #12: the Plain shape is byte-identical to the pre-change
    //    contract. Guards the two protected pins against accidental drift.

    #[test]
    fn unresized_output_is_byte_identical_to_the_pre_change_shape() {
        let out = ViewImageOutput::Plain(PlainImage {
            kind: "image",
            data: "AAAA".to_string(),
            mime_type: "image/png".to_string(),
            image_ref: None,
        });
        let json = serde_json::to_string(&out).expect("serialize");
        assert_eq!(
            json, r#"{"type":"image","data":"AAAA","mimeType":"image/png"}"#,
            "Plain must serialize to exactly the pre-change shape when image_ref is None"
        );

        let out_with_ref = ViewImageOutput::Plain(PlainImage {
            kind: "image",
            data: "AAAA".to_string(),
            mime_type: "image/png".to_string(),
            image_ref: Some(ImageRef {
                id: format!("{}.png", "ab".repeat(32)),
                display_name: "shot.png".to_string(),
            }),
        });
        let json_with_ref = serde_json::to_string(&out_with_ref).expect("serialize");
        let value: serde_json::Value = serde_json::from_str(&json_with_ref).expect("valid json");
        assert_eq!(value["type"], "image");
        assert_eq!(value["data"], "AAAA");
        assert_eq!(value["mimeType"], "image/png");
        assert!(
            value.get("response").is_none() && value.get("parts").is_none(),
            "Plain must never carry response/parts — that's rig's discriminator for Resized: {value}"
        );

        let content = ToolResultContent::from_tool_output(json);
        assert_eq!(content.len(), 1);
        assert!(matches!(content.first(), ToolResultContent::Image(_)));
    }

    // ────────────────────────────────────────────────────────────────────
    // T5: `spill_ref_from_output` — the production API that chat_messages_from_conversation
    // will call to derive/re-spill an image ref from persisted tool output.
    // This API does not exist yet, so these tests are compile-RED until it is
    // implemented. They reference `super::spill_ref_from_output` deliberately:
    // the developer makes them compile, then makes them pass.
    // ────────────────────────────────────────────────────────────────────

    static SPILL_REF_UNIQUE: AtomicU64 = AtomicU64::new(0);

    fn sha256_hex_for_test(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn spill_ref_unique_bytes(tag: &str) -> Vec<u8> {
        let n = SPILL_REF_UNIQUE.fetch_add(1, Ordering::SeqCst);
        format!("peakbot-spill-ref-{tag}-{}-{n}", uuid::Uuid::new_v4()).into_bytes()
    }

    fn cleanup_spill_ref(id: &str) {
        if let Some(p) = image_cache::path_for(id) {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn spill_ref_from_output_derives_the_content_address_from_the_payload() {
        // Given a view_image result with top-level data+mimeType (the Plain shape)
        // and arguments that include a path, spill_ref_from_output must:
        // 1. Decode the base64 payload
        // 2. Compute sha256 of the decoded bytes
        // 3. Spill the bytes to the cache
        // 4. Return an ImageRef with id = sha256-hex + extension, display_name = path basename
        let payload = spill_ref_unique_bytes("plain-shape");
        let expected_id = format!("{}.png", sha256_hex_for_test(&payload));
        let encoded = STANDARD.encode(&payload);

        let args_json = r#"{"path":"test-image.png","auto_resize":true}"#;
        let result_json = format!(
            r#"{{"type":"image","data":"{}","mimeType":"image/png"}}"#,
            encoded
        );

        let ref_ = super::spill_ref_from_output(args_json, &result_json)
            .expect("must derive an ImageRef from a Plain-shaped view_image output");

        assert_eq!(
            ref_.id, expected_id,
            "id must be sha256(payload) + extension"
        );
        assert_eq!(
            ref_.display_name, "test-image.png",
            "display_name must be the basename from arguments.path"
        );

        // Verify the bytes were actually spilled and are retrievable.
        let path = image_cache::path_for(&ref_.id).expect("path_for must resolve the derived id");
        let on_disk = std::fs::read(&path).expect("read spilled file");
        assert_eq!(on_disk, payload);

        cleanup_spill_ref(&ref_.id);
    }

    #[test]
    fn spill_ref_from_output_reads_the_resized_shape() {
        // The Resized shape has parts[0].data and parts[0].mimeType instead of
        // top-level data/mimeType. spill_ref_from_output must handle this shape.
        let payload = spill_ref_unique_bytes("resized-shape");
        let expected_id = format!("{}.png", sha256_hex_for_test(&payload));
        let encoded = STANDARD.encode(&payload);

        let args_json = r#"{"path":"resized.png"}"#;
        let result_json = format!(
            r#"{{"response":"Auto-resized...","parts":[{{"type":"image","data":"{}","mimeType":"image/png"}}]}}"#,
            encoded
        );

        let ref_ = super::spill_ref_from_output(args_json, &result_json)
            .expect("must derive an ImageRef from a Resized-shaped view_image output");

        assert_eq!(ref_.id, expected_id);
        assert_eq!(ref_.display_name, "resized.png");

        cleanup_spill_ref(&ref_.id);
    }

    #[test]
    fn spill_ref_from_output_returns_none_for_an_elided_notice() {
        // An elided view_image result (payload dropped) carries only a notice,
        // no base64 data. spill_ref_from_output must return None, not try to
        // derive a ref from nothing.
        let args_json = r#"{"path":"original.png"}"#;
        let result_json = r#"[image not retained in the transcript: original.png — 1234 KB of base64 dropped after the turn. Call view_image again to load it.]"#;

        let result = super::spill_ref_from_output(args_json, result_json);
        assert!(
            result.is_none(),
            "an elided notice has no payload to derive from; must return None"
        );
    }

    #[test]
    fn spill_ref_from_output_returns_none_for_non_json_result() {
        let args_json = r#"{"path":"x.png"}"#;
        let result_json = "not json at all {{{";
        assert!(super::spill_ref_from_output(args_json, result_json).is_none());
    }

    #[test]
    fn spill_ref_from_output_returns_none_for_corrupt_base64() {
        // A well-formed view_image envelope whose `data` is not valid base64
        // must yield None, not a bogus ref or a panic.
        let args_json = r#"{"path":"x.png"}"#;
        let result_json = r#"{"type":"image","data":"!!!not-base64!!!","mimeType":"image/png"}"#;
        assert!(
            super::spill_ref_from_output(args_json, result_json).is_none(),
            "corrupt base64 payload must return None"
        );
    }

    #[test]
    fn spill_ref_from_output_returns_none_for_unsupported_mime_type() {
        // SVG/TIFF/etc. have no content-address extension in the cache's closed
        // set, so a ref could never satisfy path_for. The derivation must return
        // None rather than minting an unresolvable id.
        let payload = spill_ref_unique_bytes("unsupported-mime");
        let encoded = STANDARD.encode(&payload);
        let args_json = r#"{"path":"x.tiff"}"#;
        let result_json = format!(
            r#"{{"type":"image","data":"{}","mimeType":"image/tiff"}}"#,
            encoded
        );
        assert!(
            super::spill_ref_from_output(args_json, &result_json).is_none(),
            "an unsupported mime type must return None"
        );
    }

    #[test]
    fn spill_ref_from_output_returns_none_for_unrelated_tool_result() {
        // A bash tool result should not be parsed as a view_image output.
        let args_json = r#"{"command":"ls"}"#;
        let result_json = r#"Exit code: 0
STDOUT:
file.txt"#;
        assert!(super::spill_ref_from_output(args_json, result_json).is_none());
    }

    #[test]
    fn spill_ref_from_output_falls_back_to_image_for_path_without_basename() {
        // If arguments.path has no file name component, display_name falls back
        // to "image". (`Path::file_name()` returns None only for paths ending
        // in a root/parent/current-dir component; a trailing normal component
        // like `/some/dir` DOES have a basename "dir", so use `/some/dir/..`
        // here — the basename-less input this test is actually about.)
        let payload = spill_ref_unique_bytes("no-basename");
        let encoded = STANDARD.encode(&payload);

        let args_json = r#"{"path":"/some/dir/.."}"#;
        let result_json = format!(
            r#"{{"type":"image","data":"{}","mimeType":"image/png"}}"#,
            encoded
        );

        let ref_ =
            super::spill_ref_from_output(args_json, &result_json).expect("must derive an ImageRef");
        assert_eq!(
            ref_.display_name, "image",
            "path without basename must yield display_name 'image'"
        );

        cleanup_spill_ref(&ref_.id);
    }
    // -- TEST PLAN #13: the spilled artifact addresses the bytes actually
    //    sent to the model — the id is a content address (§A5).

    #[tokio::test]
    async fn resized_image_ref_addresses_the_bytes_that_were_sent() {
        use sha2::{Digest, Sha256};

        // Bytes representing what fit_under_ceiling would hand back after a
        // successful downscale: smaller than a "source" payload we compare
        // against below.
        let resized_bytes = unique_bytes("resized-ref-addressing", 512);
        let source_bytes_larger = {
            let mut v = unique_bytes("resized-ref-source", 4096);
            v.extend(std::iter::repeat_n(0xAA, 4096));
            v
        };
        assert!(
            resized_bytes.len() < source_bytes_larger.len(),
            "test setup: resized must be strictly smaller than source"
        );

        let display_name = format!("resized-ref-{}.png", uuid::Uuid::new_v4());
        let image_ref = image_cache::spill(
            &resized_bytes,
            rig_core::completion::message::ImageMediaType::PNG,
            &display_name,
        )
        .expect("spill must succeed for a supported media type");

        let mut hasher = Sha256::new();
        hasher.update(&resized_bytes);
        let expected_id = format!(
            "{}.png",
            hasher
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        );
        assert_eq!(
            image_ref.id, expected_id,
            "image_ref.id must be sha256(resized bytes) + extension"
        );

        let out = ViewImageOutput::Resized(ResizedImage {
            response: "notice".to_string(),
            parts: [PlainImage {
                kind: "image",
                data: STANDARD.encode(&resized_bytes),
                mime_type: "image/png".to_string(),
                image_ref: None,
            }],
            image_ref: Some(image_ref.clone()),
        });

        let decoded_data = STANDARD.decode(out.data()).expect("data decodes");
        assert_eq!(
            decoded_data, resized_bytes,
            "the base64 data field must be the same bytes that were spilled"
        );

        let spilled_path =
            image_cache::path_for(&image_ref.id).expect("path_for must resolve the id");
        let on_disk = std::fs::read(&spilled_path).expect("read spilled file");
        assert_eq!(
            on_disk, decoded_data,
            "the file on disk at path_for(id) must equal the bytes sent to the model"
        );
        assert!(
            on_disk.len() < source_bytes_larger.len(),
            "the spilled artifact must be the (smaller) resized bytes, not the (larger) source"
        );

        cleanup_spill(&image_ref.id);
    }

    // -- TEST PLAN #14: image_ref_from_output stays O(1) on the Resized
    //    shape too — the whole reason parts is typed IgnoredAny.

    #[test]
    fn image_ref_from_output_is_allocation_free_on_the_resized_shape() {
        // >= 4 MB of base64 payload inside `parts`, entirely synthetic — no
        // fit_under_ceiling call needed, we only need a big JSON string.
        let big_data = STANDARD.encode(vec![0u8; 4 * 1024 * 1024]);
        let expected_ref = ImageRef {
            id: format!("{}.png", "cd".repeat(32)),
            display_name: "big-resized.png".to_string(),
        };
        let out = ViewImageOutput::Resized(ResizedImage {
            response: "Auto-resized notice".to_string(),
            parts: [PlainImage {
                kind: "image",
                data: big_data,
                mime_type: "image/png".to_string(),
                image_ref: None,
            }],
            image_ref: Some(expected_ref.clone()),
        });
        let json = serde_json::to_string(&out).expect("serialize");
        assert!(
            json.len() >= 4 * 1024 * 1024,
            "fixture sanity check: serialized output should be at least 4 MB, was {} bytes",
            json.len()
        );

        // `parts` is typed IgnoredAny on the deserialize side (PartialViewImageOutput),
        // so this call must not materialise the multi-MB payload it skips over.
        let extracted = super::image_ref_from_output(&json)
            .expect("image_ref_from_output must extract the ref from the Resized shape");
        assert_eq!(extracted, expected_ref);
    }

    // -- TEST PLAN #15: the hybrid shape's Anthropic wire form is
    //    text-then-image, mirroring anthropic_image_tool_result_wire_shape_has_nested_source.

    #[test]
    fn anthropic_resized_tool_result_wire_shape_is_text_then_image() {
        use rig_core::completion::message::{
            Message as GenericMessage, ToolResult, ToolResultContent as RigToolResultContent,
            UserContent,
        };
        use rig_core::one_or_many::OneOrMany;
        use rig_core::providers::anthropic::completion::Message as AnthropicMessage;

        let generic = GenericMessage::User {
            content: OneOrMany::one(UserContent::ToolResult(ToolResult {
                id: "call_1".into(),
                call_id: None,
                content: OneOrMany::many(vec![
                    RigToolResultContent::text("Auto-resized to fit the ceiling"),
                    RigToolResultContent::image_base64(
                        "AAAA",
                        Some(rig_core::completion::message::ImageMediaType::PNG),
                        None,
                    ),
                ])
                .expect("two-element content"),
            })),
        };

        let wire = AnthropicMessage::try_from(generic).expect("convert to anthropic message");
        let value = serde_json::to_value(&wire).expect("serialize anthropic message");

        assert_eq!(
            value["content"][0]["content"][0]["type"], "text",
            "the first tool-result content block must be text: {value}"
        );
        assert_eq!(
            value["content"][0]["content"][1]["source"]["type"], "base64",
            "the second tool-result content block must be a base64 image source: {value}"
        );
    }

    // ==================================================================
    // End-to-end proof (§A6 wiring): every test above either constructs
    // `ViewImageOutput` directly or drives `call()` on a tiny under-ceiling
    // fixture — none of them exercises `fit_under_ceiling` through the real
    // tool. These two do: a real, decodable, oversized PNG through
    // `ViewImageTool::call`, both with and without `auto_resize`.
    // ==================================================================

    /// A real, decodable PNG whose base64 payload exceeds `ceiling`: a flat
    /// `width`x`height` image (cheap to encode) with private ancillary
    /// chunks spliced in before IEND. PNG decoders skip unknown
    /// non-critical chunks, so the file still decodes, but only re-encoding
    /// (which drops unknown chunks) can shrink it back down.
    fn oversized_png(width: u32, height: u32, ceiling: usize) -> Vec<u8> {
        use image::{ImageFormat, Rgb, RgbImage};

        let img = RgbImage::from_pixel(width, height, Rgb([12, 34, 56]));
        let mut base = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut base), ImageFormat::Png)
            .expect("encode base png");

        let iend = base.len() - 12; // trailing IEND: 4 len + 4 type + 4 crc
        let mut out = base[..iend].to_vec();
        let mib_needed = ceiling / (1024 * 1024) + 2;
        for i in 0..mib_needed {
            let data = vec![0x5Au8 ^ (i as u8); 1_048_576];
            out.extend(png_chunk(b"Pkbj", &data));
        }
        out.extend_from_slice(&base[iend..]);
        out
    }

    fn png_chunk(typ: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut chunk = Vec::with_capacity(12 + data.len());
        chunk.extend((data.len() as u32).to_be_bytes());
        chunk.extend(typ);
        chunk.extend(data);
        let mut crc_input = Vec::with_capacity(4 + data.len());
        crc_input.extend_from_slice(typ);
        crc_input.extend_from_slice(data);
        chunk.extend(crc32(&crc_input).to_be_bytes());
        chunk
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in data {
            crc ^= byte as u32;
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xEDB8_8320 & (0xFFFF_FFFF ^ (crc & 1)));
            }
        }
        !crc
    }

    #[tokio::test]
    async fn oversized_image_auto_resize_true_reaches_model_as_text_plus_image_end_to_end() {
        let ceiling = 1024 * 1024; // 1 MiB — small enough to keep the fixture fast
        let bytes = oversized_png(2000, 1200, ceiling);
        assert!(
            base64::encoded_len(bytes.len(), true).expect("len fits usize") > ceiling,
            "fixture must start over the ceiling"
        );
        // What `fit_under_ceiling` will compute for these exact bytes — used
        // to assert on the *real* dimensions rather than guessing them.
        let expected_report = fit_under_ceiling(
            bytes.clone(),
            rig_core::completion::message::ImageMediaType::PNG,
            ceiling,
        )
        .expect("fixture must fit")
        .resize
        .expect("fixture must require a resize");
        let path = write_png(&bytes);

        let out = ViewImageTool::new(ceiling)
            .call(ViewImageArgs {
                path: path.to_string_lossy().into_owned(),
                auto_resize: true,
            })
            .await
            .expect("an oversized image with auto_resize:true must still succeed");

        let json = serde_json::to_string(&out).expect("serialize");
        let content = ToolResultContent::from_tool_output(json);
        assert_eq!(
            content.len(),
            2,
            "a resized output must reach the model as exactly [Text, Image]"
        );

        let ToolResultContent::Text(text) = content.first() else {
            panic!(
                "content[0] must be a Text block, got: {:?}",
                content.first()
            );
        };
        let from_dims = format!("{}x{}", expected_report.from.0, expected_report.from.1);
        let to_dims = format!("{}x{}", expected_report.to.0, expected_report.to.1);
        assert!(
            text.text.contains(&from_dims),
            "notice must carry the original dimensions ({from_dims}): {}",
            text.text
        );
        assert!(
            text.text.contains(&to_dims),
            "notice must carry the new dimensions ({to_dims}): {}",
            text.text
        );
        assert!(
            text.text.contains("1.00 MB base64"),
            "notice must carry the ceiling: {}",
            text.text
        );
        assert!(
            text.text.contains("auto_resize"),
            "notice must mention the auto_resize off-switch: {}",
            text.text
        );

        let rest = content.rest();
        let second = rest.first().expect("a second content block");
        assert!(
            matches!(second, ToolResultContent::Image(_)),
            "content[1] must be an Image block, got: {second:?}"
        );

        if let Some(r) = out.image_ref() {
            cleanup_spill(&r.id);
        }
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn oversized_image_auto_resize_false_errors_too_large_end_to_end() {
        let ceiling = 1024 * 1024;
        let bytes = oversized_png(2000, 1200, ceiling);
        let path = write_png(&bytes);

        let err = ViewImageTool::new(ceiling)
            .call(ViewImageArgs {
                path: path.to_string_lossy().into_owned(),
                auto_resize: false,
            })
            .await
            .expect_err("an oversized image with auto_resize:false must be refused");

        assert!(matches!(err, ViewImageError::TooLarge { .. }), "got: {err}");
        let msg = err.to_string();
        assert!(
            msg.contains("auto_resize"),
            "error must mention the off-switch: {msg}"
        );
        assert!(
            msg.contains(&ceiling.to_string()),
            "error must contain the ceiling byte count: {msg}"
        );

        let _ = std::fs::remove_file(&path);
    }
}
