// SPDX-FileCopyrightText: 2026 Igarin
// SPDX-License-Identifier: Apache-2.0
//! 手動（--manual）と台本（--script）。AI と同じ道具を1行ずつ手で呼ぶ。

use super::jobs::Reporter;
use super::*;
use tokio::io::AsyncBufReadExt;

const MANUAL_HELP: &str = "\
AI と同じ道具を、1行ずつ手で呼びます。時刻は秒か 1:23.45。
  status                              様子（参加者・選択・一時停止）
  list [from] [to]                    コメントの一覧
  add <時刻> [コマンド…] | <本文>     コメントを足す（例: add 1:23 ue red | わこつ）
  edit <id> <時刻|-> [コマンド…] [| <本文>]  コメントを変える（- は時刻そのまま。コマンド・本文は書いたものだけ変える）
  del <id>…                           コメントを消す（id は先頭か末尾の数文字でもよい）
  look <時刻> [id…]                   再生位置と選択を動かす
  call <時刻> [id…]                   「ここ見て」を送る
  wait [秒]                           ほかの人の変更・「ここ見て」・一時停止を待つ
  undo [回数]・redo [回数]            自分の操作を元に戻す・やり直す
  check [from] [to]                   重なり・書き間違いなどを探す
  history [件数]・revert <rev>…       最近の変更を見る・取り消す
  conflicts・resolve <mine|keep|both|later> <key>…  衝突を見る・片づける
  snapshots [件数]・show <commit>・restore <commit> [id…]  前の状態を見る・戻す（タイムマシン）
  import <ファイル>・export [json|csv|xml|ass]  コメントを読み込む・書き出す
  projects・project <名前>            プロジェクトの一覧・切り替え
  open <動画>                         動画を開く
  frames <from> [to] [枚数]           動画のコマを画像で取り出す
  preview <from> [to] [枚数]          コメントを重ねたコマを画像で取り出す
  clip <from> <to>・audio <from> <to>  動画・音声の範囲を切り出す
  analyze [from] [to]                 場面の切り替わり・無音・音量を調べる
  transcript [from] [to]              セリフを読む
  video                               コメントを焼き込んだ動画を書き出す
  sleep <秒>                          待つ（台本用）
  <道具の名前> <JSON>                 道具をそのまま呼ぶ（例: add_comments {\"comments\":[{\"t\":1,\"text\":\"a\"}]}）
  quit";

/// 手動の1行を、道具の名前と引数にする（AI が呼ぶのと同じ形）
pub fn parse_manual(line: &str) -> Result<(String, Value), String> {
    let line = line.trim();
    let (word, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    let rest = rest.trim();
    let words: Vec<&str> = rest.split_whitespace().collect();
    let need = |i: usize, what: &str| {
        words
            .get(i)
            .copied()
            .ok_or(format!("{what}を指定してください（help で使い方）"))
    };
    // 「[from] [to]」と、数を1つだけ取るもの
    let range = || {
        let mut a = json!({});
        for (k, w) in ["from", "to"].iter().zip(&words) {
            a[*k] = json!(w);
        }
        a
    };
    let number = |key: &str| match words.first().and_then(|w| w.parse::<u64>().ok()) {
        Some(n) => json!({ key: n }),
        None => json!({}),
    };
    // 「コマンド… | 本文」
    let cmd_text = |s: &str| -> (String, Option<String>) {
        match s.split_once('|') {
            Some((c, t)) => (norm_cmd(c), Some(t.trim().replace("\\n", "\n"))),
            None => (norm_cmd(s), None),
        }
    };
    Ok(match word {
        // 引数が JSON なら、道具をそのまま呼ぶ（look のように、短い書き方と同じ名前の道具がある）
        name if rest.starts_with('{') => {
            let args = serde_json::from_str::<Value>(rest)
                .map_err(|e| format!("引数の JSON を読めません: {e}"))?;
            (name.to_string(), args)
        }
        "status" => ("status".into(), json!({})),
        "undo" | "redo" => (word.into(), number("count")),
        "check" => ("check_comments".into(), range()),
        "history" => ("history".into(), number("limit")),
        "revert" => {
            need(0, "rev")?;
            let revs: Result<Vec<u64>, _> = words.iter().map(|w| w.parse::<u64>()).collect();
            let revs = revs.map_err(|_| "rev は数で指定してください")?;
            ("revert_changes".into(), json!({ "revs": revs }))
        }
        "conflicts" => ("list_conflicts".into(), json!({})),
        "resolve" => {
            need(1, "key")?;
            (
                "resolve_conflicts".into(),
                json!({ "action": words[0], "keys": words[1..] }),
            )
        }
        "snapshots" => ("list_snapshots".into(), number("limit")),
        "show" => (
            "show_snapshot".into(),
            json!({ "commit": need(0, "commit")? }),
        ),
        "restore" => {
            let mut a = json!({ "commit": need(0, "commit")? });
            if words.len() > 1 {
                a["ids"] = json!(words[1..]);
            }
            ("restore_snapshot".into(), a)
        }
        // ファイルの名前には空白が入ることがある
        "import" | "open" => {
            need(0, "ファイル")?;
            let tool = if word == "open" {
                "open_video"
            } else {
                "import_comments"
            };
            (tool.into(), json!({ "path": rest }))
        }
        "export" => {
            let format = words.first().copied().unwrap_or("json");
            ("export_comments".into(), json!({ "format": format }))
        }
        "projects" => ("list_projects".into(), json!({})),
        "project" => {
            need(0, "名前")?;
            ("switch_project".into(), json!({ "project": rest }))
        }
        "analyze" => ("analyze_video".into(), range()),
        "transcript" => ("get_transcript".into(), range()),
        "video" => ("export_video".into(), json!({})),
        "list" => ("list_comments".into(), range()),
        "add" => {
            let t = need(0, "時刻")?;
            let (cmd, text) = cmd_text(rest[t.len()..].trim());
            let text = text
                .filter(|t| !t.is_empty())
                .ok_or("本文を「| 本文」の形で指定してください")?;
            (
                "add_comments".into(),
                json!({ "comments": [{ "t": t, "cmd": cmd, "text": text }] }),
            )
        }
        "edit" => {
            let (id, t) = (need(0, "id")?, need(1, "時刻（そのままなら -）")?);
            let tail = rest[id.len()..].trim()[t.len()..].trim();
            let (cmd, text) = cmd_text(tail);
            let mut u = json!({ "id": id });
            if t != "-" {
                u["t"] = json!(t);
            }
            if !cmd.is_empty() {
                u["cmd"] = json!(cmd);
            }
            if let Some(text) = text {
                u["text"] = json!(text);
            }
            ("update_comments".into(), json!({ "updates": [u] }))
        }
        "del" => {
            need(0, "id")?;
            ("delete_comments".into(), json!({ "ids": words }))
        }
        "look" | "call" => {
            let t = need(0, "時刻")?;
            let mut a = json!({ "t": t });
            if words.len() > 1 {
                a["select"] = json!(words[1..]);
            }
            if word == "call" {
                a["call"] = json!(true);
            }
            ("look".into(), a)
        }
        "wait" => {
            let mut a = json!({});
            if let Some(s) = words.first().and_then(|s| s.parse::<f64>().ok()) {
                a["timeout"] = json!(s);
            }
            ("wait_for_events".into(), a)
        }
        "frames" | "preview" => {
            let mut a = json!({ "from": need(0, "時刻")? });
            if word == "preview" {
                a["comments"] = json!(true);
            }
            if let Some(to) = words.get(1) {
                a["to"] = json!(to);
                if let Some(n) = words.get(2).and_then(|n| n.parse::<u64>().ok()) {
                    a["count"] = json!(n);
                }
            }
            ("get_frames".into(), a)
        }
        "clip" | "audio" => (
            format!("get_{word}"),
            json!({ "from": need(0, "from")?, "to": need(1, "to")? }),
        ),
        // 道具をそのまま呼ぶ
        name => {
            let args = if rest.is_empty() {
                json!({})
            } else {
                serde_json::from_str::<Value>(rest)
                    .map_err(|e| format!("引数の JSON を読めません: {e}"))?
            };
            (name.to_string(), args)
        }
    })
}

/// 標準入力（--manual）か台本（--script）から1行ずつ読んで道具を呼ぶ。台本は、失敗した行があればエラーで終わる
pub async fn manual(agent: Agent, script: Option<&Path>) -> Result<()> {
    let mut lines: Box<dyn tokio::io::AsyncBufRead + Unpin + Send> = match script {
        Some(p) => Box::new(tokio::io::BufReader::new(
            tokio::fs::File::open(p)
                .await
                .with_context(|| format!("台本を開けません: {}", p.display()))?,
        )),
        None => Box::new(tokio::io::BufReader::new(tokio::io::stdin())),
    };
    let dir = agent.0.media.dir();
    // つながるのを待つ
    if let Err(e) = agent.ready(Duration::from_secs(20)).await {
        let held = agent.0.st.lock().unwrap().held.is_some();
        if !held {
            bail!("{e}");
        }
    }
    {
        let st = agent.0.st.lock().unwrap();
        eprintln!(
            "「{}」として {} につながりました（コメント {} 件）。help で使い方",
            st.my_name,
            agent.0.project.lock().unwrap().1,
            st.store.len()
        );
    }
    let (mut failed, mut frame_no) = (0, 0);
    let mut line = vec![];
    loop {
        line.clear();
        if lines.read_until(b'\n', &mut line).await? == 0 {
            break;
        }
        let Ok(l) = std::str::from_utf8(&line).map(str::trim) else {
            eprintln!("UTF-8 ではない行を飛ばしました");
            failed += 1;
            continue;
        };
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        if script.is_some() {
            println!("> {l}");
        }
        match l.split_whitespace().next().unwrap_or("") {
            "quit" | "exit" => break,
            "help" | "?" => {
                println!("{MANUAL_HELP}");
                continue;
            }
            "sleep" => {
                let s = l
                    .split_whitespace()
                    .nth(1)
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(1.0);
                tokio::time::sleep(Duration::from_secs_f64(s.clamp(0.0, 3600.0))).await;
                continue;
            }
            _ => {}
        }
        let out = match parse_manual(l) {
            Ok((name, args)) => agent.call(&name, &args, &Reporter::none()).await,
            Err(e) => Reply::err(e),
        };
        if out.error {
            failed += 1;
            println!("エラー: {}", out.text);
        } else {
            println!("{}", out.text);
        }
        for m in out.media {
            if let Attached::Jpeg(data) = m {
                frame_no += 1;
                let p = dir.join(format!("frame-{frame_no:03}.jpg"));
                match media::make_dir(dir).and_then(|_| std::fs::write(&p, data)) {
                    Ok(()) => println!("  {}", p.display()),
                    Err(e) => println!("  画像を保存できませんでした: {e}"),
                }
            }
        }
    }
    // 送った presence などが届くのを少し待つ
    tokio::time::sleep(Duration::from_millis(200)).await;
    if script.is_some() && failed > 0 {
        bail!("{failed} 行が失敗しました");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 短い書き方の見本（help にあるもの）
    const MANUAL_SAMPLES: &[&str] = &[
        "status",
        "list 1 2",
        "add 1 ue | a",
        "edit abcd 1 ue | a",
        "del abcd",
        "look 1 abcd",
        "call 1",
        "wait 1",
        "undo 2",
        "redo",
        "check 1 2",
        "history 3",
        "revert 1",
        "conflicts",
        "resolve mine k",
        "snapshots 3",
        "show abc",
        "restore abc x",
        "import a.csv",
        "export csv",
        "projects",
        "project a",
        "open a.mp4",
        "frames 1 2 3",
        "preview 1 2 3",
        "clip 1 2",
        "audio 1 2",
        "analyze 1 2",
        "transcript 1 2",
        "video",
    ];

    #[test]
    fn manual_lines() {
        let p = |l| parse_manual(l).unwrap();
        assert_eq!(
            p("add 1:23 ue red | わこつ | です"),
            (
                "add_comments".into(),
                json!({ "comments": [{ "t": "1:23", "cmd": "ue red", "text": "わこつ | です" }] })
            )
        );
        assert_eq!(p("add 5 | a\\nb").1["comments"][0]["text"], json!("a\nb"));
        assert!(parse_manual("add 5 ue").is_err() && parse_manual("add").is_err());
        assert_eq!(
            p("edit 0195 - shita | 直した").1,
            json!({ "updates": [{ "id": "0195", "cmd": "shita", "text": "直した" }] })
        );
        assert_eq!(
            p("edit 0195 12.5").1,
            json!({ "updates": [{ "id": "0195", "t": "12.5" }] })
        );
        assert_eq!(p("del a1b2 c3d4").1, json!({ "ids": ["a1b2", "c3d4"] }));
        assert_eq!(
            p("call 10 a1b2").1,
            json!({ "t": "10", "select": ["a1b2"], "call": true })
        );
        assert_eq!(
            p("frames 10 20 4").1,
            json!({ "from": "10", "to": "20", "count": 4 })
        );
        assert_eq!(
            p("preview 10"),
            (
                "get_frames".into(),
                json!({ "from": "10", "comments": true })
            )
        );
        assert_eq!(p("undo"), ("undo".into(), json!({})));
        assert_eq!(p("history 5").1, json!({ "limit": 5 }));
        assert_eq!(p("check 10").1, json!({ "from": "10" }));
        assert_eq!(p("revert 3 4").1, json!({ "revs": [3, 4] }));
        assert!(parse_manual("revert x").is_err() && parse_manual("resolve mine").is_err());
        assert_eq!(
            p("resolve keep a:b").1,
            json!({ "action": "keep", "keys": ["a:b"] })
        );
        assert_eq!(p("open /a b/c.mp4").1, json!({ "path": "/a b/c.mp4" }));
        // 短い書き方で呼ぶ道具と引数が、実際にある
        for l in MANUAL_SAMPLES {
            let (name, args) = p(l);
            assert!(tools::find(&name).is_some(), "{l}");
            assert_eq!(tools::unknown_args(&name, &args), None, "{l}");
        }
        assert_eq!(p("look {\"t\":3}"), ("look".into(), json!({ "t": 3 })));
        assert!(parse_manual("look {oops").is_err());
    }
}
