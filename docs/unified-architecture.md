# 06 — Unified Vapor Architecture: Surfaces, Local ML, Malleable Slots & Per-User D1 Sync

This document locks the end-to-end multi-surface architecture uniting **`vapord`**, **`vapor-tui`**, **`Vapor.app` (macOS)**, **`VaporIOS` (iPhone/iPad)**, **`vaportown` Cloud Relay**, and the **Vapor Plugin Ecosystem** (`@vapor/forum`, `@vapor/notes`, `@vapor/bonsai-namer`, and user-authored lenses).

It extends the earlier page-plugin and sync sketches in [03 — App UI Plugin Architecture](https://github.com/vaportown/vapor-forum/blob/main/wiki/03-app-ui-plugin-architecture.md), [04 — SQLite ↔ D1 Sync, Embeddings & GC](https://github.com/vaportown/vapor-forum/blob/main/wiki/04-sqlite-d1-sync-embeddings-and-gc.md), and [05 — Agentic SDK & Data Model](https://github.com/vaportown/vapor-forum/blob/main/wiki/05-agentic-sdk-and-data-model.md).

---

## 1. Zero-Drift Surface Architecture (`vapor-app-core` + UniFFI)

All Vapor app surfaces share a single canonical state, sync, search, key-intent, and UI-slot engine in Rust (**`vapor-app-core`**), paired with 100% platform-native 120Hz renderers:

```mermaid
flowchart TD
    Spec["Declarative Surface & Token Spec (specs/ui/*.ron + theme.toml)"]
    Core["vapor-app-core (Rust: Store, SQLite Sync, Search, KeyIntents, QuickJS-NG Slot Engine)"]
    DB[("Local WAL SQLite (~/.local/share/vapor/vapor.db)")]
    ML["VaporML Service (ANE Parakeet + MLX Gemma/Inkling/Cerebellum/Clef/Bonsai)"]

    TUI["vapor-tui (Rust Native: Immediate Layout + Kitty Graphics + DEC 2026)"]
    Mac["VaporApp (macOS: AppKit 120Hz Layer-Backed + VaporUI)"]
    iOS["VaporIOS (iOS/iPadOS: UIKit 120Hz + Shared VaporUI)"]

    Core <--> DB
    Core <--> ML
    Core -->|"Direct Rust link"| TUI
    Core -->|"UniFFI C-ABI / XCFramework"| Mac
    Core -->|"UniFFI C-ABI / XCFramework"| iOS
    Spec --> TUI
    Spec --> Mac
    Mac -.->|"Shared Responsive VaporUI (Compact == iOS)"| iOS
```

### Key Principles
1. **One Client Brain (`vapor-app-core`):**
   - Owns `PoolReducer`, `TaskPresentation` (`Needs you` / `Working` / `Ready` / `Recent`), `SessionBrowser` multi-word search and selection stability, `ProjectCatalog` git-worktree folding, modal/chord `KeyIntent` resolution, local SQLite sync outbox, and plugin slot evaluation.
   - Linked directly into `vapor-tui` in Rust and exposed via **UniFFI** to macOS and iOS.
2. **Unified Design Tokens & Immediate TUI Ergonomics:**
   - `vapor-tui`, `Vapor.app`, and `VaporIOS` share the exact **Obsidian Swiss-Grid** palette (`#141414` panel, `#101010` footer, `#1c1c1c` field, `#1b1b1b` menu, `#f2f2f0` ink, `#e85d2a` accent, 6-slot OKLCH provider palette, and `OpenMonoNerd` glyphs).
   - `vapor-tui` adopts immediate-mode `split(rect, axis, tracks)` layout, `define_primitive` focus/key/mouse contracts, a z-ordered `OverlayHost` (matching `VaporOverlayCoordinator`), and content-addressed Kitty Graphics Protocol sprites (`\x1b_Ga=T,f=100,c=2,r=1...` inside DEC Mode 2026 synchronized frames).
3. **Responsive Narrow Mac == iOS (`ViewportClass`):**
   - Lowering `Vapor.app` minimum width from `700pt` to **`360pt`** lets a single `ViewportClass` govern layout across Apple platforms and TUI:
     - **`Regular` (`>= 620pt` / `>= 100 cols`):** Two-column split (`296pt` sidebar + `1px` hairline + detail/composer/plugin surface).
     - **`Compact` (`< 620pt` / `< 100 cols`):** Collapses seamlessly into the single-column `VaporIOS` stack with custom UIKit 120Hz `VaporSmoothScrollView`, cross-platform `VaporOverlayCoordinator` menus (zero stock `Menu`/`Picker`), and native SwiftUI `Path` SVG provider marks.
4. **LLM-Assisted Spec-to-Native Compilation (Zero Runtime Render Tax):**
   - Runtime rendering stays 100% deterministic at 120Hz using framework-ized `VaporUI` and `vapor-tui-kit` primitives. Build-time/agentic translation maps surface spec changes into native Swift and Rust adapters gated by static style lints and replayable `ra` visual/interaction journeys across Mac Regular, Mac Compact, iOS, and headless TUI.

---

## 2. Shared On-Device ML Infrastructure (`VaporML`)

`VaporML` packages local hardware-accelerated inference across macOS (`vapord` `/v1/ml/*` loopback for CLI/TUI/plugins) and iOS (in-process), isolating **Apple Neural Engine (ANE)** workloads from **Metal GPU (MLX)** workloads so live voice dictation never contends with LLM or image generation. All models use commercially permissive open licenses (`Apache-2.0` across `FluidAudio`, `EmbeddingGemma 2`, `Gemma 4`, `Inkling 2 Mini`, `Cerebellum-2B`, `Cloudflare/clef-flash`, and `Bonsai Image 4B`, plus `CC-BY-4.0` with NVIDIA attribution for `parakeet-ultra-coreml`):

| Capability | Model(s) & Tiering | Quantized Size | Hardware / Runtime | Role in Vapor |
| :--- | :--- | :--- | :--- | :--- |
| **Realtime Voice Prompting** | **`FluidInference/parakeet-ultra-coreml`** (`CC-BY-4.0`, Parakeet TDT 0.6B v3; 35 MB `whistle` first-run fallback) | **632 MB** (shared App Group cache) | **Core ML ANE** (`FluidAudio`, `Apache-2.0`) | Hold-to-speak live dictation (`300 ms` rolling tail preview + `3.5s` quiet-trough commit + hallucination guard; `< 50 ms` release-to-ready). |
| **Multimodal Embeddings** | **`EmbeddingGemma 2`** (`Apache-2.0`, Gemma 4 base; MRL 256d `int8` + 256-bit binary) | **~400 MB** | **MLX / Core ML** | Unified text + code + screenshot + audio semantic search (`< 1 ms` Hamming → `int8` + `FTS5` RRF; computed locally, never synced). |
| **Local LLM** | **32 GB+ Mac:** **`Inkling 2 Mini`** (`Apache-2.0`, 26.4B / 3.4B active looped MoE) or **`Gemma 4 26B-A4B`**<br>**16–24 GB Mac:** **`Gemma 4 E4B`**<br>**iOS & 8 GB Mac:** **`Gemma 4 E2B`** | `18 GB` / `2.5 GB` / `1.3 GB` | **MLX Swift** (+ DSpark drafter) | Offline summarization, session naming, prompt refinement, and Forum compaction. |
| **Single-Pass Decision Router** | **iOS & 8–16 GB Mac:** **`Cerebellum-2B`** (`Apache-2.0`)<br>**24 GB+ Mac:** **`Cloudflare/clef-flash`** (`Apache-2.0`, 9B) | `1.2 GB` / `5.5 GB` | **MLX / `/v1/ml/decide`** (prefill-only, 0 output tokens) | Single-pass (`10–35 ms`) calibrated probability scoring over typed schemas for `route_dispatch`, attention triage, and safety gates. |
| **Session Micro-Icons** | **PrismML `Bonsai Image 4B`** (`Apache-2.0`, 1-bit / 1.58-bit distilled FLUX.2 Klein 4B) | **`0.93 GB`** (1-bit) | **MLX Swift** (Mac, iPhone, iPad) | Sub-second (`~0.5s`) `128×128` stylized session & project icons (`~4 KB` content-addressed PNG/WebP). |

---

## 3. Malleable UI Slots & Embedded QuickJS-NG TypeScript Runtime

Inspired by **Symbolics CLIM Presentation Types**, **Smalltalk Morphic**, and **Emacs `defadvice`**, Vapor separates **Open Entity Facets** from **Composable Slot Presenters** so even the primary Vapor UI is user- and agent-modifiable without forking native Swift/Rust views:

1. **Open `facets` Bag:** Core entities (`TaskRecord`, `AccountRecord`, `Project`, `ForumPost`) carry `facets: Map<Namespace, JsonValue>` persisted in SQLite and synced via D1.
2. **Named Semantic Slots & `:around` / `:after` / `:replace` Advice:**
   - Core surfaces expose stable slots: `session.row.{leading_visual, title, badges, meta, trailing_actions, context_menu}`, `session.detail.{header_visual, attention_card, body_cards}`, `composer.{chips, tools}`, and `workspace.pages`.
   - Example (`@vapor/bonsai-namer`): Hooks `name_task`, generates a concise session title + `128×128` Bonsai icon stored in `_vapor_blobs` (`sha256:...`), writes `facets["session-art"]`, and wraps `session.row.leading_visual` with an `:around` `IconTile` lens—rendering natively in Mac (`18×18pt` `CALayer`), iOS (`18×18pt` `UIImage`), and Kitty TUI (`2×1` cell PNG with `OpenMonoNerd` fallback on plain terminals).
3. **Embedded QuickJS-NG TypeScript Sandbox (+ Optional In-Isolate Compute WASM):**
   - **`rquickjs` (QuickJS-NG) + instant Rust TypeScript type-stripping** lives directly inside `vapor-app-core`.
   - Plugins are plain, zero-build `.ts` files (`64 MB` heap limit, `50 ms` instruction-fuel budget per UI lens pass, zero ambient I/O globals, pure bytecode interpretation compliant with iOS App Store rules) that hot-reload in `< 2 ms` and sync across devices via D1.
   - Inside each QuickJS isolate, a deterministic WASI-free WASM interpreter (`wasmi`) is available strictly as an optional compute accelerator (`WebAssembly.instantiate`) for heavy math/codec kernels, keeping `.ts` as the single authoring format. Desktop-only OS helpers (`vapor-browser`, `claude-reset`) run in `vapord` under auto-generated macOS Seatbelt / Linux Landlock profiles.
4. **Zero-Ops Signed Registry (`.vpkg`):**
   - Static Git-backed sparse index + content-addressed `.vpkg` bundles on Cloudflare R2 (`$0` egress), Ed25519-signed (`minisign`), with Rex-native permission-diff approval cards whenever an install or upgrade requests new capability scopes (`storage`, `facets_write`, `ml`, `network`, `ui_slots`).

---

## 4. Unified `vapor.db` + Per-User Isolated D1 + R2 Sync & Unit Economics

All local state consolidates into `~/.local/share/vapor/vapor.db` (WAL SQLite with `core_*`, `plugin_<id>__*`, `_vapor_outbox`, `_vapor_blobs`, and local-only `_vapor_vec_index`; raw credentials remain in `0600` local files / Keychain).

### Sync Mechanics & Hard `$10/mo` Opex Guardrails
On Vapor Pro (`$10/mo` → **`~$9.41/mo` net after Stripe**), Cloudflare Workers Paid includes **100,000 D1 databases at `$0` extra**:
- **Per-User Isolated D1 (`vapor-u-<accountId>`):** Lazily provisioned via the Cloudflare D1 Control Plane API on first Pro sync (`users.d1_database_id` in the central auth D1) and sequenced through single-threaded `UserPoolDO`. Every user gets physical tenant isolation, safe plugin `CREATE TABLE` DDL, and instant GDPR `DROP DATABASE`.
- **Trigger-Deduplicated Outbox + String HLC:** Rapid local edits to the same `(namespace, table_name, pk)` coalesce in SQLite via `UNIQUE(namespace, table_name, pk)` triggers before the `1.5s` flush, using fixed-width lexicographic HLCs (`<ms:13><counter:4>-<device:16hex>`) for field-level LWW and `max(fence)` for task claims.
- **Strict D1 vs. R2 vs. Local Split:**
  - **Blobs `> 8 KB` (icons, screenshots, audio, snapshots)** go to **Cloudflare R2** (`$0.015/GB-mo`, 50× cheaper than D1’s `$0.75/GB-mo`, `$0` egress), gated by `sha256` verification and outbound secret scrubbing.
  - **`FTS5` & `int8` Embeddings stay 100% local** (never creating shadow FTS5 tables in D1, avoiding 10–25× D1 row-write amplification) and plugin D1 tables cap at `<= 3` secondary indexes.
- **Per-Account Hard Quotas in `UserPoolDO`:**
  - `500 MB` D1 cap (`$0.375/mo` max) + `10 GB` R2 cap (`$0.15/mo` max) + `500,000` synced write ops/mo (`60/min` token bucket per plugin, `~$0.50–$1.20/mo` max) + indexed `server_seq` pulls (`50M` scans/mo = `$0.05/mo`).
  - Typical active Pro user costs **`~$0.06/mo` (`99%` gross margin)**; worst-case 100%-saturated user is mathematically bounded below **`~$1.20–$1.89/mo` (`>80%` gross margin)**, degrading cleanly to local-only SQLite if a runaway plugin trips its rate bucket.
