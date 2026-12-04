//! TUI state model, pane navigation, and keybinding actions.

use crossterm::event::KeyCode;
use vapor_core::rank_accounts;
use vapor_proto::{AccountRecord, PoolSnapshot, ProviderKind};

use crate::graphics::GraphicsMode;

/// Currently focused pane in the Vapor TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivePane {
    Pool,
    Sessions,
}

/// Side-effecting user action emitted by key handling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TuiAction {
    /// Request an immediate quota probe across the pool.
    ProbeNow,
    /// Open the earned-reset claim URL for the selected account.
    OpenResetUrl(String),
}

/// Complete state for the interactive Vapor TUI.
#[derive(Debug, Clone)]
pub struct TuiState {
    pub snapshot: PoolSnapshot,
    pub active_pane: ActivePane,
    pub selected_account: usize,
    pub selected_session: usize,
    pub graphics_mode: GraphicsMode,
    pub rex_summary: String,
    pub daemon_label: String,
    pub status_message: Option<String>,
    pub should_quit: bool,
}

impl TuiState {
    /// Creates a new [`TuiState`] initialized from a [`PoolSnapshot`].
    pub fn new(
        snapshot: PoolSnapshot,
        graphics_mode: GraphicsMode,
        rex_summary: impl Into<String>,
        daemon_label: impl Into<String>,
    ) -> Self {
        Self {
            snapshot,
            active_pane: ActivePane::Pool,
            selected_account: 0,
            selected_session: 0,
            graphics_mode,
            rex_summary: rex_summary.into(),
            daemon_label: daemon_label.into(),
            status_message: None,
            should_quit: false,
        }
    }

    /// Replaces the current [`PoolSnapshot`] and clamps selections within bounds.
    pub fn update_snapshot(&mut self, snapshot: PoolSnapshot) {
        self.snapshot = snapshot;
        self.clamp_selections();
    }

    /// Returns accounts sorted by `vapor_core::rank_accounts` at the snapshot timestamp.
    pub fn ranked_accounts(&self) -> Vec<&AccountRecord> {
        rank_accounts(&self.snapshot.accounts, self.snapshot.generated_at_secs)
    }

    /// Returns the currently selected account in ranked display order, if any.
    pub fn selected_account_record(&self) -> Option<&AccountRecord> {
        let ranked = self.ranked_accounts();
        ranked.get(self.selected_account).copied()
    }

    /// Clamps selection indices to valid ranges for the current snapshot.
    pub fn clamp_selections(&mut self) {
        let account_len = self.snapshot.accounts.len();
        if account_len == 0 {
            self.selected_account = 0;
        } else if self.selected_account >= account_len {
            self.selected_account = account_len - 1;
        }

        let session_len = self.snapshot.leases.len();
        if session_len == 0 {
            self.selected_session = 0;
        } else if self.selected_session >= session_len {
            self.selected_session = session_len - 1;
        }
    }

    /// Processes a terminal keypress, mutating state and optionally emitting a [`TuiAction`].
    pub fn handle_key(&mut self, key: KeyCode) -> Option<TuiAction> {
        match key {
            KeyCode::Char('j') | KeyCode::Down => {
                self.move_selection_down();
                None
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.move_selection_up();
                None
            }
            KeyCode::Tab => {
                self.active_pane = match self.active_pane {
                    ActivePane::Pool => ActivePane::Sessions,
                    ActivePane::Sessions => ActivePane::Pool,
                };
                None
            }
            KeyCode::Char('p') => {
                self.status_message = Some("Probing pool usage...".to_string());
                Some(TuiAction::ProbeNow)
            }
            KeyCode::Char('r') => self.try_open_reset_url(),
            KeyCode::Char('g') => {
                self.graphics_mode = match self.graphics_mode {
                    GraphicsMode::KittyGraphics => GraphicsMode::UnicodeTruecolor,
                    GraphicsMode::UnicodeTruecolor => GraphicsMode::KittyGraphics,
                };
                self.status_message = Some(format!(
                    "Switched graphics mode to {}",
                    self.graphics_mode.badge()
                ));
                None
            }
            KeyCode::Char('q') | KeyCode::Esc => {
                self.should_quit = true;
                None
            }
            _ => None,
        }
    }

    fn move_selection_down(&mut self) {
        match self.active_pane {
            ActivePane::Pool => {
                let len = self.snapshot.accounts.len();
                if len > 0 {
                    self.selected_account = (self.selected_account + 1).min(len - 1);
                }
            }
            ActivePane::Sessions => {
                let len = self.snapshot.leases.len();
                if len > 0 {
                    self.selected_session = (self.selected_session + 1).min(len - 1);
                }
            }
        }
    }

    fn move_selection_up(&mut self) {
        match self.active_pane {
            ActivePane::Pool => {
                self.selected_account = self.selected_account.saturating_sub(1);
            }
            ActivePane::Sessions => {
                self.selected_session = self.selected_session.saturating_sub(1);
            }
        }
    }

    fn try_open_reset_url(&mut self) -> Option<TuiAction> {
        let selected = self.selected_account_record()?;
        let has_reset = selected
            .usage
            .as_ref()
            .is_some_and(|u| u.earned_reset_available);

        if !has_reset {
            self.status_message = Some(format!("No earned reset available for {}", selected.label));
            return None;
        }

        let meta_key = format!("reset_url:{}", selected.id.0);
        let url = self
            .snapshot
            .metadata
            .get(&meta_key)
            .cloned()
            .unwrap_or_else(|| default_reset_url(selected.provider).to_string());

        self.status_message = Some(format!("Opening earned reset for {}", selected.label));
        Some(TuiAction::OpenResetUrl(url))
    }
}

fn default_reset_url(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::Claude => "https://claude.ai/settings/usage",
        ProviderKind::Codex => "https://chatgpt.com/codex/settings/usage",
        ProviderKind::Antigravity => "https://aistudio.google.com/usage",
    }
}
