//! Compact display lines for the JSON records that Claude, Codex and Antigravity print.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::redact::neutralize_controls;

const MAX_LINES: usize = 16;
const MAX_RECORD_BYTES: usize = 4096;
const MAX_PROSE_BYTES: usize = 1024;
const MAX_LABEL_BYTES: usize = 512;
const MAX_DETAIL_BYTES: usize = 400;
/// Room for the note that counts omitted lines.
const NOTE_BYTES: usize = 40;
const RESULT_LINES: usize = 3;
const COMMAND_LINES: usize = 2;
const ELLIPSIS: char = '…';

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayKind {
    #[default]
    Plain,
    Meta,
    Stderr,
    Heading,
    Assistant,
    ToolUse,
    ToolResult,
    ToolError,
    Progress,
    Success,
    Warning,
    Error,
}

/// One line of a terminal. The text has no controls; the reader adds the style of `kind`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayLine {
    pub kind: DisplayKind,
    pub text: String,
}

/// Limits display lines from another process to what one record can give, and makes them inert.
pub fn bound_display_lines(lines: &[DisplayLine]) -> Vec<DisplayLine> {
    let mut left = MAX_RECORD_BYTES;
    let mut bounded = Vec::new();
    for line in lines.iter().take(MAX_LINES) {
        let text = neutralize_controls(&line.text);
        let end = text.floor_char_boundary(left);
        let is_cut = end < text.len();
        if end > 0 || !is_cut {
            left -= end;
            let (kind, text) = (line.kind, text[..end].to_owned());
            bounded.push(DisplayLine { kind, text });
        }
        if is_cut {
            break;
        }
    }
    bounded
}

/// Formats one line of agent output, from which secrets must already be redacted.
///
/// Returns `None` for anything but a known Claude `stream-json`, Codex JSONL or Antigravity
/// `stream-json` record, and no lines for a record that only carries telemetry. A record gives at
/// most 16 lines and 4096 bytes.
pub fn format_agent_record(text: &str) -> Option<Vec<DisplayLine>> {
    let text = text.trim();
    if !text.starts_with('{') {
        return None;
    }
    let record: Value = serde_json::from_str(text).ok()?;
    let mut block = Block::default();
    claude(&record, &mut block)
        .or_else(|| codex(&record, &mut block))
        .or_else(|| agy(&record, &mut block))?;
    Some(block.finish())
}

#[derive(Default)]
struct Block {
    lines: Vec<DisplayLine>,
    bytes: usize,
    omitted: usize,
}

impl Block {
    fn push(&mut self, kind: DisplayKind, text: &str) {
        let max = match kind {
            DisplayKind::Assistant => MAX_PROSE_BYTES,
            _ => MAX_LABEL_BYTES,
        };
        let text = shorten(text, max);
        let fits = self.bytes + text.len() <= MAX_RECORD_BYTES - NOTE_BYTES;
        if self.omitted > 0 || self.lines.len() == MAX_LINES || !fits {
            self.omitted += 1;
            return;
        }
        self.bytes += text.len();
        self.lines.push(DisplayLine { kind, text });
    }

    /// Keeps single blank lines between paragraphs only.
    fn prose(&mut self, text: &str) {
        let mut is_after_blank = false;
        let mut has_text = false;
        for line in lines(text) {
            if line.is_empty() {
                is_after_blank = has_text;
                continue;
            }
            if std::mem::take(&mut is_after_blank) {
                self.push(DisplayKind::Assistant, "");
            }
            self.push(DisplayKind::Assistant, line);
            has_text = true;
        }
    }

    fn preview(&mut self, kind: DisplayKind, text: &str, max: usize) {
        let mut rest = lines(text).filter(|line| !line.is_empty());
        let shown: Vec<_> = rest.by_ref().take(max).collect();
        let more = rest.count();
        let Some((last, first)) = shown.split_last() else {
            return self.push(kind, "(no output)");
        };
        for line in first {
            self.push(kind, &shorten(line, MAX_DETAIL_BYTES));
        }
        let last = shorten(last, MAX_DETAIL_BYTES);
        self.push(kind, &format!("{last}{}", more_lines(more)));
    }

    fn finish(mut self) -> Vec<DisplayLine> {
        if self.omitted > 0 {
            if self.lines.len() == MAX_LINES {
                self.lines.pop();
                self.omitted += 1;
            }
            let text = more_lines(self.omitted).trim_start().to_owned();
            let kind = DisplayKind::Meta;
            self.lines.push(DisplayLine { kind, text });
        }
        self.lines
    }
}

fn more_lines(count: usize) -> String {
    match count {
        0 => String::new(),
        1 => " (+1 more line)".to_owned(),
        _ => format!(" (+{count} more lines)"),
    }
}

fn shorten(text: &str, max: usize) -> String {
    let text = neutralize_controls(text);
    if text.len() <= max {
        return text.into_owned();
    }
    let end = text.floor_char_boundary(max - ELLIPSIS.len_utf8());
    format!("{}{ELLIPSIS}", &text[..end])
}

/// Splits at newlines and at `␊`, which replaces a newline in captured JSON strings.
fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.split(['\n', '\u{240a}'])
        .map(|line| line.trim_end_matches(|c: char| c.is_whitespace() || c == '\u{240d}'))
}

fn first_line(text: &str) -> Option<String> {
    let line = lines(text).map(str::trim).find(|line| !line.is_empty())?;
    Some(shorten(line, MAX_DETAIL_BYTES))
}

fn first_line_of(value: &Value) -> Option<String> {
    first_line(value.as_str()?)
}

fn duration(ms: u64) -> String {
    let secs = ms / 1000;
    match secs {
        0 => format!("{ms}ms"),
        1..60 => format!("{secs}s"),
        60..3600 => format!("{}m{:02}s", secs / 60, secs % 60),
        _ => format!("{}h{:02}m", secs / 3600, secs / 60 % 60),
    }
}

const IDENTIFIERS: [&str; 5] = ["type", "thread_id", "turn_id", "session_id", "uuid"];

/// Whether an object has no fields besides `fields` and identifiers.
fn has_only(record: &Value, fields: &[&str]) -> bool {
    let is_known = |key: &str| IDENTIFIERS.contains(&key) || fields.contains(&key);
    let record = record.as_object();
    record.is_some_and(|record| record.keys().all(|key| is_known(key)))
}

fn is_claude_init(record: &Value) -> bool {
    let is_text = |key: &str| record[key].is_string();
    let has_version = is_text("claude_code_version");
    let has_directories = record["additional_directories"].is_array();
    let is_init = record["subtype"] == "init";
    match record.get("type").map(Value::as_str) {
        Some(Some("system")) if is_init => true,
        None if is_init => has_version || has_directories,
        None | Some(Some("system")) => has_version && has_directories && is_text("model"),
        Some(_) => false,
    }
}

fn claude(record: &Value, out: &mut Block) -> Option<()> {
    let kind = record["type"].as_str();
    let subtype = record["subtype"].as_str();
    let is_init = is_claude_init(record);
    if is_init {
        let model = first_line_of(&record["model"]).unwrap_or_else(|| "claude".to_owned());
        let version = first_line_of(&record["claude_code_version"]);
        let version = version.map_or(String::new(), |version| format!(" (v{version})"));
        out.push(DisplayKind::Heading, &format!("Session · {model}{version}"));
        return Some(());
    }
    match kind? {
        "system" => system(record, subtype?, out)?,
        "rate_limit_event" if record["rate_limit_info"].is_object() || has_only(record, &[]) => {
            let status = record["rate_limit_info"]["status"].as_str();
            if let Some(status) = status.filter(|status| !status.starts_with("allowed")) {
                out.push(DisplayKind::Warning, &format!("▲ rate limit {status}"));
            }
        }
        "tool_progress" => {
            let tool = first_line_of(&record["tool_name"])?;
            let elapsed = record["elapsed_time_seconds"].as_f64();
            let elapsed = elapsed.map_or(String::new(), |secs| format!(" ({secs:.0}s)"));
            out.push(DisplayKind::Progress, &format!("{tool}{elapsed}"));
        }
        "assistant" => {
            for content in record["message"]["content"].as_array()? {
                assistant(content, out);
            }
        }
        "user" if record["isSynthetic"] == true => {}
        "user" => user(&record["message"]["content"], out)?,
        "result" => result(record, subtype, out)?,
        _ => return None,
    }
    Some(())
}

fn system(record: &Value, subtype: &str, out: &mut Block) -> Option<()> {
    let is_task = |detail: &str| record["task_id"].is_string() || record[detail].is_string();
    match subtype {
        "thinking_tokens" | "code_change_published" => {}
        "task_started" if is_task("description") => {
            let task = first_line_of(&record["description"]).unwrap_or_default();
            out.push(DisplayKind::Meta, &format!("▸ task: {task}"));
        }
        "task_notification" if is_task("status") => {
            let status = first_line_of(&record["status"]).unwrap_or_else(|| "ended".to_owned());
            let (kind, mark) = match status.as_str() {
                "completed" => (DisplayKind::Success, '✓'),
                "failed" | "error" => (DisplayKind::Error, '✗'),
                _ => (DisplayKind::Meta, '■'),
            };
            let ms = record["usage"]["duration_ms"].as_u64();
            let ms = ms.or_else(|| record["duration_ms"].as_u64());
            let took = ms.map_or(String::new(), |ms| format!(" ({})", duration(ms)));
            let summary = first_line_of(&record["summary"]);
            let summary = summary.map_or(String::new(), |summary| format!(": {summary}"));
            out.push(kind, &format!("{mark} task {status}{took}{summary}"));
        }
        _ => {
            record["session_id"].as_str()?;
            out.push(DisplayKind::Meta, &format!("system: {subtype}"));
        }
    }
    Some(())
}

fn assistant(content: &Value, out: &mut Block) {
    match content["type"].as_str() {
        Some("thinking" | "redacted_thinking") => thinking(&content["thinking"], out),
        Some("text") => out.prose(content["text"].as_str().unwrap_or_default()),
        Some("tool_use") => {
            let name = first_line_of(&content["name"]).unwrap_or_else(|| "tool".to_owned());
            let input = &content["input"];
            let detail = tool_detail(&name, input).or_else(|| any_detail(input));
            let detail = detail.unwrap_or_default();
            out.push(DisplayKind::ToolUse, &format!("{name}({detail})"));
        }
        other => other_content(other, out),
    }
}

fn other_content(kind: Option<&str>, out: &mut Block) {
    let kind = kind.unwrap_or("unknown");
    out.push(DisplayKind::Meta, &format!("content: {kind}"));
}

fn thinking(text: &Value, out: &mut Block) {
    let text = first_line_of(text).unwrap_or_else(|| "thinking…".to_owned());
    out.push(DisplayKind::Meta, &format!("◌ {text}"));
}

fn tool_detail(name: &str, input: &Value) -> Option<String> {
    let field = match name {
        "Bash" => "command",
        "Read" | "Edit" | "MultiEdit" | "Write" => "file_path",
        "Grep" | "Glob" => "pattern",
        "Task" | "Agent" => "description",
        "Skill" => {
            let skill = first_line_of(&input["skill"])?;
            let args = first_line_of(&input["args"]);
            let args = args.map_or(String::new(), |args| format!(" {args}"));
            return Some(shorten(&format!("{skill}{args}"), MAX_DETAIL_BYTES));
        }
        _ => return None,
    };
    first_line_of(&input[field])
}

fn any_detail(input: &Value) -> Option<String> {
    let texts = input.as_object()?.values().filter_map(Value::as_str);
    let mut concise = texts.filter(|text| text.len() <= MAX_DETAIL_BYTES);
    concise.find_map(first_line)
}

fn user(content: &Value, out: &mut Block) -> Option<()> {
    if let Some(text) = first_line_of(content) {
        out.push(DisplayKind::Meta, &text);
        return Some(());
    }
    for content in content.as_array()? {
        match content["type"].as_str() {
            Some("tool_result") => {
                let kind = if content["is_error"] == true {
                    DisplayKind::ToolError
                } else {
                    DisplayKind::ToolResult
                };
                out.preview(kind, &joined_text(&content["content"]), RESULT_LINES);
            }
            Some("text") => {
                if let Some(text) = first_line_of(&content["text"]) {
                    out.push(DisplayKind::Meta, &text);
                }
            }
            other => other_content(other, out),
        }
    }
    Some(())
}

fn joined_text(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return text.to_owned();
    }
    let parts = content.as_array().into_iter().flatten();
    let texts: Vec<_> = parts.filter_map(|part| part["text"].as_str()).collect();
    texts.join("\n")
}

fn result(record: &Value, subtype: Option<&str>, out: &mut Block) -> Option<()> {
    let is_error = record["is_error"].as_bool();
    let error = subtype.filter(|subtype| subtype.starts_with("error"));
    if subtype != Some("success") && error.is_none() && is_error.is_none() {
        return None;
    }
    let (kind, mut head) = if is_error == Some(true) || error.is_some() {
        let error = error.unwrap_or("failed");
        (DisplayKind::Error, format!("✗ {error}"))
    } else {
        (DisplayKind::Success, "✓ done".to_owned())
    };
    if let Some(turns) = record["num_turns"].as_u64() {
        head.push_str(&format!(" · {turns} turns"));
    }
    if let Some(ms) = record["duration_ms"].as_u64() {
        head.push_str(&format!(" · {}", duration(ms)));
    }
    if let Some(cost) = record["total_cost_usd"].as_f64() {
        head.push_str(&format!(" · ${cost:.2}"));
    }
    out.push(kind, &head);
    let text = first_line_of(&record["result"]);
    if let Some(text) = text.or_else(|| first_line_of(&record["errors"][0])) {
        out.push(kind, &text);
    }
    Some(())
}

fn codex(record: &Value, out: &mut Block) -> Option<()> {
    match record["type"].as_str()? {
        "thread.started" if record["thread_id"].is_string() || has_only(record, &["model"]) => {
            let model = first_line_of(&record["model"]);
            let model = model.map_or(String::new(), |model| format!(" · {model}"));
            out.push(DisplayKind::Heading, &format!("Session · codex{model}"));
        }
        "turn.started" if has_only(record, &[]) => {}
        "item.updated" if codex_item_type(&record["item"]).is_some() => {}
        "item.started" => {
            let item = &record["item"];
            if codex_item_type(item)? == "command_execution" {
                let command = first_line_of(&item["command"]).unwrap_or_default();
                out.push(DisplayKind::ToolUse, &format!("Bash({command})"));
            }
        }
        "item.completed" => codex_item(&record["item"], out)?,
        "turn.completed" if record["usage"].is_object() || has_only(record, &[]) => {
            let count = |key: &str| record["usage"][key].as_u64();
            let usage = count("input_tokens").zip(count("output_tokens"));
            let usage = usage.map_or(String::new(), |(input, output)| {
                format!(" · {input} tokens in, {output} out")
            });
            out.push(DisplayKind::Success, &format!("✓ turn completed{usage}"));
        }
        "turn.failed" if record["error"]["message"].is_string() || has_only(record, &[]) => {
            let error = first_line_of(&record["error"]["message"]);
            let error = error.map_or(String::new(), |error| format!(": {error}"));
            out.push(DisplayKind::Error, &format!("✗ turn failed{error}"));
        }
        "error" if has_only(record, &["message"]) => {
            let error = first_line_of(&record["message"])?;
            out.push(DisplayKind::Error, &format!("✗ {error}"));
        }
        _ => return None,
    }
    Some(())
}

fn codex_item_type(item: &Value) -> Option<&str> {
    item["type"].as_str().filter(|kind| {
        matches!(
            *kind,
            "agent_message"
                | "reasoning"
                | "command_execution"
                | "file_change"
                | "mcp_tool_call"
                | "collab_tool_call"
                | "web_search"
                | "todo_list"
                | "error"
        )
    })
}

fn codex_item(item: &Value, out: &mut Block) -> Option<()> {
    match codex_item_type(item)? {
        "agent_message" => out.prose(item["text"].as_str()?),
        "reasoning" => thinking(&item["text"], out),
        "command_execution" => command_result(item, out),
        "file_change" => {
            let changes = item["changes"].as_array().into_iter().flatten();
            let paths: Vec<_> = changes
                .filter_map(|change| first_line_of(&change["path"]))
                .collect();
            let paths = shorten(&paths.join(", "), MAX_DETAIL_BYTES);
            out.push(DisplayKind::ToolUse, &format!("Edit({paths})"));
            if item["status"] == "failed" {
                out.push(DisplayKind::ToolError, "failed");
            }
        }
        "error" => {
            let error = first_line_of(&item["message"])?;
            out.push(DisplayKind::Error, &format!("✗ {error}"));
        }
        other => out.push(DisplayKind::Meta, &format!("item: {other}")),
    }
    Some(())
}

fn command_result(item: &Value, out: &mut Block) {
    let code = item["exit_code"].as_i64();
    let status = item["status"].as_str();
    let is_failed =
        code.is_some_and(|code| code != 0) || matches!(status, Some("failed" | "declined"));
    let kind = if is_failed {
        DisplayKind::ToolError
    } else {
        DisplayKind::ToolResult
    };
    let head = code.map_or_else(
        || status.unwrap_or("done").to_owned(),
        |code| format!("exit {code}"),
    );
    let output = item["aggregated_output"].as_str().unwrap_or_default();
    let count = lines(output).filter(|line| !line.is_empty()).count();
    if count == 0 {
        out.push(kind, &head);
    } else if is_failed || count <= COMMAND_LINES {
        out.push(kind, &head);
        out.preview(kind, output, COMMAND_LINES);
    } else {
        out.push(kind, &format!("{head}{}", more_lines(count)));
    }
}

const AGY_IDENTIFIERS: [&str; 2] = ["event", "conversation_id"];

fn has_only_agy(record: &Value, fields: &[&str]) -> bool {
    let is_known = |key: &str| AGY_IDENTIFIERS.contains(&key) || fields.contains(&key);
    let record = record.as_object();
    record.is_some_and(|record| record.keys().all(|key| is_known(key)))
}

fn agy(record: &Value, out: &mut Block) -> Option<()> {
    match record["event"].as_str()? {
        "init" if record["conversation_id"].is_string() || record["init"].is_object() => {
            let model =
                first_line_of(&record["model"]).or_else(|| first_line_of(&record["init"]["model"]));
            let model = model.map_or(String::new(), |model| format!(" · {model}"));
            out.push(DisplayKind::Heading, &format!("Session · agy{model}"));
        }
        "step_update" if record["step_update"].is_object() => {
            agy_step(&record["step_update"], out);
        }
        "result" if record["result"].is_object() => {
            agy_result(record, &record["result"], out)?;
        }
        "error" if has_only_agy(record, &["error", "message"]) => {
            if !has_agy_error(&record["error"]) && !has_agy_error(&record["message"]) {
                return None;
            }
            let detail = agy_error_text(&record["error"])
                .or_else(|| agy_error_text(&record["message"]))
                .unwrap_or_else(|| "failed".to_owned());
            out.push(DisplayKind::Error, &format!("✗ {detail}"));
        }
        _ => return None,
    }
    Some(())
}

fn agy_step(step: &Value, out: &mut Block) {
    let state = step["state"].as_str();
    match step["step_type"].as_str() {
        Some("tool") => agy_tool(step, state, out),
        Some("agent_response") => {
            let text = step["text"]
                .as_str()
                .or_else(|| step["response"].as_str())
                .or_else(|| step["message"].as_str());
            if let Some(text) = text.filter(|text| !text.trim().is_empty()) {
                out.prose(text);
            }
        }
        Some("thinking") => {
            let value = if step["thinking"].is_string() {
                &step["thinking"]
            } else {
                &step["text"]
            };
            if value.as_str().is_some_and(|text| !text.trim().is_empty()) {
                thinking(value, out);
            }
        }
        _ => {}
    }
}

fn agy_tool(step: &Value, state: Option<&str>, out: &mut Block) {
    let info = &step["tool_info"];
    if state == Some("ACTIVE") {
        let name = first_line_of(&info["name"])
            .or_else(|| first_line_of(&step["tool_name"]))
            .unwrap_or_else(|| "tool".to_owned());
        let detail = agy_tool_detail(&info["parameters"]).unwrap_or_default();
        out.push(DisplayKind::ToolUse, &format!("{name}({detail})"));
        return;
    }
    let has_error = has_agy_error(&info["error"]);
    let is_error = matches!(state, Some("ERROR" | "FAILED")) || has_error;
    if is_error {
        let text = agy_error_text(&info["error"])
            .or_else(|| {
                (!has_error)
                    .then(|| first_line_of(&info["output"]))
                    .flatten()
            })
            .unwrap_or_else(|| "failed".to_owned());
        out.preview(DisplayKind::ToolError, &text, RESULT_LINES);
    } else if let Some(output) = info["output"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
    {
        out.preview(DisplayKind::ToolResult, output, RESULT_LINES);
    }
}

fn agy_tool_detail(params: &Value) -> Option<String> {
    const KEYS: [&str; 12] = [
        "Path",
        "file_path",
        "CommandLine",
        "command",
        "Query",
        "pattern",
        "query",
        "TargetFile",
        "AbsolutePath",
        "SearchPath",
        "Url",
        "url",
    ];
    KEYS.iter()
        .find_map(|key| first_line_of(&params[*key]))
        .or_else(|| any_detail(params))
}

fn agy_result(record: &Value, res: &Value, out: &mut Block) -> Option<()> {
    let status = res["status"].as_str();
    let has_error = has_agy_error(&res["error"]) || has_agy_error(&record["error"]);
    let bad_status = status.filter(|s| !s.eq_ignore_ascii_case("SUCCESS"));
    let is_error = has_error || bad_status.is_some();
    let duration_ms = agy_duration_ms(res);
    let turns = res["num_turns"].as_u64();
    if !is_error && !has_agy_result_payload(res, status, turns, duration_ms) {
        return res["usage"].is_object().then_some(());
    }
    let (kind, mut head) = if is_error {
        let label = bad_status.unwrap_or("failed");
        (
            DisplayKind::Error,
            format!("✗ {}", shorten(label, MAX_DETAIL_BYTES)),
        )
    } else {
        (DisplayKind::Success, "✓ done".to_owned())
    };
    if let Some(turns) = turns {
        head.push_str(&format!(" · {turns} turns"));
    }
    if let Some(ms) = duration_ms {
        head.push_str(&format!(" · {}", duration(ms)));
    }
    out.push(kind, &head);
    let detail = if is_error {
        agy_error_text(&res["error"])
            .or_else(|| agy_error_text(&record["error"]))
            .or_else(|| {
                (!has_error)
                    .then(|| first_line_of(&res["response"]))
                    .flatten()
            })
    } else {
        agy_structured_summary(&res["structured_output"])
            .or_else(|| agy_response_summary(&res["response"]))
    };
    if let Some(detail) = detail {
        out.push(kind, &detail);
    }
    Some(())
}

fn has_agy_result_payload(
    res: &Value,
    status: Option<&str>,
    turns: Option<u64>,
    duration_ms: Option<u64>,
) -> bool {
    status.is_some()
        || turns.is_some()
        || duration_ms.is_some()
        || res["response"].is_string()
        || res["structured_output"].is_object()
}

fn has_agy_error(value: &Value) -> bool {
    !value.is_null() && value.as_str().is_none_or(|s| !s.trim().is_empty())
}

fn agy_duration_ms(res: &Value) -> Option<u64> {
    res["duration_ms"].as_u64().or_else(|| {
        let secs = res["duration_seconds"].as_f64()?;
        if !secs.is_finite() || secs < 0.0 {
            return None;
        }
        format!("{:.0}", (secs * 1000.0).round()).parse().ok()
    })
}

fn agy_error_text(value: &Value) -> Option<String> {
    first_line_of(value)
        .or_else(|| first_line_of(&value["message"]))
        .or_else(|| first_line_of(&value["details"]))
}

fn agy_structured_summary(value: &Value) -> Option<String> {
    if !value.is_object() {
        return None;
    }
    let verdict = first_line_of(&value["verdict"]);
    let summary = first_line_of(&value["summary"]);
    match (verdict, summary) {
        (Some(verdict), Some(summary)) => {
            Some(shorten(&format!("{verdict}: {summary}"), MAX_DETAIL_BYTES))
        }
        (Some(verdict), None) => Some(verdict),
        (None, Some(summary)) => Some(summary),
        (None, None) => None,
    }
}

fn agy_response_summary(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    let trimmed = text.trim();
    if trimmed.starts_with('{')
        && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
        && let Some(summary) = agy_structured_summary(&parsed)
    {
        return Some(summary);
    }
    first_line(text)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::DisplayKind::*;
    use super::*;

    fn shown(record: &Value) -> Option<Vec<(DisplayKind, String)>> {
        let lines = format_agent_record(&record.to_string())?;
        Some(lines.into_iter().map(|l| (l.kind, l.text)).collect())
    }

    fn assert_shown(rows: &[(Value, &[(DisplayKind, &str)])]) {
        for (record, expected) in rows {
            let lines = shown(record).unwrap_or_else(|| panic!("not recognized: {record}"));
            let lines: Vec<_> = lines.iter().map(|(k, t)| (*k, t.as_str())).collect();
            assert_eq!(lines, *expected, "{record}");
        }
    }

    fn message(role: &str, content: Value) -> Value {
        json!({"type": role, "message": {"role": role, "content": content}})
    }

    #[test]
    fn claude_records_become_compact_lines() {
        let tool = |name: &str, input: Value| {
            message(
                "assistant",
                json!([{"type": "tool_use", "name": name, "input": input}]),
            )
        };
        let system = |subtype: &str, fields: Value| {
            let mut record = json!({"type": "system", "subtype": subtype, "session_id": "s"});
            let fields = fields.as_object().unwrap().clone();
            record.as_object_mut().unwrap().extend(fields);
            record
        };
        let output = |content: Value, is_error: bool| {
            message(
                "user",
                json!([{"type": "tool_result", "content": content, "is_error": is_error}]),
            )
        };
        assert_shown(&[
            (
                system(
                    "init",
                    json!({"model": "opus", "claude_code_version": "2.1", "tools": ["Bash"]}),
                ),
                &[(Heading, "Session · opus (v2.1)")],
            ),
            (
                json!({"additional_directories": [], "claude_code_version": "2.1", "model": "opus"}),
                &[(Heading, "Session · opus (v2.1)")],
            ),
            (
                json!({"subtype": "init", "claude_code_version": "2.1", "model": "sonnet", "tools": ["Bash"]}),
                &[(Heading, "Session · sonnet (v2.1)")],
            ),
            (
                json!({"subtype": "init", "additional_directories": []}),
                &[(Heading, "Session · claude")],
            ),
            (
                message("assistant", json!([{"type": "image"}])),
                &[(Meta, "content: image")],
            ),
            (
                json!({"type": "system", "subtype": "init", "tools": ["Bash"]}),
                &[(Heading, "Session · claude")],
            ),
            (json!({"type": "rate_limit_event"}), &[]),
            (json!({"type": "user", "isSynthetic": true}), &[]),
            (
                json!({"type": "system", "subtype": "task_started", "task_id": "t"}),
                &[(Meta, "▸ task: ")],
            ),
            (
                json!({"type": "system", "subtype": "task_notification", "task_id": "t"}),
                &[(Meta, "■ task ended")],
            ),
            (
                json!({"type": "result", "is_error": true}),
                &[(Error, "✗ failed")],
            ),
            (
                json!({"type": "result", "is_error": false, "duration_ms": 9}),
                &[(Success, "✓ done · 9ms")],
            ),
            (
                message(
                    "assistant",
                    json!([{"type": "text", "text": "a"}, {"id": 7}, {"type": "text"},
                    {"type": "tool_use", "input": {"command": "ls"}}, 7, {"type": "text", "text": "b"}]),
                ),
                &[
                    (Assistant, "a"),
                    (Meta, "content: unknown"),
                    (ToolUse, "tool(ls)"),
                    (Meta, "content: unknown"),
                    (Assistant, "b"),
                ],
            ),
            (
                message(
                    "user",
                    json!([{"type": "tool_result", "content": "a"}, {"id": 7},
                    {"type": "tool_result", "content": "b"}]),
                ),
                &[
                    (ToolResult, "a"),
                    (Meta, "content: unknown"),
                    (ToolResult, "b"),
                ],
            ),
            (system("thinking_tokens", json!({"tokens": 3})), &[]),
            (system("code_change_published", json!({})), &[]),
            (
                system("compact_boundary", json!({})),
                &[(Meta, "system: compact_boundary")],
            ),
            (
                json!({"type": "rate_limit_event", "rate_limit_info": {"status": "allowed_warning"}}),
                &[],
            ),
            (
                json!({"type": "rate_limit_event", "rate_limit_info": {"status": "rejected"}}),
                &[(Warning, "▲ rate limit rejected")],
            ),
            (
                system("task_started", json!({"description": "Run tests\nmore"})),
                &[(Meta, "▸ task: Run tests")],
            ),
            (
                system(
                    "task_notification",
                    json!({"status": "completed", "summary": "ok␊EOF",
                    "usage": {"duration_ms": 200_000}}),
                ),
                &[(Success, "✓ task completed (3m20s): ok")],
            ),
            (
                system("task_notification", json!({"status": "failed"})),
                &[(Error, "✗ task failed")],
            ),
            (
                system("task_notification", json!({"status": "stopped"})),
                &[(Meta, "■ task stopped")],
            ),
            (
                json!({"type": "tool_progress", "tool_name": "Bash", "elapsed_time_seconds": 30.2}),
                &[(Progress, "Bash (30s)")],
            ),
            (
                message(
                    "assistant",
                    json!([
                        {"type": "thinking", "thinking": ""},
                        {"type": "text", "text": "␊One␊␊␊Two\r\nThree\n"},
                        {"type": "tool_use", "name": "Bash", "input": {"command": "\ncargo test\nls"}},
                    ]),
                ),
                &[
                    (Meta, "◌ thinking…"),
                    (Assistant, "One"),
                    (Assistant, ""),
                    (Assistant, "Two"),
                    (Assistant, "Three"),
                    (ToolUse, "Bash(cargo test)"),
                ],
            ),
            (
                tool("Edit", json!({"file_path": "/a", "old_string": "x"})),
                &[(ToolUse, "Edit(/a)")],
            ),
            (
                tool("Grep", json!({"path": "/a", "pattern": "x.*"})),
                &[(ToolUse, "Grep(x.*)")],
            ),
            (
                tool("Skill", json!({"skill": "pair", "args": "9"})),
                &[(ToolUse, "Skill(pair 9)")],
            ),
            (
                tool("Agent", json!({"description": "Look", "prompt": "p"})),
                &[(ToolUse, "Agent(Look)")],
            ),
            (
                tool("Other", json!({"n": 1, "q": "find"})),
                &[(ToolUse, "Other(find)")],
            ),
            (tool("Other", json!({})), &[(ToolUse, "Other()")]),
            (
                output(json!("a\n\n  b␊c\nd\ne"), false),
                &[
                    (ToolResult, "a"),
                    (ToolResult, "  b"),
                    (ToolResult, "c (+2 more lines)"),
                ],
            ),
            (
                output(
                    json!([{"type": "text", "text": "no"}, {"type": "image"}]),
                    true,
                ),
                &[(ToolError, "no")],
            ),
            (output(json!(""), false), &[(ToolResult, "(no output)")]),
            (
                json!({"type": "user", "isSynthetic": true, "message": {"content": [{"type": "text", "text": "# Skill"}]}}),
                &[],
            ),
            (message("user", json!("go on\nplease")), &[(Meta, "go on")]),
            (
                json!({"type": "result", "subtype": "success", "is_error": false, "num_turns": 4,
                    "duration_ms": 42_000, "total_cost_usd": 0.416, "result": "All done.\nx"}),
                &[
                    (Success, "✓ done · 4 turns · 42s · $0.42"),
                    (Success, "All done."),
                ],
            ),
            (
                json!({"type": "result", "subtype": "error_during_execution", "errors": ["boom"]}),
                &[(Error, "✗ error_during_execution"), (Error, "boom")],
            ),
            (
                json!({"type": "result", "subtype": "success", "is_error": true}),
                &[(Error, "✗ failed")],
            ),
        ]);
    }

    #[test]
    fn codex_records_become_compact_lines() {
        let started = |item: Value| json!({"type": "item.started", "item": item});
        let completed = |item: Value| json!({"type": "item.completed", "item": item});
        let ran = |code: Value, status: &str, output: &str| {
            completed(
                json!({"type": "command_execution", "command": "ls", "exit_code": code,
                "status": status, "aggregated_output": output}),
            )
        };
        assert_shown(&[
            (
                json!({"type": "thread.started", "thread_id": "t"}),
                &[(Heading, "Session · codex")],
            ),
            (
                json!({"type": "thread.started", "model": "g"}),
                &[(Heading, "Session · codex · g")],
            ),
            (
                json!({"type": "thread.started"}),
                &[(Heading, "Session · codex")],
            ),
            (
                json!({"type": "thread.started", "thread_id": "t", "model": "g", "cwd": "/"}),
                &[(Heading, "Session · codex · g")],
            ),
            (json!({"type": "turn.started"}), &[]),
            (json!({"type": "turn.started", "session_id": "s"}), &[]),
            (json!({"type": "turn.failed"}), &[(Error, "✗ turn failed")]),
            (
                started(json!({"type": "command_execution"})),
                &[(ToolUse, "Bash()")],
            ),
            (
                completed(json!({"type": "file_change"})),
                &[(ToolUse, "Edit()")],
            ),
            (
                json!({"type": "item.updated", "item": {"type": "todo_list", "items": []}}),
                &[],
            ),
            (
                json!({"type": "turn.completed"}),
                &[(Success, "✓ turn completed")],
            ),
            (started(json!({"type": "agent_message"})), &[]),
            (
                started(json!({"type": "command_execution", "command": "ls\nx"})),
                &[(ToolUse, "Bash(ls)")],
            ),
            (
                completed(json!({"type": "agent_message", "text": "a␊b"})),
                &[(Assistant, "a"), (Assistant, "b")],
            ),
            (
                completed(json!({"type": "reasoning", "text": "**Plan**\nx"})),
                &[(Meta, "◌ **Plan**")],
            ),
            (
                ran(json!(0), "completed", "a\nb\n"),
                &[(ToolResult, "exit 0"), (ToolResult, "a"), (ToolResult, "b")],
            ),
            (
                ran(json!(0), "completed", "a\nb\nc"),
                &[(ToolResult, "exit 0 (+3 more lines)")],
            ),
            (
                ran(json!(1), "failed", "a\nb\nc"),
                &[
                    (ToolError, "exit 1"),
                    (ToolError, "a"),
                    (ToolError, "b (+1 more line)"),
                ],
            ),
            (ran(json!(null), "declined", ""), &[(ToolError, "declined")]),
            (
                completed(
                    json!({"type": "file_change", "changes": [{"path": "a", "kind": "add"}, {"path": "b"}]}),
                ),
                &[(ToolUse, "Edit(a, b)")],
            ),
            (
                completed(json!({"type": "web_search"})),
                &[(Meta, "item: web_search")],
            ),
            (
                json!({"type": "turn.completed", "usage": {"input_tokens": 9, "output_tokens": 2}}),
                &[(Success, "✓ turn completed · 9 tokens in, 2 out")],
            ),
            (
                json!({"type": "turn.failed", "error": {"message": "x"}}),
                &[(Error, "✗ turn failed: x")],
            ),
            (json!({"type": "error", "message": "x"}), &[(Error, "✗ x")]),
        ]);
    }

    #[test]
    fn antigravity_records_become_compact_lines() {
        let step = |body: Value| json!({"event": "step_update", "step_update": body});
        let result = |body: Value| json!({"event": "result", "result": body});
        assert_shown(&[
            (
                json!({"event": "init", "conversation_id": "c-1"}),
                &[(Heading, "Session · agy")],
            ),
            (
                json!({"event": "init", "init": {"conversation_id": "c-1", "model": "gemini-4-neon"}}),
                &[(Heading, "Session · agy · gemini-4-neon")],
            ),
            (
                step(json!({
                    "state": "ACTIVE",
                    "step_type": "tool",
                    "tool_info": {"name": "read_file", "parameters": {"Path": "/repo/src/lib.rs", "StartLine": 1}},
                    "tool_name": "read_file",
                })),
                &[(ToolUse, "read_file(/repo/src/lib.rs)")],
            ),
            (
                step(json!({
                    "state": "ACTIVE",
                    "step_type": "tool",
                    "tool_name": "run_command",
                    "tool_info": {"parameters": {"CommandLine": "cargo test\necho done"}},
                })),
                &[(ToolUse, "run_command(cargo test)")],
            ),
            (
                step(json!({
                    "state": "DONE",
                    "step_type": "tool",
                    "tool_info": {"name": "read_file", "output": "409 lines, 13228 bytes"},
                })),
                &[(ToolResult, "409 lines, 13228 bytes")],
            ),
            (
                step(json!({
                    "state": "DONE",
                    "step_type": "tool",
                    "tool_info": {"name": "read_file"},
                })),
                &[],
            ),
            (
                step(json!({
                    "state": "ERROR",
                    "step_type": "tool",
                    "tool_info": {"name": "read_file", "error": "permission denied"},
                })),
                &[(ToolError, "permission denied")],
            ),
            (
                step(json!({
                    "state": "DONE",
                    "step_type": "agent_response",
                    "usage": {"input_tokens": 100, "output_tokens": 20},
                })),
                &[],
            ),
            (
                step(json!({
                    "state": "DONE",
                    "step_type": "agent_response",
                    "text": "First line\n\nSecond line",
                })),
                &[
                    (Assistant, "First line"),
                    (Assistant, ""),
                    (Assistant, "Second line"),
                ],
            ),
            (
                step(
                    json!({"state": "DONE", "step_type": "thinking", "thinking": "Checking diff\nmore"}),
                ),
                &[(Meta, "◌ Checking diff")],
            ),
            (
                step(json!({"state": "DONE", "step_type": "finish", "duration_seconds": 0.3})),
                &[],
            ),
            (step(json!({"step": 1})), &[]),
            (
                result(json!({
                    "conversation_id": "c-1",
                    "duration_seconds": 212.02,
                    "num_turns": 1,
                    "status": "SUCCESS",
                    "structured_output": {"verdict": "approve", "summary": "Looks solid.\nMore details"},
                })),
                &[
                    (Success, "✓ done · 1 turns · 3m32s"),
                    (Success, "approve: Looks solid."),
                ],
            ),
            (
                result(json!({
                    "conversation_id": "c-1",
                    "duration_seconds": 42.4,
                    "num_turns": 2,
                    "json_schema": {"type": "object"},
                    "response": r#"{"verdict":"request_changes","summary":"Missing check"}"#,
                })),
                &[
                    (Success, "✓ done · 2 turns · 42s"),
                    (Success, "request_changes: Missing check"),
                ],
            ),
            (
                result(json!({"status": "SUCCESS", "response": "All clear\nNext line"})),
                &[(Success, "✓ done"), (Success, "All clear")],
            ),
            (
                result(json!({"status": "FAILED", "error": "rate limit exceeded", "num_turns": 1})),
                &[
                    (Error, "✗ FAILED · 1 turns"),
                    (Error, "rate limit exceeded"),
                ],
            ),
            (
                result(json!({"status": "SUCCESS", "error": {"code": 429}, "response": "OK"})),
                &[(Error, "✗ failed")],
            ),
            (
                json!({"event": "result", "error": {"details": "quota exceeded"}, "result": {"status": "SUCCESS"}}),
                &[(Error, "✗ failed"), (Error, "quota exceeded")],
            ),
            (result(json!({"usage": {"input_tokens": 9}})), &[]),
            (
                step(json!({
                    "state": "DONE",
                    "step_type": "tool",
                    "tool_info": {"name": "read_file", "error": {"code": 13}, "output": "ignored"},
                })),
                &[(ToolError, "failed")],
            ),
            (
                json!({"event": "error", "error": "auth expired"}),
                &[(Error, "✗ auth expired")],
            ),
            (
                json!({"event": "error", "error": {"code": 429}}),
                &[(Error, "✗ failed")],
            ),
        ]);
    }

    #[test]
    fn other_output_is_not_recognized() {
        for text in [
            "",
            "plain",
            "[1]",
            "{\"type\":\"assistant\",\"message\":{\"content\":[{\"ty",
            r#"{"a":1,"token":"[REDACTED]"}"#,
            r#"{"type":"assistant"}"#,
            r#"{"type":"user","message":7}"#,
            r#"{"type":"system","subtype":"other"}"#,
            r#"{"type":"result","value":1}"#,
            r#"{"type":"error","code":7}"#,
            r#"{"type":"item.completed"}"#,
            r#"{"type":7}"#,
            r#"{"subtype":"init","other":1}"#,
            r#"{"subtype":"init","name":"app"}"#,
            r#"{"type":"app","subtype":"init","claude_code_version":"2.1"}"#,
            r#"{"type":"system","subtype":"task_started","job":7}"#,
            r#"{"type":"system","subtype":"task_notification","job":7}"#,
            r#"{"type":"rate_limit_event","limit":7}"#,
            r#"{"type":"result","subtype":"north","value":7}"#,
            r#"{"type":"thread.started","forum":7}"#,
            r#"{"type":"turn.started","player":7}"#,
            r#"{"type":"turn.completed","player":7}"#,
            r#"{"type":"turn.failed","player":7}"#,
            r#"{"type":"turn.failed","error":{"code":7}}"#,
            r#"{"type":"thread.started","model":"g","forum":7}"#,
            r#"{"type":"item.completed","item":{"type":"agent_message"}}"#,
            r#"{"type":"item.completed","item":{"type":"error","code":7}}"#,
            r#"{"type":"error","message":"x","code":7}"#,
            r#"{"type":"item.updated","sku":123,"stock":2}"#,
            r#"{"type":"item.updated","item":{"type":"book","stock":2}}"#,
            r#"{"type":"item.started","item":{"type":"book","stock":2}}"#,
            r#"{"type":"item.completed","item":{"type":"book","stock":2}}"#,
            r#"{"event":"init","other":1}"#,
            r#"{"event":"step_update","step_update":7}"#,
            r#"{"event":"result","result":7}"#,
            r#"{"event":"result","result":{}}"#,
            r#"{"event":"error","code":7}"#,
            r#"{"event":"error","error":"   "}"#,
            r#"{"event":"error","message":"x","extra":1}"#,
            r#"{"event":"click","x":1}"#,
        ] {
            assert_eq!(format_agent_record(text), None, "{text}");
        }
    }

    #[test]
    fn every_record_is_inert_and_bounded() {
        let hostile = "\u{1b}]52;c;QQ==\u{7}\u{9b}2J\u{202e}é\u{7f}";
        let wide = hostile.repeat(3000);
        let tall = format!("{hostile}\n").repeat(3000);
        let long_lines = format!("{}\n", "é".repeat(900)).repeat(40);
        for text in [hostile, &wide, &tall, &long_lines] {
            for record in [
                message(
                    "assistant",
                    json!([{"type": "text", "text": text}, {"type": "thinking", "thinking": text}]),
                ),
                message(
                    "assistant",
                    json!([{"type": "tool_use", "name": text, "input": {"command": text}}]),
                ),
                message(
                    "assistant",
                    json!([{"type": "tool_use", "name": "Bash", "input": {"command": text}}]),
                ),
                message("user", json!([{"type": "tool_result", "content": text}])),
                message(
                    "user",
                    json!(vec![json!({"type": "tool_result", "content": text}); 30]),
                ),
                json!({"type": "system", "subtype": "init", "model": text, "claude_code_version": text}),
                json!({"type": "system", "subtype": "task_notification", "status": text, "summary": text}),
                json!({"type": "system", "subtype": text, "session_id": "s"}),
                json!({"type": "rate_limit_event", "rate_limit_info": {"status": text}}),
                json!({"type": "result", "subtype": format!("error{text}"), "result": text}),
                json!({"type": "item.completed", "item": {"type": "file_change", "changes": [{"path": text}]}}),
                json!({"type": "item.completed", "item": {"type": "command_execution", "status": text, "aggregated_output": text}}),
                message("assistant", json!([{"type": text}])),
                json!({"type": "error", "message": text}),
                json!({"event": "init", "conversation_id": "c", "model": text}),
                json!({"event": "step_update", "step_update": {"state": "ACTIVE", "step_type": "tool", "tool_info": {"name": text, "parameters": {"Path": text}}}}),
                json!({"event": "step_update", "step_update": {"state": "DONE", "step_type": "tool", "tool_info": {"output": text}}}),
                json!({"event": "result", "result": {"status": text, "error": text, "response": text}}),
                json!({"event": "error", "error": text}),
            ] {
                let lines = shown(&record).unwrap();
                assert!(!lines.is_empty() && lines.len() <= 16);
                assert!(lines.iter().map(|(_, text)| text.len()).sum::<usize>() <= 4096);
                for (kind, text) in &lines {
                    let max = if *kind == Assistant { 1024 } else { 512 };
                    assert!(text.len() <= max, "{kind:?} {}", text.len());
                    assert_eq!(*text, neutralize_controls(text));
                }
            }
        }
        let prose = message(
            "assistant",
            json!([{"type": "text", "text": "a\n".repeat(20)}]),
        );
        let lines = shown(&prose).unwrap();
        assert_eq!(
            (lines.len(), &lines[15]),
            (16, &(Meta, "(+5 more lines)".to_owned()))
        );
    }
}
