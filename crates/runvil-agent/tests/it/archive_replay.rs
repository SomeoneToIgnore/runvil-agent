//! A completed journal must be portable across CLI processes and source trees.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tempfile::TempDir;

use crate::common::{MockHttpServer, bin, http_ok_response, read_http_request};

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

const DIRECT_PROMPT: &str = "\
---
name: direct
description: Chain three direct model answers
runvil: 0
---

## First

```lua
var.first = models.infer('first')
```

## Second

```lua
var.second = models.infer('second:' .. var.first)
```

## Third

```lua
return models.infer('original:' .. var.first .. ':' .. var.second)
```
";

fn direct_server(requests: Arc<Mutex<Vec<(String, Value)>>>) -> MockHttpServer {
    MockHttpServer::start(move |mut stream| {
        let timeout = Some(Duration::from_secs(5));
        stream.set_read_timeout(timeout).unwrap();
        stream.set_write_timeout(timeout).unwrap();
        let Some((headers, body)) = read_http_request(&mut stream) else {
            return;
        };
        // Count every request, including an unexpected catalog lookup.
        let round = {
            let mut log = requests.lock().unwrap();
            log.push((headers, serde_json::from_slice(&body).unwrap_or_default()));
            log.len()
        };
        let chunk = serde_json::json!({
            "choices": [{"index": 0, "delta": {"content": format!("answer-{round}")}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 3, "total_tokens": 13}
        });
        let sse = format!("data: {chunk}\n\ndata: [DONE]\n\n");
        let _ = stream.write_all(&http_ok_response("text/event-stream", &sse));
    })
}

async fn direct_output(cmd: &mut tokio::process::Command) -> Output {
    tokio::time::timeout(Duration::from_secs(15), cmd.kill_on_drop(true).output())
        .await
        .expect("direct CLI timed out")
        .unwrap()
}

fn assert_direct_chat((headers, body): &(String, Value), key: &str, prompt: &str) {
    assert!(
        headers.starts_with("POST /original/v1/chat/completions "),
        "{headers}"
    );
    let auth = format!("authorization: Bearer {key}");
    assert!(
        headers.lines().any(|line| line.eq_ignore_ascii_case(&auth)),
        "{headers}"
    );
    assert_eq!(body["model"], "mock-model");
    assert_eq!(body["messages"][0]["content"], prompt);
}

#[tokio::test]
async fn direct_replay_pins_deployment_and_rotates_key_only_for_edited_suffix() {
    let temp = TempDir::new().unwrap();
    let dir = temp.path();
    let prompt = dir.join("direct.md");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let server = direct_server(Arc::clone(&requests));
    let endpoint = format!("http://{}/original/v1", server.addr());
    let cli = |args: &[&str]| {
        let mut cmd = tokio::process::Command::from(bin());
        for entry in agent_auth::catalog() {
            cmd.env_remove(&entry.key_env).env_remove(&entry.url_env);
        }
        cmd.current_dir(dir)
            .env("RUNVIL_CREDENTIALS_DIR", dir)
            .env("RUNPOD_BASE_URL", &endpoint)
            .env_remove("RUNVIL_MODEL")
            .env_remove("RUNVIL_INCLUDE_DIRS")
            .args(args)
            .args(["--no-default-plugins", "--journal", "direct.db"]);
        cmd
    };
    fs::write(&prompt, DIRECT_PROMPT).unwrap();
    let parent = direct_output(
        cli(&["run", "direct.md", "--model", "runpod/mock-model"])
            .env("RUNPOD_API_KEY", "dummy-parent"),
    )
    .await;
    assert!(parent.status.success(), "{parent:?}");
    assert_eq!(parent.stdout, b"answer-3\n");
    {
        let log = requests.lock().unwrap();
        assert_eq!(log.len(), 3);
        assert_direct_chat(&log[0], "dummy-parent", "first");
        assert_direct_chat(&log[1], "dummy-parent", "second:answer-1");
        assert_direct_chat(&log[2], "dummy-parent", "original:answer-1:answer-2");
    }

    // Without --prompt the archive must win even with the edited source on disk.
    let edited = DIRECT_PROMPT.replace("original:", "edited:");
    fs::write(&prompt, &edited).unwrap();
    let broken = TempDir::new().unwrap();
    fs::write(broken.path().join("credentials.vault.toml"), "[").unwrap();
    for args in [&["replay", "1", "--offline"][..], &["replay", "1"]] {
        let copy = direct_output(cli(args).env("RUNVIL_CREDENTIALS_DIR", broken.path())).await;
        assert!(copy.status.success(), "{copy:?}");
        assert_eq!(copy.stdout, parent.stdout);
    }
    assert_eq!(requests.lock().unwrap().len(), 3);

    let fork = || {
        let mut cmd = cli(&[
            "replay",
            "1",
            "--prompt",
            "direct.md",
            "--until-after",
            "Second",
        ]);
        cmd.env("RUNPOD_API_KEY", "dummy-rotated");
        cmd
    };
    // Check that the same broken vault really does block live preparation.
    let blocked = direct_output(
        fork()
            .env("RUNVIL_CREDENTIALS_DIR", broken.path())
            .args(["--error-format", "json"]),
    )
    .await;
    assert!(!blocked.status.success());
    let diagnostic: Value = serde_json::from_slice(&blocked.stderr).unwrap();
    assert_eq!(diagnostic["code"], "auth.store_error", "{diagnostic}");
    assert_eq!(requests.lock().unwrap().len(), 3);

    let child = direct_output(&mut fork()).await;
    assert!(child.status.success(), "{child:?}");
    assert_eq!(child.stdout, b"answer-4\n");
    {
        let log = requests.lock().unwrap();
        assert_eq!(log.len(), 4);
        assert_direct_chat(&log[3], "dummy-rotated", "edited:answer-1:answer-2");
    }

    let changed = format!("http://{}/other/v1", server.addr());
    let refused = direct_output(fork().env("RUNPOD_BASE_URL", changed)).await;
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("deployment changed"),
        "{refused:?}"
    );
    fs::write(&prompt, edited.replace("second:", "diverged:")).unwrap();
    let diverged = direct_output(&mut fork()).await;
    assert!(!diverged.status.success());
    assert!(
        String::from_utf8_lossy(&diverged.stderr).contains("replay diverged at record"),
        "{diverged:?}"
    );
    assert_eq!(requests.lock().unwrap().len(), 4);
}
