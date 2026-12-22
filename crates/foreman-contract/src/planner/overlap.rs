//! Path and `path#symbol` overlap detection (contract §6.2).

use crate::config::ForemanConfig;

pub(super) fn conflicts(left: &str, right: &str, config: &ForemanConfig) -> bool {
    overlaps(left, right) && !(config.is_soft_doc_touch(left) && config.is_soft_doc_touch(right))
}

/// Returns true when two `path` or `path#symbol` entries conflict:
/// same path, and either entry omits `#symbol` or both name the same symbol.
pub fn overlaps(left: &str, right: &str) -> bool {
    let (left_path, left_sym) = match left.split_once('#') {
        Some((p, s)) => (p, Some(s)),
        None => (left, None),
    };
    let (right_path, right_sym) = match right.split_once('#') {
        Some((p, s)) => (p, Some(s)),
        None => (right, None),
    };
    left_path == right_path
        && match (left_sym, right_sym) {
            (None, _) | (_, None) => true,
            (Some(""), _) | (_, Some("")) => true,
            (Some(a), Some(b)) => a == b,
        }
}
