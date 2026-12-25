// SPDX-FileCopyrightText: 2026 Igarin
// SPDX-License-Identifier: Apache-2.0
//! コメントファイル（コメナガレの JSON / JSONL / CSV、ニコニコ形式の XML / JSON）を読む・書く。
//! 読み方は js/app.js の parseCommentText、書き方は js/comment-csv.js・js/comment-xml.js と js/app.js の serialize に合わせる。

use anyhow::{bail, Context, Result};
use std::path::Path;

/// ファイルから読んだコメント（id はあれば）
pub struct Item {
    pub t: f64,
    pub cmd: String,
    pub text: String,
    pub id: Option<String>,
}

pub fn read(path: &Path) -> Result<Vec<Item>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("{} を読めません", path.display()))?;
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    parse(&text, &ext)
}

/// 文字列から読む。kind は形式（拡張子。csv / xml / json / jsonl。空なら中身から見分ける）
pub fn parse(text: &str, kind: &str) -> Result<Vec<Item>> {
    let text = text.trim_start_matches('\u{feff}');
    let head = text.trim_start();
    if kind == "csv" {
        return read_csv(text);
    }
    if kind == "xml" || head.starts_with('<') {
        return read_xml(text);
    }
    if kind.is_empty() && !head.starts_with(['{', '[']) {
        return read_csv(text);
    }
    let values: Vec<serde_json::Value> = match serde_json::from_str::<serde_json::Value>(text) {
        Ok(serde_json::Value::Array(a)) => a,
        Ok(v) => match json_list(&v) {
            Some(list) => list,
            // 1行だけの JSONL
            None if v["text"].is_string() => vec![v],
            None => bail!("コメントの配列が見つかりません"),
        },
        _ => text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()
            .context("コメナガレの JSON / JSONL / CSV・ニコニコ形式の XML として読めません")?,
    };
    Ok(values.iter().filter_map(read_json_item).collect())
}

/// { comments: [...] } か、ニコニコの { threads: [{ comments: [...] }] }（data の中でも）
fn json_list(v: &serde_json::Value) -> Option<Vec<serde_json::Value>> {
    if let Some(a) = v["comments"].as_array() {
        return Some(a.clone());
    }
    let threads = v["data"]["threads"]
        .as_array()
        .or(v["threads"].as_array())?;
    Some(
        threads
            .iter()
            .filter_map(|t| t["comments"].as_array())
            .flatten()
            .cloned()
            .collect(),
    )
}

fn read_json_item(v: &serde_json::Value) -> Option<Item> {
    let v = if v["chat"].is_object() { &v["chat"] } else { v };
    let first = |keys: &[&str]| {
        keys.iter()
            .map(|k| &v[*k])
            .find(|x| !x.is_null())
            .cloned()
            .unwrap_or_default()
    };
    let t = match first(&["t", "time"]) {
        serde_json::Value::Null => match (v["vposMs"].as_f64(), v["vpos"].as_f64()) {
            (Some(ms), _) => ms / 1000.0,
            (None, Some(cs)) => cs / 100.0,
            _ => return None,
        },
        serde_json::Value::String(s) => parse_time(&s)?,
        x => x.as_f64()?,
    };
    let text_of = |x: serde_json::Value| match x {
        serde_json::Value::String(s) => s,
        serde_json::Value::Null => String::new(),
        x => x.to_string(),
    };
    let cmd = match first(&["cmd", "command", "mail"]) {
        serde_json::Value::Null => v["commands"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|c| c.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default(),
        x => text_of(x),
    };
    Some(Item {
        t,
        cmd,
        text: text_of(first(&["text", "body", "content"])),
        id: first(&["uuid", "id"]).as_str().map(str::to_string),
    })
}

/// ニコニコ形式の XML（<chat vpos="1234" mail="ue red" id="…">本文</chat>）。chat の外は読み飛ばす
fn read_xml(text: &str) -> Result<Vec<Item>> {
    let broken = || anyhow::anyhow!("XML の解析に失敗しました");
    let mut out = vec![];
    // 読んでいる chat（属性から分かったもの）と、その本文
    let mut cur: Option<(Item, bool)> = None;
    let mut rest = text;
    while let Some(i) = rest.find('<') {
        if let Some((item, _)) = &mut cur {
            item.text.push_str(&xml_unescape(&rest[..i]));
        }
        rest = &rest[i..];
        if let Some(r) = rest.strip_prefix("<![CDATA[") {
            let end = r.find("]]>").ok_or_else(broken)?;
            if let Some((item, _)) = &mut cur {
                item.text.push_str(&r[..end]);
            }
            rest = &r[end + 3..];
            continue;
        }
        let skip = [("<!--", "-->"), ("<?", "?>"), ("<!", ">")]
            .into_iter()
            .find(|(open, _)| rest.starts_with(open));
        if let Some((open, close)) = skip {
            let r = &rest[open.len()..];
            rest = &r[r.find(close).ok_or_else(broken)? + close.len()..];
            continue;
        }
        // タグの終わり（属性の値の中の > は数えない）
        let mut quote = None;
        let end = rest
            .char_indices()
            .find(|&(_, c)| {
                match quote {
                    Some(q) if c == q => quote = None,
                    Some(_) => {}
                    None if c == '"' || c == '\'' => quote = Some(c),
                    None => return c == '>',
                }
                false
            })
            .map(|(i, _)| i)
            .ok_or_else(broken)?;
        let tag = &rest[1..end];
        rest = &rest[end + 1..];
        if let Some(name) = tag.strip_prefix('/') {
            if name.trim() == "chat" {
                let (mut item, ok) = cur.take().ok_or_else(broken)?;
                item.text = item.text.replace("\r\n", "\n");
                if ok {
                    out.push(item);
                }
            }
            continue;
        }
        let (tag, closed) = match tag.strip_suffix('/') {
            Some(t) => (t, true),
            None => (tag, false),
        };
        let (name, attrs) = tag.split_once(char::is_whitespace).unwrap_or((tag, ""));
        if name != "chat" {
            continue;
        }
        if cur.is_some() {
            return Err(broken());
        }
        let attrs = xml_attrs(attrs);
        let get = |k: &str| attrs.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let vpos = get("vpos").unwrap_or_default();
        let t = match vpos.trim() {
            "" => Some(0.0),
            v => v.parse::<f64>().ok().filter(|v| v.is_finite()),
        };
        let item = Item {
            t: t.unwrap_or(0.0) / 100.0,
            cmd: get("mail").unwrap_or_default(),
            text: String::new(),
            id: get("id"),
        };
        if !closed {
            cur = Some((item, t.is_some()));
        } else if t.is_some() {
            out.push(item);
        }
    }
    if cur.is_some() {
        return Err(broken());
    }
    Ok(out)
}

/// 開始タグの属性（値の中の改行・タブは空白にする。XML の決まり）
fn xml_attrs(s: &str) -> Vec<(String, String)> {
    let mut out = vec![];
    let mut rest = s.trim_start();
    while let Some((name, r)) = rest.split_once('=') {
        let r = r.trim_start();
        let Some(q) = r.chars().next().filter(|c| *c == '"' || *c == '\'') else {
            break;
        };
        let Some(end) = r[1..].find(q) else { break };
        let value = r[1..1 + end].replace(['\n', '\t', '\r'], " ");
        out.push((name.trim().to_string(), xml_unescape(&value)));
        rest = r[end + 2..].trim_start();
    }
    out
}

fn xml_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let hit = rest.find(';').filter(|e| *e <= 12).and_then(|e| {
            let c = match &rest[1..e] {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                x => {
                    let n = x.strip_prefix('#')?;
                    let code = match n.strip_prefix(['x', 'X']) {
                        Some(h) => u32::from_str_radix(h, 16).ok()?,
                        None => n.parse().ok()?,
                    };
                    char::from_u32(code)?
                }
            };
            Some((c, e))
        });
        match hit {
            Some((c, e)) => {
                out.push(c);
                rest = &rest[e + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out + rest
}

/* ---------- 書き出し ---------- */

/// 時刻を JSON の数にする（1.0 ではなく 1 と書く。画面の書き出しと同じ）
fn json_number(t: f64) -> String {
    if t.fract() == 0.0 && t.abs() < 1e15 {
        format!("{}", t as i64)
    } else {
        format!("{t}")
    }
}

/// コメナガレの JSON（js/app.js の serialize と同じ形）
pub fn to_json(items: &[Item]) -> String {
    let s = |x: &str| serde_json::Value::from(x).to_string();
    let rows: Vec<String> = items
        .iter()
        .map(|c| {
            let id = c.id.as_deref().map(|i| format!(",\"id\":{}", s(i)));
            format!(
                "    {{\"t\":{},\"cmd\":{},\"text\":{}{}}}",
                json_number(c.t),
                s(&c.cmd),
                s(&c.text),
                id.unwrap_or_default()
            )
        })
        .collect();
    let body = if rows.is_empty() {
        "[]".to_string()
    } else {
        format!("[\n{}\n  ]", rows.join(",\n"))
    };
    format!("{{\n  \"format\": \"komenagare\",\n  \"version\": 2,\n  \"comments\": {body}\n}}\n")
}

/// CSV（js/comment-csv.js の commentsToCSV と同じ。数式にならないよう「'」を足す）
pub fn to_csv(items: &[Item]) -> String {
    let cell = |s: &str| {
        let guard = s.trim_start_matches('\'').starts_with(is_formula_start);
        let s = if guard {
            format!("'{s}")
        } else {
            s.to_string()
        };
        if s.contains(['"', ',', '\r', '\n']) {
            format!("\"{}\"", s.replace('"', "\"\""))
        } else {
            s
        }
    };
    let mut out = format!("\u{feff}{CSV_HEADER}\r\n");
    for c in items {
        out += &format!(
            "{:.2},{},{},{}\r\n",
            c.t,
            cell(&c.cmd),
            cell(&c.text),
            cell(c.id.as_deref().unwrap_or(""))
        );
    }
    out
}

/// ニコニコ形式の XML（js/comment-xml.js の commentsToXML と同じ）
pub fn to_xml(items: &[Item]) -> String {
    // XML 1.0 に書けない文字は除く
    let text = |s: &str| {
        s.chars()
            .filter(|c| !matches!(c, '\0'..='\u{8}' | '\u{b}' | '\u{c}' | '\u{e}'..='\u{1f}' | '\u{fffe}' | '\u{ffff}'))
            .collect::<String>()
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('\r', "&#13;")
    };
    let attr = |s: &str| {
        text(s)
            .replace('"', "&quot;")
            .replace('\t', "&#9;")
            .replace('\n', "&#10;")
    };
    let mut out = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<packet>\n".to_string();
    for (i, c) in items.iter().enumerate() {
        let id = c.id.as_deref().filter(|i| !i.is_empty());
        out += &format!(
            "  <chat vpos=\"{}\" mail=\"{}\" no=\"{}\"{}>{}</chat>\n",
            (c.t * 100.0).round() as i64,
            attr(&c.cmd),
            i + 1,
            id.map(|i| format!(" id=\"{}\"", attr(i)))
                .unwrap_or_default(),
            text(&c.text)
        );
    }
    out + "</packet>\n"
}

/// time,command,text[,id]（見出し行は任意）
fn read_csv(text: &str) -> Result<Vec<Item>> {
    let rows = parse_csv(text);
    let mut out = vec![];
    let (mut ti, mut ci, mut xi, mut ii) = (0, 1, 2, None);
    let mut start = 0;
    // コメナガレが書き出した CSV なら、数式にならないよう足した「'」を外す（js/comment-csv.js と同じ）
    let ours = rows.first().is_some_and(|h| is_komenagare_header(h));
    let un = |s: String| if ours { csv_unguard(s) } else { s };
    if let Some(head) = rows.first() {
        if parse_time(&head[0]).is_none() {
            let find = |names: &[&str]| {
                head.iter()
                    .position(|h| names.contains(&h.trim().to_lowercase().as_str()))
            };
            ti = find(&["time", "t", "秒", "時間", "時刻"]).unwrap_or(0);
            ci = find(&["command", "cmd", "mail", "コマンド"]).unwrap_or(1);
            xi = find(&["text", "comment", "body", "コメント", "本文"]).unwrap_or(2);
            ii = find(&["id", "uuid"]);
            start = 1;
        }
    }
    for r in rows.iter().skip(start) {
        let Some(t) = r.get(ti).and_then(|s| parse_time(s)) else {
            continue;
        };
        out.push(Item {
            t,
            cmd: un(r.get(ci).cloned().unwrap_or_default()),
            text: un(r.get(xi).cloned().unwrap_or_default()),
            id: ii.and_then(|i| r.get(i).cloned()).map(un),
        });
    }
    Ok(out)
}

/// コメナガレが書き出す CSV の見出し
const CSV_HEADER: &str = "time,command,text,id";

fn is_komenagare_header(row: &[String]) -> bool {
    row.iter()
        .map(|h| h.trim().to_lowercase())
        .collect::<Vec<_>>()
        .join(",")
        == CSV_HEADER
}

/// 表計算ソフトが数式の始まりとみなす文字（= + - @ タブ CR）
fn is_formula_start(c: char) -> bool {
    matches!(c, '=' | '+' | '-' | '@' | '\t' | '\r')
}

/// 書き出すときに足した「'」を1つ外す（先頭が「'」の並び＋数式の始まりの文字のときだけ）
pub fn csv_unguard(s: String) -> String {
    let rest = s.trim_start_matches('\'');
    if rest.len() < s.len() && rest.chars().next().is_some_and(is_formula_start) {
        s[1..].to_string()
    } else {
        s
    }
}

fn parse_csv(text: &str) -> Vec<Vec<String>> {
    let (mut rows, mut row, mut f, mut q) = (vec![], vec![], String::new(), false);
    let mut it = text.chars().peekable();
    while let Some(ch) = it.next() {
        if q {
            if ch == '"' {
                if it.peek() == Some(&'"') {
                    f.push('"');
                    it.next();
                } else {
                    q = false;
                }
            } else {
                f.push(ch);
            }
            continue;
        }
        match ch {
            '"' => q = true,
            ',' => row.push(std::mem::take(&mut f)),
            '\r' => {}
            '\n' => {
                row.push(std::mem::take(&mut f));
                rows.push(std::mem::take(&mut row));
            }
            _ => f.push(ch),
        }
    }
    if !f.is_empty() || !row.is_empty() {
        row.push(f);
        rows.push(row);
    }
    rows.into_iter()
        .filter(|r: &Vec<String>| r.iter().any(|x| !x.is_empty()))
        .collect()
}

/// 1:23.45 や 83.45 を秒にする
pub fn parse_time(s: &str) -> Option<f64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let mut acc = 0.0;
    for p in s.split(':') {
        let v: f64 = p.trim().parse().ok()?;
        if !v.is_finite() {
            return None;
        }
        acc = acc * 60.0 + v;
    }
    acc.is_finite().then_some(acc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_all_formats() {
        let dir = tempfile::tempdir().unwrap();
        let json = dir.path().join("a.json");
        std::fs::write(&json, r#"{"format":"komenagare","version":2,"comments":[{"t":1.5,"cmd":"ue","text":"あ","id":"x"}]}"#).unwrap();
        let jsonl = dir.path().join("a.jsonl");
        std::fs::write(&jsonl, "{\"id\":\"a\",\"t\":1.0,\"cmd\":\"\",\"text\":\"い\"}\n{\"id\":\"b\",\"t\":2.0,\"cmd\":\"red\",\"text\":\"う\"}\n").unwrap();
        let csv = dir.path().join("a.csv");
        std::fs::write(
            &csv,
            "\u{feff}time,command,text,id\r\n1:02.50,shita,\"え,\"\"お\"\"\nか\",y\r\n",
        )
        .unwrap();
        let j = read(&json).unwrap();
        assert_eq!(
            (
                j[0].t,
                j[0].cmd.as_str(),
                j[0].text.as_str(),
                j[0].id.as_deref()
            ),
            (1.5, "ue", "あ", Some("x"))
        );
        assert_eq!(read(&jsonl).unwrap().len(), 2);
        let c = read(&csv).unwrap();
        assert_eq!(
            (
                c[0].t,
                c[0].cmd.as_str(),
                c[0].text.as_str(),
                c[0].id.as_deref()
            ),
            (62.5, "shita", "え,\"お\"\nか", Some("y"))
        );
    }

    #[test]
    fn reads_guarded_csv_like_the_web_app() {
        // Web アプリ（js/comment-csv.js）が書き出した CSV を読むと、元の値に戻る（tests/fixtures を共有）
        let fix = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/fixtures");
        let cases: Vec<serde_json::Value> =
            serde_json::from_str(&std::fs::read_to_string(fix.join("csv-cases.json")).unwrap())
                .unwrap();
        let got = read(&fix.join("csv-guarded.csv")).unwrap();
        assert_eq!(got.len(), cases.len());
        for (g, c) in got.iter().zip(&cases) {
            assert_eq!(g.cmd, c["cmd"].as_str().unwrap(), "{c}");
            assert_eq!(g.text, c["text"].as_str().unwrap(), "{c}");
            assert_eq!(g.id.as_deref(), c["id"].as_str(), "{c}");
            assert!((g.t - c["t"].as_f64().unwrap()).abs() < 0.006, "{c}");
        }
    }

    fn cases() -> Vec<Item> {
        let fix = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/fixtures");
        let v = std::fs::read_to_string(fix.join("csv-cases.json")).unwrap();
        parse(&v, "json").unwrap()
    }
    fn same(a: &[Item], b: &[Item]) {
        assert_eq!(a.len(), b.len());
        for (a, b) in a.iter().zip(b) {
            assert_eq!((&a.cmd, &a.text, &a.id), (&b.cmd, &b.text, &b.id));
            assert!((a.t - b.t).abs() < 0.006);
        }
    }

    #[test]
    fn writes_the_same_csv_as_the_web_app() {
        let fix = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/fixtures");
        let want = std::fs::read_to_string(fix.join("csv-guarded.csv")).unwrap();
        assert_eq!(to_csv(&cases()), want);
    }

    #[test]
    fn written_files_read_back() {
        let items = vec![
            Item {
                t: 1.0,
                cmd: "ue red".into(),
                text: "あ<b> & \"い\"\n]]>う".into(),
                id: Some("x-1".into()),
            },
            Item {
                t: 83.45,
                cmd: "@5".into(),
                text: "=1+1".into(),
                id: None,
            },
        ];
        same(&parse(&to_json(&items), "").unwrap(), &items);
        same(&parse(&to_xml(&items), "").unwrap(), &items);
        let csv = parse(&to_csv(&items), "csv").unwrap();
        assert_eq!(csv[1].text, "=1+1");
        assert!(to_json(&items).contains("{\"t\":1,\"cmd\""));
        same(&parse(&to_json(&[]), "").unwrap(), &[]);
        same(&parse(&to_xml(&[]), "").unwrap(), &[]);
    }

    #[test]
    fn reads_niconico_files() {
        let xml = r#"<?xml version="1.0"?><!-- <chat> --><packet><thread x="1>2"/>
          <chat vpos='150' mail="184
big" no="1">w&#x77;&lt;<![CDATA[<&]]></chat><chat vpos="x">捨てる</chat><chat vpos="300" mail=""/></packet>"#;
        let x = parse(xml, "").unwrap();
        assert_eq!(x.len(), 2);
        assert_eq!(
            (x[0].t, x[0].cmd.as_str(), x[0].text.as_str()),
            (1.5, "184 big", "ww<<&")
        );
        assert_eq!((x[1].t, x[1].text.as_str()), (3.0, ""));
        assert!(parse("<packet><chat vpos=\"1\">", "xml").is_err());
        let json = r#"{"data":{"threads":[{"comments":[{"vposMs":1500,"body":"あ","commands":["ue","red"]}]},{"comments":[]}]}}"#;
        let j = parse(json, "json").unwrap();
        assert_eq!(
            (j[0].t, j[0].cmd.as_str(), j[0].text.as_str()),
            (1.5, "ue red", "あ")
        );
        let j = parse(
            r#"[{"chat":{"vpos":250,"mail":"shita","content":"い"}}]"#,
            "",
        )
        .unwrap();
        assert_eq!((j[0].t, j[0].cmd.as_str()), (2.5, "shita"));
        assert!(parse("{\"a\":1}", "json").is_err());
    }

    #[test]
    fn unguard_only_removes_the_added_quote() {
        let u = |s: &str| csv_unguard(s.to_string());
        assert_eq!(u("'@5"), "@5");
        assert_eq!(u("'=1"), "=1");
        assert_eq!(u("''=1"), "'=1");
        assert_eq!(u("'\t=1"), "\t=1");
        for s in ["", "'", "''", "'abc", "abc", "@5", "'1", "'あ"] {
            assert_eq!(u(s), s);
        }
    }

    #[test]
    fn other_csv_is_read_as_written() {
        // 見出しがコメナガレのものでなければ「'」を外さない（ほかのツールの CSV）
        let dir = tempfile::tempdir().unwrap();
        let csv = dir.path().join("b.csv");
        std::fs::write(&csv, "time,cmd,comment\n1.0,'@5,'=1\n").unwrap();
        let c = read(&csv).unwrap();
        assert_eq!((c[0].cmd.as_str(), c[0].text.as_str()), ("'@5", "'=1"));
        // 見出しの無い CSV も同じ
        std::fs::write(&csv, "1.0,'@5,'=1\n").unwrap();
        assert_eq!(read(&csv).unwrap()[0].cmd, "'@5");
    }
}
