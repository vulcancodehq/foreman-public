use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;

use foreman_protocol::observability::{
    CaptureStatus, ERR_PAGE_TOO_SMALL, ResponseBudget, TranscriptMode, TranscriptPage,
    TranscriptRange, TranscriptStatus, decode_cursor, encode_cursor,
};
use foreman_protocol::{ERR_INTERNAL, ERR_INVALID_PARAMS, RpcError};
use nix::sys::stat::FileStat;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::dir::{TranscriptDir, complete_len, file_size};

const DEFAULT_LINES: u32 = 200;
const MAX_LINES: u32 = 2_000;
const DEFAULT_BYTES: usize = 256 * 1024;

/// A position in one file. The records up to `committed_len` were complete when the traversal
/// started, and it ends there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Cursor {
    file_rev: (libc::dev_t, libc::ino_t),
    committed_len: u64,
    byte_offset: u64,
}

#[derive(Debug, Clone, Copy)]
enum Start {
    Head,
    Tail,
    After(Cursor),
}

/// A validated request for one page of a transcript.
#[derive(Debug, Clone, Copy)]
pub struct TranscriptQuery {
    start: Start,
    max_lines: usize,
    max_bytes: usize,
    budget: ResponseBudget,
}

fn invalid(message: impl Into<String>) -> RpcError {
    RpcError::new(ERR_INVALID_PARAMS, message)
}

impl TranscriptQuery {
    pub fn new(range: TranscriptRange, server_max: usize) -> Result<Self, RpcError> {
        let budget = ResponseBudget::new(range.max_response_bytes, server_max)?;
        let start = match (range.mode, range.cursor) {
            (TranscriptMode::Head, None) => Start::Head,
            (TranscriptMode::Tail, None) => Start::Tail,
            (TranscriptMode::After, Some(cursor)) => {
                let cursor: Cursor = decode_cursor(&cursor)?;
                if cursor.byte_offset > cursor.committed_len {
                    return Err(invalid("invalid cursor"));
                }
                Start::After(cursor)
            }
            _ => {
                return Err(invalid(
                    "`after` needs a cursor, and only `after` takes one",
                ));
            }
        };
        let max_lines = range.max_lines.unwrap_or(DEFAULT_LINES);
        if !(1..=MAX_LINES).contains(&max_lines) {
            return Err(invalid(format!("max_lines not in 1-{MAX_LINES}")));
        }
        let default_bytes = DEFAULT_BYTES.min(budget.bytes() / 2);
        let max_bytes = range.max_bytes.unwrap_or(default_bytes);
        if max_bytes == 0 {
            return Err(invalid("max_bytes must be at least 1"));
        }
        Ok(Self {
            start,
            max_lines: max_lines as usize,
            max_bytes: max_bytes.min(budget.bytes()),
            budget,
        })
    }
}

/// Whole records from `start` up to `end`.
struct Window {
    lines: Vec<String>,
    /// Where each line ends in the file.
    ends: Vec<u64>,
    start: u64,
}

impl TranscriptDir {
    /// Reads one page. `capture_status` is what the owner's database says about the transcript.
    pub fn read_page(
        &self,
        id: Uuid,
        capture_status: CaptureStatus,
        query: &TranscriptQuery,
    ) -> Result<Value, RpcError> {
        let without_records = |status| {
            query.budget.fit(0, |_| {
                Ok(TranscriptPage {
                    status,
                    capture_status,
                    lines: Vec::new(),
                    has_more: false,
                    next_cursor: None,
                })
            })
        };
        if capture_status == CaptureStatus::Pruned {
            return without_records(TranscriptStatus::Pruned);
        }
        let Some((file, stat)) = self.open_read(id).map_err(unreadable)? else {
            return without_records(TranscriptStatus::Unavailable);
        };
        let Some(from) = resolve(query.start, &file, &stat).map_err(unreadable)? else {
            return without_records(TranscriptStatus::StaleCursor);
        };
        let tail = matches!(query.start, Start::Tail);
        let window = if tail {
            window_before(&file, from.committed_len, query)
        } else {
            window_after(&file, from, query)
        };
        let Window { lines, ends, start } = window
            .map_err(unreadable)?
            .ok_or_else(|| RpcError::new(ERR_PAGE_TOO_SMALL, "max_bytes too small"))?;
        query.budget.fit(lines.len(), |count| {
            let (lines, byte_offset) = if tail {
                (&lines[lines.len() - count..], from.committed_len)
            } else {
                let end = count.checked_sub(1).map_or(start, |last| ends[last]);
                (&lines[..count], end)
            };
            let has_more = byte_offset < from.committed_len;
            Ok(TranscriptPage {
                status: if has_more {
                    TranscriptStatus::Ok
                } else {
                    TranscriptStatus::Eof
                },
                capture_status,
                lines: lines.to_vec(),
                has_more,
                next_cursor: Some(encode_cursor(&Cursor {
                    byte_offset,
                    ..from
                })?),
            })
        })
    }
}

/// Reads one page for a founder. `find_status` returns what the owner's database says about the
/// transcript, or `None` for an unknown owner. A sweep records a removal before it removes the
/// file, so a missing file is looked up again.
#[cfg(feature = "async-server")]
pub async fn read_transcript<F>(
    dir: &std::sync::Arc<TranscriptDir>,
    (owner_id, range): (&str, TranscriptRange),
    server_max: usize,
    find_status: impl Fn() -> F,
) -> Result<Value, RpcError>
where
    F: Future<Output = Result<Option<CaptureStatus>, RpcError>>,
{
    let query = TranscriptQuery::new(range, server_max)?;
    let id = super::canonical_transcript_id(owner_id)
        .ok_or_else(|| invalid("the ID must be a canonical UUID"))?;
    let not_found = || RpcError::new(foreman_protocol::ERR_NOT_FOUND, "ID not found");
    let read = async |capture_status| {
        let dir = std::sync::Arc::clone(dir);
        tokio::task::spawn_blocking(move || dir.read_page(id, capture_status, &query))
            .await
            .map_err(|error| RpcError::new(ERR_INTERNAL, error.to_string()))?
    };
    let page = read(find_status().await?.ok_or_else(not_found)?).await?;
    if page["status"] != TranscriptStatus::Unavailable.as_str() {
        return Ok(page);
    }
    match find_status().await?.ok_or_else(not_found)? {
        CaptureStatus::Pruned => read(CaptureStatus::Pruned).await,
        _ => Ok(page),
    }
}

fn unreadable(error: io::Error) -> RpcError {
    RpcError::new(ERR_INTERNAL, format!("cannot read the transcript: {error}"))
}

/// Finds where the page starts, or `None` if the cursor does not belong to this file any more. A
/// traversal that reached its end continues with the records written since.
fn resolve(start: Start, file: &File, stat: &FileStat) -> io::Result<Option<Cursor>> {
    let file_rev = (stat.st_dev, stat.st_ino);
    let committed_len = complete_len(file, file_size(stat))?;
    let current = Cursor {
        file_rev,
        committed_len,
        byte_offset: 0,
    };
    let Start::After(cursor) = start else {
        return Ok(Some(current));
    };
    if cursor.file_rev != file_rev
        || cursor.committed_len > committed_len
        || !follows_newline(file, cursor.byte_offset)?
        || !follows_newline(file, cursor.committed_len)?
    {
        return Ok(None);
    }
    Ok(Some(if cursor.byte_offset == cursor.committed_len {
        Cursor {
            byte_offset: cursor.byte_offset,
            ..current
        }
    } else {
        cursor
    }))
}

fn follows_newline(file: &File, offset: u64) -> io::Result<bool> {
    let Some(before) = offset.checked_sub(1) else {
        return Ok(true);
    };
    let mut byte = [0];
    file.read_exact_at(&mut byte, before)?;
    Ok(byte == *b"\n")
}

fn read_range(file: &File, start: u64, end: u64) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; (end - start) as usize];
    file.read_exact_at(&mut bytes, start)?;
    Ok(bytes)
}

/// Splits `bytes`, which start at `start` and end with a newline.
fn split_lines(bytes: &[u8], start: u64) -> Window {
    let mut window = Window {
        lines: Vec::new(),
        ends: Vec::new(),
        start,
    };
    let mut at = start;
    for line in bytes.split_inclusive(|&b| b == b'\n') {
        at += line.len() as u64;
        window.ends.push(at);
        let text = line.strip_suffix(b"\n").unwrap_or(line);
        window
            .lines
            .push(String::from_utf8_lossy(text).into_owned());
    }
    window
}

/// Returns `None` when there is a next record but it does not fit `max_bytes`.
fn window_after(file: &File, from: Cursor, query: &TranscriptQuery) -> io::Result<Option<Window>> {
    let limit = from.byte_offset.saturating_add(query.max_bytes as u64);
    let end = limit.min(from.committed_len);
    let mut bytes = read_range(file, from.byte_offset, end)?;
    let complete = bytes
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |at| at + 1);
    if complete == 0 && !bytes.is_empty() {
        return Ok(None);
    }
    bytes.truncate(complete);
    let mut window = split_lines(&bytes, from.byte_offset);
    window.lines.truncate(query.max_lines);
    window.ends.truncate(query.max_lines);
    Ok(Some(window))
}

/// Returns `None` when there is a last record but it does not fit `max_bytes`.
fn window_before(file: &File, end: u64, query: &TranscriptQuery) -> io::Result<Option<Window>> {
    let first = end.saturating_sub(query.max_bytes as u64);
    let before = first.saturating_sub(1);
    let bytes = read_range(file, before, end)?;
    let skipped = if first == 0 {
        0
    } else {
        bytes
            .iter()
            .position(|&b| b == b'\n')
            .map_or(bytes.len(), |at| at + 1)
    };
    if skipped == bytes.len() && !bytes.is_empty() {
        return Ok(None);
    }
    let mut window = split_lines(&bytes[skipped..], before + skipped as u64);
    let surplus = window.lines.len().saturating_sub(query.max_lines);
    window.lines.drain(..surplus);
    window.ends.drain(..surplus);
    Ok(Some(window))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use foreman_protocol::RpcResponse;
    use foreman_protocol::observability::MIN_OBSERVABILITY_RESPONSE_BYTES;
    use tempfile::TempDir;

    use super::*;

    const ID: Uuid = Uuid::from_u128(9);
    const SERVER_MAX: usize = 960 * 1024;

    struct Fixture {
        dir: TranscriptDir,
        path: PathBuf,
        _tmp: TempDir,
    }

    impl Fixture {
        fn with(content: &str) -> Self {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path().join("transcripts");
            let dir = TranscriptDir::new(root.clone());
            dir.open(ID).unwrap().append(content.as_bytes()).unwrap();
            Self {
                dir,
                path: root.join(format!("{ID}.jsonl")),
                _tmp: tmp,
            }
        }

        fn page(&self, range: TranscriptRange) -> Result<TranscriptPage, RpcError> {
            let budget = range.max_response_bytes.unwrap_or(SERVER_MAX);
            let query = TranscriptQuery::new(range, SERVER_MAX)?;
            let result = self.dir.read_page(ID, CaptureStatus::Active, &query)?;
            let response = RpcResponse::ok(Uuid::new_v4(), result.clone());
            assert!(serde_json::to_vec(&response).unwrap().len() <= budget);
            Ok(serde_json::from_value(result).unwrap())
        }

        /// Follows the cursors to the end of the traversal.
        fn traverse(&self, first: TranscriptRange) -> Vec<String> {
            let mut lines = Vec::new();
            let mut range = first;
            loop {
                let page = self.page(range.clone()).unwrap();
                assert!(!page.lines.is_empty());
                assert_eq!(page.has_more, page.status == TranscriptStatus::Ok);
                lines.extend(page.lines);
                if !page.has_more {
                    return lines;
                }
                range = after(&range, page.next_cursor);
            }
        }
    }

    fn range(mode: TranscriptMode) -> TranscriptRange {
        TranscriptRange {
            mode,
            cursor: None,
            max_lines: None,
            max_bytes: None,
            max_response_bytes: None,
        }
    }

    fn after(limits: &TranscriptRange, cursor: Option<String>) -> TranscriptRange {
        TranscriptRange {
            mode: TranscriptMode::After,
            cursor,
            ..limits.clone()
        }
    }

    fn records(count: usize) -> Vec<String> {
        (0..count)
            .map(|n| format!("{{\"n\":{n},\"text\":\"{}\"}}", "日本é😀\\t".repeat(n % 7)))
            .collect()
    }

    #[test]
    fn traversal_returns_every_record_once_within_any_limit() {
        let records = records(300);
        let fixture = Fixture::with(&(records.join("\n") + "\n"));
        for (max_lines, max_bytes, max_response_bytes) in [
            (None, None, None),
            (Some(1), None, None),
            (Some(7), Some(200), None),
            (None, Some(161), None),
            (Some(2_000), None, Some(32 * 1024)),
            (Some(2_000), Some(4096), Some(700)),
        ] {
            let limits = TranscriptRange {
                max_lines,
                max_bytes,
                max_response_bytes,
                ..range(TranscriptMode::Head)
            };
            assert_eq!(fixture.traverse(limits), records);
        }
    }

    #[test]
    fn a_tail_holds_the_newest_records_in_order_and_continues_with_later_ones() {
        let records = records(300);
        let fixture = Fixture::with(&(records.join("\n") + "\n"));
        for (max_lines, max_bytes, max_response_bytes, expected) in [
            (Some(5), None, None, Some(5)),
            (Some(2_000), Some(1 << 20), None, Some(300)),
            (Some(2_000), Some(500), None, None),
            (Some(2_000), None, Some(1024), None),
        ] {
            let limits = TranscriptRange {
                max_lines,
                max_bytes,
                max_response_bytes,
                ..range(TranscriptMode::Tail)
            };
            let page = fixture.page(limits).unwrap();
            let count = page.lines.len();
            assert!(count > 0 && expected.is_none_or(|expected| expected == count));
            assert_eq!(page.lines, records[300 - count..]);
            assert_eq!((page.status, page.has_more), (TranscriptStatus::Eof, false));
        }
        let limits = range(TranscriptMode::Tail);
        let end = fixture.page(limits.clone()).unwrap().next_cursor;
        let idle = fixture.page(after(&limits, end.clone())).unwrap();
        assert_eq!((idle.status, idle.lines.len()), (TranscriptStatus::Eof, 0));
        fixture.dir.open(ID).unwrap().append(b"later\n").unwrap();
        let later = fixture.page(after(&limits, end)).unwrap();
        assert_eq!(later.lines, ["later"]);
    }

    #[test]
    fn a_traversal_ends_where_the_transcript_ended_when_it_started() {
        let fixture = Fixture::with("one\ntwo\n");
        let limits = TranscriptRange {
            max_lines: Some(1),
            ..range(TranscriptMode::Head)
        };
        let first = fixture.page(limits.clone()).unwrap();
        fixture.dir.open(ID).unwrap().append(b"three\n").unwrap();
        let mut torn = fs::read(&fixture.path).unwrap();
        torn.extend_from_slice(b"{\"unfinished");
        fs::write(&fixture.path, torn).unwrap();
        let second = fixture.page(after(&limits, first.next_cursor)).unwrap();
        assert_eq!((second.lines, second.has_more), (vec!["two".into()], false));
        let third = fixture.page(after(&limits, second.next_cursor)).unwrap();
        assert_eq!((third.lines, third.has_more), (vec!["three".into()], false));
    }

    #[test]
    fn a_cursor_of_a_replaced_or_cut_transcript_is_stale() {
        type Change = fn(&Fixture);
        let changes: [(&str, Change); 4] = [
            ("replaced", |fixture| {
                let new = fixture.path.with_extension("new");
                fs::write(&new, "one\ntwo\nthree\n").unwrap();
                fs::set_permissions(&new, fs::metadata(&fixture.path).unwrap().permissions())
                    .unwrap();
                fs::rename(new, &fixture.path).unwrap();
            }),
            ("cut below the offset", |fixture| {
                fs::write(&fixture.path, "").unwrap();
            }),
            ("cut below the end", |fixture| {
                fs::write(&fixture.path, "one\ntwo\n").unwrap();
            }),
            ("rewritten", |fixture| {
                fs::write(&fixture.path, "a longer first record\nand more\n").unwrap();
            }),
        ];
        for (kind, change) in changes {
            let fixture = Fixture::with("one\ntwo\nthree\n");
            let limits = TranscriptRange {
                max_lines: Some(1),
                ..range(TranscriptMode::Head)
            };
            let cursor = fixture.page(limits.clone()).unwrap().next_cursor;
            change(&fixture);
            let page = fixture.page(after(&limits, cursor)).unwrap();
            assert_eq!(page.status, TranscriptStatus::StaleCursor, "{kind}");
            assert!(page.lines.is_empty() && page.next_cursor.is_none());
        }
    }

    #[test]
    fn a_record_that_fits_no_page_is_refused_within_the_smallest_budget() {
        let fixture = Fixture::with(&format!("{}\n", "x".repeat(300)));
        for mode in [TranscriptMode::Head, TranscriptMode::Tail] {
            for (max_bytes, max_response_bytes) in [
                (Some(1), None),
                (Some(300), None),
                (None, Some(MIN_OBSERVABILITY_RESPONSE_BYTES)),
                (Some(301), Some(400)),
            ] {
                let error = fixture
                    .page(TranscriptRange {
                        max_bytes,
                        max_response_bytes,
                        ..range(mode)
                    })
                    .unwrap_err();
                assert_eq!(error.code, ERR_PAGE_TOO_SMALL);
                let frame = serde_json::to_vec(&RpcResponse::err(Uuid::new_v4(), error)).unwrap();
                assert!(frame.len() <= MIN_OBSERVABILITY_RESPONSE_BYTES);
            }
            let page = fixture
                .page(TranscriptRange {
                    max_bytes: Some(301),
                    ..range(mode)
                })
                .unwrap();
            assert_eq!(page.lines.len(), 1);
        }
    }

    #[test]
    fn missing_pruned_and_empty_transcripts_are_told_apart() {
        let fixture = Fixture::with("");
        let query = TranscriptQuery::new(range(TranscriptMode::Head), SERVER_MAX).unwrap();
        for (id, capture_status, expected) in [
            (ID, CaptureStatus::Active, TranscriptStatus::Eof),
            (ID, CaptureStatus::Pruned, TranscriptStatus::Pruned),
            (
                Uuid::nil(),
                CaptureStatus::Complete,
                TranscriptStatus::Unavailable,
            ),
        ] {
            let page = fixture.dir.read_page(id, capture_status, &query).unwrap();
            assert_eq!(page["status"], expected.as_str());
        }
    }

    #[test]
    fn malformed_ranges_are_refused() {
        let forged = |committed_len, byte_offset| {
            encode_cursor(&Cursor {
                file_rev: (0, 0),
                committed_len,
                byte_offset,
            })
            .ok()
        };
        let head = range(TranscriptMode::Head);
        let tail = range(TranscriptMode::Tail);
        for refused in [
            after(&head, None),
            after(&head, Some("junk".into())),
            after(&head, forged(1, 2)),
            TranscriptRange {
                cursor: forged(2, 1),
                ..tail
            },
            TranscriptRange {
                max_lines: Some(0),
                ..head.clone()
            },
            TranscriptRange {
                max_lines: Some(MAX_LINES + 1),
                ..head.clone()
            },
            TranscriptRange {
                max_bytes: Some(0),
                ..head.clone()
            },
            TranscriptRange {
                max_response_bytes: Some(MIN_OBSERVABILITY_RESPONSE_BYTES - 1),
                ..head
            },
        ] {
            let error = TranscriptQuery::new(refused, SERVER_MAX).unwrap_err();
            assert_eq!(error.code, ERR_INVALID_PARAMS);
        }
    }

    #[cfg(feature = "async-server")]
    #[tokio::test]
    async fn a_transcript_pruned_while_it_is_read_is_reported_as_pruned() {
        use std::cell::Cell;
        use std::sync::Arc;

        let tmp = TempDir::new().unwrap();
        let dir = Arc::new(TranscriptDir::new(tmp.path().join("transcripts")));
        for (second, expected) in [
            (CaptureStatus::Pruned, TranscriptStatus::Pruned),
            (CaptureStatus::Complete, TranscriptStatus::Unavailable),
        ] {
            let next = Cell::new(CaptureStatus::Complete);
            let find_status = async || Ok(Some(next.replace(second)));
            let id = ID.to_string();
            let wanted = (id.as_str(), range(TranscriptMode::Head));
            let page = read_transcript(&dir, wanted, SERVER_MAX, find_status).await;
            assert_eq!(page.unwrap()["status"], expected.as_str());
        }
    }
}
