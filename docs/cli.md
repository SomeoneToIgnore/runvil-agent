# `runvil` Command-Line Reference

Standalone CLI Host for running, statically checking, recording, replaying, debugging, and configuring Runvil `.md` prompts.

## Subcommands

```text
runvil [run] <PROMPT_FILE> [OPTIONS]
runvil replay <RUN_ID> [PROMPT_FILE] [OPTIONS]
runvil step <RUN_ID> [PROMPT_FILE] [--effect] [OPTIONS]
runvil continue <RUN_ID> [PROMPT_FILE] [OPTIONS]
runvil runs [--journal <PATH>] [--json]
runvil inspect <RUN_ID> [INSPECT_OPTIONS]
runvil login [PROVIDER] [--no-open]
runvil auth [ui | status | set | remove | test | login | add-endpoint] [AUTH_OPTIONS]
runvil models [role [<ROLE> [<MODEL> | --clear]]] [--provider <ID>] [--json]
runvil serve [--port <PORT>] [--idle-timeout <SECONDS>] [--search-rps <RPS>] [--no-keyring]
runvil mcp [--url <URL>] [--port <PORT>] [--no-autostart] [--idle-timeout <SECONDS>] [--search-rps <RPS>] [--no-keyring]
runvil service <install | uninstall | status | start | stop> [--port <PORT>] [--search-rps <RPS>] [--no-keyring] [--json]
runvil --help-model
runvil doc [TOPIC...] [PLUGIN_OPTIONS]
```

- `run` is optional; bare `runvil <PROMPT_FILE> [OPTIONS]` is identical to `runvil run <PROMPT_FILE> [OPTIONS]`.
- `--help-model` prints the compact model entry card combined with the Host's live help scope index.
- `runvil doc` lists the topics available with the installed Packs. Use `all` for the manual, `cli` for this reference, or `engine` for the language and all Lua globals.
- Request related topics together. For example, `runvil doc engine/language engine/tasks` covers prompt syntax and `tasks.fanout`. Use a Pack ID (`std`), a qualified name (`runvil/std`), or a single tool (`std/read`) for Pack documentation.

## Inspect a recording or run it again

`runs` and `inspect` open SQLite read-only. They need neither the original prompt directory nor Plugins, model services or the credential store. Use these commands to examine a run without executing it. Repeat `--journal` on each command if you chose a custom path.

```sh
runvil runs --journal runs.db
runvil inspect 1 --journal runs.db --manifest --json
runvil inspect 1 --journal runs.db --source report.md
runvil inspect 1 --journal runs.db --rounds --tail 3
runvil inspect 1 --journal runs.db --details --from-seq 10 --limit 5
```

`replay`, `continue` and `step` each **fork a child run** in a writable journal. The parent stays intact. The child runs the saved prompt from the start, checks the selected records and uses recorded answers up to the cutoff. Then it executes any remaining work live. `continue` uses the same rules as `replay`. `step` adds a breakpoint. Only the Core API `Journal::resume` appends to an unfinished row.

- **Unchanged prompt:** Omit the file to use the saved entry, linked prompts and input. This works after the originals move. Older recordings remain inspectable, but replay needs a complete saved setup and history for the selected records.
- **Edited prompt:** Pass `--prompt report.md` or the positional file, even if you edited the original in place. Runvil resolves all links from that replacement and saves the new graph on the child. A Lua edit can change a later value if earlier requests and events still match. A mismatch stops replay before live work.
- **New model or route:** Use `--until-record 0`. This keeps the parent link, seed and logical start, but runs everything live, including writes. A nonempty prefix pins the catalog, role bindings and route. Conflicting overrides fail. An unanswered model request at a safe cutoff can run live.

Execution needs the same trusted Plugins for Pack setup and preludes. Supply required Plugin paths again. Archived paths do not authorize loading code. The recorded part skips model discovery, inference, Pack renders, tool calls and their external file operations. Lua runs again and rebuilds its private stores. For the default memory filesystem, replay also restores the tool writes that succeeded.

Replaying answers cannot restore a Plugin's private counter or connection. After replay skips a call or render from an external Plugin, Agent refuses new calls and renders from all Packs of that Plugin. The linked Plugins shipped with Agent support continuation. A fork at record zero starts with fresh Plugin state and repeats all side effects.

For new work, Runvil resolves current credentials as needed and checks the recorded endpoint identity. `--offline` allows recorded model answers but prevents new inference. It still permits live tools and file writes. For new disk operations, pass `--workdir` again. They see that directory as it exists now. A workdir recording can replay without the mount, but a new file operation needs a supplied directory.

## Debug a prompt in stages

Suppose `report.md` has three sections. Prepare reads the input, Format saves a draft in `store`, and Publish uses `std/write`. Use a scratch directory and substitute your run IDs. Here `inspect 2` shows `run.paused_at_seq` is 16.

```sh
runvil report.md --input hi --check --error-format json
runvil report.md --input hi --offline --workdir . --stop-after Prepare
runvil step 1 --offline --workdir .
runvil inspect 2 --json
runvil inspect 2 --at 16 --store --events --effects
runvil continue 2 --offline --workdir .
```

The default cutoff is the parent's clean pause or, otherwise, its end. Two calls to `step 1` start at the same point. Follow each new ID to advance. A step targets the next live section finish. `step 2 --effect` targets the next live answer, skipping renders and drops.

`--at 16` inspects records 0 through 15. Using the pause count excludes later cancellation cleanup. Inspection and export accept positions inside calls. Breakpoints wait for a safe position across **all** tasks, even with `--task`. An explicit cutoff inside a tool call, file operation, group of dropped answers or pause cleanup is refused with nearby safe positions. Before choosing an earlier cutoff, check for later writes or other actions that would run again.

If the draft needs changes, edit Format before continuing. In place of `continue 2`, reuse Prepare and run from Format onward. Substitute `step` for `replay` to pause after the edited section.

```sh
runvil replay 2 --prompt report.md --until-before Format --offline --workdir .
```

For a recorded failure, find `facts.run_id` and `facts.journal` in JSON diagnostics, then inspect the final state, for example `runvil inspect 3 --events --effects --store`. `run.result` records the prompt outcome. A subsequent write to `--output` can fail separately.

## Prompt, Input, Output, and Execution Flags (`run`, `replay`, `step`, `continue`)

| Flag | Meaning |
|---|---|
| `<PROMPT_FILE>`, `--prompt <PATH>` | Entry Runvil `.md` file. On a fork, supply it to replace the archived prompt graph. |
| `--input <TEXT>` | Inline string or JSON object. Valid JSON objects pass directly; plain text maps to the prompt's sole string parameter or `text`. Conflicts with `--input-file`. |
| `--input-file <PATH>` | UTF-8 JSON object file, or `-` to read JSON from stdin. |
| `-o, --output <PATH>` | Write final prompt output atomically to `PATH` instead of stdout. |
| `--include-dir <DIR>`, `--prompts-dir <DIR>` | Repeatable directory searched for `prompts:` includes (after prompt dir, before `RUNVIL_INCLUDE_DIRS`). |
| `--workdir <DIR>` | Mount `DIR` as `/` for live tool calls. A fresh run defaults to an isolated memory VFS. Lua `store` is separate. |
| `--check` | (`run` only) Validate the prompt, includes, plugins, and supplied input offline without opening a journal or executing the prompt. The entry file and every prompt reachable through `prompts:` must declare `runvil: 0`. |
| `--offline` | Disable live model calls. A fresh run uses an empty catalog. Replay keeps the recorded catalog for a nonempty prefix. |
| `--model <NAME>` | Default model binding (`<provider>/<model>` or Gateway model id; overrides `RUNVIL_MODEL` and stored `default` role). |
| `--role <ROLE=MODEL>` | Repeatable per-role override (`default`, `strong`, `small`, `fast`, `creative`), e.g. `--role strong=anthropic/claude-opus-4-6 --role fast=gemini/gemini-2.5-flash`. |
| `--no-keyring` | Skip OS keyring and encrypted vault lookups for this run (use only CLI flags and environment variables). |
| `--timeout <SECONDS>` | Request cancellation after this many seconds of execution. Cleanup can take longer. Exit code `4`. |
| `--error-format <text\|json>` | Diagnostic format on stderr (`text` default or `json`). |

## Model Routing, Role Bindings, and `runvil models`

Routing for fresh runs and zero-record forks:

1. `--offline` - uses `OfflineBroker`.
2. Explicit Gateway - `--gateway-url <URL>` or `RUNVIL_GATEWAY_URL` selects the Gateway. Use `--gateway-key <KEY>` or `RUNVIL_GATEWAY_API_KEY` for the key.
3. Direct providers - select `<provider>/<model>` with `--model`, `RUNVIL_MODEL` or `--role`. A stored Gateway takes priority over stored direct roles. Direct roles can target several providers in one run. Rate-limit pacing is shared per `(service_host, api_key)`.
4. Local Gateway discovery - reads `<home>/.runvil/run/gateway.json`.

The first segment selects a configured endpoint. The rest names the upstream model, including any nested path such as `google/model` in `openrouter/google/model`. To use Unsloth on another port, set `UNSLOTH_BASE_URL` to the API root, for example `http://127.0.0.1:9999/v1`. Direct requests to loopback servers can omit the API key. Model discovery checks keyless local model servers only when you configure their URL.

Built-in direct provider prefixes (from `providers.toml` in `runvil-keys`):

| Prefix | Env Var |
|---|---|
| `anthropic/<model>` | `ANTHROPIC_API_KEY` |
| `openai/<model>` | `OPENAI_API_KEY` |
| `gemini/<model>` (alias `google/<model>`) | `GEMINI_API_KEY` |
| `openrouter/<model>` | `OPENROUTER_API_KEY` |
| `xai/<model>` | `XAI_API_KEY` |
| `deepseek/<model>` | `DEEPSEEK_API_KEY` |
| `groq/<model>` | `GROQ_API_KEY` |
| `mistral/<model>` | `MISTRAL_API_KEY` |
| `cohere/<model>` | `COHERE_API_KEY` |
| `qwen/<model>` | `DASHSCOPE_API_KEY` |
| `moonshot/<model>` | `MOONSHOT_API_KEY` |
| `minimax/<model>` | `MINIMAX_API_KEY` |
| `nvidia/<model>` | `NVIDIA_API_KEY` |
| `stepfun/<model>` | `STEPFUN_API_KEY` |
| `unsloth/<model>` (aliases `unsloth-studio/`, `unsloth-desktop/`) | `UNSLOTH_STUDIO_AUTH_TOKEN` (`http://127.0.0.1:8888/v1` default) |
| `runpod/<endpoint_id>/<model>` (or `runpod/<model>` with saved Base URL) | `RUNPOD_API_KEY` |
| `<custom-id>/<model>` | `RUNVIL_CUSTOM_<ID>_API_KEY` |

Model discovery and role commands:

| Command | Meaning |
|---|---|
| `models [--provider <ID>] [--json]` | Query configured providers' `/models` endpoints live and list every available `<provider>/<model>` slug. |
| `models role [--json]` | Show stored role bindings (`default`, `strong`, `small`, `fast`, `creative`). |
| `models role <ROLE> <MODEL>` | Bind `<ROLE>` to `<PROVIDER>/<MODEL>` in the compressed OS keyring config. |
| `models role <ROLE> --clear` | Clear `<ROLE>` so it inherits `default`. |

## Credentials & OS Keyring (`login`, `auth`)

Credentials and role/endpoint settings store directly in the native OS keyring (Windows Credential Manager, macOS Keychain, or Linux Secret Service) with automatic `AES-256-GCM` fallback vault (`~/.runvil/credentials.vault.toml`) on headless SSH/Linux. Role bindings and custom endpoints are stored as a `[major, minor]` preset-dictionary raw-DEFLATE binary secret (`runvil:config`) with zero plaintext files in `$HOME`.

| Command | Meaning |
|---|---|
| `login [<PROVIDER>] [--no-open]` | Launch the local `127.0.0.1` Runvil Credentials & Roles Console (or 1-click PKCE when `<PROVIDER>` is `openrouter`). |
| `auth [ui] [--focus <PROVIDER>] [--no-open]` | Launch the local `127.0.0.1` browser console. |
| `auth status [--json]` | Show active keystore backend, source (`env`, `keyring`, `vault`, `unset`), and masked hints. |
| `auth set <PROVIDER> [--url <URL>] [--stdin] [--verify]` | Store a key from a masked prompt or stdin. Verification uses the supplied URL first, otherwise the provider's effective URL. A rejected probe leaves the saved key and URL unchanged. |
| `auth add-endpoint <ID> --url <URL> [--name <TITLE>] [--dialect <openai\|anthropic\|gemini>] [--stdin]` | Register or update a custom endpoint usable via `--model <ID>/<MODEL>`. |
| `auth remove <PROVIDER>` | Delete a stored key (and custom endpoint when user-defined). |
| `auth test [<PROVIDER>] [--json]` | Probe one or all configured credentials against their upstream `/models` or search endpoints. |
| `auth login openrouter [--no-open]` | Mint and save an `OPENROUTER_API_KEY` via browser OAuth PKCE. Ctrl+C while waiting for the callback exits with code `4`. |

## Plugins, Web Search, Journal, and Inspection

| Flag / Subcommand | Meaning |
|---|---|
| `--brave-key <KEY>` | Brave Search API key for direct `web/search` (overrides `BRAVE_API_KEY`). |
| `--search-rps <RPS>` | Positive finite requests-per-second cap for `web/search` (overrides `RUNVIL_SEARCH_RPS`). |
| `--plugins-dir <DIR>` | Repeatable directory searched for C-ABI shared-library plugins. |
| `--plugin <PATH>` | Explicit plugin allowlist file (disables default plugin search dirs and built-ins). |
| `--no-user-plugins`, `--no-system-plugins`, `--no-default-plugins` | Disable user, system, or all default plugins. |
| `--journal <PATH>` | Enable recording at this SQLite path. A plain run skips recording unless this flag or `RUNVIL_JOURNAL` is set. Breakpoints, store dumps and replay use a journal automatically, falling back to `.runvil/journal.db`. |
| `--stop-before <SECTION>`, `--stop-after <SECTION>`, `--step-section`, `--step-effect` | Choose one live breakpoint. `--task <TASK_ID>` restricts which task can trigger it. |
| `--until-before <SECTION>`, `--until-after <SECTION>`, `--until-record <SEQ>` | Choose one parent cutoff on `replay`, `step` or `continue`. Select a section by `--until-task <ID>` and `--occurrence <N>` (one-based, default 1), or replay the first `SEQ` records. |
| `--dump-store <DIR>` | Export unredacted file bytes under `store/<chain>/` and `vfs/` in a trusted directory. Also available on `inspect`. |
| `--trace [PATH]` | Stream redacted JSONL trace to `PATH` (or stderr if omitted or `-`). |
| `runs [--journal <PATH>] [--json]` | List recorded runs in the journal. |
| `inspect <RUN_ID> [--journal <PATH>] [--json]` | Show status, timeline, usage and file indexes. Add the views below for more detail. |

### Inspection options

- `--manifest` shows startup readiness, configuration, model catalog, roles, Plugins, Packs and source sizes. `--sources` previews all saved prompts. `--source <NAME>` selects one exact name from `source_index`.
- `--rounds` shows the model binding, options and tool definitions for each recorded chat request. These are the logical broker inputs. `--details` pairs record payloads with saved request and answer details, including any available raw exchanges.
- For `--rounds` or `--details`, use `--from-seq <SEQ>` (inclusive) and `--limit <N>`, or `--tail <N>` instead. Each view defaults to 50 entries and caps at 200. `--max-bytes <N>` limits previews per source, manifest field, round field or detail payload (default 32768).
- `--usage`, `--top <N>` and `--diff <BASE_RUN_ID>` show section totals, expensive calls and changes from a run in this journal. `--events` and `--effects` show events and compact request/answer records. `--task <ID>` filters the timeline and records. `--at <SEQ>` excludes that record and everything later.
- `--store` and `--vfs` show UTF-8 files. By default files come from the final or clean pause snapshot when available. `--at` rebuilds them from confirmed changes. Tool outputs show known file contents, not a directory backup. An append to an unknown existing file can leave it in `manifest.vfs_unavailable`. Use `--dump-store` for exact bytes, including binary data.

Protect the database, SQLite side files and exports. The recorded configuration excludes credentials, authorization headers, resource values and the raw environment. Prompt sources, arguments, messages, tool data, files, results and debug bodies can still contain secrets. Display redaction covers recognized secrets only.

### Close and copy a journal

On the desktop, let the CLI finish. Ctrl+C or a timeout requests cancellation and gives the run two seconds to finish before Agent attempts to mark an unfinished row failed. Killing the process can interrupt either finalization or checkpointing. Keep the original database, `-wal` and `-shm` together for normal SQLite recovery. Inspect the last committed state before starting a fresh recording in that journal: a fresh run marks a stale unfinished latest row failed.

Runvil commits the result and files before attempting to truncate the write-ahead log (WAL). A long read transaction can exhaust the five-second wait and let the WAL grow as writes continue. A `journal checkpoint pending` warning or `facts.checkpoint_pending` in a failure diagnostic means the main file alone may be incomplete. End old reads and retry with `Journal::checkpoint` in a writable Host or SQLite's `PRAGMA main.wal_checkpoint(TRUNCATE)` on the original. A successful SQLite truncation returns `(0, 0, 0)`.

Copy just the main file after a successful checkpoint while writers stay idle through the copy. A daemon can start another job even after one finishes. For a live journal use SQLite's backup API. Verify the copy with `runs` and `inspect` before sharing it.

## MCP Server, `stdio` Bridge, and OS Service (`serve`, `mcp`, `service`)

Runvil exposes a single-process localhost Streamable HTTP MCP daemon (`http://127.0.0.1:8190/mcp`). Concurrent jobs share model pacing by service and credential. Multi-hour prompts run as detached background jobs inside `runvil serve` that survive client disconnects.

In both CLI and MCP runs, the Web Plugin sends direct searches to Brave. Its client shares one rate limit per Brave key across prompts, including retries. Brave defaults to one request per second. The configured rate overrides `RUNVIL_SEARCH_RPS`. A key keeps its remaining wait even if the API root or rate changes. Other keys and the Gateway proceed independently.

Agent uses an explicit Brave key first, then `BRAVE_API_KEY`, then the saved key. Environment-only jobs skip saved credentials. A fresh job keeps its search settings through completion. Rotate or remove a key to affect the next job. Every Plugin receiving the run's search resource can read that key, so load only trusted Plugins.

Recorded searches replay from the journal. A live suffix uses current credentials for the recorded deployment and inherits its recorded rate unless explicitly overridden. Changing the deployment requires a fresh run or a fork at record zero.

| Command | Meaning |
|---|---|
| `serve [--port <PORT>] [--idle-timeout <SECONDS>] [--search-rps <RPS>] [--no-keyring]` | Run the foreground `127.0.0.1` Streamable HTTP MCP daemon (`/mcp`, `/health`) and publish `<home>/.runvil/run/daemon.json`. |
| `mcp [--url <URL>] [--port <PORT>] [--no-autostart] [--idle-timeout <SECONDS>] [--search-rps <RPS>] [--no-keyring]` | Lightweight `stdio` MCP bridge that discovers or auto-starts a single detached `runvil serve` daemon and multiplexes JSON-RPC calls onto it. |
| `service install [--port <PORT>] [--search-rps <RPS>] [--no-keyring] [--json]` | Register `runvil serve` as an OS user logon service (Windows Task Scheduler `RunvilAgentServe`, macOS LaunchAgent, or Linux `systemd --user`), start it, and print a `.cursor/mcp.json` snippet. |
| `service status \| start \| stop \| uninstall [--json]` | Inspect service registration + live health, start/stop the background daemon, or remove the OS logon service. |

For Cursor's `.cursor/mcp.json` and other clients that accept `mcpServers` JSON, choose one configuration.

- **Always-on OS service (HTTP URL, 1 process total):**
  ```json
  { "mcpServers": { "runvil": { "url": "http://127.0.0.1:8190/mcp" } } }
  ```
- **On-demand auto-start (`stdio` bridge):**
  ```json
  { "mcpServers": { "runvil": { "command": "runvil", "args": ["mcp"] } } }
  ```

### Author and debug with MCP

1. Call `runvil_doc` without arguments for the index. Read `runvil://docs/model-card` for a first prompt. Check edits with `runvil_check`. Use `runvil_models` to inspect model choices.
2. Set `journal` on `runvil_run` for a durable recording. An explicit path overrides `RUNVIL_JOURNAL`. When a journal is required and neither is set, the daemon uses the workdir, then the explicit prompt's parent, then its run directory. `:memory:` lasts only for that execution. Use separate journals for concurrent writers.
3. Set `wait_seconds` to 0 to return immediately (default 25, maximum 120). Poll `runvil_inspect` with `job_id` and `wait_seconds`. Disconnecting a client leaves the job running in the daemon. Use `runvil_cancel` to request cancellation and poll for the final result before stopping the daemon. Check `warnings` for a pending checkpoint.
4. For a recording, reuse the returned `journal` and `run_id` with `runvil_inspect`. Set `at` to the paused result's `pause_seq`. Choose `view` from `summary`, `usage`, `events`, `effects`, `manifest`, `sources`, `rounds` or `details`. Use `source` with `sources`, `tail` for recent records, or `read_store` or `read_vfs` for a file.
5. To use edits, pass `prompt` to `runvil_replay` with `until_before` set to `Format`. `until_after` and `until_seq` are alternative cutoffs. `until_seq: 0` runs everything live. `runvil_step` and `runvil_continue` fork at the pause or end. Omit `prompt` to use archived sources, repeat `workdir` for disk access, and follow the new run ID.

Resources include `runvil://docs/index`, `runvil://docs/{topic}` and `runvil://models/roles`. The server also supports MCP `tasks/get`, `tasks/result`, `tasks/cancel` and `tasks/list`.

## Environment Variables & Exit Codes

- `RUNVIL_MODEL`, `RUNVIL_GATEWAY_URL`, `RUNVIL_GATEWAY_API_KEY`, `BRAVE_API_KEY`, `RUNVIL_SEARCH_RPS`, `BRAVE_SEARCH_BASE_URL`, `<PROVIDER>_BASE_URL`, `RUNVIL_CREDENTIALS_DIR`, `RUNVIL_JOURNAL`, `RUNVIL_INCLUDE_DIRS`, `RUNVIL_SERVE_PORT`, `RUNVIL_RUN_DIR`.
- Exit codes: `0` success/paused, `1` runtime error, `2` CLI usage/parse/`--check` failure, `3` Gateway or provider auth/config/transport failure, `4` timeout or signal cancel, `5` plugin load failure.
