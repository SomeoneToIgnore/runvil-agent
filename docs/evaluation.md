# Runvil help evaluation

## How to resume the evaluations

**Paused after round 18. Start with round 19 when asked to resume.** Read the current results and open bugs below. The goal is to help a fresh model read, write and debug prompts quickly while keeping the prose readable for people. Favor a focused lookup and a working example. Keep related rules together and avoid adding a topic for every small question.

### Start from the tested build

Run these PowerShell commands from `runvil-agent`. The local executable includes the changes in the neighboring Core, Standard, URL and Web repositories. The regular Cargo workspace still uses pinned Git dependencies.

```powershell
$work = (Resolve-Path prompts/_work/help-candidate).Path
$exe = Join-Path $work runvil.exe
& $exe --help-model
& $exe doc practices
```

Before editing, save the baseline as `round18.exe` beside `runvil.exe`. On later rounds use the number of the last completed round. Keep scratch prompts and journals in separate directories under `prompts/_work`. The scratch workspace is ignored by Git. If missing, copy the Agent workspace there without `target` or `prompts/_work`, redirect its Core and Plugin dependencies to the sibling checkouts using local Cargo paths, and generate its lockfile. Leave the tracked dependency pins alone.

### Run one round

1. **Pick a question.** Choose a concrete reading, authoring or debugging task. Write down its expected result and a variant that the example will not answer directly. Verify the expected behavior against the executable. The 16 MiB read issue below is a useful regression case if the implementation changes.
2. **Collect a baseline.** Give each task to a fresh subagent with no inherited history. Supply only the task, absolute executable path and its own scratch directory. Allow built-in help and offline runs. Exclude source files, this report and other readers' answers. Ask for exact help commands, first attempt, errors, guesses and result. For MCP discovery, use the candidate daemon's own instructions and schemas.
3. **Edit the source of the rendered help.** Read each affected repository's `AGENTS.md`. Check the Rust renderer and implementation. Edit the tracked docs, tool description or generated hint responsible for the problem. Use ASCII in Markdown and source edits. Preserve examples, qualifications and error behavior.
4. **Rebuild and repeat.** Sync changed Agent files into the scratch workspace, keeping its local manifest and lockfile. Core and Plugin changes are picked up through path dependencies. Rebuild using the commands below. Give the same tasks to new readers, then try the variant. Run the rendered examples. Use a local scripted Gateway for model calls. Stop any test daemon you started.
5. **Compare and report.** Score correctness, failed attempts, lookups and uncertainty first. Count complete help responses with Python `tiktoken.get_encoding("o200k_base")`, including repeated requests and errors. Flag filtered output. Check `doc all`, `doc engine`, `doc cli` and `--help-model` against the table below. Record regressions and small sample sizes.
6. **Close the round.** Report suspected bugs to the user as they surface. Add reproductions, expected and actual behavior, status and workarounds under Open bugs. Run the required checks in every changed repo. Commit all changes locally, update the results table and append a numbered before/after entry here. Commit the report and check all worktrees. Send a short progress summary. Continue while evidence supports another improvement, unless the user pauses.

### Rebuild the integrated candidate

Run from the same PowerShell session. The scratch build cache was cleaned after round 18, so the first rebuild can take several minutes.

```powershell
$manifest = Join-Path $work Cargo.toml
cargo build --manifest-path $manifest --locked --offline --release -p runvil-agent
if ($LASTEXITCODE) { throw "Candidate build failed" }
cargo test --manifest-path $manifest --locked --offline --workspace --all-targets --all-features
if ($LASTEXITCODE) { throw "Candidate tests failed" }
Copy-Item -LiteralPath (Join-Path $work target/release/runvil.exe) -Destination $exe -Force
```

## Current results through round 18

The integrated release renders a 22,694-token manual, 1,659 tokens below the starting release. The new `practices` topic takes 877 tokens on its own. The entry card plus index is at its soft limit. Keep the existing topic boundaries unless a new reading trial identifies a specific gap.

| Scope | Original | Current | Soft limit |
|---|---:|---:|---:|
| Full manual | 24,353 | 22,694 | 27,000 |
| Engine | 7,703 | 8,416 | 8,500 |
| CLI | 3,858 | 4,142 | 4,250 |
| Entry card and index | 847 | 950 | 950 |
| Standard tools | 4,856 | 3,973 | |
| URLs | 3,962 | 2,081 | |
| Web | 2,122 | 1,732 | |
| Lexical | 1,669 | 1,284 | |

Counts use o200k_base on the rendered CLI output with the built-in Packs. The readings below are small independent trials. Tasks, lookup choices and examples vary by round. The manual size is directly comparable across rounds. The task totals are only comparable within each matched trial.

The local release at `prompts/_work/help-candidate/runvil.exe` links the edited workspaces. The normal Agent manifest still pins published Git revisions. A regular build needs updated pins to pick up the other repositories' changes.

For future rounds, record suspected tool defects below with the observed result, expected result, reproduction steps and any workaround. Keep open defects distinct from fixed documentation errors.

## Open bugs

### A one-line text read fails when the file exceeds 16 MiB

**Confirmed design limitation in `std/read`.** A short selection should be readable within a bounded memory budget even if the entire file would be too large to return. This matters for inspecting the header of a large data file or the tail of a log. Lowering `limit` cannot recover the request.

For a file of N bytes, write the ASCII bytes `hello\nsmall\n`, then N - 17 copies of `x`, then `\nlast`. With `uses: [std]` and the file mounted at `/sample.txt`, call `tools.call("std/read", {path="/sample.txt", offset=1, limit=1})`. Repeat for offsets 2 and -1.

| File bytes | First line | Second line | Last line |
|---:|---|---|---|
| 16,777,215 | hello | small | last |
| 16,777,216 | hello | small | last |
| 16,777,217 | Error | Error | Error |

The table omits the usual line-count markers. The errors were catchable with `pcall`. In `runvil-plugin-std/crates/plugin-std/src/read.rs`, `read_file` requests up to 16 MiB plus one byte and rejects oversized files before `render_text` selects lines. An existing test covers rejection of an oversized whole file. The distinct 100,000-character selection cap was never reached.

For a future fix, keep resource limits and evaluate explicit text ranges with bounded reads. Exact omitted-line counts and negative offsets may require scanning the file. Preserve the existing whole-file and PDF limits. No runtime behavior changed in this evaluation.

### MCP can omit the path of a recording it created

**Confirmed. The false warning was corrected in round 15.** Call `runvil_run` with an offline prompt and `dump_store`, omitting `journal` and breakpoints. Repeat without a dump using a daemon started with `RUNVIL_JOURNAL`. Both returned run ID 1 in fresh directories, wrote a database and initially said replay was unavailable. The corrected message explains what a null run ID means. The result still omits the path in both cases. Set `journal` explicitly to get a path back.

In `crates/agent-mcp/src/tools.rs`, `handle_run` computes the advertised path from the argument and stop condition. The Host also considers the environment and store dumps. Both recordings were inspectable and replayed seven records using their actual paths.

### Failed CLI run can omit its recorded ID

**Confirmed diagnostic gap.** Run a prompt that raises `error("bad format")` in a Lua fence with `--offline --journal trial.db`. The CLI prints a traceback and suggests rerunning with `--trace`. It should identify the existing recording so the author can inspect it first. Use `runvil runs --journal trial.db` to find the failed run. Without recording there is no ID to recover.

### Lexical functions reject nonempty string lists from args and var

**Confirmed on the original and integrated releases.** A validated list of strings should work like a Lua list containing the same strings. Save this as `lists.md`, put `{"docs":["green","blue"]}` in `input.json`, and run `runvil lists.md --offline --input-file input.json`.

````markdown
---
name: lists
description: Reproduce a list lookup failure
runvil: 0
uses: [lexical]
args:
  type: object
  properties:
    docs: {type: array, items: {type: string}}
  required: [docs]
---

## Rank

```lua
return json.encode(lexical.dedup(args.docs))
```
````

Expected `["green","blue"]`. Actual result is `expected string for docs element, got nil`. Assigning the list to `var.docs` and passing that fails too. The same two inputs failed in `bm25`, `excerpt`, `fuzzy_match`, `similar_pairs`, `cluster`, `keywords` and `dedup`. All seven accepted a literal list, a copy made with `ipairs`, and a list from `json.decode`.

The likely cause is `read_string_sequence` in `runvil-core/crates/plugin-lexical/src/lua.rs`. It reads elements with `raw_get` from tables whose ordinary indexed access works. The current help shows how to copy the list. The runtime still needs a fix and a regression test comparing these five input forms.

### URL functions also reject lists in args and var

**Confirmed on both releases.** The lexical failure extends to the URL Plugin. Use the example above with `uses: [urls]`, URLs as the two strings and `urls.dedup(args.docs)`. The call should yield two URLs but reports a nil element. The same applies to `var.docs`. Copying with `ipairs` works.

With `var.parts = urls.parse("https://example.com/a")`, calling `urls.serialize(var.parts)` reports a nil segment. For `https://example.com/?x=1` it reports a nil parameter. Both work with local parts and with `json.decode(json.encode(var.parts))`. Inspect `read_string_sequence` and `read_params` in `runvil-plugin-urls/crates/plugin-urls/src/lua.rs`. Both use raw indexed reads.

### Replay timestamps can include time spent editing

**Suspected reporting bug.** Pause a recorded prompt, wait, continue it, and compare the parent and child in `runvil runs --json`. After a 1.25 second wait, the continuation took 94 ms including process startup. Its `ended_at_ms - started_at_ms` was 1,356 ms. The child shared the parent's start time. A second reader saw the same pattern after repairing a failed run.

The journal timer intentionally restores the logical clock for deterministic replay. The recorder uses that start time, while the database uses wall time for the end. This makes the pair misleading for measuring the child run. Preserve the logical clock and distinguish it from execution time in inspection output. Until then, time the command separately.

### URL serialization rejects a host accepted by the parser

**Reproduced offline.** With `uses: [urls]`, call `local p = urls.parse("https://%5Btest.example/")`, then `urls.serialize(p)`. The unedited parts should produce an equivalent URI. Instead the serializer raises `invalid IP literal host`. The parser decodes the registered name to `[test.example`. The serializer treats every host starting with `[` as an IP literal. See `parse.rs` and `serialize.rs` under `runvil-plugin-urls/crates/plugin-urls/src`. Keep the input string when an exact round trip matters. Round 5 documented the limitation.

### Stepping over a store write prints "stepped effect effect"

**Confirmed display bug.** Pause after Prepare in the round 9 example with `store.write("msg", var.msg)` as the next effect. Run `runvil step 1 --effect --offline`, substituting the parent ID. The journal records a `Vfs` answer. The CLI prints `stepped effect effect` instead of identifying the filesystem operation. In `runvil-core/crates/runvil-journal/src/debug.rs`, `effect_answer_label` checks for `VfsReceipt` and falls back to `effect`. The cutoff was correct. Inspect the child's effects to identify the operation.

## Round 1 - Finding help and debugging a prompt

Twelve independent CLI tasks used the original release, then twelve fresh agents repeated them with the first revision. Each agent had access to built-in help and its task. The baseline solved 11 tasks and the revision solved 12. The missed prediction concerned an absolute path passed to `call`.

### Help output per task

Counts use o200k_base on full CLI responses reconstructed from reported commands, including repeated lookups and errors. Filtering and truncation can reduce what reaches the model. One baseline agent filtered the full Engine reference for path rules. Task costs exclude prompts, responses, diagnostics from prompt execution, and reasoning. One attempt per task and version makes these exploratory measurements.

| Task | Baseline | First revision |
|---|---:|---:|
| Trace prose and child sections | 7368 | 3182 |
| Predict an absolute call | 10617 | 2142 |
| Interpret a plain model reply | 3405 | 3323 |
| Follow sibling fall-through | 2914 | 3077 |
| Normalize text across sections | 4592 | 3953 |
| Validate arguments and defaults | 3347 | 3469 |
| Fan out over names | 6333 | 3657 |
| Call a linked prompt twice | 4174 | 3815 |
| Read and store a file | 9133 | 5295 |
| Repair lost section state | 3436 | 2331 |
| Edit and replay a pipeline | 4681 | 3576 |
| Repair a prose substitution | 2815 | 2445 |
| Median tokens | 4,383 | 3,396 |
| Total help requests | 52 | 48 |

### Editorial follow-up

The final card uses one two-section example for authoring and replay. Three additional agents solved variations on jump paths, Lua locals in prose, and inspecting a paused run. The last change applied the pause cutoff to the card itself. The final example ran end to end and replayed seven records.

| Scope | Original | Final | Soft limit |
|---|---:|---:|---:|
| Full manual | 24,353 | 24,513 | 27,000 |
| Engine | 7,703 | 7,800 | 8,500 |
| CLI | 3,858 | 3,921 | 4,250 |
| Entry card and index | 847 | 940 | 950 |

### Candidates for a future best practices guide

- Choose locals for calculation within a block, `var` for values carried through a section chain, and `store` for in-memory files.
- Pick `call` for another section and `execute` for a linked prompt. Show how state crosses each boundary.
- Inspect a paused run at its reported cutoff, then replay the edited section. Verify the replayed record count.

The evaluation build used a scratch copy of runvil-agent pointing to the local runvil-core. The release manifest pins dependencies to Git revisions, so a regular build picks up upstream documentation when those pins advance.

## Round 2 - Filesystem tools

Round 1 landed in runvil-agent `e43283b` and runvil-core `c9341b0e`. Round 2 revised the seven authoring notes in runvil-plugin-std `60a2483`. The renderer already supplies tool descriptions, flags and schemas. The notes now show runnable Lua, explain return values, and cover details the generated material leaves open.

| Measure | Before | After |
|---|---:|---:|
| Tasks completed | 3/3 | 3/3 |
| Correct first execution | 2/3 | 3/3 |
| Reported help requests | 16 | 15 |
| `doc std` tokens | 4,856 | 4,020 |
| Complete manual tokens | 24,513 | 23,677 |

Six fresh agents paged through a file, counted matching Markdown lines, or replaced two occurrences and read the result. A trailing newline adds an empty line to `std/read`. The first reader lost a line with `offset = -3`. The second used the known line count and handled both endings immediately. Both searchers verified that two hits on one line count once. The second editor found the mount instructions in `std/read` and skipped `run --help`.

All seven examples extracted from the rendered manual ran against temporary files. The std workspace tests, lint, formatting, documentation and release build passed. The measurements use the local Plugin and core sources. Each task had one agent per revision.

## Round 3 - Model replies and stop tools

The old reference described plain-text exit and stop-tool acceptance separately. An agent inferred that an ordinary reply could bypass a required stop call and proposed a fallback after the loop. In a scripted loopback run, the rejected call sent `retry` as a tool message. The model's plain reply then triggered a reminder. Only the third response, a valid call, completed the prompt.

| Measure | Before | After |
|---|---:|---:|
| Correct task outcomes | 2/3 | 3/3 |
| Models and tools combined, tokens | 1,276 | 1,384 |
| Engine tokens | 7,800 | 7,908 |
| Complete manual tokens | 23,677 | 23,785 |

Two groups of three fresh agents tested the stop sequence, changing tool offers after clearing messages, and calling a local tool directly. Both direct calls returned 21. The revised help let the reader explain the retry and why fallback code would never run. Scripted Gateway responses verified that plain replies exhausted a four-round limit, clearing messages left offers frozen, and a second section could offer a tool independently. No external inference was used.

Core commit `4396836b` passed the workspace checks, including 3,860 selected tests. A practice worth carrying forward is to choose the exit condition before writing a tool loop. Use an offered stop tool when the caller requires a validated result.

## Round 4 - Waiting for workers

| Measure | Before | After |
|---|---:|---:|
| Completed tasks | 3/3 | 3/3 |
| Correct first execution | 2/3 | 3/3 |
| Task topic tokens | 630 | 810 |
| Engine tokens | 7,908 | 8,088 |
| Complete manual tokens | 23,785 | 23,965 |

The first timed-join author tried 25 for a short wait, hit the CLI deadline, searched the full manual, then timed three runs to determine the unit. The next author read the fractional-seconds rule and succeeded with 0.05 on the first attempt. Both groups also collected two workers in input order and exchanged an intermediate reply with a worker before joining its final result.

The revised topic distinguishes a timed-out wait from a canceled task and shows an entire exchange. Its example printed `HELLO` three times in three offline runs. Core commit `60904ac1` passed the workspace checks, including 3,860 selected tests.

## Round 5 - URL reference

| Measure | Before | After |
|---|---:|---:|
| Tasks completed | 3/3 | 3/3 |
| URL reference tokens | 3,962 | 1,925 |
| Complete manual tokens | 23,965 | 21,929 |
| Readers trying `std/urls` first | 2/3 | 2/3 |

The guide now opens with a function table and a link-resolution example. It keeps the component rules together and distinguishes parsing errors from invalid serialization tables. All three rendered Lua examples passed offline, including first-seen deduplication with the original spelling preserved. An escaped opening bracket in a registered name can turn into an invalid IP literal on serialization. The first author encountered that error during testing and the next handled it from the reference.

The URL Plugin passed formatting, lint, tests, documentation and release compilation. Its commits are `be3b6de` and `5e45b55`. Counts include the final ASCII punctuation pass. Two readers per group still guessed the wrong scope. The error listed all available scopes twice.

## Round 6 - Finding a topic

The first three agents saw a revised index and actionable error messages. Two still tried `std/urls` first. Both followed the correction immediately. Changing the example in top-level `--help` from `std` to `urls` then gave the next three readers a correct starting point. All three finished, although one had to add the missing input declaration for `args.links`.

| Measure | Round 5 | Final revision |
|---|---:|---:|
| URL readers trying the wrong scope | 2/3 | 0/3 |
| Tokens for the `std/urls` diagnostic | 146 | 73 |
| Help index tokens | 587 | 560 |
| Entry card and index tokens | 938 | 915 |

Core commit `556430cf` suggests a matching Pack or global on an unknown topic. Tests cover `other/demo`, `models`, and `tasks/fanout`. Text and JSON errors kept exit code 2 and the requested name. The revised index required updating a Plugin integration test that asserted its old wording. The full rerun passed 3,861 selected tests. MCP also returned a combined request for Engine and URL documentation.

## Round 7 - Input declarations

| Measure | Before | After |
|---|---:|---:|
| Schema questions resolved correctly from help | 1/6 | 6/6 |
| Readers resorting to the entire manual | 2/3 | 0/3 |
| Argument reference tokens | 191 | 345 |
| Engine tokens | 8,088 | 8,242 |
| Complete manual tokens | 21,929 | 22,132 |

Two readers per group predicted how the Engine handles extra fields, plain CLI text, number and integer enums, item defaults, and required properties with defaults. We counted an unresolved answer as unanswered. Direct CLI checks confirmed all six cases. A third reader in each group wrote a working list prompt. The new example closely matched that assignment, so its success only demonstrates that the example works.

A missing or null field gets its default before the required check. Undeclared fields fail unless the object allows them. The URL example now supplies its own list declaration. Both rendered examples ran with the same JSON input. Core `367980ce` and URL Plugin `039b014` passed their workspace checks.

## Round 8 - Best practices

| Measure | Before | After |
|---|---:|---:|
| Ordered summaries and replay, help tokens | 11,361 | 5,989 |
| Validated submission and publication | 10,182 | 12,420 |
| Choosing how to share work and data | 9,628 | 5,843 |
| Median across the three assignments | 10,182 | 5,989 |
| Complete manual | 22,132 | 23,036 |
| CLI reference | 3,921 | 3,947 |
| Entry card and index | 915 | 929 |

All three new readers found `doc practices`. One consulted more command references than the corresponding baseline reader. The two groups cost an estimated 31,171 and 24,252 help tokens in all. These are reconstructed CLI responses for one reader per assignment per revision. The summary assignment closely matches the guide.

One reader suggested switching to `--offline` for replay. With a scripted Gateway this failed before the first record because the model was absent from the offline catalog. Keeping the original configuration replayed all 31 records and applied a new separator with zero additional inference calls. The rendered example made two calls for two inputs and none for an empty list. Separate disk checks confirmed that stopping before Publish or after Prepare left the file unwritten.

Core `27134b7e` adds the topic and a regression test. All 3,862 selected core tests passed. MCP returned one copy when asked twice for the topic. The CLI reference also explains the catalog requirement.

## Round 9 - Stepping and disk output

| Measure | Before | After |
|---|---:|---:|
| Readers certain about inherited input | 0/3 | 3/3 |
| Readers searching the full manual | 2/3 | 0/3 |
| CLI reference tokens | 3,947 | 3,974 |
| Entry card and index | 929 | 940 |
| Complete manual | 23,036 | 23,063 |

Both groups proposed working commands. The first group inferred input reuse. The second found it documented, along with the need to repeat a disk mount. The new example closely fits the tasks. Full help output for recovery, branching and editing changed from 31,652 / 9,144 / 32,876 tokens to 7,777 / 9,245 / 8,847. Both baseline manual lookups used filters, so the difference in output overstates the likely savings in context.

A local prompt paused after Prepare at record 7. Stepping from that parent twice produced sibling runs at 16 and 11. Continuing from the first sibling without a mount reported a successful write. `inspect --vfs --dump-store ./snap` recovered the three bytes under `snap/vfs/`. Repeating `--workdir .` wrote to disk. In a separate edit test, `step --until-before Format` reused seven records, showed the changed draft at record 16, and published all four bytes from the child.

## Round 10 - External content and Web tools

| Measure | Before | After |
|---|---:|---:|
| Readers searching the full manual | 3/3 | 1/3 |
| Web reference tokens | 2,122 | 1,730 |
| Engine tokens | 8,242 | 8,306 |
| Complete manual tokens | 23,063 | 22,735 |

Both groups handled the scenarios. The original helper text claimed injection prevention. A reader correctly challenged that claim. The revised text explains how the wrapper marks up a copy and why the model's answer still needs review. Both Web topics now state that results arrive without this wrapper. The new examples closely match the tasks. The final general tool reference also mentions the HTTP exception identified during the second reading.

For nine cases, the three usable inputs each made one scripted model request with wrapped text. The original HTML survived unchanged. Empty and malformed search responses, an invalid URL, truncated and empty pages, and a simulated HTTP error made no model requests. Search used a local Gateway. Successful fetch headers and HTTP errors were fixtures substituted at the tool boundary. No public pages were fetched.

Core `6ed5cd` passed 3,862 selected tests and Web Plugin `2c86d43` passed 186, including its own fetch tests.

## Round 11 - MCP discovery

Three readers per version used just the server instructions, tool descriptions and input schemas captured from a local MCP daemon. Both readers who needed offline resume on the first version declined to rely on it. Both new readers supplied the correct arguments. The third reader could now name the design topic. A reader still had to allow for a failed job with no visible run ID, and correctly used a journal-only lookup.

| Measure | Before | After |
|---|---:|---:|
| Execution schemas advertising offline mode | 1/4 | 4/4 |
| Instructions and tool names plus descriptions, tokens | 482 | 444 |
| Nine compact JSON input schemas, tokens | 1,679 | 1,787 |
| CLI reference tokens | 3,974 | 4,024 |
| Complete manual tokens | 22,735 | 22,785 |

The schemas now describe flags the server already handled. The daemon returned a null run ID without a journal or breakpoint. With recording enabled it paused at 7, stepped to 16, and returned record 15 as the last event at that cutoff. Continuing the child wrote three bytes to disk. Replaying the edited stage reused seven records. The MCP error for a bad topic now gives a tool-based recovery path. The integrated workspace tests passed, including a check of all four execution schemas.

## Round 12 - File contents, paths and JSON shape

| Measure | Before | After |
|---|---:|---:|
| Correct predictions for four globs and two reads | 2/6 | 6/6 |
| Readers consulting the full manual | 3/3 | 0/3 |
| Store and JSON topics, tokens | 775 | 766 |
| Engine tokens | 8,306 | 8,297 |
| Complete manual tokens | 22,785 | 22,776 |

One reader per revision predicted the six store results. The other readers handled concurrent writes and JSON encoding. The original help incorrectly promised to strip a trailing newline on a full read. The CLI preserved every byte. Ranged reads preserved internal CRLF and omitted the last terminator. Globs without a trailing slash returned files only.

Twelve workers using a literal Markdown placeholder in a Lua string hit a determinism error. The replacement wrote distinct files, and the parent recovered their paths in input order. Sparse and mixed tables failed JSON encoding as the original reader guessed. An empty array and a null slot survived the section boundary. The new JSON example covers this exact case. Core `6a06bbad` passed 3,862 selected tests.

## Round 13 - Reading and editing Markdown

| Measure | Before | After |
|---|---:|---:|
| Correct descriptions of section source | 0/2 | 2/2 |
| Readers consulting the full manual | 3/3 | 0/3 |
| Markdown topic tokens | 442 | 504 |
| Engine tokens | 8,297 | 8,359 |
| Complete manual tokens | 22,776 | 22,838 |

Two baseline readers inferred that a section's source included the whole subtree. A third inferred the correct negative fence index but could not confirm it. All three revised readings answered from narrower topics. The example uses the same two indices as the fence task.

An offline probe selected the last Guide and its last direct fence, skipped a nested fence, and rendered the body including subsections. Ambiguous lookups raised and a missing section returned nil with `section_or`. Edits to title and text left rendering unchanged. Editing the intro source changed that paragraph and preserved the child. Core `136b5ce3` passed 3,862 selected tests.

## Round 14 - Ranking and deduplication

| Measure | Before | After |
|---|---:|---:|
| Lexical topic tokens | 1,669 | 1,281 |
| Complete manual tokens | 22,838 | 22,450 |

Three readers per version predicted ranking and grouping results or wrote an offline retrieval prompt. Both authors passed five queries, including a miss and a duplicate. The new example closely matches this task. Both groups predicted the right ordering. The new topic documents the strict score cutoff, tie order and empty vectors. One reader still had to assume that a term occurring in half the documents has positive weight. The Rust formula confirms it.

The first draft used a validated input array directly. Running it exposed the list bug tracked above. The corrected example copied the strings and passed four local cases. The first core suite also caught an altered heading required by the Plugin test. Restoring it and rerunning all checks passed 3,862 selected tests. Core `21cec1` is included in the integrated release. The Agent integration suite passed too.

## Round 15 - Combined tasks and journal recovery

Three fresh readers wrote and tested prompts against the integrated release. They extracted four JSON objects from Markdown in file order, passed canonicalized first-seen URL data to a sibling prompt for counting, and repaired a deliberate Lua error by replaying ten records. All three completed their main tasks. A separate nested fence test exposed a documentation gap. The parser deliberately leaves fences in block quotes and list items inside their containers.

Three new readers then predicted selection boundaries, explained passing URL lists and parts through prompt state, and recovered the ID and timing workflow. These were focused follow-ups, not repetitions of the original coding tasks. Another reader predicted all five recording cases correctly. The CLI created no journal for a plain offline run or a static check, used the default for a dump or breakpoint, and used the requested path for an explicit journal.

| Measure | Before | After |
|---|---:|---:|
| URL topic tokens | 1,974 | 2,079 |
| CLI reference tokens | 4,024 | 4,138 |
| Engine tokens | 8,359 | 8,386 |
| Entry card and index | 940 | 945 |
| Complete manual tokens | 22,450 | 22,696 |

The open bugs section records the URL list failures and the journal issues. Round 11's recording advice overlooked the dump and environment cases. Both now have accurate guidance. The daemon still omits the path for those implicit recordings. Four rendered URL examples passed, including empty-list checks for the two deduplication examples. Core `2cd6a01e` passed 3,862 selected tests, URL Plugin `cbfbda` passed its checks and the integrated Agent release built and passed the workspace tests.

## Round 16 - Local conversation history

| Measure | Before | After |
|---|---:|---:|
| Readers predicting separate local user records first | 0/2 | 2/2 |
| Messages topic tokens | 417 | 447 |
| Complete manual tokens | 22,696 | 22,732 |

Both baseline readers suspected two consecutive user records might merge in the Lua list. Both new readers identified the right positions. A scripted Gateway saw one combined user message. Lua retained both originals, and replacing just the second record after the loop preserved the assistant answer. The rendered example also worked. Core `a388c83f` passed 3,862 selected tests.

An independent editorial reader favored retaining the current topic sizes. The CLI reference now labels the JSON client examples by their configuration format. The integrated build and workspace tests passed.

## Round 17 - Copying declarations out of help

| Measure | Before | After |
|---|---:|---:|
| Copyable declarations passing static checks | 0/7 | 6/6 |
| Documentation-only entries advertising a declaration | 1 | 0 |
| Complete manual tokens | 22,732 | 22,743 |
| Entry card and index | 943 | 948 |

**Fixed help bug.** Every scalar `uses` example generated in the Pack headings failed validation. Adding brackets by hand worked for all except the CLI, which the Agent registers only for documentation. Core `0ffe61ae` emits YAML lists, qualifying names outside the default vendor. The Agent marks its CLI entry as documentation only and adapts scalar headings from pinned Harness versions. This compatibility code depends on the generated heading format. Both builds passed the declaration sweep. All 48 tested scope names resolved in the integrated build, including aliases. A fresh reader correctly omitted the CLI and Engine from a combined prompt declaration.

All 3,862 selected core tests passed. The integrated Agent release and workspace tests passed. The separate Agent build against the pinned dependencies resolved 47 scope names. It lacks the new practices topic until the Core pin advances.

## Round 18 - Read limits and release verification

| Measure | Before | After |
|---|---:|---:|
| Standard read topic tokens | 739 | 690 |
| Complete manual tokens | 22,743 | 22,694 |
| Entry card and index | 948 | 950 |

Both readers anticipated the line 10 prefix and the size message. The first flagged contradictory wording about the two size limits. The second correctly distinguished both and noted the introductory word "error" needs the Lua-specific explanation below it. The opening now names supported formats. The description is shared with models that receive the tool. Standard Plugin `dfceb75` changes the description and help, leaving argument validation and file access unchanged.

An oversized selection of 100,001 characters returned a message through successful `pcall`. A file over 16,777,216 bytes raised even for one line. Missing paths and a binary file raised. An empty file returned its documented message. The 12-line fixture received a line number prefix on line 10.

The integrated release passed 18 final checks covering the entry card, all seven standard tool examples, inputs, tasks, URL and lexical examples, messages, simulated Web results, the design guide, four isolated MCP sessions, journal creation, advertised scopes and declarations, two read fixtures and a manual scan. The checks included 48 successful scope lookups. Replaying the guide reused 31 records without additional inference. The MCP sessions closed their bridges and stopped their daemons. The Agent workspace tests passed against the edited dependencies. The rendered manual and all added lines across the five repositories were ASCII.

The final cross-topic tasks worked. Remaining issues listed above concern tool behavior, diagnostics or reported metadata. Further compression would need fresh evidence of a reading problem to justify losing detail.
