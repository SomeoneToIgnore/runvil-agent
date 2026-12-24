//! End-to-end integration tests for `agent-mcp`: protocol negotiation, harness
//! quirk hardening, tool schema audit, multi-hour background jobs, disconnect
//! survival, explicit cancel, windowed journal forensics, and 5-way concurrent
//! rate-limit + Brave Search multiplexing.

#![expect(
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "end-to-end integration test scenarios and fixture assertions"
)]

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener as StdTcpListener, TcpStream as StdTcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use agent_mcp::{ServeOptions, ServerHandle, start_server};
use serde_json::{Value, json};
use tempfile::TempDir;

struct MockHttp {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockHttp {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(StdTcpStream) + Send + Sync + 'static,
    {
        let listener = StdTcpListener::bind("127.0.0.1:0").expect("bind mock");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let handler = Arc::new(handler);
        let handle = thread::spawn(move || {
            while !stop_c.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                        let h = Arc::clone(&handler);
                        thread::spawn(move || h(stream));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = StdTcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn read_req(stream: &mut StdTcpStream) -> Option<String> {
    let mut buf = Vec::new();
    let mut tmp = [0_u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let content_len: usize = head
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_len {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn http_ok(content_type: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn loopback_client() -> reqwest::Client {
    reqwest::Client::builder()
        .tcp_nodelay(true)
        .no_proxy()
        .build()
        .expect("client")
}

async fn post_rpc(
    client: &reqwest::Client,
    url: &str,
    sid: Option<&str>,
    body: &Value,
) -> (reqwest::StatusCode, Option<String>, String) {
    let mut req = client
        .post(url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .json(body);
    if let Some(s) = sid {
        req = req.header("mcp-session-id", s);
    }
    let resp = req.send().await.expect("send rpc");
    let status = resp.status();
    let new_sid = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let text = resp.text().await.expect("body");
    (status, new_sid, text)
}

async fn init_session(client: &reqwest::Client, handle: &ServerHandle) -> (String, Value) {
    let (st, sid, raw) = post_rpc(
        client,
        &handle.mcp_url(),
        None,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "clientInfo": { "name": "test-harness", "version": "1.0" }
            }
        }),
    )
    .await;
    assert_eq!(st.as_u16(), 200);
    let val: Value = serde_json::from_str(&raw).expect("init json");
    (sid.expect("mcp-session-id"), val)
}

async fn call_tool(
    client: &reqwest::Client,
    handle: &ServerHandle,
    sid: &str,
    id: u32,
    name: &str,
    arguments: Value,
) -> Value {
    let (st, _, raw) = post_rpc(
        client,
        &handle.mcp_url(),
        Some(sid),
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        }),
    )
    .await;
    assert_eq!(st.as_u16(), 200);
    serde_json::from_str(&raw).expect("tool json")
}

#[tokio::test]
async fn protocol_negotiation_and_http_harness_quirks() {
    let temp = TempDir::new().expect("tempdir");
    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: true,
        run_dir: Some(temp.path().to_path_buf()),
        publish_daemon_file: true,
        ..ServeOptions::default()
    })
    .await
    .expect("start");
    let client = loopback_client();

    let health: Value = client
        .get(format!("{}/health", handle.base_url()))
        .send()
        .await
        .expect("health")
        .json()
        .await
        .expect("json");
    assert_eq!(health["status"], "ok");
    assert_eq!(health["active_jobs"], 0);

    for path in ["/mcp", "/mcp/"] {
        let resp = client
            .get(format!("{}{path}", handle.base_url()))
            .send()
            .await
            .expect("get mcp");
        assert_eq!(resp.status().as_u16(), 405);
        assert_eq!(
            resp.headers().get("allow").and_then(|v| v.to_str().ok()),
            Some("POST, DELETE")
        );
        assert!(resp.text().await.expect("body").is_empty());
    }

    let evil = client
        .post(handle.mcp_url())
        .header("origin", "https://evil.example.com")
        .header("content-type", "application/json")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
        .send()
        .await
        .expect("evil");
    assert_eq!(evil.status().as_u16(), 403);

    let (_, _, raw) = post_rpc(
        &client,
        &handle.mcp_url(),
        None,
        &json!({"jsonrpc": "2.0", "id": "disc-9", "method": "server/discover"}),
    )
    .await;
    let disc: Value = serde_json::from_str(&raw).expect("disc");
    assert_eq!(disc["id"], "disc-9");
    assert_eq!(disc["error"]["code"], -32601);

    let (st, sid, raw) = post_rpc(
        &client,
        &format!("{}/mcp/", handle.base_url()),
        None,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "initialize",
            "params": { "protocolVersion": "2026-07-28" }
        }),
    )
    .await;
    assert_eq!(st.as_u16(), 200);
    let sid = sid.expect("sid");
    let init: Value = serde_json::from_str(&raw).expect("init");
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    assert!(init["result"]["instructions"].as_str().expect("i").len() < 1_500);

    let sse_only = client
        .post(handle.mcp_url())
        .header("content-type", "application/json")
        .header("accept", "text/event-stream")
        .header("mcp-session-id", &sid)
        .json(&json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}))
        .send()
        .await
        .expect("sse");
    assert_eq!(sse_only.status().as_u16(), 200);
    assert_eq!(
        sse_only
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/event-stream")
    );
    assert!(sse_only.text().await.expect("t").contains("\"id\":3"));

    let bad = client
        .post(handle.mcp_url())
        .header("content-type", "application/json")
        .header("mcp-protocol-version", "1999-01-01")
        .json(&json!({"jsonrpc": "2.0", "id": 4, "method": "ping"}))
        .send()
        .await
        .expect("bad");
    assert_eq!(bad.status().as_u16(), 400);

    let (st, _, body) = post_rpc(
        &client,
        &handle.mcp_url(),
        Some(&sid),
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .await;
    assert_eq!(st.as_u16(), 202);
    assert!(body.is_empty());

    handle.shutdown().await;
}

#[tokio::test]
async fn tool_schemas_are_sorted_flat_annotated_and_resources_render() {
    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: true,
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start");
    let client = loopback_client();
    let (sid, _) = init_session(&client, &handle).await;

    let (_, _, raw) = post_rpc(
        &client,
        &handle.mcp_url(),
        Some(&sid),
        &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    )
    .await;
    let tools_val: Value = serde_json::from_str(&raw).expect("tools");
    let tools = tools_val["result"]["tools"].as_array().expect("arr");
    assert_eq!(tools.len(), 9);
    let names: Vec<&str> = tools
        .iter()
        .map(|t| t["name"].as_str().expect("n"))
        .collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(names, sorted);
    for t in tools {
        let s = serde_json::to_string(&t["inputSchema"]).expect("schema");
        assert!(s.len() < 5_000, "{} schema >= 5KB", t["name"]);
        for bad in ["$defs", "$ref", "anyOf", "oneOf", "$schema"] {
            assert!(!s.contains(bad), "{} contains {bad}", t["name"]);
        }
        let ann = &t["annotations"];
        assert!(ann["readOnlyHint"].is_boolean());
        assert!(ann["destructiveHint"].is_boolean());
        assert!(ann["idempotentHint"].is_boolean());
        assert!(ann["openWorldHint"].is_boolean());
    }

    let (_, _, raw) = post_rpc(
        &client,
        &handle.mcp_url(),
        Some(&sid),
        &json!({"jsonrpc": "2.0", "id": 3, "method": "resources/list"}),
    )
    .await;
    let list: Value = serde_json::from_str(&raw).expect("res");
    assert_eq!(list["result"]["resources"].as_array().expect("a").len(), 3);

    let (_, _, raw) = post_rpc(
        &client,
        &handle.mcp_url(),
        Some(&sid),
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "resources/read",
            "params": { "uri": "runvil://docs/cli" }
        }),
    )
    .await;
    let doc: Value = serde_json::from_str(&raw).expect("doc");
    assert!(
        doc["result"]["contents"][0]["text"]
            .as_str()
            .expect("t")
            .contains("# `runvil/cli`")
    );

    handle.shutdown().await;
}

#[tokio::test]
async fn background_job_survives_disconnect_emits_no_journal_note_and_cancels() {
    let temp = TempDir::new().expect("tempdir");
    let slow = temp.path().join("slow.md");
    std::fs::write(
        &slow,
        "---\nname: slow\ndescription: Slow\nrunvil: 0\n---\n\n\
         ## Wait\n\n```lua\n\
         local h = tasks.spawn('../Park')\n\
         tasks.join({ h }, { timeout = 0.35 })\n\
         tasks.cancel(h)\n\
         return 'DONE_SLOW'\n\
         ```\n\n\
         ## Park\n\n```lua\n\
         tasks.receive()\n\
         ```\n",
    )
    .expect("w");
    let cancel_me = temp.path().join("cancel.md");
    std::fs::write(
        &cancel_me,
        "---\nname: cancel_me\ndescription: Cancel\nrunvil: 0\n---\n\n\
         ## Wait\n\n```lua\n\
         tasks.receive()\n\
         return 'NEVER'\n\
         ```\n",
    )
    .expect("w");

    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: true,
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start");
    let client = loopback_client();
    let (sid, _) = init_session(&client, &handle).await;

    let run = call_tool(
        &client,
        &handle,
        &sid,
        2,
        "runvil_run",
        json!({ "prompt": slow.to_string_lossy(), "offline": true, "wait_seconds": 0 }),
    )
    .await;
    let sc = &run["result"]["structuredContent"];
    assert_eq!(sc["status"], "running");
    let job_id = sc["job_id"].as_str().expect("job_id").to_owned();
    assert!(
        sc["note"]
            .as_str()
            .expect("note")
            .contains("Started without a journal")
    );

    let del = client
        .delete(handle.mcp_url())
        .header("mcp-session-id", &sid)
        .send()
        .await
        .expect("del");
    assert_eq!(del.status().as_u16(), 204);

    let (sid2, _) = init_session(&client, &handle).await;
    let done = call_tool(
        &client,
        &handle,
        &sid2,
        10,
        "runvil_inspect",
        json!({ "job_id": job_id, "wait_seconds": 5 }),
    )
    .await;
    assert_eq!(
        done["result"]["structuredContent"]["status"], "completed",
        "{done}"
    );
    assert_eq!(done["result"]["structuredContent"]["output"], "DONE_SLOW");

    let long = call_tool(
        &client,
        &handle,
        &sid2,
        11,
        "runvil_run",
        json!({ "prompt": cancel_me.to_string_lossy(), "offline": true, "wait_seconds": 0 }),
    )
    .await;
    let cid = long["result"]["structuredContent"]["job_id"]
        .as_str()
        .expect("cid")
        .to_owned();
    let t0 = Instant::now();
    let _ = call_tool(
        &client,
        &handle,
        &sid2,
        12,
        "runvil_cancel",
        json!({ "job_id": cid }),
    )
    .await;
    let canceled = call_tool(
        &client,
        &handle,
        &sid2,
        13,
        "runvil_inspect",
        json!({ "job_id": cid, "wait_seconds": 5 }),
    )
    .await;
    assert!(t0.elapsed() < Duration::from_secs(3));
    assert_eq!(canceled["result"]["isError"], true);
    assert!(
        canceled["result"]["content"][0]["text"]
            .as_str()
            .expect("t")
            .contains("run.canceled")
    );

    handle.shutdown().await;
}

const ORIGINAL_KEY: &str = "sk-shared-key-12345";
const ROTATED_KEY: &str = "sk-rotated-key-67890";
const STORED_OPENAI_KEY: &str = "sk-vault-only-12345";

fn assert_job_routes(requests: &[String]) {
    // Match by prompt, not by the order in which concurrent jobs reached the mock.
    let mut expected = BTreeMap::new();
    for (job, default, fast) in [
        ("w0", "m1", "flash"),
        ("w1", "pro", "flash"),
        ("w2", "role", "quick"),
        ("w3", "pro", "small"),
        ("w4", "pro", "flash"),
    ] {
        expected.insert(format!("hi {job}"), ("custom", Some(ORIGINAL_KEY), default));
        expected.insert(format!("fast {job}"), ("custom", Some(ORIGINAL_KEY), fast));
    }
    expected.insert(
        "stored".into(),
        ("openai", Some(STORED_OPENAI_KEY), "probe"),
    );
    expected.insert("environment".into(), ("openai", None, "probe"));
    expected.insert("after".into(), ("custom", Some(ROTATED_KEY), "pro"));
    assert_eq!(requests.len(), expected.len());
    for request in requests {
        let (headers, body) = request.split_once("\r\n\r\n").expect("HTTP request");
        let body: Value = serde_json::from_str(body).expect("chat request");
        let prompt = body["messages"][0]["content"].as_str().expect("prompt");
        let (route, key, model) = expected.remove(prompt).expect("unique job and round");
        assert!(
            headers.starts_with(&format!("POST /{route}/v1/chat/completions ")),
            "{prompt}"
        );
        assert_eq!(body["model"], model, "{prompt}");
        let auth: Vec<_> = headers
            .lines()
            .filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("authorization")
                    .then(|| value.trim())
            })
            .collect();
        assert_eq!(
            auth,
            key.map(|k| format!("Bearer {k}")).as_slice(),
            "{prompt}"
        );
    }
}

// Run just this test in a clean process. Provider and Brave environment
// settings otherwise override the test vault, even with credentials_dir set.
fn run_isolated_jobs() {
    let home = TempDir::new().expect("isolated home");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&requests);
    let llm_mock = MockHttp::start(move |mut stream| {
        let Some(request) = read_req(&mut stream) else {
            return;
        };
        log.lock().expect("log").push(request);
        let sse = "data: {\"id\":\"1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"LLM_OK\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let _ = stream.write_all(&http_ok("text/event-stream", sse));
    });
    let origin = format!("http://{}", llm_mock.addr);
    let child = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "--exact",
            "five_concurrent_runs_share_pacer_and_brave_rps_queue_with_fast_control_plane",
        ])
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
            .filter_map(|k| std::env::var_os(k).map(|v| (k, v))),
        )
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("RUNVIL_TEST_LLM_ORIGIN", &origin)
        .env("OPENAI_BASE_URL", format!("{origin}/openai/v1"))
        .env("NO_PROXY", "*")
        .output()
        .expect("isolated MCP fixture");
    llm_mock.stop();
    assert!(child.status.success(), "{child:?}");
    assert_job_routes(&requests.lock().expect("log"));
}

#[tokio::test]
async fn five_concurrent_runs_share_pacer_and_brave_rps_queue_with_fast_control_plane() {
    let Ok(origin) = std::env::var("RUNVIL_TEST_LLM_ORIGIN") else {
        run_isolated_jobs();
        return;
    };
    let temp = TempDir::new().expect("tempdir");
    let search_times = Arc::new(Mutex::new(Vec::new()));
    let st_c = Arc::clone(&search_times);
    let waiting = Arc::new(tokio::sync::Notify::new());
    let notify = Arc::clone(&waiting);
    let (release, resume) = std::sync::mpsc::channel();
    let resume = Mutex::new(resume);
    let brave_mock = MockHttp::start(move |mut stream| {
        if read_req(&mut stream).is_none() {
            return;
        }
        let fifth = {
            let mut times = st_c.lock().expect("lock");
            times.push(Instant::now());
            times.len() == 5
        };
        if fifth {
            notify.notify_one();
            resume
                .lock()
                .expect("gate")
                .recv_timeout(Duration::from_secs(20))
                .expect("release search");
        }
        let body = r#"{"web":{"results":[{"title":"Runvil","url":"https://example.com/r","description":"ok"}]}}"#;
        let _ = stream.write_all(&http_ok("application/json", body));
    });

    let creds_dir = temp.path().join("creds");
    let store = agent_auth::CredentialStore::open_vault_only(creds_dir.clone());
    let configure = |key: &str| {
        store
            .upsert_custom_endpoint(
                "mock-ep",
                "Mock Ep",
                &format!("{origin}/custom/v1"),
                agent_auth::CustomDialect::OpenAi,
                Some(key),
            )
            .expect("ep");
    };
    configure(ORIGINAL_KEY);
    store
        .set_role("default", Some("mock-ep/pro"))
        .expect("default");
    store.set_role("fast", Some("mock-ep/flash")).expect("fast");
    store.set("openai", STORED_OPENAI_KEY).expect("stored key");
    store.set("brave", "BSA-shared-brave-key").expect("brave");
    store
        .set_base_url("brave", Some(&format!("http://{}", brave_mock.addr)))
        .expect("url");

    let prompt = temp.path().join("concurrent.md");
    std::fs::write(
        &prompt,
        "---\nname: conc\ndescription: Concurrent\nrunvil: 0\nuses: [web]\n---\n\n\
         ## Go\n\n```lua\n\
         local reply = models.infer(models.get('default'), 'hi ' .. tostring(args.text))\n\
         local raw = tools.call('web/search', { query = 'runvil ' .. tostring(args.text), count = 1 })\n\
         local hits = json.decode(raw)\n\
         assert(models.infer(models.get('fast'), 'fast ' .. tostring(args.text)) == 'LLM_OK')\n\
         return reply .. '+' .. tostring(hits.results[1].title)\n\
         ```\n",
    )
    .expect("write");

    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: false,
        search_rps: Some(5.0),
        credentials_dir: Some(creds_dir),
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start");
    let client = loopback_client();
    let (sid, _) = init_session(&client, &handle).await;

    let mut set = tokio::task::JoinSet::new();
    let jobs = [
        json!({"model": "mock-ep/m1"}),
        json!({}),
        json!({"model": "mock-ep/m2", "roles": {"default":"mock-ep/role", "fast":"mock-ep/quick"}}),
        json!({"roles": {"fast":"mock-ep/small"}}),
        json!({}),
    ];
    for (idx, mut arguments) in jobs.into_iter().enumerate() {
        let c = client.clone();
        let url = handle.mcp_url();
        let s = sid.clone();
        arguments["prompt"] = json!(prompt);
        arguments["input"] = json!(format!("w{idx}"));
        arguments["wait_seconds"] = json!(30);
        set.spawn(async move {
            let (_, _, raw) = post_rpc(
                &c,
                &url,
                Some(&s),
                &json!({
                    "jsonrpc": "2.0",
                    "id": 100 + idx,
                    "method": "tools/call",
                    "params": { "name": "runvil_run", "arguments": arguments }
                }),
            )
            .await;
            serde_json::from_str::<Value>(&raw).expect("json")
        });
    }

    // Every job has made its first model call. Hold the fifth search so the
    // control plane must respond while a job is blocked between model rounds.
    tokio::time::timeout(Duration::from_secs(20), waiting.notified())
        .await
        .expect("fifth search");
    let (status, _, raw) = tokio::time::timeout(
        Duration::from_secs(5),
        post_rpc(
            &client,
            &handle.mcp_url(),
            Some(&sid),
            &json!({"jsonrpc": "2.0", "id": 999, "method": "tools/list"}),
        ),
    )
    .await
    .expect("control plane blocked");
    assert_eq!(status.as_u16(), 200);
    assert!(serde_json::from_str::<Value>(&raw).expect("list")["result"]["tools"].is_array());
    configure(ROTATED_KEY);
    release.send(()).expect("release search");

    while let Some(joined) = set.join_next().await {
        let val = joined.expect("join");
        assert_eq!(
            val["result"]["structuredContent"]["status"], "completed",
            "{val}"
        );
        assert_eq!(
            val["result"]["structuredContent"]["output"],
            "LLM_OK+Runvil"
        );
    }

    let times = search_times.lock().expect("lock").clone();
    assert_eq!(times.len(), 5);
    let span = times
        .last()
        .expect("last")
        .saturating_duration_since(*times.first().expect("first"));
    assert!(
        span >= Duration::from_millis(700),
        "expected shared 5 RPS Brave spacing (>=700ms across 5 calls), got {span:?}"
    );

    // The environment-only job must inherit neither the vault key nor its
    // fast role. The following default job must see the rotated key.
    std::fs::write(
        &prompt,
        "---\nname: probe\ndescription: Probe\nrunvil: 0\n---\n\n\
         ## Go\n\n```lua\n\
         local role = args.text == 'environment' and 'fast' or 'default'\n\
         return models.infer(models.get(role), args.text)\n\
         ```\n",
    )
    .expect("probe");
    for (id, mut args) in [
        (200, json!({"input":"stored", "model":"openai/probe"})),
        (
            201,
            json!({"input":"environment", "model":"openai/probe", "no_keyring":true}),
        ),
        (202, json!({"input":"after"})),
    ] {
        args["prompt"] = json!(prompt);
        args["wait_seconds"] = json!(30);
        let value = call_tool(&client, &handle, &sid, id, "runvil_run", args).await;
        assert_eq!(
            value["result"]["structuredContent"]["output"], "LLM_OK",
            "{value}"
        );
    }

    handle.shutdown().await;
    brave_mock.stop();
}

#[tokio::test]
async fn check_prompt_versions_rejects_invalid_links() {
    let temp = TempDir::new().expect("tempdir");
    let prompt = temp.path().join("main.md");
    std::fs::write(
        &prompt,
        "---\nname: main\ndescription: Main\nrunvil: 0\nprompts: [note.md]\n---\n\n## Run\n\nHello.\n",
    )
    .expect("write entry");
    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: true,
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start");
    let client = loopback_client();
    let (sid, _) = init_session(&client, &handle).await;
    for (id, version, code) in [
        (2, "", "prompt.structure_invalid"),
        (3, "runvil: 1\n", "prompt.unsupported_version"),
    ] {
        std::fs::write(
            temp.path().join("note.md"),
            format!("---\nname: footer\ndescription: Footer\n{version}---\n\n## Run\n\nHello.\n"),
        )
        .expect("write link");
        let check = call_tool(
            &client,
            &handle,
            &sid,
            id,
            "runvil_check",
            json!({ "prompt": prompt }),
        )
        .await;
        assert_eq!(check["result"]["isError"], true, "{check}");
        let diagnostic = &check["result"]["structuredContent"]["diagnostic"];
        assert_eq!(diagnostic["code"], code);
        assert_eq!(diagnostic["facts"]["name"], "footer");
    }
    handle.shutdown().await;
}

#[tokio::test]
async fn failed_journaled_run_forensics_windowed_events_store_read_and_replay() {
    let temp = TempDir::new().expect("tempdir");
    let prompt = temp.path().join("pipeline.md");
    let journal = temp.path().join("pipe.db");
    std::fs::write(
        &prompt,
        "---\nname: pipe\ndescription: Pipeline\nrunvil: 0\n---\n\n\
         ## Step1\n\n```lua\nstore.write('artifact.md', 'saved_stage_1')\n```\n\n\
         ## Step2\n\n```lua\nerror('broken_stage_2')\n```\n",
    )
    .expect("w");

    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: true,
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start");
    let client = loopback_client();
    let (sid, _) = init_session(&client, &handle).await;

    let failed = call_tool(
        &client,
        &handle,
        &sid,
        2,
        "runvil_run",
        json!({
            "prompt": prompt.to_string_lossy(),
            "journal": journal.to_string_lossy(),
            "offline": true,
            "wait_seconds": 10
        }),
    )
    .await;
    assert_eq!(failed["result"]["isError"], true);

    let summary = call_tool(
        &client,
        &handle,
        &sid,
        3,
        "runvil_inspect",
        json!({
            "run_id": 1,
            "journal": journal.to_string_lossy(),
            "read_store": "artifact.md"
        }),
    )
    .await;
    let sc = &summary["result"]["structuredContent"];
    assert_eq!(sc["failure"]["failing_section"], "Step2");
    assert!(
        sc["failure"]["replay_hint"]
            .as_str()
            .expect("h")
            .contains("until_before=\"Step2\"")
    );
    assert_eq!(sc["store_file"]["text"], "saved_stage_1");

    let ev = call_tool(
        &client,
        &handle,
        &sid,
        4,
        "runvil_inspect",
        json!({
            "run_id": 1,
            "journal": journal.to_string_lossy(),
            "view": "events",
            "tail": 3
        }),
    )
    .await;
    assert_eq!(ev["result"]["structuredContent"]["events"]["returned"], 3);

    std::fs::write(
        &prompt,
        "---\nname: pipe\ndescription: Pipeline\nrunvil: 0\n---\n\n\
         ## Step1\n\n```lua\nstore.write('artifact.md', 'saved_stage_1')\n```\n\n\
         ## Step2\n\n```lua\nreturn 'REPLAYED:' .. store.read('artifact.md')\n```\n",
    )
    .expect("w");

    let chk = call_tool(
        &client,
        &handle,
        &sid,
        5,
        "runvil_check",
        json!({ "prompt": prompt.to_string_lossy() }),
    )
    .await;
    assert_eq!(chk["result"]["structuredContent"]["ok"], true);

    let rep = call_tool(
        &client,
        &handle,
        &sid,
        6,
        "runvil_replay",
        json!({
            "run_id": 1,
            "prompt": prompt.to_string_lossy(),
            "journal": journal.to_string_lossy(),
            "until_before": "Step2",
            "offline": true,
            "wait_seconds": 10
        }),
    )
    .await;
    assert_eq!(rep["result"]["structuredContent"]["status"], "completed");
    assert_eq!(
        rep["result"]["structuredContent"]["output"],
        "REPLAYED:saved_stage_1"
    );

    std::fs::rename(&prompt, temp.path().join("moved.md")).unwrap();
    let archived = call_tool(
        &client,
        &handle,
        &sid,
        7,
        "runvil_replay",
        json!({
            "run_id": 2,
            "journal": journal.to_string_lossy(),
            "workdir": temp.path().join("missing"),
            "wait_seconds": 10
        }),
    )
    .await;
    assert_eq!(
        archived["result"]["structuredContent"]["output"], "REPLAYED:saved_stage_1",
        "{archived}"
    );

    handle.shutdown().await;
}

#[tokio::test]
async fn sse_progress_notifications_are_monotonic_and_precede_final_response() {
    let temp = TempDir::new().expect("tempdir");
    let prompt = temp.path().join("prog.md");
    std::fs::write(
        &prompt,
        "---\nname: prog\ndescription: Progress\nrunvil: 0\n---\n\n\
         ## One\n\n```lua\nlog('phase-1')\n```\n\n\
         ## Two\n\n```lua\nlog('phase-2')\nreturn 'ALL_DONE'\n```\n",
    )
    .expect("w");

    let handle = start_server(ServeOptions {
        port: 0,
        no_keyring: true,
        publish_daemon_file: false,
        ..ServeOptions::default()
    })
    .await
    .expect("start");
    let client = loopback_client();
    let (sid, _) = init_session(&client, &handle).await;

    let resp = client
        .post(handle.mcp_url())
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-session-id", &sid)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 77,
            "method": "tools/call",
            "params": {
                "name": "runvil_run",
                "_meta": { "progressToken": "pt-77" },
                "arguments": {
                    "prompt": prompt.to_string_lossy(),
                    "offline": true,
                    "wait_seconds": 10
                }
            }
        }))
        .send()
        .await
        .expect("sse call");

    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/event-stream")
    );
    assert_eq!(
        resp.headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-cache")
    );
    assert_eq!(
        resp.headers()
            .get("x-accel-buffering")
            .and_then(|v| v.to_str().ok()),
        Some("no")
    );

    let body = resp.text().await.expect("body");
    let frames: Vec<Value> = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|raw| serde_json::from_str::<Value>(raw).expect("sse json"))
        .collect();
    assert!(!frames.is_empty(), "expected at least final SSE frame");

    let mut saw_final = false;
    let mut last_progress = 0_u64;
    for frame in &frames {
        if frame.get("method").and_then(Value::as_str) == Some("notifications/progress") {
            assert!(
                !saw_final,
                "progress notification arrived AFTER final response!"
            );
            assert_eq!(frame["params"]["progressToken"], "pt-77");
            let p = frame["params"]["progress"].as_u64().expect("u64");
            assert!(p > last_progress, "progress must strictly increase");
            last_progress = p;
        } else {
            assert_eq!(frame["id"], 77);
            assert_eq!(frame["result"]["structuredContent"]["output"], "ALL_DONE");
            saw_final = true;
        }
    }
    assert!(saw_final, "missing final JSON-RPC response frame");

    handle.shutdown().await;
}
