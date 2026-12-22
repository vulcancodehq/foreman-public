#[derive(Clone, Copy, PartialEq, Eq)]
enum Tag<'a> {
    Open(&'a str),
    Empty(&'a str),
    Close(&'a str),
}

struct Xml<'a>(&'a str);

pub(super) fn is_background(bytes: &[u8]) -> Option<bool> {
    let text = std::str::from_utf8(bytes).ok()?;
    if !text.chars().all(xml_character) {
        return None;
    }
    let mut xml = Xml(text.strip_prefix('\u{feff}').unwrap_or(text));
    xml.skip_prolog()?;
    let first = xml.tag()?;
    let wrapped = first == Tag::Open("plist");
    let root = if wrapped { xml.tag()? } else { first };
    let background = match root {
        Tag::Open("dict") => xml.root_dictionary()?,
        Tag::Empty("dict") => false,
        _ => return None,
    };
    if wrapped && xml.tag()? != Tag::Close("plist") {
        return None;
    }
    xml.skip_misc()?;
    xml.0.is_empty().then_some(background)
}

impl<'a> Xml<'a> {
    fn root_dictionary(&mut self) -> Option<bool> {
        let mut background = false;
        loop {
            let key = match self.tag()? {
                Tag::Open("key") => self.text("key")?,
                Tag::Empty("key") => String::new(),
                Tag::Close("dict") => return Some(background),
                _ => return None,
            };
            let value = self.tag()?;
            if matches!(value, Tag::Open("key") | Tag::Empty("key")) {
                return None;
            }
            if key == "ProcessType" && value == Tag::Open("string") {
                background = self.text("string")?.trim_matches(xml_whitespace) == "Background";
            } else {
                self.skip_value(value)?;
                if key == "ProcessType" {
                    background = false;
                }
            }
        }
    }

    fn skip_value(&mut self, mut tag: Tag<'a>) -> Option<()> {
        let mut containers = Vec::new();
        loop {
            match tag {
                Tag::Open(name @ ("dict" | "array")) => containers.push(name),
                Tag::Open("plist") | Tag::Empty("plist") => return None,
                Tag::Open(name) => {
                    self.text(name)?;
                }
                Tag::Empty(_) => (),
                Tag::Close(name) if containers.pop() == Some(name) => (),
                Tag::Close(_) => return None,
            }
            if containers.is_empty() {
                return Some(());
            }
            tag = self.tag()?;
        }
    }

    fn tag(&mut self) -> Option<Tag<'a>> {
        self.skip_misc()?;
        let (raw, tail) = self.0.strip_prefix('<')?.split_once('>')?;
        self.0 = tail;
        if let Some(close) = raw.strip_prefix('/') {
            return Some(Tag::Close(plist_name(
                close.trim_end_matches(xml_whitespace),
            )?));
        }
        if let Some(empty) = raw.strip_suffix('/') {
            return Some(Tag::Empty(open_tag_name(empty)?));
        }
        Some(Tag::Open(open_tag_name(raw)?))
    }

    fn text(&mut self, name: &str) -> Option<String> {
        let mut text = String::new();
        loop {
            let (literal, tail) = self.0.split_at(self.0.find('<')?);
            append_text(&mut text, literal)?;
            self.0 = tail;
            if let Some(cdata) = self.0.strip_prefix("<![CDATA[") {
                let (literal, rest) = cdata.split_once("]]>")?;
                text.push_str(literal);
                self.0 = rest;
            } else if !self.skip_comment_or_instruction()? {
                return (self.tag()? == Tag::Close(name)).then_some(text);
            }
        }
    }

    fn skip_prolog(&mut self) -> Option<()> {
        self.skip_misc()?;
        if let Some(doctype) = self.0.strip_prefix("<!DOCTYPE") {
            self.0 = after_doctype(doctype.strip_prefix(xml_whitespace)?)?;
            self.skip_misc()?;
        }
        Some(())
    }

    fn skip_misc(&mut self) -> Option<()> {
        loop {
            self.0 = self.0.trim_start_matches(xml_whitespace);
            if !self.skip_comment_or_instruction()? {
                return Some(());
            }
        }
    }

    fn skip_comment_or_instruction(&mut self) -> Option<bool> {
        if let Some(comment) = self.0.strip_prefix("<!--") {
            let (_, rest) = comment.split_once("-->")?;
            self.0 = rest;
        } else if let Some(instruction) = self.0.strip_prefix("<?") {
            let (target_and_data, rest) = instruction.split_once("?>")?;
            if target_and_data.is_empty() || target_and_data.starts_with(xml_whitespace) {
                return None;
            }
            self.0 = rest;
        } else {
            return Some(false);
        }
        Some(true)
    }
}

fn xml_whitespace(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\r' | '\n')
}

fn xml_character(ch: char) -> bool {
    matches!(ch, '\t' | '\r' | '\n' | '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}')
}

fn plist_name(name: &str) -> Option<&str> {
    matches!(
        name,
        "plist"
            | "dict"
            | "array"
            | "key"
            | "string"
            | "true"
            | "false"
            | "integer"
            | "real"
            | "date"
            | "data"
    )
    .then_some(name)
}

fn open_tag_name(raw: &str) -> Option<&str> {
    let raw = raw.trim_end_matches(xml_whitespace);
    let Some((name, attrs)) = raw.split_once(xml_whitespace) else {
        return plist_name(raw);
    };
    let version = attrs
        .trim_start_matches(xml_whitespace)
        .strip_prefix("version")?
        .trim_start_matches(xml_whitespace)
        .strip_prefix('=')?
        .trim_start_matches(xml_whitespace);
    (name == "plist" && matches!(version, "\"1.0\"" | "'1.0'")).then_some(name)
}

fn after_doctype(doctype: &str) -> Option<&str> {
    let doctype = doctype.trim_start_matches(xml_whitespace);
    let name_end = doctype.find(|ch| xml_whitespace(ch) || matches!(ch, '>' | '['))?;
    if !matches!(&doctype[..name_end], "plist" | "dict") {
        return None;
    }
    let mut quote = None;
    let mut bracket_depth = 0_usize;
    for (index, byte) in doctype.bytes().enumerate() {
        match (quote, byte) {
            (Some(mark), byte) if mark == byte => quote = None,
            (Some(_), _) => (),
            (None, b'\'' | b'"') => quote = Some(byte),
            (None, b'[') => bracket_depth += 1,
            (None, b']') => bracket_depth = bracket_depth.checked_sub(1)?,
            (None, b'>') if bracket_depth == 0 => return doctype.get(index + 1..),
            (None, _) => (),
        }
    }
    None
}

fn append_text(output: &mut String, mut text: &str) -> Option<()> {
    if text.contains("]]>") {
        return None;
    }
    while let Some((literal, reference)) = text.split_once('&') {
        output.push_str(literal);
        let (entity, remaining) = reference.split_once(';')?;
        output.push(entity_char(entity)?);
        text = remaining;
    }
    output.push_str(text);
    Some(())
}

fn entity_char(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "apos" => Some('\''),
        "quot" => Some('"'),
        _ => {
            let number = entity.strip_prefix('#')?;
            let value = match number.strip_prefix('x') {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => number.parse().ok()?,
            };
            char::from_u32(value).filter(|&ch| xml_character(ch))
        }
    }
}
