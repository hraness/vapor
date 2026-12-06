//! TUI state model, pane navigation, and keybinding actions.

use crossterm::event::{KeyCode, KeyModifiers};
use vapor_app_core::{
    InputMode, KeyIntent, KeyStroke, SessionBrowser, SessionPresentation, WorkspaceTab,
    resolve_key_intent,
};
use vapor_core::rank_accounts;
use vapor_proto::{AccountRecord, PoolSnapshot, ProviderKind};
use vapor_proto::{PluginInfo, TaskRecord, ViewNode, ViewportClass};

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
    LoadForum,
    LoadIcons(Vec<String>),
    LoadVisuals(Vec<String>),
    LoadPlugins,
    OpenWorkspacePage(vapor_proto::WorkspacePage),
    Dispatch(String),
    Rename {
        id: String,
        host: Option<String>,
        title: String,
    },
    /// Open the earned-reset claim URL for the selected account.
    OpenResetUrl(String),
}

/// Complete state for the interactive Vapor TUI.
#[derive(Debug, Clone)]
pub struct TuiState {
    pub snapshot: PoolSnapshot,
    pub workspace: WorkspaceTab,
    pub editor: InputMode,
    pub draft: String,
    pub detail_open: bool,
    pub forum: Option<ViewNode>,
    pub forum_thread: Option<String>,
    pub forum_selection: usize,
    pub plugins: Vec<PluginInfo>,
    pub workspace_pages: Vec<vapor_proto::WorkspacePage>,
    pub workspace_page: Option<(vapor_proto::WorkspacePage, ViewNode)>,
    pub page_host: Option<String>,
    pub page_link: Option<String>,
    pub terminal_links: bool,
    pub(crate) frame: std::cell::RefCell<crate::pointer::FrameCtx>,
    pub(crate) hover: Option<crate::pointer::WidgetId>,
    pub page_selection: usize,
    pub page_scroll: std::cell::Cell<u16>,
    pub(crate) tasks: Vec<TaskRecord>,
    browser: SessionBrowser,
    pub sessions: SessionPresentation,
    editing_task: Option<(String, Option<String>)>,
    pub slots: std::collections::BTreeMap<String, std::collections::BTreeMap<String, ViewNode>>,
    pub(crate) menu_selection: usize,
    pub(crate) icons: std::collections::HashMap<String, String>,
    pub active_pane: ActivePane,
    pub selected_account: usize,
    pub selected_session: usize,
    pub(crate) canvas: std::cell::RefCell<crate::canvas::CanvasCache>,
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
            workspace: WorkspaceTab::Pool,
            editor: InputMode::Normal,
            draft: String::new(),
            detail_open: false,
            forum: None,
            forum_thread: None,
            forum_selection: 0,
            plugins: Vec::new(),
            workspace_pages: Vec::new(),
            workspace_page: None,
            page_host: None,
            page_link: None,
            terminal_links: false,
            frame: Default::default(),
            hover: None,
            page_selection: 0,
            page_scroll: std::cell::Cell::new(0),
            tasks: Vec::new(),
            browser: SessionBrowser::new(),
            sessions: SessionBrowser::new().present(&[], ViewportClass::Regular),
            editing_task: None,
            icons: Default::default(),
            slots: Default::default(),
            menu_selection: 0,
            active_pane: ActivePane::Pool,
            selected_account: 0,
            selected_session: 0,
            canvas: Default::default(),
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
        self.handle_modified_key(key, KeyModifiers::empty())
    }

    pub fn update_tasks(&mut self, tasks: Vec<TaskRecord>) {
        self.tasks = tasks;
        self.present();
    }

    pub(crate) fn present(&mut self) {
        self.sessions = self.browser.present(&self.tasks, ViewportClass::Regular);
    }

    /// Check the content address and dimensions before forwarding an icon to the terminal.
    pub fn cache_icon(&mut self, sha: String, png: &[u8]) {
        use sha2::{Digest, Sha256};
        if png.len() > 128 * 1024
            || png.len() < 24
            || !png.starts_with(b"\x89PNG\r\n\x1a\n")
            || png[12..16] != *b"IHDR"
            || png[16..24] != [0, 0, 0, 128, 0, 0, 0, 128]
            || format!("{:x}", Sha256::digest(png)) != sha
        {
            return;
        }
        let Ok(image) = tiny_skia::Pixmap::decode_png(png) else {
            return;
        };
        let id = u32::from_str_radix(&sha[..8], 16).unwrap_or(3).max(3);
        if let Ok(encoded) = crate::graphics::encode_kitty_png(id, &image, 2, 1) {
            if self.icons.len() >= 128 {
                self.icons.clear();
            }
            self.icons.insert(sha, encoded);
        }
    }

    pub fn missing_icons(&self, area: ratatui::layout::Rect) -> Vec<String> {
        if self.graphics_mode != GraphicsMode::KittyGraphics {
            return vec![];
        }
        crate::workspace::visible_icons(self, area)
            .into_iter()
            .map(|(_, _, sha)| sha)
            .filter(|sha| {
                sha.len() == 64
                    && sha.bytes().all(|c| c.is_ascii_hexdigit())
                    && !self.icons.contains_key(*sha)
            })
            .take(8)
            .map(str::to_owned)
            .collect()
    }

    /// Bracketed paste edits the draft. Only explicit confirmation can dispatch it.
    pub fn paste_draft(&mut self, text: &str) {
        if self.editor != InputMode::Composer {
            return;
        }
        let mut chars = text.chars().peekable();
        while let Some(mut ch) = chars.next() {
            if ch == '\r' {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                ch = '\n';
            }
            if ch == '\t' {
                ch = ' ';
            }
            if ch.is_control() && ch != '\n' {
                continue;
            }
            if self.draft.len().saturating_add(ch.len_utf8()) > 64 * 1024 {
                break;
            }
            self.draft.push(ch);
        }
    }

    pub(crate) fn select_session(&mut self, id: &str) {
        self.browser.select_task_id(Some(id.to_owned()));
        self.present();
    }

    pub fn selected_task(&self) -> Option<&TaskRecord> {
        self.tasks
            .iter()
            .find(|task| Some(&task.id) == self.sessions.selected_task_id.as_ref())
    }

    pub fn accept_task(&mut self, task: TaskRecord) {
        self.browser.select_task_id(Some(task.id.clone()));
        self.tasks
            .retain(|row| row.id != task.id || row.host_id != task.host_id);
        self.tasks.push(task);
        self.editor = InputMode::Normal;
        self.draft.clear();
        self.present();
    }

    pub fn forum_threads(&self) -> &[vapor_proto::ViewListItem] {
        if let Some(ViewNode::SectionList { sections }) = &self.forum {
            return sections
                .iter()
                .find(|s| s.id == "threads")
                .map_or(&[], |s| &s.items);
        }
        &[]
    }

    fn prefix_draft_lines(&mut self, prefix: &str) {
        let lines = self.draft.split('\n').count();
        if self
            .draft
            .len()
            .saturating_add(lines.saturating_mul(prefix.len()))
            > 256 * 1024
        {
            self.status_message = Some("Draft is too large for this transform".into());
            return;
        }
        self.draft = self
            .draft
            .split('\n')
            .map(|line| format!("{prefix}{line}"))
            .collect::<Vec<_>>()
            .join("\n");
    }

    pub fn handle_modified_key(
        &mut self,
        key: KeyCode,
        modifiers: KeyModifiers,
    ) -> Option<TuiAction> {
        if self.editor == InputMode::Composer
            && let KeyCode::F(key) = key
        {
            if let Some((_, action)) = crate::workspace::DRAFT_ACTIONS
                .iter()
                .find(|(n, _)| *n == key)
                && crate::workspace::draft_action_label(self, action).is_some()
            {
                match *action {
                    "composer.trim" => self.draft = self.draft.trim().to_owned(),
                    "composer.quote" => self.prefix_draft_lines("> "),
                    "composer.bullets" => self.prefix_draft_lines("- "),
                    _ => {}
                }
            }
            return None;
        }
        let name = match key {
            KeyCode::Char(c) => c.to_string(),
            KeyCode::Backspace => "Backspace".into(),
            KeyCode::Enter => "Enter".into(),
            KeyCode::Esc => "Esc".into(),
            KeyCode::Tab => "Tab".into(),
            KeyCode::Down => "Down".into(),
            KeyCode::Up => "Up".into(),
            _ => return None,
        };
        let intent = resolve_key_intent(&KeyStroke {
            key: name,
            mode: self.editor,
            ctrl: modifiers.contains(KeyModifiers::CONTROL),
            meta: modifiers.contains(KeyModifiers::SUPER),
            alt: modifiers.contains(KeyModifiers::ALT),
            shift: modifiers.contains(KeyModifiers::SHIFT),
        });
        if self.editor != InputMode::Normal {
            match intent {
                KeyIntent::Dismiss => {
                    if self.editor == InputMode::Search {
                        self.browser.set_query("");
                        self.present();
                    }
                    self.editor = InputMode::Normal;
                    self.draft.clear();
                }
                KeyIntent::Confirm => match self.editor {
                    InputMode::Search => self.editor = InputMode::Normal,
                    InputMode::Composer if !self.draft.trim().is_empty() => {
                        return Some(TuiAction::Dispatch(self.draft.trim().to_owned()));
                    }
                    InputMode::Rename => {
                        let (id, host) = self.editing_task.clone()?;
                        return Some(TuiAction::Rename {
                            id,
                            host,
                            title: self.draft.trim().to_owned(),
                        });
                    }
                    InputMode::ContextMenu => {
                        match crate::workspace::menu_items(self)
                            .get(self.menu_selection)
                            .map(|(id, _)| id.as_str())
                        {
                            Some("session.open") => {
                                self.editor = InputMode::Normal;
                                self.detail_open = true;
                            }
                            Some("session.rename") => self.begin_rename(),
                            Some("composer.open") => {
                                self.editor = InputMode::Composer;
                                self.draft.clear();
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                },
                KeyIntent::SelectNext | KeyIntent::SelectPrev
                    if self.editor == InputMode::ContextMenu =>
                {
                    let count = crate::workspace::menu_items(self).len();
                    if count > 0 {
                        self.menu_selection = if intent == KeyIntent::SelectNext {
                            (self.menu_selection + 1) % count
                        } else {
                            (self.menu_selection + count - 1) % count
                        };
                    }
                }
                KeyIntent::SelectNext | KeyIntent::SelectPrev
                    if self.editor == InputMode::Search =>
                {
                    self.browser.move_selection(
                        &self.tasks,
                        if intent == KeyIntent::SelectNext {
                            1
                        } else {
                            -1
                        },
                    );
                    self.present();
                }
                KeyIntent::Backspace => {
                    self.draft.pop();
                }
                KeyIntent::InsertText(c) => self.draft.push_str(&c),
                _ => {}
            }
            if self.editor == InputMode::Search {
                self.browser.set_query(&self.draft);
                self.present();
            }
            return None;
        }
        match intent {
            KeyIntent::SwitchTab(tab) => {
                self.workspace = tab;
                self.workspace_page = None;
                self.page_scroll.set(0);
                return match tab {
                    WorkspaceTab::Forum => Some(TuiAction::LoadForum),
                    WorkspaceTab::Plugins => Some(TuiAction::LoadPlugins),
                    _ => None,
                };
            }
            KeyIntent::OpenComposer | KeyIntent::OpenSearch => {
                self.workspace = WorkspaceTab::Sessions;
                self.editor = if intent == KeyIntent::OpenSearch {
                    InputMode::Search
                } else {
                    InputMode::Composer
                };
                self.draft = if self.editor == InputMode::Search {
                    self.browser.query().to_string()
                } else {
                    String::new()
                };
                return None;
            }
            _ => {}
        }
        if self.workspace != WorkspaceTab::Pool {
            match intent {
                KeyIntent::SelectNext | KeyIntent::SelectPrev => {
                    let delta = if intent == KeyIntent::SelectNext {
                        1
                    } else {
                        -1
                    };
                    if self.workspace == WorkspaceTab::Sessions {
                        self.browser.move_selection(&self.tasks, delta);
                        self.present();
                    } else if self.workspace == WorkspaceTab::Plugins {
                        if self.workspace_page.is_some() {
                            self.page_scroll
                                .set(self.page_scroll.get().saturating_add_signed(delta as i16));
                        } else {
                            self.page_selection = self
                                .page_selection
                                .saturating_add_signed(delta)
                                .min(self.workspace_pages.len().saturating_sub(1));
                        }
                    } else if self.workspace == WorkspaceTab::Forum {
                        self.forum_selection = self
                            .forum_selection
                            .saturating_add_signed(delta)
                            .min(self.forum_threads().len().saturating_sub(1));
                    }
                }
                KeyIntent::Confirm
                    if self.workspace == WorkspaceTab::Plugins && self.workspace_page.is_none() =>
                {
                    return self
                        .workspace_pages
                        .get(self.page_selection)
                        .cloned()
                        .map(TuiAction::OpenWorkspacePage);
                }
                KeyIntent::Dismiss
                    if self.workspace == WorkspaceTab::Plugins && self.workspace_page.is_some() =>
                {
                    self.workspace_page = None;
                    self.page_scroll.set(0);
                    return Some(TuiAction::LoadPlugins);
                }
                KeyIntent::Confirm if self.workspace == WorkspaceTab::Forum => {
                    self.forum_thread =
                        Some(self.forum_threads().get(self.forum_selection)?.id.clone());
                    return Some(TuiAction::LoadForum);
                }
                KeyIntent::Dismiss
                    if self.workspace == WorkspaceTab::Forum && self.forum_thread.is_some() =>
                {
                    self.forum_thread = None;
                    return Some(TuiAction::LoadForum);
                }
                KeyIntent::Confirm | KeyIntent::CyclePane
                    if self.workspace == WorkspaceTab::Sessions =>
                {
                    self.detail_open = !self.detail_open
                }
                KeyIntent::Dismiss if self.detail_open => self.detail_open = false,
                KeyIntent::Dismiss
                    if self.workspace == WorkspaceTab::Sessions
                        && !self.browser.query().is_empty() =>
                {
                    self.browser.set_query("");
                    self.present();
                }
                KeyIntent::RenameSelected if self.workspace == WorkspaceTab::Sessions => {
                    self.begin_rename()
                }
                KeyIntent::OpenContextMenu
                    if self.workspace == WorkspaceTab::Sessions
                        && self.selected_task().is_some() =>
                {
                    self.menu_selection = 0;
                    self.editor = InputMode::ContextMenu
                }
                KeyIntent::ToggleGraphics => self.toggle_graphics(),
                KeyIntent::Dismiss | KeyIntent::Quit => self.should_quit = true,
                _ => {}
            }
            return None;
        }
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
                self.toggle_graphics();
                None
            }
            KeyCode::Char('q') | KeyCode::Esc => {
                self.should_quit = true;
                None
            }
            _ => None,
        }
    }

    fn begin_rename(&mut self) {
        if let Some(task) = self.selected_task() {
            if self.tasks.iter().filter(|row| row.id == task.id).count() != 1 {
                self.status_message = Some("Multiple hosts advertise this task. Use VAPOR_HOST_ID with vapor tasks rename.".into());
                return;
            }
            let title = task.title.clone();
            self.editing_task = Some((task.id.clone(), task.host_id.as_ref().map(|h| h.0.clone())));
            self.draft = title;
            self.editor = InputMode::Rename;
        }
    }

    fn toggle_graphics(&mut self) {
        self.graphics_mode = match self.graphics_mode {
            GraphicsMode::KittyGraphics => GraphicsMode::UnicodeTruecolor,
            GraphicsMode::UnicodeTruecolor => GraphicsMode::KittyGraphics,
        };
        self.status_message = Some(format!(
            "Switched graphics mode to {}",
            self.graphics_mode.badge()
        ));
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
