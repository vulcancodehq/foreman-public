use foreman_contract::body::{Heading, heading_matches, headings};

use crate::refine::render_yaml_scalar_quoted;

pub(crate) fn line_starts(body: &str) -> Vec<usize> {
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

pub(crate) fn newline_of(body: &str) -> &'static str {
    let b = body.as_bytes();
    for i in 0..b.len() {
        if b[i] == b'\r' {
            return if i + 1 < b.len() && b[i + 1] == b'\n' {
                "\r\n"
            } else {
                "\r"
            };
        }
        if b[i] == b'\n' {
            return "\n";
        }
    }
    "\n"
}

pub(super) struct SectionRange {
    pub(super) heading_start: usize,
    pub(super) start: usize,
    pub(super) end: usize,
}

pub(super) fn heading_range(body: &str, heading: &Heading) -> SectionRange {
    let starts = line_starts(body);
    let at = |line: usize| starts.get(line).copied().unwrap_or(body.len());
    let next = headings(body)
        .into_iter()
        .find(|h| h.line > heading.line && h.level <= heading.level);
    SectionRange {
        heading_start: at(heading.line),
        start: at(heading.line + 1),
        end: next.map_or(body.len(), |h| at(h.line)),
    }
}

pub(crate) fn splice(body: &str, start: usize, end: usize, replacement: &str) -> String {
    let mut out = String::with_capacity(body.len() - (end - start) + replacement.len());
    out.push_str(&body[..start]);
    out.push_str(replacement);
    out.push_str(&body[end..]);
    out
}

pub(super) fn decision_offset(
    body: &str,
    heading: &Heading,
    skip_trailing_comments: bool,
) -> usize {
    let range = heading_range(body, heading);
    if range.end < body.len() || !skip_trailing_comments {
        return range.end;
    }
    let starts = line_starts(body);
    let mut first_comment: Option<usize> = None;
    let mut last_foreman_end: Option<usize> = None;
    for idx in (0..starts.len()).rev() {
        let start = starts[idx];
        let end = starts.get(idx + 1).copied().unwrap_or(body.len());
        let raw = &body[start..end];
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("<!--") && trimmed.ends_with("-->") {
            first_comment = Some(start);
            if last_foreman_end.is_none()
                && (trimmed.starts_with("<!-- foreman-append: ")
                    || trimmed.starts_with("<!-- foreman-decide: ")
                    || trimmed.starts_with("<!-- foreman-parked: "))
            {
                last_foreman_end = Some(start + raw.trim_end_matches(['\r', '\n']).len());
            }
        } else {
            break;
        }
    }
    match (first_comment, last_foreman_end) {
        (Some(_), Some(marker_end)) => marker_end,
        (Some(comment_start), None) => comment_start,
        (None, _) => range.end,
    }
}

pub(super) fn insert_decision(
    body: &str,
    offset: usize,
    heading: &str,
    lines: &[String],
) -> String {
    let nl = newline_of(body);
    let mut parts = Vec::with_capacity(lines.len() + 5);
    parts.extend(["", "", heading, ""]);
    parts.extend(lines.iter().map(String::as_str));
    parts.extend(["", ""]);
    let normalized = parts
        .join(nl)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', nl);
    splice(body, offset, offset, &normalized)
}

pub(crate) fn replace_foreman_section(body: &str, block_yaml: &str) -> Result<String, String> {
    let h = headings(body)
        .into_iter()
        .find(|h| h.level == 2 && heading_matches(&h.text, "Foreman"))
        .ok_or_else(|| "design issue has no Foreman section".to_owned())?;
    let range = heading_range(body, &h);
    Ok(splice(
        body,
        range.heading_start,
        range.end,
        &format!("## Foreman\n\n```yaml\n{block_yaml}```\n\n"),
    ))
}

pub(crate) fn format_design_foreman_yaml(
    product: u64,
    base: &str,
    refreshed_at: &str,
    touches: &[String],
) -> String {
    let mut out = format!(
        "design:\n  for: {product}\nlane:\n  base: {}\n  refreshed_at: {refreshed_at}\n  touches:\n",
        render_yaml_scalar_quoted(base)
    );
    for t in touches {
        out.push_str(&format!("    - {}\n", render_yaml_scalar_quoted(t)));
    }
    out.push_str("  reads: []\n  resources: []\n  run_surface: none\n");
    out
}
