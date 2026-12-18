use std::env;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};

static TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

#[test]
fn check_broken_lua_prompt_reports_location_fix_and_json_format() {
    let dir = temp_dir("broken-lua");
    let prompt = dir.join("broken.md");
    fs::write(
        &prompt,
        "---\nname: broken\ndescription: Broken lua\nrunvil: 0\n---\n\n## Validate\n\n```lua\nif x == then return end\n```\n",
    )
    .unwrap();

    let text_out = bin().arg(&prompt).arg("--check").output().unwrap();
    assert_eq!(text_out.status.code(), Some(2));
    assert_eq!(String::from_utf8(text_out.stdout).unwrap(), "");
    let stderr = String::from_utf8(text_out.stderr).unwrap();
    assert!(stderr.contains("error[lua.compile]:"), "{stderr}");
    assert!(stderr.contains("--> "), "{stderr}");
    assert!(stderr.contains("= fix:"), "{stderr}");

    let json_out = bin()
        .arg(&prompt)
        .arg("--check")
        .arg("--error-format")
        .arg("json")
        .output()
        .unwrap();
    assert_eq!(json_out.status.code(), Some(2));
    assert_eq!(String::from_utf8(json_out.stdout).unwrap(), "");
    let diag = serde_json::from_str::<Value>(&String::from_utf8(json_out.stderr).unwrap()).unwrap();
    assert_eq!(diag["code"], json!("lua.compile"));
    assert_eq!(diag["file"], json!(prompt.to_string_lossy()));
    assert!(diag["line"].as_u64().unwrap() >= 1);
    assert!(diag["column"].as_u64().unwrap() >= 1);
    assert!(!diag["fix"].as_str().unwrap().is_empty());

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn check_and_run_multi_file_includes_and_missing_include_diagnostic() {
    let dir = temp_dir("includes");
    let entry_dir = dir.join("entry");
    let shared_dir = dir.join("shared");
    fs::create_dir_all(&entry_dir).unwrap();
    fs::create_dir_all(&shared_dir).unwrap();

    let main = entry_dir.join("main.md");
    fs::write(
        &main,
        "---\nname: main\ndescription: Main\nrunvil: 0\nprompts: [worker.md]\n---\n\n## Run\n\n```lua\nreturn execute('worker.md', { text = args.text })\n```\n",
    )
    .unwrap();

    let missing = bin()
        .arg(&main)
        .arg("--check")
        .arg("--error-format")
        .arg("json")
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(2));
    let missing_diag =
        serde_json::from_str::<Value>(&String::from_utf8(missing.stderr).unwrap()).unwrap();
    assert_eq!(missing_diag["code"], json!("prompt.missing_include"));
    assert!(missing_diag["facts"]["searched"].is_string());

    fs::write(
        shared_dir.join("worker.md"),
        "---\nname: worker\ndescription: Worker\nrunvil: 0\n---\n\n## Answer\n\n```lua\nreturn 'Hello ' .. args.text\n```\n",
    )
    .unwrap();

    let ok_check = bin()
        .arg(&main)
        .arg("--include-dir")
        .arg(&shared_dir)
        .arg("--check")
        .output()
        .unwrap();
    assert_eq!(ok_check.status.code(), Some(0));
    assert_eq!(String::from_utf8(ok_check.stdout).unwrap(), "");
    assert_eq!(
        String::from_utf8(ok_check.stderr).unwrap().trim(),
        "ok: main.md (1 included prompt, 4 plugins loaded)"
    );

    let ok_run = bin()
        .arg(&main)
        .arg("--include-dir")
        .arg(&shared_dir)
        .arg("--input")
        .arg("Alphabet Inc.")
        .arg("--offline")
        .output()
        .unwrap();
    assert_eq!(ok_run.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(ok_run.stdout).unwrap(),
        "Hello Alphabet Inc.\n"
    );
    assert_eq!(String::from_utf8(ok_run.stderr).unwrap(), "");

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn supports_stdin_json_atomic_output_and_redacted_trace() {
    let dir = temp_dir("stdin-trace");
    let prompt = dir.join("echo.md");
    fs::write(
        &prompt,
        "---\nname: echo\ndescription: Echo\nrunvil: 0\nargs:\n  type: object\n  properties:\n    company: { type: string }\n    note: { type: string }\n  required: [company, note]\n---\n\n## Run\n\n```lua\nlog('checking ' .. args.note)\nreturn '# ' .. args.company\n```\n",
    )
    .unwrap();

    let trace_path = dir.join("trace.jsonl");
    let output_path = dir.join("report.md");
    let dummy_secret = "sk-live-secret-token-999988887777";

    let mut child = bin()
        .arg(&prompt)
        .arg("--input-file")
        .arg("-")
        .arg("-o")
        .arg(&output_path)
        .arg("--trace")
        .arg(&trace_path)
        .arg("--offline")
        .env("RUNVIL_GATEWAY_API_KEY", dummy_secret)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(
            format!(r#"{{"company":"Alphabet Inc.","note":"Bearer {dummy_secret}"}}"#).as_bytes(),
        )
        .unwrap();

    let result = child.wait_with_output().unwrap();
    assert_eq!(result.status.code(), Some(0));
    assert_eq!(String::from_utf8(result.stdout).unwrap(), "");
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert_eq!(stderr, "");
    assert_eq!(fs::read_to_string(&output_path).unwrap(), "# Alphabet Inc.");

    let trace_text = fs::read_to_string(&trace_path).unwrap();
    assert!(!trace_text.contains(dummy_secret), "{trace_text}");
    let records = trace_text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert!(records.iter().any(|r| r["kind"] == json!("run_start")));
    assert!(records.iter().any(|r| r["kind"] == json!("lua_step")));
    assert_eq!(records.last().unwrap()["kind"], json!("run_end"));
    assert_eq!(
        records.last().unwrap()["payload"]["status"],
        json!("succeeded")
    );

    let stderr_trace = bin()
        .arg(&prompt)
        .arg("--input")
        .arg(r#"{"company":"Acme","note":"plain"}"#)
        .arg("--trace")
        .arg("--offline")
        .output()
        .unwrap();
    assert_eq!(stderr_trace.status.code(), Some(0));
    assert_eq!(String::from_utf8(stderr_trace.stdout).unwrap(), "# Acme\n");
    let stderr_lines = String::from_utf8(stderr_trace.stderr)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(stderr_lines.last().unwrap()["kind"], json!("run_end"));

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn plugin_allowlist_and_plugin_load_failures_enforce_exit_codes() {
    let dir = temp_dir("plugins");
    let empty_plugins = dir.join("empty-plugins");
    fs::create_dir_all(&empty_plugins).unwrap();

    let bash_prompt = dir.join("uses_bash.md");
    fs::write(
        &bash_prompt,
        "---\nname: uses_bash\ndescription: Uses bash\nrunvil: 0\nuses: [bash]\n---\n\n## Run\n\n```lua\nreturn 'ok'\n```\n",
    )
    .unwrap();

    let isolated = bin()
        .arg(&bash_prompt)
        .arg("--plugins-dir")
        .arg(&empty_plugins)
        .arg("--no-default-plugins")
        .arg("--check")
        .arg("--error-format")
        .arg("json")
        .output()
        .unwrap();
    assert_eq!(isolated.status.code(), Some(2));
    let isolated_diag =
        serde_json::from_str::<Value>(&String::from_utf8(isolated.stderr).unwrap()).unwrap();
    assert_eq!(isolated_diag["code"], json!("prompt.requirements_unmet"));
    assert_eq!(
        isolated_diag["facts"]["installed_packs"],
        json!(["runvil/subagents", "runvil/user"])
    );
    assert_eq!(
        isolated_diag["facts"]["searched_plugin_dirs"],
        json!([dir.to_string_lossy(), empty_plugins.to_string_lossy()])
    );

    let bad_plugin = bin()
        .arg(&bash_prompt)
        .arg("--plugin")
        .arg(dir.join("nonexistent.so"))
        .arg("--check")
        .arg("--error-format")
        .arg("json")
        .output()
        .unwrap();
    assert_eq!(bad_plugin.status.code(), Some(5));
    let bad_diag =
        serde_json::from_str::<Value>(&String::from_utf8(bad_plugin.stderr).unwrap()).unwrap();
    assert_eq!(bad_diag["code"], json!("plugin.load_failed"));

    let prompt_dir_plugin = dir.join(format!("broken.{}", env::consts::DLL_EXTENSION));
    fs::write(&prompt_dir_plugin, b"not a shared library").unwrap();
    let discovered_broken = bin()
        .arg(&bash_prompt)
        .arg("--no-user-plugins")
        .arg("--no-system-plugins")
        .arg("--check")
        .arg("--error-format")
        .arg("json")
        .output()
        .unwrap();
    assert_eq!(discovered_broken.status.code(), Some(5));
    let prompt_dir_diag =
        serde_json::from_str::<Value>(&String::from_utf8(discovered_broken.stderr).unwrap())
            .unwrap();
    assert_eq!(prompt_dir_diag["code"], json!("plugin.load_failed"));

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn gateway_auth_failure_exits_with_code_3_and_redacts_key() {
    let dir = temp_dir("gateway");
    let prompt = dir.join("p.md");
    fs::write(
        &prompt,
        "---\nname: p\ndescription: P\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn 'ok'\n```\n",
    )
    .unwrap();

    let missing_key = bin()
        .arg(&prompt)
        .arg("--gateway-url")
        .arg("https://gateway.example.com/v1")
        .arg("--error-format")
        .arg("json")
        .env_remove("RUNVIL_GATEWAY_API_KEY")
        .output()
        .unwrap();
    assert_eq!(missing_key.status.code(), Some(3));
    let diag =
        serde_json::from_str::<Value>(&String::from_utf8(missing_key.stderr).unwrap()).unwrap();
    assert_eq!(diag["code"], json!("gateway.auth_failed"));

    let dummy_key = "super-secret-cli-key-123456";
    let key_without_url = bin()
        .arg(&prompt)
        .arg("--gateway-key")
        .arg(dummy_key)
        .env_remove("RUNVIL_GATEWAY_URL")
        .env_remove("RUNVIL_GATEWAY_API_KEY")
        .output()
        .unwrap();
    assert_eq!(key_without_url.status.code(), Some(3));
    let stderr = String::from_utf8(key_without_url.stderr).unwrap();
    assert!(!stderr.contains(dummy_key), "{stderr}");

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn timeout_cancels_run_flushes_trace_and_exits_with_code_4() {
    let dir = temp_dir("timeout");
    let prompt = dir.join("slow.md");
    fs::write(
        &prompt,
        "---\nname: slow\ndescription: Sleeps\nrunvil: 0\nuses: [bash]\n---\n\n## Run\n\n```lua\nreturn tools.call('bash/shell', { command = 'sleep 5' })\n```\n",
    )
    .unwrap();
    let trace_path = dir.join("timeout.jsonl");

    let out = bin()
        .arg(&prompt)
        .arg("--offline")
        .arg("--timeout")
        .arg("1")
        .arg("--trace")
        .arg(&trace_path)
        .arg("--error-format")
        .arg("json")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(4));
    let diag = serde_json::from_str::<Value>(&String::from_utf8(out.stderr).unwrap()).unwrap();
    assert_eq!(diag["code"], json!("run.timeout"));

    let trace_text = fs::read_to_string(&trace_path).unwrap();
    let records = trace_text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(records.last().unwrap()["kind"], json!("run_end"));
    assert_eq!(
        records.last().unwrap()["payload"]["status"],
        json!("canceled")
    );

    fs::remove_dir_all(dir).unwrap();
}

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_runvil-agent"))
}

fn temp_dir(label: &str) -> PathBuf {
    let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "runvil-agent-cli-{label}-{}-{id}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}
