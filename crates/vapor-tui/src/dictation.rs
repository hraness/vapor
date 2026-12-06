//! Interactive terminal dictation. The child owns capture and never dispatches text.
use crate::TuiState;
use serde::Deserialize;
use std::{
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{Receiver, TryRecvError, channel},
};
use vapor_app_core::InputMode;

#[derive(Deserialize)]
struct SpeechEvent {
    kind: String,
    text: String,
}

pub(crate) struct Dictation {
    child: Child,
    input: Option<ChildStdin>,
    events: Receiver<SpeechEvent>,
    before: String,
}

impl Dictation {
    pub(crate) fn start(state: &mut TuiState) -> Result<Self, String> {
        let binaries = std::env::var_os("HOME")
            .map(|home| PathBuf::from(home).join("Applications/Vapor.app/Contents/MacOS/Vapor"))
            .into_iter()
            .chain([PathBuf::from(
                "/Applications/Vapor.app/Contents/MacOS/Vapor",
            )]);
        let binary = binaries
            .into_iter()
            .find(|path| path.is_file())
            .ok_or("Install Vapor for Mac to dictate a prompt.")?;
        let mut child = Command::new(binary)
            .arg("--dictate-prompt")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())?;
        let reader = BufReader::new(child.stdout.take().ok_or("Missing recorder output")?);
        let (send, events) = channel();
        std::thread::spawn(move || {
            for line in reader.lines().map_while(Result::ok) {
                if let Ok(event) = serde_json::from_str(&line)
                    && send.send(event).is_err()
                {
                    break;
                }
            }
        });
        let input = child.stdin.take();
        let before = state.draft.clone();
        state.status_message = Some("Starting the microphone…".into());
        Ok(Self {
            child,
            input,
            events,
            before,
        })
    }

    pub(crate) fn finish(&mut self) {
        if let Some(mut input) = self.input.take() {
            let _ = input.write_all(b"finish\n");
        }
    }

    /// Returns true once the helper finishes; polling never waits for inference.
    pub(crate) fn update(&mut self, state: &mut TuiState) -> bool {
        loop {
            match self.events.try_recv() {
                Ok(event) => match event.kind.as_str() {
                    "recording" => {
                        state.status_message =
                            Some("Listening · release or press F2 to finish".into())
                    }
                    "preview" | "final" => {
                        if state.editor == InputMode::Composer {
                            state.draft = [self.before.trim_end(), event.text.trim()]
                                .into_iter()
                                .filter(|s| !s.is_empty())
                                .collect::<Vec<_>>()
                                .join(" ");
                        }
                        if event.kind == "final" {
                            state.status_message =
                                Some("Dictation finished · Enter to dispatch".into());
                            return true;
                        }
                    }
                    "error" => {
                        state.status_message = Some(event.text);
                        return true;
                    }
                    _ => {}
                },
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => {
                    state.status_message =
                        Some("The recorder closed before returning a transcript.".into());
                    return true;
                }
            }
        }
    }
}

impl Drop for Dictation {
    fn drop(&mut self) {
        self.finish();
        let _ = self.child.wait();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::GraphicsMode;
    #[test]
    fn a_preview_is_replaced_by_final_text_without_dispatch() {
        let (send, events) = channel();
        let mut capture = Dictation {
            child: Command::new("true").spawn().unwrap(),
            input: None,
            events,
            before: "Please review".into(),
        };
        let mut state = TuiState::new(
            Default::default(),
            GraphicsMode::UnicodeTruecolor,
            String::new(),
            String::new(),
        );
        state.editor = InputMode::Composer;
        send.send(SpeechEvent {
            kind: "preview".into(),
            text: "the chan".into(),
        })
        .unwrap();
        assert!(!capture.update(&mut state));
        assert_eq!(state.draft, "Please review the chan");
        send.send(SpeechEvent {
            kind: "final".into(),
            text: "the changes".into(),
        })
        .unwrap();
        assert!(capture.update(&mut state));
        assert_eq!(state.draft, "Please review the changes");
        assert_eq!(state.editor, InputMode::Composer);
    }
}
