<!-- synced from vaportown/.github WRITING.md sha256:c01e9a574018522ac430aca8fde2931b05430fc203a9c70866210e34d189ed5b -->

# Internal writing and voice

This guide governs agent responses, code comments, commits, pull requests, plans, and knowledge-base notes across `vaportown` repositories. [`STYLE.md`](STYLE.md) extends these rules to public prose, documentation, interfaces, and essays.

This is the canonical copy in `vaportown/.github`. Repositories keep a synced copy for offline use; rules for one repository go under `## Repository additions` at the end.

## Write for the spoken voice

- Lead with the answer, outcome, or required action.
- Take a clear position. State the conclusion and the reason that supports it.
- Connect related ideas into coherent paragraphs. Do not stack choppy single-line sentences that all carry equal weight.
- Aim for an average sentence length of 14 to 18 words. Split or listify any sentence before it passes 28 words.
- Do not force each paragraph to announce its point in the first sentence and repeat it in the last.
- Delete throat-clearing openers, recaps, setup-and-payoff framing, and decorative closing lines.
- Ask a question only when the reader must answer it or when that question is the page's subject. Never use rhetorical questions for momentum.
- Ban rhetorical strawman contrasts (*"not just a wrapper, it is a platform"*). Keep operational mechanism contrasts (*"starts a fresh session from your transcript rather than mutating an active session ID"*) and corrections of real misconceptions.
- Do not build rhythm from repeated negatives, contrasting pairs, parallel sentence templates, or reflexive groups of three. List three items only when three exist.
- Keep parallel grammar when a list, procedure, table, or exact comparison requires it.
- Prefer concrete verbs over noun phrases that hide the action. Write "evaluate", not "perform an evaluation".
- Unpack long stacks of nouns so the causal or structural relationship between terms is explicit.
- Delete filler intensifiers, AI-slop verbs, and self-grading adjectives (*honest, plain, factual, calm, lightweight, clean, thoughtful*). [`STYLE.md`](STYLE.md#banned-ai-slop-and-self-grading-lexicon) holds the full banned lexicon.
- Replace abstract slogans and personification with the actor, action, object, and result. Name a technical property when it changes a decision, never as a tagline.
- Use one accurate qualifier when uncertainty matters. Remove empty or repeated hedges.
- Use natural contractions when they fit the spoken cadence. Do not force a stiff register.
- Keep enthusiasm proportional to the evidence. Do not perform excitement or agreement.
- Use no em dashes (U+2014) and no exclamation marks in prose. Separate clauses with periods, colons, commas, or short parentheses so logic stays explicit.
- Use the Oxford comma in every series (`Claude Code, Codex, and Antigravity`).
- Use humor rarely, and never let humor carry technical meaning.

These rules target rhetorical habits rather than necessary grammar. Keep a contrast, qualifier, parallel structure, or technical noun whenever accuracy requires it.

## Keep technical prose exact

- Preserve facts, names, numbers, quotations, links, code, commands, units, and necessary qualifications.
- Use one stable noun for each concept across code notes, plans, CLI output, and docs. Define an unfamiliar term at its first use.
- Step down the [three-altitude progressive-disclosure ladder](STYLE.md#step-down-the-three-altitude-ladder): open on the felt workflow problem and outcome, state the cause-and-effect model, then show code or proof depth.
- Cap inline parenthetical definitions at one short gloss (`<= 10` words) per paragraph. Move longer definitions into a separate sentence, a glossary table, or a [`<MarginNote>`](ENGINEERING_ESSAYS.md#offload-dense-definitions-into-tufte-margin-notes).
- Keep exact code identifiers, interface values, proper product names, and approved repository vocabulary.
- Prefer a shorter familiar word only when it preserves the exact technical distinction.
- Hold the technical precision floor. Never trade internal governance jargon for casual vagueness; use exact developer English (see the [translation table in `STYLE.md`](STYLE.md#write-for-the-reader-not-the-build)):

| Vague or casual phrasing (avoid) | Exact developer English (use) |
| --- | --- |
| *"Auto works out the project"* | *"Auto infers the repository from your prompt"* |
| *"the things on a page that can be clicked"* | *"interactive elements"* |
| *"comes back in 44 minutes"* | *"resets in 44m"* |
| *"keeps Vapor off that account"* | *"holds routing to that account"* |
| *"What needs what"* | *"System requirements"* |

- Prefer active voice when the actor and action matter. Use passive voice when the actor is unknown or the receiver is the subject.
- Give one required action per numbered procedural step, starting with an imperative verb.
- State a prerequisite condition before the command that depends on it.
- Put required actions inside numbered steps rather than callout notes. Reserve notes for non-blocking context.
- Start safety warnings with the condition and risk, then state the consequence and safe path.
- Use a vertical list or table when running prose hides parallel parameters, states, or comparisons.
- Use inclusive, internationally legible English. Avoid regional idioms, sports metaphors, slang, and unexplained acronyms.

[ASD-STE100 Simplified Technical English, Issue 9](https://www.asd-ste100.org/assets/files/ASD-STE100_ISSUE9.pdf) is an optional standard for controlled procedures. Apply its restricted dictionary only when a contract or safety runbook requires STE, and never claim compliance without a full audit.

## Keep the structure operational

- Use bulleted lists for parallel independent items, numbered lists for ordered steps, tables for multi-attribute comparisons, and paragraphs for connected reasoning.
- Write informative, sentence-case headings that state the point or task. Do not use decorative emoji, numbered `01 //` prefixes, or slash ornaments.
- Reserve callout boxes for destructive actions, breaking changes, security boundaries, or required user action.
- Name the exact file path, function, count, command, commit SHA, date, and error message.
- State the scale of a change at its true size. A configuration edit is a configuration edit.
- Report failures with denominators and specifics. Write "3 of 41 tests fail" and name the three failing tests.
- State skipped checks, unverified environments, and real uncertainty once where they affect a decision.
- Stop when the evidence or useful content ends. Never append a summary paragraph, aphorism, or "This highlights..." closer to text the reader just read.
- Record an AI review as an AI review. Before calling copy complete, check every line against [`STYLE.md`](STYLE.md) and state what you did not verify.
- Match length to the reader's next decision. Cut details that do not change what the reader builds, runs, or decides.

## Match the writing surface

- **Agent responses** state the answer or result first, followed by concise evidence and any unverified boundary. Match the user's register and time pressure.
- **Code comments** explain intent, invariants, trade-offs, or non-obvious hazards such as lock ordering or PID reuse. Never narrate what the syntax already says.
- **Commits and pull requests** lead with the user-visible or architectural outcome and why it changed. Keep file-by-file inventories secondary.
- **Pull request descriptions vs durable docs:** PR bodies and commit messages describe a diff ("fixes", "replaces", "now"). READMEs, docs, and product pages describe current behavior in the present tense.
- **Internal governance vocabulary:** Terms from `AGENTS.md`, CI gates, and admission records stay inside commits, PR bodies, and internal plans. Translate them into observable user behavior before text leaves the repository ([`STYLE.md`](STYLE.md#write-for-the-reader-not-the-build)).
- **Canonical Vapor naming:** Use exact product names in prose (`Vapor`, `Vapor.app`, `Vapor Browser`, `Vapor Forum`, `Vapor Music`, `Rex`, `ra`) and backticked binaries (`vapor`, `vapord`, `vapor-browser`). Never write `VaporTown` in prose; `vaportown` is the GitHub organization and `vapor.town` is the domain.
- **Knowledge-base notes** use complete sentences, durable context, dated primary links, and descriptive titles.
- **Riffs and spoken transcripts** preserve first-person voice and genuine uncertainty while repairing transcription errors. Do not flatten spoken thinking into bullet-point boilerplate.

## Repository additions

None.
