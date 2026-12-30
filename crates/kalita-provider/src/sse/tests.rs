/*!
 * Unit tests for the pure WHATWG Server-Sent Events parser (`SseParser`),
 * covering line endings, multi-line data, comments, BOM handling, 1-byte
 * chunk splits, split multi-byte UTF-8, exact cap boundaries, and
 * WHATWG §9.2.6 EOF discard semantics.
 */
use super::*;

fn collect_events(chunks: &[&[u8]]) -> Vec<(Option<String>, String)> {
    let mut parser = SseParser::with_limits(DEFAULT_MAX_LINE_BYTES, DEFAULT_MAX_EVENT_BYTES);
    let mut out = Vec::new();
    let mut cb = |event: Option<&str>, data: &str| -> Result<(), ()> {
        out.push((event.map(str::to_owned), data.to_owned()));
        Ok(())
    };
    for chunk in chunks {
        assert_eq!(parser.feed(chunk, &mut cb), Ok(()));
    }
    parser.finish();
    out
}

#[test]
fn parses_lf_crlf_and_bare_cr_line_endings() {
    let lf = b"data: one\n\ndata: two\n\n";
    let crlf = b"data: one\r\n\r\ndata: two\r\n\r\n";
    let cr = b"data: one\r\rdata: two\r\r";
    let expected = vec![(None, "one".to_owned()), (None, "two".to_owned())];
    assert_eq!(collect_events(&[lf]), expected);
    assert_eq!(collect_events(&[crlf]), expected);
    assert_eq!(collect_events(&[cr]), expected);
}

#[test]
fn joins_multiline_data_and_handles_named_events_comments_and_colons() {
    let stream = concat!(
        ": keepalive comment\n",
        "\n",
        "event: content_block_delta\n",
        "id: 42\n",
        "retry: 1500\n",
        "unknown: ignored\n",
        "data: line 1\n",
        "data: a:b\n",
        "\n",
        "event: \n",
        "data:  leading space preserved\n",
        "data:\ttab preserved\n",
        "data\n",
        "\n",
        "data:\n",
        "\n",
    );
    let events = collect_events(&[stream.as_bytes()]);
    assert_eq!(
        events,
        vec![
            (
                Some("content_block_delta".to_owned()),
                "line 1\na:b".to_owned()
            ),
            (
                None,
                " leading space preserved\n\ttab preserved\n".to_owned()
            ),
            (None, String::new()),
        ]
    );
}

#[test]
fn event_without_data_is_not_dispatched_and_resets_type() {
    let stream = b"event: stale\n\ndata: fresh\n\n";
    assert_eq!(collect_events(&[stream]), vec![(None, "fresh".to_owned())]);
}

#[test]
fn strips_leading_utf8_bom_and_handles_partial_bom_mismatches_and_eof() {
    let raw = "\u{FEFF}event: delta\r\ndata: hello\r\n\r\n";
    let whole = collect_events(&[raw.as_bytes()]);
    let one_byte_chunks: Vec<&[u8]> = raw.as_bytes().chunks(1).collect();
    let split = collect_events(&one_byte_chunks);
    let expected = vec![(Some("delta".to_owned()), "hello".to_owned())];
    assert_eq!(whole, expected);
    assert_eq!(split, expected);

    // Partial BOM followed by non-BOM byte is preserved as normal content (lossy UTF-8).
    let mismatch = b"\xEFdata: ok\n\n";
    assert_eq!(
        collect_events(&[mismatch]),
        Vec::<(Option<String>, String)>::new()
    );
    let mismatch_then_event = b"\xEF\xBBcomment\ndata: after\n\n";
    assert_eq!(
        collect_events(&[mismatch_then_event]),
        vec![(None, "after".to_owned())]
    );

    // Partial BOM at EOF is discarded cleanly without panicking or dispatching.
    assert_eq!(
        collect_events(&[b"\xEF"]),
        Vec::<(Option<String>, String)>::new()
    );
    assert_eq!(
        collect_events(&[b"\xEF", b"\xBB"]),
        Vec::<(Option<String>, String)>::new()
    );
}

#[test]
fn handles_single_byte_splits_split_crlf_and_split_multibyte_utf8() {
    let stream = concat!(
        ": ping\r\n",
        "event: response.output_text.delta\r\n",
        "data: Привет 🌍 世界\r\n",
        "data: second line\r",
        "\r",
    );
    let one_byte_chunks: Vec<&[u8]> = stream.as_bytes().chunks(1).collect();
    let events = collect_events(&one_byte_chunks);
    assert_eq!(
        events,
        vec![(
            Some("response.output_text.delta".to_owned()),
            "Привет 🌍 世界\nsecond line".to_owned()
        )]
    );
}

#[test]
fn discards_unterminated_lines_and_events_at_eof_per_whatwg() {
    // Complete first event is delivered; truncated trailing line/event is discarded.
    let truncated_line = b"data: complete\n\ndata: {\"partial\":";
    assert_eq!(
        collect_events(&[truncated_line]),
        vec![(None, "complete".to_owned())]
    );

    // Single newline without blank-line terminator must NOT dispatch on EOF.
    let missing_blank = b"event: delta\ndata: half\n";
    assert_eq!(
        collect_events(&[missing_blank]),
        Vec::<(Option<String>, String)>::new()
    );
}

#[test]
fn split_crlf_across_chunk_boundary_does_not_double_dispatch() {
    let chunks: &[&[u8]] = &[b"data: part1\r", b"\ndata: part2\r", b"\n\r", b"\n"];
    assert_eq!(
        collect_events(chunks),
        vec![(None, "part1\npart2".to_owned())]
    );
}

#[test]
fn enforces_exact_line_and_event_cap_boundaries() {
    // Exact line cap: "data: 1234567890" is 16 bytes -> allowed; 17 bytes -> rejected.
    let mut exact_line = SseParser::with_limits(16, 64);
    let mut out = Vec::new();
    let mut cb = |_ev: Option<&str>, data: &str| -> Result<(), ()> {
        out.push(data.to_owned());
        Ok(())
    };
    assert_eq!(exact_line.feed(b"data: 1234567890\n\n", &mut cb), Ok(()));
    assert_eq!(out, vec!["1234567890".to_owned()]);

    let mut over_line = SseParser::with_limits(16, 64);
    let mut noop = |_ev: Option<&str>, _data: &str| -> Result<(), ()> { Ok(()) };
    assert_eq!(
        over_line.feed(b"data: 12345678901\n\n", &mut noop),
        Err(SseFeedError::Sse(SseError::LineTooLarge { max_bytes: 16 }))
    );

    // Exact event cap: "12345" + '\n' + "678901" = 12 bytes -> allowed; +1 byte -> rejected.
    let mut exact_ev = SseParser::with_limits(64, 12);
    let mut out_ev = Vec::new();
    let mut cb_ev = |_ev: Option<&str>, data: &str| -> Result<(), ()> {
        out_ev.push(data.to_owned());
        Ok(())
    };
    assert_eq!(
        exact_ev.feed(b"data: 12345\ndata: 678901\n\n", &mut cb_ev),
        Ok(())
    );
    assert_eq!(out_ev, vec!["12345\n678901".to_owned()]);

    let mut over_ev = SseParser::with_limits(64, 12);
    assert_eq!(
        over_ev.feed(b"data: 12345\ndata: 6789012\n\n", &mut noop),
        Err(SseFeedError::Sse(SseError::EventTooLarge { max_bytes: 12 }))
    );
}

#[test]
fn propagates_callback_error_immediately() {
    let mut parser = SseParser::with_limits(DEFAULT_MAX_LINE_BYTES, DEFAULT_MAX_EVENT_BYTES);
    let mut count = 0;
    let mut cb = |_ev: Option<&str>, _data: &str| -> Result<(), &'static str> {
        count += 1;
        Err("stop here")
    };
    let err = parser
        .feed(b"data: first\n\ndata: second\n\n", &mut cb)
        .unwrap_err();
    assert_eq!(err, SseFeedError::Callback("stop here"));
    assert_eq!(count, 1);
}
