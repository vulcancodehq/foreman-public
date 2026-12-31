use foreman_protocol::observability::{CaptureStatus, GenerationRole};
use foreman_protocol::telemetry::ExportHarness;
use foreman_protocol::{DisplayLine, OutputStream};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::docker;
use super::foreman::{FOREMAN, STREAM_SECS, guest};
use crate::child::{Pipe, Source};
use crate::config::RuntimeConfig;
use crate::error::ObserveError;
use crate::host_config::{DockerConfig, DockerContainerSpec, TargetConfig};
use crate::policy::Transcript;
use crate::request::{RecordId, Tail};
use crate::session::{Session, Sink};
use crate::text::{Fields, Lines, Scrubbed, Scrubber, model_id, push_record, word};

/// One line of a transcript. `event` tells why text is missing.
#[derive(Serialize)]
struct TextRecord<'a> {
    stream: &'a str,
    text: Option<String>,
    event: Option<&'static str>,
}

fn push_text(out: &mut Vec<u8>, stream: &str, lines: Vec<Scrubbed>) {
    for line in lines {
        let (text, event) = match line {
            Scrubbed::Text(text) => (Some(text), None),
            Scrubbed::Withheld(why) => (None, Some(why)),
        };
        push_record(
            out,
            &TextRecord {
                stream,
                text,
                event,
            },
        );
    }
}

struct Text {
    stdout: Scrubber,
    stderr: Scrubber,
}

impl Text {
    fn new() -> Self {
        Self {
            stdout: Scrubber::new(OutputStream::Stdout),
            stderr: Scrubber::new(OutputStream::Stderr),
        }
    }
}

impl Sink for Text {
    fn accept(&mut self, pipe: Pipe, bytes: &[u8], out: &mut Vec<u8>) -> Result<(), ObserveError> {
        match pipe {
            Pipe::Stdout => push_text(out, "stdout", self.stdout.push(bytes)),
            Pipe::Stderr => push_text(out, "stderr", self.stderr.push(bytes)),
        }
        Ok(())
    }

    fn finish(&mut self, out: &mut Vec<u8>) {
        push_text(out, "stdout", self.stdout.finish());
        push_text(out, "stderr", self.stderr.finish());
    }
}

pub(super) fn docker_logs(
    config: &RuntimeConfig,
    docker: &DockerConfig,
    session: &mut Session<'_>,
    container: &DockerContainerSpec,
    tail: Tail,
) -> Result<(), ObserveError> {
    let id = docker::resolve(config, docker, session, container)?;
    let tail = tail.get().to_string();
    let args = [
        "logs",
        "--follow",
        "--timestamps",
        "--tail",
        &tail,
        "--",
        &id,
    ]
    .map(str::to_owned);
    let source = Source::spawn(config, &config.tools.docker, &args, None)?;
    let transcript = Transcript::Docker(&container.name);
    session.relay(source, &mut Text::new(), Some(transcript))
}

pub(super) fn unit_logs(
    config: &RuntimeConfig,
    session: &mut Session<'_>,
    unit: &str,
    tail: Tail,
) -> Result<(), ObserveError> {
    let tail = tail.get().to_string();
    let args = [
        "--no-pager",
        "--output=short-iso",
        "--follow",
        "-n",
        &tail,
        "-u",
        unit,
    ]
    .map(str::to_owned);
    let source = Source::spawn(config, &config.tools.journalctl, &args, None)?;
    session.relay(source, &mut Text::new(), Some(Transcript::Unit(unit)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LaneStream {
    Stdout,
    Stderr,
    Meta,
}

/// The shown parts of a stored lane log record.
#[derive(Serialize, Deserialize)]
struct LaneRecord {
    r#gen: u32,
    seq: u64,
    ts_ms: i64,
    stream: LaneStream,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    event: Option<String>,
    #[serde(default)]
    capture_status: Option<CaptureStatus>,
    #[serde(skip_deserializing, skip_serializing_if = "Vec::is_empty")]
    display: Vec<DisplayLine>,
    #[serde(skip_deserializing, flatten)]
    generation: Option<Generation>,
}

/// Who runs a generation, which only its `generation_start` record tells.
#[derive(Serialize)]
struct Generation {
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<GenerationRole>,
    #[serde(skip_serializing_if = "Option::is_none")]
    harness: Option<ExportHarness>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
}

impl Generation {
    /// Leaves out unknown values, so that they never cost the whole record.
    fn read(line: &[u8]) -> Option<Self> {
        let value: Value = serde_json::from_slice(line).ok()?;
        let start = Fields(&value);
        Some(Self {
            role: start.variant("role"),
            harness: start.variant("harness"),
            model: start.text("model").and_then(model_id),
        })
    }
}

/// Lane records on stdout, and the messages of the `foreman` command itself on stderr.
struct Lane {
    records: Lines,
    stdout: Scrubber,
    stderr: Scrubber,
    command: Scrubber,
}

impl Lane {
    fn new() -> Self {
        Self {
            records: Lines::default(),
            stdout: Scrubber::new(OutputStream::Stdout),
            stderr: Scrubber::new(OutputStream::Stderr),
            command: Scrubber::new(OutputStream::Stderr),
        }
    }
}

fn project(line: &[u8], stdout: &mut Scrubber, stderr: &mut Scrubber) -> Option<LaneRecord> {
    let mut record: LaneRecord = serde_json::from_slice(line).ok()?;
    match record.stream {
        LaneStream::Stdout => {
            let output = stdout.scrub_agent_output(record.text.as_deref()?);
            record.text = output.text;
            record.event = output.event;
            record.display = output.display;
        }
        LaneStream::Stderr => {
            record.text = stderr.scrub_whole(record.text.as_deref()?);
            record.event = record.text.is_none().then(|| "text_withheld".to_owned());
        }
        LaneStream::Meta => {
            record.text = None;
            let event = word(record.event.as_deref()?)?;
            if event == "generation_start" {
                record.generation = Generation::read(line);
            }
            record.event = Some(event);
            return Some(record);
        }
    }
    record.capture_status = None;
    Some(record)
}

impl Sink for Lane {
    fn accept(&mut self, pipe: Pipe, bytes: &[u8], out: &mut Vec<u8>) -> Result<(), ObserveError> {
        if pipe == Pipe::Stderr {
            push_text(out, "command", self.command.push(bytes));
            return Ok(());
        }
        let (stdout, stderr) = (&mut self.stdout, &mut self.stderr);
        self.records.push(bytes, |line| {
            if let Some(record) = project(line, stdout, stderr) {
                push_record(out, &record);
            }
        });
        Ok(())
    }

    fn finish(&mut self, out: &mut Vec<u8>) {
        push_text(out, "command", self.command.finish());
    }
}

pub(super) fn lane(
    config: &RuntimeConfig,
    target: &TargetConfig,
    session: &mut Session<'_>,
    attempt_id: &RecordId,
) -> Result<(), ObserveError> {
    let args = [
        "logs",
        "lane",
        attempt_id.as_str(),
        "--repo",
        target.repo.as_str(),
        "--json",
        "--follow",
    ];
    let source = guest(config, target, STREAM_SECS, FOREMAN, &args)?;
    let transcript = Transcript::Lane(&target.name);
    session.relay(source, &mut Lane::new(), Some(transcript))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn shown(lines: &[Value]) -> Vec<Value> {
        let (mut lane, mut out) = (Lane::new(), Vec::new());
        for line in lines {
            let line = format!("{line}\n");
            lane.accept(Pipe::Stdout, line.as_bytes(), &mut out)
                .unwrap();
        }
        let lines = out.split_inclusive(|&byte| byte == b'\n');
        lines
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect()
    }

    fn record(stream: &str, body: Value) -> Value {
        let mut record = json!({"v": 1, "gen": 2, "seq": 5, "ts_ms": 9, "stream": stream});
        let fields = body.as_object().unwrap().clone();
        record.as_object_mut().unwrap().extend(fields);
        record
    }

    #[test]
    fn a_lane_record_is_parsed_whole_then_scrubbed_then_cut() {
        let long = format!("{}\u{1b}]52;c;QQ==\u{7}", "a ".repeat(5000));
        let records = shown(&[
            record("stdout", json!({"text": long, "workspace": "/srv/x"})),
            record(
                "stderr",
                json!({"text": "\u{1b}[2J\u{202e} ghp_abcdefghijklmnopqrstuv"}),
            ),
            record(
                "meta",
                json!({"event": "generation_end", "capture_status": "complete", "model": "m"}),
            ),
        ]);
        let text = records[0]["text"].as_str().unwrap();
        assert_eq!(text.len(), 4096);
        assert_eq!(records[1]["text"], "␛[2J\u{fffd} [REDACTED]");
        assert_eq!(
            records[2],
            json!({"gen": 2, "seq": 5, "ts_ms": 9, "stream": "meta", "text": null,
                "event": "generation_end", "capture_status": "complete"})
        );
        assert_eq!(records[0].as_object().unwrap().len(), 7);
    }

    #[test]
    fn only_the_start_of_a_generation_tells_who_runs_it() {
        let shown_facts = |stream: &str, event: &str, facts: &Value| {
            let mut body = json!({"text": "x", "event": event});
            let facts = facts.as_object().unwrap().clone();
            body.as_object_mut().unwrap().extend(facts);
            let [shown] = &shown(&[record(stream, body)])[..] else {
                panic!("not one record: {stream} {event}");
            };
            let mut shown = shown.as_object().unwrap().clone();
            shown.retain(|key, _| ["role", "harness", "model", "effort"].contains(&key.as_str()));
            Value::Object(shown)
        };
        let facts = |model: &str| json!({"role": "designer", "harness": "codex", "model": model});
        for model in ["opus", "@preset/deepseek-only", "qwen/qwen3:free"] {
            let mut sent = facts(model);
            sent["effort"] = json!("high");
            assert_eq!(shown_facts("meta", "generation_start", &sent), facts(model));
        }
        let token = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        for unknown in [
            json!({"role": "judge", "harness": "from_the_future", "model": token}),
            json!({"role": 7, "harness": ["codex"], "model": {"a": 1}}),
            json!({"role": null, "harness": null, "model": "two words"}),
        ] {
            let shown = shown_facts("meta", "generation_start", &unknown);
            assert_eq!(shown, json!({}), "{unknown}");
        }
        for (stream, event) in [
            ("stdout", "generation_start"),
            ("stderr", "generation_start"),
            ("meta", "generation_end"),
        ] {
            let shown = shown_facts(stream, event, &facts("opus"));
            assert_eq!(shown, json!({}), "{stream} {event}");
        }
    }

    #[test]
    fn a_key_split_between_lane_records_is_withheld() {
        let text = |text: &str| record("stdout", json!({"text": text}));
        let records = shown(&[
            text(concat!("-----BE", "GIN PRIVATE KEY-----")),
            text("MIIsecret"),
            text("-----END PRIVATE KEY-----"),
            text("two\nlines"),
        ]);
        let texts: Vec<_> = records.iter().map(|record| &record["text"]).collect();
        assert_eq!(texts[0], "[REDACTED_PEM_BLOCK]");
        assert_eq!((texts[1], texts[2]), (&Value::Null, &Value::Null));
        assert_eq!(records[1]["event"], "text_withheld");
        assert_eq!(texts[3], "two␊lines");
    }

    #[test]
    fn an_agent_record_is_redacted_whole_and_then_formatted() {
        let token = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        let agent = |content: Value| {
            json!({"type": "assistant", "message": {"content": content}}).to_string()
        };
        let filler = "word ".repeat(1200);
        let init = json!({"type": "system", "subtype": "init", "model": "opus",
            "tools": vec!["Bash"; 2000], "zz": token});
        let output = json!({"type": "user", "message": {"content": [{"type": "tool_result",
            "content": format!("\u{1b}[2J {token}\nb\nc\nd\n{filler}")}]}});
        let used = json!([{"type": "text", "text": "a\nb"},
            {"type": "tool_use", "name": "Bash", "input": {"aa": filler,
                "command": format!("curl -H 'X: {token}'")}}]);
        let spoofed = json!([{"kind": "error", "text": "\u{1b}[2J"}]);
        let key = concat!("-----BE", "GIN PRIVATE KEY-----\nMIIsecret");
        let records = shown(&[
            record("stdout", json!({"text": init.to_string()})),
            record("stdout", json!({"text": agent(used)})),
            record("stdout", json!({"text": output.to_string()})),
            record(
                "stdout",
                json!({"text": json!({"type": "turn.started"}).to_string()}),
            ),
            record("stdout", json!({"text": "plain", "display": spoofed})),
            record("stderr", json!({"text": "plain", "display": spoofed})),
            record(
                "meta",
                json!({"event": "generation_end", "display": spoofed}),
            ),
            record(
                "stdout",
                json!({"text": agent(json!([{"type": "text", "text": key}]))}),
            ),
            record(
                "stdout",
                json!({"text": agent(json!([{"type": "text", "text": "MIImore"}]))}),
            ),
        ]);
        let line = |kind: &str, text: &str| json!({"kind": kind, "text": text});
        assert_eq!(
            records[0]["display"],
            json!([line("heading", "Session · opus")])
        );
        assert_eq!(
            records[1]["display"],
            json!([
                line("assistant", "a"),
                line("assistant", "b"),
                line("tool_use", "Bash(curl -H 'X: [REDACTED]')"),
            ])
        );
        assert_eq!(
            records[2]["display"],
            json!([
                line("tool_result", "␛[2J [REDACTED]"),
                line("tool_result", "b"),
                line("tool_result", "c (+2 more lines)"),
            ])
        );
        for silent in &records[..4] {
            assert_eq!(
                (&silent["text"], &silent["event"]),
                (&Value::Null, &Value::Null)
            );
        }
        for plain in &records[3..] {
            assert!(plain.get("display").is_none(), "{plain}");
        }
        assert_eq!(records[7]["text"], "[REDACTED_PEM_BLOCK]");
        assert_eq!(records[8]["event"], "text_withheld");
        let all = serde_json::to_string(&records).unwrap();
        assert!(!all.contains("ghp_") && !all.contains("MII"), "{all}");
    }

    #[test]
    fn malformed_lane_records_are_dropped() {
        let refused = [
            json!({"gen": 2}),
            record("other", json!({"text": "x"})),
            record("stdout", json!({"event": "x"})),
            record("meta", json!({"event": "free text"})),
            record("stdout", json!({"text": 7})),
        ];
        assert_eq!(shown(&refused), Vec::<Value>::new());
    }
}
