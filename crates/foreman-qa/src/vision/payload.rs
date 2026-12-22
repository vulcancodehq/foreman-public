use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use foreman_github::{ExposeSecret as _, SecretString};
use serde::Serialize;

use crate::diff::{
    DiffReport, MAX_DIFFERENCE_REGIONS, RgbaImage, crop_region_png, encode_png_rgba, sha256_hex,
};
use crate::error::{QaError, QaResult};

/// Maximum total byte size of a vision assessment payload (`input.json` + all images): 32 MiB.
pub const MAX_VISION_PAYLOAD_BYTES: usize = 32 * 1024 * 1024;

/// Maximum total file count in a vision assessment payload (`input.json` + all images).
pub const MAX_VISION_PAYLOAD_FILES: usize = 128;

/// One named image file attached to a multi-image [`VisionPayload`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisionPayloadImage {
    pub name: String,
    pub bytes: Vec<u8>,
    pub sha256: String,
}

/// Bounded multi-image assessment payload sent to a vision model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisionPayload {
    pub input_json: Vec<u8>,
    pub images: Vec<VisionPayloadImage>,
    pub total_bytes: usize,
    pub redacted_content_digests: BTreeMap<String, String>,
}

/// Scenario metadata supplied to [`build_vision_payload`].
///
/// Debug output shows private content keys. The assessment payload carries SHA-256 digests.
#[derive(Clone)]
pub struct VisionScenarioInput {
    pub scenario_id: String,
    pub review_id: String,
    pub viewport_key: String,
    pub acceptance_details: Vec<String>,
    pub accepted_differences: Vec<String>,
    /// Sensitive/private text snippets hashed into SHA-256 digests before serialization.
    pub private_contents: BTreeMap<String, SecretString>,
}

impl fmt::Debug for VisionScenarioInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_keys: Vec<&str> = self.private_contents.keys().map(String::as_str).collect();
        f.debug_struct("VisionScenarioInput")
            .field("scenario_id", &self.scenario_id)
            .field("review_id", &self.review_id)
            .field("viewport_key", &self.viewport_key)
            .field("acceptance_details", &self.acceptance_details)
            .field("accepted_differences", &self.accepted_differences)
            .field("private_content_keys", &redacted_keys)
            .finish()
    }
}

/// Optional base-commit evidence attachment for pre-existing discrepancy checks.
#[derive(Debug, Clone)]
pub struct BaseEvidenceAttachment {
    pub label: String,
    pub png_bytes: Vec<u8>,
}

#[derive(Serialize)]
struct SerializedVisionInput<'a> {
    version: u32,
    scenario_id: &'a str,
    review_id: &'a str,
    viewport_key: &'a str,
    acceptance_details: &'a [String],
    accepted_differences: &'a [String],
    redacted_content_digests: &'a BTreeMap<String, String>,
    diff_summary: &'a DiffReport,
    attachments: Vec<SerializedAttachment<'a>>,
}

#[derive(Serialize)]
struct SerializedAttachment<'a> {
    name: &'a str,
    sha256: &'a str,
    bytes: usize,
}

/// Builds a bounded multi-image [`VisionPayload`] (`input.json` + `reference.png` + `actual.png` +
/// `region-N-{reference,actual}.png` crops + optional `base-evidence-*`), redacting private content
/// into SHA-256 digests and enforcing `32 MiB` total / `128` file caps and unique filenames.
pub fn build_vision_payload(
    scenario: &VisionScenarioInput,
    reference: &RgbaImage,
    actual: &RgbaImage,
    diff: &DiffReport,
    base_evidence: &[BaseEvidenceAttachment],
) -> QaResult<VisionPayload> {
    build_vision_payload_with_base(
        scenario,
        reference,
        actual,
        diff,
        base_evidence.iter().cloned(),
    )
}

pub(crate) fn build_vision_payload_with_base(
    scenario: &VisionScenarioInput,
    reference: &RgbaImage,
    actual: &RgbaImage,
    diff: &DiffReport,
    base_evidence: impl IntoIterator<Item = BaseEvidenceAttachment>,
) -> QaResult<VisionPayload> {
    let (images, total_image_bytes) = vision_images(reference, actual, diff, base_evidence)?;
    let mut redacted_content_digests = BTreeMap::new();
    for (key, secret_text) in &scenario.private_contents {
        redacted_content_digests.insert(
            key.clone(),
            format!(
                "sha256:{}",
                sha256_hex(secret_text.expose_secret().as_bytes())
            ),
        );
    }

    let attachments = images
        .iter()
        .map(|img| SerializedAttachment {
            name: &img.name,
            sha256: &img.sha256,
            bytes: img.bytes.len(),
        })
        .collect();

    let input_doc = SerializedVisionInput {
        version: 1,
        scenario_id: &scenario.scenario_id,
        review_id: &scenario.review_id,
        viewport_key: &scenario.viewport_key,
        acceptance_details: &scenario.acceptance_details,
        accepted_differences: &scenario.accepted_differences,
        redacted_content_digests: &redacted_content_digests,
        diff_summary: diff,
        attachments,
    };
    let input_json = serde_json::to_vec(&input_doc)?;
    let total_bytes = total_image_bytes.saturating_add(input_json.len());
    if total_bytes > MAX_VISION_PAYLOAD_BYTES {
        return Err(QaError::PayloadCapExceeded(format!(
            "vision payload total size ({total_bytes} bytes) exceeds cap of {MAX_VISION_PAYLOAD_BYTES} bytes"
        )));
    }

    Ok(VisionPayload {
        input_json,
        images,
        total_bytes,
        redacted_content_digests,
    })
}

fn vision_images(
    reference: &RgbaImage,
    actual: &RgbaImage,
    diff: &DiffReport,
    base_evidence: impl IntoIterator<Item = BaseEvidenceAttachment>,
) -> QaResult<(Vec<VisionPayloadImage>, usize)> {
    let image_limit = MAX_VISION_PAYLOAD_FILES - 1;
    let mut images = Vec::new();
    let mut seen_names = BTreeSet::new();
    let mut total_image_bytes = 0usize;

    let mut push_image = |name: String, bytes: Vec<u8>| -> QaResult<()> {
        if !seen_names.insert(name.clone()) {
            return Err(QaError::InvalidInput {
                field: "attachments",
                detail: format!("duplicate vision payload attachment filename '{name}'"),
            });
        }
        if images.len() >= image_limit {
            return Err(QaError::PayloadCapExceeded(format!(
                "vision payload file count exceeds cap of {MAX_VISION_PAYLOAD_FILES}"
            )));
        }
        total_image_bytes = total_image_bytes.saturating_add(bytes.len());
        if total_image_bytes > MAX_VISION_PAYLOAD_BYTES {
            return Err(QaError::PayloadCapExceeded(format!(
                "vision payload images ({total_image_bytes} bytes) exceed cap of {MAX_VISION_PAYLOAD_BYTES} bytes"
            )));
        }
        let sha256 = sha256_hex(&bytes);
        images.push(VisionPayloadImage {
            name,
            bytes,
            sha256,
        });
        Ok(())
    };

    push_image("reference.png".to_owned(), encode_png_rgba(reference)?)?;
    push_image("actual.png".to_owned(), encode_png_rgba(actual)?)?;

    for (idx, region) in diff.regions.iter().take(MAX_DIFFERENCE_REGIONS).enumerate() {
        let n = idx + 1;
        let ref_crop = crop_region_png(reference, *region)?;
        let act_crop = crop_region_png(actual, *region)?;
        push_image(format!("region-{n}-reference.png"), ref_crop)?;
        push_image(format!("region-{n}-actual.png"), act_crop)?;
    }

    for (idx, item) in base_evidence.into_iter().enumerate() {
        let n = idx + 1;
        let safe_label: String = item
            .label
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let trimmed = safe_label.trim_matches('-');
        let name = if trimmed.is_empty() {
            format!("base-evidence-{n}.png")
        } else {
            format!("base-evidence-{n}-{trimmed}.png")
        };
        push_image(name, item.png_bytes)?;
    }

    Ok((images, total_image_bytes))
}
