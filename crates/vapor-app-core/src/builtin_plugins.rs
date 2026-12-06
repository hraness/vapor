//! First-party built-in & ejectable TypeScript plugins (`@vapor/bonsai-namer` and `@vapor/forum`).

/// `@vapor/bonsai-namer`: Clean session naming + deterministic/Bonsai `128×128` icon metadata in
/// `facets["session-art"]` + `:around` UI slot lens on `"session.row.leading_visual"`.
pub const BONSAI_NAMER_TS: &str = include_str!("../plugins/bonsai-namer.ts");

/// `@vapor/forum`: Renders the declarative `Forum` workspace page (`SectionList` / `ThreadView` of
/// kept decisions, open peer/owner questions, active fenced tasks, and threads) + owner question badge count.
pub const FORUM_PLUGIN_TS: &str = include_str!("../plugins/forum-plugin.ts");
