//! Screen reading stays light: a session classifies its screen after every burst of output.
//!
//! Reading rows that are already in hand allocates nothing for the screens a session spends
//! its life on (an idle or working composer under a conversation), and a bounded number for
//! a dialog. The global allocator counts calls on the reader's thread.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use vapor_vt::{
    ProviderKind, classify_antigravity_lines, classify_claude_code_lines, classify_codex_lines,
    read_folder_question_lines, samples,
};

struct Counting;

thread_local! {
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

fn record_allocation() {
    // A constant, destructor-free TLS counter can be updated without allocating.
    let _ = ALLOCATIONS.try_with(|count| count.set(count.get().wrapping_add(1)));
}

// SAFETY: every call is passed straight to the system allocator.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_allocation();
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `System.alloc` with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record_allocation();
        // SAFETY: the caller upholds `GlobalAlloc::realloc`'s contract.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn allocations(read: impl FnOnce()) -> usize {
    let before = ALLOCATIONS.get();
    read();
    ALLOCATIONS.get().wrapping_sub(before)
}

#[test]
fn measurement_excludes_other_threads_and_counts_the_reader() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let start = AtomicBool::new(false);
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !start.load(Ordering::Acquire) {
                std::hint::spin_loop();
            }
            drop(std::hint::black_box(Box::new(7_u32)));
            done.store(true, Ordering::Release);
        });
        let count = allocations(|| {
            start.store(true, Ordering::Release);
            while !done.load(Ordering::Acquire) {
                std::hint::spin_loop();
            }
        });
        assert_eq!(count, 0);
    });
    assert_eq!(
        allocations(|| drop(std::hint::black_box(Box::new(7_u32)))),
        1
    );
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
