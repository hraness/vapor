//! Cross-surface `SessionBrowser`, `ProjectCatalog` git-worktree folder, and modal `KeyIntent`
//! resolver shared across `vapor-tui`, `Vapor.app`, and `VaporIOS`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use vapor_proto::{ProjectInfo, TaskRecord, TaskState, ViewportClass};

/// Top-level workspace navigation tab shared across TUI, Mac, and iOS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceTab {
    Sessions,
    Pool,
    Forum,
    Plugins,
}

impl WorkspaceTab {
    pub const ALL: [Self; 4] = [Self::Sessions, Self::Pool, Self::Forum, Self::Plugins];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Sessions => "Sessions",
            Self::Pool => "Pool",
            Self::Forum => "Forum",
            Self::Plugins => "Plugins",
        }
    }

    #[must_use]
    pub const fn number_shortcut(self) -> char {
        match self {
            Self::Sessions => '1',
            Self::Pool => '2',
            Self::Forum => '3',
            Self::Plugins => '4',
        }
    }
}

/// Canonical session status bucket matching `Vapor.app` (`Needs you` / `Working` / `Ready` / `Recent`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionBucket {
    NeedsYou,
    Working,
    Ready,
    Recent,
}

impl SessionBucket {
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::NeedsYou => "Needs you",
            Self::Working => "Working",
            Self::Ready => "Ready",
            Self::Recent => "Recent",
        }
    }

    #[must_use]
    pub fn classify(task: &TaskRecord) -> Self {
        if task.attention.is_some() && !matches!(task.state, TaskState::Exited | TaskState::Failed)
        {
            Self::NeedsYou
        } else if matches!(
            task.state,
            TaskState::Launching | TaskState::Working | TaskState::Waiting
        ) {
            Self::Working
        } else if task.state == TaskState::Idle {
            Self::Ready
        } else {
            Self::Recent
        }
    }
}

/// Presented session row with stable visual metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresentedSessionRow {
    pub task: TaskRecord,
    pub bucket: SessionBucket,
    pub selected: bool,
    pub icon_sha256: Option<String>,
    pub fallback_glyph: String,
    pub accent_hex: String,
}

/// Presented bucket section (`Needs you`, `Working`, `Ready`, `Recent`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresentedSessionSection {
    pub bucket: SessionBucket,
    pub title: String,
    pub rows: Vec<PresentedSessionRow>,
}

/// Complete cross-surface presentation model returned to TUI, macOS, and iOS.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPresentation {
    pub viewport: ViewportClass,
    pub query: String,
    pub total_matching: usize,
    pub selected_task_id: Option<String>,
    pub sections: Vec<PresentedSessionSection>,
}

/// Stateful `SessionBrowser` providing multi-word search and selection stability across live updates.
#[derive(Debug, Clone, Default)]
pub struct SessionBrowser {
    query: String,
    selected_task_id: Option<String>,
}

impl SessionBrowser {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn set_query(&mut self, query: impl Into<String>) {
        self.query = query.into();
    }

    #[must_use]
    pub fn selected_task_id(&self) -> Option<&str> {
        self.selected_task_id.as_deref()
    }

    pub fn select_task_id(&mut self, id: Option<String>) {
        self.selected_task_id = id;
    }

    /// Moves selection by `delta` (`+1` next, `-1` previous) in visual bucket display order.
    pub fn move_selection(&mut self, tasks: &[TaskRecord], delta: isize) -> Option<String> {
        let ordered = self.ordered_matching_ids(tasks);
        if ordered.is_empty() {
            self.selected_task_id = None;
            return None;
        }
        let cur_idx = self
            .selected_task_id
            .as_ref()
            .and_then(|id| ordered.iter().position(|x| x == id))
            .unwrap_or(0);
        let next_idx = (cur_idx as isize + delta).clamp(0, ordered.len() as isize - 1) as usize;
        let chosen = ordered[next_idx].clone();
        self.selected_task_id = Some(chosen.clone());
        Some(chosen)
    }

    /// Presents `tasks` grouped into `Needs you` / `Working` / `Ready` / `Recent`, keeping
    /// `selected_task_id` stable across live task reordering or insertions.
    pub fn present(
        &mut self,
        tasks: &[TaskRecord],
        viewport: ViewportClass,
    ) -> SessionPresentation {
        let tokens: Vec<String> = self
            .query
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();

        let mut buckets: [Vec<&TaskRecord>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
        for task in tasks {
            if !matches_query(task, &tokens) {
                continue;
            }
            let b = SessionBucket::classify(task);
            let idx = match b {
                SessionBucket::NeedsYou => 0,
                SessionBucket::Working => 1,
                SessionBucket::Ready => 2,
                SessionBucket::Recent => 3,
            };
            buckets[idx].push(task);
        }

        for list in &mut buckets {
            list.sort_by(|a, b| {
                b.updated_at_secs
                    .cmp(&a.updated_at_secs)
                    .then_with(|| a.id.cmp(&b.id))
            });
        }

        buckets[0].sort_by(|a, b| {
            a.attention
                .as_ref()
                .map(|v| v.since_secs)
                .cmp(&b.attention.as_ref().map(|v| v.since_secs))
                .then_with(|| a.id.cmp(&b.id))
        });

        let flat_ids: Vec<&str> = buckets
            .iter()
            .flat_map(|b| b.iter().map(|t| t.id.as_str()))
            .collect();

        if flat_ids.is_empty() {
            self.selected_task_id = None;
        } else if !self
            .selected_task_id
            .as_deref()
            .is_some_and(|sel| flat_ids.contains(&sel))
        {
            self.selected_task_id = Some(flat_ids[0].to_string());
        }

        let bucket_kinds = [
            SessionBucket::NeedsYou,
            SessionBucket::Working,
            SessionBucket::Ready,
            SessionBucket::Recent,
        ];
        let mut sections = Vec::new();
        for (kind, items) in bucket_kinds.into_iter().zip(buckets) {
            if items.is_empty() {
                continue;
            }
            let rows = items
                .into_iter()
                .map(|task| {
                    let (icon_sha256, fallback_glyph, accent_hex) = extract_session_art(task);
                    PresentedSessionRow {
                        selected: self.selected_task_id.as_deref() == Some(task.id.as_str()),
                        task: task.clone(),
                        bucket: kind,
                        icon_sha256,
                        fallback_glyph,
                        accent_hex,
                    }
                })
                .collect();
            sections.push(PresentedSessionSection {
                bucket: kind,
                title: kind.title().to_string(),
                rows,
            });
        }

        SessionPresentation {
            viewport,
            query: self.query.clone(),
            total_matching: flat_ids.len(),
            selected_task_id: self.selected_task_id.clone(),
            sections,
        }
    }

    fn ordered_matching_ids(&self, tasks: &[TaskRecord]) -> Vec<String> {
        let mut clone = self.clone();
        let pres = clone.present(tasks, ViewportClass::Regular);
        pres.sections
            .into_iter()
            .flat_map(|s| s.rows.into_iter().map(|r| r.task.id))
            .collect()
    }
}

fn matches_query(task: &TaskRecord, tokens: &[String]) -> bool {
    if tokens.is_empty() {
        return true;
    }
    use vapor_proto::AttentionKind;
    let attention = task.attention.as_ref();
    let kind = attention
        .map(|a| match a.kind {
            AttentionKind::Permission => "Permission",
            AttentionKind::Question => "Question",
            AttentionKind::Auth => "Sign-in",
            AttentionKind::Limit => "Limit",
            AttentionKind::Error => "Error",
        })
        .unwrap_or_default();
    let hay = [
        task.title.as_str(),
        task.project.as_str(),
        task.prompt.as_str(),
        task.headline.as_str(),
        task.provider.as_str(),
        task.cwd.as_str(),
        task.model.as_deref().unwrap_or_default(),
        attention.map(|a| a.message.as_str()).unwrap_or_default(),
        kind,
        task.account_id
            .as_ref()
            .map(|a| a.0.as_str())
            .unwrap_or_default(),
        task.host_id
            .as_ref()
            .map(|h| h.0.as_str())
            .unwrap_or_default(),
    ]
    .join("\n")
    .to_lowercase();
    tokens.iter().all(|tok| hay.contains(tok))
}

fn extract_session_art(task: &TaskRecord) -> (Option<String>, String, String) {
    if let Some(art) = task.facets.get("session-art") {
        let sha = art
            .get("icon_sha256")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let glyph = art
            .get("fallback_glyph")
            .and_then(|v| v.as_str())
            .unwrap_or("\u{f06a9}")
            .to_string();
        let hex = art
            .get("accent_hex")
            .and_then(|v| v.as_str())
            .unwrap_or("#e85d2a")
            .to_string();
        return (sha, glyph, hex);
    }
    let default_hex = match task.provider {
        vapor_proto::ProviderKind::Claude => "#e85d2a",
        vapor_proto::ProviderKind::Codex => "#3db89a",
        vapor_proto::ProviderKind::Antigravity => "#8b7cf6",
    };
    (None, "\u{f06a9}".to_string(), default_hex.to_string())
}

// =============================================================================
// ProjectCatalog Git-Worktree Folding
// =============================================================================

/// Repository group folding short-lived linked git worktrees under their parent repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoldedProjectGroup {
    pub repo_name: String,
    pub primary: ProjectInfo,
    pub worktrees: Vec<ProjectInfo>,
}

/// Folds linked git worktrees (`worktree_of: Some(repo)`) under their parent repository.
#[must_use]
pub fn fold_project_worktrees(projects: &[ProjectInfo]) -> Vec<FoldedProjectGroup> {
    let mut primaries: BTreeMap<String, ProjectInfo> = BTreeMap::new();
    let mut worktrees: BTreeMap<String, Vec<ProjectInfo>> = BTreeMap::new();

    for p in projects {
        if let Some(ref parent) = p.worktree_of {
            worktrees.entry(parent.clone()).or_default().push(p.clone());
        } else {
            primaries.insert(p.name.clone(), p.clone());
        }
    }

    // Ensure orphan worktrees whose main checkout wasn't listed still get a group header.
    for (repo, wts) in &worktrees {
        if !primaries.contains_key(repo)
            && let Some(first) = wts.first()
        {
            primaries.insert(
                repo.clone(),
                ProjectInfo {
                    facets: Default::default(),
                    facet_id: String::new(),
                    name: repo.clone(),
                    path: first.path.clone(),
                    active_rex_session: wts.iter().any(|w| w.active_rex_session),
                    host_id: first.host_id.clone(),
                    worktree_of: None,
                },
            );
        }
    }

    primaries
        .into_iter()
        .map(|(repo_name, primary)| {
            let mut wts = worktrees.remove(&repo_name).unwrap_or_default();
            wts.sort_by(|a, b| a.name.cmp(&b.name));
            FoldedProjectGroup {
                repo_name,
                primary,
                worktrees: wts,
            }
        })
        .collect()
}

// =============================================================================
// Unified KeyIntent Resolver
// =============================================================================

/// Active modal input context when resolving a keystroke.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputMode {
    #[default]
    Normal,
    Search,
    Composer,
    Rename,
    ContextMenu,
}

/// Platform-neutral keystroke descriptor from AppKit, UIKit, or Crossterm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyStroke {
    /// Key name: `"j"`, `"k"`, `"/"`, `"."`, `" "`, `"Enter"`, `"Esc"`, `"Tab"`, `"Up"`, `"Down"`, `"Backspace"`, etc.
    pub key: String,
    #[serde(default)]
    pub meta: bool,
    #[serde(default)]
    pub ctrl: bool,
    #[serde(default)]
    pub alt: bool,
    #[serde(default)]
    pub shift: bool,
    #[serde(default)]
    pub mode: InputMode,
}

/// Canonical semantic action emitted by [`resolve_key_intent`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "intent", content = "arg", rename_all = "snake_case")]
pub enum KeyIntent {
    SelectNext,
    SelectPrev,
    SwitchTab(WorkspaceTab),
    CyclePane,
    OpenSearch,
    OpenComposer,
    RenameSelected,
    OpenContextMenu,
    ToggleVoiceDictation,
    ProbePool,
    ToggleGraphics,
    Confirm,
    Dismiss,
    Quit,
    InsertText(String),
    Backspace,
    Noop,
}

/// Resolves a platform [`KeyStroke`] into a deterministic [`KeyIntent`].
#[must_use]
pub fn resolve_key_intent(stroke: &KeyStroke) -> KeyIntent {
    let k = stroke.key.as_str();

    // Global chords active in every mode (including inside Composer / Search!).
    if stroke.ctrl && (k == " " || k == "Space" || k == "\0") {
        return KeyIntent::ToggleVoiceDictation;
    }
    if stroke.meta {
        return match k.to_ascii_lowercase().as_str() {
            "k" => KeyIntent::OpenSearch,
            "n" => KeyIntent::OpenComposer,
            "r" => KeyIntent::RenameSelected,
            "1" => KeyIntent::SwitchTab(WorkspaceTab::Sessions),
            "2" => KeyIntent::SwitchTab(WorkspaceTab::Pool),
            "3" => KeyIntent::SwitchTab(WorkspaceTab::Forum),
            "4" => KeyIntent::SwitchTab(WorkspaceTab::Plugins),
            _ => KeyIntent::Noop,
        };
    }

    match stroke.mode {
        InputMode::Search | InputMode::Composer | InputMode::Rename => match k {
            "Esc" | "Escape" => KeyIntent::Dismiss,
            "Enter" | "Return" => KeyIntent::Confirm,
            "Backspace" => KeyIntent::Backspace,
            "Down" if stroke.mode == InputMode::Search => KeyIntent::SelectNext,
            "Up" if stroke.mode == InputMode::Search => KeyIntent::SelectPrev,
            _ if !stroke.ctrl && !stroke.alt && k.chars().count() == 1 => {
                KeyIntent::InsertText(k.to_string())
            }
            _ => KeyIntent::Noop,
        },
        InputMode::ContextMenu => match k {
            "j" | "Down" => KeyIntent::SelectNext,
            "k" | "Up" => KeyIntent::SelectPrev,
            "Enter" | "Return" => KeyIntent::Confirm,
            "Esc" | "Escape" | "." | "q" => KeyIntent::Dismiss,
            _ => KeyIntent::Noop,
        },
        InputMode::Normal => match k {
            "j" | "Down" => KeyIntent::SelectNext,
            "k" | "Up" => KeyIntent::SelectPrev,
            "1" => KeyIntent::SwitchTab(WorkspaceTab::Sessions),
            "2" => KeyIntent::SwitchTab(WorkspaceTab::Pool),
            "3" => KeyIntent::SwitchTab(WorkspaceTab::Forum),
            "4" => KeyIntent::SwitchTab(WorkspaceTab::Plugins),
            "Tab" => KeyIntent::CyclePane,
            "/" => KeyIntent::OpenSearch,
            "n" => KeyIntent::OpenComposer,
            "r" => KeyIntent::RenameSelected,
            "." => KeyIntent::OpenContextMenu,
            "p" => KeyIntent::ProbePool,
            "g" => KeyIntent::ToggleGraphics,
            "Enter" | "Return" => KeyIntent::Confirm,
            "Esc" | "Escape" => KeyIntent::Dismiss,
            "q" => KeyIntent::Quit,
            _ => KeyIntent::Noop,
        },
    }
}
