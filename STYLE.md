<!-- synced from vaportown/.github STYLE.md sha256:3adcf919cb4e6b950af4db7e6c41b102c927d19004515accf6b7e214a110d5de -->

# Public writing style

This guide governs public prose across `vaportown` and studio sites: product pages, docs, READMEs, UI copy, CLI output, metadata, essays, and model-drafted text. Apply the voice and precision rules in [`WRITING.md`](WRITING.md) first. Companion guides specialize each surface:

- [`DOCUMENTATION_GUIDELINES.md`](DOCUMENTATION_GUIDELINES.md) sets Diátaxis page forms, copy-buffer hygiene, and HTML/Markdown/`llms.txt` parity.
- [`README_GUIDELINES.md`](README_GUIDELINES.md) defines the seven-step repository trust path.
- [`CLI_MENU_STYLE.md`](CLI_MENU_STYLE.md) sets CLI budgets, exit codes, JSON envelopes, and Rex-native macOS menu bar and window microcopy.
- [`MESSAGING.md`](MESSAGING.md) defines the portfolio messaging record, canonical names, and channel limits.
- [`ARTICLE_COPY.md`](ARTICLE_COPY.md) and [`ENGINEERING_ESSAYS.md`](ENGINEERING_ESSAYS.md) govern product introductions, launch beats, and foundational technical essays.
- [`GENERATION_STYLE.md`](GENERATION_STYLE.md) holds the versioned prompt block for model-generated public text.

This is the canonical copy in `vaportown/.github`. Repositories keep a synced copy for offline use; rules for one repository go under `## Repository additions` at the end.

## Target register: quiet builder-to-builder authority

Public Vapor and studio prose pairs deep backstage engineering with direct, concise frontstage prose:

1. **Lead with the user's capability** in developer English so a stranger knows what they can do within the first eight words.
2. **Name the concrete mechanism** in one sentence, without leaking internal governance jargon or retreating into folksy vagueness.
3. **Show a real artifact immediately:** an executable command, a rendered native view on real sample state, a protocol trace, or a denominated measurement.
4. **Place formal proofs and boundaries where they answer skepticism** (in `## Verification & architecture`, reference tables, and engineering essays), never crammed into hero headlines.

## Step down the three-altitude ladder

Every public page, essay, major `h2` section, and README serves two readers at once: builders shipping daily with AI and systems engineers auditing the internals. Step down three progressive-disclosure altitudes in order:

1. **Altitude 1: Felt problem and outcome (zero systems jargon).** Open with the everyday workflow problem and observable result any AI builder recognizes in five seconds. Keep protocol acronyms, struct names, localhost ports, and proof tools out of this first beat.
2. **Altitude 2: Everyday cause-and-effect model.** State how the software solves that problem using concrete actors, actions, and visible state transitions before naming wire protocols, data structures, or specifications.
3. **Altitude 3: Verifiable systems depth with margin notes.** Present shipped code, wire frames, `TLA+` invariants, `Lean 4` theorems, and denominated benchmarks. Move first-mention term glosses and design asides out of inline parentheses into [Tufte margin notes](ENGINEERING_ESSAYS.md#offload-dense-definitions-into-tufte-margin-notes).

- **Dual-audience rule.** Write so a builder who has never heard of `PTY`, `OSC 7501`, `TLA+`, `UUIDv5`, or `D1` learns something concrete and feels invited to use the tool. Give systems engineers exact mechanisms and proof artifacts below without hand-waving.
- Never jump straight from Altitude 1 into Altitude 3, and never stack multiple parenthetical definitions inside one Altitude 3 paragraph.

## Leave the reader with a clearer model

- Write for an AI builder who has not read your repository, internal plans, or source files, stepping down from everyday workflow outcomes to systems depth.
- State the page's central claim and why it matters before introducing secondary detail.
- Introduce every person, organization, specification, and unfamiliar technical term at first use. Never make a hyperlink carry context that the sentence omits.
- Make every page stand on its own. Links deepen an explanation; they are never prerequisites for understanding the current page.
- Organize explanations around the reader's questions, not repository layout, internal schemas, or build chronology. Reference pages may mirror a public CLI, API, or config schema.
- Cite primary sources for external claims. Use a secondary summary only when it contributes independent analysis or measurements, and state that contribution directly.
- Distinguish controlled benchmarks, formal proofs, deterministic simulations, official specifications, and single-machine observations. Never present an anecdote as a general law or a budget ceiling as a measured latency.
- Do not invent strawman alternatives or fake industry controversies to stage an argument. Compare against real alternatives using explicit criteria.
- Keep private implementation paths, internal editorial gates, and agent orchestration logs off public pages. State public behavior, inspectable evidence, and decision-changing limits.
- After editing, confirm a first-time reader can state what the product does, how it works, and where its boundary sits after one pass.

## Use a direct voice

- State what the software does and let the reader judge its quality.
- Address the reader as "you" in instructions and workflows. Never write "the human", "the operator", or "end users".
- Use present tense for shipped behavior and past tense for dated historical events.
- Use first person ("we") only when a named studio or author stands behind the statement.
- Name the exact command, control, flag, state, unit, limit, and outcome.
- State limits and edge cases directly. An exact boundary makes every surrounding claim more credible.
- Use zero exclamation marks and zero all-capitals emphasis in prose or UI.

### Banned AI-slop and self-grading lexicon

Delete every word in these three categories across all public and internal prose:

- **Minimizers and filler intensifiers:**
  *simply, just, easily, effortlessly, cleanly, completely, genuinely, really, truly, actually*.
- **AI-slop verbs and hype labels:**
  *delve, tapestry, testament, landscape* (for a market), *realm, amid, pivotal, underscore, showcase, leverage* (as a verb), *utilize, harness* (as a verb), *unlock, empower, elevate, supercharge, seamless, seamlessly, robust* (without naming the failure mode), *powerful, game-changer, cutting-edge, battle-tested, first-class, journey* (for a workflow), *"in today's world"*.
- **Self-grading adjectives:**
  Never grade your own prose, product, comparison, or caveat as *honest, plain, factual, calm, checked, real, clear, lightweight,* or *thoughtful*. Title a limits section `Limits`, never `Honest limits` or `The landscape, plainly sorted`.

## Edit without changing meaning

Confirm the exact technical truth before compressing a sentence. Preserve facts, identifiers, numbers, denominators, links, commands, and truth-bearing conditions.

- Target an average sentence length of 14 to 18 words. Vary rhythm naturally, and split or listify any sentence before it passes 28 words.
- Delete stock metaphors, clichés, and decorative idioms. Keep an analogy only when it maps a novel mechanism onto a familiar mental model without distorting edge cases.
- Choose the shortest word that keeps the exact technical distinction. Keep established systems terms (*daemon, socket, Keychain, worktree, ring buffer, idempotency key, exit code*) when casual substitutes blur behavior.
- Delete every word that adds no fact, causal link, boundary, or spoken cadence.
- Prefer active voice when the actor and action matter; use passive voice when the receiver of the action is the natural subject.
- Define a necessary domain term once at first mention, then use that exact noun everywhere on the page.
- Read edited prose aloud. Restore a transition or explicit conjunction if tight editing turned connected reasoning into telegraphic fragments.
- Preserve every condition that governs whether a claim holds: *on macOS 14+*, *while unlocked*, *opt-in*, *by default*, *on Apple silicon*, *on loopback*. Audit every absolute word (*all, any, every, never, always, zero*) against current source code before shipping.
- Hold style guides, fixtures, and prompt examples to the same standard. Every example about a shipped Vapor or studio product must match current source code.

## Support each claim

- Give every headline, summary (`dek`), feature card, callout, and launch beat one concrete, verifiable claim.
- **Number-for-Adjective rule.** Replace adjectives (*fast, instant, smooth, reliable*) with a number, unit, mechanism, or boundary (`120 Hz ProMotion scroll`, `exits 3 when no TTY is attached`).
- **Swap Test:** Rewrite or delete any sentence an unrelated tool could publish unchanged ("Built for modern engineering teams to move faster with confidence").
- Remove self-congratulation from release notes, docs, and marketing pages. State what the software does, why it matters, and what the reader can run.
- Place each qualification beside the claim it bounds. Never write a sweeping headline that the subhead or footnote quietly walks back.
- Verify every command, flag, version, license, price, benchmark, and capability against current source or release artifacts before publishing. Marketing copy rots faster than code; treat an unverified page claim as a bug.
- Date historical screenshots, traces, and benchmarks explicitly, and confirm that every copyable command runs on the current release.

## Write for the reader, not the build

Repository instructions (`AGENTS.md`), CI workflows, and formal specs rely on compact governance and state-machine vocabulary. On a public page or README opening, those words describe internal process instead of what the tool does for the reader. Stripping them out carelessly produces the opposite flaw: folksy vagueness that sounds imprecise to engineers.

- **Banned backstage governance words in public openings, heroes, and UI:**
  *admission, admitted, qualification, qualified, custody, settlement, settled, receipt, attest, attested, evidence-backed, provenance* (as a badge), *bounded, boundary, typed, contract, fenced, lease, manifest, promoted, gate, lane, workstream, surface, projection, foundation, substrate, authority, inert, canonical, retained, source pilot, source-bound, steel thread,* and *owns* (for a record or file).
- **Formal proof placement:** Keep formal invariant names (`NoStaleOriginalStop`, `JournalBeforeClick`, `EpochMonotonicity`) and escape codes (`OSC 7501`) out of opening paragraphs and marketing heroes. Introduce and define them in `## Verification & architecture`, reference tables, or engineering essays.
- **Hold the technical precision floor** when translating internal terms into public prose:

| Internal / backstage leak (avoid in openings) | Over-corrected folksy vagueness (never use) | Builder-to-builder public prose (use) |
| --- | --- | --- |
| `NoStaleOriginalStop` / `monotonic integer fences` | *"waits a bit before switching accounts"* | *"confirms the stalled CLI process has exited before starting your backup account"* |
| `admission ledger` / `unqualified lane` | *"keeps Vapor off it"* | *"holds routing to an account that hit its quota limit"* |
| `workspace routing classifier` | *"Auto works out the project"* | *"Auto infers the repository from your prompt"* |
| `interactive DOM projection` / `JournalBeforeClick` | *"the things on a page that can be clicked"* | *"interactive elements, recording each target before clicking"* |
| `cooldown window` / `rate-limit settlement` | *"comes back in 44 minutes"* | *"resets in 44m"* |
| `substrate & surface matrix` | *"What needs what"* | *"System requirements"* |
| `OSC 7501 telemetry projection` | *"talks to your terminal window"* | *"streams live session status over terminal escape sequences"* |
| `500-seed DST suite` (in H1 or first sentence) | *"tested a bunch of ways"* | *"verified across 500 deterministic simulation seeds"* (placed under `## Verification & architecture`) |

- Do not stack precision modifiers (*exact, explicit, full, complete, independently, retained*) unless removing the word makes the sentence false. "Sign only the exact retained draft" becomes "Sign the saved draft."
- Do not let one repeated noun or framing verb become a page's tic. Keep the word where it marks a real technical distinction and rewrite surrounding echoes.
- Write complete sentences rather than verbless ad fragments ("All your subscriptions. One router.") or automatic three-verb slogans ("Route, fence, and resume").
- Ban rhetorical strawman contrasts ("A router for your sessions, not a new text editor"). Keep operational mechanism contrasts and contrasts that correct a real user assumption ("Isolated `WKWebView` profiles, not your personal Chrome").
- Cut unverifiable superlatives (*the first, the only, the fastest*) unless a dated, linked primary source proves them.

## Give marketing pages a readable path and hard budgets

Every Vapor and studio landing page follows strict structural and character budgets so pages stay scannable at desktop and mobile widths:

| Element | Hard budget | Job and rules |
| --- | --- | --- |
| **Eyebrow** | 2 to 4 words, `<= 32` chars | Category or doc group in sentence case with no period (`Menu bar app and CLI`, `How-to guide`). Ban `01 //` prefixes, slashes, and route history (`formerly /lab`). |
| **Marketing H1** | 5 to 10 words, `<= 60` chars | Sentence case. One concrete capability or outcome. The first eight words tell a new visitor what they can do. |
| **Hero subhead** | 20 to 40 words, `<= 240` chars | One or two complete sentences. Sentence 1 states the user job and outcome; sentence 2 names the core mechanism. Push secondary capabilities below the fold. |
| **Hero CTAs** | 1 primary + at most 1 secondary | Sentence case, 2 to 4 words, verb + object (`Download for macOS`, `Install the CLI`, `Read the docs`). Optional quiet link below; never render three or more hero buttons. |
| **Friction microcopy** | 1 line, `<= 75` chars | Placed beside download, install, or auth actions to state OS floor, chip, license, or local storage (`macOS 14+, Apple silicon, FSL-1.1-MIT`). |
| **Section H2** | 4 to 9 words, `<= 65` chars | Sentence case. States what the section proves, shows, or teaches. Ban empty signposts (`Overview`, `Features`, `Details`). |
| **Feature card** | Title `<= 5` words; body 18 to 35 words (`<= 180` chars) | One capability paired with one mechanism, boundary, or metric. Vary openings across sibling cards: mix `When...` triggers, imperative commands, and capability leads. |
| **README lead** | H1 + 1 to 2 sentences (`<= 220` chars) | Durable product identity, primary outcome, and platform or license scope. Zero formal-proof or internal state identifiers above `## Verification & architecture`. |
| **Doc quickstart** | `<= 3` commands | Numbered imperative steps to the first visible output, with zero OS or flag branching on the initial path. |
| **Essay title & dek** | Title `<= 68` chars; dek `<= 180` chars | Sentence case, zero two-part clickbait colons. Title names the problem, mechanism, or result; dek states the thesis and measurable outcome. |

- Order sections around the visitor's questions: what it lets them do, a real run, the core mechanism, installation, alternatives, and limits.
- Show a recognizable developer task and its output above the fold: the real Rex-native interface, an interactive diagram, or an executable CLI run. Never use a `--help` dump, SHA-256 checksum table, or raw test log as a hero preview.
- Render code with the shared syntax highlighter and an explicit language tag. Use terminal chrome strictly for shell commands and interactive terminal output; render config files, `TLA+` specs, and source code in code blocks.
- Keep copy buttons strictly executable. Strip `$ ` or `% ` prompts and stdout from copied text, avoid `...` truncation, and support horizontal scroll on narrow screens.
- Maintain at least 4.5:1 text and icon contrast across light and dark themes, including hover, focus, and selected states. Never assume white text passes contrast on a brand accent without checking luminance.

## Present data and visuals with Tufte integrity

Quantitative claims, benchmarks, architecture diagrams, and status charts follow Edward Tufte's principles of analytical design:

- **Maximize the data-ink and fact-word ratio.** Every stroke in a graphic and every word in a benchmark caption carries information. Strip chartjunk: heavy gridlines, decorative frames, gradients, 3D bars, dual Y-axes, and ornamental icons.
- **Maintain a Lie Factor of 1.0.** Visual magnitudes (bar lengths, areas, slope angles, timeline intervals) scale in exact 1:1 proportion to the underlying numbers. Start bar and area charts at a zero baseline; never crop an axis to make a 4% difference look like a 3x leap.
- **Put denominators and exclusions beside every measurement.** Never publish a bare latency, speedup, or percentage. State `p50`/`p99`, sample count `n`, chip, OS, and exclusions (`p99 = 1.8 ms over n = 5,000 loopback calls on M3 Max; excludes startup`).
- **Lock small multiples to shared axes.** Lock adjacent comparison panels to identical X and Y scales. Keep zero-count or unsupported rows visible so gaps and trade-offs remain legible.
- **Separate enforced budgets from measured results.** Distinguish a CI ceiling (`<= 8.33 ms` 120 Hz frame budget) from an observed run (`3.1 ms measured p99 at commit 84459be`). Render a budget as a labeled threshold line or separate column, never inside the measured column.
- **Label series directly.** Place series names and threshold values directly on the line, bar, or arrow instead of using a detached color legend. Never rely on color alone to distinguish series.

## Describe the product that exists now

- Write durable pages in the present tense. Diff words (*now, no longer, still, remains unchanged, existing, retains, formerly, v0.2*) belong in `CHANGELOG.md` and GitHub Releases, never in READMEs, docs, or landing pages.
- Record historical facts with explicit versions or dates ("Added in v0.4.0") only when migration context requires it.
- Derive every displayed version number and install snippet from a single release record or `package.json` / Cargo / Swift version source, and verify parity in automated checks.
- On any rename, retirement, or split, update prose, CLI help, `AGENTS.md`, `CONTRIBUTING.md`, `llms.txt`, redirects, and legal pages together. All active Vapor repository links point to `github.com/vaportown/*` with zero stale `hraness/*` drift.
- Mention a retired product only in a changelog, redirect notice, or registry `formerly` record. Never reference retired internal prototypes on public pages.

## Keep one definition per product

- Each product maintains one canonical messaging record in the portfolio registry (`category`, `tagline`, `short`, `meta`, `medium`, `long`), defined in [`MESSAGING.md`](MESSAGING.md). Homepages, GitHub About descriptions, package manifests, Homebrew formulas, CLI bare screens, README leads, and `llms.txt` summaries derive from that record.
- Shorten descriptions by cutting clauses from the longer field, never by inventing compact house jargon.
- Render repeated copy from one source constant across visible HTML, JSON-LD structured data, and raw `.md` twins.
- Describe sibling integrations only when shipped code in both repositories supports the workflow, using the registered relation sentence.

## Cite sources exactly

- Open every external URL, DOI, arXiv ID, RFC, and vendor doc link before publishing. Confirm the author, title, year, and claim match the source.
- Enclose only verbatim source text in quotation marks with its named speaker. Paraphrase everything else directly.
- Cite numbers from a paper's or benchmark's own results section rather than secondary citations, preserving mean vs median, sample size, and population.
- Match claim strength to source evidence. A preprint is a preprint, loopback latency is not WAN throughput, and a sibling tool's benchmark is not yours.

## Write evergreen explanations

- Build each explanation or technique article around one specific engineering question, a reasoned answer, and a concrete example or artifact the reader can trace. See [`ENGINEERING_ESSAYS.md`](ENGINEERING_ESSAYS.md) for deep-dive technical essays.
- Focus on durable mechanisms and public interfaces. Keep agent task logs, internal file reorganizations, test-count bragging, and PR chronologies out of educational prose.
- Keep "as of", "recently", and build numbers out of evergreen prose. Store `published`, `updated`, and `checkedOn` in metadata, using prose dates only for historical sequence.
- Repair weak explanations, stale screenshots, and broken links in existing pages before adding new articles.

## State each limit once

Readers trust software that names its boundaries directly; they tune out pages that repeat defensive caveats in every paragraph.

- State version and platform status once beside installation, and state feature-specific limits once beside the control or workflow they affect.
- Phrase scope boundaries positively at their true extent. Write "Benchmarks run over `127.0.0.1` loopback on macOS 15" rather than listing every untested network topology.
- State credential rules once ("OAuth tokens stay in your Mac Keychain and go only to configured provider APIs"). Link the security page for full threat-model details.
- Never close a page, README, or essay with a laundry list of disclaimers.

## Match the text to its reader

- Keep agent-only orchestration protocols (reservation windows, acknowledgement handshakes, machine-only JSON schemas) inside Agent Skills or dedicated agent reference pages. Give human-facing READMEs and landing pages two sentences and a link.
- Ensure public setup steps require only publicly installable tools and credentials the reader owns.
- Treat ambient UI text, SVG labels, sample terminals, and fixtures as real copy. Never fabricate customer quotes, company endorsements, or unrecorded benchmarks.
- Never hide crawler-targeted keyword text from human readers.

## Write titles and descriptions as sentences of their own

- Write `<meta name="description">` as one or two complete sentences totaling 110 to 160 characters that name the product or topic and state one concrete capability or fact. Keep every page description unique across the site.
- Never generate meta descriptions by slicing body text mid-sentence or appending `...`.
- Join the page title and brand name once in `<title>` using the site's separator (`·`, `|`, or `:`).
- Keep Open Graph / social share titles and descriptions specific to each route rather than falling back to homepage metadata on interior pages.
- Write social card `alt` descriptions in 125 characters or fewer describing what the graphic shows.
- Advance `updated` timestamps only when substantive page content changes, never on automated rebuilds.

## Use canonical naming and text conventions

### Vapor product and command names

| Kind | Canonical form | Rules |
| --- | --- | --- |
| Suite & core product | `Vapor` | Proper noun. Never write `VaporTown` (CamelCase) in prose, headings, or UI, and never use `Vapor` as a common noun. |
| macOS app bundle | `Vapor.app` | Use when distinguishing the native macOS application bundle from the CLI or suite; otherwise `Vapor` suffices in UI. |
| Sibling products | `Vapor Browser`, `Vapor Forum`, `Vapor Music`, `Rex`, `ra` | Preserve exact capitalization (`ra` lowercase in prose unless set in an all-caps catalog; `Rex` capitalized for the native UI kit). |
| Executables & daemons | `` `vapor` ``, `` `vapord` ``, `` `vapor-browser` ``, `` `ra` `` | Always set CLI binaries, daemons, flags, and config keys in inline `code`. |
| GitHub org & web domain | `vaportown`, `vapor.town` | Use `vaportown` only when naming the GitHub organization (`vaportown/vapor`) and `vapor.town` only when naming the website domain or URL. |
| Third-party platforms | `macOS`, `Apple silicon`, `WKWebView`, `Keychain`, `Claude Code`, `Codex`, `Antigravity`, `TLA+`, `Lean 4` | Use official vendor casing everywhere (`Apple silicon` uses lowercase `silicon`). |

### Typography, punctuation, and numbers

- **Sentence case** for new headings, nav links, buttons, tabs, table headers, form labels, menu items, and empty states. When quoting a macOS System Settings pane or shipped UI label verbatim, preserve its exact on-screen casing (`Privacy & Security`, `Open VaporBrowser`, `Claim Reset`).
- **Periods:** End complete sentences (including callouts, table descriptions that form full sentences, and standalone `dek` lines) with a period. Omit periods from headings, eyebrows, buttons, menu items, badges, and short labels.
- **Oxford comma:** Use the serial comma before the conjunction in every list of three or more items (`Rust, Swift, and TypeScript`).
- **Zero em dashes in authored text:** Ban em dashes (U+2014) and spaced hyphens (` - `) in prose, titles, `dek` lines, metadata, UI strings, captions, and prompts. Rewrite with periods, colons, commas, or short parentheses; preserve original punctuation in quoted third-party titles, and use `Baseline`, `None`, or `n/a` in empty table cells.
- **Zero exclamation marks** in public prose, UI copy, CLI output, docs, or social posts.
- **Quotation marks:** Use curly quotation marks in rendered web prose and straight quotation marks in code, CLI output, JSON, and config literals.
- **Ellipsis (`…`):** Append `…` on a UI control only when choosing it opens another input or confirmation step. Never use `...` for trailing mood in prose.
- **Numbers.** Spell out standalone counts zero through nine in narrative prose (`three accounts`, `two processes`, `one-line banner`). Use numerals for 10+, hyphenated modifiers (`5-hour`, `8-character`, `2x2`), ranges (`1 to 2 seconds`), measurements, versions, exit codes, budgets, counts, dates, and money (`3 ms`, `v1.2.0`).
- **Plural agreement:** Format dynamic UI and CLI counts with proper singular/plural agreement (`0 sessions`, `1 session`, `2 sessions`), and test zero, one, and plural cases.

## Write captions, alt text, and credits

- Describe what an image, diagram, or screenshot shows in context (`alt` `<= 125` chars for social cards; concise and literal for inline figures). Never repeat the surrounding heading verbatim or begin with "Image of" or "Screenshot of".
- Include a visible caption only when it adds analytical context: the benchmark denominator, the state being demonstrated, or how to read the axes. Omit filler captions such as "Illustration" or "Product preview".
- Credit generation tools and models by their exact current names when editorial artwork is used.

## Keep article illustrations coherent

- Give each article collection one visual language: shared line weight, neutral ground, one primary brand color, and at most one subordinate accent. Avoid stock-art gloss, neon gradients, and mismatched per-post styles.
- Generate editorial illustrations with [SlopCamera](https://slopcamera.com) and commit the prompt, references, and generation record. Check legibility at full and card sizes in light and dark themes.
- Make every diagram or lead illustration convey one structural relationship rather than generic floating UI chrome or decorative tech iconography.

## Write social text

- Posts on X, Bluesky, Threads, and LinkedIn follow every rule here: sentence case, Oxford comma, zero em dashes (U+2014), and zero exclamation marks. Omit emoji, hashtags, and thread counters (`1/7`) unless a repository addition opts in for one channel.
- Keep image alt text to 125 characters or fewer, and link canonical URLs without tracking query parameters.
- Build launch threads from verified `LaunchFacts` records following [`GENERATION_STYLE.md`](GENERATION_STYLE.md) and [`MESSAGING.md`](MESSAGING.md).

## Write focused documentation

- Assign every documentation page one primary Diátaxis job: tutorial, how-to guide, reference, or explanation ([`DOCUMENTATION_GUIDELINES.md`](DOCUMENTATION_GUIDELINES.md)).
- Lead with what the reader accomplishes or learns. Never open with "In this document, we will explore...".
- Start numbered steps with imperative verbs, one action per step, stating prerequisites first. Keep copyable code blocks free of `$ ` prompts and stdout.
- Keep load-bearing facts in searchable text and tables, never trapped solely inside an image.

## Keep interface copy operational

- Never invent marketing taglines or decorative subtitle prose inside an application window, menu bar panel, or settings sheet.
- Use one literal noun or state heading per view (`Accounts`, `Active sessions`, `Browser profiles`). Add helper text only when a constraint, side effect, or non-obvious behavior changes the user's choice.
- Keep normal healthy operation quiet. Reserve banners, badges, and status callouts for active work, quota cooldowns, or recoverable errors.
- Use specific `Verb + noun` labels on buttons and menu items (`Hold account`, `Close tab`, `Revoke token`), never `Submit`, `OK`, or `Yes`. Use `New <noun>` to open a creation sheet and `Create <noun>` to commit it.
- In empty states, name what is absent in one sentence and provide the single primary action to create or connect it.
- In errors, state what failed, why, and the exact recovery action or command without blaming the user or writing "Oops" or "Something went wrong".
- Follow [`CLI_MENU_STYLE.md`](CLI_MENU_STYLE.md) for CLI output budgets, exit codes, JSON envelopes, macOS permission notices, and Rex-native macOS menu bar and overlay controls.

## Vary a generated series

- Give each generated or templated page its own opening sentence, section headings, and ending based on its specific evidence rather than cloning the first entry's cadence.
- Stop on the last supported fact, measurement, or runnable command. Never append a closing paragraph about what an event *signals, underscores, highlights, reflects,* or *represents*, and never end on an aphorism.
- Never narrate the generation pipeline (fetches, crawls, paywalls, candidate rankings, prompt versions, or skipped feeds) inside reader-facing prose.

## Write prompts that produce public text

- Point any drafting prompt, skill, or template at `WRITING.md`, `STYLE.md`, and the versioned block in [`GENERATION_STYLE.md`](GENERATION_STYLE.md). State the target reader, surface, and maximum character or word budget.
- Audit prompt instructions and few-shot examples against every rule they enforce: a prompt containing em dashes, staged contrasts, or placeholder attributions will reproduce them in output.
- Set length budgets as ceilings rather than minimums so scarce evidence produces a short, accurate note instead of padded filler.
- Inspect real generated outputs after every prompt revision before shipping.

## Keep tests and guides from freezing copy

- Automated tests pin objective contracts: commands, flags, versions, counts, URLs, JSON schemas, character budgets, zero stale `hraness/*` URLs, zero authored em dashes (U+2014), and zero slop words. Do not freeze marketing sentences unless testing a synced block.
- Assert real patterns (such as `/^v\d+\.\d+\.\d+$/` or resolving relative links), never hardcoded filler strings.
- Validate essay provenance notes from structured review records; do not add AI-disclosure badges to product pages, READMEs, or UI surfaces.

## Say who wrote and who checked

- Product websites, apps, READMEs, and docs carry no AI-drafting badges. Published essays and blog posts are the explicit exception: every essay renders the visible provenance note defined in [`GENERATION_STYLE.md`](GENERATION_STYLE.md) and [`ARTICLE_COPY.md`](ARTICLE_COPY.md), naming the recorded independent reviewer.
- Record drafting and review provenance in source control: human-authored prose, AI-drafted prose, independent AI review (naming the model), and human review. Never call AI review human review or credit unedited AI prose to a sole human author.

## Repository additions

None.
