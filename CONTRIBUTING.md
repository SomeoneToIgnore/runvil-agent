# Developing Runvil Agent

Ordinary Cargo commands use pinned Git revisions and the tracked lockfile. Use the local commands below to work with sibling checkouts.

## Check the whole ecosystem

Use Cargo 1.97 or newer for the separate development lockfile. Check out these repositories next to `runvil-agent`, using the names shown:

```text
runvil-agent/
runvil-cloud-providers/
runvil-core/
runvil-plugin-api/
runvil-plugin-mcp/
runvil-plugin-bashkit/
runvil-plugin-rag/
runvil-plugin-std/
runvil-plugin-urls/
runvil-plugin-web/
```

Run these commands from the `runvil-agent` root. Start with `cargo local-check-all` after changing a shared interface.

```sh
cargo local-check-all
cargo local-build-all
cargo local-test-all
cargo local-clippy-all
```

Each command runs Cargo in all ten workspaces with their default features. Check and Clippy cover all targets. The [Rust runner](tools/local/src/main.rs) reports failures by repository, continues through the remaining workspaces and returns a failing exit status if any failed.

On the first ecosystem run and whenever a workspace's tracked `Cargo.lock` changes, the runner copies that lockfile to `target/local/Cargo.lock` before applying sibling patches. This keeps unrelated dependencies on their pinned versions when compatible. Later runs reuse the development lockfile.

- `runvil-plugin-api` supplies the local SDK and system bindings to Core and the plugins.
- `runvil-core` supplies the engine and client. Web and Agent use the same local client.
- `runvil-plugin-mcp`, `runvil-plugin-rag`, `runvil-plugin-std`, `runvil-plugin-urls` and `runvil-plugin-web` run their own suites as well as participating in Agent integration.
- `runvil-plugin-bashkit` builds and tests against the local SDK even while Agent has it disabled.
- `runvil-cloud-providers` builds and tests the model catalog independently. Testing the generator does not publish a catalog or test how Agent consumes new metadata.
- `runvil-agent` tests the application with its active local dependencies.

The `runvil` installer and website, the `runvil-docs` guide and `runvil-design` are outside this application check.

## Work on Agent with local dependencies

For a faster loop, run just the Agent workspace from the same directory. This needs Core, Plugin API, MCP, Std, URLs and Web.

```sh
cargo local-check
cargo local-build
cargo local-test
cargo local-clippy
```

These aliases load [.cargo/local.toml](.cargo/local.toml) for that invocation. Cargo builds from sibling working trees, including uncommitted edits. Both workflows create and reuse a separate `target/local/Cargo.lock` in each workspace they run. The first run may fetch Git and registry sources.

## Check which sources Cargo selected

If Cargo reports an unused patch or a sibling edit seems to have no effect, inspect the local dependency graph:

```sh
cargo tree --config .cargo/local.toml
```

Look for sibling paths next to Runvil packages. If you see a Git revision instead, check the patch URL, package name and version requirement. The ecosystem runner checks for Runvil Git dependencies before building. When adding a dependency, put its patch in the configuration used by its consumers: [Plugin API](.cargo/local-api.toml), [Web](.cargo/local-web.toml) or [Agent](.cargo/local.toml). Agent includes Web's configuration, which includes the API patches.

## Check the two MCP transports

Build the debug Agent here and the library under `../runvil-plugin-mcp` with `cargo build --locked` in each checkout. Run `python ../runvil-plugin-mcp/tests/transports.py -v`. The local fixtures check both a linked and dynamically loaded client. Finish compiling the executable before starting this test on Windows.

## Verify CPU retrieval and replay

Follow the [RAG setup guide](https://github.com/cppalliance/runvil-plugin-rag/blob/master/NATIVE.md) to provision the model. Set `RUNVIL_TEST_CACHE` to the absolute path of the embeddings directory and `RUNVIL_TEST_RUNTIME` to the absolute path of the CPU library. Then run the offline integration test.

```sh
cargo test --locked -p runvil-agent --test it hybrid_resume_queries_live_then_replays_without_assets -- --ignored
```

The test records a hybrid search, repeats the query live after a journal fork and replays the child with an empty cache and missing library. The ordinary test suite uses lexical mode and requires no downloads.

## Test the credentials console

When Core's `crates-client/runvil-keys/providers.toml` changes, update the `runvil auth` UI and verification logic and test the local catalog. Build with the sibling Core checkout. The ordinary pinned build only sees providers in the pinned revision.

With Chrome, Python 3.11+ and Playwright installed, run the following from the Agent root. On Windows set `$env:RUNVIL_CONSOLE_BIN` to the full path of `target/debug/runvil.exe` before running the test script.

```sh
cargo local-build -p runvil-agent
RUNVIL_CONSOLE_BIN=target/debug/runvil python3 crates/agent-auth/tests/console.py -v
```

The catalog test compares every rendered provider row against `auth status --json`. It uses a temporary vault, a synthetic Hub token and a loopback HTTP server. Verify that the catalog test ran instead of being skipped.

## Verify the pinned build

Before submitting a change, run these commands from the Agent root:

```sh
cargo build --locked
cargo test --locked
```

These commands use the tracked lockfile. If Agent needs an unpublished sibling change, merge that change first, then update Agent's Git pin and tracked lockfile before verifying again.
