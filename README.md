# runvil-agent

Standalone CLI Host for running, checking, recording, replaying, and debugging [Runvil](LANGUAGE.md) `.md` prompts on top of `runvil-core`.

## Highlights

- Runs Markdown + Lua 5.5 Runvil prompts directly from the command line, with static offline validation (`--check`).
- Routes model inference to `--offline`, direct cloud providers (`--model <provider>/<model>` with standard API key env vars), an explicit Runvil Gateway (`--gateway-url`), or a local Gateway (`~/.runvil/run/gateway.json`).
- Ships five built-in Packs (`runvil/std`, `runvil/web`, `runvil/urls`, `runvil/lexical`, `runvil/bash`) and discovers external C-ABI plugins.
- Supports direct Brave Search (`BRAVE_API_KEY` / `--brave-key`) or Gateway-backed `web/search` with configurable rate limiting (`--search-rps`).
- Records every model round, tool call, timer, `store`, and VFS side effect in a local SQLite journal (`.runvil/journal.db`), enabling section/effect breakpoints, time-travel inspection (`runs`, `inspect`), store dumps (`--dump-store`), and zero-re-execution prefix replay (`replay`, `step`, `continue`).
- Streams secret-redacted JSONL traces (`--trace`) and structured JSON diagnostics (`--error-format json`).

## Installation

### macOS and Linux

```sh
curl -fsSL https://raw.githubusercontent.com/cppalliance/runvil-agent/master/install.sh | sh
```

Supported targets are Linux (`x86_64`, `aarch64`) and macOS (`arm64`, `x86_64`).
Set `RUNVIL_AGENT_VERSION` to pin a release tag (defaults to `latest`) and `RUNVIL_INSTALL_DIR` to change the destination directory (defaults to `$HOME/.local/bin`).

### Windows (PowerShell)

```powershell
irm https://raw.githubusercontent.com/cppalliance/runvil-agent/master/install.ps1 | iex
```

Supports Windows `x86_64` and accepts `-Version`, `-InstallDir` (defaults to `$env:LOCALAPPDATA\Runvil\bin`), and `-NoModifyPath`.

### GitHub Actions

```yaml
- uses: cppalliance/runvil-agent@master
  with:
    version: latest
```

### Build from Source

Requires a Rust toolchain supporting Rust 2024 edition.

```sh
cargo build --locked --release
```

The compiled binary is written to `target/release/runvil-agent`.

## Quick Start

Validate a prompt offline (checks front matter, headings, Lua syntax, includes, plugins, and optional input schema):

```sh
runvil-agent prompts/briefer.md --check
```

Run a model-free prompt offline:

```sh
runvil-agent my-prompt.md --offline --input "hello"
```

Run against a direct cloud provider (for example Anthropic, OpenAI, Gemini, OpenRouter, xAI, DeepSeek, Groq, Mistral, Cohere, Qwen, Moonshot, MiniMax, NVIDIA, or StepFun):

```sh
export ANTHROPIC_API_KEY=...
runvil-agent prompts/briefer.md \
  --model anthropic/claude-sonnet-4-5 \
  --input "Alphabet Inc." \
  -o report.md
```

Add direct Brave Search when running without a Gateway:

```sh
export BRAVE_API_KEY=...
runvil-agent prompts/briefer.md \
  --model anthropic/claude-sonnet-4-5 \
  --search-rps 1 \
  --input "Alphabet Inc."
```

Run through an explicit Runvil Gateway (or omit `--gateway-url` to auto-discover `~/.runvil/run/gateway.json`):

```sh
runvil-agent prompts/briefer.md \
  --gateway-url http://127.0.0.1:8080 \
  --input "Alphabet Inc."
```

## Debug, Inspect, and Replay Workflow

Record a run and pause after a section while exporting intermediate `store` and VFS files:

```sh
runvil-agent prompts/briefer.md \
  --journal .runvil/journal.db \
  --stop-after Step2 \
  --dump-store ./snap
```

List recorded runs and inspect timeline, events, effects, or materialized files:

```sh
runvil-agent runs --journal .runvil/journal.db
runvil-agent inspect 1 --journal .runvil/journal.db --effects --events --json
runvil-agent inspect 1 --journal .runvil/journal.db --store
```

Edit a later section of the prompt, then replay earlier records from SQLite without re-calling the LLM or tools:

```sh
runvil-agent replay 1 --journal .runvil/journal.db --until-after Step2 --dump-store ./snap
runvil-agent step 1 --journal .runvil/journal.db
runvil-agent continue 2 --journal .runvil/journal.db
```

## Exit Codes

| Code | Meaning |
|---|---|
| `0` | Completed run, `--check` passed, breakpoint paused, or `runs`/`inspect` succeeded. |
| `1` | Runtime error (Lua error, tool failure, unmet runtime requirements, journal I/O error, replay divergence). |
| `2` | Usage, parse, schema, or `--check` failure. |
| `3` | Gateway or direct provider configuration, auth, or transport failure. |
| `4` | Canceled by `--timeout`, `SIGINT`, or `SIGTERM`. |
| `5` | Plugin discovery or load failure. |

## Documentation

- [`CLI.md`](CLI.md): Complete reference for all subcommands, flags, model routing, breakpoints, replay cutoffs, environment variables, and JSON diagnostics.
- [`LANGUAGE.md`](LANGUAGE.md): Runvil `.md` prompt language specification, Lua 5.5 sandbox APIs, built-in Packs, and error codes.
- [`prompts/briefer.md`](prompts/briefer.md): Example multi-stage Runvil prompt shipped and statically checked in tests.
- [`AGENTS.md`](AGENTS.md): Repository guidance and verification commands.
