//! Exercise Host routing with synthetic credentials and a private environment.

use std::process::Command;

use runvil_journal::ForkPoint;
use tempfile::TempDir;

use super::*;

fn isolated(name: &str, vars: &[(&str, &str)]) -> bool {
    if std::env::var("RUNVIL_TEST_ROUTING").as_deref() == Ok(name) {
        return true;
    }
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("runner::routing_tests::{name}")])
        .env_clear()
        .envs(
            [
                "PATH",
                "SystemRoot",
                "TEMP",
                "TMP",
                "TMPDIR",
                "LD_LIBRARY_PATH",
                "DYLD_FALLBACK_LIBRARY_PATH",
            ]
            .into_iter()
            .filter_map(|key| std::env::var_os(key).map(|value| (key, value))),
        )
        .env("RUNVIL_TEST_ROUTING", name)
        .envs(vars.iter().copied())
        .output()
        .unwrap();
    assert!(
        child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
        "{child:?}"
    );
    false
}

const GATEWAY_URL: (&str, &str) = ("RUNVIL_GATEWAY_URL", "https://gateway.invalid/v1");

#[tokio::test]
async fn environment_gateway_url_uses_configured_key() {
    if isolated(
        "environment_gateway_url_uses_configured_key",
        &[GATEWAY_URL],
    ) {
        check_gateway_key("stored-test-key").await;
    }
}

#[tokio::test]
async fn environment_gateway_key_overrides_configured_key() {
    if isolated(
        "environment_gateway_key_overrides_configured_key",
        &[GATEWAY_URL, ("RUNVIL_GATEWAY_API_KEY", "env-test-key")],
    ) {
        check_gateway_key("env-test-key").await;
    }
}

async fn check_gateway_key(default_key: &str) {
    let store = runvil_keys::KeyStore::in_memory();
    store.set("gateway", "stored-test-key").unwrap();
    for (explicit, expected) in [
        (None, default_key),
        (Some("explicit-test-key"), "explicit-test-key"),
    ] {
        let mut request = RunRequest::default();
        request.model.gateway_key = explicit.map(str::to_owned);
        request.resolve_credentials(&store, false).unwrap();
        // A fresh redactor only learns the key the broker actually selected.
        let mut redactor = Redactor::default();
        broker::gateway_broker(&request.model, None, &mut redactor)
            .await
            .unwrap();
        assert_eq!(redactor.redact_str(expected), "[REDACTED]");
    }
    let mut request = RunRequest::default();
    request.resolve_credentials(&store, true).unwrap();
    assert!(request.model.gateway_key.is_none());
}

#[test]
fn direct_search_captures_the_environment_before_stored_brave_settings() {
    let root = "https://env.invalid/private-search";
    if !isolated(
        "direct_search_captures_the_environment_before_stored_brave_settings",
        &[
            ("BRAVE_API_KEY", "env-brave-key"),
            ("BRAVE_SEARCH_BASE_URL", root),
        ],
    ) {
        return;
    }
    let store = runvil_keys::KeyStore::in_memory();
    store.set("brave", "saved-brave-key").unwrap();
    store
        .set_base_url("brave", Some("https://saved.invalid"))
        .unwrap();
    for (no_keyring, explicit, expected) in [
        (false, None, "env-brave-key"),
        (true, None, "env-brave-key"),
        (false, Some("explicit-brave-key"), "explicit-brave-key"),
    ] {
        let mut request = RunRequest::default();
        request.model.brave_key = explicit.map(str::to_owned);
        request.resolve_credentials(&store, no_keyring).unwrap();
        let mut redactor = Redactor::default();
        let resource = broker::direct_search(&request.model, None, &mut redactor)
            .unwrap()
            .unwrap();
        let entry = serde_json::to_value(resource).unwrap();
        assert_eq!(entry["api_key"], expected);
        assert_eq!(entry["base_url"], root);
        assert_eq!(redactor.redact_str(expected), "[REDACTED]");
    }
}

#[tokio::test]
async fn pinned_replay_validates_search_rps_without_credentials() {
    if !isolated(
        "pinned_replay_validates_search_rps_without_credentials",
        &[("RUNVIL_SEARCH_RPS", "invalid")],
    ) {
        return;
    }
    let dir = TempDir::new().unwrap();
    let prompt = dir.path().join("local.md");
    std::fs::write(
        &prompt,
        "---\nname: local\ndescription: Local\nrunvil: 0\n---\n\n## Run\n\n```lua\nreturn 'ok'\n```\n",
    )
    .unwrap();
    let path = dir.path().join("runs.db");
    let mut request = RunRequest::default();
    request.plugins.no_default = true;
    request.prompt = Some(prompt.clone());
    request.journal.journal = Some(path.clone());
    request.model.offline = true;
    request.model.search_rps = Some(2.0);
    let RunOutcome::Completed {
        run_id: Some(parent_run_id),
        ..
    } = execute(request.clone()).await.unwrap()
    else {
        panic!("expected recorded completion");
    };

    // A regular file cannot be opened as a vault directory.
    let runtime = SharedRuntime::new().with_run_credentials(false, Some(prompt));
    request.prompt = None;
    request.model.offline = false;
    request.journal.replay = Some(ReplaySpec {
        parent_run_id,
        fork_point: ForkPoint::PauseOrEnd,
    });
    for bad in [0.0, f64::NAN, 1e300] {
        request.model.search_rps = Some(bad);
        let failure = runtime.execute(request.clone()).await.unwrap_err();
        assert_eq!(
            failure.error().unwrap().facts[&ErrorFact::Reason],
            "cli_search_rps"
        );
    }
    for (rate, expected) in [(None, 2.0), (Some(0.5), 0.5)] {
        request.model.search_rps = rate;
        let RunOutcome::Completed {
            run_id: Some(id), ..
        } = runtime.execute(request.clone()).await.unwrap()
        else {
            panic!("expected replay");
        };
        let journal = Journal::open_existing(&path).await.unwrap().unwrap();
        let manifest = journal.manifest(id).await.unwrap().unwrap();
        let activation = &manifest["agent"]["activation"];
        assert_eq!(activation["catalog"], "recorded");
        assert_eq!(activation["search_rps"], expected);
    }
}
