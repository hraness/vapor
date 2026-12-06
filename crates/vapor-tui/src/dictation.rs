//! Interactive terminal dictation. The child owns capture and never dispatches text.
use crate::TuiState;
use serde::Deserialize;
use std::{
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{Receiver, Sender, TryRecvError, channel},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use vapor_app_core::InputMode;

/// One line of the native recorder protocol. Each preview replaces the previous partial.
#[derive(Deserialize)]
#[serde(tag = "kind", content = "text", rename_all = "lowercase")]
pub enum SpeechEvent {
    Recording(String),
    Preview(String),
    Final(String),
    Error(String),
}

impl SpeechEvent {
    pub fn apply(self, state: &mut TuiState, before: &str) -> bool {
        let done = matches!(self, Self::Final(_) | Self::Error(_));
        match self {
            Self::Recording(_) => {
                state.status_message = Some("Listening · release or press F2 to finish".into())
            }
            Self::Preview(text) | Self::Final(text) => {
                if state.editor == InputMode::Composer {
                    state.draft = [before.trim_end(), text.trim()]
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ");
                }
                if done {
                    state.status_message = Some("Dictation finished · Enter to dispatch".into());
                }
            }
            Self::Error(message) => state.status_message = Some(message),
        }
        done
    }
}

/// The terminal guard is dropped before this owner joins. Slow or incompatible helpers
/// therefore cannot strand the shell in raw mode or block interactive redraws.
pub(crate) struct RecorderReaper {
    sender: Option<Sender<Child>>,
    worker: Option<JoinHandle<()>>,
}
impl RecorderReaper {
    pub(crate) fn new() -> Self {
        let (sender, retired) = channel();
        let worker = thread::spawn(move || {
            for child in retired {
                reap(child, Duration::from_millis(400));
            }
        });
        Self {
            sender: Some(sender),
            worker: Some(worker),
        }
    }
}
impl Drop for RecorderReaper {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
fn reap(mut child: Child, grace: Duration) {
    fn exited(child: &mut Child, grace: Duration) -> bool {
        let deadline = Instant::now() + grace;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return true,
                Err(_) => return false,
                Ok(None) if Instant::now() >= deadline => return false,
                Ok(None) => thread::sleep(Duration::from_millis(10)),
            }
        }
    }
    if exited(&mut child, grace) {
        return;
    }
    #[cfg(unix)]
    {
        let _ = Command::new("/bin/kill")
            .args(["-TERM", &child.id().to_string()])
            .status();
        if exited(&mut child, grace) {
            return;
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

pub(crate) struct Dictation {
    child: Option<Child>,
    reaper: Sender<Child>,
    input: Option<ChildStdin>,
    events: Receiver<SpeechEvent>,
    before: String,
}

impl Dictation {
    pub(crate) fn start(state: &mut TuiState, reaper: &RecorderReaper) -> Result<Self, String> {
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
        let plist = binary
            .parent()
            .and_then(|macos| macos.parent())
            .ok_or("Invalid Vapor.app layout")?
            .join("Info.plist");
        let version = Command::new("/usr/bin/plutil")
            .args([
                "-extract",
                "VaporTerminalDictationProtocol",
                "raw",
                "-o",
                "-",
            ])
            .arg(plist)
            .output()
            .map_err(|e| e.to_string())?;
        if !version.status.success() || String::from_utf8_lossy(&version.stdout).trim() != "1" {
            return Err("Update Vapor for Mac to enable terminal dictation.".into());
        }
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
            child: Some(child),
            reaper: reaper.sender.as_ref().ok_or("Recorder shut down")?.clone(),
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
                Ok(event) => {
                    if event.apply(state, &self.before) {
                        return true;
                    }
                }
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
        if let Some(child) = self.child.take() {
            let _ = self.reaper.send(child);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::GraphicsMode;
    #[test]
    fn a_stuck_owned_helper_is_reaped_after_its_input_is_closed() {
        let child = Command::new("/bin/sleep").arg("10").spawn().unwrap();
        let start = Instant::now();
        reap(child, Duration::from_millis(10));
        assert!(start.elapsed() < Duration::from_secs(3));
    }
    #[test]
    fn a_preview_is_replaced_by_final_text_without_dispatch() {
        let (send, events) = channel();
        let reaper = RecorderReaper::new();
        let mut capture = Dictation {
            child: Some(Command::new("true").spawn().unwrap()),
            reaper: reaper.sender.as_ref().unwrap().clone(),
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
        send.send(SpeechEvent::Preview("the chan".into())).unwrap();
        assert!(!capture.update(&mut state));
        assert_eq!(state.draft, "Please review the chan");
        send.send(SpeechEvent::Final("the changes".into())).unwrap();
        assert!(capture.update(&mut state));
        assert_eq!(state.draft, "Please review the changes");
        assert_eq!(state.editor, InputMode::Composer);
    }
}
