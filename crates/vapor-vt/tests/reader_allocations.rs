//! Screen reading stays light: a session classifies its screen after every burst of output.
//!
//! Reading rows that are already in hand allocates nothing for the screens a session spends
//! its life on (an idle or working composer under a conversation), and a bounded number for
//! a dialog. Counted with a global allocator, so this file holds one test.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use vapor_vt::{
    ProviderKind, classify_antigravity_lines, classify_claude_code_lines, classify_codex_lines,
    read_folder_question_lines, samples,
};

struct Counting;

static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call is passed straight to the system allocator.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `System.alloc` with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the caller upholds `GlobalAlloc::realloc`'s contract.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn allocations(read: impl FnOnce()) -> usize {
    let before = ALLOCATIONS.load(Ordering::Relaxed);
    read();
    ALLOCATIONS.load(Ordering::Relaxed) - before
}

/// A sample frame's rows under forty rows of conversation.
fn rows(frame: &str) -> Vec<String> {
    let conversation = (0..40).map(|n| format!("  line {n} of a long reply, with (parentheses)"));
    conversation
        .chain(
            frame
                .trim_start_matches("\x1b[2J\x1b[H")
                .split("\r\n")
                .map(str::to_owned),
        )
        .collect()
}

#[test]
fn reading_a_screen_allocates_next_to_nothing() {
    let providers = [
        ProviderKind::ClaudeCode,
        ProviderKind::Codex,
        ProviderKind::Antigravity,
    ];
    // The screens a session spends its life on.
    for frame in [
        samples::CLAUDE_IDLE,
        samples::CLAUDE_WORKING,
        samples::CODEX_IDLE,
        samples::CODEX_WORKING,
        samples::ANTIGRAVITY_IDLE,
        samples::ANTIGRAVITY_WORKING,
    ] {
        let lines = rows(frame);
        let counted = allocations(|| {
            std::hint::black_box(classify_claude_code_lines(&lines));
            std::hint::black_box(classify_codex_lines(&lines));
            std::hint::black_box(classify_antigravity_lines(&lines));
            for provider in providers {
                std::hint::black_box(read_folder_question_lines(provider, &lines, 120));
            }
        });
        assert_eq!(counted, 0, "{frame}");
    }
    // Dialogs and limits are read once in a while. They copy out a folder's name.
    for frame in [
        samples::CLAUDE_FOLDER_QUESTION,
        samples::CLAUDE_LIMIT_WAIT,
        samples::CLAUDE_LIMIT_MENU,
        samples::CODEX_FOLDER_QUESTION,
        samples::CODEX_USAGE_LIMIT,
        samples::ANTIGRAVITY_FOLDER_QUESTION,
        samples::ANTIGRAVITY_COMMAND_APPROVAL,
    ] {
        let lines: Vec<String> = frame
            .trim_start_matches("\x1b[2J\x1b[H")
            .split("\r\n")
            .map(str::to_owned)
            .collect();
        let counted = allocations(|| {
            std::hint::black_box(classify_claude_code_lines(&lines));
            std::hint::black_box(classify_codex_lines(&lines));
            std::hint::black_box(classify_antigravity_lines(&lines));
            for provider in providers {
                std::hint::black_box(read_folder_question_lines(provider, &lines, 120));
            }
        });
        assert!(counted <= 64, "{counted} allocations for {frame}");
    }
}
