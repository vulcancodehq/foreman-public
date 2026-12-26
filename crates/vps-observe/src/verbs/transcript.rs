use foreman_protocol::OutputStream;
use foreman_protocol::observability::CaptureStatus;
use serde::{Deserialize, Serialize};

use super::docker;
use super::foreman::{FOREMAN, REPO, STREAM_SECS, guest};
use crate::child::{Pipe, Source};
use crate::config::RuntimeConfig;
use crate::error::ObserveError;
use crate::policy::Transcript;
use crate::request::{AttemptId, Container, LogUnit, Tail};
use crate::session::{Session, Sink};
use crate::text::{Lines, Scrubbed, Scrubber, push_record, word};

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
    session: &mut Session<'_>,
    container: Container,
    tail: Tail,
) -> Result<(), ObserveError> {
    let id = docker::resolve(config, session, container)?;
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
    let transcript = Transcript::Docker(container);
    session.relay(source, &mut Text::new(), Some(transcript))
}

pub(super) fn unit_logs(
    config: &RuntimeConfig,
    session: &mut Session<'_>,
    unit: LogUnit,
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
        unit.into(),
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
    let scrubber = match record.stream {
        LaneStream::Stdout => stdout,
        LaneStream::Stderr => stderr,
        LaneStream::Meta => {
            record.text = None;
            record.event = Some(word(record.event.as_deref()?)?);
            return Some(record);
        }
    };
    record.text = scrubber.scrub_whole(record.text.as_deref()?);
    record.event = record.text.is_none().then(|| "text_withheld".to_owned());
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
    session: &mut Session<'_>,
    attempt_id: &AttemptId,
) -> Result<(), ObserveError> {
    let args = [
        "logs",
        "lane",
        attempt_id.as_str(),
        "--repo",
        REPO,
        "--json",
        "--follow",
    ];
    let source = guest(config, STREAM_SECS, FOREMAN, &args)?;
    session.relay(source, &mut Lane::new(), Some(Transcript::Lane))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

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
    fn a_key_split_between_lane_records_is_withheld() {
        let text = |text: &str| record("stdout", json!({"text": text}));
        let records = shown(&[
            text("-----BEGIN PRIVATE KEY-----"),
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
