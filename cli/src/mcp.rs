// SPDX-FileCopyrightText: 2026 Igarin
// SPDX-License-Identifier: Apache-2.0
//! komenagare mcp — AI などの自動の参加者を、動いているホストに「参加者」としてつなぐ。
//!
//! ホストから見ると、ブラウザと同じ取り決め（server.rs の冒頭）でつないでくる1人の参加者
//! （hello に agent: true を付ける）。名前と色が付き、変更履歴・衝突にも人と同じように載る。
//!
//! 入口は3つで、どれも同じ道具（`Agent::call`）を呼ぶ。AI にできることは手でも同じようにできる:
//!   MCP    標準入出力で JSON-RPC（1行1通）。AI のアプリ（Claude Code など）がこのコマンドを起動して道具を呼ぶ
//!   HTTP   --http。同じことを HTTP（Streamable HTTP）で。このパソコンでコマンドを起動できない AI から使う
//!   手動   --manual（標準入力から1行ずつ）と --script FILE。確認・デモ・デバッグ用
//!
//! 中身の分け方（mcp/）
//!   tools.rs    道具の一覧（名前・説明・引数）と、AI への使い方の説明
//!   rpc.rs      MCP の取り決め（標準入出力と HTTP）
//!   edit.rs     コメントを読む・直す・確かめる・読み込む・書き出す
//!   history.rs  元に戻す・変更履歴・衝突・タイムマシン・プロジェクトの切り替え
//!   watch.rs    様子・出来事・動画（見る・聞く・書き出す）
//!   media.rs    ffmpeg と文字起こし
//!   jobs.rs     時間のかかる仕事を、1回の呼び出しの時間を超えて続ける
//!   manual.rs   手動と台本
//!
//! 動きの見せ方: 道具は「カーソルを動かす → 変更を送る → 選ぶ」を少しずつ間を空けて行い、
//! ブラウザはその間をなめらかにつなぐ（js/app.js の peerEase）。--instant で間を空けない。
//!
//! 一時停止: 管理者が画面から止めると（hold）、ホストはこの参加者の変更を受け付けなくなる。
//! 書き込む道具は再開を待ち、待ちきれなければ「一時停止中」と返す（読む道具は使える）。

use crate::store::{uuid_v7, Change, Comment, Fields, Op, Store};
use anyhow::{bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use jobs::{Jobs, Reporter};
use media::{Media, Video};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Notify};
use tokio_tungstenite::tungstenite::Message;

mod edit;
mod history;
mod jobs;
mod manual;
pub mod media;
mod rpc;
mod tools;
mod watch;

pub use manual::manual;
pub use rpc::{parse_addr, serve_http, serve_stdio, HttpOptions};

/// 書き込む道具が、つながる・再開されるのを待つ時間（MCP のクライアントは 60 秒ほどで見切ることが多い）
const READY_WAIT: Duration = Duration::from_secs(45);
/// 変更を送ってから ack を待つ時間
const ACK_WAIT: Duration = Duration::from_secs(30);
/// 1回の道具で動きを見せるのにかける時間の目安と、1つのまとまりにかける時間の上限（件数が多いときは、まとめて送って収める）。
/// 足す・変えるときは、見ている人が本文を読めるようにゆっくり（クライアントが見切る 60 秒ほどには届かないように）
const ACT_READ_MS: (u64, u64) = (20_000, 900);
const ACT_BUDGET_MS: (u64, u64) = (8000, 700);
/// 動きを見せるときの、1回に送るまとまりの数の上限
const ACT_STEPS: usize = 40;
/// 覚えておく出来事（ほかの人の変更・「ここ見て」など）の数
const EVENTS_KEEP: usize = 500;
/// 1回の道具で扱うコメントの数の上限（ホストは 1 つの変更セットに 1 万 op まで）
const ITEMS_MAX: usize = 2000;
/// コメントの時刻の上限（server.rs の TIME_MAX と同じ）
const TIME_MAX: f64 = 1e7;
/// 本文の上限（文字。画面と同じ）
const TEXT_MAX: usize = 100_000;
/// 1つの変更セットで送る op の数と大きさの目安（js/app.js の collabQueue と同じ。ホストは 1 万 op・16MB まで）
const CHUNK_OPS: usize = 2000;
const CHUNK_BYTES: usize = 2 << 20;
/// 元に戻せる操作の数（画面と同じ）
const UNDO_KEEP: usize = 100;
/// 道具が終わってから「いましていること」を残しておく時間（すぐ終わる道具でも、見ている人が読めるように）
const ACT_KEEP: Duration = Duration::from_millis(1500);
/// 道具を使い終わってから「考えている」とみなす時間（AI が話し終わったかは、こちらからは分からない）
const THINK_MAX: Duration = Duration::from_secs(60);
/// 1つの出来事に並べるコメントの数（多すぎる変更で返事を埋めないように）
const EVENT_ITEMS: usize = 30;

/* ---------- つなぐ先 ---------- */

/// ホストの URL（起動時に出る「開く:」の URL や共有のリンク）から読み取ったもの
#[derive(Debug, PartialEq)]
pub struct Target {
    tls: bool,
    /// ホスト名とポート
    authority: String,
    /// 合言葉（k=）
    token: Option<String>,
    /// プロジェクトの id（p=）
    project: Option<String>,
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'%' && i + 2 < b.len())
            .then(|| std::str::from_utf8(&b[i + 1..i + 3]).ok())
            .flatten()
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match hex {
            Some(c) => {
                out.push(c);
                i += 3;
            }
            None => {
                out.push(if b[i] == b'+' { b' ' } else { b[i] });
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn pct_encode(s: &str) -> String {
    s.bytes()
        .map(|c| {
            if c.is_ascii_alphanumeric() || b"-_.~".contains(&c) {
                (c as char).to_string()
            } else {
                format!("%{c:02X}")
            }
        })
        .collect()
}

impl Target {
    pub fn parse(url: &str) -> Result<Target> {
        let (scheme, rest) = url
            .trim()
            .split_once("://")
            .context("ホストの URL（http://… か https://…）を指定してください")?;
        let tls = match scheme.to_ascii_lowercase().as_str() {
            "http" | "ws" => false,
            "https" | "wss" => true,
            _ => bail!("ホストの URL は http:// か https:// で始めてください"),
        };
        let rest = rest.split('#').next().unwrap_or("");
        let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
        let authority = path.split('/').next().unwrap_or("").to_string();
        if authority.is_empty() || authority.contains('@') {
            bail!("ホストの URL を読めません: {url}");
        }
        let (mut token, mut project) = (None, None);
        for kv in query.split('&') {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            match k {
                "k" if !v.is_empty() => token = Some(pct_decode(v)),
                "p" if !v.is_empty() => project = Some(pct_decode(v)),
                _ => {}
            }
        }
        Ok(Target {
            tls,
            authority,
            token,
            project,
        })
    }
    fn http(&self, path: &str) -> String {
        let key = self
            .token
            .as_ref()
            .map(|k| format!("?k={}", pct_encode(k)))
            .unwrap_or_default();
        let scheme = if self.tls { "https" } else { "http" };
        format!("{scheme}://{}{path}{key}", self.authority)
    }
    fn ws(&self, project: &str) -> String {
        let mut q = vec![format!("p={}", pct_encode(project))];
        if let Some(k) = &self.token {
            q.push(format!("k={}", pct_encode(k)));
        }
        let scheme = if self.tls { "wss" } else { "ws" };
        format!("{scheme}://{}/ws?{}", self.authority, q.join("&"))
    }
}

fn http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .max_idle_connections(0)
        .build()
        .into()
}

fn http_json(req: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> Result<Value> {
    let text = req?.body_mut().read_to_string()?;
    Ok(serde_json::from_str(&text)?)
}

/// /api/projects の返事から、プロジェクトの id と名前
fn project_list(info: &Value) -> Vec<(String, String)> {
    info["projects"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            Some((
                p["id"].as_str()?.to_string(),
                p["name"].as_str()?.to_string(),
            ))
        })
        .collect()
}

/// この参加者がホストに名乗るための控え（ブラウザの localStorage に当たるもの）。
/// client_key は色と「同じ参加者か」の見分けに、session は --otp のログインに使う
fn state_file(dir: &Path, target: &Target, name: &str) -> PathBuf {
    let host: String = target
        .authority
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    // 名前ごとに分ける（同じホストに何人もつなげるように）
    let h = name.bytes().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ b as u64).wrapping_mul(0x100000001b3)
    });
    dir.join(format!("{host}-{h:016x}.json"))
}

fn write_private(path: &Path, text: &str) -> Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(text.as_bytes())?;
    }
    #[cfg(not(unix))]
    std::fs::write(path, text)?;
    Ok(())
}

/* ---------- 参加者としての状態 ---------- */

struct PeerInfo {
    id: u64,
    name: String,
    agent: bool,
    held: Option<String>,
}

struct Pending {
    /// 送る文（つなぎ直したら送り直す。同じ id の変更セットは1回だけ適用される）
    text: String,
    change: Change,
    ack: Option<Value>,
    /// もう待っていない（返事が遅い・取り消された）。送り直さないが、返事が来たら手元には当てる
    /// （ホストには入っていることがあるので、当てないと手元がホストとずれる）
    abandoned: bool,
}

/// 元に戻せる操作（道具の1回の呼び出し分）
#[derive(Clone)]
struct Undo {
    label: String,
    ops: Vec<Op>,
}

#[derive(Default)]
struct State {
    connected: bool,
    /// 一度でもホストの中身を受け取ったか（つなぎ直したとき、切れていた間の変更を出来事にするため）
    synced: bool,
    /// つなぎ直しても直らない失敗（版が合わない・ログインが切れた・プロジェクトが無い）
    fatal: Option<String>,
    store: Store,
    /// 最後に受け取った変更の通し番号と、ホストの起動ごとの id（つなぎ直したら、ここからの変更だけをもらう）
    rev: u64,
    epoch: Option<String>,
    me: u64,
    my_name: String,
    /// ホストでコマンドを打てる（タイムマシンを使える）か
    remote: Option<String>,
    peers: Vec<PeerInfo>,
    /// つながってから参加者の一覧を受け取ったか（初めの一覧の人を「入ってきた」とみなさないように）
    peers_ready: bool,
    presence: HashMap<u64, Value>,
    /// 一時停止中（止めた人の名前）
    held: Option<String>,
    pending: HashMap<String, Pending>,
    /// 自分が送った変更セットの id
    sent: HashSet<String>,
    events: VecDeque<Value>,
    /// 溜まりすぎて捨てた出来事の数
    dropped: usize,
    undo: Vec<Undo>,
    redo: Vec<Undo>,
    /// ほかの人の変更と重なって入らなかった自分の変更（形はホストに預けるものと同じ）
    my_conflicts: Vec<Value>,
    /// ホストに預けられている衝突（全員に見えている）
    conflicts: Vec<Value>,
    /// ホストに聞いたことの返事（history・tm_*）
    replies: HashMap<String, Value>,
    // 自分の様子（presence で配る）
    t: f64,
    sel: Vec<String>,
    cur: Option<Value>,
    /// 動いている道具（始めた順）と、見せている「いましていること」（道具が終わっても少し残し、そのあとは「考えている」にする）
    acts: Vec<Act>,
    shown: Option<Act>,
    act_seq: u64,
    /// AI が look で書いた、していること・考えていること（次に変えるまで出しておく）
    say: String,
}

/// いましていること。kind は種類（tools::doing。画面が言葉にする。js/app.js の AGENT_ACTS）
#[derive(Clone)]
struct Act {
    seq: u64,
    kind: &'static str,
    /// 日本語の説明（種類を知らない前の画面に出す）
    note: &'static str,
    /// 進み具合（何件のうち何件）
    count: Option<(usize, usize)>,
    /// 進み具合（%）
    percent: Option<u32>,
}

impl Act {
    fn new(kind: &'static str, note: &'static str) -> Act {
        Act {
            seq: 0,
            kind,
            note,
            count: None,
            percent: None,
        }
    }
}

/// 送るもの・つなぎ直しの指示
enum Out {
    Text(String),
    Reconnect,
}

struct Shared {
    st: Mutex<State>,
    out: mpsc::UnboundedSender<Out>,
    notify: Notify,
    name: String,
    /// 動きを見せる間を空けない
    instant: bool,
    media: Media,
    jobs: Jobs,
    /// AI が渡したパスのファイルを、置き場所（--media-dir）の外でも開いてよいか（HTTP では開かせない）
    any_path: bool,
    target: Target,
    session: Option<String>,
    hello: Value,
    /// つなぐプロジェクト（id と名前）
    project: Mutex<(String, String)>,
    /// ホストに聞いて返事を待つ間（返事に番号が無いものがあるので、1つずつ）
    asking: tokio::sync::Mutex<()>,
}

#[derive(Clone)]
pub struct Agent(Arc<Shared>);

/// 道具の結果
pub struct Reply {
    pub text: String,
    pub error: bool,
    pub media: Vec<Attached>,
}

/// 結果に付けるもの
pub enum Attached {
    Jpeg(Vec<u8>),
    File { path: PathBuf, mime: &'static str },
}

impl Reply {
    fn ok(text: impl Into<String>) -> Reply {
        Reply {
            text: text.into(),
            error: false,
            media: vec![],
        }
    }
    fn err(text: impl Into<String>) -> Reply {
        Reply {
            text: text.into(),
            error: true,
            media: vec![],
        }
    }
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

fn fmt_time(t: f64) -> String {
    let cs = (t.max(0.0) * 100.0).round() as u64;
    format!("{}:{:02}.{:02}", cs / 6000, cs / 100 % 60, cs % 100)
}

/// 時刻（秒の数値か "1:23.45"）
fn time_arg(v: &Value) -> Option<f64> {
    let t = match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => crate::files::parse_time(s),
        _ => None,
    }?;
    (t.is_finite() && (0.0..=TIME_MAX).contains(&t)).then(|| (t * 100.0).round() / 100.0)
}

fn norm_cmd(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn norm_text(s: &str) -> String {
    s.replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .take(TEXT_MAX)
        .collect()
}

fn comment_json(c: &Comment) -> Value {
    json!({ "id": c.id, "t": c.t, "time": fmt_time(c.t), "cmd": c.cmd, "text": c.text })
}

fn clip_chars(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        s.chars().take(n).collect::<String>() + "…"
    }
}

impl State {
    fn event(&mut self, v: Value) {
        if self.events.len() >= EVENTS_KEEP {
            self.events.pop_front();
            self.dropped += 1;
        }
        self.events.push_back(v);
    }
    /// 見ているところを動かす。コメントを指すときは id も配り、画面ではそのコメントの段にカーソルが出る
    fn point(&mut self, t: f64, at: Option<&Comment>) {
        self.t = t;
        self.cur = Some(match at {
            Some(c) => json!({ "a": "tl", "t": t, "id": c.id,
                "y": { "g": crate::render::lane_group(&c.cmd), "l": 0.5 } }),
            None => json!({ "a": "tl", "t": t, "y": null }),
        });
    }
    /// 道具を始めた（番号を返す）
    fn begin(&mut self, mut act: Act) -> u64 {
        self.act_seq += 1;
        act.seq = self.act_seq;
        self.acts.push(act.clone());
        self.shown = Some(act);
        self.act_seq
    }
    /// いま動いている道具の進み具合
    fn progress(&mut self, f: impl Fn(&mut Act)) {
        let Some(a) = self.acts.last_mut() else {
            return;
        };
        f(a);
        if self.shown.as_ref().is_some_and(|s| s.seq == a.seq) {
            self.shown = Some(a.clone());
        }
    }
    fn presence_msg(&self, video: Option<f64>) -> String {
        let act = self.shown.as_ref();
        // note は、act を知らない前の画面のため（道具の説明か、AI が書いたこと）
        let note = match act {
            _ if self.held.is_some() => "一時停止中".to_string(),
            Some(a) if a.kind != "think" || self.say.is_empty() => match a.count {
                Some((n, of)) => format!("{} {n}/{of}", a.note),
                None => a.note.to_string(),
            },
            _ => self.say.clone(),
        };
        json!({ "type": "presence", "state": {
            "t": self.t, "playing": false, "rate": 1, "sel": self.sel, "view": null, "cur": self.cur,
            "video": video.map(|d| json!({ "d": d })), "note": note, "say": self.say,
            "act": act.map(|a| json!({ "k": a.kind, "n": a.count.map(|c| c.0), "of": a.count.map(|c| c.1), "pct": a.percent })),
        } })
        .to_string()
    }
    /// 送り直す変更（返事の無いもの）
    fn resend(&self) -> Vec<String> {
        self.pending
            .values()
            .filter(|p| p.ack.is_none() && !p.abandoned)
            .map(|p| p.text.clone())
            .collect()
    }
    fn push_undo(&mut self, label: &str, ops: Vec<Op>) {
        if ops.is_empty() {
            return;
        }
        if self.undo.len() >= UNDO_KEEP {
            self.undo.remove(0);
        }
        self.undo.push(Undo {
            label: label.into(),
            ops,
        });
        self.redo.clear();
    }
    /// 選んでいるコメントの中身
    fn selected(&self, presence: &Value) -> Vec<Value> {
        presence["sel"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|id| self.store.get(id.as_str()?))
            .take(50)
            .map(comment_json)
            .collect()
    }
    /// id か、id の先頭の何文字か（1つに決まるとき）からコメントを探す
    fn find(&self, id: &str) -> Result<Comment, String> {
        let id = id.trim().to_ascii_lowercase();
        if let Some(c) = self.store.get(&id) {
            return Ok(c.clone());
        }
        let hits: Vec<&Comment> = if id.len() >= 4 {
            self.store
                .sorted()
                .into_iter()
                .filter(|c| c.id.starts_with(&id) || c.id.ends_with(&id))
                .collect()
        } else {
            vec![]
        };
        match hits.len() {
            1 => Ok(hits[0].clone()),
            0 => Err(format!("id「{id}」のコメントはありません")),
            n => Err(format!(
                "id「{id}」に当てはまるコメントが {n} 件あります（もっと長く指定してください）"
            )),
        }
    }
}

impl Shared {
    fn video_d(&self) -> Option<f64> {
        self.media.video().and_then(|v| v.duration)
    }
    fn send(&self, text: String) {
        let _ = self.out.send(Out::Text(text));
    }
    fn send_presence(&self) {
        let msg = self.st.lock().unwrap().presence_msg(self.video_d());
        self.send(msg);
    }
    /// つながったときに名乗る文。前に受け取ったところがあれば、そこからの変更だけをもらう
    fn hello(&self) -> String {
        let st = self.st.lock().unwrap();
        let mut hello = self.hello.clone();
        if let Some(epoch) = &st.epoch {
            hello["since"] = json!(st.rev);
            hello["epoch"] = json!(epoch);
        }
        hello.to_string()
    }

    /// ホストから届いた1通を当てる。すぐに送り返すものを返す
    fn on_message(&self, text: &str) -> Vec<String> {
        let Ok(v) = serde_json::from_str::<Value>(text) else {
            return vec![];
        };
        let mut reply = vec![];
        let mut guard = self.st.lock().unwrap();
        let st = &mut *guard;
        match v["type"].as_str() {
            Some("snapshot") => {
                on_snapshot(st, &v);
                // 送ったまま返事の無い変更を送り直す
                reply.extend(st.resend());
                reply.push(st.presence_msg(self.video_d()));
            }
            Some("change") => {
                if let Some(rev) = v["rev"].as_u64() {
                    st.rev = st.rev.max(rev);
                }
                if let Ok(change) = serde_json::from_value::<Change>(v["change"].clone()) {
                    let ev = change_event(&st.store, &change, &v);
                    st.store.apply(&change, false);
                    st.event(ev);
                }
            }
            Some("ack") => on_ack(st, &v),
            // 一時停止中で断られた（止められたことは peers で届く。再開されたら送り直す）
            Some("held") => {
                let id = v["id"].as_str().unwrap_or("");
                if st.pending.get(id).is_some_and(|p| p.abandoned) {
                    st.pending.remove(id);
                }
            }
            Some("peers") => {
                if on_peers(st, &v) {
                    if st.held.is_none() {
                        // 止められていた間に断られた変更を送り直す
                        reply.extend(st.resend());
                    }
                    reply.push(st.presence_msg(self.video_d()));
                }
            }
            Some("presence") => {
                if let Some(id) = v["id"].as_u64() {
                    on_presence(st, id, &v["state"]);
                }
            }
            Some("call") => {
                let state = &v["state"];
                let ev = json!({ "kind": "call", "name": v["name"], "t": state["t"], "selected": st.selected(state) });
                st.event(ev);
            }
            Some("conflicts") => {
                let list: Vec<Value> = v["list"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|r| r["key"].is_string() && r["id"].is_string())
                    .cloned()
                    .collect();
                let has = |list: &[Value], r: &Value| list.iter().any(|x| x["key"] == r["key"]);
                let new = list.iter().filter(|r| !has(&st.conflicts, r)).count();
                // ホストに預けられたものは、手元の控えから外す
                st.my_conflicts.retain(|r| !has(&list, r));
                st.conflicts = list;
                if new > 0 && st.peers_ready {
                    st.event(json!({ "kind": "conflicts", "new": new, "hint": "list_conflicts で見られます" }));
                }
            }
            Some(k @ ("history" | "tm_log" | "tm_show" | "tm_restore")) => {
                st.replies.insert(k.to_string(), v);
            }
            Some("error") => {
                let msg = v["message"].as_str().unwrap_or("").to_string();
                if v["code"].is_string() {
                    st.fatal = Some(msg);
                    st.connected = false;
                } else {
                    eprintln!("ホスト: {msg}");
                }
            }
            _ => {}
        }
        drop(guard);
        self.notify.notify_waiters();
        reply
    }
}

/// つながったときの中身を当てる。つなぎ直しなら、切れていた間のほかの人の変更を出来事にする
fn on_snapshot(st: &mut State, v: &Value) {
    if let Some(list) = v["changes"].as_array() {
        // 切れていた間の変更だけが届いた（古い順。自分の変更も混ざる）
        for e in list {
            let Ok(change) = serde_json::from_value::<Change>(e["change"].clone()) else {
                continue;
            };
            if !st.sent.contains(&change.id) {
                let mut ev = change_event(&st.store, &change, e);
                ev["while_disconnected"] = json!(true);
                st.event(ev);
            }
            st.store.apply(&change, false);
        }
    } else {
        let new = Store::new(serde_json::from_value(v["comments"].clone()).unwrap_or_default());
        if st.synced {
            // だれの変更かは分からないので、前との違いだけを知らせる（自分の送りかけのものは除く）
            let mine: HashSet<&str> = st
                .pending
                .values()
                .flat_map(|p| p.change.ops.iter().map(Op::id))
                .collect();
            let ops: Vec<Op> = st
                .store
                .ops_to(&new)
                .into_iter()
                .filter(|o| !mine.contains(o.id()))
                .collect();
            if !ops.is_empty() {
                let change = Change {
                    id: String::new(),
                    ops,
                };
                let mut ev = change_event(&st.store, &change, &Value::Null);
                ev["while_disconnected"] = json!(true);
                st.event(ev);
            }
        }
        st.store = new;
    }
    st.pending.retain(|_, p| !p.abandoned);
    st.rev = v["rev"].as_u64().unwrap_or(0);
    st.epoch = v["epoch"].as_str().map(str::to_string);
    st.me = v["you"].as_u64().unwrap_or(0);
    st.my_name = v["name"].as_str().unwrap_or("").to_string();
    st.remote = v["remote"].as_str().map(str::to_string);
    st.connected = true;
    st.synced = true;
    // 前のホスト（0.14 まで）は、参加者の一覧を先に送ることがある（そのときは自分がどれか、まだ分からない）
    if !st.peers.is_empty() {
        update_held(st);
    }
}

/// 自分の変更の返事。自分の変更はホストから change では届かないので、ここで手元に当てる
fn on_ack(st: &mut State, v: &Value) {
    let id = v["id"].as_str().unwrap_or("").to_string();
    let Some(change) = st.pending.get(&id).map(|p| p.change.clone()) else {
        return;
    };
    let fix: HashMap<&str, &Value> = v["fix"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| Some((f["id"].as_str()?, &f["comment"])))
        .collect();
    // 衝突した変更は、あとで選べるように控える（js/app.js の collabAddConflicts と同じ形）
    for c in v["conflicts"].as_array().into_iter().flatten() {
        let cid = c["id"].as_str().unwrap_or("");
        let Some(op) = change.ops.iter().rev().find(|o| o.id() == cid) else {
            continue;
        };
        let theirs = fix.get(cid).copied().cloned().unwrap_or(Value::Null);
        let local = st.store.get(cid).map(Fields::of).map(|f| json!(f));
        let on = |base: &Value, f: &Fields| {
            let mut o = json!({ "t": base["t"], "cmd": base["cmd"], "text": base["text"] });
            for (k, v) in json!(f).as_object().into_iter().flatten() {
                o[k] = v.clone();
            }
            o
        };
        let around = local.as_ref().unwrap_or(&theirs);
        let (kind, base, mine) = match op {
            Op::Add { after, .. } => ("add", Value::Null, json!(after)),
            Op::Update { before, after, .. } => ("update", on(around, before), on(around, after)),
            Op::Delete { before, .. } => ("delete", on(around, before), Value::Null),
        };
        st.my_conflicts.push(
            json!({ "key": format!("{id}:{cid}"), "id": cid, "reason": c["reason"], "opType": kind,
            "base": base, "mine": mine, "theirs": theirs, "at": crate::auth::now_ms() }),
        );
    }
    st.store.apply(&change, false);
    for (id, c) in fix {
        match serde_json::from_value::<Comment>(c.clone()) {
            Ok(c) => st.store.put(c),
            Err(_) => st.store.remove(id),
        }
    }
    match st.pending.get_mut(&id) {
        Some(p) if !p.abandoned => p.ack = Some(v.clone()),
        _ => {
            st.pending.remove(&id);
        }
    }
}

/// 参加者の一覧。自分が止められた・再開されたら true
fn on_peers(st: &mut State, v: &Value) -> bool {
    let peers: Vec<PeerInfo> = v["peers"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| PeerInfo {
            id: p["id"].as_u64().unwrap_or(0),
            name: p["name"].as_str().unwrap_or("").to_string(),
            agent: p["agent"].as_bool() == Some(true),
            held: p["held"].as_str().map(str::to_string),
        })
        .collect();
    let before = std::mem::replace(&mut st.peers, peers);
    let me = st.me;
    let diff = |a: &[PeerInfo], b: &[PeerInfo]| -> Vec<(String, bool)> {
        a.iter()
            .filter(|p| p.id != me && b.iter().all(|q| q.id != p.id))
            .map(|p| (p.name.clone(), p.agent))
            .collect()
    };
    if st.peers_ready {
        let (joined, left) = (diff(&st.peers, &before), diff(&before, &st.peers));
        for (kind, list) in [("joined", joined), ("left", left)] {
            for (name, agent) in list {
                st.event(json!({ "kind": kind, "name": name, "agent": agent }));
            }
        }
    }
    st.peers_ready = true;
    let ids: HashSet<u64> = st.peers.iter().map(|p| p.id).collect();
    st.presence.retain(|id, _| ids.contains(id));
    st.connected && update_held(st)
}

/// 参加者の一覧から、自分が止められているかを読む。変わったら true
fn update_held(st: &mut State) -> bool {
    let held = st
        .peers
        .iter()
        .find(|p| p.id == st.me)
        .and_then(|p| p.held.clone());
    if held == st.held {
        return false;
    }
    match &held {
        Some(by) => st.event(json!({ "kind": "paused", "by": by })),
        None => st.event(json!({ "kind": "resumed" })),
    }
    st.held = held;
    true
}

/// ほかの人の様子。コメントを選び直したら出来事にする（まだ渡していない同じ人の「選んだ」は新しい方だけ残す）
fn on_presence(st: &mut State, id: u64, state: &Value) {
    let old = st.presence.insert(id, state.clone());
    let Some(old) = old.filter(|o| o["sel"] != state["sel"]) else {
        return;
    };
    drop(old);
    st.events
        .retain(|e| !(e["kind"] == "select" && e["peer"] == json!(id)));
    let selected = st.selected(state);
    if selected.is_empty() {
        return;
    }
    let who = st.peers.iter().find(|p| p.id == id);
    // ほかの自動の参加者の選択は、書き込みのたびに動く（頼みごとではない）ので知らせない
    if who.is_some_and(|p| p.agent) {
        return;
    }
    let ev = json!({ "kind": "select", "peer": id, "name": who.map(|p| &p.name),
        "t": state["t"], "count": state["sel"].as_array().map(Vec::len), "selected": selected });
    st.event(ev);
}

/// ほかの人の変更を、出来事として読みやすくする（当てる前の store で元の値を見る）。
/// entry はホストの記録の1件（author・rev。分からなければ null）
fn change_event(store: &Store, change: &Change, entry: &Value) -> Value {
    let mut ev = json!({ "kind": "change", "author": entry["author"], "rev": entry["rev"] });
    let sum = describe_ops(Some(store), &change.ops, EVENT_ITEMS);
    for (k, v) in sum.as_object().into_iter().flatten() {
        ev[k] = v.clone();
    }
    ev
}

/// 変更の中身を、足した・変えた・消したに分けて並べる（それぞれ keep 件まで。多ければ残りの数を添える）
fn describe_ops(store: Option<&Store>, ops: &[Op], keep: usize) -> Value {
    let short = |f: &Fields| {
        let mut v = json!(f);
        if let Some(t) = &f.text {
            v["text"] = json!(clip_chars(t, 200));
        }
        v
    };
    let (mut added, mut updated, mut deleted) = (vec![], vec![], vec![]);
    for op in ops {
        match op {
            Op::Add { id, after } => {
                let mut o = short(after);
                o["id"] = json!(id);
                added.push(o);
            }
            Op::Update { id, before, after } => {
                let mut o = json!({ "id": id, "was": short(before), "now": short(after) });
                if let Some(c) = store.and_then(|s| s.get(id)) {
                    o["was"] = short(&Fields::of(c));
                }
                updated.push(o);
            }
            Op::Delete { id, before } => {
                let mut o = store
                    .and_then(|s| s.get(id))
                    .map_or_else(|| short(before), |c| short(&Fields::of(c)));
                o["id"] = json!(id);
                deleted.push(o);
            }
        }
    }
    let mut v = json!({});
    for (k, mut list) in [("added", added), ("updated", updated), ("deleted", deleted)] {
        let n = list.len();
        if n > keep {
            list.truncate(keep);
            v[format!("{k}_more")] = json!(n - keep);
        }
        v[k] = json!(list);
    }
    v
}

fn tls_config() -> Result<Arc<rustls::ClientConfig>> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Ok(Arc::new(cfg))
}

/// つなぎ続ける（切れたらつなぎ直す）
async fn conn_loop(sh: Arc<Shared>, mut rx: mpsc::UnboundedReceiver<Out>) {
    let mut retry = 0u32;
    let mut said = false;
    loop {
        let connector = match sh.target.tls {
            true => tls_config().ok().map(tokio_tungstenite::Connector::Rustls),
            false => Some(tokio_tungstenite::Connector::Plain),
        };
        // 別のプロジェクトへつなぎ直すところか（待たずにつなぐ）
        let mut moving = false;
        let project = sh.project.lock().unwrap().0.clone();
        let conn = tokio::time::timeout(
            Duration::from_secs(20),
            tokio_tungstenite::connect_async_tls_with_config(
                sh.target.ws(&project),
                None,
                false,
                connector,
            ),
        )
        .await;
        match conn {
            Ok(Ok((ws, _))) => {
                let (mut sink, mut stream) = ws.split();
                // つながる前に溜まったもの（古い presence など）は捨てる
                while rx.try_recv().is_ok() {}
                moving = sh.project.lock().unwrap().0 != project;
                let mut alive =
                    !moving && sink.send(Message::Text(sh.hello().into())).await.is_ok();
                let mut ping = tokio::time::interval(Duration::from_secs(20));
                let mut last_in = Instant::now();
                while alive {
                    tokio::select! {
                        m = stream.next() => match m {
                            Some(Ok(Message::Text(t))) => {
                                last_in = Instant::now();
                                retry = 0;
                                said = false;
                                for r in sh.on_message(t.as_str()) {
                                    alive &= sink.send(Message::Text(r.into())).await.is_ok();
                                }
                                if sh.st.lock().unwrap().fatal.is_some() { alive = false; }
                            }
                            Some(Ok(_)) => last_in = Instant::now(),
                            _ => alive = false,
                        },
                        m = rx.recv() => match m {
                            Some(Out::Text(m)) => alive = sink.send(Message::Text(m.into())).await.is_ok(),
                            Some(Out::Reconnect) => {
                                moving = true;
                                alive = false;
                            }
                            None => return,
                        },
                        _ = ping.tick() => {
                            // 返事が無ければ見切ってつなぎ直す
                            if last_in.elapsed() > Duration::from_secs(60) { alive = false; }
                            else { alive = sink.send(Message::Text(r#"{"type":"ping"}"#.into())).await.is_ok(); }
                        }
                    }
                }
            }
            Ok(Err(e)) => {
                if !said {
                    eprintln!("ホストにつなげません（つなぎ直します）: {e}");
                    said = true;
                }
            }
            Err(_) => {}
        }
        let fatal = {
            let mut st = sh.st.lock().unwrap();
            st.connected = false;
            st.peers.clear();
            st.peers_ready = false;
            st.presence.clear();
            st.fatal.clone()
        };
        sh.notify.notify_waiters();
        if moving {
            // 前のプロジェクトから最後に届いたものを残さない
            *sh.st.lock().unwrap() = State::default();
            retry = 0;
            continue;
        }
        if let Some(f) = fatal {
            eprintln!("ホストとの接続を終わります: {f}");
            // 別のプロジェクトを選び直したら、またつなぐ
            loop {
                match rx.recv().await {
                    Some(Out::Reconnect) => break,
                    Some(Out::Text(_)) => {}
                    None => return,
                }
            }
            retry = 0;
            continue;
        }
        tokio::time::sleep(Duration::from_millis(500 * 2u64.pow(retry.min(4)))).await;
        retry += 1;
    }
}

pub struct Connect {
    pub url: String,
    pub name: String,
    pub code: Option<String>,
    pub project: Option<String>,
    pub video: Option<PathBuf>,
    pub media: media::Options,
    pub instant: bool,
    /// AI が渡したパスのファイルを、置き場所の外でも開いてよいか
    pub any_path: bool,
    /// ログインなどの控えの置き場所（agents_dir）
    pub state_dir: Option<PathBuf>,
}

/// ログインなどの控えの置き場所の既定（設定の置き場所の agents/）
pub fn agents_dir() -> Option<PathBuf> {
    Some(crate::auth::Auth::default_dir()?.parent()?.join("agents"))
}

impl Agent {
    /// ホストを確かめて（入り方・プロジェクト）、つなぎ始める
    pub async fn connect(c: Connect) -> Result<Agent> {
        let target = Target::parse(&c.url)?;
        let name = crate::auth::clean_name(&c.name).context("名前（--name）が空です")?;
        let video = match &c.video {
            Some(p) => Some(Video::open(p)?),
            None => None,
        };
        let file = c.state_dir.map(|d| state_file(&d, &target, &name));
        let mut saved: Value = file
            .as_ref()
            .and_then(|f| std::fs::read_to_string(f).ok())
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_else(|| json!({}));
        if saved["client_key"].as_str().is_none_or(|k| k.len() != 64) {
            saved["client_key"] = json!(crate::auth::random_hex(32));
        }
        // ホストの入り方とプロジェクトを調べる（--otp ならログインする）
        let (t, code, mut session) = (
            Target {
                tls: target.tls,
                authority: target.authority.clone(),
                token: target.token.clone(),
                project: None,
            },
            c.code.clone(),
            saved["session"].as_str().map(str::to_string),
        );
        let (session, info) = tokio::task::spawn_blocking(move || -> Result<(Option<String>, Value)> {
            let agent = http_agent();
            if let Some(code) = code {
                let r = http_json(
                    agent
                        .post(t.http("/api/login"))
                        .header("Content-Type", "application/json")
                        .send(json!({ "code": code }).to_string()),
                );
                match r {
                    Ok(r) => session = r["token"].as_str().map(str::to_string),
                    // AI のアプリの設定に --code を書いたままだと、2回目からは使用済みになる。
                    // 前のログインの控えがあれば、それで入る（使えなければ、次の問い合わせで断られる）
                    Err(_) if session.is_some() => {}
                    Err(e) => return Err(e).context("ワンタイムパスワードでログインできませんでした（使用済みか、期限切れかもしれません）"),
                }
            }
            let mut req = agent.get(t.http("/api/projects"));
            if let Some(s) = &session {
                req = req.header("Authorization", format!("Bearer {s}"));
            }
            let info = http_json(req.call()).with_context(|| {
                format!("ホスト（{}）につなげません。komenagare が動いているか、URL と合言葉（k=）を確かめてください", t.authority)
            })?;
            Ok((session, info))
        })
        .await??;
        if info["auth"].as_str() == Some("otp") && info["me"].is_null() {
            bail!("このホストはワンタイムパスワードで入ります。画面の「招待」か komenagare otp new で「{name}」用に発行し、--code で渡してください（1回ログインすれば、次からは要りません）");
        }
        saved["session"] = json!(session);
        if let Some(f) = &file {
            if let Err(e) = write_private(f, &saved.to_string()) {
                eprintln!(
                    "ログインの控えを保存できませんでした（{}）: {e}",
                    f.display()
                );
            }
        }
        let projects = project_list(&info);
        let want = c.project.clone().or(target.project.clone());
        let chosen = match &want {
            Some(w) => projects.iter().find(|(id, n)| id == w || n == w),
            None if projects.len() == 1 => projects.first(),
            None => None,
        };
        let Some((pid, pname)) = chosen else {
            let names: Vec<&str> = projects.iter().map(|(_, n)| n.as_str()).collect();
            bail!(
                "プロジェクトを --project で選んでください（{}）",
                names.join("・")
            );
        };
        let project = Mutex::new((pid.clone(), pname.clone()));
        let hello = json!({
            "type": "hello", "protocol": crate::server::PROTOCOL, "name": name, "agent": true,
            "client_key": saved["client_key"], "session": session,
        });
        let (out, rx) = mpsc::unbounded_channel();
        let sh = Arc::new(Shared {
            st: Mutex::new(State::default()),
            out,
            notify: Notify::new(),
            name,
            instant: c.instant,
            media: Media::new(c.media, video),
            jobs: Jobs::default(),
            any_path: c.any_path,
            target,
            session: saved["session"].as_str().map(str::to_string),
            hello,
            project,
            asking: tokio::sync::Mutex::new(()),
        });
        tokio::spawn(conn_loop(sh.clone(), rx));
        Ok(Agent(sh))
    }

    /// 条件が成り立つまで待つ（成り立たなければ None）
    async fn wait_for<T>(
        &self,
        limit: Duration,
        mut f: impl FnMut(&mut State) -> Option<T>,
    ) -> Option<T> {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            let n = self.0.notify.notified();
            tokio::pin!(n);
            n.as_mut().enable();
            if let Some(v) = f(&mut self.0.st.lock().unwrap()) {
                return Some(v);
            }
            if tokio::time::timeout_at(deadline, n).await.is_err() {
                return f(&mut self.0.st.lock().unwrap());
            }
        }
    }

    /// つながっていて、止められていないのを待つ
    async fn ready(&self, limit: Duration) -> Result<(), String> {
        let r = self
            .wait_for(limit, |st| {
                if let Some(f) = &st.fatal {
                    return Some(Err(format!("ホストにつなげません: {f}")));
                }
                (st.connected && st.held.is_none()).then_some(Ok(()))
            })
            .await;
        match r {
            Some(r) => r,
            None => {
                let st = self.0.st.lock().unwrap();
                Err(match &st.held {
                    Some(by) => format!("一時停止中です（{by} さんが止めました）。再開されるまで書き込めません。wait_for_events で再開（resumed）を待つか、しばらくしてからやり直してください"),
                    None => "ホストにつながっていません（つなぎ直しています）。しばらくしてからやり直してください".into(),
                })
            }
        }
    }

    /// 見ている人（自動でない参加者）がいるか。いなければ、動きを見せるために待たない
    fn watched(&self) -> bool {
        let st = self.0.st.lock().unwrap();
        st.peers.iter().any(|p| !p.agent && p.id != st.me)
    }

    async fn pause(&self, ms: u64) {
        if !self.0.instant && ms > 0 {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
    }

    /// 自分の様子を変えて配る
    fn show(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.0.st.lock().unwrap());
        self.0.send_presence();
    }

    /// 道具が終わった。「いましていること」を keep だけ残してから、まだ動いている道具か「考えている」に替える。
    /// 次の道具が来ないまま THINK_MAX たったら消す（その間に次の道具を始めていたら、何もしない）
    fn settle(&self, seq: u64, keep: Duration) {
        let now = {
            let mut st = self.0.st.lock().unwrap();
            st.acts.retain(|a| a.seq != seq);
            st.act_seq
        };
        let sh = self.0.clone();
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        rt.spawn(async move {
            tokio::time::sleep(keep).await;
            // 替えたら true（新しい道具を始めていれば false）
            let set = |f: fn(&State) -> Option<Act>| {
                {
                    let mut st = sh.st.lock().unwrap();
                    if st.act_seq != now {
                        return false;
                    }
                    let next = f(&st);
                    st.shown = next;
                }
                sh.send_presence();
                true
            };
            let next = |st: &State| match st.acts.last() {
                Some(a) => Some(a.clone()),
                None => Some(Act::new("think", "考えています")),
            };
            if set(next) {
                tokio::time::sleep(THINK_MAX).await;
                set(|st| st.acts.last().cloned());
            }
        });
    }

    /// 変更セットを送って、ホストの返事（ack）を待つ
    async fn commit(&self, ops: Vec<Op>) -> Result<Committed, String> {
        self.ready(READY_WAIT).await?;
        let change = Change { id: uuid_v7(), ops };
        let id = change.id.clone();
        let text = json!({ "type": "change", "change": change }).to_string();
        {
            let mut st = self.0.st.lock().unwrap();
            st.sent.insert(id.clone());
            st.pending.insert(
                id.clone(),
                Pending {
                    text: text.clone(),
                    change: change.clone(),
                    ack: None,
                    abandoned: false,
                },
            );
        }
        // 待つのをやめたら（返事が無い・呼び出しが取り消された）取り下げる（あとから勝手に送られないように）
        let _waiting = Waiting {
            agent: self,
            id: &id,
        };
        self.0.send(text);
        let ack = self
            .wait_for(ACK_WAIT, |st| {
                if st.fatal.is_some() {
                    return Some(None);
                }
                st.pending.get(&id).and_then(|p| p.ack.clone()).map(Some)
            })
            .await
            .flatten();
        let st = self.0.st.lock().unwrap();
        let Some(ack) = ack else {
            return Err(match &st.held {
                Some(by) => format!("一時停止中です（{by} さんが止めました）。この変更は入っていません"),
                None => "ホストから返事がありません。この変更は入っていないかもしれません（list_comments で確かめてください）".into(),
            });
        };
        let conflicts: Vec<(&str, &str, HashSet<&str>)> = ack["conflicts"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| {
                (
                    c["id"].as_str().unwrap_or(""),
                    c["reason"].as_str().unwrap_or(""),
                    c["fields"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .collect(),
                )
            })
            .collect();
        let told = conflicts
            .iter()
            .map(|(id, reason, _)| {
                let why = match *reason {
                    "modified" => "ほかの人が先に変更していました",
                    "deleted" => "ほかの人が先に削除していました",
                    "exists" => "同じ id のコメントが既にあります",
                    _ => "衝突しました",
                };
                let now = st
                    .store
                    .get(id)
                    .map(|c| format!("。今の内容: {}", comment_json(c)));
                format!("{id}: {why}{}", now.unwrap_or_default())
            })
            .collect();
        // 衝突しなかった分だけが入っている（元に戻すときに使う）
        let applied = change
            .ops
            .into_iter()
            .filter_map(|op| {
                let Some((_, reason, bad)) = conflicts.iter().find(|c| c.0 == op.id()) else {
                    return Some(op);
                };
                match op {
                    Op::Update { id, before, after } if *reason == "modified" => {
                        let left = |mut f: Fields| {
                            f.t = f.t.filter(|_| !bad.contains("t"));
                            f.cmd = f.cmd.filter(|_| !bad.contains("cmd"));
                            f.text = f.text.filter(|_| !bad.contains("text"));
                            f
                        };
                        let (before, after) = (left(before), left(after));
                        (after != Fields::default()).then_some(Op::Update { id, before, after })
                    }
                    _ => None,
                }
            })
            .collect();
        Ok(Committed {
            applied,
            conflicts: told,
        })
    }

    /// 1件ずつ（多ければまとめて）カーソルを動かしながら送る。items は（見せる位置のコメント、op）。
    /// undo に名前を渡すと、入った変更を「元に戻す」に積む
    async fn act(
        &self,
        what: &str,
        items: Vec<(Comment, Op)>,
        select: bool,
        undo: Option<&str>,
        report: &Reporter,
    ) -> Acted {
        let n = items.len();
        let (chunk, wait) = if self.0.instant || !self.watched() {
            (n.max(1), 0)
        } else {
            // 元に戻す（undo が None）・消すときは、読むものが無いので速く
            let (budget, max) = if undo.is_some() && select {
                ACT_READ_MS
            } else {
                ACT_BUDGET_MS
            };
            let chunk = n.div_ceil(ACT_STEPS).max(1);
            let steps = n.div_ceil(chunk).max(1) as u64;
            (chunk, (budget / steps).clamp(140, max))
        };
        // 途中で取り消されても、入った分は元に戻せるようにする
        let mut acting = Acting {
            agent: self,
            undo,
            ops: vec![],
        };
        let mut r = Acted::default();
        for group in chunks(&items, chunk.min(CHUNK_OPS)) {
            if let Err(e) = self.ready(READY_WAIT).await {
                r.stopped = Some(e);
                break;
            }
            let at = &group[0].0;
            let ids = || group.iter().map(|(c, _)| c.id.clone()).take(200).collect();
            self.show(|st| {
                st.point(at.t, Some(at));
                let count = Some((r.done + group.len(), n));
                st.progress(|a| a.count = count);
                if !select {
                    st.sel = ids();
                }
            });
            // カーソルが着いたら書き、書いたあとの方を長く見せる（消すときは、消すものを先に見せる）
            let before = if select {
                wait * 35 / 100
            } else {
                wait * 6 / 10
            };
            self.pause(before).await;
            match self
                .commit(group.iter().map(|(_, op)| op.clone()).collect())
                .await
            {
                Ok(c) => {
                    r.conflicts.extend(c.conflicts);
                    acting.ops.extend(c.applied);
                }
                Err(e) => {
                    r.stopped = Some(e);
                    break;
                }
            }
            r.done += group.len();
            report.report(r.done as f64, n as f64, what);
            self.show(|st| st.sel = if select { ids() } else { vec![] });
            self.pause(wait - before).await;
        }
        drop(acting);
        r
    }

    /// ホストに聞いて、返事を待つ（history・tm_*）
    async fn ask(&self, msg: Value, limit: Duration) -> Result<Value, String> {
        let kind = msg["type"].as_str().unwrap_or("").to_string();
        let _one = self.0.asking.lock().await;
        let link = self
            .wait_for(READY_WAIT, |st| {
                (st.connected || st.fatal.is_some()).then(|| {
                    st.replies.remove(&kind);
                    st.fatal.clone()
                })
            })
            .await
            .ok_or("ホストにつながっていません（つなぎ直しています）。しばらくしてからやり直してください")?;
        if let Some(f) = link {
            return Err(format!("ホストにつなげません: {f}"));
        }
        self.0.send(msg.to_string());
        let r = self
            .wait_for(limit, |st| {
                if !st.connected {
                    return Some(Err(
                        "ホストとの接続が切れました。もう一度試してください".to_string()
                    ));
                }
                let r = st.replies.remove(&kind)?;
                // 前に待ちきれなかったものの返事は使わない
                (r["commit"] == msg["commit"]).then_some(Ok(r))
            })
            .await
            .ok_or("ホストから返事がありません")??;
        match r["error"].as_str() {
            Some(e) => Err(e.to_string()),
            None => Ok(r),
        }
    }

    /// AI が渡したパス（HTTP で動いているときは、置き場所の中だけ）
    fn local_path(&self, path: &str) -> Result<PathBuf, String> {
        let p = Path::new(path);
        if self.0.any_path {
            return Ok(p.to_path_buf());
        }
        let dir = self.0.media.dir();
        let inside = |p: &Path| Some(p.canonicalize().ok()?.starts_with(dir.canonicalize().ok()?));
        let p = dir.join(p);
        match inside(&p) {
            Some(true) => Ok(p),
            _ => Err(format!("--http で動いているので、開けるのは置き場所（{}）の中のファイルだけです（komenagare mcp の --media-dir で変えられます）", dir.display())),
        }
    }

    /// 道具を呼ぶ（MCP からも手動からも、ここを通る）
    pub async fn call(&self, name: &str, args: &Value, report: &Reporter) -> Reply {
        // 引数の名前の書き間違いに気づけるようにする（黙って無視すると、思ったのと違う範囲を直してしまう）
        if let Some(e) = tools::unknown_args(name, args) {
            return Reply::err(e);
        }
        // つながってすぐ、まだ中身が届いていないのに「コメントはありません」と答えない
        if ![
            "status",
            "wait_for_events",
            "list_projects",
            "switch_project",
        ]
        .contains(&name)
        {
            let first = self
                .wait_for(READY_WAIT, |st| match &st.fatal {
                    Some(f) => Some(Err(format!("ホストにつなげません: {f}"))),
                    None => st.synced.then_some(Ok(())),
                })
                .await;
            match first {
                Some(Ok(())) => {}
                Some(Err(e)) => return Reply::err(e),
                None => return Reply::err("ホストにつながっていません（つなぎ直しています）。しばらくしてからやり直してください"),
            }
        }
        // 何をしているか・どこを見ているかを、ほかの参加者に見せる
        let _doing = self.doing(name, args);
        let r = match name {
            "status" => Ok(self.tool_status()),
            "look" => self.tool_look(args).await,
            "wait_for_events" => self.tool_wait(args).await,
            "open_video" => self.tool_open_video(args).await,
            "get_frames" => self.tool_frames(args).await,
            "get_clip" => self.tool_clip(args, report).await,
            "get_audio" => self.tool_audio(args).await,
            "analyze_video" => self.tool_analyze(args, report).await,
            "get_transcript" => self.tool_transcript(args, report).await,
            "export_video" => self.tool_export_video(args, report).await,
            "list_comments" => self.tool_list(args),
            "add_comments" => self.tool_add(args, report).await,
            "update_comments" => self.tool_update(args, report).await,
            "delete_comments" => self.tool_delete(args, report).await,
            "bulk_edit" => self.tool_bulk(args, report).await,
            "check_comments" => self.tool_check(args).await,
            "import_comments" => self.tool_import(args, report).await,
            "export_comments" => self.tool_export(args).await,
            "undo" => self.tool_undo(args, false, report).await,
            "redo" => self.tool_undo(args, true, report).await,
            "history" => self.tool_history(args).await,
            "revert_changes" => self.tool_revert(args, report).await,
            "list_conflicts" => Ok(self.tool_conflicts()),
            "resolve_conflicts" => self.tool_resolve(args, report).await,
            "list_snapshots" => self.tool_snapshots(args).await,
            "show_snapshot" => self.tool_snapshot(args).await,
            "restore_snapshot" => self.tool_restore(args, report).await,
            "list_projects" => self.tool_projects().await,
            "switch_project" => self.tool_switch(args).await,
            _ => Err(format!("道具「{name}」はありません")),
        };
        r.unwrap_or_else(Reply::err)
    }
}

/// commit の結果
struct Committed {
    /// 実際に入った op
    applied: Vec<Op>,
    /// 衝突して入らなかったものの説明
    conflicts: Vec<String>,
}

/// act の結果
#[derive(Default)]
struct Acted {
    /// 送った op の数（衝突したものも含む）
    done: usize,
    conflicts: Vec<String>,
    /// 途中で止まった理由
    stopped: Option<String>,
}

/// commit が待っている変更
struct Waiting<'a> {
    agent: &'a Agent,
    id: &'a str,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut st = self.agent.0.st.lock().unwrap();
        // 返事がまだなら、待っていないことだけを覚えておく（遅れて来た返事を手元に当てるため）
        let done = st.pending.get(self.id).is_none_or(|p| p.ack.is_some()) || st.held.is_some();
        if done {
            st.pending.remove(self.id);
        } else if let Some(p) = st.pending.get_mut(self.id) {
            p.abandoned = true;
        }
    }
}

/// act が動いている間（途中で取り消されても、入った変更を「元に戻す」に積む）
struct Acting<'a> {
    agent: &'a Agent,
    undo: Option<&'a str>,
    ops: Vec<Op>,
}

impl Drop for Acting<'_> {
    fn drop(&mut self) {
        if let Some(label) = self.undo {
            let ops = std::mem::take(&mut self.ops);
            self.agent.0.st.lock().unwrap().push_undo(label, ops);
        }
    }
}

/// n 件ずつに分ける（本文が長ければ、送る大きさが CHUNK_BYTES を超えないように）
fn chunks(items: &[(Comment, Op)], n: usize) -> Vec<&[(Comment, Op)]> {
    let size = |op: &Op| {
        let f = |f: &Fields| {
            200 + f.text.as_ref().map_or(0, String::len) + f.cmd.as_ref().map_or(0, String::len)
        };
        match op {
            Op::Add { after, .. } => f(after),
            Op::Update { before, after, .. } => f(before) + f(after),
            Op::Delete { before, .. } => f(before),
        }
    };
    let mut out = vec![];
    let (mut start, mut bytes) = (0, 0);
    for (i, (_, op)) in items.iter().enumerate() {
        let b = size(op);
        if i > start && (i - start >= n || bytes + b > CHUNK_BYTES) {
            out.push(&items[start..i]);
            (start, bytes) = (i, 0);
        }
        bytes += b;
    }
    if start < items.len() {
        out.push(&items[start..]);
    }
    out
}

#[cfg(test)]
mod host_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// ホストにつながっていない参加者（送ったものは捨てる。中身は空で届いたことにする）
    pub(super) fn offline_agent() -> Agent {
        let (out, _) = mpsc::unbounded_channel();
        Agent(Arc::new(Shared {
            st: Mutex::new(State {
                synced: true,
                ..Default::default()
            }),
            out,
            notify: Notify::new(),
            name: "AI".into(),
            instant: true,
            media: Media::new(media::Options::default(), None),
            jobs: Jobs::default(),
            any_path: false,
            target: Target::parse("http://localhost:1").unwrap(),
            session: None,
            hello: json!({ "type": "hello" }),
            project: Mutex::new(("p".into(), "p".into())),
            asking: tokio::sync::Mutex::new(()),
        }))
    }

    #[test]
    fn target_from_url() {
        let t = Target::parse("http://127.0.0.1:8764/?k=abc%2B1&p=0195-x#t=3").unwrap();
        assert_eq!(t.authority, "127.0.0.1:8764");
        assert_eq!(t.token.as_deref(), Some("abc+1"));
        assert_eq!(t.project.as_deref(), Some("0195-x"));
        assert_eq!(t.ws("0195-x"), "ws://127.0.0.1:8764/ws?p=0195-x&k=abc%2B1");
        assert_eq!(
            t.http("/api/projects"),
            "http://127.0.0.1:8764/api/projects?k=abc%2B1"
        );
        let t = Target::parse("https://example.trycloudflare.com").unwrap();
        assert!(t.tls && t.token.is_none());
        assert_eq!(t.ws("a"), "wss://example.trycloudflare.com/ws?p=a");
        assert!(Target::parse("example.com").is_err());
        assert!(Target::parse("ftp://example.com").is_err());
        assert!(Target::parse("http://user@example.com").is_err());
    }

    #[test]
    fn times_and_commands() {
        assert_eq!(time_arg(&json!(12.345)), Some(12.35));
        assert_eq!(time_arg(&json!("1:23.5")), Some(83.5));
        assert_eq!(time_arg(&json!(-1)), None);
        assert_eq!(time_arg(&json!(1e9)), None);
        assert_eq!(time_arg(&json!(null)), None);
        assert_eq!(norm_cmd("  ue   red "), "ue red");
        assert_eq!(norm_text("a\r\nb\rc"), "a\nb\nc");
        let lane = crate::render::lane_group;
        assert_eq!((lane("ue red"), lane("big"), lane("red shita")), (0, 1, 2));
        // 同じ種類のものは、先に書いた方が有効（画面と同じ）
        assert_eq!(lane("shita ue"), 2);
        assert_eq!(fmt_time(83.456), "1:23.46");
    }

    /// ほかの人の変更・自分の変更の返事・一時停止が、手元の状態に正しく当たる
    #[test]
    fn messages_update_state() {
        let sh = offline_agent().0;
        sh.st.lock().unwrap().synced = false;
        sh.on_message(&json!({ "type": "snapshot", "you": 7, "name": "AI", "comments": [{ "id": "a", "t": 1.0, "cmd": "", "text": "x" }] }).to_string());
        assert!(sh.st.lock().unwrap().connected);
        // ほかの人の変更
        sh.on_message(&json!({ "type": "change", "author": "たろう", "change": { "id": "c1", "ops": [
            { "type": "update", "id": "a", "before": { "text": "x" }, "after": { "text": "y" } }] } }).to_string());
        {
            let mut st = sh.st.lock().unwrap();
            assert_eq!(st.store.get("a").unwrap().text, "y");
            assert_eq!(
                st.events.pop_front().unwrap()["updated"][0]["was"]["text"],
                json!("x")
            );
        }
        // 自分の変更は ack で手元に入る。衝突したものは fix の値にそろえる
        let change = Change {
            id: "m1".into(),
            ops: vec![
                Op::Add {
                    id: "b".into(),
                    after: Fields {
                        t: Some(2.0),
                        cmd: Some(String::new()),
                        text: Some("z".into()),
                    },
                },
                Op::Delete {
                    id: "a".into(),
                    before: Fields {
                        t: Some(1.0),
                        cmd: Some(String::new()),
                        text: Some("y".into()),
                    },
                },
            ],
        };
        sh.st.lock().unwrap().pending.insert(
            "m1".into(),
            Pending {
                text: "T".into(),
                change,
                ack: None,
                abandoned: false,
            },
        );
        // 一時停止: 断られた変更は、再開されたら送り直す
        sh.on_message(&json!({ "type": "held", "id": "m1", "by": "たろう" }).to_string());
        let r = sh.on_message(&json!({ "type": "peers", "peers": [{ "id": 7, "name": "AI", "agent": true, "held": "たろう" }] }).to_string());
        assert!(!r.contains(&"T".to_string()));
        assert_eq!(sh.st.lock().unwrap().held.as_deref(), Some("たろう"));
        let r = sh.on_message(&json!({ "type": "peers", "peers": [{ "id": 7, "name": "AI", "agent": true, "held": null }] }).to_string());
        assert!(r.contains(&"T".to_string()));
        sh.on_message(&json!({ "type": "ack", "id": "m1", "conflicts": [{ "id": "a", "reason": "modified", "fields": ["text"] }],
            "fix": [{ "id": "a", "comment": { "id": "a", "t": 1.0, "cmd": "", "text": "w" } }] }).to_string());
        let st = sh.st.lock().unwrap();
        assert!(st.held.is_none() && st.pending["m1"].ack.is_some());
        assert_eq!(st.store.get("b").unwrap().text, "z");
        assert_eq!(st.store.get("a").unwrap().text, "w");
        let kinds: Vec<&str> = st
            .events
            .iter()
            .filter_map(|e| e["kind"].as_str())
            .collect();
        assert_eq!(kinds, ["paused", "resumed"]);
    }
}
