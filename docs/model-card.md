# Operating `runvil` (Model Entry Card)

Save this prompt as `hello.md`.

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

Check and run it offline.

```sh
runvil hello.md --input Ada --check --error-format json
runvil hello.md --input Ada --offline
```

This prints `Hello, Ada!`. Each section gets fresh Lua locals. `var` carries the name into `Greet`, where `prose` reads the Markdown above the Lua block.

For JSON objects, use `--input` or `--input-file data.json`.

## Find the right reference

- Start with `runvil doc engine/language`. Combine topics with `runvil doc engine/models engine/messages`.
- Use `engine/tasks` for `tasks.fanout`, `urls` for `urls.parse`, and `std/read` for a single tool.
- See `runvil doc cli` for credentials, roles, MCP setup, and debugging. Use `runvil <command> --help` for flags.

## Debug a recorded run

Record with a breakpoint or `--journal runs.db`. Substitute the reported ID and pause record. Here `--at 7` shows records 0 through 6. Replay reuses the input.

```sh
runvil hello.md --input Ada --offline --stop-after Prepare
runvil inspect 1 --at 7 --events --effects --json
# Edit the greeting in hello.md, then reuse Prepare.
runvil replay 1 --offline --until-before Greet
```

---

