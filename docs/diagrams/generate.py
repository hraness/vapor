#!/usr/bin/env python3
"""Generate Vapor architecture diagrams (dark and light SVGs).

Pure Python 3 stdlib — zero external dependencies.
Outputs:
  - docs/diagrams/architecture-dark.svg
  - docs/diagrams/architecture-light.svg
"""

from __future__ import annotations

from dataclasses import dataclass
from pathlib import Path
from xml.sax.saxutils import escape

FONT_FAMILY = "ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace"


@dataclass(frozen=True)
class Theme:
    name: str
    canvas: str
    grid: str
    card: str
    subcard: str
    border: str
    accent: str
    accent_tint: str
    ok: str
    ok_tint: str
    warn: str
    warn_tint: str
    text: str
    muted: str


DARK = Theme(
    name="dark",
    canvas="#121212",
    grid="#1b1b1b",
    card="#1c1c1c",
    subcard="#232323",
    border="#343434",
    accent="#e85d2a",
    accent_tint="#2c1b15",
    ok="#2fa36b",
    ok_tint="#162820",
    warn="#d49b27",
    warn_tint="#2a2315",
    text="#f2f2f0",
    muted="#a3a39e",
)

LIGHT = Theme(
    name="light",
    canvas="#ededeb",
    grid="#e3e3e0",
    card="#ffffff",
    subcard="#e2e2df",
    border="#cfcfca",
    accent="#e85d2a",
    accent_tint="#fbe9e2",
    ok="#238756",
    ok_tint="#e1f2e9",
    warn="#b88214",
    warn_tint="#f7eedb",
    text="#141414",
    muted="#5c5c58",
)


def txt(
    x: float,
    y: float,
    content: str,
    *,
    fill: str,
    size: float = 11,
    weight: str = "400",
    anchor: str = "start",
    letter_spacing: float = 0,
) -> str:
    ls = f' letter-spacing="{letter_spacing}"' if letter_spacing else ""
    return (
        f'<text x="{x}" y="{y}" fill="{fill}" font-family="{FONT_FAMILY}" '
        f'font-size="{size}" font-weight="{weight}" text-anchor="{anchor}"{ls}>'
        f"{escape(content)}</text>"
    )


def rect(
    x: float,
    y: float,
    w: float,
    h: float,
    *,
    fill: str,
    stroke: str | None = None,
    stroke_width: float = 1,
    rx: float = 14,
) -> str:
    s = f' stroke="{stroke}" stroke-width="{stroke_width}"' if stroke else ""
    return f'<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{rx}" fill="{fill}"{s}/>'


def pill(
    right_x: float,
    y: float,
    label: str,
    *,
    fg: str,
    bg: str,
    size: float = 8.5,
) -> str:
    w = round(len(label) * size * 0.62 + 12, 1)
    h = 16
    x = round(right_x - w, 1)
    return "\n".join(
        [
            rect(x, y - 11.5, w, h, fill=bg, rx=4),
            txt(
                round(x + w / 2, 1),
                y - 0.5,
                label,
                fill=fg,
                size=size,
                weight="600",
                anchor="middle",
                letter_spacing=0.4,
            ),
        ]
    )


def arrow(
    x1: float,
    y1: float,
    x2: float,
    y2: float,
    *,
    color: str,
    marker_id: str,
    label: str | None = None,
    label_y: float | None = None,
    label_x: float | None = None,
    label_color: str | None = None,
) -> str:
    parts = [
        f'<line x1="{x1}" y1="{y1}" x2="{x2}" y2="{y2}" '
        f'stroke="{color}" stroke-width="1.5" marker-end="url(#{marker_id})"/>'
    ]
    if label:
        lx = label_x if label_x is not None else round((x1 + x2) / 2, 1)
        ly = label_y if label_y is not None else y1 - 6
        parts.append(
            txt(
                lx,
                ly,
                label,
                fill=label_color or color,
                size=8.5,
                weight="600",
                anchor="middle",
            )
        )
    return "\n".join(parts)


def bullet_row(
    x: float,
    y: float,
    dot_color: str,
    label: str,
    *,
    text_color: str,
    size: float = 10,
    right_label: str | None = None,
    right_x: float | None = None,
    right_color: str | None = None,
) -> str:
    parts = [
        f'<circle cx="{x + 4}" cy="{y - 3.5}" r="3" fill="{dot_color}"/>',
        txt(x + 14, y, label, fill=text_color, size=size, weight="500"),
    ]
    if right_label and right_x is not None:
        parts.append(
            txt(
                right_x,
                y,
                right_label,
                fill=right_color or text_color,
                size=9,
                anchor="end",
            )
        )
    return "\n".join(parts)


def render_svg(t: Theme) -> str:
    # Column geometry: 24 + 252 + 38 + 332 + 38 + 252 + 24 = 960
    lx, lw = 24, 252
    cx, cw = 314, 332
    rx, rw = 684, 252

    lines: list[str] = [
        '<?xml version="1.0" encoding="UTF-8"?>',
        (
            '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 960 440" '
            'width="960" height="440" role="img" '
            'aria-labelledby="vapor-arch-title vapor-arch-desc">'
        ),
        "<title id=\"vapor-arch-title\">Vapor Architecture</title>",
        (
            "<desc id=\"vapor-arch-desc\">"
            "Vapor terminal wrapper and in-place PTY swap connected to vapord pool coordinator, "
            "pooled Claude Code, Codex, and Antigravity accounts, and lifecycle plugins."
            "</desc>"
        ),
        "<defs>",
        # Subtle background grid pattern
        (
            f'<pattern id="grid-{t.name}" width="24" height="24" patternUnits="userSpaceOnUse">'
            f'<path d="M 24 0 L 0 0 0 24" fill="none" stroke="{t.grid}" stroke-width="1"/>'
            "</pattern>"
        ),
        # Arrowhead markers
        (
            f'<marker id="arrow-accent-{t.name}" viewBox="0 0 10 10" refX="8" refY="5" '
            'markerWidth="6" markerHeight="6" orient="auto-start-reverse">'
            f'<path d="M 1 1.5 L 8.5 5 L 1 8.5 z" fill="{t.accent}"/>'
            "</marker>"
        ),
        (
            f'<marker id="arrow-ok-{t.name}" viewBox="0 0 10 10" refX="8" refY="5" '
            'markerWidth="6" markerHeight="6" orient="auto-start-reverse">'
            f'<path d="M 1 1.5 L 8.5 5 L 1 8.5 z" fill="{t.ok}"/>'
            "</marker>"
        ),
        (
            f'<marker id="arrow-muted-{t.name}" viewBox="0 0 10 10" refX="8" refY="5" '
            'markerWidth="6" markerHeight="6" orient="auto-start-reverse">'
            f'<path d="M 1 1.5 L 8.5 5 L 1 8.5 z" fill="{t.muted}"/>'
            "</marker>"
        ),
        (
            f'<marker id="arrow-warn-{t.name}" viewBox="0 0 10 10" refX="8" refY="5" '
            'markerWidth="6" markerHeight="6" orient="auto-start-reverse">'
            f'<path d="M 1 1.5 L 8.5 5 L 1 8.5 z" fill="{t.warn}"/>'
            "</marker>"
        ),
        "</defs>",
        # Background canvas + grid
        f'<rect width="960" height="440" fill="{t.canvas}"/>',
        f'<rect width="960" height="440" fill="url(#grid-{t.name})"/>',
        # Header eyebrow
        f'<circle cx="30" cy="31" r="4" fill="{t.accent}"/>',
        txt(
            42,
            35,
            "VAPOR ARCHITECTURE  ·  vapor.town",
            fill=t.text,
            size=11,
            weight="700",
            letter_spacing=1.2,
        ),
        # Header right legend
        f'<circle cx="702" cy="31" r="3.5" fill="{t.accent}"/>',
        txt(711, 34.5, "Coordinator", fill=t.muted, size=9.5),
        f'<circle cx="792" cy="31" r="3.5" fill="{t.ok}"/>',
        txt(801, 34.5, "Active", fill=t.muted, size=9.5),
        f'<circle cx="854" cy="31" r="3.5" fill="{t.warn}"/>',
        txt(863, 34.5, "Limit/Reset", fill=t.muted, size=9.5),
        f'<line x1="24" y1="47" x2="936" y2="47" stroke="{t.border}" stroke-width="1"/>',
        # =====================================================================
        # LEFT COLUMN: Terminal / Rex Pane + In-Place PTY Wrapper
        # =====================================================================
        # Top card: Your Terminal / Rex Pane
        rect(lx, 60, lw, 132, fill=t.card, stroke=t.border, rx=14),
        txt(lx + 16, 80, "CLIENT", fill=t.muted, size=9, weight="600", letter_spacing=1.0),
        txt(lx + 16, 99, "Your Terminal / Rex Pane", fill=t.text, size=12, weight="700"),
        txt(lx + 16, 115, "CLI sessions + live pool TUI", fill=t.muted, size=9.5),
        rect(lx + 14, 126, lw - 28, 52, fill=t.subcard, rx=8),
        txt(lx + 24, 145, "$ vapor claude|codex|agy", fill=t.text, size=10, weight="600"),
        txt(lx + 24, 165, "$ vapor  (Kitty / Unicode)", fill=t.muted, size=9.5),
        # Vertical connector: Terminal -> PTY Wrapper
        arrow(
            lx + lw / 2,
            192,
            lx + lw / 2,
            224,
            color=t.muted,
            marker_id=f"arrow-muted-{t.name}",
            label="PTY",
            label_x=lx + lw / 2 + 20,
            label_y=212,
            label_color=t.muted,
        ),
        # Bottom card: In-Place PTY Wrapper
        rect(lx, 228, lw, 188, fill=t.card, stroke=t.border, rx=14),
        txt(lx + 16, 248, "SESSION RUNTIME", fill=t.muted, size=9, weight="600", letter_spacing=1.0),
        txt(lx + 16, 267, "In-Place PTY Wrapper", fill=t.text, size=12, weight="700"),
        rect(lx + 14, 280, lw - 28, 122, fill=t.subcard, rx=8),
        bullet_row(lx + 24, 302, t.warn, "vapor-vt limit detection", text_color=t.text, size=9.8),
        bullet_row(lx + 24, 329, t.ok, "OSC 7501 status updates", text_color=t.text, size=9.8),
        bullet_row(lx + 24, 356, t.accent, "Transcript staging", text_color=t.text, size=9.8),
        bullet_row(lx + 24, 383, t.ok, "Zero-jump child swap", text_color=t.text, size=9.8),
        # =====================================================================
        # CENTER COLUMN: vapord Pool Coordinator (Accent Highlight)
        # =====================================================================
        rect(cx, 60, cw, 356, fill=t.card, stroke=t.accent, stroke_width=1.6, rx=14),
        txt(cx + 16, 80, "POOL COORDINATOR", fill=t.accent, size=9, weight="700", letter_spacing=1.0),
        pill(cx + cw - 16, 80, "REX · TAILSCALE", fg=t.accent, bg=t.accent_tint, size=8.2),
        txt(cx + 16, 102, "vapord Pool Coordinator", fill=t.text, size=13.5, weight="700"),
        txt(cx + 16, 120, "HTTP · WS /v1/events · UDS", fill=t.muted, size=9.8),
        txt(cx + 16, 135, "Shared across hosts via rex forward", fill=t.muted, size=9.2),
        # Subcard 1: Ranked Lease Ledger
        rect(cx + 14, 149, cw - 28, 76, fill=t.subcard, stroke=t.border, stroke_width=0.8, rx=10),
        rect(cx + 14, 161, 3, 52, fill=t.ok, rx=1.5),
        txt(cx + 26, 171, "Ranked Lease Ledger", fill=t.text, size=11, weight="700"),
        pill(cx + cw - 24, 171, "LEAN 4 + TLA+", fg=t.ok, bg=t.ok_tint, size=8),
        txt(cx + 26, 191, "vapor-core · total-order ranking", fill=t.muted, size=9.5),
        txt(cx + 26, 209, "5h-window demotion · frontier cap", fill=t.muted, size=9.5),
        # Subcard 2: Native Quota Probers
        rect(cx + 14, 237, cw - 28, 76, fill=t.subcard, stroke=t.border, stroke_width=0.8, rx=10),
        rect(cx + 14, 249, 3, 52, fill=t.accent, rx=1.5),
        txt(cx + 26, 259, "Native Quota Probers", fill=t.text, size=11, weight="700"),
        pill(cx + cw - 24, 259, "NO BROWSER", fg=t.muted, bg=t.card, size=8),
        txt(cx + 26, 279, "claude -p /usage · codex app-server", fill=t.muted, size=9.5),
        txt(cx + 26, 297, "agy usage --json  (live windows)", fill=t.muted, size=9.5),
        # Subcard 3: Inline Codex Auto-Reset
        rect(cx + 14, 325, cw - 28, 76, fill=t.subcard, stroke=t.border, stroke_width=0.8, rx=10),
        rect(cx + 14, 337, 3, 52, fill=t.warn, rx=1.5),
        txt(cx + 26, 347, "Inline Codex Auto-Reset", fill=t.text, size=11, weight="700"),
        pill(cx + cw - 24, 347, "IN-SESSION", fg=t.warn, bg=t.warn_tint, size=8),
        txt(cx + 26, 367, "account/rateLimitResetCredit/consume", fill=t.muted, size=9.2),
        txt(cx + 26, 385, "Claim earned resets without rotating", fill=t.muted, size=9.5),
        # =====================================================================
        # RIGHT COLUMN: Pooled Accounts + Lifecycle Plugins
        # =====================================================================
        # Top card: Pooled Accounts
        rect(rx, 60, rw, 166, fill=t.card, stroke=t.border, rx=14),
        txt(rx + 16, 80, "PROVIDERS", fill=t.muted, size=9, weight="600", letter_spacing=1.0),
        txt(rx + 16, 99, "Pooled Accounts", fill=t.text, size=12, weight="700"),
        txt(rx + 16, 115, "Isolated config dirs per profile", fill=t.muted, size=9.5),
        rect(rx + 14, 126, rw - 28, 86, fill=t.subcard, rx=8),
        bullet_row(
            rx + 24,
            147,
            t.ok,
            "Claude Code",
            text_color=t.text,
            size=10,
            right_label="~/.claude*",
            right_x=rx + rw - 24,
            right_color=t.muted,
        ),
        bullet_row(
            rx + 24,
            172,
            t.ok,
            "Codex",
            text_color=t.text,
            size=10,
            right_label="$CODEX_HOME",
            right_x=rx + rw - 24,
            right_color=t.muted,
        ),
        bullet_row(
            rx + 24,
            197,
            t.ok,
            "Antigravity",
            text_color=t.text,
            size=10,
            right_label="agy profiles",
            right_x=rx + rw - 24,
            right_color=t.muted,
        ),
        # Bottom card: Lifecycle Plugins
        rect(rx, 242, rw, 174, fill=t.card, stroke=t.border, rx=14),
        txt(rx + 16, 262, "EXTENSIONS", fill=t.muted, size=9, weight="600", letter_spacing=1.0),
        txt(rx + 16, 281, "Lifecycle Plugins", fill=t.text, size=12, weight="700"),
        txt(rx + 16, 297, "~/.config/vapor/plugins/", fill=t.muted, size=9.5),
        rect(rx + 14, 308, rw - 28, 94, fill=t.subcard, rx=8),
        bullet_row(rx + 24, 328, t.accent, "vapor-plugin-claude-reset", text_color=t.text, size=9.5),
        bullet_row(
            rx + 24,
            350,
            t.ok,
            "tokscale",
            text_color=t.text,
            size=9.5,
            right_label="usage sync",
            right_x=rx + rw - 24,
            right_color=t.muted,
        ),
        bullet_row(
            rx + 24,
            372,
            t.ok,
            "vapor-browser",
            text_color=t.text,
            size=9.5,
            right_label="WKWebView MCP",
            right_x=rx + rw - 24,
            right_color=t.muted,
        ),
        bullet_row(rx + 24, 392, t.muted, "Custom hooks & WS workers", text_color=t.muted, size=9.2),
        # =====================================================================
        # INTER-COLUMN ORTHOGONAL ARROWS
        # =====================================================================
        # Left Top -> Center (TUI snapshot / probe)
        arrow(
            lx + lw,
            126,
            cx - 2,
            126,
            color=t.muted,
            marker_id=f"arrow-muted-{t.name}",
            label="TUI",
            label_y=119,
        ),
        # Left Bottom -> Center (lease / limit report)
        arrow(
            lx + lw,
            296,
            cx - 2,
            296,
            color=t.accent,
            marker_id=f"arrow-accent-{t.name}",
            label="lease",
            label_y=289,
        ),
        # Center -> Left Bottom (handoff / swap target)
        arrow(
            cx,
            340,
            lx + lw + 2,
            340,
            color=t.ok,
            marker_id=f"arrow-ok-{t.name}",
            label="swap",
            label_y=354,
        ),
        # Center -> Right Top (native quota probes)
        arrow(
            cx + cw,
            126,
            rx - 2,
            126,
            color=t.accent,
            marker_id=f"arrow-accent-{t.name}",
            label="probe",
            label_y=119,
        ),
        # Right Top -> Center (window telemetry)
        arrow(
            rx,
            166,
            cx + cw + 2,
            166,
            color=t.ok,
            marker_id=f"arrow-ok-{t.name}",
            label="quota",
            label_y=180,
        ),
        # Center -> Right Bottom (lifecycle events)
        arrow(
            cx + cw,
            316,
            rx - 2,
            316,
            color=t.accent,
            marker_id=f"arrow-accent-{t.name}",
            label="events",
            label_y=309,
        ),
        # Right Bottom -> Center (claim_reset capability)
        arrow(
            rx,
            358,
            cx + cw + 2,
            358,
            color=t.warn,
            marker_id=f"arrow-warn-{t.name}",
            label="reset",
            label_y=372,
        ),
        "</svg>",
    ]
    return "\n".join(lines) + "\n"


def main() -> None:
    out_dir = Path(__file__).resolve().parent
    for theme in (DARK, LIGHT):
        out_path = out_dir / f"architecture-{theme.name}.svg"
        out_path.write_text(render_svg(theme), encoding="utf-8")
        print(f"wrote {out_path}")


if __name__ == "__main__":
    main()
