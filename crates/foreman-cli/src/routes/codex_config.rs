mod table;

use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime};

use self::table::{Field, HeaderKind, Table};

const MAX_DEPTH: usize = 32;
const BARE_DELIMITERS: [char; 8] = [' ', '\t', '\r', '\n', '#', ',', ']', '}'];

pub(super) fn codex_pair_enabled(text: &str, plugin: &str) -> Option<bool> {
    let mut parser = Parser(text);
    let mut section = Vec::new();
    let mut root = Table::default();
    while parser.skip_trivia() {
        if let Some((kind, closing)) = parser.header() {
            section = parser.key_path()?;
            parser.take(closing).then_some(())?;
            root.define_header(&section, kind)?;
        } else {
            parser.assign(root.section(&section)?, section.len())?;
        }
        parser.end_line()?;
    }
    root.pair_enabled(plugin)
}

struct Parser<'a>(&'a str);

impl Parser<'_> {
    fn horizontal(&mut self) {
        self.0 = self.0.trim_start_matches([' ', '\t']);
    }

    fn take(&mut self, prefix: &str) -> bool {
        if let Some(tail) = self.0.strip_prefix(prefix) {
            self.0 = tail;
            true
        } else {
            false
        }
    }

    fn next_char(&mut self) -> Option<char> {
        let ch = self.0.chars().next()?;
        self.0 = &self.0[ch.len_utf8()..];
        Some(ch)
    }

    fn newline(&mut self) -> bool {
        self.take("\r\n") || self.take("\n")
    }

    fn end_line(&mut self) -> Option<()> {
        self.horizontal();
        if self.0.starts_with('#') {
            let end = self.0.find('\n').unwrap_or(self.0.len());
            self.0 = &self.0[end.saturating_sub(usize::from(self.0[..end].ends_with('\r')))..];
        }
        (self.0.is_empty() || self.newline()).then_some(())
    }

    fn skip_trivia(&mut self) -> bool {
        while self.end_line().is_some() && !self.0.is_empty() {}
        !self.0.is_empty()
    }

    fn header(&mut self) -> Option<(HeaderKind, &'static str)> {
        if self.take("[[") {
            Some((HeaderKind::ArrayElement, "]]"))
        } else if self.take("[") {
            Some((HeaderKind::Table, "]"))
        } else {
            None
        }
    }

    fn assign(&mut self, table: &mut Table, depth: usize) -> Option<()> {
        let path = self.key_path()?;
        self.take("=").then_some(())?;
        let value = self.value(depth + path.len())?;
        table.assign(&path, value)
    }

    fn key_path(&mut self) -> Option<Vec<String>> {
        let mut key = Vec::new();
        loop {
            self.horizontal();
            let part = if self.0.starts_with(['"', '\'']) {
                self.string(false)?
            } else {
                let end = self
                    .0
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                    .count();
                if end == 0 {
                    return None;
                }
                let (part, tail) = self.0.split_at(end);
                self.0 = tail;
                part.to_owned()
            };
            key.push(part);
            self.horizontal();
            if !self.take(".") {
                return Some(key);
            }
            if key.len() >= MAX_DEPTH {
                return None;
            }
        }
    }

    fn value(&mut self, depth: usize) -> Option<Field> {
        if depth > MAX_DEPTH {
            return None;
        }
        self.horizontal();
        if self.0.starts_with(['"', '\'']) {
            self.string(true)?;
        } else if self.take("[") {
            self.array(depth + 1)?;
        } else if self.take("{") {
            return self.inline_table(depth).map(Field::Inline);
        } else {
            return self.bare().map(Field::Scalar);
        }
        Some(Field::Scalar(None))
    }

    fn array(&mut self, depth: usize) -> Option<()> {
        loop {
            self.skip_trivia();
            if self.take("]") {
                return Some(());
            }
            self.value(depth)?;
            self.skip_trivia();
            if self.take("]") {
                return Some(());
            }
            self.take(",").then_some(())?;
        }
    }

    fn inline_table(&mut self, depth: usize) -> Option<Table> {
        self.horizontal();
        let mut table = Table::default();
        if self.take("}") {
            return Some(table);
        }
        loop {
            self.assign(&mut table, depth)?;
            self.horizontal();
            if self.take("}") {
                return Some(table);
            }
            self.take(",").then_some(())?;
        }
    }

    fn string(&mut self, allow_multiline: bool) -> Option<String> {
        let quote = self.next_char()?;
        let multiline = allow_multiline
            && self.0.starts_with(quote)
            && self.0.as_bytes().get(1) == Some(&(quote as u8));
        if multiline {
            self.0 = &self.0[2..];
            self.newline();
        }
        let mut value = String::new();
        while let Some(ch) = self.next_char() {
            if ch == quote {
                if !multiline {
                    return Some(value);
                }
                let count = self.0.bytes().take_while(|&b| b == quote as u8).count();
                if count >= 2 {
                    if count > 4 {
                        return None;
                    }
                    value.extend(std::iter::repeat_n(quote, count - 2));
                    self.0 = &self.0[count..];
                    return Some(value);
                }
            }
            match ch {
                '\\' if quote == '"' => {
                    if multiline && self.continuation() {
                        continue;
                    }
                    value.push(self.escape()?);
                }
                '\r' if multiline && self.take("\n") => value.push('\n'),
                '\n' if multiline => value.push('\n'),
                '\t' => value.push(ch),
                c if c.is_control() => return None,
                c => value.push(c),
            }
        }
        None
    }

    fn continuation(&mut self) -> bool {
        let saved = self.0;
        self.horizontal();
        if !self.newline() {
            self.0 = saved;
            return false;
        }
        loop {
            self.horizontal();
            if !self.newline() {
                return true;
            }
        }
    }

    fn escape(&mut self) -> Option<char> {
        Some(match self.next_char()? {
            '"' => '"',
            '\\' => '\\',
            'b' => '\u{8}',
            't' => '\t',
            'n' => '\n',
            'f' => '\u{c}',
            'r' => '\r',
            'u' => self.unicode(4)?,
            'U' => self.unicode(8)?,
            _ => return None,
        })
    }

    fn unicode(&mut self, digits: usize) -> Option<char> {
        let hex = self.0.get(..digits)?;
        if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let code = u32::from_str_radix(hex, 16).ok()?;
        self.0 = &self.0[digits..];
        char::from_u32(code)
    }

    fn bare(&mut self) -> Option<Option<bool>> {
        let end = self.0.find(BARE_DELIMITERS).unwrap_or(self.0.len());
        let (token, tail) = self.0.split_at(end);
        if token.len() == 10
            && token.parse::<NaiveDate>().is_ok()
            && let Some(time) = tail.strip_prefix(' ')
        {
            let time_end = time.find(BARE_DELIMITERS).unwrap_or(time.len());
            let timestamp = &self.0[..end + 1 + time_end];
            if DateTime::parse_from_rfc3339(timestamp).is_ok()
                || NaiveDateTime::parse_from_str(timestamp, "%Y-%m-%d %H:%M:%S%.f").is_ok()
            {
                self.0 = &time[time_end..];
                return Some(None);
            }
        }
        self.0 = tail;
        match token {
            "true" => Some(Some(true)),
            "false" => Some(Some(false)),
            _ if numeric(token) || date_or_time(token) => Some(None),
            _ => None,
        }
    }
}

fn numeric(token: &str) -> bool {
    if matches!(token, "inf" | "+inf" | "-inf" | "nan" | "+nan" | "-nan") {
        return true;
    }
    for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if let Some(digits) = token.strip_prefix(prefix) {
            return digits
                .split('_')
                .all(|part| !part.is_empty() && part.chars().all(|c| c.is_digit(radix)));
        }
    }
    if token.contains('_') && token.split('_').any(|part| part.is_empty())
        || token
            .as_bytes()
            .windows(3)
            .any(|w| w[1] == b'_' && (!w[0].is_ascii_digit() || !w[2].is_ascii_digit()))
    {
        return false;
    }
    let normalized = token.replace('_', "");
    let digits = normalized.trim_start_matches(['+', '-']);
    let whole = digits.split(['.', 'e', 'E']).next().unwrap_or("");
    !whole.is_empty()
        && (whole.len() == 1 || !whole.starts_with('0'))
        && digits.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && normalized
            .bytes()
            .all(|b| b.is_ascii_digit() || b"+-.eE".contains(&b))
        && !normalized.ends_with('.')
        && !normalized.contains(".e")
        && !normalized.contains(".E")
        && normalized.parse::<f64>().is_ok()
}

fn date_or_time(token: &str) -> bool {
    DateTime::parse_from_rfc3339(token).is_ok()
        || token.parse::<NaiveDateTime>().is_ok()
        || token.parse::<NaiveDate>().is_ok()
        || token.parse::<NaiveTime>().is_ok()
}

#[cfg(test)]
#[path = "../../tests/integration/codex_config.rs"]
mod tests;
