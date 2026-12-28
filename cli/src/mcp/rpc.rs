// SPDX-FileCopyrightText: 2026 Igarin
// SPDX-License-Identifier: Apache-2.0
//! MCP の取り決め（JSON-RPC）。標準入出力と HTTP（Streamable HTTP）の両方で同じように答える。
//!
//! 版が2つの世代に分かれるので、どちらのクライアントにも答える:
//!   2026-07-28 から   要求ごとに _meta で版を名乗る（つながりの初めのやりとりは無い）。server/discover で版を調べられる
//!   2025-11-25 まで   初めに initialize で版を決める
//! HTTP ではセッションを作らない（どちらの世代でも、要求1つずつに答える）。

use super::jobs::Reporter;
use super::*;
use axum::extract::{Query, State as Axum};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use std::net::SocketAddr;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

/// 要求ごとに版を名乗る世代
const MODERN: &[&str] = &["2026-07-28"];
/// initialize で版を決める世代（新しい順）
const LEGACY: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// 要求の _meta で版を名乗るキー
const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
/// 道具の一覧を、クライアントが覚えておいてよい時間（ミリ秒。動いている間は変わらない）
const LIST_TTL_MS: u64 = 3_600_000;
/// 標準入力が閉じてから、残りの要求に答え終わるのを待つ時間
const FINISH_WAIT: Duration = Duration::from_secs(2);
/// HTTP で受け取る要求の大きさの上限（コメントのファイルの中身を渡せるように）
const BODY_MAX: usize = 32 << 20;

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const HEADER_MISMATCH: i64 = -32020;
const UNSUPPORTED_VERSION: i64 = -32022;

/// 1つの要求への答え（status は HTTP のとき）
struct Answer {
    status: StatusCode,
    body: Value,
}

impl Answer {
    fn error(status: StatusCode, id: &Value, code: i64, message: impl Into<String>) -> Answer {
        let mut body =
            json!({ "jsonrpc": "2.0", "error": { "code": code, "message": message.into() } });
        // 番号が分からない要求（読めなかったものなど）には、番号を付けずに返す
        if !id.is_null() {
            body["id"] = id.clone();
        }
        Answer { status, body }
    }
    fn unsupported(id: &Value, requested: &str) -> Answer {
        let mut a = Answer::error(
            StatusCode::BAD_REQUEST,
            id,
            UNSUPPORTED_VERSION,
            "Unsupported protocol version",
        );
        a.body["error"]["data"] = json!({ "supported": versions(), "requested": requested });
        a
    }
}

fn versions() -> Vec<&'static str> {
    [MODERN, LEGACY].concat()
}

fn server_info() -> Value {
    json!({ "name": "komenagare", "title": "コメナガレ", "version": env!("CARGO_PKG_VERSION") })
}

/// 要求に答える
async fn answer(agent: &Agent, req: &Value, report: &Reporter) -> Answer {
    let id = &req["id"];
    let params = &req["params"];
    let version = params["_meta"][META_VERSION].as_str();
    let Some(method) = req["method"].as_str() else {
        return Answer::error(
            StatusCode::BAD_REQUEST,
            id,
            INVALID_REQUEST,
            "Invalid Request",
        );
    };
    if let Some(v) = version.filter(|v| method != "initialize" && !MODERN.contains(v)) {
        return Answer::unsupported(id, v);
    }
    let modern = version.is_some() || method == "server/discover";
    let mut result = match method {
        "initialize" => {
            let want = params["protocolVersion"].as_str().unwrap_or("");
            let v = LEGACY.iter().find(|v| **v == want).unwrap_or(&LEGACY[0]);
            json!({ "protocolVersion": v, "capabilities": { "tools": {} }, "serverInfo": server_info(), "instructions": tools::INSTRUCTIONS })
        }
        "server/discover" => {
            json!({ "supportedVersions": versions(), "capabilities": { "tools": {} }, "instructions": tools::INSTRUCTIONS,
            "ttlMs": LIST_TTL_MS, "cacheScope": "public" })
        }
        "ping" if !modern => json!({}),
        "tools/list" => {
            let mut r = json!({ "tools": tools::tools() });
            if modern {
                r["ttlMs"] = json!(LIST_TTL_MS);
                r["cacheScope"] = json!("public");
            }
            r
        }
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or("");
            if tools::find(name).is_none() {
                return Answer::error(
                    StatusCode::OK,
                    id,
                    INVALID_PARAMS,
                    format!("Unknown tool: {name}"),
                );
            }
            content(agent.call(name, &params["arguments"], report).await)
        }
        m => {
            let status = if modern {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::OK
            };
            return Answer::error(
                status,
                id,
                METHOD_NOT_FOUND,
                format!("Method not found: {m}"),
            );
        }
    };
    if modern {
        result["resultType"] = json!("complete");
        result["_meta"] = json!({ "io.modelcontextprotocol/serverInfo": server_info() });
    }
    Answer {
        status: StatusCode::OK,
        body: json!({ "jsonrpc": "2.0", "id": id, "result": result }),
    }
}

/// 道具の結果を MCP の形にする
fn content(out: Reply) -> Value {
    let b64 = base64::engine::general_purpose::STANDARD;
    let mut content = vec![];
    if !out.text.is_empty() {
        content.push(json!({ "type": "text", "text": out.text }));
    }
    for m in out.media {
        match m {
            Attached::Jpeg(data) => content.push(
                json!({ "type": "image", "mimeType": "image/jpeg", "data": b64.encode(data) }),
            ),
            Attached::File { path, mime } => {
                let Ok(data) = std::fs::read(&path) else {
                    continue;
                };
                let data = b64.encode(data);
                content.push(if mime.starts_with("audio/") {
                    json!({ "type": "audio", "mimeType": mime, "data": data })
                } else {
                    json!({ "type": "resource", "resource": {
                        "uri": format!("file://{}", path.display()), "mimeType": mime, "blob": data } })
                });
            }
        }
    }
    json!({ "content": content, "isError": out.error })
}

/* ---------- 標準入出力 ---------- */

/// 標準入出力で MCP のサーバーとして動く（標準出力には JSON-RPC だけを書く）
pub async fn serve_stdio(agent: Agent) -> Result<()> {
    serve_lines(agent, tokio::io::stdin(), tokio::io::stdout()).await
}

async fn serve_lines(
    agent: Agent,
    input: impl tokio::io::AsyncRead + Unpin,
    mut stdout: impl tokio::io::AsyncWrite + Unpin + Send + 'static,
) -> Result<()> {
    let (out, mut rx) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        while let Some(m) = rx.recv().await {
            if stdout.write_all(format!("{m}\n").as_bytes()).await.is_err() {
                return;
            }
            let _ = stdout.flush().await;
        }
    });
    // 答えている途中の要求（取り消しの知らせが来たら止める）
    let running: Arc<Mutex<HashMap<String, tokio::task::AbortHandle>>> = Arc::default();
    let mut input = tokio::io::BufReader::new(input);
    let mut line = vec![];
    // 行はバイトのまま読む（文字として読むと、UTF-8 でない行が1つ来ただけで終わってしまう）
    while input.read_until(b'\n', &mut line).await? > 0 {
        let req = serde_json::from_slice::<Value>(&line);
        let blank = line.iter().all(u8::is_ascii_whitespace);
        line.clear();
        let Ok(req) = req else {
            if !blank {
                eprintln!("JSON として読めない行を飛ばしました");
            }
            continue;
        };
        if req["method"] == "notifications/cancelled" {
            let id = req["params"]["requestId"].to_string();
            if let Some(task) = running.lock().unwrap().remove(&id) {
                task.abort();
            }
            continue;
        }
        // id の無いもの（知らせ）と、返事（method の無いもの）には答えない
        if req["id"].is_null() || !req["method"].is_string() {
            continue;
        }
        let (agent, out, run) = (agent.clone(), out.clone(), running.clone());
        let id = req["id"].to_string();
        let key = id.clone();
        // 待つ道具（wait_for_events）の間もほかの呼び出しに答えられるよう、1通ずつ別に動かす
        let mut held = running.lock().unwrap();
        let task = tokio::spawn(async move {
            let report = Reporter::new(&req["params"], &out);
            let a = answer(&agent, &req, &report).await;
            // 取り消されていなければ答える
            if run.lock().unwrap().remove(&key).is_some() {
                let _ = out.send(a.body);
            }
        });
        held.insert(id, task.abort_handle());
    }
    // 入力が閉じたら終わる（答えかけのものは少しだけ待つ）
    let deadline = Instant::now() + FINISH_WAIT;
    while !running.lock().unwrap().is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop(out);
    let left: Vec<_> = running.lock().unwrap().drain().map(|(_, t)| t).collect();
    left.iter().for_each(tokio::task::AbortHandle::abort);
    let _ = tokio::time::timeout(FINISH_WAIT, writer).await;
    Ok(())
}

/* ---------- HTTP（Streamable HTTP） ---------- */

pub struct HttpOptions {
    /// 鍵（Authorization: Bearer か ?k= で渡す）
    pub token: String,
    /// 外から見た URL（--tunnel）
    pub public_url: Option<String>,
}

struct Http {
    agent: Agent,
    opts: HttpOptions,
}

/// HTTP で MCP のサーバーとして動く（/mcp。終わらない）
pub async fn serve_http(
    agent: Agent,
    listener: tokio::net::TcpListener,
    opts: HttpOptions,
) -> Result<()> {
    let app = axum::Router::new()
        // 版の古いクライアントが使う GET（知らせを受け取る）・DELETE（セッションを終える）は、使わないので 405 になる
        .route("/mcp", axum::routing::post(post))
        .layer(axum::extract::DefaultBodyLimit::max(BODY_MAX))
        .with_state(Arc::new(Http { agent, opts }));
    axum::serve(listener, app).await?;
    Ok(())
}

#[derive(serde::Deserialize)]
struct Key {
    k: Option<String>,
}

/// ページから勝手に使われないように、Origin があれば確かめる（このパソコンのページか、同じ URL のもの）
fn origin_ok(headers: &HeaderMap, public_url: Option<&str>) -> bool {
    if crate::server::same_origin(headers, public_url) {
        return true;
    }
    let host = headers
        .get(header::ORIGIN)
        .and_then(|o| o.to_str().ok())
        .and_then(|o| o.split_once("://"))
        .map(|(_, r)| crate::server::host_name(r));
    host.is_some_and(|h| {
        h == "localhost"
            || h.parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    })
}

fn authorized(headers: &HeaderMap, key: Option<&str>, token: &str) -> bool {
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.split_once(' '))
        .filter(|(kind, _)| kind.eq_ignore_ascii_case("bearer"))
        .map(|(_, t)| t.trim());
    [bearer, key]
        .into_iter()
        .flatten()
        .any(|k| crate::server::same_secret(k, token))
}

/// 名前を書いたヘッダーの値（ASCII で書けない値は =?base64?…?= になっている）
fn header_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let v = headers.get(name)?.to_str().ok()?.trim();
    match v
        .strip_prefix("=?base64?")
        .and_then(|v| v.strip_suffix("?="))
    {
        Some(b) => {
            String::from_utf8(base64::engine::general_purpose::STANDARD.decode(b).ok()?).ok()
        }
        None => Some(v.to_string()),
    }
}

/// ヘッダーと本文が合っているか（合わなければ、その答え）
fn check_headers(headers: &HeaderMap, req: &Value) -> Result<(), Box<Answer>> {
    let id = &req["id"];
    let method = req["method"].as_str().unwrap_or("");
    let version = header_value(headers, "mcp-protocol-version");
    let bad = |m: String| {
        Err(Box::new(Answer::error(
            StatusCode::BAD_REQUEST,
            id,
            HEADER_MISMATCH,
            m,
        )))
    };
    let Some(meta) = req["params"]["_meta"][META_VERSION].as_str() else {
        // 版を名乗らない要求は前の世代のもの。ヘッダーは initialize のあとに付く（無い版もある）
        return match version.as_deref() {
            Some(v) if MODERN.contains(&v) && method != "initialize" => bad(format!(
                "Header mismatch: params._meta has no {META_VERSION}"
            )),
            Some(v) if !LEGACY.contains(&v) && method != "initialize" => {
                Err(Box::new(Answer::unsupported(id, v)))
            }
            _ => Ok(()),
        };
    };
    let mut want = vec![("MCP-Protocol-Version", meta), ("Mcp-Method", method)];
    if method == "tools/call" {
        want.push(("Mcp-Name", req["params"]["name"].as_str().unwrap_or("")));
    }
    for (name, body) in want {
        let got = header_value(headers, &name.to_ascii_lowercase());
        if got.as_deref() != Some(body) {
            return bad(format!(
                "Header mismatch: {name} header value '{}' does not match body value '{body}'",
                got.unwrap_or_default()
            ));
        }
    }
    Ok(())
}

/// 応答の流れが閉じられたら（クライアントが取り消したら）、仕事も止める
struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn post(
    Axum(http): Axum<Arc<Http>>,
    Query(key): Query<Key>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let reply = |a: Answer| (a.status, axum::Json(a.body)).into_response();
    let fail = |status, code, m: &str| reply(Answer::error(status, &Value::Null, code, m));
    if !origin_ok(&headers, http.opts.public_url.as_deref()) {
        return fail(StatusCode::FORBIDDEN, INVALID_REQUEST, "Origin not allowed");
    }
    if !authorized(&headers, key.k.as_deref(), &http.opts.token) {
        return fail(StatusCode::UNAUTHORIZED, INVALID_REQUEST, "鍵が違います（Authorization: Bearer か URL の ?k= で、komenagare mcp --http の起動時に出た鍵を渡してください）");
    }
    let Ok(req) = serde_json::from_slice::<Value>(&body) else {
        return fail(StatusCode::BAD_REQUEST, PARSE_ERROR, "Parse error");
    };
    // 2025-03-26 では、いくつかの要求を1つの並びにして送れる
    if let Some(list) = req.as_array() {
        let mut out = vec![];
        for r in list.iter().filter(|r| !r["id"].is_null()) {
            out.push(answer(&http.agent, r, &Reporter::none()).await.body);
        }
        return match out.is_empty() {
            true => StatusCode::ACCEPTED.into_response(),
            false => axum::Json(out).into_response(),
        };
    }
    if let Err(a) = check_headers(&headers, &req) {
        return reply(*a);
    }
    if req["id"].is_null() {
        return match req["method"].is_string() {
            true => StatusCode::ACCEPTED.into_response(),
            false => fail(StatusCode::BAD_REQUEST, INVALID_REQUEST, "Invalid Request"),
        };
    }
    let (out, rx) = mpsc::unbounded_channel::<Value>();
    let report = Reporter::new(&req["params"], &out);
    let stream_ok = headers
        .get(header::ACCEPT)
        .and_then(|a| a.to_str().ok())
        .is_some_and(|a| a.contains("text/event-stream"));
    if !(report.wanted() && stream_ok) {
        return reply(answer(&http.agent, &req, &report).await);
    }
    // 進み具合を求められたら、知らせながら答える（SSE）
    let agent = http.agent.clone();
    let task = tokio::spawn(async move {
        let a = answer(&agent, &req, &report).await;
        let _ = out.send(a.body);
    });
    let guard = AbortOnDrop(task.abort_handle());
    let events = futures_util::stream::unfold((rx, guard), |(mut rx, guard)| async move {
        let m = rx.recv().await?;
        let ev = Event::default().event("message").data(m.to_string());
        Some((Ok::<_, std::convert::Infallible>(ev), (rx, guard)))
    });
    (
        [("x-accel-buffering", "no")],
        Sse::new(events).keep_alive(KeepAlive::default()),
    )
        .into_response()
}

/// --http の値（ポートだけなら、このパソコンからだけつなげるようにする）
pub fn parse_addr(s: &str) -> Result<SocketAddr, String> {
    match s.parse::<u16>() {
        Ok(port) => Ok(SocketAddr::from(([127, 0, 0, 1], port))),
        Err(_) => s
            .parse()
            .map_err(|_| format!("「{s}」を読めません（例 8765 か 127.0.0.1:8765）")),
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::offline_agent;
    use super::*;

    fn modern(method: &str, extra: Value) -> Value {
        let mut params = extra;
        params["_meta"] = json!({ META_VERSION: "2026-07-28" });
        json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params })
    }

    async fn ask(req: Value) -> Answer {
        answer(&offline_agent(), &req, &Reporter::none()).await
    }

    #[tokio::test]
    async fn answers_both_generations() {
        // 前の世代: 知っている版ならその版、知らなければ一番新しい版で答える
        for (want, got) in [
            ("2025-06-18", "2025-06-18"),
            ("2099-01-01", "2025-11-25"),
            ("2026-07-28", "2025-11-25"),
        ] {
            let r = ask(
                json!({ "id": 1, "method": "initialize", "params": { "protocolVersion": want } }),
            )
            .await;
            assert_eq!(r.body["result"]["protocolVersion"], got);
            assert!(r.body["result"]["resultType"].is_null());
        }
        let r = ask(json!({ "id": 2, "method": "ping" })).await;
        assert_eq!(r.body["result"], json!({}));
        let r = ask(json!({ "id": 2, "method": "tools/list" })).await;
        assert!(r.body["result"]["ttlMs"].is_null());
        // 新しい世代
        let r = ask(modern("server/discover", json!({}))).await;
        assert_eq!(r.body["result"]["supportedVersions"][0], "2026-07-28");
        let r = ask(modern("tools/list", json!({}))).await;
        assert_eq!(r.body["result"]["resultType"], "complete");
        assert_eq!(r.body["result"]["cacheScope"], "public");
        assert!(
            r.body["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["version"].is_string()
        );
        let r = ask(modern("ping", json!({}))).await;
        assert_eq!(
            (r.status, &r.body["error"]["code"]),
            (StatusCode::NOT_FOUND, &json!(-32601))
        );
        let mut old = modern("tools/list", json!({}));
        old["params"]["_meta"][META_VERSION] = json!("1900-01-01");
        let r = ask(old).await;
        assert_eq!(
            (r.status, &r.body["error"]["code"]),
            (StatusCode::BAD_REQUEST, &json!(-32022))
        );
        assert_eq!(r.body["error"]["data"]["requested"], "1900-01-01");
        // 道具
        let r = ask(modern(
            "tools/call",
            json!({ "name": "status", "arguments": {} }),
        ))
        .await;
        assert_eq!(r.body["result"]["isError"], json!(false));
        let r = ask(modern("tools/call", json!({ "name": "nothing" }))).await;
        assert_eq!(r.body["error"]["code"], json!(-32602));
        let r = ask(modern(
            "tools/call",
            json!({ "name": "list_comments", "arguments": { "form": 1 } }),
        ))
        .await;
        assert_eq!(r.body["result"]["isError"], json!(true));
    }

    fn h(list: &[(&str, &str)]) -> HeaderMap {
        let mut m = HeaderMap::new();
        for (k, v) in list {
            m.insert(
                axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                v.parse().unwrap(),
            );
        }
        m
    }

    #[test]
    fn checks_http_headers() {
        let call = modern("tools/call", json!({ "name": "status" }));
        let code = |list: &[(&str, &str)], req: &Value| {
            check_headers(&h(list), req)
                .err()
                .map(|a| a.body["error"]["code"].as_i64().unwrap())
        };
        let v = ("mcp-protocol-version", "2026-07-28");
        let m = ("mcp-method", "tools/call");
        assert_eq!(code(&[v, m, ("mcp-name", "status")], &call), None);
        assert_eq!(
            code(&[v, m, ("mcp-name", "=?base64?c3RhdHVz?=")], &call),
            None
        );
        assert_eq!(code(&[v, m, ("mcp-name", "undo")], &call), Some(-32020));
        assert_eq!(code(&[v, m], &call), Some(-32020));
        assert_eq!(code(&[m, ("mcp-name", "status")], &call), Some(-32020));
        // 前の世代は、ヘッダーが無くてもよい。知らない版は断る
        let old = json!({ "id": 1, "method": "tools/list" });
        assert_eq!(code(&[], &old), None);
        assert_eq!(code(&[("mcp-protocol-version", "2025-11-25")], &old), None);
        assert_eq!(
            code(&[("mcp-protocol-version", "1900-01-01")], &old),
            Some(-32022)
        );
        assert_eq!(code(&[v], &old), Some(-32020));
    }

    #[test]
    fn needs_the_key_and_a_known_origin() {
        let t = "0123456789abcdef";
        let auth = |v: &str| authorized(&h(&[("authorization", v)]), None, t);
        assert!(auth("Bearer 0123456789abcdef") && auth("bearer 0123456789abcdef"));
        assert!(!auth("Basic 0123456789abcdef") && !auth("Bearer x") && !auth("Bearer"));
        assert!(authorized(&h(&[]), Some(t), t) && !authorized(&h(&[]), None, t));
        let host = ("host", "127.0.0.1:8765");
        let ok = |o: &str| origin_ok(&h(&[host, ("origin", o)]), Some("https://a.example.com/"));
        assert!(origin_ok(&h(&[host]), None));
        assert!(
            ok("http://127.0.0.1:8765")
                && ok("http://localhost:6274")
                && ok("https://a.example.com")
        );
        assert!(!ok("https://evil.example") && !ok("null") && !ok("http://localhost.evil.example"));
    }

    /// 標準入出力: 進み具合を知らせ、取り消した要求には答えず、入力が閉じたら答え終わってから終わる
    #[tokio::test]
    async fn stdio_requests_progress_and_cancel() {
        let agent = offline_agent();
        let (client, server) = tokio::io::duplex(1 << 20);
        let (read, write) = tokio::io::split(server);
        let served = tokio::spawn(serve_lines(agent.clone(), read, write));
        let (read, mut write) = tokio::io::split(client);
        let wait = |id: i64| {
            json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": "wait_for_events", "arguments": { "timeout": 40 } } })
        };
        let mut slow = modern(
            "tools/call",
            json!({ "name": "wait_for_events", "arguments": { "timeout": 0.5 } }),
        );
        slow["id"] = json!("slow");
        for m in [
            wait(1),
            json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 1 } }),
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            slow,
            json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" }),
        ] {
            write.write_all(format!("{m}\n").as_bytes()).await.unwrap();
        }
        // 読めない行が来ても終わらない（続きの要求に答える）
        for l in [&b"not json\n"[..], b"\xff\xfe\n", b"\"\xff\"\n", b"\n"] {
            write.write_all(l).await.unwrap();
        }
        let last = json!({ "jsonrpc": "2.0", "id": 4, "method": "ping" });
        write.write_all(last.to_string().as_bytes()).await.unwrap();
        write.shutdown().await.unwrap();
        served.await.unwrap().unwrap();
        let mut lines = tokio::io::BufReader::new(read).lines();
        let mut got = vec![];
        while let Ok(Some(l)) = lines.next_line().await {
            got.push(serde_json::from_str::<Value>(&l).unwrap());
        }
        let mut ids: Vec<String> = got.iter().map(|v| v["id"].to_string()).collect();
        let slow = got.iter().find(|v| v["id"] == "slow").unwrap();
        assert_eq!(slow["result"]["resultType"], "complete");
        ids.sort();
        assert_eq!(ids, ["\"slow\"", "3", "4"]);
    }

    #[tokio::test]
    async fn http_answers_requests() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let token = "0123456789abcdef".to_string();
        let opts = HttpOptions {
            token: token.clone(),
            public_url: None,
        };
        tokio::spawn(serve_http(offline_agent(), listener, opts));
        // （状態、本文の種類、本文）
        let send = |headers: Vec<(&'static str, String)>, body: Value| {
            let url = url.clone();
            async move {
                tokio::task::spawn_blocking(move || {
                    let agent: ureq::Agent = ureq::Agent::config_builder()
                        .http_status_as_error(false)
                        .build()
                        .into();
                    let mut r = agent.post(&url).header("content-type", "application/json");
                    for (k, v) in &headers {
                        r = r.header(*k, v);
                    }
                    let mut r = r.send(body.to_string()).unwrap();
                    let kind = r.headers().get("content-type");
                    let kind = kind.map_or("", |k| k.to_str().unwrap()).to_string();
                    let text = r.body_mut().read_to_string().unwrap();
                    (r.status().as_u16(), kind, text)
                })
                .await
                .unwrap()
            }
        };
        let auth = ("authorization", format!("Bearer {token}"));
        let list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });
        // 鍵が無い・ほかのサイトのページから
        assert_eq!(send(vec![], list.clone()).await.0, 401);
        let evil = ("origin", "https://evil.example".to_string());
        assert_eq!(send(vec![auth.clone(), evil], list.clone()).await.0, 403);
        // 前の世代
        let (status, _, body) = send(vec![auth.clone()], list.clone()).await;
        assert!(status == 200 && body.contains("bulk_edit"));
        let note = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        assert_eq!(send(vec![auth.clone()], note.clone()).await.0, 202);
        let (status, _, body) = send(vec![auth.clone()], json!([list, note])).await;
        assert!(status == 200 && body.starts_with('['));
        // 新しい世代（ヘッダーが本文と合っていること）
        let call = modern(
            "tools/call",
            json!({ "name": "check_comments", "arguments": {} }),
        );
        let headers = |name: &str| {
            vec![
                auth.clone(),
                ("accept", "application/json, text/event-stream".into()),
                ("mcp-protocol-version", "2026-07-28".into()),
                ("mcp-method", "tools/call".into()),
                ("mcp-name", name.to_string()),
            ]
        };
        let (status, kind, body) = send(headers("check_comments"), call.clone()).await;
        assert!(
            status == 200 && kind.starts_with("application/json"),
            "{body}"
        );
        let (status, _, body) = send(headers("undo"), call.clone()).await;
        assert!(status == 400 && body.contains("-32020"), "{body}");
        // 進み具合を求めたら SSE で答える
        let mut call = call;
        call["params"]["_meta"]["progressToken"] = json!("p");
        let (status, kind, body) = send(headers("check_comments"), call).await;
        assert!(status == 200 && kind.starts_with("text/event-stream"));
        let data = body.lines().find_map(|l| l.strip_prefix("data: ")).unwrap();
        let v: Value = serde_json::from_str(data).unwrap();
        assert_eq!(v["result"]["resultType"], "complete");
    }

    #[test]
    fn reads_listen_address() {
        assert_eq!(parse_addr("8765").unwrap().to_string(), "127.0.0.1:8765");
        assert_eq!(parse_addr("0.0.0.0:1").unwrap().to_string(), "0.0.0.0:1");
        assert!(parse_addr("x").is_err());
    }
}
