//! A completed journal must be portable across CLI processes and source trees.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::Value;
use tempfile::TempDir;

use crate::common::{MockHttpServer, bin};

fn write_app(dir: &Path, version: &str) -> PathBuf {
    let entry = dir.join("app.md");
    fs::write(
        &entry,
        "\
---
name: app
description: Publish a linked value
runvil: 0
prompts: [wrapper.md]
---

## Prepare

```lua
store.write('report.md', args.text)
```

## Link

```lua
var.linked = execute('wrapper.md', {})
```

## Publish

```lua
store.append('report.md', ':' .. var.linked)
return 'result:' .. store.read('report.md')
```
",
    )
    .unwrap();
    fs::write(
        dir.join("wrapper.md"),
        "---\nname: wrapper\ndescription: Call leaf\nrunvil: 0\nprompts: [leaf.md, unused.md]\n---\n\n\
         ## Wrap\n\n```lua\nreturn 'linked-' .. execute('leaf.md', {})\n```\n",
    )
    .unwrap();
    fs::write(
        dir.join("leaf.md"),
        format!(
            "---\nname: leaf\ndescription: Return version\nrunvil: 0\n---\n\n\
             ## Value\n\n```lua\nreturn '{version}'\n```\n"
        ),
    )
    .unwrap();
    fs::write(
        dir.join("unused.md"),
        "---\nname: unused\ndescription: Parsed only\nrunvil: 0\n---\n\n## Unused\n\nNever called.\n",
    )
    .unwrap();
    entry
}

fn stdout(cmd: &mut Command) -> String {
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "{:?}: {}",
        cmd.get_args().collect::<Vec<_>>(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn standalone_journal_replays_deleted_graph_and_preserves_edited_fork() {
    let original = TempDir::new().unwrap();
    let archive = TempDir::new().unwrap();
    let credentials = TempDir::new().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let hits = Arc::clone(&connections);
    let gateway = MockHttpServer::start(move |_| {
        hits.fetch_add(1, Ordering::SeqCst);
    });
    let cli = |dir: &Path, args: &[&str]| {
        let mut cmd = bin();
        cmd.current_dir(dir)
            .env("RUNVIL_CREDENTIALS_DIR", credentials.path())
            .env(
                "RUNVIL_GATEWAY_URL",
                format!("http://{}/v1", gateway.addr()),
            )
            .env_remove("RUNVIL_GATEWAY_API_KEY")
            .env_remove("RUNVIL_INCLUDE_DIRS")
            .env_remove("RUNVIL_MODEL")
            .args(args)
            .args(["--journal", "runs.db"]);
        cmd
    };
    let replay = |id: &str| cli(archive.path(), &["replay", id, "--no-default-plugins"]);
    let inspect = |id: &str, expected: &str| {
        let mut cmd = cli(
            archive.path(),
            &["inspect", id, "--json", "--events", "--effects", "--store"],
        );
        let info: Value = serde_json::from_str(&stdout(&mut cmd)).unwrap();
        assert_eq!(info["run"]["status"], "completed");
        assert_eq!(info["run"]["result"], format!("result:{expected}"));
        assert_eq!(info["stores"]["0"]["report.md"]["text"], expected);
        info
    };

    let entry = write_app(original.path(), "A");
    let mut run = cli(
        original.path(),
        &["run", "--offline", "--no-default-plugins"],
    );
    assert_eq!(
        stdout(run.arg(entry).args(["--input", "draft"])),
        "result:draft:linked-A\n"
    );
    fs::copy(
        original.path().join("runs.db"),
        archive.path().join("runs.db"),
    )
    .unwrap();
    original.close().unwrap();

    let parent = inspect("1", "draft:linked-A");
    assert_eq!(stdout(&mut replay("1")), "result:draft:linked-A\n");
    let copy = inspect("2", "draft:linked-A");
    assert_eq!(copy["run"]["parent_run_id"], 1);
    assert_eq!(
        copy["run"]["replayed_records"],
        parent["run"]["record_count"]
    );

    // Only the transitive leaf changes. Its return is local to the replayed
    // prefix, and Publish must see that new value and the rebuilt draft.
    let edited = TempDir::new().unwrap();
    let replacement = write_app(edited.path(), "B");
    assert_eq!(
        stdout(
            replay("1")
                .args(["--offline", "--until-before", "Publish", "--prompt"])
                .arg(replacement)
        ),
        "result:draft:linked-B\n"
    );
    edited.close().unwrap();
    let child = inspect("3", "draft:linked-B");
    assert_eq!(child["run"]["parent_run_id"], 1);
    let prefix = child["run"]["replayed_records"].as_u64().unwrap();
    assert!(prefix > 0 && prefix < parent["run"]["record_count"].as_u64().unwrap());

    // A full replay must work even if live credential resolution would fail.
    fs::write(credentials.path().join("credentials.vault.toml"), "[").unwrap();
    assert_eq!(stdout(&mut replay("3")), "result:draft:linked-B\n");
    let grandchild = inspect("4", "draft:linked-B");
    assert_eq!(grandchild["run"]["parent_run_id"], 3);
    assert_eq!(
        grandchild["run"]["replayed_records"],
        child["run"]["record_count"]
    );
    assert_eq!(stdout(&mut replay("1")), "result:draft:linked-A\n");
    assert_eq!(inspect("1", "draft:linked-A"), parent);
    assert_eq!(connections.load(Ordering::SeqCst), 0);
}
