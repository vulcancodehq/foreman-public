use globset::GlobBuilder;

use crate::config::{ConfigError, ForemanConfig, is_markdown_path, split_doc_touch};
use crate::glob::matches_glob;

const GLOB_METACHARACTERS: [char; 7] = ['*', '?', '[', ']', '{', '}', '\\'];

pub(crate) fn validate_soft_doc_touches(config: &ForemanConfig) -> Result<(), ConfigError> {
    for selector in &config.lanes.soft_doc_touches {
        let path = validated_path(selector)?;
        if let Some(hotspot) = config.hotspots.iter().find(|glob| may_overlap(path, glob)) {
            return Err(ConfigError(format!(
                "lanes.soft_doc_touches entry {selector:?} may overlap hotspot {hotspot:?}"
            )));
        }
        for resource in &config.serial_resources {
            if let Some(glob) = resource.paths.iter().find(|glob| may_overlap(path, glob)) {
                return Err(ConfigError(format!(
                    "lanes.soft_doc_touches entry {selector:?} may overlap serial resource {:?} path {glob:?}",
                    resource.name
                )));
            }
        }
    }
    Ok(())
}

fn validated_path(selector: &str) -> Result<&str, ConfigError> {
    let (path, anchor) = split_doc_touch(selector);
    if path != path.trim()
        || path.starts_with('/')
        || path.split('/').any(|segment| segment == "..")
        || !is_markdown_path(path)
    {
        return Err(ConfigError(format!(
            "lanes.soft_doc_touches entry {selector:?} needs a repository-relative Markdown path or glob with a filename stem, without parent traversal or surrounding whitespace"
        )));
    }
    if anchor.is_some_and(|section| {
        section.is_empty() || section.contains('#') || section.chars().any(char::is_whitespace)
    }) {
        return Err(ConfigError(format!(
            "lanes.soft_doc_touches entry {selector:?} needs a non-empty anchor without '#' or whitespace"
        )));
    }
    GlobBuilder::new(path)
        .literal_separator(true)
        .backslash_escape(true)
        .empty_alternates(true)
        .build()
        .map_err(|e| ConfigError(format!("lanes.soft_doc_touches: {e}")))?;
    Ok(path)
}

fn may_overlap(left: &str, right: &str) -> bool {
    if !left.contains(GLOB_METACHARACTERS) {
        return matches_glob(left, right);
    }
    if !right.contains(GLOB_METACHARACTERS) {
        return matches_glob(right, left);
    }
    let left_prefix = literal_directory_prefix(left);
    let right_prefix = literal_directory_prefix(right);
    let left_suffix = literal_filename_suffix(left);
    let right_suffix = literal_filename_suffix(right);
    (left_prefix.starts_with(right_prefix) || right_prefix.starts_with(left_prefix))
        && (left_suffix.ends_with(right_suffix) || right_suffix.ends_with(left_suffix))
}

fn literal_directory_prefix(glob: &str) -> &str {
    let literal = glob.split(GLOB_METACHARACTERS).next().unwrap_or_default();
    let prefix = literal.rfind('/').map_or("", |index| &literal[..=index]);
    if prefix.contains("//") || prefix.contains("/./") {
        return "";
    }
    prefix
}

fn literal_filename_suffix(glob: &str) -> &str {
    let suffix = glob
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit(GLOB_METACHARACTERS).next())
        .unwrap_or_default();
    if suffix == "." {
        return "";
    }
    suffix
}
