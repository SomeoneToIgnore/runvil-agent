# Workspaces

For one file, pass its path as `prompt` to `runvil_run`. For Markdown in memory, pass `source`. To reuse a directory of prompts, open a workspace.

**Create the files.** Use your editor or file tools to make a directory named `greetings`. Save these two files there. No configuration file is required. `runvil_open` reads existing files and never creates or overwrites them.

`main.md`

````markdown
---
runvil: 0
name: main
description: Ask the greeting prompt for its result
prompts: [hello.md]
---

## Run

```lua
return execute("hello.md", {})
```
````

`hello.md`

````markdown
---
runvil: 0
name: hello
description: Return a greeting
---

## Run

```lua
return "hello"
```
````

**From the command line**, run `runvil --workspace ./greetings main.md --offline` from the parent directory. Expect `hello`. The workspace lasts for this invocation.

**From an MCP client**, keep one session for the following calls. Replace the example directory with the absolute path to the directory you created. Read `structuredContent` when present, otherwise read the JSON in the text result. An example open result is `{"workspace":"ws_1","prompts":["hello.md","main.md"]}`. In every later call, replace `ws_1` with the exact `workspace` value you received.

| Step | MCP tool and arguments | What to do with the result |
|---|---|---|
| Open | `runvil_open` `{"directory":"/prompts/greetings"}` | Save `workspace`. Expect `prompts` to include `hello.md` and `main.md`. |
| Query | `runvil_get_workspace` `{"workspace":"ws_1"}` | Look at `prompts`, `models`, `plugins`, `packs`, `mcp.servers` and `files`. Here `config` is null. |
| Check | `runvil_check` `{"workspace":"ws_1","prompt":"main.md"}` | Expect `ok: true` and `included_prompts: 1`. Fix any errors before executing. |
| Run | `runvil_run` `{"workspace":"ws_1","prompt":"main.md","offline":true}` | Expect `output` to be `hello`. This example needs no model. |
| Wait if running | `runvil_inspect` `{"job_id":"job-from-run","wait_seconds":25}` | Use the actual `job_id`. Poll until the job finishes. Do not submit another run. |
| Close | `runvil_close` `{"workspace":"ws_1"}` | Discard the handle. Use `runvil_cancel` with a job ID if you also mean to stop a job. |

Keep `workspace` on both check and run. Without it, `prompt` is a filesystem path. With it, choose an exact name from `prompts`. Supply `workdir` separately for tool access to a project. A recorded `run_id` identifies a journal run. Neither a `run_id` nor a `job_id` selects a workspace.

If a name is missing, query the workspace again. After editing files or `runvil.toml`, reopen the directory and use the new ID. Close the old workspace once the new one opens successfully. If the session ends or the ID is unknown, open again in a live session. Check any existing job before retrying work. A new session cannot reuse an old workspace ID.

## Optional configuration

Add `runvil.toml` beside the prompts only to change defaults or limit access. These example names require installed Plugins, configured servers and a model endpoint named `local`.

````toml
[plugins]
enable = ["std", "web", "mcp"]

[mcp]
servers = ["github", "linear"]

[models]
default = "local/general"
strong = "local/reasoning"

[files]
read = ["src", "docs"]
write = ["reports"]
````

- `models` maps roles to `endpoint/model`. A request can override these defaults. The entry and every child share those bindings. For each role, the largest `min_context` anywhere in the linked prompts applies before the first section runs. If a grandchild requires 131072 tokens on `strong`, the caller must have a `strong` model with at least that window, even for a branch that never runs.
- `plugins.enable` selects installed Plugins by name. Omit to inherit the installed set. An empty list leaves the built-ins. Opening a workspace never loads a library beside the prompts.
- `mcp.servers` narrows the outbound MCP client to named servers. Omit it to inherit configured servers. An empty list selects none. Only the application sets connection details.
- `files` lists directory prefixes relative to the virtual root. A write grant includes reading. With this table, omitted lists grant nothing. With `workdir` the granted directories must exist inside that project. Without it files are in memory. These permissions govern Runvil file operations. Remote services enforce their own permissions.

The query returns the directory, the config filename or null, sorted prompt filenames, role defaults before request overrides, selected Plugin and Pack names, permitted server names, and file rules or null for inherited access. A listed prompt is indexed. Check it to validate all linked prompts.

Use exact filenames with the `.md` extension in the directory itself. A prompt can execute only the siblings it declares in `prompts:`. A workspace snapshots UTF-8 files and accepts up to 1024 files including the configuration, 16 MiB total. The session holds up to 16 workspaces and expires after one hour of inactivity.
