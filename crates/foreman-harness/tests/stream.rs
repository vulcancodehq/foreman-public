use foreman_harness::ThreadIdStreamScanner;
use foreman_protocol::OutputStream::{Stderr, Stdout};

#[test]
fn a_loss_reported_with_stderr_restarts_the_stdout_scan_at_its_next_line() {
    const INIT: &str = r#"{"type":"system","subtype":"init","session_id":"s-1"}"#;
    let (head, tail) = INIT.split_at(20);

    let mut scanner = ThreadIdStreamScanner::new(None);
    scanner.push_chunk(Stdout, head.as_bytes(), false);
    scanner.push_chunk(Stderr, b"warning\n", true);
    assert_eq!(
        scanner.push_chunk(Stdout, format!("{tail}\n").as_bytes(), false),
        None
    );
    let next = format!("{INIT}\n");
    assert_eq!(
        scanner.push_chunk(Stdout, next.as_bytes(), false),
        Some("s-1")
    );

    let mut scanner = ThreadIdStreamScanner::new(None);
    scanner.push_chunk(Stdout, INIT.as_bytes(), false);
    scanner.push_chunk(Stderr, b"warning\n", true);
    assert_eq!(scanner.finish(), None);

    let mut scanner = ThreadIdStreamScanner::new(None);
    scanner.push_chunk(Stdout, INIT.as_bytes(), false);
    scanner.push_chunk(Stderr, b"warning\n", false);
    assert_eq!(scanner.finish(), Some("s-1"));
}
