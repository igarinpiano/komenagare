// SPDX-FileCopyrightText: 2026 Igarin
// SPDX-License-Identifier: Apache-2.0
//! 様子を見る・見せる・待つ道具と、動画（見る・聞く・書き出す）の道具。

use super::edit::opt_time;
use super::jobs::{Progress, Reporter};
use super::media::Video;
use super::*;

/// 一度に渡すコマ（画像）の数の上限
const FRAMES_MAX: u64 = 16;
/// 切り出す動画の長さの上限（秒）
const CLIP_MAX: f64 = 600.0;
/// 結果に埋め込む動画・音声の大きさの上限（バイト。base64 にすると 4/3 倍になる）
const EMBED_MAX: u64 = 24 << 20;
/// 時間のかかる仕事を1回の呼び出しで待つ時間（終わらなければ途中と返す）
const JOB_WAIT: Duration = Duration::from_secs(45);
/// 出来事が起きてから、続けて起きるものを待つ時間（範囲選択のように、少しずつ変わるものをまとめて返す）
const SETTLE: Duration = Duration::from_millis(250);

const NO_VIDEO: &str = "動画が開かれていません（open_video で開くか、komenagare mcp を --video 動画ファイル 付きで起動してください）";

/// 道具が動いている間
pub(super) struct Doing<'a> {
    agent: &'a Agent,
    seq: u64,
    keep: Duration,
}

impl Drop for Doing<'_> {
    fn drop(&mut self) {
        self.agent.settle(self.seq, self.keep);
    }
}

impl Agent {
    /// 道具がいましていることを見せる。見る時刻（from・times の初め）があれば、そこへ動く
    pub(super) fn doing(&self, name: &str, args: &Value) -> Option<Doing<'_>> {
        let (kind, note) = tools::doing(name, args)?;
        let waiting = name == "wait_for_events";
        // 待っているだけなら、ほかに動いている道具の方を見せておく
        if waiting && !self.0.st.lock().unwrap().acts.is_empty() {
            return None;
        }
        let at = time_arg(&args["from"])
            .or_else(|| time_arg(&args["times"][0]))
            .or_else(|| time_arg(&args["filter"]["from"]));
        let mut seq = 0;
        self.show(|st| {
            seq = st.begin(Act::new(kind, note));
            if let Some(t) = at {
                st.point(t, None);
            }
        });
        Some(Doing {
            agent: self,
            seq,
            keep: if waiting { Duration::ZERO } else { ACT_KEEP },
        })
    }

    /// 時間のかかる仕事。1回の呼び出しで終わらなければ、途中であることを返す
    async fn long<F, Fut>(
        &self,
        key: &str,
        keep: bool,
        what: &str,
        report: &Reporter,
        start: F,
    ) -> Result<Result<Value, Reply>, String>
    where
        F: FnOnce(Progress) -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<Value>> + Send + 'static,
    {
        // 進み具合を、見ている人にも出す
        let tick = |ratio: f64| {
            let percent = Some((ratio * 100.0) as u32);
            self.show(|st| st.progress(|a| a.percent = percent));
        };
        let r = self
            .0
            .jobs
            .run(key, keep, JOB_WAIT, report, what, &tick, start)
            .await?;
        Ok(r.map_err(|ratio| {
            Reply::ok(format!(
                "{what}はまだ途中です（{:.0}%）。同じ引数でもう一度呼ぶと、続きを待ちます",
                ratio * 100.0
            ))
        }))
    }

    pub(super) fn tool_status(&self) -> Reply {
        let video = self.0.media.video();
        let own = video.as_ref().and_then(|v| v.duration);
        let project = self.0.project.lock().unwrap().1.clone();
        let st = self.0.st.lock().unwrap();
        let peers: Vec<Value> = st
            .peers
            .iter()
            .filter(|p| p.id != st.me)
            .map(|p| {
                let s = st.presence.get(&p.id);
                let d = s.and_then(|s| s["video"]["d"].as_f64());
                json!({
                    "name": p.name, "agent": p.agent, "paused": p.held.is_some(),
                    "playhead": s.and_then(|s| s["t"].as_f64()), "playing": s.map(|s| s["playing"] == json!(true)),
                    "selected": s.map(|s| st.selected(s)).unwrap_or_default(), "video_duration": d,
                    // 違う動画を開いていると、時刻が合わない
                    "different_video": matches!((own, d), (Some(a), Some(b)) if (a - b).abs() > 1.0),
                })
            })
            .collect();
        Reply::ok(
            json!({
                "connected": st.connected, "error": st.fatal,
                "you": if st.my_name.is_empty() { &self.0.name } else { &st.my_name },
                "project": project,
                "paused_by": st.held,
                "comments": st.store.len(),
                "your_playhead": st.t, "your_selection": st.sel,
                "video": video.as_ref().map(|v| v.describe()),
                "participants": peers,
                "can_undo": st.undo.len(), "can_redo": st.redo.len(),
                "conflicts": st.my_conflicts.len() + st.conflicts.len(),
                "time_machine": st.remote.is_some(),
                "unread_events": st.events.len(),
                "files_dir": self.0.media.dir().display().to_string(),
            })
            .to_string(),
        )
    }

    pub(super) async fn tool_look(&self, args: &Value) -> Result<Reply, String> {
        let t = opt_time(args, "t")?;
        let mut sel = vec![];
        {
            let st = self.0.st.lock().unwrap();
            for id in args["select"].as_array().into_iter().flatten() {
                sel.push(st.find(id.as_str().unwrap_or(""))?);
            }
        }
        // 時刻が無ければ、選んだコメントの先頭へ
        let t = t.or(sel.first().map(|c| c.t));
        let note = args["note"].as_str().map(|s| clip_chars(s.trim(), 60));
        let has_sel = !args["select"].is_null();
        self.show(|st| {
            if let Some(t) = t {
                st.point(t, sel.first());
            }
            if has_sel {
                st.sel = sel.iter().map(|c| c.id.clone()).take(200).collect();
            }
            if let Some(n) = note {
                st.say = n;
            }
        });
        let mut said = String::new();
        if args["call"].as_bool() == Some(true) {
            let st = self.0.st.lock().unwrap();
            self.0
                .send(json!({ "type": "call", "state": { "t": st.t, "sel": st.sel } }).to_string());
            said = "。ほかの参加者に「ここ見て」を送りました".into();
        }
        self.pause(350).await;
        let st = self.0.st.lock().unwrap();
        Ok(Reply::ok(format!(
            "再生位置 {}・選択 {} 件{said}",
            fmt_time(st.t),
            st.sel.len()
        )))
    }

    pub(super) async fn tool_wait(&self, args: &Value) -> Result<Reply, String> {
        let limit = args["timeout"].as_f64().unwrap_or(30.0).clamp(0.0, 50.0);
        let kinds: Option<HashSet<String>> = args["kinds"].as_array().map(|l| {
            l.iter()
                .filter_map(|k| k.as_str().map(str::to_string))
                .collect()
        });
        let want = |e: &Value| {
            kinds
                .as_ref()
                .is_none_or(|k| e["kind"].as_str().is_some_and(|x| k.contains(x)))
        };
        let seen = self
            .wait_for(Duration::from_secs_f64(limit), |st| {
                (st.dropped > 0 || st.events.iter().any(want)).then_some(())
            })
            .await;
        if seen.is_none() {
            return Ok(Reply::ok("（何も起きませんでした）"));
        }
        tokio::time::sleep(SETTLE).await;
        let mut st = self.0.st.lock().unwrap();
        let (got, rest): (Vec<Value>, Vec<Value>) = st.events.drain(..).partition(want);
        st.events = rest.into();
        let mut out: Vec<String> = got.iter().map(Value::to_string).collect();
        let dropped = std::mem::take(&mut st.dropped);
        if dropped > 0 {
            out.insert(0, json!({ "kind": "dropped", "count": dropped,
                "hint": "溜まりすぎて古い出来事を捨てました。list_comments で今の内容を読み直してください" }).to_string());
        }
        // 待っている間に、選び直しが取り消された（何も選んでいない）
        if out.is_empty() {
            out.push("（何も起きませんでした）".into());
        }
        Ok(Reply::ok(out.join("\n")))
    }

    pub(super) async fn tool_open_video(&self, args: &Value) -> Result<Reply, String> {
        let path = args["path"]
            .as_str()
            .ok_or("path（動画ファイルの場所）を指定してください")?;
        let path = self.local_path(path)?;
        let v = tokio::task::spawn_blocking(move || Video::open(&path))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("{e:#}"))?;
        let d = v.describe();
        self.0.media.set_video(Some(v));
        self.0.send_presence();
        let warn = {
            let own = self.0.video_d();
            let st = self.0.st.lock().unwrap();
            let other = st
                .presence
                .values()
                .filter_map(|p| p["video"]["d"].as_f64())
                .find(|d| own.is_some_and(|o| (o - d).abs() > 1.0));
            other.map(|d| format!("\n注意: ほかの参加者が開いている動画（長さ {}）とは違うようです。時刻がずれるかもしれません", fmt_time(d)))
        };
        Ok(Reply::ok(format!(
            "開きました: {d}{}",
            warn.unwrap_or_default()
        )))
    }

    pub(super) async fn tool_frames(&self, args: &Value) -> Result<Reply, String> {
        let comments = args["comments"].as_bool() == Some(true);
        if self.0.media.video().is_none() && !comments {
            return Err(format!("{NO_VIDEO}。comments: true なら、動画が無くてもコメントだけを黒い画面に出して見られます"));
        }
        let width = args["width"].as_u64().unwrap_or(640).clamp(64, 1920);
        let mut times = vec![];
        if let Some(list) = args["times"].as_array().filter(|l| !l.is_empty()) {
            if list.len() as u64 > FRAMES_MAX {
                return Err(format!("一度に出せるコマは {FRAMES_MAX} 枚までです"));
            }
            for t in list {
                times.push(time_arg(t).ok_or("times（秒か \"1:23.45\" の並び）を読めません")?);
            }
        } else {
            let from = opt_time(args, "from")?
                .ok_or("from（秒か \"1:23.45\"）か times を指定してください")?;
            let to = opt_time(args, "to")?.unwrap_or(from).max(from);
            let count = match args["count"].as_u64() {
                Some(n) => n.clamp(1, FRAMES_MAX),
                None if to > from => 6,
                None => 1,
            };
            // 範囲なら等間隔に（両端を含む）
            times.extend((0..count).map(|i| match count {
                1 => from,
                _ => from + (to - from) * i as f64 / (count - 1) as f64,
            }));
        }
        let items = comments.then(|| self.items());
        let mut out = Reply::ok(String::new());
        let mut shown = vec![];
        let mut failed = String::new();
        for t in times {
            match self.0.media.frame(t, width, items.as_deref()).await {
                Ok(data) => {
                    out.media.push(Attached::Jpeg(data));
                    shown.push(fmt_time(t));
                    self.show(|st| st.point(t, None));
                }
                Err(e) if out.media.is_empty() => return Err(format!("{e:#}")),
                Err(e) => {
                    failed = format!("。{e:#}");
                    break;
                }
            }
        }
        out.text = format!(
            "{} 枚のコマ（順に {}）{}{failed}",
            shown.len(),
            shown.join("、"),
            if comments {
                "。コメントを重ねています（文字の幅は画面と少し違うことがあります）"
            } else {
                ""
            }
        );
        Ok(out)
    }

    /// 範囲の引数（from < to で、長さの上限まで）
    fn range(&self, args: &Value) -> Result<(f64, f64), String> {
        let (Some(from), Some(to)) = (opt_time(args, "from")?, opt_time(args, "to")?) else {
            return Err("from と to（秒か \"1:23.45\"）を指定してください".into());
        };
        if to <= from || to - from > CLIP_MAX {
            return Err(format!(
                "範囲は from < to で、{CLIP_MAX} 秒までにしてください"
            ));
        }
        Ok((from, to))
    }

    /// 始めてからコメントが変わっていたら、そのことを添える（途中と返して、あとで続きを渡したときなど）
    fn stale(&self, started: &Value) -> &'static str {
        if started.is_null() || *started == json!(self.contents()) {
            ""
        } else {
            "。注意: 始めたあとに変わったコメントは入っていません（入れるには、もう一度呼んでください）"
        }
    }

    fn attach(&self, mut text: String, path: PathBuf, mime: &'static str, embed: bool) -> Reply {
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        text += &format!(": {}（{} kB）", path.display(), size.div_ceil(1000));
        let mut out = Reply::ok(text);
        if embed && size > EMBED_MAX {
            out.text +=
                "。大きいので結果には埋め込みませんでした（範囲を短くするか、小さくしてください）";
        } else if embed {
            out.media.push(Attached::File { path, mime });
        }
        out
    }

    pub(super) async fn tool_clip(&self, args: &Value, to: &Reporter) -> Result<Reply, String> {
        if self.0.media.video().is_none() {
            return Err(NO_VIDEO.into());
        }
        let (from, end) = self.range(args)?;
        let height = args["height"].as_u64().unwrap_or(360).clamp(120, 1080) as u32;
        let audio = args["audio"].as_bool() != Some(false);
        let items = (args["comments"].as_bool() == Some(true)).then(|| self.items());
        let with = items.is_some();
        let now = with.then(|| self.contents());
        let sh = self.0.clone();
        let r = self
            .long(
                &format!("clip {from} {end} {height} {audio} {with}"),
                false,
                "切り出し",
                to,
                |p| async move {
                    let path = sh.media.clip(from, end, height, audio, items, &p).await?;
                    Ok(json!({ "path": path, "contents": now }))
                },
            )
            .await?;
        Ok(match r {
            Err(pending) => pending,
            Ok(v) => self.attach(
                format!(
                    "{}〜{} を切り出しました（高さ {height}px まで、音声{}、コメント{}）{}",
                    fmt_time(from),
                    fmt_time(end),
                    if audio { "あり" } else { "なし" },
                    if with { "あり" } else { "なし" },
                    self.stale(&v["contents"])
                ),
                PathBuf::from(v["path"].as_str().unwrap_or("")),
                "video/mp4",
                args["embed"].as_bool() == Some(true),
            ),
        })
    }

    pub(super) async fn tool_audio(&self, args: &Value) -> Result<Reply, String> {
        let (from, to) = self.range(args)?;
        let path = self
            .0
            .media
            .audio(from, to)
            .await
            .map_err(|e| format!("{e:#}"))?;
        Ok(self.attach(
            format!(
                "{}〜{} の音声を取り出しました",
                fmt_time(from),
                fmt_time(to)
            ),
            path,
            "audio/mpeg",
            args["embed"].as_bool() == Some(true),
        ))
    }

    /// 開いている動画の見分け（動画を開き直したら、前の解析は使わない）
    fn video_key(&self) -> String {
        self.0
            .media
            .video()
            .map(|v| v.path.display().to_string())
            .unwrap_or_default()
    }

    pub(super) async fn tool_analyze(&self, args: &Value, to: &Reporter) -> Result<Reply, String> {
        let (from, end) = (
            opt_time(args, "from")?.unwrap_or(0.0),
            opt_time(args, "to")?,
        );
        if end.is_some_and(|e| e <= from) {
            return Err("範囲は from < to にしてください".into());
        }
        let sh = self.0.clone();
        let r = self
            .long(
                &format!("analyze {from} {end:?} {}", self.video_key()),
                true,
                "動画の解析",
                to,
                |p| async move { sh.media.analyze(from, end, &p).await },
            )
            .await?;
        Ok(match r {
            Err(pending) => pending,
            Ok(v) => Reply::ok(v.to_string()),
        })
    }

    pub(super) async fn tool_transcript(
        &self,
        args: &Value,
        to: &Reporter,
    ) -> Result<Reply, String> {
        let (from, end) = (
            opt_time(args, "from")?.unwrap_or(0.0),
            opt_time(args, "to")?.unwrap_or(f64::INFINITY),
        );
        let query = args["query"].as_str().unwrap_or("").to_lowercase();
        let limit = args["limit"].as_u64().unwrap_or(300).clamp(1, 5000) as usize;
        let sh = self.0.clone();
        let r = self
            .long(
                &format!("transcript {}", self.video_key()),
                true,
                "文字起こし",
                to,
                |p| async move {
                    let (cues, src) = sh.media.transcript(&p).await?;
                    let list: Vec<Value> = cues
                        .iter()
                        .map(|c| json!({ "from": round2(c.from), "to": round2(c.to), "time": fmt_time(c.from), "text": c.text }))
                        .collect();
                    Ok(json!({ "source": src, "lines": list }))
                },
            )
            .await?;
        let v = match r {
            Err(pending) => return Ok(pending),
            Ok(v) => v,
        };
        let hits: Vec<&Value> = v["lines"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|c| {
                c["to"].as_f64().unwrap_or(0.0) > from
                    && c["from"].as_f64().unwrap_or(0.0) <= end
                    && c["text"]
                        .as_str()
                        .unwrap_or("")
                        .to_lowercase()
                        .contains(&query)
            })
            .collect();
        let mut out = vec![format!(
            "元: {}（{} 行）",
            v["source"].as_str().unwrap_or(""),
            hits.len()
        )];
        out.extend(hits.iter().take(limit).map(|c| c.to_string()));
        if hits.len() > limit {
            out.push(format!(
                "（先頭の {limit} 行。from・to で絞るか limit を増やしてください）"
            ));
        }
        Ok(Reply::ok(out.join("\n")))
    }

    pub(super) async fn tool_export_video(
        &self,
        args: &Value,
        to: &Reporter,
    ) -> Result<Reply, String> {
        if self.0.media.video().is_none() {
            return Err(NO_VIDEO.into());
        }
        let (from, end) = (opt_time(args, "from")?, opt_time(args, "to")?);
        if end.is_some_and(|e| e <= from.unwrap_or(0.0)) {
            return Err("範囲は from < to にしてください".into());
        }
        let height = args["height"].as_u64().map(|h| h.clamp(144, 4320) as u32);
        let crf = args["crf"].as_u64().unwrap_or(20).clamp(0, 51) as u32;
        let (items, now) = (self.items(), self.contents());
        let sh = self.0.clone();
        let key = format!(
            "export {from:?} {end:?} {height:?} {crf} {}",
            self.video_key()
        );
        let r = self
            .long(&key, false, "書き出し", to, |p| async move {
                let path = sh.media.export(&items, from, end, height, crf, &p).await?;
                Ok(json!({ "path": path, "comments": items.len(), "contents": now }))
            })
            .await?;
        Ok(match r {
            Err(pending) => pending,
            Ok(v) => self.attach(
                format!(
                    "{} 件のコメントを焼き込んだ動画を書き出しました{}",
                    v["comments"],
                    self.stale(&v["contents"])
                ),
                PathBuf::from(v["path"].as_str().unwrap_or("")),
                "video/mp4",
                false,
            ),
        })
    }
}
