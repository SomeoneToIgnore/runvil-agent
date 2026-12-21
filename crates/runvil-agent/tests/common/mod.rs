//! Shared process runner and loopback `MockHttpServer` fixtures for
//! `runvil-agent` integration tests.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{Value, json};

const HTTP_NOT_FOUND: &[u8] =
    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

pub(crate) fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_runvil-agent"))
}

pub(crate) struct MockHttpServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockHttpServer {
    pub(crate) fn start<F>(handler: F) -> Self
    where
        F: Fn(TcpStream) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_bg.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok(stream) = stream {
                    handler(stream);
                }
            }
        });

        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub(crate) fn stop(self) {
        drop(self);
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

pub(crate) fn http_ok_response(content_type: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    )
    .into_bytes()
}

pub(crate) fn read_http_request(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        let count = stream.read(&mut chunk).ok()?;
        if count == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..count]);
        if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos + 4;
        }
    };

    let header_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let content_length = header_str
        .lines()
        .find_map(|line| {
            let (key, val) = line.split_once(':')?;
            if key.trim().eq_ignore_ascii_case("content-length") {
                val.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);

    while buf.len() < header_end + content_length {
        let count = stream.read(&mut chunk).ok()?;
        if count == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..count]);
    }
    let body_end = buf.len().min(header_end + content_length);
    Some((header_str, buf[header_end..body_end].to_vec()))
}

pub(crate) struct MockBraveServer {
    server: MockHttpServer,
    last: Arc<Mutex<(String, String)>>,
}

impl MockBraveServer {
    pub(crate) fn start() -> Self {
        let last = Arc::new(Mutex::new((String::new(), String::new())));
        let last_bg = Arc::clone(&last);
        let server = MockHttpServer::start(move |mut stream| {
            handle_mock_brave_http(&mut stream, &last_bg);
        });
        Self { server, last }
    }

    pub(crate) fn base_url(&self) -> String {
        format!("http://{}/res/v1", self.server.addr())
    }

    pub(crate) fn last_request(&self) -> (String, String) {
        self.last.lock().unwrap().clone()
    }

    pub(crate) fn stop(self) {
        self.server.stop();
    }
}

fn handle_mock_brave_http(stream: &mut TcpStream, last: &Mutex<(String, String)>) {
    let Some((header_str, _)) = read_http_request(stream) else {
        return;
    };
    let first_line = header_str.lines().next().unwrap_or("");
    let path = first_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("")
        .to_owned();
    let token = header_str
        .lines()
        .find_map(|line| {
            let (key, val) = line.split_once(':')?;
            if key.trim().eq_ignore_ascii_case("x-subscription-token") {
                Some(val.trim().to_owned())
            } else {
                None
            }
        })
        .unwrap_or_default();
    *last.lock().unwrap() = (path, token);

    if first_line.starts_with("GET /res/v1/web/search") {
        let json_body = json!({
            "web": {
                "results": [{
                    "title": "<b>Rust</b> &amp; Lua",
                    "url": "https://docs.example.com/guide?utm_source=ads&fbclid=999&keep=1",
                    "description": "Clean <i>description</i>",
                    "age": "2 days ago",
                    "profile": { "name": "Example Docs" },
                    "extra_snippets": ["Fast <em>embeddable</em> scripting"]
                }]
            }
        })
        .to_string();
        let _ = stream.write_all(&http_ok_response("application/json", &json_body));
        return;
    }

    let _ = stream.write_all(HTTP_NOT_FOUND);
}

pub(crate) struct MockGateway {
    server: MockHttpServer,
    chats: Arc<AtomicUsize>,
    searches: Arc<AtomicUsize>,
}

impl MockGateway {
    pub(crate) fn start() -> Self {
        let chats = Arc::new(AtomicUsize::new(0));
        let searches = Arc::new(AtomicUsize::new(0));
        let chats_bg = Arc::clone(&chats);
        let searches_bg = Arc::clone(&searches);
        let server = MockHttpServer::start(move |mut stream| {
            handle_mock_http(&mut stream, &chats_bg, &searches_bg);
        });
        Self {
            server,
            chats,
            searches,
        }
    }

    pub(crate) fn base_url(&self) -> String {
        format!("http://{}/v1", self.server.addr())
    }

    pub(crate) fn chat_count(&self) -> usize {
        self.chats.load(Ordering::SeqCst)
    }

    pub(crate) fn search_count(&self) -> usize {
        self.searches.load(Ordering::SeqCst)
    }

    pub(crate) fn reset_chat_count(&self) {
        self.chats.store(0, Ordering::SeqCst);
    }

    pub(crate) fn stop(self) {
        self.server.stop();
    }
}

fn handle_mock_http(stream: &mut TcpStream, chats: &AtomicUsize, searches: &AtomicUsize) {
    let Some((header_str, body)) = read_http_request(stream) else {
        return;
    };
    let first_line = header_str.lines().next().unwrap_or("");
    if first_line.starts_with("GET /v1/models") {
        reply_models(stream);
    } else if first_line.starts_with("POST /v1/tools/web_search") {
        reply_web_search(stream, &body, searches);
    } else if first_line.starts_with("POST /v1/chat/completions") {
        reply_chat_completions(stream, &body, chats);
    } else {
        let _ = stream.write_all(HTTP_NOT_FOUND);
    }
}

fn reply_models(stream: &mut TcpStream) {
    let json_body = json!({
        "object": "list",
        "data": [{
            "id": "mock-model",
            "object": "model",
            "kind": "chat",
            "description": "Mock model",
            "context": 32768,
            "thinking": "never"
        }]
    })
    .to_string();
    let _ = stream.write_all(&http_ok_response("application/json", &json_body));
}

fn reply_web_search(stream: &mut TcpStream, body: &[u8], searches: &AtomicUsize) {
    searches.fetch_add(1, Ordering::SeqCst);
    let req_json = serde_json::from_slice::<Value>(body).unwrap_or(Value::Null);
    let query = req_json["query"].as_str().unwrap_or("unknown");
    let json_body = json!({
        "query": query,
        "results": [{
            "title": "Loopback Gateway Result",
            "url": "https://runvil.dev/docs",
            "description": "Keyless loopback search hit"
        }]
    })
    .to_string();
    let _ = stream.write_all(&http_ok_response("application/json", &json_body));
}

fn reply_chat_completions(stream: &mut TcpStream, body: &[u8], chats: &AtomicUsize) {
    let call_num = chats.fetch_add(1, Ordering::SeqCst) + 1;
    let req_json = serde_json::from_slice::<Value>(body).unwrap_or(Value::Null);
    let (last_role, last_text) =
        if let Some([.., last_msg]) = req_json["messages"].as_array().map(Vec::as_slice) {
            (
                last_msg["role"].as_str().unwrap_or(""),
                last_msg["content"].as_str().unwrap_or(""),
            )
        } else {
            ("", "")
        };

    if last_role == "user"
        && let Some(query) = last_text.strip_prefix("need-web-search:")
    {
        let sse = build_tool_call_sse(query);
        let _ = stream.write_all(&http_ok_response("text/event-stream", &sse));
        return;
    }

    let (reply, usage_val) = build_chat_reply(call_num, last_role, last_text);
    let chunk_one = json!({
        "model": "mock-model",
        "choices": [{ "index": 0, "delta": { "content": reply }, "finish_reason": null }]
    });
    let chunk_two = json!({
        "model": "mock-model",
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
        "usage": usage_val
    });
    let sse = format!("data: {chunk_one}\n\ndata: {chunk_two}\n\ndata: [DONE]\n\n");
    let _ = stream.write_all(&http_ok_response("text/event-stream", &sse));
}

fn build_tool_call_sse(query: &str) -> String {
    let args_json = json!({ "query": query }).to_string();
    let chunk_one = json!({
        "model": "mock-model",
        "choices": [{
            "index": 0,
            "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": "call_ws_1",
                    "type": "function",
                    "function": {
                        "name": "web_search",
                        "arguments": args_json
                    }
                }]
            },
            "finish_reason": null
        }]
    });
    let chunk_two = json!({
        "model": "mock-model",
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }]
    });
    format!("data: {chunk_one}\n\ndata: {chunk_two}\n\ndata: [DONE]\n\n")
}

fn build_chat_reply(call_num: usize, last_role: &str, last_text: &str) -> (String, Value) {
    if last_role == "tool" {
        let tool_json = serde_json::from_str::<Value>(last_text).unwrap_or(Value::Null);
        let hit = &tool_json["results"][0];
        let text = format!(
            "summary:{}:{}",
            hit["url"].as_str().unwrap_or(""),
            hit["title"].as_str().unwrap_or("")
        );
        let usage = json!({
            "prompt_tokens": 120,
            "completion_tokens": 30,
            "total_tokens": 150
        });
        return (text, usage);
    }

    if let Some(rest) = last_text.strip_prefix("usage:") {
        let parts = rest.splitn(5, ':').collect::<Vec<_>>();
        if parts.len() == 5 {
            let prompt_tokens = parts[0].parse::<u32>().unwrap_or(100);
            let cached_tokens = parts[1].parse::<u32>().unwrap_or(0);
            let completion_tokens = parts[2].parse::<u32>().unwrap_or(20);
            let reasoning_tokens = parts[3].parse::<u32>().unwrap_or(0);
            let tag = parts[4];
            let mut usage = json!({
                "prompt_tokens": prompt_tokens,
                "completion_tokens": completion_tokens,
                "total_tokens": prompt_tokens + completion_tokens,
            });
            if cached_tokens > 0 {
                usage["prompt_tokens_details"] = json!({ "cached_tokens": cached_tokens });
            }
            if reasoning_tokens > 0 {
                usage["completion_tokens_details"] =
                    json!({ "reasoning_tokens": reasoning_tokens });
            }
            return (format!("llm-{call_num}:{tag}"), usage);
        }
    }

    (
        format!("llm-{call_num}:{last_text}"),
        json!({ "prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120 }),
    )
}
