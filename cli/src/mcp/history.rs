// SPDX-FileCopyrightText: 2026 Igarin
// SPDX-License-Identifier: Apache-2.0
//! 元に戻す・変更履歴・衝突・タイムマシン・プロジェクトの切り替え。

use super::edit::{add_op, delete_op, update_op};
use super::jobs::Reporter;
use super::*;
use crate::store::invert_ops;

/// ホストが覚えている最近の変更の数（server.rs の HISTORY_KEEP）
const HISTORY_MAX: u64 = 1000;
/// git の履歴を読む・戻すのを待つ時間
const GIT_WAIT: Duration = Duration::from_secs(45);

/// 時刻（ミリ秒）を読める形に
fn when(v: &Value) -> Value {
    match v.as_u64() {
        Some(ms) => json!(crate::output::format_utc(ms / 1000)),
        None => Value::Null,
    }
}

fn change_of(entry: &Value) -> Option<Change> {
    serde_json::from_value(entry["change"].clone()).ok()
}

/// op を当てる前後の、見せる位置のコメント（消えるものは今の内容）
fn with_places(store: &Store, ops: Vec<Op>) -> Vec<(Comment, Op)> {
    let mut store = store.clone();
    ops.into_iter()
        .map(|op| {
            let before = store.get(op.id()).cloned();
            let ch = Change {
                id: String::new(),
                ops: vec![op.clone()],
            };
            store.apply(&ch, false);
            let at = store
                .get(op.id())
                .cloned()
                .or(before)
                .unwrap_or_else(|| Comment {
                    id: op.id().to_string(),
                    t: 0.0,
                    cmd: String::new(),
                    text: String::new(),
                });
            (at, op)
        })
        .collect()
}

/// 今の中身に当てて、重なるところがあれば説明を返す（当てはしない）
fn overlaps(store: &Store, ops: &[Op]) -> Option<String> {
    let ch = Change {
        id: String::new(),
        ops: ops.to_vec(),
    };
    let bad = store.clone().apply(&ch, true).conflicts;
    if bad.is_empty() {
        return None;
    }
    let list: Vec<String> = bad
        .iter()
        .take(5)
        .map(|c| match store.get(&c.id) {
            Some(now) => format!("今の内容: {}", comment_json(now)),
            None => format!("{} は削除されています", c.id),
        })
        .collect();
    Some(format!(
        "その後の変更と重なるため、元に戻せません（{} 件）\n{}",
        bad.len(),
        list.join("\n")
    ))
}

/// 衝突の記録の項目（t・cmd・text）から
fn comment_from(v: &Value, id: &str) -> Option<Comment> {
    Some(Comment {
        id: id.to_string(),
        t: v["t"]
            .as_f64()
            .filter(|t| t.is_finite())?
            .clamp(0.0, TIME_MAX),
        cmd: norm_cmd(v["cmd"].as_str().unwrap_or("")),
        text: norm_text(v["text"].as_str().unwrap_or("")),
    })
}

impl Agent {
    /// 自分の操作を元に戻す（redo なら、やり直す）
    pub(super) async fn tool_undo(
        &self,
        args: &Value,
        redo: bool,
        to: &Reporter,
    ) -> Result<Reply, String> {
        let count = args["count"]
            .as_u64()
            .unwrap_or(1)
            .clamp(1, UNDO_KEEP as u64);
        let word = if redo {
            "やり直しました"
        } else {
            "元に戻しました"
        };
        let mut done: Vec<String> = vec![];
        for _ in 0..count {
            let (entry, items) = {
                let st = self.0.st.lock().unwrap();
                let Some(e) = (if redo { &st.redo } else { &st.undo }).last().cloned() else {
                    break;
                };
                let ops = if redo {
                    e.ops.clone()
                } else {
                    invert_ops(&e.ops)
                };
                if let Some(why) = overlaps(&st.store, &ops) {
                    done.push(format!("「{}」は{why}", e.label));
                    return Ok(Reply {
                        text: done.join("\n"),
                        error: true,
                        media: vec![],
                    });
                }
                (e, with_places(&st.store, ops))
            };
            let n = items.len();
            let what = if redo {
                "やり直しています"
            } else {
                "元に戻しています"
            };
            let r = self.act(what, items, true, None, to).await;
            {
                let mut st = self.0.st.lock().unwrap();
                let (from, dest) = {
                    let s = &mut *st;
                    match redo {
                        true => (&mut s.redo, &mut s.undo),
                        false => (&mut s.undo, &mut s.redo),
                    }
                };
                from.pop();
                // 途中で止まったら、済んだ分と残りに分けて積む（元に戻すのは後ろの op から）
                let k = r.done.min(n);
                let (rest, moved) = match redo {
                    true => (entry.ops[k..].to_vec(), entry.ops[..k].to_vec()),
                    false => (entry.ops[..n - k].to_vec(), entry.ops[n - k..].to_vec()),
                };
                for (list, ops) in [(from, rest), (dest, moved)] {
                    if !ops.is_empty() {
                        list.push(Undo {
                            label: entry.label.clone(),
                            ops,
                        });
                    }
                }
            }
            done.push(format!("「{}」を{word}", entry.label));
            done.extend(r.conflicts);
            if let Some(e) = r.stopped {
                done.push(format!("途中で止まりました（{}/{n} 件）: {e}", r.done));
                return Ok(Reply {
                    text: done.join("\n"),
                    error: true,
                    media: vec![],
                });
            }
        }
        if done.is_empty() {
            return Err(match redo {
                true => "これ以上やり直せません".into(),
                false => "これ以上元に戻せません（この接続で自分がした操作だけを戻せます。ほかは history と revert_changes で）".into(),
            });
        }
        let st = self.0.st.lock().unwrap();
        done.push(format!(
            "あと {} 回戻せます・{} 回やり直せます",
            st.undo.len(),
            st.redo.len()
        ));
        Ok(Reply::ok(done.join("\n")))
    }

    async fn entries(&self, limit: u64) -> Result<Vec<Value>, String> {
        let r = self
            .ask(json!({ "type": "history", "limit": limit }), ACK_WAIT)
            .await?;
        Ok(r["entries"].as_array().cloned().unwrap_or_default())
    }

    /// ホストが覚えている最近の変更（新しい順）
    pub(super) async fn tool_history(&self, args: &Value) -> Result<Reply, String> {
        let limit = args["limit"].as_u64().unwrap_or(20).clamp(1, HISTORY_MAX) as usize;
        let id = match args["id"].as_str() {
            // 消えたコメントも調べられるよう、見つからなければ渡されたとおりに探す
            Some(id) => {
                let found = self.0.st.lock().unwrap().find(id).map(|c| c.id);
                Some(found.unwrap_or_else(|_| id.trim().to_ascii_lowercase()))
            }
            None => None,
        };
        let author = args["author"].as_str();
        let before = args["before_rev"].as_u64();
        let filtered = id.is_some() || author.is_some() || before.is_some();
        let list = self
            .entries(if filtered { HISTORY_MAX } else { limit as u64 })
            .await?;
        let mut out = vec![];
        for e in &list {
            let Some(change) = change_of(e) else { continue };
            if author.is_some_and(|a| e["author"] != a)
                || before.is_some_and(|b| e["rev"].as_u64().is_none_or(|r| r >= b))
            {
                continue;
            }
            let ops: Vec<Op> = match &id {
                Some(id) => change
                    .ops
                    .iter()
                    .filter(|o| o.id().starts_with(id.as_str()))
                    .cloned()
                    .collect(),
                None => change.ops.clone(),
            };
            if ops.is_empty() {
                continue;
            }
            let mut o = describe_ops(None, &ops, 5);
            o["rev"] = e["rev"].clone();
            o["time"] = when(&e["time"]);
            o["author"] = e["author"].clone();
            out.push(o.to_string());
            if out.len() == limit {
                break;
            }
        }
        if out.is_empty() {
            return Ok(Reply::ok("（当てはまる変更はありません。ホストが覚えているのは最近の 1000 件です。それより前は list_snapshots で）"));
        }
        Ok(Reply::ok(out.join("\n")))
    }

    /// 履歴の変更を取り消す（その変更だけを打ち消す新しい変更を送る。git revert と同じ）
    pub(super) async fn tool_revert(&self, args: &Value, to: &Reporter) -> Result<Reply, String> {
        let revs: HashSet<u64> = args["revs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_u64)
            .collect();
        if revs.is_empty() {
            return Err("revs（history で出る rev の並び）を指定してください".into());
        }
        // 新しい変更から順に打ち消す
        let mut picked: Vec<(u64, Vec<Op>)> = self
            .entries(HISTORY_MAX)
            .await?
            .iter()
            .filter_map(|e| Some((e["rev"].as_u64()?, change_of(e)?.ops)))
            .filter(|(rev, _)| revs.contains(rev))
            .collect();
        picked.sort_by_key(|(rev, _)| std::cmp::Reverse(*rev));
        if picked.len() < revs.len() {
            let mut lost: Vec<String> = revs
                .iter()
                .filter(|r| picked.iter().all(|(p, _)| p != *r))
                .map(u64::to_string)
                .collect();
            lost.sort();
            return Err(format!(
                "rev {} の変更は見つかりません（ホストが覚えているのは最近の 1000 件です）",
                lost.join("・")
            ));
        }
        let items = {
            let st = self.0.st.lock().unwrap();
            let ops: Vec<Op> = picked.iter().flat_map(|(_, ops)| invert_ops(ops)).collect();
            if let Some(why) = overlaps(&st.store, &ops) {
                return Err(why);
            }
            // 同じコメントを何度も変えていても1つにまとめる
            let mut next = st.store.clone();
            let ch = Change {
                id: String::new(),
                ops,
            };
            next.apply(&ch, true);
            with_places(&st.store, st.store.ops_to(&next))
        };
        if items.is_empty() {
            return Ok(Reply::ok(
                "もう元に戻っています（変わるところがありませんでした）",
            ));
        }
        Ok(self.write("取り消し", items, true, true, to).await)
    }

    /// ほかの人の変更と重なったもの（自分の分と、ホストに預けられたもの）
    pub(super) fn tool_conflicts(&self) -> Reply {
        let st = self.0.st.lock().unwrap();
        let mine = st.my_conflicts.iter().map(|r| (r, false));
        let shared = st.conflicts.iter().map(|r| (r, true));
        let out: Vec<String> = mine
            .chain(shared)
            .map(|(r, shared)| {
                let id = r["id"].as_str().unwrap_or("");
                json!({
                    "key": r["key"], "comment": id, "kind": r["opType"], "reason": r["reason"], "at": when(&r["at"]),
                    "author": if shared { r["author"].clone() } else { json!(st.my_name) }, "shared": shared,
                    "original": r["base"], "wanted": r["mine"], "now": st.store.get(id).map(comment_json),
                })
                .to_string()
            })
            .collect();
        if out.is_empty() {
            return Reply::ok("衝突はありません");
        }
        Reply::ok(out.join("\n"))
    }

    /// 衝突をどうするか決める（js/app.js の conflictResolve と同じ）
    pub(super) async fn tool_resolve(&self, args: &Value, to: &Reporter) -> Result<Reply, String> {
        let action = args["action"].as_str().unwrap_or("");
        if !["mine", "keep", "both", "later"].contains(&action) {
            return Err("action は mine・keep・both・later のどれかを指定してください".into());
        }
        let keys: Vec<&str> = args["keys"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let (mut items, mut shared, mut recs) = (vec![], vec![], vec![]);
        {
            let st = self.0.st.lock().unwrap();
            for key in &keys {
                let find = |l: &[Value]| l.iter().find(|r| r["key"] == *key).cloned();
                let (rec, theirs) = match find(&st.my_conflicts) {
                    Some(r) => (r, false),
                    None => (
                        find(&st.conflicts).ok_or(format!(
                            "衝突「{key}」はありません（list_conflicts で確かめてください）"
                        ))?,
                        true,
                    ),
                };
                let id = rec["id"].as_str().unwrap_or("").to_string();
                let now = st.store.get(&id);
                let wanted = comment_from(&rec["mine"], &id);
                match (action, now) {
                    ("mine", Some(c)) if rec["opType"] == "delete" => {
                        items.push((c.clone(), delete_op(c)))
                    }
                    ("mine", Some(c)) => {
                        let n = wanted.ok_or("衝突の記録を読めません")?;
                        if let Some(op) = update_op(c, &n) {
                            items.push((n, op));
                        }
                    }
                    ("mine", None) if rec["opType"] != "delete" => {
                        let n = wanted.ok_or("衝突の記録を読めません")?;
                        items.push((n.clone(), add_op(&n)));
                    }
                    ("both", _) => {
                        let mut n = wanted.ok_or(
                            "消そうとした変更なので、両方残すことはできません（mine か keep）",
                        )?;
                        n.id = uuid_v7();
                        items.push((n.clone(), add_op(&n)));
                    }
                    _ => {}
                }
                if theirs {
                    shared.push(key.to_string());
                }
                recs.push(rec);
            }
        }
        if recs.is_empty() {
            return Err("keys（list_conflicts で出る key の並び）を指定してください".into());
        }
        // ホストに預けた衝突を片づけるのも書き込みなので、止められている間はしない
        self.ready(READY_WAIT).await?;
        if action == "later" {
            // ホストに預けて、ほかの参加者にも選んでもらう
            for part in recs.chunks(100) {
                self.0
                    .send(json!({ "type": "conflict_add", "conflicts": part }).to_string());
            }
            return Ok(Reply::ok(format!(
                "{} 件をほかの参加者にも見えるようにしました（だれが選んでもかまいません）",
                recs.len()
            )));
        }
        let mut r = match items.is_empty() {
            true => Reply::ok(""),
            false => self.write("衝突の解決", items, true, true, to).await,
        };
        if r.error {
            return Ok(r);
        }
        if !shared.is_empty() {
            self.0
                .send(json!({ "type": "conflict_done", "keys": shared }).to_string());
        }
        {
            let mut st = self.0.st.lock().unwrap();
            let done = |r: &Value| recs.iter().any(|x| x["key"] == r["key"]);
            st.my_conflicts.retain(|r| !done(r));
            st.conflicts.retain(|r| !done(r));
        }
        r.text = format!("{} 件の衝突を片づけました\n{}", recs.len(), r.text)
            .trim_end()
            .to_string();
        Ok(r)
    }

    /// git に残っている前の状態の一覧
    pub(super) async fn tool_snapshots(&self, args: &Value) -> Result<Reply, String> {
        let limit = args["limit"].as_u64().unwrap_or(30).clamp(1, 5000) as usize;
        let offset = args["offset"].as_u64().unwrap_or(0) as usize;
        let query = args["query"].as_str().unwrap_or("").to_lowercase();
        let r = self
            .ask(json!({ "type": "tm_log" }), GIT_WAIT)
            .await
            .map_err(time_machine_help)?;
        let list: Vec<&Value> = r["commits"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|c| {
                query.is_empty()
                    || ["subject", "author"]
                        .iter()
                        .any(|k| c[*k].as_str().unwrap_or("").to_lowercase().contains(&query))
            })
            .collect();
        let mut out: Vec<String> = list
            .iter()
            .skip(offset)
            .take(limit)
            .map(|c| {
                json!({ "commit": c["id"], "time": when(&c["time"]), "author": c["author"], "subject": c["subject"] })
                    .to_string()
            })
            .collect();
        let shown = offset + out.len();
        if list.is_empty() {
            out.push("（当てはまるものはありません）".into());
        } else if shown < list.len() {
            out.push(format!(
                "（{} 件のうち {} 件。続きは offset: {shown}）",
                list.len(),
                out.len()
            ));
        }
        Ok(Reply::ok(out.join("\n")))
    }

    async fn snapshot(&self, args: &Value) -> Result<(String, Store), String> {
        let commit = args["commit"]
            .as_str()
            .filter(|c| !c.is_empty())
            .ok_or("commit（list_snapshots で出るもの）を指定してください")?;
        let r = self
            .ask(json!({ "type": "tm_show", "commit": commit }), GIT_WAIT)
            .await
            .map_err(time_machine_help)?;
        let comments: Vec<Comment> = serde_json::from_value(r["comments"].clone())
            .map_err(|_| "そのときのコメントを読めませんでした")?;
        Ok((commit.to_string(), Store::new(comments)))
    }

    /// 前の状態を見る（既定は今との違い。full なら全部）
    pub(super) async fn tool_snapshot(&self, args: &Value) -> Result<Reply, String> {
        let (commit, then) = self.snapshot(args).await?;
        let limit = args["limit"].as_u64().unwrap_or(100).clamp(1, 5000) as usize;
        if args["full"].as_bool() == Some(true) {
            let offset = args["offset"].as_u64().unwrap_or(0) as usize;
            let all = then.sorted();
            let mut out: Vec<String> = all
                .iter()
                .skip(offset)
                .take(limit)
                .map(|c| comment_json(c).to_string())
                .collect();
            let shown = offset + out.len();
            if shown < all.len() {
                out.push(format!("（{} 件。続きは offset: {shown}）", all.len()));
            }
            return Ok(Reply::ok(out.join("\n")));
        }
        let st = self.0.st.lock().unwrap();
        // 今の中身をそのときに戻すと何が変わるか、の形で見せる
        let ops = st.store.ops_to(&then);
        let mut d = describe_ops(Some(&st.store), &ops, limit);
        d["commit"] = json!(commit);
        d["comments_then"] = json!(then.len());
        d["comments_now"] = json!(st.store.len());
        d["note"] = json!("restore_snapshot で戻すと、added が足され、updated の was が now になり、deleted が消えます");
        Ok(Reply::ok(d.to_string()))
    }

    /// 前の状態に戻す（全部か、ids のコメントだけ）
    pub(super) async fn tool_restore(&self, args: &Value, to: &Reporter) -> Result<Reply, String> {
        if let Some(ids) = args["ids"].as_array() {
            let (_, then) = self.snapshot(args).await?;
            let items = {
                let st = self.0.st.lock().unwrap();
                let mut want = HashSet::new();
                for id in ids {
                    let id = id.as_str().unwrap_or("").trim().to_ascii_lowercase();
                    let hit = then.get(&id).or(st.store.get(&id));
                    want.insert(
                        hit.ok_or(format!("id「{id}」のコメントは、そのときも今もありません（id は省略せずに指定してください）"))?
                            .id
                            .clone(),
                    );
                }
                let ops: Vec<Op> = st
                    .store
                    .ops_to(&then)
                    .into_iter()
                    .filter(|o| want.contains(o.id()))
                    .collect();
                with_places(&st.store, ops)
            };
            if items.is_empty() {
                return Ok(Reply::ok(
                    "そのときと同じ内容です（変わるところがありませんでした）",
                ));
            }
            return Ok(self.write("復元", items, true, true, to).await);
        }
        let commit = args["commit"]
            .as_str()
            .filter(|c| !c.is_empty())
            .ok_or("commit（list_snapshots で出るもの）を指定してください")?;
        self.ready(READY_WAIT).await?;
        let r = self
            .ask(json!({ "type": "tm_restore", "commit": commit }), GIT_WAIT)
            .await
            .map_err(time_machine_help)?;
        if r["rev"].is_null() {
            return Ok(Reply::ok(
                "そのときと同じ内容です（変わるところがありませんでした）",
            ));
        }
        // 自分が頼んだ復元なので、ほかの人の変更としては知らせない
        let rev = r["rev"].clone();
        let mine = |e: &Value| e["kind"] == "change" && e["rev"] == rev;
        let ev = self
            .wait_for(ACK_WAIT, |st| st.events.iter().find(|e| mine(e)).cloned())
            .await
            .unwrap_or_default();
        self.show(|st| {
            st.events.retain(|e| !mine(e));
            // 戻ったコメントを選んで見せる
            let ids = ["added", "updated"]
                .iter()
                .flat_map(|k| ev[*k].as_array().into_iter().flatten())
                .filter_map(|c| c["id"].as_str().map(str::to_string));
            st.sel = ids.collect();
            let first = st.sel.first().and_then(|id| st.store.get(id)).cloned();
            if let Some(c) = first {
                st.point(c.t, Some(&c));
            }
        });
        Ok(Reply::ok(format!(
            "{} 件のコメントを {} の状態に戻しました（新しい変更として記録しました。やめるときは revert_changes の revs に {rev}）",
            r["count"], commit.chars().take(7).collect::<String>()
        )))
    }

    async fn projects(&self) -> Result<Vec<(String, String, Vec<Value>)>, String> {
        let (url, session) = (self.0.target.http("/api/projects"), self.0.session.clone());
        let info = tokio::task::spawn_blocking(move || {
            let mut req = http_agent().get(url);
            if let Some(s) = &session {
                req = req.header("Authorization", format!("Bearer {s}"));
            }
            http_json(req.call())
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("プロジェクトの一覧を読めません: {e:#}"))?;
        let peers = |id: &str| {
            let list = info["projects"].as_array().into_iter().flatten();
            let p = list.into_iter().find(|p| p["id"] == id);
            p.and_then(|p| p["peers"].as_array().cloned())
                .unwrap_or_default()
        };
        Ok(project_list(&info)
            .into_iter()
            .map(|(id, name)| {
                let p = peers(&id);
                (id, name, p)
            })
            .collect())
    }

    pub(super) async fn tool_projects(&self) -> Result<Reply, String> {
        let now = self.0.project.lock().unwrap().0.clone();
        let out: Vec<String> = self
            .projects()
            .await?
            .into_iter()
            .map(|(id, name, peers)| {
                json!({ "name": name, "id": id, "participants": peers, "current": id == now })
                    .to_string()
            })
            .collect();
        Ok(Reply::ok(out.join("\n")))
    }

    pub(super) async fn tool_switch(&self, args: &Value) -> Result<Reply, String> {
        let want = args["project"]
            .as_str()
            .ok_or("project（名前か id）を指定してください")?;
        let list = self.projects().await?;
        let Some((id, name, _)) = list.iter().find(|(id, n, _)| id == want || n == want) else {
            let names: Vec<&str> = list.iter().map(|p| p.1.as_str()).collect();
            return Err(format!(
                "プロジェクト「{want}」はありません（{}）",
                names.join("・")
            ));
        };
        {
            let mut now = self.0.project.lock().unwrap();
            if now.0 == *id && self.0.st.lock().unwrap().connected {
                return Ok(Reply::ok(format!("もう {name} を開いています")));
            }
            *now = (id.clone(), name.clone());
            // 前のプロジェクトのもの（コメント・元に戻す・出来事など）は持ち越さない
            *self.0.st.lock().unwrap() = State::default();
        }
        // 動画はプロジェクトごとに違うので閉じる
        let had_video = self.0.media.video().is_some();
        self.0.media.set_video(None);
        let _ = self.0.out.send(Out::Reconnect);
        self.wait_for(READY_WAIT, |st| match &st.fatal {
            Some(f) => Some(Err(f.clone())),
            None => st.synced.then_some(Ok(())),
        })
        .await
        .ok_or("切り替えた先につながりません（つなぎ直しています）")??;
        let n = self.0.st.lock().unwrap().store.len();
        Ok(Reply::ok(format!(
            "{name} に切り替えました（コメント {n} 件）{}",
            if had_video {
                "。動画は閉じたので、このプロジェクトの動画を open_video で開いてください"
            } else {
                ""
            }
        )))
    }
}

/// タイムマシンを使えないときの案内を足す
fn time_machine_help(e: String) -> String {
    if e.contains("タイムマシンを使えません") {
        format!("{e}。ホストを --otp --remote git で起動し、--remote-users にこの参加者の名前を入れてもらう必要があります。最近の変更なら history と revert_changes で戻せます")
    } else {
        e
    }
}
