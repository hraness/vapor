//! Pure, zero-I/O deterministic task router for self-organizing Rex dispatch.

use serde::{Deserialize, Serialize};
use vapor_proto::ProjectInfo;

/// Default maximum number of panes (blocks) allowed in a single Rex window before
/// spilling into a new window (`<bucket>-2`, `<bucket>-3`, ...).
pub const DEFAULT_MAX_PANES_PER_WINDOW: usize = 2;

const MAX_PANE_SLUG_LEN: usize = 28;

/// Lightweight metadata for a Rex block (pane) within a window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RexBlockInfo {
    pub id: String,
    pub window_id: String,
    pub label: Option<String>,
    pub cwd: Option<String>,
}

/// Lightweight metadata for a Rex window within a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RexWindowInfo {
    pub id: String,
    pub label: Option<String>,
    pub block_ids: Vec<String>,
}

/// Lightweight metadata for an active Rex session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RexSessionInfo {
    pub id: String,
    pub label: String,
    pub cwd: Option<String>,
    pub windows: Vec<RexWindowInfo>,
}

/// Where the router decided to place a newly dispatched task inside Rex.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RoutePlacement {
    NewSession,
    NewWindow {
        session_id: String,
    },
    SplitBlock {
        session_id: String,
        window_id: String,
        anchor_block_id: String,
    },
}

/// Complete deterministic routing plan produced by [`route_dispatch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutePlan {
    pub project: String,
    pub cwd: String,
    pub session_label: String,
    pub window_label: String,
    pub pane_label: String,
    pub placement: RoutePlacement,
}

/// Deterministically routes a user prompt into a Rex session, window bucket, and pane placement.
///
/// Routing rules:
/// 1. **Project**: explicit `project`/`cwd` -> `@project` prefix in prompt -> token match against
///    `known_projects` & `rex_sessions` -> fallback `"scratch"` + `default_cwd`.
/// 2. **Area/Window bucket**: keyword match (`ci|test|build|release|lint` -> `"ci"`,
///    `ui|swift|popover|css|svg` -> `"ui"`, `auth|login|account|reset` -> `"auth"`, else `"main"`).
/// 3. **Pane slug**: first 2-3 non-stopword alphanumeric tokens lowercased & hyphenated
///    (max 28 chars, fallback `"task"`).
/// 4. **Placement with pane density cap** (`max_panes_per_window`):
///    - No matching Rex session -> `NewSession`.
///    - Matching window (`window_label` or `<window_label>-*`) with `block_ids.len() < cap`
///      and at least one block -> `SplitBlock` anchored on the last block.
///    - Otherwise -> `NewWindow` in that session (appending `-2`, `-3`, ... if `window_label`
///      already exists).
pub fn route_dispatch(
    prompt: &str,
    explicit_project: Option<&str>,
    explicit_cwd: Option<&str>,
    known_projects: &[ProjectInfo],
    rex_sessions: &[RexSessionInfo],
    default_cwd: &str,
    max_panes_per_window: usize,
) -> RoutePlan {
    let cap = max_panes_per_window.max(1);
    let (at_project, prompt_body) = extract_at_project(prompt);

    let (project, cwd) = resolve_project_and_cwd(
        prompt_body,
        at_project,
        explicit_project,
        explicit_cwd,
        known_projects,
        rex_sessions,
        default_cwd,
    );

    let base_window = classify_window_bucket(prompt_body);
    let pane_label = make_pane_slug(prompt_body);

    let matching_session = find_matching_session(&project, rex_sessions);
    let Some(session) = matching_session else {
        return RoutePlan {
            session_label: project.clone(),
            project,
            cwd,
            window_label: base_window.to_string(),
            pane_label,
            placement: RoutePlacement::NewSession,
        };
    };

    if let Some(window) = find_splittable_window(session, base_window, cap)
        && let Some(anchor_block_id) = window.block_ids.last().cloned()
    {
        let window_label = window
            .label
            .clone()
            .filter(|l| !l.trim().is_empty())
            .unwrap_or_else(|| base_window.to_string());
        return RoutePlan {
            project,
            cwd,
            session_label: session.label.clone(),
            window_label,
            pane_label,
            placement: RoutePlacement::SplitBlock {
                session_id: session.id.clone(),
                window_id: window.id.clone(),
                anchor_block_id,
            },
        };
    }

    let window_label = next_available_window_label(session, base_window);
    RoutePlan {
        project,
        cwd,
        session_label: session.label.clone(),
        window_label,
        pane_label,
        placement: RoutePlacement::NewWindow {
            session_id: session.id.clone(),
        },
    }
}

/// Extracts an optional leading `@project` token from `prompt`, returning `(project, remainder)`.
pub fn extract_at_project(prompt: &str) -> (Option<&str>, &str) {
    let trimmed = prompt.trim();
    let Some(rest) = trimmed.strip_prefix('@') else {
        return (None, trimmed);
    };
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
        .unwrap_or(rest.len());
    let candidate = rest[..end].trim_end_matches('.');
    if candidate.is_empty() {
        return (None, trimmed);
    }
    let remainder = rest[end..].trim_start_matches(|c: char| c.is_whitespace() || c == ':');
    (Some(candidate), remainder)
}

fn resolve_project_and_cwd(
    prompt_body: &str,
    at_project: Option<&str>,
    explicit_project: Option<&str>,
    explicit_cwd: Option<&str>,
    known_projects: &[ProjectInfo],
    rex_sessions: &[RexSessionInfo],
    default_cwd: &str,
) -> (String, String) {
    let clean_explicit_project = explicit_project
        .map(str::trim)
        .map(|s| s.strip_prefix('@').unwrap_or(s))
        .filter(|s| !s.is_empty());
    let clean_explicit_cwd = explicit_cwd.map(str::trim).filter(|s| !s.is_empty());

    // 1a. Explicit project flag
    if let Some(proj) = clean_explicit_project {
        return resolve_named_project(
            proj,
            clean_explicit_cwd,
            known_projects,
            rex_sessions,
            default_cwd,
        );
    }

    // 1b. Explicit cwd flag
    if let Some(cwd) = clean_explicit_cwd {
        let norm_cwd = trim_trailing_slash(cwd);
        if let Some(known) = known_projects
            .iter()
            .find(|p| trim_trailing_slash(&p.path).eq_ignore_ascii_case(norm_cwd))
        {
            return (known.name.clone(), cwd.to_string());
        }
        let base = path_basename(cwd)
            .map(sanitize_label)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "scratch".to_string());
        return (base, cwd.to_string());
    }

    // 2. `@project` prefix in prompt
    if let Some(proj) = at_project {
        return resolve_named_project(proj, None, known_projects, rex_sessions, default_cwd);
    }

    // 3. Token match against known_projects & rex_sessions
    let tokens: Vec<String> = tokenize_raw(prompt_body);
    if !tokens.is_empty() {
        // Check known_projects first, preferring earliest token occurrence, then longest name.
        let mut best_known: Option<(usize, usize, &ProjectInfo)> = None;
        for proj in known_projects {
            let name_lower = proj.name.to_ascii_lowercase();
            if let Some(pos) = tokens.iter().position(|t| t == &name_lower) {
                let replace = match best_known {
                    None => true,
                    Some((best_pos, best_len, best_proj)) => {
                        pos < best_pos
                            || (pos == best_pos && name_lower.len() > best_len)
                            || (pos == best_pos
                                && name_lower.len() == best_len
                                && proj.name < best_proj.name)
                    }
                };
                if replace {
                    best_known = Some((pos, name_lower.len(), proj));
                }
            }
        }
        if let Some((_, _, proj)) = best_known {
            return (proj.name.clone(), proj.path.clone());
        }

        // Next check active Rex sessions by label or cwd basename.
        let mut best_session: Option<(usize, usize, &RexSessionInfo)> = None;
        for sess in rex_sessions {
            let label_lower = sess.label.to_ascii_lowercase();
            let base_lower = sess
                .cwd
                .as_deref()
                .and_then(path_basename)
                .map(str::to_ascii_lowercase);
            let pos = tokens
                .iter()
                .position(|t| t == &label_lower || base_lower.as_deref() == Some(t.as_str()));
            if let Some(pos) = pos {
                let replace = match best_session {
                    None => true,
                    Some((best_pos, best_len, best_sess)) => {
                        pos < best_pos
                            || (pos == best_pos && label_lower.len() > best_len)
                            || (pos == best_pos
                                && label_lower.len() == best_len
                                && sess.label < best_sess.label)
                    }
                };
                if replace {
                    best_session = Some((pos, label_lower.len(), sess));
                }
            }
        }
        if let Some((_, _, sess)) = best_session {
            let cwd = sess
                .cwd
                .clone()
                .filter(|c| !c.trim().is_empty())
                .unwrap_or_else(|| default_cwd.to_string());
            return (sess.label.clone(), cwd);
        }
    }

    // 4. Fallback
    ("scratch".to_string(), default_cwd.to_string())
}

fn resolve_named_project(
    proj: &str,
    explicit_cwd: Option<&str>,
    known_projects: &[ProjectInfo],
    rex_sessions: &[RexSessionInfo],
    default_cwd: &str,
) -> (String, String) {
    if let Some(known) = known_projects
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(proj))
    {
        let cwd = explicit_cwd
            .map(ToString::to_string)
            .unwrap_or_else(|| known.path.clone());
        return (known.name.clone(), cwd);
    }

    if let Some(sess) = find_matching_session(proj, rex_sessions) {
        let cwd = explicit_cwd
            .map(ToString::to_string)
            .or_else(|| sess.cwd.clone().filter(|c| !c.trim().is_empty()))
            .unwrap_or_else(|| default_cwd.to_string());
        return (sess.label.clone(), cwd);
    }

    let sanitized = sanitize_label(proj);
    let project = if sanitized.is_empty() {
        "scratch".to_string()
    } else {
        sanitized
    };
    let cwd = explicit_cwd.unwrap_or(default_cwd).to_string();
    (project, cwd)
}

/// Classifies the prompt into a Rex window bucket (`ci`, `ui`, `auth`, or `main`).
pub fn classify_window_bucket(prompt: &str) -> &'static str {
    for tok in tokenize_alnum(prompt) {
        match tok.as_str() {
            "ci" | "test" | "tests" | "build" | "release" | "lint" => return "ci",
            "ui" | "swift" | "popover" | "css" | "svg" => return "ui",
            "auth" | "login" | "account" | "reset" => return "auth",
            _ => {}
        }
    }
    "main"
}

/// Builds a concise 2-3 word lowercase hyphenated pane slug (max 28 chars, fallback `"task"`).
pub fn make_pane_slug(prompt: &str) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(3);
    for tok in tokenize_alnum(prompt) {
        if is_stopword(&tok) {
            continue;
        }
        parts.push(tok);
        if parts.len() == 3 {
            break;
        }
    }

    if parts.is_empty() {
        return "task".to_string();
    }

    let joined = parts.join("-");
    if joined.len() <= MAX_PANE_SLUG_LEN {
        return joined;
    }

    // Truncate cleanly to MAX_PANE_SLUG_LEN without leaving a trailing hyphen.
    let truncated = joined[..MAX_PANE_SLUG_LEN].trim_end_matches('-');
    if truncated.is_empty() {
        "task".to_string()
    } else {
        truncated.to_string()
    }
}

fn find_matching_session<'a>(
    project: &str,
    rex_sessions: &'a [RexSessionInfo],
) -> Option<&'a RexSessionInfo> {
    rex_sessions.iter().find(|s| {
        s.label.eq_ignore_ascii_case(project)
            || s.cwd
                .as_deref()
                .and_then(path_basename)
                .is_some_and(|base| base.eq_ignore_ascii_case(project))
    })
}

fn find_splittable_window<'a>(
    session: &'a RexSessionInfo,
    base_window: &str,
    cap: usize,
) -> Option<&'a RexWindowInfo> {
    let base_lower = base_window.to_ascii_lowercase();
    let prefix = format!("{base_lower}-");

    session.windows.iter().find(|w| {
        if w.block_ids.is_empty() || w.block_ids.len() >= cap {
            return false;
        }
        let Some(label) = w.label.as_deref() else {
            return false;
        };
        let label_lower = label.trim().to_ascii_lowercase();
        label_lower == base_lower
            || label_lower.strip_prefix(&prefix).is_some_and(|suffix| {
                !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit())
            })
    })
}

fn next_available_window_label(session: &RexSessionInfo, base_window: &str) -> String {
    let exists = |candidate: &str| {
        session.windows.iter().any(|w| {
            w.label
                .as_deref()
                .is_some_and(|l| l.trim().eq_ignore_ascii_case(candidate))
        })
    };

    if !exists(base_window) {
        return base_window.to_string();
    }

    let mut idx: usize = 2;
    loop {
        let candidate = format!("{base_window}-{idx}");
        if !exists(&candidate) {
            return candidate;
        }
        idx += 1;
    }
}

fn tokenize_raw(input: &str) -> Vec<String> {
    input
        .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
        .map(|s| s.trim_matches('.'))
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .collect()
}

fn tokenize_alnum(input: &str) -> Vec<String> {
    input
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .collect()
}

fn sanitize_label(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_dash = false;
    for c in input.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            prev_dash = false;
        } else if matches!(c, '-' | '_' | '.' | ' ') && !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_end_matches('-').to_string()
}

fn trim_trailing_slash(path: &str) -> &str {
    let trimmed = path.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() { path } else { trimmed }
}

fn path_basename(path: &str) -> Option<&str> {
    let trimmed = path.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return None;
    }
    trimmed.rsplit(['/', '\\']).next().filter(|s| !s.is_empty())
}

fn is_stopword(tok: &str) -> bool {
    matches!(
        tok,
        "a" | "an"
            | "the"
            | "to"
            | "in"
            | "on"
            | "of"
            | "for"
            | "and"
            | "or"
            | "with"
            | "is"
            | "it"
            | "be"
            | "as"
            | "at"
            | "by"
            | "from"
            | "this"
            | "that"
            | "into"
            | "please"
            | "pls"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn proj(name: &str, path: &str, active: bool) -> ProjectInfo {
        ProjectInfo {
            name: name.to_string(),
            path: path.to_string(),
            active_rex_session: active,
        }
    }

    #[test]
    fn routes_at_project_and_strips_prefix_from_slug() {
        let projects = vec![
            proj("vapor", "/Users/dev/src/vapor", false),
            proj("rex", "/Users/dev/src/rex", false),
        ];
        let plan = route_dispatch(
            "@vapor fix the ci lint errors",
            None,
            None,
            &projects,
            &[],
            "/Users/dev",
            DEFAULT_MAX_PANES_PER_WINDOW,
        );
        assert_eq!(plan.project, "vapor");
        assert_eq!(plan.cwd, "/Users/dev/src/vapor");
        assert_eq!(plan.session_label, "vapor");
        assert_eq!(plan.window_label, "ci");
        assert_eq!(plan.pane_label, "fix-ci-lint");
        assert_eq!(plan.placement, RoutePlacement::NewSession);
    }

    #[test]
    fn routes_token_match_and_falls_back_to_scratch() {
        let projects = vec![proj("vapor-mac", "/Users/dev/src/vapor-mac", false)];

        let hit = route_dispatch(
            "polish popover svg icons in vapor-mac",
            None,
            None,
            &projects,
            &[],
            "/Users/dev",
            2,
        );
        assert_eq!(hit.project, "vapor-mac");
        assert_eq!(hit.cwd, "/Users/dev/src/vapor-mac");
        assert_eq!(hit.window_label, "ui");
        assert_eq!(hit.pane_label, "polish-popover-svg");

        let miss = route_dispatch(
            "investigate random kernel panic",
            None,
            None,
            &projects,
            &[],
            "/Users/dev",
            2,
        );
        assert_eq!(miss.project, "scratch");
        assert_eq!(miss.cwd, "/Users/dev");
        assert_eq!(miss.window_label, "main");
        assert_eq!(miss.pane_label, "investigate-random-kernel");
    }

    #[test]
    fn enforces_pane_density_cap_and_spills_to_numbered_windows() {
        let projects = vec![proj("vapor", "/Users/dev/src/vapor", true)];
        let mut sessions = vec![RexSessionInfo {
            id: "sess-vapor".to_string(),
            label: "vapor".to_string(),
            cwd: Some("/Users/dev/src/vapor".to_string()),
            windows: vec![RexWindowInfo {
                id: "win-1".to_string(),
                label: Some("auth".to_string()),
                block_ids: vec!["blk-1".to_string()],
            }],
        }];

        // First dispatch splits win-1 (1 < 2).
        let plan1 = route_dispatch(
            "@vapor refresh account login token",
            None,
            None,
            &projects,
            &sessions,
            "/Users/dev",
            2,
        );
        assert_eq!(plan1.window_label, "auth");
        assert_eq!(
            plan1.placement,
            RoutePlacement::SplitBlock {
                session_id: "sess-vapor".to_string(),
                window_id: "win-1".to_string(),
                anchor_block_id: "blk-1".to_string(),
            }
        );

        // Apply split to simulated Rex state.
        sessions[0].windows[0].block_ids.push("blk-2".to_string());

        // Second dispatch spills into auth-2 because win-1 is at cap (2 == 2).
        let plan2 = route_dispatch(
            "@vapor fix auth reset flow",
            None,
            None,
            &projects,
            &sessions,
            "/Users/dev",
            2,
        );
        assert_eq!(plan2.window_label, "auth-2");
        assert_eq!(
            plan2.placement,
            RoutePlacement::NewWindow {
                session_id: "sess-vapor".to_string(),
            }
        );

        // Apply new window auth-2 with 1 block.
        sessions[0].windows.push(RexWindowInfo {
            id: "win-2".to_string(),
            label: Some("auth-2".to_string()),
            block_ids: vec!["blk-3".to_string()],
        });

        // Third dispatch splits auth-2 (1 < 2).
        let plan3 = route_dispatch(
            "@vapor audit login cookies",
            None,
            None,
            &projects,
            &sessions,
            "/Users/dev",
            2,
        );
        assert_eq!(plan3.window_label, "auth-2");
        assert_eq!(
            plan3.placement,
            RoutePlacement::SplitBlock {
                session_id: "sess-vapor".to_string(),
                window_id: "win-2".to_string(),
                anchor_block_id: "blk-3".to_string(),
            }
        );
    }

    #[test]
    fn slug_sanitization_and_truncation() {
        assert_eq!(make_pane_slug("   !!!   "), "task");
        assert_eq!(make_pane_slug("the and of to"), "task");
        let long = make_pane_slug("supercalifragilisticexpialidocious architecture refactoring");
        assert!(long.len() <= MAX_PANE_SLUG_LEN);
        assert!(!long.ends_with('-'));
        assert!(
            long.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        );
    }

    #[test]
    fn strips_trailing_dots_and_restricts_spill_windows_to_numeric_suffixes() {
        let projects = vec![proj("vapor", "/Users/dev/src/vapor", false)];

        // Trailing dot in natural prose token still matches project.
        let prose = route_dispatch(
            "fix tests in vapor.",
            None,
            None,
            &projects,
            &[],
            "/Users/dev",
            2,
        );
        assert_eq!(prose.project, "vapor");
        assert_eq!(prose.cwd, "/Users/dev/src/vapor");

        // Trailing dot on @project prefix is stripped.
        assert_eq!(
            extract_at_project("@vapor. fix lint"),
            (Some("vapor"), "fix lint")
        );
        assert_eq!(extract_at_project("@vapor   "), (Some("vapor"), ""));

        // A user window named `ci-deploy` must NOT be treated as a spill window for `ci`.
        let sessions = vec![RexSessionInfo {
            id: "sess-vapor".to_string(),
            label: "vapor".to_string(),
            cwd: Some("/Users/dev/src/vapor".to_string()),
            windows: vec![RexWindowInfo {
                id: "win-deploy".to_string(),
                label: Some("ci-deploy".to_string()),
                block_ids: vec!["blk-1".to_string()],
            }],
        }];
        let plan = route_dispatch(
            "@vapor fix ci lint",
            None,
            None,
            &projects,
            &sessions,
            "/Users/dev",
            2,
        );
        assert_eq!(plan.window_label, "ci");
        assert_eq!(
            plan.placement,
            RoutePlacement::NewWindow {
                session_id: "sess-vapor".to_string(),
            }
        );
    }

    /// Lightweight deterministic PRNG (xorshift64*) for zero-dependency seeded DST.
    struct Rng(u64);

    impl Rng {
        fn new(seed: u64) -> Self {
            Self(seed.wrapping_add(0x9E37_79B9_7F4A_7C15))
        }

        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
            let idx = (self.next_u64() as usize) % items.len();
            &items[idx]
        }
    }

    #[test]
    fn seeded_dst_200_seeds_preserves_density_cap_and_invariants() {
        let known_projects = vec![
            proj("vapor", "/Users/dev/src/vapor", false),
            proj("vapor-mac", "/Users/dev/src/vapor-mac", false),
            proj("rex", "/Users/dev/src/rex", false),
            proj("oh", "/Users/dev/src/oh", false),
        ];

        let prompt_templates = [
            "@vapor fix ci test flake",
            "@vapor-mac polish swift popover ui",
            "@rex investigate auth reset loop",
            "update vapor build release script",
            "refactor oh main scheduler queue",
            "!!! ??? ###",
            "the a an to in for",
            "@unknown-repo add extremelylongtokennameexceedingtwentyeightcharacters",
            "check css svg layout in vapor-mac",
            "login account token refresh",
            "clean up lint warnings in rex",
        ];

        let explicit_projects: [Option<&str>; 5] =
            [None, None, None, Some("vapor"), Some("@vapor-mac")];

        for seed in 0u64..200 {
            let mut rng = Rng::new(seed);
            let max_panes = 1 + ((rng.next_u64() as usize) % 4); // 1..=4
            let mut sessions: Vec<RexSessionInfo> = Vec::new();
            let mut next_sess_id = 1usize;
            let mut next_win_id = 1usize;

            for next_blk_id in 1usize..=35 {
                let prompt = *rng.pick(&prompt_templates);
                let explicit_project = *rng.pick(&explicit_projects);
                let explicit_cwd = if rng.next_u64().is_multiple_of(11) {
                    Some("/Users/dev/src/vapor")
                } else {
                    None
                };

                let plan = route_dispatch(
                    prompt,
                    explicit_project,
                    explicit_cwd,
                    &known_projects,
                    &sessions,
                    "/Users/dev",
                    max_panes,
                );

                // Determinism check: identical inputs produce identical output.
                let plan_repeat = route_dispatch(
                    prompt,
                    explicit_project,
                    explicit_cwd,
                    &known_projects,
                    &sessions,
                    "/Users/dev",
                    max_panes,
                );
                assert_eq!(
                    plan, plan_repeat,
                    "seed {seed}: route_dispatch must be pure"
                );

                // Slug sanitization invariants.
                assert!(!plan.pane_label.is_empty(), "seed {seed}: empty slug");
                assert!(
                    plan.pane_label.len() <= MAX_PANE_SLUG_LEN,
                    "seed {seed}: slug too long: {}",
                    plan.pane_label
                );
                assert!(
                    !plan.pane_label.starts_with('-') && !plan.pane_label.ends_with('-'),
                    "seed {seed}: slug has stray dash: {}",
                    plan.pane_label
                );
                assert!(
                    plan.pane_label
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                    "seed {seed}: invalid slug chars: {}",
                    plan.pane_label
                );

                // Apply placement to the simulated Rex topology.
                let blk_id = format!("blk-{next_blk_id}");

                match plan.placement {
                    RoutePlacement::NewSession => {
                        let sess_id = format!("sess-{next_sess_id}");
                        next_sess_id += 1;
                        let win_id = format!("win-{next_win_id}");
                        next_win_id += 1;
                        sessions.push(RexSessionInfo {
                            id: sess_id,
                            label: plan.session_label.clone(),
                            cwd: Some(plan.cwd.clone()),
                            windows: vec![RexWindowInfo {
                                id: win_id,
                                label: Some(plan.window_label.clone()),
                                block_ids: vec![blk_id],
                            }],
                        });
                    }
                    RoutePlacement::NewWindow { session_id } => {
                        let sess = sessions
                            .iter_mut()
                            .find(|s| s.id == session_id)
                            .expect("NewWindow must target existing session");
                        let win_id = format!("win-{next_win_id}");
                        next_win_id += 1;
                        sess.windows.push(RexWindowInfo {
                            id: win_id,
                            label: Some(plan.window_label.clone()),
                            block_ids: vec![blk_id],
                        });
                    }
                    RoutePlacement::SplitBlock {
                        session_id,
                        window_id,
                        anchor_block_id,
                    } => {
                        let sess = sessions
                            .iter_mut()
                            .find(|s| s.id == session_id)
                            .expect("SplitBlock must target existing session");
                        let win = sess
                            .windows
                            .iter_mut()
                            .find(|w| w.id == window_id)
                            .expect("SplitBlock must target existing window");
                        assert!(
                            win.block_ids.contains(&anchor_block_id),
                            "seed {seed}: anchor block must exist in target window"
                        );
                        win.block_ids.push(blk_id);
                    }
                }

                // Global invariants after every dispatch:
                // 1. No window EVER exceeds max_panes_per_window.
                // 2. Window labels within a session are unique.
                for sess in &sessions {
                    let mut seen_labels = BTreeSet::new();
                    for win in &sess.windows {
                        assert!(
                            win.block_ids.len() <= max_panes,
                            "seed {seed}: window {:?} exceeded cap {max_panes}: {}",
                            win.label,
                            win.block_ids.len()
                        );
                        if let Some(label) = &win.label {
                            assert!(
                                seen_labels.insert(label.to_ascii_lowercase()),
                                "seed {seed}: duplicate window label `{label}` in session `{}`",
                                sess.label
                            );
                        }
                    }
                }
            }
        }
    }
}
