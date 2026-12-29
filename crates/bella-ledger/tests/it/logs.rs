use crate::common::{Fixture, base64, exited, fixture, lost, proof, released, spec};
use bella_core::api::{LogPage, LogQuery};
use bella_core::ids::{JobId, MachineId};
use bella_core::job::Outcome;
use bella_core::protocol::{AttemptRef, LogChunk, LogStream};
use bella_ledger::{LedgerError, LogAppend, LogAppendStatus, RetentionPolicy};

fn chunk(
    attempt: &AttemptRef,
    step: &str,
    stream: LogStream,
    offset: u64,
    data: &[u8],
) -> LogChunk {
    LogChunk {
        attempt: attempt.clone(),
        step: step.into(),
        stream,
        offset,
        data_b64: base64(data),
        truncated: false,
    }
}

fn out(attempt: &AttemptRef, offset: u64, data: &[u8]) -> LogChunk {
    chunk(attempt, "compile", LogStream::Stdout, offset, data)
}

fn running(f: &Fixture) -> (MachineId, JobId, AttemptRef) {
    let machine = f.machine("builder");
    let job = f.submit("app");
    let attempt = f.start(&job, &machine);
    (machine, job, attempt)
}

fn page(f: &Fixture, job: &JobId, query: LogQuery) -> LogPage {
    f.ledger.read_logs(job, &query).unwrap()
}

fn text(page: &LogPage) -> String {
    page.entries.iter().map(|e| e.text.as_str()).collect()
}

#[test]
fn chunks_append_in_order_and_duplicates_are_ignored() {
    let f = fixture();
    let (_, job, attempt) = running(&f);
    let appended = |through_offset| LogAppend {
        through_offset,
        status: LogAppendStatus::Appended,
    };
    let duplicate = LogAppend {
        through_offset: 11,
        status: LogAppendStatus::Duplicate,
    };
    assert_eq!(
        f.ledger.append_log(&out(&attempt, 0, b"hello ")).unwrap(),
        appended(6)
    );
    assert_eq!(
        f.ledger.append_log(&out(&attempt, 6, b"world")).unwrap(),
        appended(11)
    );

    // Retransmissions: an exact duplicate, an older chunk and an overlap.
    assert_eq!(
        f.ledger.append_log(&out(&attempt, 6, b"world")).unwrap(),
        duplicate
    );
    assert_eq!(
        f.ledger.append_log(&out(&attempt, 0, b"hello ")).unwrap(),
        duplicate
    );
    assert_eq!(
        f.ledger
            .append_log(&out(&attempt, 8, b"rld and more"))
            .unwrap(),
        duplicate
    );

    // A gap says where to resume, and stores nothing.
    let error = f
        .ledger
        .append_log(&out(&attempt, 20, b"lost"))
        .unwrap_err();
    assert!(matches!(
        error,
        LedgerError::LogGap {
            expected: 11,
            got: 20
        }
    ));
    assert_eq!(error.to_api_error().details["expected"], 11);

    // Each stream of each step has its own offsets.
    let stderr = chunk(&attempt, "compile", LogStream::Stderr, 0, b"warning\n");
    assert_eq!(f.ledger.append_log(&stderr).unwrap(), appended(8));
    let other_step = chunk(&attempt, "test", LogStream::Stdout, 0, b"ok\n");
    assert_eq!(f.ledger.append_log(&other_step).unwrap(), appended(3));

    let all = page(&f, &job, LogQuery::default());
    assert_eq!(text(&all), "hello worldwarning\nok\n");
    let entries: Vec<_> = all
        .entries
        .iter()
        .map(|e| (e.step.as_str(), e.stream, e.text.as_str()))
        .collect();
    assert_eq!(
        entries,
        [
            ("compile", LogStream::Stdout, "hello world"),
            ("compile", LogStream::Stderr, "warning\n"),
            ("test", LogStream::Stdout, "ok\n")
        ]
    );
    assert!(!all.complete && !all.truncated);
    assert_eq!(f.ledger.attempt(&attempt.attempt_id).unwrap().log_bytes, 22);
}

#[test]
fn malformed_and_misaddressed_chunks_are_refused() {
    let f = fixture();
    let (_, _, attempt) = running(&f);
    let mut bad = out(&attempt, 0, b"x");
    bad.data_b64 = "not base64!".into();
    assert!(matches!(
        f.ledger.append_log(&bad),
        Err(LedgerError::Invalid(_))
    ));
    let nameless = chunk(&attempt, "", LogStream::Stdout, 0, b"x");
    assert!(matches!(
        f.ledger.append_log(&nameless),
        Err(LedgerError::Invalid(_))
    ));
    let stale = AttemptRef {
        generation: 9,
        ..attempt.clone()
    };
    assert!(matches!(
        f.ledger.append_log(&out(&stale, 0, b"x")),
        Err(LedgerError::StaleGeneration { .. })
    ));
    assert!(matches!(
        f.ledger
            .append_log(&out(&crate::common::unknown_attempt(), 0, b"x")),
        Err(LedgerError::NotFound(_))
    ));
    assert!(matches!(
        f.ledger.read_logs(&JobId::generate(), &LogQuery::default()),
        Err(LedgerError::NotFound(_))
    ));
    assert_eq!(f.ledger.attempt(&attempt.attempt_id).unwrap().log_bytes, 0);
}

#[test]
fn pages_are_bounded_and_continue_from_the_cursor() {
    let f = fixture();
    let (_, job, attempt) = running(&f);
    let mut expected = String::new();
    let mut offset = 0;
    for line in 0..40 {
        let data = format!("line {line:03}\n");
        f.ledger
            .append_log(&out(&attempt, offset, data.as_bytes()))
            .unwrap();
        offset += data.len() as u64;
        expected.push_str(&data);
    }

    // 9-byte lines read 25 bytes at a time: pages cut chunks in the middle.
    let mut collected = String::new();
    let mut cursor = None;
    let mut pages = 0;
    loop {
        let query = LogQuery {
            cursor: cursor.clone(),
            limit_bytes: Some(25),
            ..LogQuery::default()
        };
        let page = page(&f, &job, query);
        let bytes: usize = page.entries.iter().map(|e| e.text.len()).sum();
        assert!(bytes <= 25);
        if bytes == 0 {
            // At the end the cursor stays put, ready for more output.
            assert_eq!(Some(page.next_cursor.clone()), cursor);
            break;
        }
        collected.push_str(&text(&page));
        cursor = Some(page.next_cursor);
        pages += 1;
        assert!(pages < 100);
    }
    assert_eq!(collected, expected);
    assert_eq!(pages, 15, "360 bytes in pages of 25");

    // New output is picked up from the same cursor.
    f.ledger
        .append_log(&out(&attempt, offset, b"tail\n"))
        .unwrap();
    let more = page(
        &f,
        &job,
        LogQuery {
            cursor: cursor.clone(),
            ..LogQuery::default()
        },
    );
    assert_eq!(text(&more), "tail\n");

    assert!(matches!(
        f.ledger.read_logs(
            &job,
            &LogQuery {
                cursor: Some("garbage".into()),
                ..LogQuery::default()
            }
        ),
        Err(LedgerError::Invalid(_))
    ));
}

#[test]
fn tail_and_step_filters_select_the_output() {
    let f = fixture();
    let (_, job, attempt) = running(&f);
    f.ledger
        .append_log(&out(&attempt, 0, b"compiling\n"))
        .unwrap();
    f.ledger
        .append_log(&chunk(
            &attempt,
            "test",
            LogStream::Stdout,
            0,
            b"test one\n",
        ))
        .unwrap();
    f.ledger
        .append_log(&out(&attempt, 10, b"linking\n"))
        .unwrap();
    f.ledger
        .append_log(&chunk(
            &attempt,
            "test",
            LogStream::Stdout,
            9,
            b"test two\n",
        ))
        .unwrap();

    let only_tests = LogQuery {
        step: Some("test".into()),
        ..LogQuery::default()
    };
    assert_eq!(text(&page(&f, &job, only_tests)), "test one\ntest two\n");

    let tail = LogQuery {
        tail: Some(true),
        limit_bytes: Some(12),
        ..LogQuery::default()
    };
    let last = page(&f, &job, tail);
    assert_eq!(text(&last), "ng\ntest two\n");
    // The tail's cursor continues at the end.
    f.ledger.append_log(&out(&attempt, 18, b"done\n")).unwrap();
    let next = LogQuery {
        cursor: Some(last.next_cursor),
        ..LogQuery::default()
    };
    assert_eq!(text(&page(&f, &job, next)), "done\n");

    let tail_of_step = LogQuery {
        step: Some("compile".into()),
        tail: Some(true),
        limit_bytes: Some(5),
        ..LogQuery::default()
    };
    assert_eq!(text(&page(&f, &job, tail_of_step)), "done\n");
    let whole_tail = LogQuery {
        tail: Some(true),
        ..LogQuery::default()
    };
    assert_eq!(
        text(&page(&f, &job, whole_tail)),
        "compiling\ntest one\nlinking\ntest two\ndone\n"
    );
}

#[test]
fn the_log_allowance_truncates_with_a_marker() {
    let f = fixture();
    let machine = f.machine("builder");
    let mut small = spec();
    small.outputs.max_log_bytes = 10;
    let job = f.submit_spec("app", small);
    let attempt = f.start(&job, &machine);

    assert_eq!(
        f.ledger
            .append_log(&out(&attempt, 0, b"123456"))
            .unwrap()
            .status,
        LogAppendStatus::Appended
    );
    assert!(!page(&f, &job, LogQuery::default()).truncated);
    // Four of these six bytes fit; all six are acknowledged.
    assert_eq!(
        f.ledger.append_log(&out(&attempt, 6, b"789abc")).unwrap(),
        LogAppend {
            through_offset: 12,
            status: LogAppendStatus::Truncated
        }
    );
    // Later output is acknowledged and dropped, on every stream.
    assert_eq!(
        f.ledger.append_log(&out(&attempt, 12, b"more")).unwrap(),
        LogAppend {
            through_offset: 16,
            status: LogAppendStatus::Truncated
        }
    );
    let stderr = chunk(&attempt, "compile", LogStream::Stderr, 0, b"err");
    assert_eq!(
        f.ledger.append_log(&stderr).unwrap().status,
        LogAppendStatus::Truncated
    );

    let all = page(&f, &job, LogQuery::default());
    assert_eq!(text(&all), "123456789a");
    assert!(all.truncated);
    let record = f.ledger.attempt(&attempt.attempt_id).unwrap();
    assert_eq!(record.log_bytes, 10);
    assert!(record.log_truncated);
    let markers = f
        .job_event_kinds(&job)
        .iter()
        .filter(|kind| *kind == "attempt.log_truncated")
        .count();
    assert_eq!(markers, 1);
}

#[test]
fn a_producer_side_truncation_is_recorded() {
    let f = fixture();
    let (_, job, attempt) = running(&f);
    let mut last = out(&attempt, 0, b"[output truncated]\n");
    last.truncated = true;
    assert_eq!(
        f.ledger.append_log(&last).unwrap().status,
        LogAppendStatus::Appended
    );
    let all = page(&f, &job, LogQuery::default());
    assert!(all.truncated);
    assert_eq!(text(&all), "[output truncated]\n");
}

#[test]
fn a_log_is_complete_and_sealed_once_the_attempt_is_released() {
    let f = fixture();
    let (_, job, attempt) = running(&f);
    f.ledger
        .append_log(&out(&attempt, 0, b"building\n"))
        .unwrap();
    f.events(&attempt, 1, vec![exited(Outcome::Succeeded)]);
    // Cleanup output still arrives after the result is known.
    f.ledger
        .append_log(&out(&attempt, 9, b"cleaning\n"))
        .unwrap();
    let before = page(&f, &job, LogQuery::default());
    assert!(!before.complete);

    f.events(&attempt, 2, vec![released()]);
    let sealed = f
        .ledger
        .append_log(&out(&attempt, 18, b"too late\n"))
        .unwrap();
    assert_eq!(
        sealed,
        LogAppend {
            through_offset: 18,
            status: LogAppendStatus::Sealed
        }
    );
    let all = page(&f, &job, LogQuery::default());
    assert_eq!(text(&all), "building\ncleaning\n");
    assert!(all.complete);
    // A page that stops short of the end is not complete.
    let partial = page(
        &f,
        &job,
        LogQuery {
            limit_bytes: Some(5),
            ..LogQuery::default()
        },
    );
    assert!(!partial.complete);
    let rest = page(
        &f,
        &job,
        LogQuery {
            cursor: Some(partial.next_cursor.clone()),
            ..LogQuery::default()
        },
    );
    assert!(rest.complete);
    assert_eq!(
        format!("{}{}", text(&partial), text(&rest)),
        "building\ncleaning\n"
    );
}

#[test]
fn a_retried_job_keeps_the_output_of_every_attempt() {
    let f = fixture();
    let (machine, job, first) = running(&f);
    f.ledger
        .append_log(&out(&first, 0, b"first try\n"))
        .unwrap();
    f.events(&first, 1, vec![exited(lost())]);
    f.ledger.record_release(&first, &proof()).unwrap();
    // Queued for a retry: more output will come.
    assert!(!page(&f, &job, LogQuery::default()).complete);

    let second = f.start(&job, &machine);
    f.ledger
        .append_log(&out(&second, 0, b"second try\n"))
        .unwrap();
    f.finish(&second, Outcome::Succeeded);
    let all = page(&f, &job, LogQuery::default());
    assert_eq!(text(&all), "first try\nsecond try\n");
    assert!(all.complete);
}

#[test]
fn a_page_does_not_split_a_character() {
    let f = fixture();
    let (_, job, attempt) = running(&f);
    let message = "naïve café ☕ 😀 done";
    // Send it in 4-byte chunks, which cut through multi-byte characters.
    let mut offset = 0;
    for piece in message.as_bytes().chunks(4) {
        f.ledger.append_log(&out(&attempt, offset, piece)).unwrap();
        offset += piece.len() as u64;
    }
    // Any page that can hold a whole character ends between characters.
    for limit in 4..12 {
        let mut collected = String::new();
        let mut cursor = None;
        for _ in 0..100 {
            let page = page(
                &f,
                &job,
                LogQuery {
                    cursor: cursor.clone(),
                    limit_bytes: Some(limit),
                    ..LogQuery::default()
                },
            );
            if page.entries.is_empty() {
                break;
            }
            collected.push_str(&text(&page));
            cursor = Some(page.next_cursor);
        }
        assert_eq!(collected, message, "page limit {limit}");
    }
}

#[test]
fn log_bytes_live_in_files_next_to_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.sqlite");
    let clock = bella_core::ManualClock::at(crate::common::START);
    let open = || bella_ledger::Ledger::open(&path, std::sync::Arc::new(clock.clone())).unwrap();
    let f = crate::common::with_principals(open(), clock.clone());
    let (_, job, attempt) = running(&f);
    let binary = [0u8, 159, 146, 150, 255, b'\n'];
    f.ledger
        .append_log(&out(&attempt, 0, b"from a file\n"))
        .unwrap();
    f.ledger
        .append_log(&chunk(&attempt, "compile", LogStream::Stderr, 0, &binary))
        .unwrap();
    f.ledger
        .append_log(&out(&attempt, 12, b"second chunk\n"))
        .unwrap();

    let file = dir
        .path()
        .join("logs")
        .join(format!("{}.log", attempt.attempt_id));
    let mut stored = b"from a file\n".to_vec();
    stored.extend_from_slice(&binary);
    stored.extend_from_slice(b"second chunk\n");
    assert_eq!(std::fs::read(&file).unwrap(), stored);

    let read = |ledger: &bella_ledger::Ledger| {
        let all = ledger.read_logs(&job, &LogQuery::default()).unwrap();
        let entries: Vec<_> = all
            .entries
            .into_iter()
            .map(|e| (e.stream, e.text))
            .collect();
        entries
    };
    let expected = vec![
        (LogStream::Stdout, "from a file\n".to_string()),
        (
            LogStream::Stderr,
            String::from_utf8_lossy(&binary).into_owned(),
        ),
        (LogStream::Stdout, "second chunk\n".to_string()),
    ];
    assert_eq!(read(&f.ledger), expected);

    // The index and the bytes survive a restart.
    drop(f);
    let reopened = open();
    assert_eq!(read(&reopened), expected);
    let duplicate = reopened
        .append_log(&out(&attempt, 12, b"second chunk\n"))
        .unwrap();
    assert_eq!(duplicate.status, LogAppendStatus::Duplicate);
    assert_eq!(std::fs::read(&file).unwrap(), stored);
}

#[test]
fn append_logs_batch_coalesces_interleaved_attempts_preserving_intra_attempt_order() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.sqlite");
    let clock = bella_core::ManualClock::at(crate::common::START);
    let ledger = bella_ledger::Ledger::open(&path, std::sync::Arc::new(clock.clone())).unwrap();
    let f = crate::common::with_principals(ledger, clock);

    let (m1, job_a, att_a) = running(&f);
    let job_b = f.submit("b");
    let att_b = f.start(&job_b, &m1);

    // Interleave A and B across the batch, plus interleave stderr between two
    // stdout chunks on A (which must NOT be reordered across A's own stderr).
    let batch = vec![
        out(&att_a, 0, b"a1-"),
        out(&att_b, 0, b"b1-"),
        out(&att_a, 3, b"a2\n"),
        out(&att_b, 3, b"b2\n"),
        chunk(&att_a, "compile", LogStream::Stderr, 0, b"a-err\n"),
        out(&att_b, 6, b"b3\n"),
        out(&att_a, 6, b"a3\n"),
    ];
    let outcomes = f.ledger.append_logs_batch(&batch).unwrap();
    assert_eq!(outcomes.len(), batch.len());
    let expected_offsets = [3u64, 3, 6, 6, 6, 9, 9];
    for (i, (res, exp)) in outcomes.into_iter().zip(expected_offsets).enumerate() {
        let app = res.unwrap();
        assert_eq!(app.status, LogAppendStatus::Appended, "index {i}");
        assert_eq!(app.through_offset, exp, "index {i}");
    }

    // Read logs: B got all 3 chunks coalesced cleanly; A preserved stdout -> stderr -> stdout.
    let page_b = page(&f, &job_b, LogQuery::default());
    assert_eq!(text(&page_b), "b1-b2\nb3\n");
    let page_a = page(&f, &job_a, LogQuery::default());
    let entries_a: Vec<_> = page_a
        .entries
        .iter()
        .map(|e| (e.stream, e.text.as_str()))
        .collect();
    assert_eq!(
        entries_a,
        vec![
            (LogStream::Stdout, "a1-a2\n"),
            (LogStream::Stderr, "a-err\n"),
            (LogStream::Stdout, "a3\n"),
        ]
    );

    // Verify exact row counts in SQLite: 1 row for B (3 chunks coalesced), 3 rows for A.
    let (rows_a, rows_b) = f
        .ledger
        .with_read(|conn| -> bella_ledger::Result<(i64, i64)> {
            let a = conn.query_row(
                "SELECT COUNT(*) FROM log_chunks WHERE attempt_id = ?1",
                [att_a.attempt_id.as_str()],
                |r| r.get(0),
            )?;
            let b = conn.query_row(
                "SELECT COUNT(*) FROM log_chunks WHERE attempt_id = ?1",
                [att_b.attempt_id.as_str()],
                |r| r.get(0),
            )?;
            Ok((a, b))
        })
        .unwrap();
    assert_eq!(
        rows_b, 1,
        "interleaved chunks for B should coalesce to 1 row"
    );
    assert_eq!(
        rows_a, 3,
        "A's pre-stderr stdout coalesces while keeping stderr order"
    );
}

#[test]
fn maintenance_compacts_finished_logs_file_backed_preserving_reads_tail_and_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.sqlite");
    let clock = bella_core::ManualClock::at(crate::common::START);
    let ledger = bella_ledger::Ledger::open(&path, std::sync::Arc::new(clock.clone())).unwrap();
    let f = crate::common::with_principals(ledger, clock);

    let (_, job, attempt) = running(&f);
    // Append many small chunks across interleaved streams and steps so compaction
    // coalesces adjacent runs while preserving exact arrival order.
    let mut compile_out_off = 0u64;
    for i in 0..8 {
        let line = format!("compiling module {i:02}\n");
        let ack = f
            .ledger
            .append_log(&out(&attempt, compile_out_off, line.as_bytes()))
            .unwrap();
        compile_out_off = ack.through_offset;
    }
    let mut compile_err_off = 0u64;
    for line in [
        "error[E0308]: mismatched types\n",
        " --> src/main.rs:12:5\n",
        "  | expected u32, found String\n",
    ] {
        let ack = f
            .ledger
            .append_log(&chunk(
                &attempt,
                "compile",
                LogStream::Stderr,
                compile_err_off,
                line.as_bytes(),
            ))
            .unwrap();
        compile_err_off = ack.through_offset;
    }
    for i in 8..14 {
        let line = format!("after error {i:02}\n");
        let ack = f
            .ledger
            .append_log(&out(&attempt, compile_out_off, line.as_bytes()))
            .unwrap();
        compile_out_off = ack.through_offset;
    }
    let mut test_out_off = 0u64;
    for i in 0..5 {
        let line = format!("test summary {i:02}\n");
        let ack = f
            .ledger
            .append_log(&chunk(
                &attempt,
                "test",
                LogStream::Stdout,
                test_out_off,
                line.as_bytes(),
            ))
            .unwrap();
        test_out_off = ack.through_offset;
    }

    f.finish(
        &attempt,
        Outcome::Failed {
            step: Some("compile".into()),
            exit_code: Some(1),
        },
    );

    let raw_file = dir
        .path()
        .join("logs")
        .join(format!("{}.log", attempt.attempt_id));
    let compacted_file = dir
        .path()
        .join("logs")
        .join(format!("{}.c.log", attempt.attempt_id));
    assert!(raw_file.exists());
    assert!(!compacted_file.exists());

    // Capture full output, paginated output, tail, and failure evidence before compaction.
    let full_before = page(&f, &job, LogQuery::default());
    let tail_before = page(
        &f,
        &job,
        LogQuery {
            tail: Some(true),
            limit_bytes: Some(48),
            ..LogQuery::default()
        },
    );
    let evidence_before = f.ledger.failure_evidence(&job).unwrap();

    let count_chunks = || -> i64 {
        f.ledger
            .with_read(|conn| -> bella_ledger::Result<i64> {
                Ok(conn.query_row(
                    "SELECT COUNT(*) FROM log_chunks WHERE attempt_id = ?1",
                    [attempt.attempt_id.as_str()],
                    |r| r.get(0),
                )?)
            })
            .unwrap()
    };
    assert_eq!(count_chunks(), 22);

    // Within the 15-minute grace window: maintenance must NOT compact yet.
    f.advance_secs(10 * 60);
    let early = f.ledger.maintenance(RetentionPolicy::default()).unwrap();
    assert_eq!(early.attempts_compacted, 0);
    assert_eq!(early.log_chunks_compacted, 0);
    assert_eq!(count_chunks(), 22);
    assert!(raw_file.exists());
    assert!(!compacted_file.exists());

    // Advance past the 15-minute grace window: maintenance compacts the attempt into 4 runs
    // (compile stdout 0..8, compile stderr 0..3, compile stdout 8..14, test stdout 0..5).
    f.advance_secs(6 * 60);
    let report = f.ledger.maintenance(RetentionPolicy::default()).unwrap();
    assert_eq!(report.attempts_compacted, 1);
    assert_eq!(report.log_chunks_compacted, 18);
    assert_eq!(count_chunks(), 4);
    assert!(!raw_file.exists(), "old .log file should be removed");
    assert!(
        compacted_file.exists(),
        "compacted .c.log file should exist"
    );

    // A second maintenance pass is a no-op because `logs_compacted = 1`.
    let repeat = f.ledger.maintenance(RetentionPolicy::default()).unwrap();
    assert_eq!(repeat.attempts_compacted, 0);
    assert_eq!(repeat.log_chunks_compacted, 0);

    // Exact read_logs entries, tail, pagination, and evidence match after compaction.
    let full_after = page(&f, &job, LogQuery::default());
    assert_eq!(full_after.entries, full_before.entries);
    assert!(full_after.complete);

    let tail_after = page(
        &f,
        &job,
        LogQuery {
            tail: Some(true),
            limit_bytes: Some(48),
            ..LogQuery::default()
        },
    );
    assert_eq!(tail_after.entries, tail_before.entries);

    let mut paginated = String::new();
    let mut cursor = None;
    for _ in 0..200 {
        let p = page(
            &f,
            &job,
            LogQuery {
                cursor: cursor.clone(),
                limit_bytes: Some(31),
                ..LogQuery::default()
            },
        );
        if p.entries.is_empty() {
            assert!(p.complete);
            break;
        }
        paginated.push_str(&text(&p));
        cursor = Some(p.next_cursor);
    }
    assert_eq!(paginated, text(&full_before));

    let evidence_after = f.ledger.failure_evidence(&job).unwrap();
    assert_eq!(evidence_after.total_lines, evidence_before.total_lines);
    assert_eq!(evidence_after.lines, evidence_before.lines);
    assert_eq!(evidence_after.step, evidence_before.step);
    let from_error = page(
        &f,
        &job,
        LogQuery {
            cursor: Some(evidence_after.cursor.clone()),
            limit_bytes: Some(64),
            ..LogQuery::default()
        },
    );
    assert!(
        text(&from_error).starts_with("error[E0308]: mismatched types\n"),
        "expected cursor to point at first error, got {:?}",
        text(&from_error)
    );

    // Pruning past finished_logs retention removes the compacted .c.log file as well.
    f.advance_secs(31 * 24 * 3600);
    let pruned = f.ledger.maintenance(RetentionPolicy::default()).unwrap();
    assert_eq!(pruned.log_chunks_pruned, 4);
    assert!(!compacted_file.exists(), "pruning must remove .c.log");
}

#[test]
fn maintenance_compacts_in_memory_logs_and_respects_256kib_chunk_cap() {
    let f = fixture();
    let (_, job, attempt) = running(&f);
    // Write 10 contiguous 40 KiB chunks (= 400 KiB). Under the 256 KiB cap,
    // 6 chunks (240 KiB) coalesce into chunk 1 and 4 chunks (160 KiB) into chunk 2.
    let block = vec![b'x'; 40 * 1024];
    let mut offset = 0u64;
    for _ in 0..10 {
        let ack = f.ledger.append_log(&out(&attempt, offset, &block)).unwrap();
        offset = ack.through_offset;
    }
    f.finish(&attempt, Outcome::Succeeded);

    f.advance_secs(20 * 60);
    let report = f.ledger.maintenance(RetentionPolicy::default()).unwrap();
    assert_eq!(report.attempts_compacted, 1);
    assert_eq!(report.log_chunks_compacted, 8);

    let lengths = f
        .ledger
        .with_read(|conn| -> bella_ledger::Result<Vec<i64>> {
            let sql = "SELECT len FROM log_chunks WHERE attempt_id = ?1 ORDER BY id ASC";
            let mut stmt = conn.prepare(sql)?;
            let rows = stmt
                .query_map([attempt.attempt_id.as_str()], |r| r.get(0))?
                .collect::<std::result::Result<Vec<i64>, _>>()?;
            Ok(rows)
        })
        .unwrap();
    assert_eq!(lengths, vec![240 * 1024, 160 * 1024]);

    let full = page(
        &f,
        &job,
        LogQuery {
            limit_bytes: Some(512 * 1024),
            ..LogQuery::default()
        },
    );
    assert_eq!(text(&full).len(), 400 * 1024);
    assert!(text(&full).bytes().all(|b| b == b'x'));
    assert!(full.complete);
}
