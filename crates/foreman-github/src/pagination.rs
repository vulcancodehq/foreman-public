use std::borrow::Cow;

use http::{HeaderMap, header::LINK};

pub(crate) fn next_link(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(LINK)
        .iter()
        .filter_map(|header| header.to_str().ok())
        .find_map(next_in_field)
}

fn next_in_field(mut field: &str) -> Option<&str> {
    loop {
        let (target, mut params) = field
            .trim_start_matches([' ', '\t', ','])
            .strip_prefix('<')?
            .split_once('>')?;
        let mut next = None;
        let mut anchored = false;
        while let Some(rest) = params.trim_start().strip_prefix(';') {
            let (name, value, remainder) = link_param(rest)?;
            params = remainder;
            if next.is_none() && name.eq_ignore_ascii_case("rel") {
                next = Some(
                    value
                        .split_ascii_whitespace()
                        .any(|rel| rel.eq_ignore_ascii_case("next")),
                );
            }
            anchored |= name.eq_ignore_ascii_case("anchor");
        }

        params = params.trim_start();
        if !params.is_empty() && !params.starts_with(',') {
            return None;
        }
        // RFC 8288 §3.2 requires skipping links with an unsupported anchor.
        if next == Some(true) && !anchored {
            return Some(target);
        }
        field = params;
    }
}

fn link_param(input: &str) -> Option<(&str, Cow<'_, str>, &str)> {
    let input = input.trim_start();
    let end = input
        .find([' ', '\t', '=', ';', ','])
        .unwrap_or(input.len());
    let (name, rest) = input.split_at(end);
    let rest = rest.trim_start();
    let Some(value) = rest.strip_prefix('=') else {
        return Some((name, Cow::Borrowed(""), rest));
    };
    let value = value.trim_start();
    let (value, rest) = if let Some(quoted) = value.strip_prefix('"') {
        quoted_value(quoted)?
    } else {
        let end = value.find([';', ',']).unwrap_or(value.len());
        let (token, rest) = value.split_at(end);
        (Cow::Borrowed(token.trim_end()), rest)
    };
    Some((name, value, rest))
}

fn quoted_value(input: &str) -> Option<(Cow<'_, str>, &str)> {
    let end = input.find(['"', '\\'])?;
    if input.as_bytes()[end] == b'"' {
        return Some((Cow::Borrowed(&input[..end]), &input[end + 1..]));
    }
    let mut decoded = String::new();
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => return Some((Cow::Owned(decoded), chars.as_str())),
            '\\' => decoded.push(chars.next()?),
            _ => decoded.push(ch),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use http::HeaderValue;

    use super::*;

    #[test]
    fn next_relation_respects_link_and_parameter_delimiters() {
        for (fields, expected) in [
            (&[][..], None),
            (&[r#"</a>; rel="prev", </b>; rel=last"#][..], None),
            (&[r#"</a>; rel="next-page""#][..], None),
            (&[r#"</a>; rel="next"#][..], None),
            (&[r#"</a>; rel="prev"; rel="next""#][..], None),
            (
                &[r#"</a>; rel="next"; anchor="/other", </b>; rel=next"#][..],
                Some("/b"),
            ),
            (
                &[
                    r#"</a>; rel="prev""#,
                    r#"<?after=a,b;c>; title="quoted \"text\", ;rel=last"; ReL = "prev ne\xt""#,
                ][..],
                Some("?after=a,b;c"),
            ),
        ] {
            let mut headers = HeaderMap::new();
            for field in fields {
                headers.append(LINK, HeaderValue::from_static(field));
            }
            assert_eq!(next_link(&headers), expected, "{fields:?}");
        }
    }
}
