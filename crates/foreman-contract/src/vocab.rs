//! Contract v2 vocabulary constants and label helpers (contract §2–§5).

/// Current supported Foreman contract version.
pub const CONTRACT_VERSION: u64 = 2;

/// Current supported snapshot format version.
pub const SNAPSHOT_FORMAT_VERSION: u64 = 1;

/// Current supported output format version.
pub const OUTPUT_FORMAT_VERSION: u64 = 1;

/// Native GitHub issue types required by the contract.
pub const ISSUE_TYPES: [&str; 4] = ["Task", "Bug", "Feature", "Epic"];

/// Priority label vocabulary.
pub const PRIORITIES: [&str; 4] = [
    "priority: p0",
    "priority: p1",
    "priority: p2",
    "priority: p3",
];

/// Spec state label vocabulary.
pub const SPEC_STATES: [&str; 2] = ["spec: draft", "spec: ready"];

/// Needs-gate label vocabulary.
pub const NEEDS: [&str; 3] = ["needs: decision", "needs: human", "needs: approval"];

/// Foreman control label vocabulary.
pub const FOREMAN_LABELS: [&str; 2] = ["foreman: hold", "foreman: paused"];

/// Reserved label families (`<family>: <value>`).
pub const RESERVED_FAMILIES: [&str; 5] = ["area", "priority", "needs", "spec", "foreman"];

/// Label names that encode state Foreman derives (contract §5).
pub const DERIVED_STATE_LABELS: [&str; 11] = [
    "blocked",
    "ready",
    "in progress",
    "in-progress",
    "wip",
    "in review",
    "in-review",
    "todo",
    "to do",
    "doing",
    "done",
];

/// Formats an area label from an area slug.
pub fn area_label(area: &str) -> String {
    format!("area: {area}")
}

/// Returns the full contract label vocabulary for the given area list.
pub fn vocabulary(areas: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(
        areas.len() + PRIORITIES.len() + NEEDS.len() + SPEC_STATES.len() + FOREMAN_LABELS.len(),
    );
    for area in areas {
        out.push(area_label(area));
    }
    for label in PRIORITIES
        .iter()
        .chain(NEEDS.iter())
        .chain(SPEC_STATES.iter())
        .chain(FOREMAN_LABELS.iter())
    {
        out.push((*label).to_owned());
    }
    out
}

/// Returns the lowercase reserved family name when `label` starts with `<family>:`
/// for one of [`RESERVED_FAMILIES`].
pub fn reserved_family(label: &str) -> Option<&'static str> {
    let colon = label.find(':')?;
    let prefix = &label[..colon];
    if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    RESERVED_FAMILIES
        .iter()
        .copied()
        .find(|family| prefix.eq_ignore_ascii_case(family))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_family_detection() {
        assert_eq!(reserved_family("area: app"), Some("area"));
        assert_eq!(reserved_family("PRIORITY: p0"), Some("priority"));
        assert_eq!(reserved_family("spec:ready"), Some("spec"));
        assert_eq!(reserved_family("other: foo"), None);
        assert_eq!(reserved_family("no-colon"), None);
        assert_eq!(reserved_family("area1: foo"), None);
    }
}
