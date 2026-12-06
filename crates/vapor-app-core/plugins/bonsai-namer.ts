// @vapor/bonsai-namer — session namer + 128x128 Bonsai/Swiss-grid icon lens.
// Eject with `vapor plugin eject bonsai-namer` to customize naming rules or leading visuals.

interface NameTaskSignals {
  terminal_title?: string | null;
  prompt?: string;
  cwd?: string;
  headline?: string;
  state?: string;
}

interface SessionTask {
  id: string;
  title?: string;
  project?: string;
  cwd?: string;
  provider?: string;
  facets?: Record<string, any>;
}

interface NameTaskContext {
  reason?: string;
  task: SessionTask;
  signals: NameTaskSignals;
}

function hasAlnum(word: string): boolean {
  for (let i = 0; i < word.length; i++) {
    const code = word.charCodeAt(i);
    if (
      (code >= 48 && code <= 57) ||
      (code >= 65 && code <= 90) ||
      (code >= 97 && code <= 122)
    ) {
      return true;
    }
  }
  return false;
}

function stripLeadingGlyph(raw: string): string {
  const idx = raw.indexOf(" ");
  if (idx <= 0) return raw;
  const first = raw.slice(0, idx);
  if (first.length <= 4 && !hasAlnum(first)) {
    return raw.slice(idx + 1).trim();
  }
  return raw;
}

function cleanSessionTitle(ctx: NameTaskContext): string | null {
  const rawTitle: string = (ctx.signals?.terminal_title ?? "").trim();
  let cwd: string = (ctx.signals?.cwd ?? ctx.task?.cwd ?? "").trim();
  while (cwd.endsWith("/")) {
    cwd = cwd.slice(0, -1);
  }
  const parts = cwd.split("/");
  const folder: string = parts.length > 0 ? parts[parts.length - 1] : "";

  let title = rawTitle.replaceAll("\t", " ").replaceAll("\n", " ").trim();
  title = stripLeadingGlyph(stripLeadingGlyph(title));

  if (folder.length > 0 && title.endsWith(" | " + folder)) {
    title = title.slice(0, title.length - (" | " + folder).length).trim();
  }

  const lower = title.toLowerCase();
  const generic = [
    "",
    "claude code",
    "claude",
    "codex",
    "openai codex",
    "antigravity",
    "agy",
    "vapor",
  ];
  if (generic.includes(lower) || title === folder) {
    title = "";
  }
  if (title.length > 0 && title.length <= 4 && !hasAlnum(title)) {
    title = "";
  }

  if (title.length === 0) {
    if (ctx.task?.title?.trim()) return null;
    const prompt = (ctx.signals?.prompt ?? "").trim();
    if (prompt.length === 0) return null;
    title = prompt.startsWith("@") && prompt.indexOf(" ") > 0
      ? prompt.slice(prompt.indexOf(" ") + 1).trim()
      : prompt;
  }

  if (title.length > 48) {
    let clipped = title.slice(0, 47);
    const spaceAt = clipped.lastIndexOf(" ");
    if (spaceAt >= 24) {
      clipped = clipped.slice(0, spaceAt);
    }
    title = clipped.trim() + "…";
  }

  return title.length > 0 ? title : null;
}

export default definePlugin({
  id: "@vapor/bonsai-namer",

  nameTask(ctx: NameTaskContext) {
    const title = cleanSessionTitle(ctx);
    const seed = `${ctx.task?.project ?? ""}:${title ?? ctx.task?.title ?? ctx.task?.id ?? "session"}`;
    const art = Vapor.iconMeta(seed);
    return {
      title,
      use_local_title: Boolean(ctx.signals?.prompt?.trim()),
      use_local_icon: true,
      facets: {
        "session-art": {
          icon_sha256: art.icon_sha256,
          fallback_glyph: art.fallback_glyph,
          accent_hex: art.accent_hex,
        },
      },
    };
  },

  slots: {
    "session.row.leading_visual": {
      mode: "around",
      render(task: SessionTask) {
        const existing = task?.facets?.["session-art"];
        const art = existing ?? Vapor.iconMeta(`${task?.project ?? ""}:${task?.title ?? task?.id ?? ""}`);
        return {
          kind: "icon_tile",
          icon_sha256: art.icon_sha256 ?? null,
          fallback_glyph: art.fallback_glyph ?? "\u{f06a9}",
          accent_hex: art.accent_hex ?? "#e85d2a",
          size_pt: 18,
          child: { kind: "default_slot" },
        };
      },
    },
  },
});