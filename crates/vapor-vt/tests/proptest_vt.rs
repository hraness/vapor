use proptest::prelude::*;
use vapor_vt::{
    AntigravityState, ClaudeCodeState, ProgramStatus, ProviderKind, ScreenClassification, VtScreen,
    classify, encode_osc_7501, read_folder_question, read_folder_question_lines,
};

fn vt_token_strategy() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        // Arbitrary raw bytes (including invalid UTF-8 and random controls)
        prop::collection::vec(any::<u8>(), 1..=8),
        // Printable ASCII
        "[ -~]{1,12}".prop_map(String::into_bytes),
        // Multi-byte UTF-8 including box/prompt/curly apostrophe/CJK/emoji
        prop::sample::select(vec![
            "■ You’ve hit your usage limit".as_bytes().to_vec(),
            "❯ ".as_bytes().to_vec(),
            "› ".as_bytes().to_vec(),
            "│ ❯ │".as_bytes().to_vec(),
            "✽ Thinking…".as_bytes().to_vec(),
            "⠋ Working…".as_bytes().to_vec(),
            "日本語テスト".as_bytes().to_vec(),
            "🚀✨🔥".as_bytes().to_vec(),
            // Rows of the dialogs and composers the screen readers look for.
            "────────────────────".as_bytes().to_vec(),
            " Accessing workspace:".as_bytes().to_vec(),
            " ❯ No, exit".as_bytes().to_vec(),
            "   Yes, I trust this folder".as_bytes().to_vec(),
            " Enter to confirm · Esc to cancel".as_bytes().to_vec(),
            "  Folder access".as_bytes().to_vec(),
            "› 1. Trust and continue".as_bytes().to_vec(),
            "  enter continue · esc back".as_bytes().to_vec(),
            "> Yes, I trust this folder".as_bytes().to_vec(),
            "  ↑/↓ Navigate · enter Confirm".as_bytes().to_vec(),
            "  GPT-6.2-Astra high · ~".as_bytes().to_vec(),
            "? for shortcuts".as_bytes().to_vec(),
            "  ⚠ Usage limit reached · limit resets 10pm"
                .as_bytes()
                .to_vec(),
        ]),
        // Control bytes
        prop::sample::select(vec![
            b"\r".to_vec(),
            b"\n".to_vec(),
            b"\r\n".to_vec(),
            b"\x08".to_vec(),
            b"\t".to_vec(),
            b"\x1b".to_vec(),
            b"\x1b(B".to_vec(),
            // Synchronized output: a frame's start and end.
            b"\x1b[?2026h".to_vec(),
            b"\x1b[?2026l".to_vec(),
        ]),
        // CSI cursor moves, erases, SGR, private modes
        (
            prop::option::of(prop::sample::select(vec![b'?', b'>'])),
            prop::collection::vec(0u16..=300, 0..=4),
            prop::sample::select(vec![
                b'A', b'B', b'C', b'D', b'E', b'F', b'G', b'd', b'H', b'f', b'J', b'K', b'm', b'h',
                b'l',
            ]),
        )
            .prop_map(|(prefix, params, final_byte)| {
                let mut out = vec![0x1B, b'['];
                if let Some(p) = prefix {
                    out.push(p);
                }
                for (idx, val) in params.iter().enumerate() {
                    if idx > 0 {
                        out.push(b';');
                    }
                    out.extend_from_slice(val.to_string().as_bytes());
                }
                out.push(final_byte);
                out
            }),
        // OSC sequences (BEL-terminated and ST-terminated)
        ("[ -~]{0,20}", any::<bool>()).prop_map(|(payload, use_st)| {
            let mut out = b"\x1b]7501;state=working:app=fuzz:msg=".to_vec();
            out.extend_from_slice(payload.as_bytes());
            if use_st {
                out.extend_from_slice(b"\x1b\\");
            } else {
                out.push(0x07);
            }
            out
        }),
    ]
}

fn vt_stream_strategy() -> impl Strategy<Value = Vec<u8>> {
    prop::collection::vec(vt_token_strategy(), 0..=40)
        .prop_map(|tokens| tokens.into_iter().flatten().collect())
}

fn feed_in_chunks(screen: &mut VtScreen, stream: &[u8], chunk_sizes: &[usize]) {
    let mut offset = 0;
    let mut chunk_idx = 0;
    while offset < stream.len() {
        let size = chunk_sizes[chunk_idx % chunk_sizes.len()].max(1);
        let end = (offset + size).min(stream.len());
        let prev_epoch = screen.screen_epoch;
        screen.feed(&stream[offset..end]);
        assert!(screen.screen_epoch >= prev_epoch);
        offset = end;
        chunk_idx += 1;
    }
}

fn assert_bounds(screen: &VtScreen, rows: usize, cols: usize, max_scrollback: usize) {
    assert_eq!(screen.rows(), rows);
    assert_eq!(screen.cols(), cols);
    assert_eq!(screen.grid().len(), rows);
    for row in screen.grid() {
        assert_eq!(row.len(), cols);
    }
    assert!(screen.scrollback_len() <= max_scrollback);
    let (r, c) = screen.cursor();
    assert!(r < rows);
    assert!(c < cols);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn chunk_boundary_invariance_structured_vt_stream(
        rows in 1usize..=12,
        cols in 1usize..=40,
        max_scrollback in 0usize..=16,
        stream in vt_stream_strategy(),
        chunk_sizes in prop::collection::vec(1usize..=16, 1..=32),
    ) {
        let mut whole = VtScreen::new(rows, cols, max_scrollback);
        whole.feed(&stream);

        let mut chunked = VtScreen::new(rows, cols, max_scrollback);
        feed_in_chunks(&mut chunked, &stream, &chunk_sizes);

        assert_bounds(&whole, rows, cols, max_scrollback);
        assert_bounds(&chunked, rows, cols, max_scrollback);

        prop_assert_eq!(chunked.grid(), whole.grid());
        prop_assert_eq!(chunked.visible_lines(), whole.visible_lines());
        prop_assert_eq!(
            chunked.tail_text(rows + max_scrollback),
            whole.tail_text(rows + max_scrollback)
        );
        prop_assert_eq!(chunked.cursor(), whole.cursor());
        prop_assert_eq!(chunked.screen_epoch, whole.screen_epoch);
        prop_assert_eq!(chunked, whole);
    }

    #[test]
    fn chunk_boundary_invariance_arbitrary_raw_bytes(
        rows in 1usize..=8,
        cols in 1usize..=16,
        max_scrollback in 0usize..=8,
        stream in prop::collection::vec(any::<u8>(), 0..=256),
        chunk_sizes in prop::collection::vec(1usize..=11, 1..=32),
    ) {
        let mut whole = VtScreen::new(rows, cols, max_scrollback);
        whole.feed(&stream);

        let mut chunked = VtScreen::new(rows, cols, max_scrollback);
        feed_in_chunks(&mut chunked, &stream, &chunk_sizes);

        assert_bounds(&whole, rows, cols, max_scrollback);
        assert_bounds(&chunked, rows, cols, max_scrollback);

        prop_assert_eq!(chunked.grid(), whole.grid());
        prop_assert_eq!(chunked.visible_lines(), whole.visible_lines());
        prop_assert_eq!(chunked, whole);
    }

    #[test]
    fn screen_readers_never_panic_and_agree_on_arbitrary_screens(
        rows in 1usize..=12,
        cols in 1usize..=40,
        stream in vt_stream_strategy(),
        resized in prop::option::of((1usize..=12, 1usize..=40)),
        tail in vt_stream_strategy(),
    ) {
        let mut screen = VtScreen::new(rows, cols, 4);
        screen.feed(&stream);
        if let Some((rows, cols)) = resized {
            screen.resize(rows, cols);
        }
        screen.feed(&tail);
        let lines = screen.visible_lines();
        for provider in [
            ProviderKind::ClaudeCode,
            ProviderKind::Codex,
            ProviderKind::Antigravity,
        ] {
            let state = classify(provider, &screen);
            let question = read_folder_question(provider, &screen);
            let by_lines = read_folder_question_lines(provider, &lines, screen.cols());
            // The screen adds two conditions to what its rows read as, and nothing else.
            let settled = screen.frame_complete() && screen.drawn_since_resize();
            prop_assert_eq!(&question, &if settled { by_lines } else { None });
            if let Some(question) = &question {
                prop_assert!(question.selected < question.choice_count);
                prop_assert!(question.accept < question.choice_count);
                prop_assert_eq!(question.provider, provider);
            }
            // A dialog state and a read question are the same thing.
            match state {
                ScreenClassification::ClaudeCode(state) => prop_assert_eq!(
                    state == ClaudeCodeState::FolderTrustDialog,
                    question.is_some()
                ),
                ScreenClassification::Antigravity(state) => prop_assert_eq!(
                    state == AntigravityState::WorkspaceTrustDialog,
                    question.is_some()
                ),
                ScreenClassification::Codex(_) => {}
            }
        }
    }

    #[test]
    fn osc7501_sanitization_and_screen_invisibility(
        status_idx in 0usize..5,
        message in ".*",
        chunk_sizes in prop::collection::vec(1usize..=7, 1..=16),
    ) {
        let status = [
            ProgramStatus::Idle,
            ProgramStatus::Working,
            ProgramStatus::Blocked,
            ProgramStatus::Done,
            ProgramStatus::Error,
        ][status_idx];

        let encoded = encode_osc_7501(status, &message);
        prop_assert!(encoded.starts_with("\x1b]7501;"));
        prop_assert!(encoded.ends_with("\x1b\\"));

        // Payload between opening `\x1b]` and closing `\x1b\\` must contain zero control chars.
        let inner = &encoded[2..encoded.len() - 2];
        prop_assert!(inner.chars().all(|c| !c.is_control()));

        // Feeding the OSC 7501 sequence in arbitrary chunks leaves VtScreen untouched.
        let mut screen = VtScreen::new(4, 20, 4);
        feed_in_chunks(&mut screen, encoded.as_bytes(), &chunk_sizes);
        prop_assert_eq!(screen.screen_epoch, 0);
        prop_assert_eq!(screen.tail_text(4), "");
    }
}
