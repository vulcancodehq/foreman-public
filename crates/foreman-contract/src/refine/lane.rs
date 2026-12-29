use crate::body::{FenceIndent, FenceLine, FenceScanner, ForemanLane, yaml_fence};
use crate::config::yaml_to_json;
use crate::schema::validate_foreman_block;
use foreman_protocol::refine_measure::unwrap_lane_paths;
use serde_json::{Value, json};
use serde_yaml_ng::Value as Yaml;
use std::ops::Range;

pub fn line_starts(body: &str) -> Vec<usize> {
    let b = body.as_bytes();
    let mut starts = vec![0usize];
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\r' {
            i += if i + 1 < b.len() && b[i + 1] == b'\n' {
                2
            } else {
                1
            };
            starts.push(i);
        } else if b[i] == b'\n' {
            i += 1;
            starts.push(i);
        } else {
            i += 1;
        }
    }
    starts
}

pub fn is_lane_base(base: &str) -> bool {
    (7..=40).contains(&base.len())
        && base.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && base.bytes().any(|b| b != b'0')
}

/// Spells a lane entry as the planner compares it: no `.` or empty segments, the anchor kept.
pub fn canonical_entry(entry: &str) -> String {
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

pub struct YamlFence {
    pub whole: Range<usize>,
    pub content: Range<usize>,
}

pub fn yaml_fences(section: &str) -> Vec<YamlFence> {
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

pub fn parse_draft_lane(section: &str) -> Result<ForemanLane, String> {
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

#[cfg(test)]
mod tests {
    use super::canonical_entry;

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
}
