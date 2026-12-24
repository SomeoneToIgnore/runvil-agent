# Operating `runvil` (Model Entry Card)

Save as `hello.md`.

````markdown
---
name: hello
description: Greet the caller
runvil: 0
---

## Prepare

```lua
var.name = args.text or "world"
```

## Greet

Hello, {{ var.name }}!

```lua
return prose
```
````

Check and run offline. `--check` requires `runvil: 0` in the entry prompt and every prompt linked through `prompts:`.

```sh
runvil hello.md --input Ada --check --error-format json
runvil hello.md --input Ada --offline
```

This prints `Hello, Ada!`. Lua locals reset each section. `var` keeps the name for `Greet`, where `prose` reads the preceding Markdown.

For JSON objects, use `--input` or `--input-file data.json`.

## Find the right reference

- Start with `runvil doc engine/language`. Combine topics with `runvil doc engine/models engine/messages`.
- Use `engine/tasks` for `tasks.fanout`, `urls` for `urls.parse`, and `std/read` for a single tool.
- `runvil doc cli` covers setup and debugging. Use `runvil <command> --help` for flags.
- Use `endpoint/model` to select a direct model. For a local Unsloth server on another port, set `UNSLOTH_BASE_URL` to its API root, such as `http://localhost:9999/v1`.
- Direct `web/search` uses the Web Plugin's shared limiter per Brave key. Trusted Plugins receiving the run's resources can read the key. Start a new run to use a rotated key.
- `runvil auth set <PROVIDER> --verify` checks the key before saving. Supply `--url <URL>` to test a specific endpoint. Canceling an OpenRouter login with Ctrl+C exits with code `4`.

## Debug a recorded run

Use the returned run ID in place of `1`. Inspect the saved program before choosing whether to use edits.

```sh
runvil hello.md --input Ada --offline --journal runs.db --stop-after Prepare
runvil inspect 1 --journal runs.db --manifest --json
runvil inspect 1 --journal runs.db --source hello.md
runvil continue 1 --journal runs.db --offline
# After editing Greet, fork the same pause with the edited file.
runvil replay 1 --journal runs.db --prompt hello.md --offline
```

`inspect` reads the database alone. For model calls, try `--rounds --tail 3` or `--details --tail 5`. `--at N` shows the first N records. Use `run.paused_at_seq` to exclude cancellation cleanup. Protect journals and exports as sensitive data.

`continue`, `step` and `replay` create children. Follow each new ID. They use the archived sources and input by default and need the same installed Plugins. An explicit prompt replaces the entire graph from the start. Recorded requests and events must match up to the cutoff. New work runs live. `--until-record 0` repeats everything, including writes, and permits new models. `--offline` blocks new inference, not tools. Repeat `--workdir` for live disk access.

---

