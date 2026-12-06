# Unified Vapor architecture: views, local ML, malleable slots, and per-user D1 sync

This document specifies the multi-client architecture uniting **`vapord`**, **`vapor-tui`**, **`Vapor.app` (macOS)**, **`VaporIOS` (iPhone and iPad)**, **`vaportown` Cloud Relay**, and the **Vapor plugin packages** (`@vapor/forum`, `@vapor/notes`, `@vapor/bonsai-namer`, and user-authored lenses).

It extends the page-plugin and sync specifications in [03: Vapor app UI-page plugin architecture](https://github.com/vaportown/vapor-forum/blob/main/wiki/03-app-ui-plugin-architecture.md), [04: Managed SQLite and Cloudflare D1 sync, local embeddings, and GC](https://github.com/vaportown/vapor-forum/blob/main/wiki/04-sqlite-d1-sync-embeddings-and-gc.md), and [05: Agentic SDK, data modeling, and additive migrations](https://github.com/vaportown/vapor-forum/blob/main/wiki/05-agentic-sdk-and-data-model.md).

---

## 1. Shared client core (`vapor-app-core` + UniFFI)

All Vapor app clients share one state, sync, search, key-intent, and UI-slot engine in Rust (**`vapor-app-core`**), paired with native 120 Hz renderers:

```mermaid
flowchart TD
    Spec["Declarative View & Token Spec (specs/ui/workspace.spec.yaml + theme.toml)"]
    Core["vapor-app-core (Rust: Store, SQLite Sync, Search, KeyIntents, QuickJS-NG Slot Engine)"]
    DB[("Local WAL SQLite (~/.local/share/vapor/vapor.db)")]
    ML["VaporML Service (ANE Parakeet + MLX Gemma/Inkling/Cerebellum/Clef/Bonsai)"]

    TUI["vapor-tui (Rust Native: Immediate Layout + Kitty Graphics + DEC 2026)"]
    Mac["VaporApp (macOS: AppKit 120 Hz Layer-Backed + VaporUI)"]
    iOS["VaporIOS (iOS/iPadOS: UIKit 120 Hz + Shared VaporUI)"]

    Core <--> DB
    Core <--> ML
    Core -->|"Direct Rust link"| TUI
    Core -->|"UniFFI C-ABI / XCFramework"| Mac
    Core -->|"UniFFI C-ABI / XCFramework"| iOS
    Spec --> TUI
    Spec --> Mac
    Mac -.->|"Shared Responsive VaporUI (Compact == iOS)"| iOS
```

### Design invariants
1. **Single client core (`vapor-app-core`):**
   - `SurfaceSession` connects through a local Unix socket or a configured HTTP origin. A paired client sends its bearer credential over verified TLS or loopback.
   - WebSocket events and HTTP reads share a sequence. Each read carries its starting sequence and refresh generation so consumers can preserve newer edits. A relay access denial closes the session.
   - Owns `PoolReducer`, `TaskPresentation` (`Needs you`, `Working`, `Ready`, and `Recent`), `SessionBrowser` multi-word search and selection stability, `ProjectCatalog` Git-worktree folding, modal and chord `KeyIntent` resolution, local SQLite sync outbox, and plugin slot evaluation.
   - Linked directly into `vapor-tui` in Rust and exposed via **UniFFI** to macOS and iOS.
2. **Shared design tokens and immediate TUI layout:**
   - `vapor-tui`, `Vapor.app`, and `VaporIOS` share the **Obsidian Swiss-Grid** palette (`#141414` panel, `#101010` footer, `#1c1c1c` field, `#1b1b1b` menu, `#f2f2f0` ink, `#e85d2a` accent, 6-slot OKLCH provider palette, and `OpenMono Nerd` glyphs).
   - `vapor-tui` uses immediate-mode `split(rect, axis, tracks)` layout, `define_primitive` focus, key, and mouse contracts, a z-ordered `OverlayHost` (matching `VaporOverlayCoordinator`), and content-addressed Kitty Graphics Protocol sprites (`\x1b_Ga=T,f=100,c=2,r=1...` inside DEC Mode 2026 synchronized frames).
3. **Responsive narrow Mac and iOS parity (`ViewportClass`):**
   - Setting `Vapor.app` minimum width to **`360pt`** lets one `ViewportClass` govern layout across Apple platforms and TUI:
     - **`Regular` (`>= 620pt` or `>= 100 cols`):** Two-column split (`296pt` sidebar + `1px` hairline + detail, composer, or plugin pane).
     - **`Compact` (`< 620pt` or `< 100 cols`):** Collapses into the single-column `VaporIOS` stack with custom UIKit 120 Hz `VaporSmoothScrollView`, cross-platform `VaporOverlayCoordinator` menus (zero stock `Menu` or `Picker`), and native SwiftUI `Path` SVG provider marks.
4. **Build-time spec-to-native generation:**
   - Runtime rendering stays deterministic at 120 Hz (`<= 8.33 ms` frame budget) using `VaporUI` and `vapor-tui` primitives, gated by `scripts/generate-surface.py --check` and replayable `ra` visual and interaction checks across Mac Regular, Mac Compact, iOS, and headless TUI.

---

## 2. On-device ML infrastructure (`VaporML`)

`VaporML` scopes hardware-accelerated local inference across macOS (`vapord` `/v1/ml/*` loopback for CLI, TUI, and plugins) and iOS (in-process), isolating **Apple Neural Engine (ANE)** workloads from **Metal GPU (MLX)** workloads so voice dictation does not contend with LLM or icon generation. Candidate models use permissive open licenses (`Apache-2.0` across `FluidAudio`, `EmbeddingGemma 2`, `Gemma 4`, `Inkling 2 Mini`, `Cerebellum-2B`, `Cloudflare/clef-flash`, and `Bonsai Image 4B`, plus `CC-BY-4.0` with NVIDIA attribution for `parakeet-ultra-coreml`):

| Capability | Candidate models and tiering | Quantized size | Hardware and runtime | Role and target latency budget |
| :--- | :--- | :--- | :--- | :--- |
| **Voice prompting** | **`FluidInference/parakeet-ultra-coreml`** (`CC-BY-4.0`, Parakeet TDT 0.6B v3; 35 MB `whistle` first-run fallback) | **632 MB** (shared App Group cache) | **Core ML ANE** (`FluidAudio`, `Apache-2.0`) | Hold-to-speak dictation (`300 ms` rolling preview target, `3.5s` quiet-trough commit, hallucination guard, and `<= 50 ms` target release-to-ready ceiling). |
| **Multimodal embeddings** | **`EmbeddingGemma 2`** (`Apache-2.0`, Gemma 4 base; MRL 256d `int8` + 256-bit binary) | **~400 MB** | **MLX / Core ML** | Unified text, code, screenshot, and audio semantic search (`<= 1 ms` target Hamming scan budget -> `int8` + `FTS5` RRF; computed locally, never synced). |
| **Local LLM** | **32 GB+ Mac:** **`Inkling 2 Mini`** (`Apache-2.0`, 26.4B / 3.4B active looped MoE) or **`Gemma 4 26B-A4B`**<br>**16–24 GB Mac:** **`Gemma 4 E4B`**<br>**iOS & 8 GB Mac:** **`Gemma 4 E2B`** | `18 GB` / `2.5 GB` / `1.3 GB` | **MLX Swift** (+ DSpark drafter) | Offline summarization, session naming, prompt refinement, and Forum compaction. |
| **Single-pass decision router** | **iOS & 8–16 GB Mac:** **`Cerebellum-2B`** (`Apache-2.0`)<br>**24 GB+ Mac:** **`Cloudflare/clef-flash`** (`Apache-2.0`, 9B) | `1.2 GB` / `5.5 GB` | **MLX / `/v1/ml/decide`** (prefill-only, 0 output tokens) | Single-pass (`10 to 35 ms` target prefill budget) calibrated probability scoring over schemas for `route_dispatch`, attention triage, and safety checks. |
| **Session micro-icons** | **PrismML `Bonsai Image 4B`** (`Apache-2.0`, 1-bit / 1.58-bit distilled FLUX.2 Klein 4B) | **`0.93 GB`** (1-bit) | **MLX Swift** (Mac, iPhone, and iPad) | Stylized `128×128` session and project icons (`<= 500 ms` target generation budget; `~4 KB` content-addressed PNG/WebP). |

---

## 3. Malleable UI slots and QuickJS-NG TypeScript runtime

Drawing on **Symbolics CLIM Presentation Types**, **Smalltalk Morphic**, and **Emacs `defadvice`**, Vapor separates **open entity facets** from **composable slot presenters** so core Vapor views can be extended without forking native Swift or Rust code:

1. **Open `facets` map:** Core entities (`TaskRecord`, `AccountRecord`, `Project`, and `ForumPost`) carry `facets: Map<Namespace, JsonValue>` persisted in SQLite and synced via D1.
2. **Named semantic slots and `:around` / `:after` / `:replace` advice:**
   - Core views expose stable slots: `session.row.{leading_visual, title, badges, meta, trailing_actions, context_menu}`, `session.detail.{header_visual, attention_card, body_cards, footer}`, `composer.{chips, tools, text_transforms}`, and `workspace.pages`.
   - Example (`@vapor/bonsai-namer`): hooks `name_task`, generates a concise session title and `128×128` Bonsai icon stored in `_vapor_blobs` (`sha256:...`), writes `facets["session-art"]`, and wraps `session.row.leading_visual` with an `:around` `IconTile` lens that renders natively in macOS (`18×18pt` `CALayer`), iOS (`18×18pt` `UIImage`), and Kitty TUI (`2×1` cell PNG with `OpenMono Nerd` fallback on standard terminals).
3. **Embedded QuickJS-NG TypeScript sandbox (with optional in-isolate `wasmi` compute):**
   - **`rquickjs` (QuickJS-NG) + Rust TypeScript type-stripping** runs inside `vapor-app-core` and `vapor-plugin-host`.
   - Plugins are zero-build `.ts` files (`64 MB` heap limit, `50 ms` instruction-fuel budget per UI lens pass, zero ambient I/O globals, pure bytecode interpretation compatible with iOS App Store rules) targeting a `<= 2 ms` hot-reload budget and syncing across devices via D1.
   - Inside each QuickJS isolate, a deterministic WASI-free WebAssembly interpreter (`wasmi`) is available as an optional compute kernel (`WebAssembly.instantiate`) while keeping `.ts` as the single authoring format. Desktop OS helpers (`vapor-browser`, `claude-reset`) run under `vapord` with macOS Seatbelt or Linux Landlock profiles.
4. **Signed `.vpkg` registry:**
   - Static Git-backed index plus content-addressed `.vpkg` bundles on Cloudflare R2 (`$0` egress), Ed25519-signed (`minisign`), presenting permission-diff approval cards whenever an install or upgrade requests capability scopes (`storage`, `facets_write`, `ml`, `network`, or `ui_slots`).

---

## 4. Unified `vapor.db`, per-user isolated D1 + R2 sync, and unit economics

Local state consolidates into `~/.local/share/vapor/vapor.db` (WAL SQLite with `core_*`, `plugin_<id>__*`, `_vapor_outbox`, `_vapor_blobs`, and local-only `_vapor_vec_index`; raw credentials remain in `0600` local files or Keychain).

### Sync mechanics and `$10/mo` cost bounds
On Vapor Pro (`$10/mo`, or **`~$9.41/mo` net after Stripe**), Cloudflare Workers Paid includes **100,000 D1 databases at `$0` base surcharge**:
- **Per-user isolated D1 (`vapor-u-<accountId>`):** Provisioned via the Cloudflare D1 Control Plane API on first Pro sync (`users.d1_database_id` in the central auth D1) and sequenced through single-threaded `UserPoolDO`. Every user gets physical tenant isolation, safe plugin `CREATE TABLE` DDL, and single-command account deletion (`DROP DATABASE`).
- **Trigger-deduplicated outbox and string HLC:** Rapid local edits to the same `(namespace, table_name, pk)` coalesce in SQLite via `UNIQUE(namespace, table_name, pk)` triggers before the `1.5s` flush, using fixed-width lexicographic HLCs (`<ms:13><counter:4>-<device:16hex>`) for field-level LWW and `max(fence)` for task claims.
- **D1, R2, and local storage split:**
  - **Blobs `> 8 KB` (icons, screenshots, audio, and snapshots)** go to **Cloudflare R2** (`$0.015/GB-mo`, 50× lower than D1's `$0.75/GB-mo`, `$0` egress), gated by `sha256` verification and outbound secret scrubbing.
  - **`FTS5` and `int8` embeddings stay local** (never creating shadow FTS5 tables in D1, avoiding 10–25× D1 row-write amplification), and plugin D1 tables cap at `<= 3` secondary indexes.
- **Per-account hard quotas in `UserPoolDO`:**
  - `500 MB` D1 cap (`$0.375/mo` max), `10 GB` R2 cap (`$0.15/mo` max), `500,000` synced write ops/mo (`60/min` token bucket per plugin, `~$0.50–$1.20/mo` max), and indexed `server_seq` pulls (`50M` scans/mo = `$0.05/mo`).
  - Under this quota model, a typical active Pro user is budgeted at **`~$0.06/mo` (`99%` gross margin)**, and a 100%-saturated user stays bounded below **`~$1.20–$1.89/mo` (`>80%` gross margin)**, falling back to local-only SQLite if a runaway plugin exhausts its rate bucket.
