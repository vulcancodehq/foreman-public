use crate::error::{ForemandError, ForemandResult};
use crate::tracker_body::{line_starts, newline_of, splice};
use foreman_contract::body::{
    FenceIndent, FenceLine, FenceScanner, ForemanLane, compute_spec_hash, heading_matches,
    headings, normalize_lines, section, valid_foreman_block,
};
use foreman_contract::schema::{is_valid_calendar_date, validate_foreman_block};
use foreman_protocol::refine_measure::unwrap_lane_paths;
use serde_json::{Value, json};

use std::ops::Range;

use foreman_contract::body::yaml_fence;
use foreman_contract::config::yaml_to_json;
use serde_yaml_ng::{Mapping, Value as Yaml};

pub(crate) fn render_yaml_scalar_quoted(s: &str) -> String {
    Value::String(s.to_owned()).to_string()
}

pub(super) fn is_lane_base(base: &str) -> bool {
    (7..=40).contains(&base.len())
        && base.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && base.bytes().any(|b| b != b'0')
}

/// Spells a lane entry as the planner compares it: no `.` or empty segments, the anchor kept.
pub(super) fn canonical_entry(entry: &str) -> String {
    let (path, anchor) = entry.split_at(entry.find('#').unwrap_or(entry.len()));
    let path = path.trim();
    let segments: Vec<_> = path
        .split('/')
        .filter(|segment| !matches!(*segment, "" | "."))
        .collect();
    if path.starts_with('/') || segments.is_empty() {
        return entry.to_owned();
    }
    let directory = path.ends_with('/') || path.ends_with("/.");
    let slash = if directory { "/" } else { "" };
    format!("{}{slash}{anchor}", segments.join("/"))
}

struct YamlFence {
    whole: Range<usize>,
    content: Range<usize>,
}

fn yaml_fences(section: &str) -> Vec<YamlFence> {
    let mut scanner = FenceScanner::new(FenceIndent::Any);
    let mut opening = None;
    let mut fences = Vec::new();
    let starts = line_starts(section);
    for (&start, end) in starts
        .iter()
        .zip(starts.iter().copied().skip(1).chain([section.len()]))
    {
        let lines = start..end;
        let line = section[lines.clone()].trim_end_matches(['\r', '\n']);
        match scanner.scan(line) {
            FenceLine::Open => opening = Some(lines),
            FenceLine::Close => {
                if let Some(open) = opening.take() {
                    let opening_line = section[open.clone()].trim_end_matches(['\r', '\n']);
                    if yaml_fence(&format!("{opening_line}\n{line}")).is_some() {
                        fences.push(YamlFence {
                            whole: open.start..lines.start + line.len(),
                            content: open.end..lines.start,
                        });
                    }
                }
            }
            FenceLine::Outside | FenceLine::Inside => {}
        }
    }
    fences
}

pub(super) fn parse_draft_lane(section: &str) -> Result<ForemanLane, String> {
    let fences = yaml_fences(section);
    let [fence] = fences.as_slice() else {
        return Err("Foreman needs one yaml fence".to_owned());
    };
    let raw = serde_yaml_ng::from_str::<Yaml>(&unwrap_lane_paths(&section[fence.content.clone()]))
        .map_err(|e| format!("invalid YAML: {e}"))?;
    let mut root = yaml_to_json(raw).map_err(|e| format!("invalid YAML: {e}"))?;
    let lane = root
        .as_object_mut()
        .filter(|root| root.len() == 1)
        .and_then(|root| root.get_mut("lane"))
        .and_then(Value::as_object_mut)
        .ok_or("draft Foreman must contain only lane")?;
    if lane.contains_key("not_before") || lane.contains_key("deadline") {
        return Err("draft lane must not declare not_before or deadline".to_owned());
    }
    if !lane
        .get("base")
        .and_then(Value::as_str)
        .is_some_and(is_lane_base)
    {
        return Err("draft lane needs a quoted base SHA".to_owned());
    }
    lane.insert("refreshed_at".to_owned(), json!("1970-01-01T00:00:00Z"));
    validate_foreman_block(&root).map_err(|e| format!("invalid lane: {e}"))?;
    let mut lane: ForemanLane =
        serde_json::from_value(root["lane"].take()).map_err(|e| format!("invalid lane: {e}"))?;
    for entry in lane
        .touches
        .iter_mut()
        .chain(lane.reads.iter_mut().flatten())
    {
        *entry = canonical_entry(entry);
    }
    Ok(lane)
}

fn saved_fields(fence: Option<&str>) -> ForemandResult<Mapping> {
    let Some(fence) = fence else {
        return Ok(Mapping::new());
    };
    let Ok(Yaml::Mapping(mut old)) = serde_yaml_ng::from_str(fence) else {
        return salvage_date_gates(fence);
    };
    old.retain(|key, _| matches!(key.as_str(), Some("not_before" | "deadline" | "design")));
    Ok(old)
}

fn salvage_date_gates(fence: &str) -> ForemandResult<Mapping> {
    let mut root = Mapping::new();
    for line in normalize_lines(fence) {
        let Some((key @ ("not_before" | "deadline"), _)) = line.split_once(':') else {
            continue;
        };
        let date = serde_yaml_ng::from_str::<Mapping>(&line)
            .ok()
            .and_then(|map| map.get(key).and_then(Yaml::as_str).map(str::to_owned))
            .filter(|date| is_valid_calendar_date(date))
            .ok_or_else(|| ForemandError::Plan(format!(
                "existing Foreman block declares invalid {key} date gate; repair it before applying"
            )))?;
        root.insert(Yaml::from(key), Yaml::from(date));
    }
    Ok(root)
}

fn omit_null_fields(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|_, value| !value.is_null());
            map.values_mut().for_each(omit_null_fields);
        }
        Value::Array(values) => values.iter_mut().for_each(omit_null_fields),
        _ => {}
    }
}

pub(super) fn write_foreman_block(
    existing: &str,
    mut lane: ForemanLane,
    base: &str,
    refreshed_at: &str,
) -> ForemandResult<String> {
    lane.base = base.to_owned();
    lane.refreshed_at = refreshed_at.to_owned();
    let former_section = section(existing, "Foreman");
    let fenced = former_section.as_ref().and_then(|section| {
        let fence = yaml_fences(&section.content).into_iter().next()?;
        Some((&section.content, fence))
    });
    let existing_yaml = fenced
        .as_ref()
        .map(|(section, fence)| &section[fence.content.clone()]);
    let mut root = saved_fields(existing_yaml)?;
    let mut value = serde_json::to_value(&lane)
        .map_err(|err| ForemandError::Plan(format!("failed to encode lane JSON: {err}")))?;
    omit_null_fields(&mut value);
    let lane_yaml = serde_json::from_value(value)
        .map_err(|err| ForemandError::Plan(format!("failed to encode lane YAML: {err}")))?;
    root.insert(Yaml::from("lane"), lane_yaml);
    let yaml = serde_yaml_ng::to_string(&root)
        .map_err(|err| ForemandError::Plan(format!("failed to serialize Foreman YAML: {err}")))?;
    let quoted = quote_lane_base(&yaml, base);
    validate_yaml(&quoted)?;
    if let Some((section, fence)) = fenced {
        return Ok(format_fence(section, &fence, &quoted));
    }
    Ok(format!(
        "\x60\x60\x60yaml\n{}\n\x60\x60\x60",
        quoted.trim_end()
    ))
}

fn format_fence(section: &str, fence: &YamlFence, yaml: &str) -> String {
    format!(
        "{}{}{}",
        &section[fence.whole.start..fence.content.start],
        yaml,
        &section[fence.content.end..fence.whole.end],
    )
}

fn validate_yaml(yaml: &str) -> ForemandResult<()> {
    let parsed = serde_yaml_ng::from_str(yaml)
        .map_err(|err| ForemandError::Plan(format!("invalid generated Foreman YAML: {err}")))?;
    let json = yaml_to_json(parsed).map_err(ForemandError::Plan)?;
    validate_foreman_block(&json).map_err(ForemandError::Plan)
}

fn quote_lane_base(yaml: &str, base: &str) -> String {
    yaml.lines()
        .map(|line| {
            if line.starts_with("  base: ") {
                format!("  base: {}", render_yaml_scalar_quoted(base))
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

pub(crate) fn section_bytes(body: &str, name: &str) -> Option<Range<usize>> {
    let headings = headings(body);
    let mut sections = headings.iter().filter(|h| h.level <= 2);
    let heading = sections.find(|h| h.level == 2 && heading_matches(&h.text, name))?;
    let starts = line_starts(body);
    let start = starts.get(heading.line + 1).copied().unwrap_or(body.len());
    let end = sections.next().map_or(body.len(), |h| starts[h.line]);
    Some(start..end)
}

pub(super) fn refreshed_foreman_section(
    section: &str,
    base: &str,
    refreshed_at: &str,
) -> ForemandResult<String> {
    rewrite_foreman_lane(section, &[("base", base), ("refreshed_at", refreshed_at)])
}

pub(crate) fn update_current_spec_hash(before: &str, after: String) -> ForemandResult<String> {
    let Some(saved) = valid_foreman_block(before)
        .and_then(|block| block.lane?.spec_hash)
        .filter(|saved| *saved == compute_spec_hash(before))
    else {
        return Ok(after);
    };
    let hash = compute_spec_hash(&after);
    if hash == saved {
        return Ok(after);
    }
    let span = section_bytes(&after, "Foreman")
        .ok_or_else(|| ForemandError::Plan("existing Foreman section missing".to_owned()))?;
    let section = rewrite_foreman_lane(&after[span.clone()], &[("spec_hash", &hash)])?;
    Ok(splice(&after, span.start, span.end, &section))
}

fn rewrite_foreman_lane(section: &str, updates: &[(&str, &str)]) -> ForemandResult<String> {
    let fences = yaml_fences(section);
    let fence = fences.first().ok_or_else(|| {
        ForemandError::Plan("existing Foreman block has no matching YAML fence".to_owned())
    })?;
    let yaml = &section[fence.content.clone()];
    let updated = rewrite_lane_yaml(yaml, updates)?;
    Ok(splice(
        section,
        fence.content.start,
        fence.content.end,
        &updated,
    ))
}

fn rewrite_lane_yaml(yaml: &str, updates: &[(&str, &str)]) -> ForemandResult<String> {
    let mut expected = serde_yaml_ng::from_str::<Yaml>(yaml)
        .map_err(|err| ForemandError::Plan(format!("invalid existing Foreman YAML: {err}")))?;
    let lane = expected
        .get_mut("lane")
        .and_then(Yaml::as_mapping_mut)
        .ok_or_else(|| ForemandError::Plan("existing Foreman block has no lane".to_owned()))?;
    for &(key, value) in updates {
        lane.insert(Yaml::from(key), Yaml::from(value));
    }

    let replaced = replace_lane_lines(yaml, updates);
    let updated =
        if serde_yaml_ng::from_str::<Yaml>(&replaced).is_ok_and(|parsed| parsed == expected) {
            replaced
        } else {
            let serialized = serde_yaml_ng::to_string(&expected).map_err(|err| {
                ForemandError::Plan(format!("failed to serialize refreshed Foreman YAML: {err}"))
            })?;
            let quoted = match updates.iter().find(|(key, _)| *key == "base") {
                Some((_, base)) => quote_lane_base(&serialized, base),
                None => serialized,
            };
            quoted.replace('\n', newline_of(yaml))
        };
    validate_yaml(&updated)?;
    Ok(updated)
}

fn replace_lane_lines(yaml: &str, updates: &[(&str, &str)]) -> String {
    let mut in_lane = false;
    let starts = line_starts(yaml);
    let mut updated = String::new();
    for (&start, end) in starts
        .iter()
        .zip(starts.iter().copied().skip(1).chain([yaml.len()]))
    {
        let line = &yaml[start..end];
        let value = line.trim();
        if value.is_empty() || value.starts_with('#') {
            updated.push_str(line);
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if indent == 0 {
            in_lane = value.starts_with("lane:");
        }
        let replacement = match (in_lane, indent, value.split_once(':')) {
            (true, 1.., Some((field, _))) => updates.iter().find(|(key, _)| *key == field),
            _ => None,
        };
        if let Some(&(field, replacement)) = replacement {
            let replacement = match field {
                "base" | "spec_hash" => render_yaml_scalar_quoted(replacement),
                _ => replacement.to_owned(),
            };
            let eol = &line[line.trim_end_matches(['\r', '\n']).len()..];
            updated.push_str(&format!("{}{field}: {replacement}{eol}", &line[..indent]));
        } else {
            updated.push_str(line);
        }
    }
    updated
}

#[cfg(test)]
mod tests {
    use super::{canonical_entry, refreshed_foreman_section};
    use foreman_protocol::ERR_INVALID_PARAMS;

    #[test]
    fn lane_entries_have_one_spelling_per_path() {
        for (entry, expected) in [
            ("README.md", "README.md"),
            ("./README.md#usage", "README.md#usage"),
            ("././docs//./a.md", "docs/a.md"),
            (" src/a.rs ", "src/a.rs"),
            ("dir/", "dir/"),
            ("./dir//.", "dir/"),
            ("src/lib.rs#a/./b", "src/lib.rs#a/./b"),
            ("/etc/hosts", "/etc/hosts"),
            ("../a", "../a"),
            ("./", "./"),
        ] {
            assert_eq!(canonical_entry(entry), expected, "{entry}");
        }
    }

    #[test]
    fn malformed_foreman_yaml_reports_invalid_params() {
        let err =
            refreshed_foreman_section("~~~yaml\nlane: [\n~~~\n", "aaaa111", "2025-10-01T00:00:00Z")
                .unwrap_err();
        assert_eq!(err.to_rpc_error().code, ERR_INVALID_PARAMS);
    }
}
