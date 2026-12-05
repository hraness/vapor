//! The question a provider client asks at launch before it works in a folder.
//!
//! Claude Code, Codex and Antigravity each draw it differently, and each layout has its own
//! reader. What an answer needs is the same for all three: how many choices there are, the
//! one that grants access, the one the pointer is on, and the folders the question names.
//!
//! A reading is structural. The question must be what the terminal is waiting on: the last
//! block on the screen, drawn in full, with exactly one pointer and an accepting choice in
//! the client's own narrow wording. A question that is only quoted in a conversation, a
//! dialog that grants more (bypassing permissions, approving an MCP server or managed
//! settings, trusting every subfolder), and a screen that is half drawn or cut off all read
//! as `None`.
//!
//! # Answering
//!
//! [`FolderQuestion::next_step`] names one key. Current Claude Code opens with the pointer
//! on "No, exit", so accepting is an arrow key and then Enter; Codex and Antigravity open on
//! the accepting choice. The caller sends that one key, waits for the screen to change, and
//! reads again: Enter is only ever offered while the pointer is drawn on the accepting
//! choice, and a digit is never offered. Because a reading is a plain value, a caller can
//! act once per distinct reading and so never repeats a key the client has not drawn yet.
//!
//! Before answering, check [`FolderQuestion::names_only`] against the folder the session
//! was started in.

use crate::classify::ProviderKind;
use crate::screen::VtScreen;
use crate::{antigravity_screen, claude_screen, codex_screen};

/// A client's question about working in a folder, as currently displayed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderQuestion {
    /// The client whose layout was read.
    pub provider: ProviderKind,
    /// Folder paths the dialog names, so the caller can verify it is the session's own cwd.
    /// Claude Code and Antigravity name one. Codex names the session's folder and, below a
    /// repository's root, the root its answer is saved for; a short terminal can leave it
    /// with one name or none. Codex names are stored without whitespace and may be
    /// shortened with an ellipsis: compare them with [`FolderQuestion::names_only`].
    pub folders: Vec<String>,
    /// Index of the choice the pointer is on.
    pub selected: usize,
    /// Index of the choice that accepts.
    pub accept: usize,
    /// How many choices the question offers.
    pub choice_count: usize,
}

/// One key toward accepting a folder question.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FolderStep {
    /// The pointer is on the accepting choice: Enter answers.
    Confirm,
    /// Move the pointer one row down, toward the accepting choice.
    MoveDown,
    /// Move the pointer one row up, toward the accepting choice.
    MoveUp,
}

impl FolderStep {
    /// The bytes of this key in normal cursor-key mode: carriage return, or the CSI arrow.
    #[must_use]
    pub const fn key_bytes(self) -> &'static [u8] {
        match self {
            Self::Confirm => b"\r",
            Self::MoveDown => b"\x1b[B",
            Self::MoveUp => b"\x1b[A",
        }
    }
}

impl FolderQuestion {
    /// The next key toward accepting the question. One key at a time: read the redrawn
    /// screen before asking again.
    #[must_use]
    pub fn next_step(&self) -> FolderStep {
        match self.selected.cmp(&self.accept) {
            std::cmp::Ordering::Equal => FolderStep::Confirm,
            std::cmp::Ordering::Less => FolderStep::MoveDown,
            std::cmp::Ordering::Greater => FolderStep::MoveUp,
        }
    }

    /// Whether every folder the question shows is one of `allowed`. `None` when it shows
    /// none, which leaves the folder unverified.
    ///
    /// Pass the folder the session was started in, in each spelling the client may print
    /// (as given and resolved, such as `/tmp/x` and `/private/tmp/x`), and for Codex the
    /// root of the repository that folder belongs to. A trailing slash is ignored. Claude
    /// Code and Antigravity names are compared exactly; Codex names are compared without
    /// whitespace and may be shortened in the middle.
    #[must_use]
    pub fn names_only<S: AsRef<str>>(&self, allowed: &[S]) -> Option<bool> {
        if self.folders.is_empty() {
            return None;
        }
        Some(self.folders.iter().all(|name| {
            allowed.iter().any(|folder| match self.provider {
                ProviderKind::Codex => codex_shows(name, folder.as_ref()),
                ProviderKind::ClaudeCode | ProviderKind::Antigravity => {
                    name.trim_end_matches('/') == folder.as_ref().trim_end_matches('/')
                }
            })
        }))
    }
}

/// Whether `shown`, a name as Codex displays it without whitespace, is `folder`. Codex
/// shortens a name that has no room to its first folders, an ellipsis and its last ones.
fn codex_shows(shown: &str, folder: &str) -> bool {
    let folder: String = folder.chars().filter(|c| !c.is_whitespace()).collect();
    let (shown, folder) = (shown.trim_end_matches('/'), folder.trim_end_matches('/'));
    if shown == folder {
        return true;
    }
    shown.split_once('…').is_some_and(|(first, last)| {
        first.ends_with('/')
            && last.starts_with('/')
            && !last.contains('…')
            && folder.len() > first.len() + last.len()
            && folder.starts_with(first)
            && folder.ends_with(last)
    })
}

/// The folder question `screen` is waiting on, in `provider`'s layout.
///
/// `None` unless the screen ends in exactly one well-formed, fully drawn folder question.
/// Besides what [`read_folder_question_lines`] checks, the screen must be between frames
/// ([`VtScreen::frame_complete`]) and drawn at its current width
/// ([`VtScreen::drawn_since_resize`]): after a resize the grid holds rows cut to the new
/// width, not ones the client drew for it, so nothing is read until the client draws again.
#[must_use]
pub fn read_folder_question(provider: ProviderKind, screen: &VtScreen) -> Option<FolderQuestion> {
    if !screen.frame_complete() || !screen.drawn_since_resize() {
        return None;
    }
    read(provider, &screen.visible_lines(), Some(screen.cols()))
}

/// The folder question that `lines`, the whole of a terminal `cols` wide, are waiting on,
/// in `provider`'s layout. A choice, a hint or a folder name that reaches the last column
/// may have been cut off, and is not read.
#[must_use]
pub fn read_folder_question_lines(
    provider: ProviderKind,
    lines: &[String],
    cols: usize,
) -> Option<FolderQuestion> {
    read(provider, lines, Some(cols))
}

/// The folder question on a terminal `columns` wide, or of unknown width. A reading without
/// the width cannot tell whether a row reaches the last column.
pub(crate) fn read(
    provider: ProviderKind,
    lines: &[String],
    columns: Option<usize>,
) -> Option<FolderQuestion> {
    match provider {
        ProviderKind::ClaudeCode => {
            let question = claude_screen::folder_question(lines, columns)?;
            Some(FolderQuestion {
                provider,
                folders: vec![question.folder],
                selected: question.selected,
                accept: question.accept,
                choice_count: 2,
            })
        }
        ProviderKind::Codex => {
            let question = codex_screen::folder_question(lines)?;
            Some(FolderQuestion {
                provider,
                folders: question.own.into_iter().chain(question.root).collect(),
                selected: question.selected,
                accept: question.accept,
                choice_count: question.choice_count,
            })
        }
        ProviderKind::Antigravity => {
            let question = antigravity_screen::folder_question(lines, columns)?;
            Some(FolderQuestion {
                provider,
                folders: vec![question.folder.to_owned()],
                selected: question.selected,
                accept: antigravity_screen::FOLDER_ACCEPT,
                choice_count: 2,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(provider: ProviderKind, selected: usize, accept: usize) -> FolderQuestion {
        FolderQuestion {
            provider,
            folders: Vec::new(),
            selected,
            accept,
            choice_count: 2,
        }
    }

    #[test]
    fn accepting_moves_the_pointer_before_it_confirms() {
        // Claude Code focuses its declining choice: one arrow, then Enter.
        let focused_no = asked(ProviderKind::ClaudeCode, 0, 1);
        assert_eq!(focused_no.next_step(), FolderStep::MoveDown);
        assert_eq!(focused_no.next_step().key_bytes(), b"\x1b[B");
        let focused_yes = asked(ProviderKind::ClaudeCode, 1, 1);
        assert_eq!(focused_yes.next_step(), FolderStep::Confirm);
        assert_eq!(focused_yes.next_step().key_bytes(), b"\r");
        // Codex and Antigravity focus the accepting choice. Moved off it, the way back is up.
        let below = asked(ProviderKind::Codex, 1, 0);
        assert_eq!(below.next_step(), FolderStep::MoveUp);
        assert_eq!(below.next_step().key_bytes(), b"\x1b[A");
        assert_eq!(
            asked(ProviderKind::Antigravity, 0, 0).next_step(),
            FolderStep::Confirm
        );
    }

    #[test]
    fn every_folder_a_question_shows_has_to_be_one_the_session_may_accept() {
        let mut question = asked(ProviderKind::ClaudeCode, 0, 1);
        assert_eq!(question.names_only(&["/work/app"]), None);
        question.folders = vec!["/work/app".into()];
        assert_eq!(question.names_only(&["/work/app"]), Some(true));
        assert_eq!(question.names_only(&["/work/app/"]), Some(true));
        assert_eq!(
            question.names_only(&["/private/work/app", "/work/app"]),
            Some(true)
        );
        assert_eq!(question.names_only(&["/work/other"]), Some(false));
        assert_eq!(question.names_only::<&str>(&[]), Some(false));
        // A space within Claude's reconstructed path distinguishes two folders.
        question.folders = vec!["/work/alongname/app".into()];
        assert_eq!(question.names_only(&["/work/a long name/app"]), Some(false));

        // Codex names the repository its answer is saved for. Both names have to fit.
        question.provider = ProviderKind::Codex;
        question.folders = vec!["/work/app/pkg".into(), "/work/app".into()];
        assert_eq!(
            question.names_only(&["/work/app/pkg", "/work/app"]),
            Some(true)
        );
        assert_eq!(question.names_only(&["/work/app/pkg"]), Some(false));
        assert_eq!(question.names_only(&["/work/app"]), Some(false));
        // A short terminal drops the session's own folder and keeps the repository.
        question.folders = vec!["/work/app".into()];
        assert_eq!(
            question.names_only(&["/work/app/pkg", "/work/app"]),
            Some(true)
        );
        assert_eq!(
            question.names_only(&["/work/app/pkg", "/work/other"]),
            Some(false)
        );
        // Codex shows a name without its whitespace.
        question.folders = vec!["/work/alongname/app".into()];
        assert_eq!(question.names_only(&["/work/a long name/app"]), Some(true));
    }

    #[test]
    fn a_shortened_name_fits_only_a_folder_with_its_first_and_last_parts() {
        let shown = "/Volumes/work/…/checkouts/app";
        for folder in [
            "/Volumes/work/code/checkouts/app",
            "/Volumes/work/a/b/c/checkouts/app/",
            "/Volumes/work/with space/checkouts/app",
        ] {
            assert!(codex_shows(shown, folder), "{folder}");
        }
        for folder in [
            "/Volumes/work/checkouts/app",
            "/Volumes/other/code/checkouts/app",
            "/Volumes/work/code/checkouts/other",
            "/Volumes/work/code/checkouts/app/pkg",
            "/Volumes/work/code/more-checkouts/app",
        ] {
            assert!(!codex_shows(shown, folder), "{folder}");
        }
        // Only the client's own shortening is read: whole folders left out of the middle.
        for shown in [
            "/Volumes/wo…uts/app",
            "…/checkouts/app",
            "/Volumes/work/…",
            "/a/…/b/…/c",
        ] {
            assert!(
                !codex_shows(shown, "/Volumes/work/code/checkouts/app"),
                "{shown}"
            );
            assert!(!codex_shows(shown, "/a/x/b/y/c"), "{shown}");
        }
        // A folder really named with an ellipsis is itself.
        assert!(codex_shows("/work/to…do", "/work/to…do"));
    }

    fn drawn(screen: &mut VtScreen, accept: &str) {
        let rule = "─".repeat(80);
        let rows = [
            "",
            &rule,
            " Accessing workspace:",
            "",
            " /work/app",
            "",
            " Trusting this folder loads .claude/settings.json.",
            "",
            " ❯ No, exit",
            &format!("   {accept}"),
        ];
        screen.feed(format!("\x1b[H\x1b[2J{}", rows.join("\r\n")).as_bytes());
    }

    const CLAUDE_ACCEPT: &str = "Yes, I trust this folder";

    #[test]
    fn after_a_resize_nothing_is_read_until_the_client_draws_again() {
        let read = |screen: &VtScreen| read_folder_question(ProviderKind::ClaudeCode, screen);
        let mut screen = VtScreen::new(12, 120, 0);
        drawn(&mut screen, CLAUDE_ACCEPT);
        assert!(read(&screen).is_some());
        screen.resize(12, 120);
        assert!(read(&screen).is_some(), "the same size");
        // More or fewer rows cut no row short.
        screen.resize(14, 120);
        assert!(read(&screen).is_some(), "taller");
        screen.resize(14, 100);
        assert!(
            read_folder_question_lines(ProviderKind::ClaudeCode, &screen.visible_lines(), 100)
                .is_some()
        );
        assert_eq!(read(&screen), None);
        screen.feed(b"");
        assert_eq!(read(&screen), None);
        screen.feed(b"\x1b[?25h");
        assert_eq!(read(&screen), None);
        // A change of height keeps the rows unread.
        screen.resize(13, 100);
        assert_eq!(read(&screen), None);
        drawn(&mut screen, CLAUDE_ACCEPT);
        assert!(read(&screen).is_some());

        // The grid cuts rows and does not re-wrap them. Cut to 28 columns, a wider choice
        // reads as the client's own label.
        let mut screen = VtScreen::new(12, 120, 0);
        drawn(&mut screen, "Yes, I trust this folder and every subfolder");
        assert_eq!(read(&screen), None);
        screen.resize(12, 28);
        let cut = read_folder_question_lines(ProviderKind::ClaudeCode, &screen.visible_lines(), 28)
            .expect("the cut rows");
        assert_eq!((cut.selected, cut.accept), (0, 1));
        assert_eq!(read(&screen), None);
    }

    #[test]
    fn nothing_is_read_inside_a_frame_the_client_is_still_drawing() {
        let read = |screen: &VtScreen| read_folder_question(ProviderKind::ClaudeCode, screen);
        let mut screen = VtScreen::new(12, 120, 0);
        screen.feed(b"\x1b[?2026h");
        drawn(&mut screen, CLAUDE_ACCEPT);
        assert_eq!(read(&screen), None, "inside a synchronized update");
        screen.feed(b"\x1b[?2026l");
        assert!(read(&screen).is_some());
        // An escape sequence or a character cut off by the end of a read.
        screen.feed(b"\x1b[");
        assert_eq!(read(&screen), None);
        screen.feed(b"m");
        assert!(read(&screen).is_some());
        screen.feed(&"❯".as_bytes()[..1]);
        assert_eq!(read(&screen), None);
    }
}
