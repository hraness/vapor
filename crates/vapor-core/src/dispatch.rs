//! Pure, zero-I/O deterministic task router for self-organizing Rex dispatch.

use serde::{Deserialize, Serialize};
use vapor_proto::{ProjectInfo, ProviderKind};

use crate::routing_config::{RouteOverride, RoutingConfig};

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

/// Logical routing target before Rex placement adds any numbered spill suffix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteIntent {
    project: String,
    cwd: String,
    session_label: String,
    window_label: String,
    pane_label: String,
}

/// Declarative result retaining the logical target for safe plugin composition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDispatch {
    pub plan: RoutePlan,
    pub intent: RouteIntent,
    pub provider: ProviderKind,
    pub max_panes_per_window: usize,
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
    route_dispatch_with_config(
        prompt,
        explicit_project,
        explicit_cwd,
        None,
        known_projects,
        rex_sessions,
        default_cwd,
        max_panes_per_window,
        &RoutingConfig::default(),
    )
}

/// Deterministically routes a prompt using declarative [`RoutingConfig`] custom buckets,
/// pane caps, and ordered [`crate::RoutingRule`] overrides.
#[allow(clippy::too_many_arguments)]
pub fn route_dispatch_with_config(
    prompt: &str,
    explicit_project: Option<&str>,
    explicit_cwd: Option<&str>,
    provider: Option<ProviderKind>,
    known_projects: &[ProjectInfo],
    rex_sessions: &[RexSessionInfo],
    default_cwd: &str,
    max_panes_per_window: usize,
    config: &RoutingConfig,
) -> RoutePlan {
    resolve_dispatch_with_config(
        prompt,
        explicit_project,
        explicit_cwd,
        provider,
        known_projects,
        rex_sessions,
        default_cwd,
        max_panes_per_window,
        config,
    )
    .plan
}

/// Like [`route_dispatch_with_config`], also returning the effective provider override
/// from the matched rule or defaults, and the effective pane cap for later plugins.
#[allow(clippy::too_many_arguments)]
pub fn resolve_dispatch_with_config(
    prompt: &str,
    explicit_project: Option<&str>,
    explicit_cwd: Option<&str>,
    provider: Option<ProviderKind>,
    known_projects: &[ProjectInfo],
    rex_sessions: &[RexSessionInfo],
    default_cwd: &str,
    max_panes_per_window: usize,
    config: &RoutingConfig,
) -> ResolvedDispatch {
    let mut cap = config
        .max_panes_per_window
        .unwrap_or(max_panes_per_window)
        .max(1);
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

    let base_window = classify_window_bucket_with_config(prompt_body, config);
    let pane_label = make_pane_slug(prompt_body);
    // Apply policy to the requested bucket before computing live placement; a
    // spill suffix in one session must not become the bucket in another session.
    let mut intent = RouteIntent {
        project: project.clone(),
        cwd: cwd.clone(),
        session_label: project.clone(),
        window_label: base_window,
        pane_label,
    };
    let mut provider = provider
        .or(config.default_provider)
        .unwrap_or(ProviderKind::Claude);
    if let Some(rule) = config.matching_rule(&project, &cwd, prompt, Some(provider)) {
        let overrides = rule.to_route_override();
        provider = overrides.provider.unwrap_or(provider);
        cap = overrides.max_panes_per_window.unwrap_or(cap).max(1);
        intent = override_route_intent(intent, &overrides);
    }
    let plan = apply_route_override(intent.clone(), &RouteOverride::default(), rex_sessions, cap);
    ResolvedDispatch {
        plan,
        intent,
        provider,
        max_panes_per_window: cap,
    }
}

/// Applies sanitized [`RouteOverride`] fields on top of `base` and recalculates
/// [`RoutePlacement`] safely against live `rex_sessions`.
pub fn apply_route_override(
    base: RouteIntent,
    override_fields: &RouteOverride,
    rex_sessions: &[RexSessionInfo],
    max_panes: usize,
) -> RoutePlan {
    let cap = override_fields
        .max_panes_per_window
        .unwrap_or(max_panes)
        .max(1);

    let intent = override_route_intent(base, override_fields);
    compute_route_plan(
        intent.project,
        intent.cwd,
        intent.session_label,
        intent.window_label,
        intent.pane_label,
        rex_sessions,
        cap,
    )
}

fn override_route_intent(base: RouteIntent, override_fields: &RouteOverride) -> RouteIntent {
    let project_override = override_fields
        .project
        .as_deref()
        .map(sanitize_label)
        .filter(|s| !s.is_empty());
    let project_overridden = project_override.is_some();
    let project = project_override.unwrap_or(base.project);

    let cwd = override_fields
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or(base.cwd);

    let session_target = override_fields
        .session_label
        .as_deref()
        .map(sanitize_label)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if project_overridden {
                project.clone()
            } else {
                base.session_label
            }
        });

    let window_target = override_fields
        .window_label
        .as_deref()
        .map(sanitize_label)
        .filter(|s| !s.is_empty())
        .unwrap_or(base.window_label);

    let pane_label = override_fields
        .pane_label
        .as_deref()
        .map(sanitize_pane_label)
        .filter(|s| !s.is_empty())
        .unwrap_or(base.pane_label);

    RouteIntent {
        project,
        cwd,
        session_label: session_target,
        window_label: window_target,
        pane_label,
    }
}

fn compute_route_plan(
    project: String,
    cwd: String,
    session_target: String,
    base_window: String,
    pane_label: String,
    rex_sessions: &[RexSessionInfo],
    cap: usize,
) -> RoutePlan {
    let matching_session = find_matching_session(&session_target, rex_sessions);
    let Some(session) = matching_session else {
        return RoutePlan {
            project,
            cwd,
            session_label: session_target,
            window_label: base_window,
            pane_label,
            placement: RoutePlacement::NewSession,
        };
    };

    if let Some(window) = find_splittable_window(session, &base_window, cap)
        && let Some(anchor_block_id) = window.block_ids.last().cloned()
    {
        let window_label = window
            .label
            .clone()
            .filter(|l| !l.trim().is_empty())
            .unwrap_or(base_window);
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

    let window_label = next_available_window_label(session, &base_window);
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

/// Classifies the prompt into a Rex window bucket, checking custom `config.buckets`
/// (in deterministic `BTreeMap` order) before built-in `ci`/`ui`/`auth`/`main`.
pub fn classify_window_bucket_with_config(prompt: &str, config: &RoutingConfig) -> String {
    if !config.buckets.is_empty() {
        let tokens = tokenize_alnum(prompt);
        let prompt_lower = prompt.to_ascii_lowercase();
        for (bucket_name, keywords) in &config.buckets {
            let clean_bucket = sanitize_label(bucket_name);
            if clean_bucket.is_empty() {
                continue;
            }
            let matched = keywords.iter().any(|kw| {
                let needle = kw.trim().to_ascii_lowercase();
                if needle.is_empty() {
                    return false;
                }
                if needle.chars().all(|c| c.is_ascii_alphanumeric()) {
                    tokens.iter().any(|tok| tok == &needle)
                } else {
                    prompt_lower.contains(&needle)
                }
            });
            if matched {
                return clean_bucket;
            }
        }
    }
    classify_window_bucket(prompt).to_string()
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
        if out.len() >= 64 {
            break;
        }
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

fn sanitize_pane_label(input: &str) -> String {
    let cleaned = sanitize_label(input);
    if cleaned.len() <= MAX_PANE_SLUG_LEN {
        return cleaned;
    }
    cleaned[..MAX_PANE_SLUG_LEN]
        .trim_end_matches('-')
        .to_string()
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
            host_id: None,
            worktree_of: None,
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

                let config = if seed.is_multiple_of(2) {
                    RoutingConfig {
                        max_panes_per_window: Some(max_panes),
                        buckets: [("release".into(), vec!["release".into()])].into(),
                        rules: vec![crate::RoutingRule {
                            prompt_contains: vec!["auth".into()],
                            set_window: Some("security".into()),
                            set_session: Some("ops".into()),
                            ..Default::default()
                        }],
                        ..Default::default()
                    }
                } else {
                    RoutingConfig::default()
                };
                let route = || {
                    route_dispatch_with_config(
                        prompt,
                        explicit_project,
                        explicit_cwd,
                        None,
                        &known_projects,
                        &sessions,
                        "/Users/dev",
                        max_panes,
                        &config,
                    )
                };
                let plan = route();

                // Determinism check covers configured and default routing.
                let plan_repeat = route();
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

    #[test]
    fn custom_buckets_take_precedence_over_builtin_buckets() {
        let cfg = RoutingConfig::parse_toml(
            r#"
            [buckets]
            deploy = ["release", "k8s"]
            "#,
        )
        .expect("parse config");

        let projects = vec![proj("vapor", "/Users/dev/src/vapor", false)];
        let plan = route_dispatch_with_config(
            "@vapor cut release for k8s",
            None,
            None,
            None,
            &projects,
            &[],
            "/Users/dev",
            2,
            &cfg,
        );
        // "release" would normally route to built-in "ci", but custom "deploy" wins.
        assert_eq!(plan.window_label, "deploy");
    }

    #[test]
    fn config_rules_override_window_pane_provider_and_pane_cap() {
        let cfg = RoutingConfig::parse_toml(
            r#"
            max_panes_per_window = 3

            [[rules]]
            project = "vapor"
            prompt_contains = ["migration"]
            set_window = "DB_Ops!!"
            set_pane = "Run_Super_Long_Migration_Script_Name_Over_Limit"
            set_provider = "codex"
            max_panes_per_window = 1
            "#,
        )
        .expect("parse config");

        let projects = vec![proj("vapor", "/Users/dev/src/vapor", true)];
        let sessions = vec![RexSessionInfo {
            id: "sess-vapor".to_string(),
            label: "vapor".to_string(),
            cwd: Some("/Users/dev/src/vapor".to_string()),
            windows: vec![RexWindowInfo {
                id: "win-db".to_string(),
                label: Some("db-ops".to_string()),
                block_ids: vec!["blk-1".to_string()],
            }],
        }];

        let resolved = resolve_dispatch_with_config(
            "@vapor apply schema migration",
            None,
            None,
            Some(ProviderKind::Claude),
            &projects,
            &sessions,
            "/Users/dev",
            2,
            &cfg,
        );

        assert_eq!(resolved.provider, ProviderKind::Codex);
        let plan = resolved.plan;
        // Rule max_panes_per_window = 1 forces spill to db-ops-2 instead of splitting win-db.
        assert_eq!(plan.window_label, "db-ops-2");
        assert_eq!(
            plan.placement,
            RoutePlacement::NewWindow {
                session_id: "sess-vapor".to_string(),
            }
        );
        // Pane label is sanitized and truncated <= MAX_PANE_SLUG_LEN.
        assert!(plan.pane_label.len() <= MAX_PANE_SLUG_LEN);
        assert!(!plan.pane_label.ends_with('-'));
        assert!(
            plan.pane_label
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        );
    }

    #[test]
    fn invalid_project_override_preserves_a_custom_session_target() {
        let base = RouteIntent {
            project: "vapor".into(),
            cwd: "/home/dev/vapor".into(),
            session_label: "ops".into(),
            window_label: "deploy".into(),
            pane_label: "ship".into(),
        };
        for invalid in ["", "   ", "!!!", "\u{1b}\n"] {
            let actual = override_route_intent(
                base.clone(),
                &RouteOverride {
                    project: Some(invalid.into()),
                    ..Default::default()
                },
            );
            assert_eq!(actual, base, "invalid project {invalid:?} must be ignored");
        }
    }

    #[test]
    fn apply_route_override_sanitizes_labels_and_recalculates_placement() {
        let sessions = vec![
            RexSessionInfo {
                id: "sess-vapor".to_string(),
                label: "vapor".to_string(),
                cwd: Some("/Users/dev/src/vapor".to_string()),
                windows: vec![RexWindowInfo {
                    id: "win-main".to_string(),
                    label: Some("main".to_string()),
                    block_ids: vec!["blk-1".to_string()],
                }],
            },
            RexSessionInfo {
                id: "sess-ops".to_string(),
                label: "ops".to_string(),
                cwd: Some("/Users/dev/src/ops".to_string()),
                windows: vec![RexWindowInfo {
                    id: "win-deploy".to_string(),
                    label: Some("deploy".to_string()),
                    block_ids: vec!["blk-9".to_string()],
                }],
            },
        ];

        let base = RouteIntent {
            project: "vapor".to_string(),
            cwd: "/Users/dev/src/vapor".to_string(),
            session_label: "vapor".to_string(),
            window_label: "main".to_string(),
            pane_label: "task".to_string(),
        };

        // Redirect into existing "ops" session and "deploy" window -> recalculates SplitBlock on win-deploy.
        let redirected = apply_route_override(
            base.clone(),
            &RouteOverride {
                session_label: Some("OPS!!!".to_string()),
                window_label: Some("Deploy".to_string()),
                pane_label: Some("Ship Release #42".to_string()),
                ..Default::default()
            },
            &sessions,
            2,
        );
        assert_eq!(redirected.session_label, "ops");
        assert_eq!(redirected.window_label, "deploy");
        assert_eq!(redirected.pane_label, "ship-release-42");
        assert_eq!(
            redirected.placement,
            RoutePlacement::SplitBlock {
                session_id: "sess-ops".to_string(),
                window_id: "win-deploy".to_string(),
                anchor_block_id: "blk-9".to_string(),
            }
        );

        // Redirect into a brand-new session -> recalculates to NewSession.
        let new_sess = apply_route_override(
            base,
            &RouteOverride {
                session_label: Some("brand_new".to_string()),
                ..Default::default()
            },
            &sessions,
            2,
        );
        assert_eq!(new_sess.session_label, "brand-new");
        assert_eq!(new_sess.placement, RoutePlacement::NewSession);
    }
    #[test]
    fn pane_only_override_keeps_spill_label_and_effective_rule_cap() {
        let sessions = vec![RexSessionInfo {
            id: "session".into(),
            label: "vapor".into(),
            cwd: None,
            windows: vec![RexWindowInfo {
                id: "win".into(),
                label: Some("ci".into()),
                block_ids: vec!["block".into()],
            }],
        }];
        let config = RoutingConfig {
            rules: vec![crate::RoutingRule {
                set_pane: Some("ship".into()),
                max_panes_per_window: Some(1),
                ..Default::default()
            }],
            ..Default::default()
        };
        let plan = route_dispatch_with_config(
            "build",
            Some("vapor"),
            None,
            None,
            &[],
            &sessions,
            "/home/dev",
            2,
            &config,
        );
        assert_eq!(plan.window_label, "ci-2");
        assert_eq!(plan.pane_label, "ship");
        assert!(matches!(plan.placement, RoutePlacement::NewWindow { .. }));
    }

    #[test]
    fn omitted_provider_matches_the_actual_claude_default() {
        let config = RoutingConfig {
            rules: vec![crate::RoutingRule {
                provider: Some(ProviderKind::Claude),
                set_window: Some("review".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let plan = route_dispatch_with_config(
            "build",
            None,
            None,
            None,
            &[],
            &[],
            "/home/dev",
            2,
            &config,
        );
        assert_eq!(plan.window_label, "review");
    }

    #[test]
    fn session_override_reuses_the_requested_bucket_before_spilling() {
        let sessions = vec![
            RexSessionInfo {
                id: "original".into(),
                label: "vapor".into(),
                cwd: None,
                windows: vec![RexWindowInfo {
                    id: "original-ci".into(),
                    label: Some("ci".into()),
                    block_ids: vec!["a".into(), "b".into()],
                }],
            },
            RexSessionInfo {
                id: "target".into(),
                label: "ops".into(),
                cwd: None,
                windows: vec![RexWindowInfo {
                    id: "target-ci".into(),
                    label: Some("ci".into()),
                    block_ids: vec!["c".into()],
                }],
            },
        ];
        let config = RoutingConfig {
            rules: vec![crate::RoutingRule {
                set_session: Some("ops".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let plan = route_dispatch_with_config(
            "build",
            Some("vapor"),
            None,
            None,
            &[],
            &sessions,
            "/home/dev",
            2,
            &config,
        );
        assert_eq!(plan.window_label, "ci");
        assert!(
            matches!(plan.placement, RoutePlacement::SplitBlock { ref window_id, .. } if window_id == "target-ci")
        );
    }
}
