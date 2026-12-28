// SPDX-FileCopyrightText: 2026 Igarin
// SPDX-License-Identifier: Apache-2.0
//! 動いているホストにつないで確かめるテスト（道具を呼んだ結果が、ホストとほかの参加者に正しく届くか）。

use super::*;
use crate::server::{self, Access, Server};
use crate::workspace::{git_available, GitMode, Workspace};
use tokio_tungstenite::tungstenite::Message as Ws;

struct Host {
    addr: std::net::SocketAddr,
    tmp: tempfile::TempDir,
}

impl Host {
    /// 作業フォルダを names の数だけ作って、合言葉「key」で動かす
    async fn start(names: &[&str], git: bool) -> Host {
        Host::with(names, git, Access::Token("key".into()), None).await
    }
    async fn with(
        names: &[&str],
        git: bool,
        access: Access,
        remote: Option<crate::remote::Remote>,
    ) -> Host {
        let tmp = tempfile::tempdir().unwrap();
        let mode = if git { GitMode::Require } else { GitMode::Off };
        let projects = names
            .iter()
            .map(|n| {
                let ws = Workspace::init(&tmp.path().join(n), mode).unwrap();
                server::start(server::load(ws).unwrap(), n.to_string())
            })
            .collect();
        let s = Server::new(projects, None, access, remote, None);
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let app = server::router(s).into_make_service_with_connect_info::<std::net::SocketAddr>();
        tokio::spawn(async move { axum::serve(l, app).await });
        Host { addr, tmp }
    }
    async fn agent(&self, name: &str) -> Agent {
        self.agent_via(self.addr, name, None).await
    }
    async fn agent_via(
        &self,
        addr: std::net::SocketAddr,
        name: &str,
        code: Option<String>,
    ) -> Agent {
        let a = self.connect(addr, name, code).await;
        a.ready(Duration::from_secs(10)).await.unwrap();
        a
    }
    /// つなぎ始めるだけ（中身が届くのは待たない）
    async fn connect(&self, addr: std::net::SocketAddr, name: &str, code: Option<String>) -> Agent {
        Agent::connect(Connect {
            url: format!("http://{addr}/?k=key"),
            name: name.into(),
            code,
            project: Some("p".into()),
            video: None,
            media: media::Options {
                dir: Some(self.tmp.path().join("media")),
                ..Default::default()
            },
            any_path: true,
            state_dir: Some(self.tmp.path().join("agents")),
        })
        .await
        .unwrap()
    }
    fn human(&self) -> String {
        format!("ws://{}/ws?k=key", self.addr)
    }
}

/// ブラウザの代わりに、取り決めどおりのメッセージを送り合う参加者
struct Peer {
    ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
}

impl Peer {
    async fn join(url: &str, hello: Value) -> Peer {
        let (ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        let mut p = Peer { ws };
        let mut h = json!({ "type": "hello", "protocol": crate::server::PROTOCOL, "client_key": crate::auth::random_hex(32) });
        for (k, v) in hello.as_object().unwrap() {
            h[k] = v.clone();
        }
        p.send(h).await;
        p
    }
    async fn send(&mut self, v: Value) {
        self.ws.send(Ws::Text(v.to_string().into())).await.unwrap();
    }
    /// 条件に合うものが届くまで読む
    async fn until(&mut self, f: impl Fn(&Value) -> bool) -> Value {
        let wait = async {
            loop {
                match self.ws.next().await {
                    Some(Ok(Ws::Text(t))) => {
                        let v: Value = serde_json::from_str(t.as_str()).unwrap();
                        if f(&v) {
                            return v;
                        }
                    }
                    Some(Ok(Ws::Close(_))) | Some(Err(_)) | None => panic!("切れました"),
                    _ => {}
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .expect("届きません")
    }
}

/// 道具を呼ぶ（うまくいくはずのもの）
async fn ok(a: &Agent, name: &str, args: Value) -> String {
    let r = a.call(name, &args, &Reporter::none()).await;
    assert!(!r.error, "{name}: {}", r.text);
    r.text
}
async fn fails(a: &Agent, name: &str, args: Value) -> String {
    let r = a.call(name, &args, &Reporter::none()).await;
    assert!(r.error, "{name}: {}", r.text);
    r.text
}
fn lines(s: &str) -> Vec<Value> {
    s.lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}
/// 今のコメント（時刻・コマンド・本文）
async fn all(a: &Agent) -> Vec<(f64, String, String)> {
    lines(&ok(a, "list_comments", json!({})).await)
        .iter()
        .map(|c| {
            (
                c["t"].as_f64().unwrap(),
                c["cmd"].as_str().unwrap().to_string(),
                c["text"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}
fn row(t: f64, cmd: &str, text: &str) -> (f64, String, String) {
    (t, cmd.into(), text.into())
}
/// もう1人の画面が同じ中身になるのを待つ
async fn same(a: &Agent, b: &Agent) {
    for _ in 0..200 {
        if all(a).await == all(b).await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(all(a).await, all(b).await);
}

#[tokio::test]
async fn edits_undo_and_revert() {
    let host = Host::start(&["p"], false).await;
    let (a, b) = (host.agent("A").await, host.agent("B").await);
    let r = ok(
        &a,
        "add_comments",
        json!({ "comments": [{ "t": 1, "text": "一" }, { "t": "0:02", "text": "二", "cmd": "ue redd" }] }),
    )
    .await;
    assert!(r.contains("追加: 2 件") && r.contains("「redd」"), "{r}");
    let ids: Vec<Value> = lines(&r).iter().map(|v| v["id"].clone()).collect();
    ok(
        &a,
        "update_comments",
        json!({ "updates": [{ "id": ids[1], "cmd": "ue red" }] }),
    )
    .await;
    // まとめて直す（試すだけなら変わらない）
    let bulk = json!({ "filter": { "cmd": "ue" }, "shift": 1.5, "cmd_add": "blue", "replace": { "find": "二", "with": "三" }, "dry_run": true });
    let r = ok(&a, "bulk_edit", bulk.clone()).await;
    assert!(
        r.contains("dry_run") && r.contains("変更するもの: 1 件"),
        "{r}"
    );
    assert_eq!(all(&a).await[1], row(2.0, "ue red", "二"));
    let mut real = bulk;
    real["dry_run"] = json!(false);
    ok(&a, "bulk_edit", real).await;
    ok(
        &a,
        "bulk_edit",
        json!({ "all": true, "copy": true, "shift": 10 }),
    )
    .await;
    assert_eq!(
        all(&a).await,
        [
            row(1.0, "", "一"),
            row(3.5, "ue blue", "三"),
            row(11.0, "", "一"),
            row(13.5, "ue blue", "三")
        ]
    );
    same(&a, &b).await;
    // 元に戻す・やり直す
    let r = ok(&a, "undo", json!({ "count": 2 })).await;
    assert!(r.contains("複製 2 件") && r.contains("変更 1 件"), "{r}");
    assert_eq!(
        all(&a).await,
        [row(1.0, "", "一"), row(2.0, "ue red", "二")]
    );
    ok(&a, "redo", json!({})).await;
    assert_eq!(all(&a).await[1], row(3.5, "ue blue", "三"));
    // 消して戻すと、同じ id で戻る
    ok(&a, "delete_comments", json!({ "ids": [ids[0]] })).await;
    ok(&a, "undo", json!({})).await;
    assert_eq!(
        lines(&ok(&a, "list_comments", json!({ "query": "一" })).await)[0]["id"],
        ids[0]
    );
    same(&a, &b).await;
    // ほかの人が同じところを変えたら、元に戻さない
    ok(
        &b,
        "update_comments",
        json!({ "updates": [{ "id": ids[1], "cmd": "shita" }] }),
    )
    .await;
    same(&a, &b).await;
    let r = fails(&a, "undo", json!({})).await;
    assert!(r.contains("重なる") && r.contains("shita"), "{r}");
    // ほかの人の変更を、履歴から取り消す
    let h = lines(&ok(&a, "history", json!({ "author": "B" })).await);
    assert_eq!(
        (h.len(), &h[0]["updated"][0]["now"]["cmd"]),
        (1, &json!("shita"))
    );
    ok(&a, "revert_changes", json!({ "revs": [h[0]["rev"]] })).await;
    assert_eq!(all(&a).await[1], row(3.5, "ue blue", "三"));
    let h = lines(&ok(&a, "history", json!({ "id": ids[1], "limit": 100 })).await);
    assert!(h.len() >= 5, "{h:?}");
    fails(&a, "revert_changes", json!({ "revs": [9999] })).await;
    fails(&a, "bulk_edit", json!({ "shift": 1 })).await;
    fails(&a, "bulk_edit", json!({ "all": true, "cmd_add": "redd" })).await;
    fails(&a, "list_comments", json!({ "form": 1 })).await;
    same(&a, &b).await;
}

#[tokio::test]
async fn imports_and_exports() {
    let host = Host::start(&["p"], false).await;
    let a = host.agent("A").await;
    let csv = "time,command,text\n1:00,ue,あ\n2,,い\n2,,い\n3,, \n";
    let r = ok(
        &a,
        "import_comments",
        json!({ "content": csv, "format": "csv", "dry_run": true }),
    )
    .await;
    assert!(r.contains("足す 2 件"), "{r}");
    ok(
        &a,
        "import_comments",
        json!({ "content": csv, "format": "csv" }),
    )
    .await;
    let want = [row(2.0, "", "い"), row(60.0, "ue", "あ")];
    assert_eq!(all(&a).await, want);
    let mut files = vec![];
    for f in ["json", "csv", "xml", "ass"] {
        let r = ok(&a, "export_comments", json!({ "format": f })).await;
        files.push(r.split_once(": ").unwrap().1.to_string());
    }
    // もう一度読み込んでも増えない。入れ替えなら、同じコメントは id もそのまま
    let r = ok(&a, "import_comments", json!({ "path": files[2] })).await;
    assert!(r.contains("新しく入れるものはありません"), "{r}");
    let before = ok(&a, "list_comments", json!({})).await;
    ok(
        &a,
        "add_comments",
        json!({ "comments": [{ "t": 9, "text": "余分" }] }),
    )
    .await;
    for f in &files[..3] {
        ok(
            &a,
            "import_comments",
            json!({ "path": f, "mode": "replace" }),
        )
        .await;
        assert_eq!(ok(&a, "list_comments", json!({})).await, before);
    }
    let r = ok(
        &a,
        "export_comments",
        json!({ "format": "csv", "inline": true, "to": 5 }),
    )
    .await;
    assert!(r.contains("2.00,,い") && !r.contains("60.00"), "{r}");
    fails(&a, "import_comments", json!({ "content": "{}" })).await;
    fails(&a, "import_comments", json!({ "path": "/no/such/file" })).await;
}

#[tokio::test]
async fn conflicts_can_be_resolved() {
    let host = Host::start(&["p"], false).await;
    let (a, b) = (host.agent("A").await, host.agent("B").await);
    ok(
        &a,
        "add_comments",
        json!({ "comments": [{ "t": 1, "text": "元" }] }),
    )
    .await;
    same(&a, &b).await;
    let c = a.0.st.lock().unwrap().store.sorted()[0].clone();
    // A の手元が古いまま送った変更が、B の変更と重なる
    let clash = |text: &str| Op::Update {
        id: c.id.clone(),
        before: Fields {
            t: Some(c.t),
            text: Some("元".into()),
            cmd: None,
        },
        after: Fields {
            t: Some(5.0),
            text: Some(text.into()),
            cmd: None,
        },
    };
    ok(
        &b,
        "update_comments",
        json!({ "updates": [{ "id": c.id, "text": "Bの" }] }),
    )
    .await;
    let r = a.commit(vec![clash("Aの")]).await.unwrap();
    // 重ならない項目（時刻）だけが入る
    assert!(r.conflicts[0].contains("Bの"), "{:?}", r.conflicts);
    assert!(
        matches!(&r.applied[0], Op::Update { after, .. } if after.t == Some(5.0) && after.text.is_none())
    );
    same(&a, &b).await;
    let l = lines(&ok(&a, "list_conflicts", json!({})).await);
    assert_eq!(
        (
            &l[0]["original"]["text"],
            &l[0]["wanted"]["text"],
            &l[0]["now"]["text"]
        ),
        (&json!("元"), &json!("Aの"), &json!("Bの"))
    );
    // 「あとで」にすると、ほかの人にも見えて、だれでも片づけられる
    let key = l[0]["key"].clone();
    ok(
        &a,
        "resolve_conflicts",
        json!({ "keys": [key], "action": "later" }),
    )
    .await;
    let r = ok(
        &b,
        "wait_for_events",
        json!({ "timeout": 10, "kinds": ["conflicts"] }),
    )
    .await;
    assert!(r.contains("conflicts"), "{r}");
    let l = lines(&ok(&b, "list_conflicts", json!({})).await);
    assert_eq!(
        (&l[0]["author"], &l[0]["shared"]),
        (&json!("A"), &json!(true))
    );
    ok(
        &b,
        "resolve_conflicts",
        json!({ "keys": [key], "action": "mine" }),
    )
    .await;
    assert_eq!(all(&b).await, [row(5.0, "", "Aの")]);
    for x in [&a, &b] {
        let gone = async {
            while !ok(x, "list_conflicts", json!({}))
                .await
                .contains("ありません")
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), gone)
            .await
            .unwrap();
    }
    // 両方残す
    same(&a, &b).await;
    a.commit(vec![clash("別の")]).await.unwrap();
    let key = lines(&ok(&a, "list_conflicts", json!({})).await)[0]["key"].clone();
    ok(
        &a,
        "resolve_conflicts",
        json!({ "keys": [key], "action": "both" }),
    )
    .await;
    assert_eq!(all(&a).await.len(), 2);
}

#[tokio::test]
async fn sees_what_people_do() {
    let host = Host::start(&["p"], false).await;
    let a = host.agent("A").await;
    ok(
        &a,
        "add_comments",
        json!({ "comments": [{ "t": 1, "text": "一" }, { "t": 2, "text": "二" }] }),
    )
    .await;
    let ids: Vec<String> = {
        let st = a.0.st.lock().unwrap();
        st.store.sorted().iter().map(|c| c.id.clone()).collect()
    };
    let mut p = Peer::join(&host.human(), json!({ "name": "はなこ" })).await;
    let wait = |kinds: Value| {
        let a = a.clone();
        async move {
            lines(
                &ok(
                    &a,
                    "wait_for_events",
                    json!({ "timeout": 10, "kinds": kinds }),
                )
                .await,
            )
        }
    };
    assert_eq!(wait(json!(["joined"])).await[0]["name"], "はなこ");
    let sel = |s: Value| json!({ "type": "presence", "state": { "t": 3, "sel": s, "video": { "d": 30.0 } } });
    p.send(sel(json!([]))).await;
    // 続けて選び直したら、新しい方だけが届く
    p.send(sel(json!([ids[0]]))).await;
    p.send(sel(json!([ids[0], ids[1]]))).await;
    let e = wait(json!(["select"])).await;
    assert_eq!(
        (e.len(), &e[0]["name"], &e[0]["count"]),
        (1, &json!("はなこ"), &json!(2))
    );
    assert_eq!(e[0]["selected"][1]["text"], "二");
    // その人が選んでいるものを直す。動画を開いていなくても、相手の動画の長さで確かめる
    let r = ok(
        &a,
        "bulk_edit",
        json!({ "filter": { "selected_by": "はなこ" }, "shift": 30 }),
    )
    .await;
    assert!(
        r.contains("変更: 2 件") && r.contains("動画の終わり"),
        "{r}"
    );
    fails(
        &a,
        "bulk_edit",
        json!({ "filter": { "selected_by": "だれか" }, "shift": 1 }),
    )
    .await;
    p.send(json!({ "type": "call", "state": { "t": 5, "sel": [ids[0]] } }))
        .await;
    let e = wait(json!(["call"])).await;
    assert_eq!(e[0]["selected"][0]["text"], "一");
    drop(p);
    assert_eq!(wait(json!(["left"])).await[0]["name"], "はなこ");
}

/// 見ている人がいても、わざと待たずにまとめて書く
#[tokio::test]
async fn never_waits_for_people() {
    let host = Host::start(&["p"], false).await;
    let a = host.agent("A").await;
    let mut p = Peer::join(&host.human(), json!({ "name": "はなこ" })).await;
    a.wait_for(Duration::from_secs(5), |st| {
        st.peers.iter().any(|p| !p.agent).then_some(())
    })
    .await
    .unwrap();
    let list: Vec<Value> = (0..300)
        .map(|i| json!({ "t": i, "text": format!("{i}") }))
        .collect();
    let start = Instant::now();
    ok(&a, "look", json!({ "t": 3 })).await;
    ok(&a, "add_comments", json!({ "comments": list })).await;
    ok(&a, "undo", json!({})).await;
    // 前は、足すだけで 20 秒かけていた
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
    let c = p.until(|v| v["type"] == "change").await;
    assert_eq!(
        c["change"]["ops"].as_array().unwrap().len(),
        300,
        "1つにまとめて送る"
    );
}

/// つないだ直後に届くものは、いつも全体（snapshot）が先（ほかの人の変更が先だと、snapshot で消えてずれる）
#[tokio::test(flavor = "multi_thread")]
async fn snapshot_comes_first() {
    let host = Host::start(&["p"], false).await;
    let a = host.agent("A").await;
    let busy = tokio::spawn(async move {
        for i in 0..1_000_000 {
            let c = json!({ "comments": [{ "t": i % 1000, "text": format!("{i}") }] });
            ok(&a, "add_comments", c).await;
        }
    });
    for _ in 0..40 {
        let mut p = Peer::join(&host.human(), json!({ "name": "x" })).await;
        let first = p.until(|_| true).await;
        assert_eq!(first["type"], "snapshot");
        // そのあとの変更は、通し番号が抜けずに続く
        let next = p.until(|v| v["type"] == "change").await;
        assert_eq!(
            next["rev"].as_u64().unwrap(),
            first["rev"].as_u64().unwrap() + 1
        );
    }
    busy.abort();
}

/// 人の画面に、AI の動き（指しているコメント・見ているところ・していること）が届く
#[tokio::test]
async fn people_can_watch_the_agent() {
    let host = Host::start(&["p"], false).await;
    let a = host.agent("A").await;
    let mut p = Peer::join(&host.human(), json!({ "name": "はなこ" })).await;
    p.until(|v| v["type"] == "peers").await;
    // していることの種類（消えていれば ""）
    let act = |v: &Value, k: &str| {
        v["type"] == "presence" && v["state"]["act"]["k"].as_str().unwrap_or("") == k
    };
    // 書き込むとき: 先にカーソルがそのコメントを指し、入ってから選ぶ
    let c =
        json!({ "comments": [{ "t": 5, "text": "あ" }, { "t": 9, "text": "い", "cmd": "shita" }] });
    ok(&a, "add_comments", c).await;
    let v = p
        .until(|v| act(v, "comment") && v["state"]["act"]["n"] == json!(2))
        .await;
    // 前の画面には、日本語の説明で出る
    assert_eq!(v["state"]["note"], "コメントを追加しています 2/2");
    let cur = &v["state"]["cur"];
    let added = p.until(|v| v["type"] == "change").await;
    assert_eq!(cur["id"], added["change"]["ops"][0]["id"]);
    assert_eq!((&cur["t"], &v["state"]["t"]), (&json!(5.0), &json!(5.0)));
    let v = p
        .until(|v| {
            v["type"] == "presence" && v["state"]["sel"].as_array().is_some_and(|s| s.len() == 2)
        })
        .await;
    assert_eq!(v["state"]["sel"][0], cur["id"]);
    // 読むだけの道具でも、何をしているか・どこを見ているかが出る。すぐには消えず、そのあとは「考えている」になる
    ok(&a, "list_comments", json!({ "from": 8 })).await;
    let v = p.until(|v| act(v, "read")).await;
    assert_eq!(
        (&v["state"]["t"], &v["state"]["cur"]["id"]),
        (&json!(8.0), &Value::Null)
    );
    let since = Instant::now();
    p.until(|v| act(v, "think")).await;
    assert!(since.elapsed() > Duration::from_millis(900));
    // AI が書いたことは、次の道具を使っても出たまま。選んだコメントを指す
    let id = cur["id"].clone();
    ok(
        &a,
        "look",
        json!({ "select": [id], "note": "サビを考えています" }),
    )
    .await;
    let v = p.until(|v| v["state"]["say"] == "サビを考えています").await;
    assert_eq!(
        (&v["state"]["cur"]["id"], &v["state"]["t"]),
        (&id, &json!(5.0))
    );
    // 待っている間は「待っている」。終わったらすぐ「考えている」に戻る。ほかの道具が動いていれば、そちらを見せる
    ok(
        &a,
        "wait_for_events",
        json!({ "timeout": 0.1, "kinds": ["call"] }),
    )
    .await;
    let v = p.until(|v| act(v, "wait")).await;
    assert_eq!(v["state"]["say"], "サビを考えています");
    p.until(|v| act(v, "think")).await;
    let slow = a.doing("export_video", &json!({}));
    ok(&a, "wait_for_events", json!({ "timeout": 0 })).await;
    ok(&a, "check_comments", json!({})).await;
    p.until(|v| act(v, "render")).await;
    let v = p.until(|v| !act(v, "render")).await;
    assert!(act(&v, "check"), "{v}");
    p.until(|v| act(v, "render")).await;
    drop(slow);
    ok(&a, "look", json!({ "note": "" })).await;
    p.until(|v| act(v, "think") && v["state"]["say"] == "")
        .await;
}

/// 途中で切れるようにする中継
struct Relay {
    addr: std::net::SocketAddr,
    up: Arc<std::sync::atomic::AtomicBool>,
    live: Arc<Mutex<Vec<tokio::task::AbortHandle>>>,
}

impl Relay {
    async fn start(to: std::net::SocketAddr) -> Relay {
        use std::sync::atomic::{AtomicBool, Ordering};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let r = Relay {
            addr: l.local_addr().unwrap(),
            up: Arc::new(AtomicBool::new(true)),
            live: Arc::default(),
        };
        let (up, live) = (r.up.clone(), r.live.clone());
        tokio::spawn(async move {
            while let Ok((mut c, _)) = l.accept().await {
                if !up.load(Ordering::SeqCst) {
                    continue;
                }
                let t = tokio::spawn(async move {
                    let mut s = tokio::net::TcpStream::connect(to).await.unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut c, &mut s).await;
                });
                live.lock().unwrap().push(t.abort_handle());
            }
        });
        r
    }
    fn set(&self, up: bool) {
        self.up.store(up, std::sync::atomic::Ordering::SeqCst);
        if !up {
            for t in self.live.lock().unwrap().drain(..) {
                t.abort();
            }
        }
    }
}

#[tokio::test]
async fn changes_while_disconnected_become_events() {
    let host = Host::start(&["p"], false).await;
    let relay = Relay::start(host.addr).await;
    let a = host.agent_via(relay.addr, "A", None).await;
    let b = host.agent("B").await;
    ok(
        &a,
        "add_comments",
        json!({ "comments": [{ "t": 1, "text": "前" }] }),
    )
    .await;
    same(&a, &b).await;
    // つなぎ始めてすぐに読んでも、中身が届くのを待ってから答える
    let c = host.connect(host.addr, "C", None).await;
    assert_eq!(all(&c).await.len(), 1);
    a.0.st.lock().unwrap().events.clear();
    relay.set(false);
    a.wait_for(Duration::from_secs(10), |st| (!st.connected).then_some(()))
        .await
        .unwrap();
    ok(
        &b,
        "add_comments",
        json!({ "comments": [{ "t": 2, "text": "切れている間" }] }),
    )
    .await;
    relay.set(true);
    let e = lines(
        &ok(
            &a,
            "wait_for_events",
            json!({ "timeout": 20, "kinds": ["change"] }),
        )
        .await,
    );
    assert_eq!(
        (
            &e[0]["author"],
            &e[0]["added"][0]["text"],
            &e[0]["while_disconnected"]
        ),
        (&json!("B"), &json!("切れている間"), &json!(true))
    );
    assert_eq!(e.len(), 1);
    same(&a, &b).await;
}

#[tokio::test]
async fn switches_projects() {
    let host = Host::start(&["p", "q"], false).await;
    let a = host.agent("A").await;
    ok(
        &a,
        "add_comments",
        json!({ "comments": [{ "t": 1, "text": "p の" }] }),
    )
    .await;
    let l = lines(&ok(&a, "list_projects", json!({})).await);
    assert_eq!(
        (l.len(), &l[0]["current"], &l[1]["name"]),
        (2, &json!(true), &json!("q"))
    );
    ok(&a, "switch_project", json!({ "project": "q" })).await;
    assert!(all(&a).await.is_empty());
    // 前のプロジェクトでの操作は、ここでは戻せない
    fails(&a, "undo", json!({})).await;
    ok(
        &a,
        "add_comments",
        json!({ "comments": [{ "t": 2, "text": "q の" }] }),
    )
    .await;
    ok(&a, "switch_project", json!({ "project": "p" })).await;
    assert_eq!(all(&a).await, [row(1.0, "", "p の")]);
    fails(&a, "switch_project", json!({ "project": "r" })).await;
    fails(&a, "list_snapshots", json!({})).await;
}

#[tokio::test]
async fn time_machine_and_pause() {
    if !git_available() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let auth = crate::auth::Auth::open(tmp.path()).unwrap();
    let otp = |name: &str, admin| {
        let ttl = Duration::from_secs(60);
        auth.issue(name, admin, crate::auth::Kind::Random, ttl)
            .unwrap()
            .code
    };
    let codes = (otp("A", false), otp("かんり", true));
    let session = auth.login(&codes.1).unwrap().unwrap().0;
    let remote = crate::remote::Remote::new(crate::remote::Mode::Git, "admin,A");
    let host = Host::with(&["p"], true, Access::Otp(auth), Some(remote)).await;
    let a = host.agent_via(host.addr, "A", Some(codes.0)).await;
    let add = |t: u32, text: &str| json!({ "comments": [{ "t": t, "text": text }] });
    ok(&a, "add_comments", add(1, "一")).await;
    // コミットされるのを待つ
    let snaps = |n: usize| {
        let a = a.clone();
        async move {
            for _ in 0..200 {
                let l = lines(&ok(&a, "list_snapshots", json!({})).await);
                if l.len() >= n {
                    return l;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("コミットされません");
        }
    };
    let base = snaps(2).await;
    let commit = base[0]["commit"].clone();
    ok(&a, "add_comments", add(2, "二")).await;
    ok(
        &a,
        "bulk_edit",
        json!({ "filter": { "query": "一" }, "cmd_add": "red" }),
    )
    .await;
    // 書き込みが溜まっていると、いくつかの変更が1つのコミットにまとまる（git が遅いとき）。
    // 数ではなく、一番新しいコミットに今の中身が入ったことで待つ
    let mut latest = json!({});
    for _ in 0..100 {
        let newest = snaps(base.len() + 1).await[0]["commit"].clone();
        let r = ok(&a, "show_snapshot", json!({ "commit": newest })).await;
        latest = serde_json::from_str(&r).unwrap();
        if ["added", "updated", "deleted"]
            .iter()
            .all(|k| latest[*k] == json!([]))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(latest["comments_then"], json!(2), "{latest}");
    assert_eq!(latest["updated"], json!([]), "{latest}");
    let d: Value =
        serde_json::from_str(&ok(&a, "show_snapshot", json!({ "commit": commit })).await).unwrap();
    assert_eq!(
        (&d["comments_then"], &d["comments_now"]),
        (&json!(1), &json!(2))
    );
    assert_eq!(d["deleted"][0]["text"], "二");
    // 1つのコメントだけ戻す
    let id = d["updated"][0]["id"].clone();
    ok(
        &a,
        "restore_snapshot",
        json!({ "commit": commit, "ids": [id] }),
    )
    .await;
    assert_eq!(all(&a).await, [row(1.0, "", "一"), row(2.0, "", "二")]);
    // 全部戻す
    let r = ok(&a, "restore_snapshot", json!({ "commit": commit })).await;
    assert!(r.contains("1 件"), "{r}");
    let done = |want: usize| {
        let a = a.clone();
        async move {
            while all(&a).await.len() != want {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(5), done(1))
        .await
        .unwrap();
    // 止められている間は、道具を通さなくても（取り決めを直接使っても）復元できない
    let url = format!("ws://{}/ws", host.addr);
    let mut admin = Peer::join(&url, json!({ "session": session })).await;
    let peers = admin
        .until(|v| v["type"] == "peers" && v["peers"].as_array().unwrap().len() == 2)
        .await;
    let target = peers["peers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["agent"] == json!(true))
        .unwrap()["id"]
        .clone();
    admin
        .send(json!({ "type": "hold", "id": target, "on": true }))
        .await;
    a.wait_for(Duration::from_secs(5), |st| st.held.clone())
        .await
        .unwrap();
    for m in [
        json!({ "type": "tm_restore", "commit": commit }),
        json!({ "type": "tm_show", "commit": commit }),
    ] {
        let r = a.ask(m.clone(), Duration::from_secs(10)).await;
        assert_eq!(r.is_err(), m["type"] == "tm_restore", "{r:?}");
    }
    // 再開したら、また書き込める
    admin
        .send(json!({ "type": "hold", "id": target, "on": false }))
        .await;
    ok(&a, "add_comments", add(3, "三")).await;
    assert_eq!(all(&a).await.len(), 2);
}

/// --remote git の参加者は、操作の記録（commands.log）・変更の記録・id を、git で消したり差し替えたりできない
#[tokio::test]
async fn remote_git_cannot_rewrite_the_records() {
    if !git_available() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let auth = crate::auth::Auth::open(tmp.path()).unwrap();
    let ttl = Duration::from_secs(60);
    let code = auth.issue("A", false, crate::auth::Kind::Random, ttl);
    let session = auth.login(&code.unwrap().code).unwrap().unwrap().0;
    let remote = crate::remote::Remote::new(crate::remote::Mode::Git, "A");
    let host = Host::with(&["p", "q"], true, Access::Otp(auth), Some(remote)).await;
    let dir = host.tmp.path().join("p");
    let meta = dir.join(".komenagare");
    let id = std::fs::read_to_string(meta.join("id")).unwrap();
    // 偽の記録と id が入ったブランチ（fetch してきたつもり）。作業フォルダは変えずに作る
    let git = |args: &[&str]| {
        let mut c = std::process::Command::new("git");
        c.arg("-C").arg(&dir).args(["-c", "user.name=t"]);
        c.args(["-c", "user.email=t@t"]).args(args);
        c.env("GIT_INDEX_FILE", tmp.path().join("index"));
        let out = c.output().unwrap();
        assert!(out.status.success(), "{args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    let fake = tmp.path().join("fake");
    std::fs::write(&fake, "fake\n").unwrap();
    let blob = git(&["hash-object", "-w", fake.to_str().unwrap()]);
    git(&["read-tree", "HEAD"]);
    for f in ["commands.log", "log.jsonl", "id", "conflicts.json", "saved"] {
        let entry = format!("100644,{blob},.komenagare/{f}");
        git(&["update-index", "--add", "--cacheinfo", &entry]);
    }
    let tree = git(&["write-tree"]);
    let commit = git(&["commit-tree", &tree, "-p", "HEAD", "-m", "x"]);
    git(&["branch", "evil", &commit]);

    let url = format!("ws://{}/ws?p={}", host.addr, id.trim());
    let mut p = Peer::join(&url, json!({ "session": session })).await;
    p.until(|v| v["type"] == "snapshot").await;
    let before = std::fs::read_to_string(meta.join("saved")).ok();
    let mut n = 0;
    for (line, allowed) in [
        ("git status", true),
        ("git add -f .komenagare/commands.log", false),
        ("git stash -a", false),
        ("git checkout -- .komenagare/commands.log", false),
        ("git switch evil", true),
        ("git switch -", true),
        ("git merge evil", true),
        ("git reset --hard HEAD~1", true),
    ] {
        n += 1;
        p.send(json!({ "type": "run", "id": format!("{n}"), "line": line }))
            .await;
        let end = p.until(|v| v["type"] == "run_end").await;
        assert_eq!(end["code"].is_null(), !allowed, "{line}: {end}");
        // 打てたコマンドは、どれも記録に残っている
        let log = std::fs::read_to_string(meta.join("commands.log")).unwrap();
        assert!(!log.contains("fake"), "{line}: {log}");
        let last = log.lines().last().unwrap_or("");
        assert_eq!(last.contains(line), allowed, "{line}: {log}");
        assert_eq!(
            std::fs::read_to_string(meta.join("id")).unwrap(),
            id,
            "{line}"
        );
    }
    let log = std::fs::read_to_string(meta.join("commands.log")).unwrap();
    assert_eq!(log.lines().count(), 5, "{log}");
    assert_eq!(std::fs::read_to_string(meta.join("log.jsonl")).unwrap(), "");
    let conflicts = std::fs::read_to_string(meta.join("conflicts.json"));
    assert!(conflicts.map_or(true, |t| t == "[]"));
    // saved は書き込み担当が直す
    for _ in 0..200 {
        if std::fs::read_to_string(meta.join("saved")).ok() == before {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("saved が戻りません");
}

/// 返事が遅れた変更は、待つのをやめたあとに返事が来ても手元に当てる（ホストとずれないように）
#[tokio::test]
async fn late_answers_are_still_applied() {
    let host = Host::start(&["p"], false).await;
    let (a, b) = (host.agent("A").await, host.agent("B").await);
    let c = Comment {
        id: uuid_v7(),
        t: 1.0,
        cmd: String::new(),
        text: "あ".into(),
    };
    // 送った直後に、待つのをやめる（呼び出しの取り消し）
    let wait = a.commit(vec![edit::add_op(&c)]);
    let _ = tokio::time::timeout(Duration::from_micros(1), wait).await;
    let there = async {
        while all(&b).await.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    if tokio::time::timeout(Duration::from_secs(2), there)
        .await
        .is_ok()
    {
        same(&a, &b).await;
    }
    assert!(a.0.st.lock().unwrap().pending.is_empty());
}

/* ---------- 動画（ffmpeg があるときだけ） ---------- */

fn ffmpeg(args: &[&str]) -> Vec<u8> {
    let out = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

/// 0〜2 秒が赤・無音、2〜4 秒が青・音ありの動画
fn movie(path: &Path) {
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=red:s=320x180:r=10:d=2",
        "-f",
        "lavfi",
        "-i",
        "color=c=blue:s=320x180:r=10:d=2",
        "-f",
        "lavfi",
        "-i",
        "anullsrc=r=16000:cl=mono:d=2",
        "-f",
        "lavfi",
        "-i",
        "sine=440:r=16000:d=2",
        "-filter_complex",
        "[0:v][2:a][1:v][3:a]concat=n=2:v=1:a=1[v][a]",
        "-map",
        "[v]",
        "-map",
        "[a]",
        "-pix_fmt",
        "yuv420p",
        path.to_str().unwrap(),
    ]);
}

/// 画像を小さな升目（16×9）にした色（RGB）
fn colors(jpeg: &[u8], tmp: &Path) -> Vec<[u8; 3]> {
    let p = tmp.join("x.jpg");
    std::fs::write(&p, jpeg).unwrap();
    let vf = "scale=16:9:flags=area";
    let p = p.to_str().unwrap();
    ffmpeg(&[
        "-i", p, "-vf", vf, "-f", "rawvideo", "-pix_fmt", "rgb24", "-",
    ])
    .chunks(3)
    .map(|c| [c[0], c[1], c[2]])
    .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn watches_and_exports_the_video() {
    let has = |cmd: &str| {
        std::process::Command::new(cmd)
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success())
    };
    if !has("ffmpeg") || !has("ffprobe") {
        return;
    }
    let host = Host::start(&["p"], false).await;
    let a = host.agent("A").await;
    let dir = host.tmp.path();
    let file = dir.join("あ '動画'.mp4");
    movie(&file);
    std::fs::write(
        dir.join("あ '動画'.ja.srt"),
        "1\n00:00:01,000 --> 00:00:02,000\nやあ\n\n2\n00:00:03,000 --> 00:00:04,000\nおわり\n",
    )
    .unwrap();
    ok(
        &a,
        "add_comments",
        json!({ "comments": [{ "t": 1, "text": "██████████", "cmd": "ue green big" }] }),
    )
    .await;
    let frames = |args: Value| {
        let a = a.clone();
        async move {
            let r = a.call("get_frames", &args, &Reporter::none()).await;
            assert!(!r.error, "{}", r.text);
            r.media
                .into_iter()
                .map(|m| match m {
                    Attached::Jpeg(d) => d,
                    _ => panic!("画像ではありません"),
                })
                .collect::<Vec<_>>()
        }
    };
    let green = |c: &[u8; 3]| c[1] > 120 && c[0] < 120 && c[2] < 120;
    let top = |g: &[[u8; 3]]| g[..32].iter().filter(|c| green(c)).count();
    // 動画が無くても、コメントだけなら見られる
    fails(&a, "get_frames", json!({ "from": 1.5 })).await;
    let f = frames(json!({ "from": 1.5, "comments": true })).await;
    assert!(top(&colors(&f[0], dir)) >= 4);

    let r = ok(&a, "open_video", json!({ "path": file })).await;
    assert!(r.contains("\"audio\":true"), "{r}");
    // コメントは、頼んだときだけ・出ている時刻だけ重なる
    let f = frames(json!({ "times": [1.5, 3] })).await;
    let (red, blue) = (colors(&f[0], dir), colors(&f[1], dir));
    assert!(red[70][0] > 200 && blue[70][2] > 200 && top(&red) == 0);
    let f = frames(json!({ "times": [0.5, 1.5], "comments": true })).await;
    assert_eq!(top(&colors(&f[0], dir)), 0);
    let shown = colors(&f[1], dir);
    assert!(top(&shown) >= 4 && shown[100][0] > 200, "{shown:?}");
    fails(&a, "get_frames", json!({ "from": 60 })).await;

    let v: Value = serde_json::from_str(&ok(&a, "analyze_video", json!({})).await).unwrap();
    let cut = v["scene_changes"][0]["t"].as_f64().unwrap();
    // 変わった割合は小数 1 けた（% の数字だけ。33.900001… のような端数を出さない）
    let area = v["scene_changes"][0]["area"].to_string();
    assert!(area.len() <= 5, "{area}");
    assert!((cut - 2.0).abs() < 0.2, "{v}");
    let quiet = &v["silences"][0];
    assert!(
        quiet[0] == json!(0.0) && (quiet[1].as_f64().unwrap() - 2.0).abs() < 0.6,
        "{v}"
    );
    assert!(v["loudest"][0]["t"].as_f64().unwrap() >= 1.5, "{v}");

    let r = ok(&a, "get_transcript", json!({ "from": 2.5 })).await;
    let l = lines(&r);
    assert!(
        r.contains(".ja.srt") && l.len() == 1 && l[0]["text"] == "おわり",
        "{r}"
    );

    // 切り出し・書き出し
    let saved = |r: &str| {
        let p = r.split_once(": ").unwrap().1.rsplit_once("（").unwrap().0;
        PathBuf::from(p)
    };
    let clip = json!({ "from": 1, "to": 2, "comments": true, "embed": true });
    let r = a.call("get_clip", &clip, &Reporter::none()).await;
    assert!(!r.error && r.media.len() == 1, "{}", r.text);
    let grab = |p: &Path, t: &str| {
        let p = p.to_str().unwrap();
        ffmpeg(&[
            "-ss",
            t,
            "-i",
            p,
            "-frames:v",
            "1",
            "-f",
            "image2pipe",
            "-vcodec",
            "mjpeg",
            "-",
        ])
    };
    assert!(top(&colors(&grab(&saved(&r.text), "0.5"), dir)) >= 4);
    let r = ok(&a, "get_audio", json!({ "from": 2, "to": 3 })).await;
    assert!(saved(&r).is_file(), "{r}");
    for _ in 0..2 {
        let r = ok(&a, "export_video", json!({ "from": 1, "height": 144 })).await;
        let v = Video::open(&saved(&r)).unwrap();
        assert!((v.duration.unwrap() - 3.0).abs() < 0.3 && v.size.unwrap().1 == 144.0);
        assert!(top(&colors(&grab(&v.path, "0.5"), dir)) >= 4);
        // 前に書き出したものは上書きしない
        std::fs::write(&v.path, "x").unwrap();
    }
    fails(&a, "export_video", json!({ "from": 3, "to": 1 })).await;
}

/// HTTP で動いているときは、AI が渡したパスで置き場所の外を読めない
#[test]
fn http_keeps_to_the_media_folder() {
    let mut a = tests::offline_agent();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("media");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("in.json"), "[]").unwrap();
    std::fs::write(tmp.path().join("out.json"), "[]").unwrap();
    let sh = Arc::get_mut(&mut a.0).unwrap();
    sh.media.opts.dir = Some(dir.clone());
    assert!(a.local_path("in.json").is_ok());
    assert!(a.local_path(dir.join("in.json").to_str().unwrap()).is_ok());
    for bad in ["../out.json", tmp.path().join("out.json").to_str().unwrap()] {
        assert!(a.local_path(bad).is_err(), "{bad}");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(tmp.path().join("out.json"), dir.join("link.json")).unwrap();
        assert!(a.local_path("link.json").is_err());
    }
    Arc::get_mut(&mut a.0).unwrap().any_path = true;
    assert!(a.local_path("../out.json").is_ok());
}
