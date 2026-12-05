# Programmable routing

Vapor has two routing decisions: where a dispatched prompt goes in Rex, and which eligible subscription receives a PTY lease. Both have deterministic defaults and optional policy hooks. Standalone `vapor claude`, `vapor codex`, and `vapor agy` use subscription routing without requiring Rex.

## Dispatch rules

Create `~/.config/vapor/routing.toml` (or `routing.json`). The daemon reads it for each dispatch, so saving a policy changes the next dispatch without a restart.

```toml
max_panes_per_window = 4
default_provider = "claude"

[buckets]
release = ["release", "deploy"]

[[rules]]
project = "my-app"
prompt_contains = ["migration"]
set_window = "database"
set_provider = "codex"
max_panes_per_window = 1
```

`max_panes_per_window` is how many panes a Rex window (a tab) holds before the next one is opened; the default is 4. Panes are placed so they stay as equal as they can: the second to the right of the first, the third below the first, the fourth below the second, giving a 2×2 grid. Windows of one bucket are named `main`, `main-2`, `main-3` and so on. The first of them with room is used, so a window that lost a pane is filled again before a later one. When all of them are full, the pane of a dispatched task that has exited (and whose program Rex confirms has ended) gives up its place to the new task instead of another window being opened.

Custom buckets run before the built-in `ci`, `ui`, `auth`, and `main` buckets. They match whole alphanumeric words (or substrings for multiword/punctuation keywords), in alphabetical bucket-name order. Rules run in file order; the first matching rule applies. All specified matchers must match:

| Matcher | Meaning |
| --- | --- |
| `project` | Case-insensitive exact resolved project name |
| `cwd_prefix` | Working directory prefix, on a `/` path-component boundary |
| `prompt_contains` | Any listed case-insensitive substring; omitted/empty matches all prompts |
| `provider` | Effective provider: explicit request, configured default, or `claude` |

A rule can set `set_project`, `set_cwd`, `set_session`, `set_window`, `set_pane`, `set_provider`, and `max_panes_per_window`. A rule's provider override can replace an explicit request provider. Changing `set_project` changes the label; set `set_cwd` as well to change the working directory. Working directories must exist on the daemon's execution machine; unavailable directory overrides are ignored. Labels are sanitized, and pane labels are capped at 28 characters. Placement always uses the live Rex topology and effective pane cap, under the dispatch lock.

The TOML subset supports string/integer keys, single- or double-quoted strings, string arrays, comments, `[buckets]`, and `[[rules]]`. Double-quoted strings support `\"`, `\\`, `\n`, `\r`, and `\t`. Unsupported or duplicate keys are errors. JSON uses the same fields. Policies are limited to 64 KiB. TOML takes precedence when both files exist; a missing or invalid policy falls back to deterministic defaults and an invalid policy emits a warning.

`set_account` and `set_host` are not dispatch-policy fields. Use the account hook below for subscription preferences. Device eligibility stays governed by account host pins and the existing fleet setup. Dispatch runs on the daemon's Rex host; these rules do not transfer credentials or launch work on another machine.

## Capability hooks

Place an executable and its manifest in `~/.config/vapor/plugins/<name>/`. For example:

```toml
name = "my-router"
mode = "hook"
capabilities = ["route_dispatch"]
command = ["/absolute/path/to/my-router"]
timeout_secs = 2
max_concurrency = 1
```

Plugins load at daemon startup and again whenever the plugins folder changes; [extensions](extensions.md) describes the folder, the environment a plugin runs in and the other capabilities. Each invocation receives one JSON object on stdin and returns one JSON object on stdout. A final JSON line after diagnostic lines is also accepted. Hooks are owner-controlled executables: a dispatch hook receives the prompt, account metadata and local paths. Do not print credentials or secrets. Output streams are limited to 1 MiB each.

For `route_dispatch`, the request contains `action: "route_dispatch"`, `prompt`, `explicit_project`, `explicit_cwd`, `provider`, `known_projects`, `rex_sessions`, `accounts`, and `default_plan`. `default_plan` is the result after declarative rules. Return any subset of:

```json
{"window_label":"release","pane_label":"ship","provider":"codex"}
```

Other fields are `project`, `cwd`, `session_label`, and `max_panes_per_window`; `session`, `window`, and `pane` are aliases for their label fields. Arbitrary session/window/block IDs and placement objects are not accepted. The daemon sanitizes overrides and recalculates placement from its live snapshot. The deadline is the smaller of the manifest timeout and **1500 ms**, including time waiting for the plugin's concurrency slot.

For `select_account`, declare `capabilities = ["select_account"]`. The request is `{ "action": "select_account", "request": <AcquireLeaseRequest>, "accounts": [...] }`; return:

```json
{"account_id":"claude:work"}
```

The suggestion prefers an eligible account within the existing provider/tier selection passes. It cannot bypass readiness, host pins, exclusions, image support, frontier limits, or request/policy fallback flags. The ledger rechecks eligibility under its write lock after the hook returns. The deadline, including slot wait, is at most **1000 ms**. An unknown/ineligible account, invalid JSON, nonzero exit, or timeout falls back to the normal ranking. Dispatch-hook failure similarly keeps the declarative/default plan.

On macOS and Linux, a timed-out or cancelled hook stops the invocation's process group, including descendants that keep its pipes open. Cleanup fits within the same deadline. Each output stream is limited to 1 MiB. Successful hooks may start independent services that detach and close their inherited streams; use `mode = "mcp"` for a service managed by Vapor.

## Inspect active policy

`GET /v1/routing` reports the selected file, parsed rule and bucket counts, and active capability providers:

```json
{"config_path":null,"rule_count":0,"bucket_count":0,"route_dispatch_plugin":null,"select_account_plugin":null}
```

The endpoint contains no prompt or credentials. It reports zero rules/buckets when policy parsing fails; the daemon warning explains the failure. For a configured instance:

```sh
curl -fsS http://127.0.0.1:7845/v1/routing
```
