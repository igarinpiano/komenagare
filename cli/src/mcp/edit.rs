// SPDX-FileCopyrightText: 2026 Igarin
// SPDX-License-Identifier: Apache-2.0
//! コメントを読む・直す・確かめる・読み込む・書き出す道具。

use super::jobs::Reporter;
use super::*;
use crate::files::{self, Item};
use crate::render;
use regex::{Regex, RegexBuilder};

/// 追加・変更の返事に付ける注意の数の上限（全部は check_comments で見る）
const NOTES_MAX: usize = 20;
/// 結果に中身をそのまま入れるファイルの大きさの上限（文字）
const INLINE_MAX: usize = 200_000;

/* ---------- 絞り込み ---------- */

/// どのコメントか（list_comments・bulk_edit・check_comments などで共通）
#[derive(Default)]
pub(super) struct Filter {
    ids: Option<HashSet<String>>,
    from: Option<f64>,
    to: Option<f64>,
    query: String,
    regex: Option<Regex>,
    cmd: Vec<String>,
}

fn build_regex(pattern: &str, ignore_case: bool) -> Result<Regex, String> {
    RegexBuilder::new(pattern)
        .case_insensitive(ignore_case)
        .build()
        .map_err(|e| format!("正規表現「{pattern}」を読めません: {e}"))
}

impl Filter {
    fn is_empty(&self) -> bool {
        self.ids.is_none()
            && self.from.is_none()
            && self.to.is_none()
            && self.query.is_empty()
            && self.regex.is_none()
            && self.cmd.is_empty()
    }
    fn matches(&self, c: &Comment) -> bool {
        self.ids.as_ref().is_none_or(|ids| ids.contains(&c.id))
            && self.from.is_none_or(|t| c.t >= t)
            && self.to.is_none_or(|t| c.t <= t)
            && (self.query.is_empty()
                || c.text.to_lowercase().contains(&self.query)
                || c.cmd.to_lowercase().contains(&self.query))
            && self.regex.as_ref().is_none_or(|r| r.is_match(&c.text))
            && self.cmd.iter().all(|t| has_command(&c.cmd, t))
    }
}

/// そのコマンドが効いているか（書いていない既定の値も含む。naka なら、位置を書いていないものも）
fn has_command(cmd: &str, token: &str) -> bool {
    match render::command_group(token) {
        Some("flag") | None => cmd
            .split_whitespace()
            .any(|t| t.eq_ignore_ascii_case(token)),
        Some(g) => render::command_value(cmd, g) == render::command_value(token, g),
    }
}

/// 省略できる時刻の引数（書いてあって読めなければエラー）
pub(super) fn opt_time(args: &Value, key: &str) -> Result<Option<f64>, String> {
    match &args[key] {
        Value::Null => Ok(None),
        v => match time_arg(v) {
            Some(t) => Ok(Some(t)),
            None => Err(format!("{key}（秒か \"1:23.45\"）を読めません")),
        },
    }
}

/* ---------- まとめて直す ---------- */

/// bulk_edit の直し方
#[derive(Default)]
struct Bulk {
    shift: f64,
    scale: Option<(f64, f64)>,
    cmd_set: Option<String>,
    cmd_add: Vec<String>,
    cmd_remove: Vec<String>,
    replace: Option<(Regex, String, bool)>,
}

impl Bulk {
    fn parse(args: &Value) -> Result<Bulk, String> {
        let words = |k: &str| -> Vec<String> {
            args[k]
                .as_str()
                .unwrap_or("")
                .split_whitespace()
                .map(str::to_string)
                .collect()
        };
        let num = |v: &Value, what: &str| match v {
            Value::Null => Ok(None),
            v => v
                .as_f64()
                .filter(|n| n.is_finite())
                .map(Some)
                .ok_or(format!("{what} は数で指定してください")),
        };
        let scale = match num(&args["scale"]["by"], "scale.by")? {
            Some(by) if by > 0.0 => Some((by, opt_time(&args["scale"], "origin")?.unwrap_or(0.0))),
            Some(_) => return Err("scale.by は 0 より大きい数にしてください".into()),
            None if args["scale"].is_object() => return Err("scale.by を指定してください".into()),
            None => None,
        };
        let r = &args["replace"];
        let replace = match r["find"].as_str() {
            Some("") => return Err("replace.find が空です".into()),
            Some(find) => {
                let regex = r["regex"].as_bool() == Some(true);
                let pattern = if regex {
                    find.to_string()
                } else {
                    regex::escape(find)
                };
                Some((
                    build_regex(&pattern, r["ignore_case"].as_bool() == Some(true))?,
                    r["with"].as_str().unwrap_or("").to_string(),
                    regex,
                ))
            }
            None if r.is_object() => return Err("replace.find を指定してください".into()),
            None => None,
        };
        Ok(Bulk {
            shift: num(&args["shift"], "shift")?.unwrap_or(0.0),
            scale,
            cmd_set: args["cmd_set"].as_str().map(norm_cmd),
            cmd_add: words("cmd_add"),
            cmd_remove: words("cmd_remove"),
            replace,
        })
    }

    fn is_empty(&self) -> bool {
        self.shift == 0.0
            && self.scale.is_none()
            && self.cmd_set.is_none()
            && self.cmd_add.is_empty()
            && self.cmd_remove.is_empty()
            && self.replace.is_none()
    }

    /// 直したコメント。本文が空になるものは Err
    fn apply(&self, c: &Comment) -> Result<Comment, ()> {
        let mut n = c.clone();
        if let Some((by, origin)) = self.scale {
            n.t = origin + (n.t - origin) * by;
        }
        n.t = round2((n.t + self.shift).clamp(0.0, TIME_MAX));
        if let Some(set) = &self.cmd_set {
            n.cmd = set.clone();
        }
        n.cmd = edit_cmd(&n.cmd, &self.cmd_add, &self.cmd_remove);
        if let Some((re, with, regex)) = &self.replace {
            n.text = norm_text(&if *regex {
                re.replace_all(&n.text, with.as_str())
            } else {
                re.replace_all(&n.text, regex::NoExpand(with))
            });
            if n.text.trim().is_empty() && !c.text.trim().is_empty() {
                return Err(());
            }
        }
        Ok(n)
    }
}

/// コマンドに足す・外す。足すときは同じ種類のもの（色なら前の色）と置き換える。外すのは語でも種類の名前（pos・size・color・font・long）でもよい
fn edit_cmd(cmd: &str, add: &[String], remove: &[String]) -> String {
    let mut toks: Vec<String> = cmd.split_whitespace().map(str::to_string).collect();
    for r in remove {
        toks.retain(|t| {
            !t.eq_ignore_ascii_case(r)
                && !render::command_group(t).is_some_and(|g| g != "flag" && g == r)
        });
    }
    for a in add {
        let g = render::command_group(a).filter(|g| *g != "flag");
        let at = toks.iter().position(|t| {
            t.eq_ignore_ascii_case(a) || (g.is_some() && render::command_group(t) == g)
        });
        toks.retain(|t| {
            !(t.eq_ignore_ascii_case(a) || (g.is_some() && render::command_group(t) == g))
        });
        toks.insert(at.unwrap_or(toks.len()).min(toks.len()), a.clone());
    }
    toks.join(" ")
}

/// c を n にする op（変わる項目だけ。変わらなければ None）
pub(super) fn update_op(c: &Comment, n: &Comment) -> Option<Op> {
    let (mut before, mut after) = (Fields::default(), Fields::default());
    if n.t != c.t {
        (before.t, after.t) = (Some(c.t), Some(n.t));
    }
    if n.cmd != c.cmd {
        (before.cmd, after.cmd) = (Some(c.cmd.clone()), Some(n.cmd.clone()));
    }
    if n.text != c.text {
        (before.text, after.text) = (Some(c.text.clone()), Some(n.text.clone()));
    }
    (after != Fields::default()).then(|| Op::Update {
        id: c.id.clone(),
        before,
        after,
    })
}

pub(super) fn add_op(c: &Comment) -> Op {
    Op::Add {
        id: c.id.clone(),
        after: Fields::of(c),
    }
}

pub(super) fn delete_op(c: &Comment) -> Op {
    Op::Delete {
        id: c.id.clone(),
        before: Fields::of(c),
    }
}

/// 同じ内容か（画面と同じく、時刻・コマンド・本文で見る）
fn content_key(c: &Comment) -> (i64, String, String) {
    ((c.t * 100.0).round() as i64, c.cmd.clone(), c.text.clone())
}

/* ---------- 確かめる ---------- */

/// 画面で見たときに困りそうなところ（コメントごと）。only があればそのコメントだけ
pub(super) fn problems(
    comments: &[&Comment],
    aspect: f64,
    duration: Option<f64>,
    only: Option<&HashSet<String>>,
) -> Vec<(usize, Vec<String>)> {
    let items: Vec<Item> = comments.iter().map(|c| item_of(c)).collect();
    let placed = render::place(&items, aspect);
    let mut notes: Vec<Vec<String>> = vec![vec![]; comments.len()];
    let mut seen: HashMap<(i64, String, String), usize> = HashMap::new();
    for c in comments {
        *seen.entry(content_key(c)).or_default() += 1;
    }
    let want = |c: &Comment| only.is_none_or(|ids| ids.contains(&c.id));
    for (i, c) in comments.iter().enumerate() {
        if !want(c) {
            continue;
        }
        notes[i].extend(render::command_problems(&c.cmd));
        if let Some(d) = duration.filter(|d| c.t > *d) {
            notes[i].push(format!(
                "動画の終わり（{}）より後なので出ません",
                fmt_time(d)
            ));
        }
        if seen[&content_key(c)] > 1 {
            notes[i].push("同じ時刻・コマンド・本文のコメントがほかにもあります".into());
        }
    }
    for p in &placed {
        let c = comments[p.index];
        if !want(c) {
            continue;
        }
        let n = &mut notes[p.index];
        if p.overflow {
            n.push("空いている段が無く、ほかのコメントに重なります（時刻をずらすか、位置・大きさを変えてください）".into());
        }
        if p.shrink < 0.6 {
            n.push(format!(
                "画面に収めるため、文字が {:.0}% に縮みます",
                p.shrink * 100.0
            ));
        }
        if p.visible < 1.0 && render::lane_group(&c.cmd) == 1 {
            n.push(format!(
                "長いので速く流れます（1文字が画面にあるのは {:.1} 秒ほど）",
                p.visible
            ));
        }
    }
    notes
        .into_iter()
        .enumerate()
        .filter(|(_, n)| !n.is_empty())
        .collect()
}

/// 同時に出ているコメントの数が多いところ（時刻と数。多い順に 5 か所）
fn busiest(comments: &[&Comment], aspect: f64) -> (usize, Vec<Value>) {
    let items: Vec<Item> = comments.iter().map(|c| item_of(c)).collect();
    let mut edges: Vec<(f64, i64)> = render::place(&items, aspect)
        .iter()
        .flat_map(|p| [(p.start.max(0.0), 1), (p.end, -1)])
        .collect();
    // 同じ時刻なら、消える方を先に数える
    edges.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    let mut now = 0;
    let mut peaks: Vec<(f64, i64)> = edges
        .iter()
        .map(|&(t, d)| {
            now += d;
            (t, now)
        })
        .collect();
    peaks.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.total_cmp(&b.0)));
    let max = peaks.first().map_or(0, |p| p.1) as usize;
    let mut out: Vec<(f64, i64)> = vec![];
    for p in peaks {
        if p.1 > 0 && out.iter().all(|o| (o.0 - p.0).abs() > 4.0) {
            out.push(p);
        }
        if out.len() == 5 {
            break;
        }
    }
    let list = out
        .iter()
        .map(|(t, n)| json!({ "t": round2(*t), "time": fmt_time(*t), "count": n }))
        .collect();
    (max, list)
}

fn item_of(c: &Comment) -> Item {
    Item {
        t: c.t,
        cmd: c.cmd.clone(),
        text: c.text.clone(),
        id: Some(c.id.clone()),
    }
}

/* ---------- 道具 ---------- */

/// 書き込んだ結果の文
fn report(what: &str, r: Acted, ids: &[Value], notes: Vec<String>) -> Reply {
    let mut lines = vec![format!(
        "{what}: {} 件",
        r.done.saturating_sub(r.conflicts.len())
    )];
    lines.extend(ids.iter().take(r.done).map(Value::to_string));
    if !r.conflicts.is_empty() {
        lines.push(format!("衝突: {} 件（入っていません。list_conflicts と resolve_conflicts で、どちらにするか選べます）", r.conflicts.len()));
        lines.extend(r.conflicts);
    }
    if !notes.is_empty() {
        lines.push("注意（入ってはいます）:".into());
        lines.extend(notes);
    }
    if let Some(e) = &r.stopped {
        lines.push(format!(
            "途中で止まりました（{} 件まで送りました）: {e}",
            r.done
        ));
    }
    Reply {
        text: lines.join("\n"),
        error: r.stopped.is_some(),
        media: vec![],
    }
}

impl Agent {
    /// 今のコメント（コメントを重ねた動画・書き出しに使う）
    pub(super) fn items(&self) -> Vec<Item> {
        let st = self.0.st.lock().unwrap();
        st.store.sorted().into_iter().map(item_of).collect()
    }

    /// 今のコメントの見分け（時間のかかる書き出しの間に変わったかを見る）
    pub(super) fn contents(&self) -> String {
        use sha2::Digest;
        let d = sha2::Sha256::digest(files::to_json(&self.items()));
        d.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// 動画の長さ（開いていなければ、ほかの参加者が開いている動画の長さ）
    pub(super) fn duration(&self) -> Option<f64> {
        self.0.video_d().or_else(|| {
            let st = self.0.st.lock().unwrap();
            let mut d: Vec<f64> = st
                .presence
                .values()
                .filter_map(|p| p["video"]["d"].as_f64())
                .filter(|d| *d > 0.0)
                .collect();
            d.sort_by(f64::total_cmp);
            d.last().copied()
        })
    }

    pub(super) fn filter(&self, v: &Value) -> Result<Filter, String> {
        let mut f = Filter {
            from: opt_time(v, "from")?,
            to: opt_time(v, "to")?,
            query: v["query"].as_str().unwrap_or("").to_lowercase(),
            regex: match v["regex"].as_str() {
                Some(r) => Some(build_regex(r, false)?),
                None => None,
            },
            cmd: v["cmd"]
                .as_str()
                .unwrap_or("")
                .split_whitespace()
                .map(str::to_string)
                .collect(),
            ids: None,
        };
        let st = self.0.st.lock().unwrap();
        if let Some(ids) = v["ids"].as_array() {
            let mut set = HashSet::new();
            for id in ids {
                set.insert(st.find(id.as_str().unwrap_or(""))?.id);
            }
            f.ids = Some(set);
        }
        if let Some(name) = v["selected_by"].as_str() {
            let peers: Vec<u64> = st
                .peers
                .iter()
                .filter(|p| p.id != st.me && p.name == name)
                .map(|p| p.id)
                .collect();
            if peers.is_empty() {
                return Err(format!(
                    "「{name}」という参加者はいません（status で確かめてください）"
                ));
            }
            let sel: HashSet<String> = peers
                .iter()
                .filter_map(|id| st.presence.get(id))
                .flat_map(|p| p["sel"].as_array().into_iter().flatten())
                .filter_map(|id| id.as_str().map(str::to_string))
                .collect();
            if sel.is_empty() {
                return Err(format!("{name} さんは今、何も選んでいません"));
            }
            f.ids = Some(match f.ids {
                Some(ids) => ids.intersection(&sel).cloned().collect(),
                None => sel,
            });
        }
        Ok(f)
    }

    /// 変えたコメントについての注意（check_comments と同じ見方で）
    fn notes(&self, ids: &HashSet<String>) -> Vec<String> {
        let (aspect, duration) = (self.0.media.aspect(), self.duration());
        let st = self.0.st.lock().unwrap();
        let comments = st.store.sorted();
        let found = problems(&comments, aspect, duration, Some(ids));
        let n = found.len();
        let mut out: Vec<String> = found
            .into_iter()
            .take(NOTES_MAX)
            .map(|(i, notes)| {
                let c = comments[i];
                format!(
                    "- {}「{}」（{}）: {}",
                    fmt_time(c.t),
                    clip_chars(&c.text, 20),
                    c.id,
                    notes.join("。")
                )
            })
            .collect();
        if n > NOTES_MAX {
            out.push(format!(
                "ほかに {} 件（check_comments で全部見られます）",
                n - NOTES_MAX
            ));
        }
        out
    }

    /// 書き込んで、結果と注意を返す
    pub(super) async fn write(
        &self,
        what: &str,
        items: Vec<(Comment, Op)>,
        select: bool,
        list: bool,
        report_to: &Reporter,
    ) -> Reply {
        let ids: Vec<Value> = match list {
            true => items
                .iter()
                .map(|(c, _)| json!({ "id": c.id, "t": c.t }))
                .collect(),
            false => vec![],
        };
        let touched: HashSet<String> = items
            .iter()
            .filter(|(_, op)| !matches!(op, Op::Delete { .. }))
            .map(|(c, _)| c.id.clone())
            .collect();
        let label = format!("{what} {} 件", items.len());
        let doing = format!("コメントを{what}中");
        let r = self
            .act(&doing, items, select, Some(&label), report_to)
            .await;
        let notes = if touched.is_empty() {
            vec![]
        } else {
            self.notes(&touched)
        };
        report(what, r, &ids, notes)
    }

    pub(super) fn tool_list(&self, args: &Value) -> Result<Reply, String> {
        let f = self.filter(args)?;
        let limit = args["limit"].as_u64().unwrap_or(300).clamp(1, 5000) as usize;
        let offset = args["offset"].as_u64().unwrap_or(0) as usize;
        let st = self.0.st.lock().unwrap();
        let hits: Vec<&Comment> = st
            .store
            .sorted()
            .into_iter()
            .filter(|c| f.matches(c))
            .collect();
        let mut out: Vec<String> = hits
            .iter()
            .skip(offset)
            .take(limit)
            .map(|c| comment_json(c).to_string())
            .collect();
        if hits.is_empty() {
            out.push("（当てはまるコメントはありません）".into());
        } else if offset + out.len() < hits.len() || offset > 0 {
            let next = offset + out.len();
            let more = if next < hits.len() {
                format!("続きは offset: {next}")
            } else {
                "これで全部です".into()
            };
            out.push(format!(
                "（{} 件のうち {} 件。{more}）",
                hits.len(),
                out.len()
            ));
        }
        Ok(Reply::ok(out.join("\n")))
    }

    pub(super) async fn tool_add(&self, args: &Value, to: &Reporter) -> Result<Reply, String> {
        let list = args["comments"]
            .as_array()
            .filter(|l| !l.is_empty())
            .ok_or("comments（[{t, text, cmd?}]）を指定してください")?;
        if list.len() > ITEMS_MAX {
            return Err(format!("一度に足せるのは {ITEMS_MAX} 件までです"));
        }
        let mut items = vec![];
        for (i, c) in list.iter().enumerate() {
            let n = i + 1;
            let t =
                time_arg(&c["t"]).ok_or(format!("{n} 件目: t（秒か \"1:23.45\"）を読めません"))?;
            let text = norm_text(c["text"].as_str().unwrap_or(""));
            if text.trim().is_empty() {
                return Err(format!("{n} 件目: text が空です"));
            }
            let cmd = norm_cmd(c["cmd"].as_str().unwrap_or(""));
            check_cmd(&cmd).map_err(|e| format!("{n} 件目: {e}"))?;
            let c = Comment {
                id: uuid_v7(),
                t,
                cmd,
                text,
            };
            let op = add_op(&c);
            items.push((c, op));
        }
        Ok(self.write("追加", items, true, true, to).await)
    }

    pub(super) async fn tool_update(&self, args: &Value, to: &Reporter) -> Result<Reply, String> {
        let list = args["updates"]
            .as_array()
            .filter(|l| !l.is_empty())
            .ok_or("updates（[{id, t?, cmd?, text?}]）を指定してください")?;
        if list.len() > ITEMS_MAX {
            return Err(format!("一度に変えられるのは {ITEMS_MAX} 件までです"));
        }
        let mut items: Vec<(Comment, Op)> = vec![];
        {
            let st = self.0.st.lock().unwrap();
            for (i, u) in list.iter().enumerate() {
                let at = |e: String| format!("{} 件目: {e}", i + 1);
                let cur = st.find(u["id"].as_str().unwrap_or("")).map_err(at)?;
                if items.iter().any(|(c, _)| c.id == cur.id) {
                    return Err(at(
                        "同じコメントを2回指定しています（1つにまとめてください）".into(),
                    ));
                }
                let mut next = cur.clone();
                if let Some(t) = opt_time(u, "t").map_err(at)? {
                    next.t = t;
                }
                if let Some(cmd) = u["cmd"].as_str() {
                    next.cmd = norm_cmd(cmd);
                    check_cmd(&next.cmd).map_err(at)?;
                }
                if let Some(text) = u["text"].as_str() {
                    next.text = norm_text(text);
                    if next.text.trim().is_empty() {
                        return Err(at("text が空です（消すなら delete_comments）".into()));
                    }
                }
                if let Some(op) = update_op(&cur, &next) {
                    items.push((next, op));
                }
            }
        }
        if items.is_empty() {
            return Ok(Reply::ok("変わるところがありませんでした"));
        }
        Ok(self.write("変更", items, true, true, to).await)
    }

    pub(super) async fn tool_delete(&self, args: &Value, to: &Reporter) -> Result<Reply, String> {
        let list = args["ids"]
            .as_array()
            .filter(|l| !l.is_empty())
            .ok_or("ids（[id, …]）を指定してください")?;
        if list.len() > ITEMS_MAX {
            return Err(format!("一度に消せるのは {ITEMS_MAX} 件までです"));
        }
        let mut items: Vec<(Comment, Op)> = vec![];
        {
            let st = self.0.st.lock().unwrap();
            for id in list {
                let c = st.find(id.as_str().unwrap_or(""))?;
                if items.iter().all(|(x, _)| x.id != c.id) {
                    let op = delete_op(&c);
                    items.push((c, op));
                }
            }
        }
        // 消す前に、消すものを選んで見せる
        Ok(self.write("削除", items, false, true, to).await)
    }

    pub(super) async fn tool_bulk(&self, args: &Value, to: &Reporter) -> Result<Reply, String> {
        let f = self.filter(&args["filter"])?;
        if f.is_empty() && args["all"].as_bool() != Some(true) {
            return Err("どのコメントかを filter で指定してください（全部なら all: true）".into());
        }
        let b = Bulk::parse(args)?;
        let (copy, delete) = (
            args["copy"].as_bool() == Some(true),
            args["delete"].as_bool() == Some(true),
        );
        if delete && (copy || !b.is_empty()) {
            return Err("delete は、ほかの直し方と一緒には使えません".into());
        }
        if !delete && b.is_empty() {
            return Err("直し方（shift・scale・cmd_add・cmd_remove・cmd_set・replace・delete のどれか）を指定してください".into());
        }
        // まとめて書き間違いを付けてしまわないように、先に断る
        let words = format!(
            "{} {}",
            b.cmd_add.join(" "),
            b.cmd_set.as_deref().unwrap_or("")
        );
        if let Some(e) = render::command_problems(&words).first() {
            return Err(e.clone());
        }
        let (mut items, mut show, mut blank, mut clamped, mut hits) =
            (vec![], vec![], 0, 0, 0usize);
        {
            let st = self.0.st.lock().unwrap();
            for c in st.store.sorted().into_iter().filter(|c| f.matches(c)) {
                hits += 1;
                if delete {
                    if show.len() < 10 {
                        show.push(comment_json(c).to_string());
                    }
                    items.push((c.clone(), delete_op(c)));
                    continue;
                }
                let Ok(mut n) = b.apply(c) else {
                    blank += 1;
                    continue;
                };
                check_cmd(&n.cmd)?;
                let t = b.scale.map_or(c.t, |(by, o)| o + (c.t - o) * by) + b.shift;
                if !(-0.005..=TIME_MAX).contains(&t) {
                    clamped += 1;
                }
                let op = if copy {
                    n.id = uuid_v7();
                    Some(add_op(&n))
                } else {
                    update_op(c, &n)
                };
                let Some(op) = op else { continue };
                if show.len() < 10 {
                    show.push(format!("{} → {}", comment_json(c), comment_json(&n)));
                }
                items.push((n, op));
            }
        }
        let what = match (delete, copy) {
            (true, _) => "削除",
            (_, true) => "複製",
            _ => "変更",
        };
        let mut head = vec![format!(
            "当てはまったコメント: {hits} 件、{what}するもの: {} 件",
            items.len()
        )];
        if blank > 0 {
            head.push(format!(
                "本文が空になるので、変えないもの: {blank} 件（消すなら delete）"
            ));
        }
        if clamped > 0 {
            head.push(format!(
                "時刻が 0 秒より前になるので、0 秒にそろえるもの: {clamped} 件"
            ));
        }
        let more = items.len().saturating_sub(show.len());
        head.extend(show);
        if more > 0 {
            head.push(format!("…ほか {more} 件"));
        }
        if args["dry_run"].as_bool() == Some(true) {
            if let Some((c, _)) = items.first() {
                self.show(|st| st.point(c.t, Some(c)));
            }
            head.insert(0, "試しただけで、まだ何も変えていません（dry_run）".into());
            return Ok(Reply::ok(head.join("\n")));
        }
        if items.is_empty() {
            return Ok(Reply::ok(head.join("\n")));
        }
        let mut r = self.write(what, items, !delete, false, to).await;
        r.text = format!("{}\n{}", head.join("\n"), r.text);
        Ok(r)
    }

    pub(super) async fn tool_check(&self, args: &Value) -> Result<Reply, String> {
        let f = self.filter(args)?;
        let (aspect, duration) = (self.0.media.aspect(), self.duration());
        let limit = args["limit"].as_u64().unwrap_or(100).clamp(1, 2000) as usize;
        let store = self.0.st.lock().unwrap().store.clone();
        let text = tokio::task::spawn_blocking(move || {
            let comments = store.sorted();
            let picked: Vec<&Comment> = comments.iter().copied().filter(|c| f.matches(c)).collect();
            let only: HashSet<String> = picked.iter().map(|c| c.id.clone()).collect();
            let found = problems(&comments, aspect, duration, Some(&only));
            let (max, peaks) = busiest(&picked, aspect);
            let mut out = vec![json!({
                "comments": picked.len(), "with_problems": found.len(),
                "video_duration": duration, "max_on_screen": max, "busiest": peaks,
            })
            .to_string()];
            for (i, notes) in found.iter().take(limit) {
                let mut o = comment_json(comments[*i]);
                o["text"] = json!(clip_chars(&comments[*i].text, 60));
                o["problems"] = json!(notes);
                out.push(o.to_string());
            }
            if found.len() > limit {
                out.push(format!("（ほか {} 件。from・to で絞るか limit を増やしてください）", found.len() - limit));
            }
            if found.is_empty() {
                out.push("気になるところはありませんでした（文字の幅は見積もりです。見た目は get_frames の comments: true で確かめられます）".into());
            }
            out.join("\n")
        })
        .await
        .map_err(|e| format!("確かめられませんでした: {e}"))?;
        Ok(Reply::ok(text))
    }

    pub(super) async fn tool_import(&self, args: &Value, to: &Reporter) -> Result<Reply, String> {
        let kind = args["format"].as_str().unwrap_or("").to_lowercase();
        let read = match (args["path"].as_str(), args["content"].as_str()) {
            (Some(p), None) if kind.is_empty() => files::read(&self.local_path(p)?),
            (Some(p), None) => std::fs::read_to_string(self.local_path(p)?)
                .map_err(Into::into)
                .and_then(|t| files::parse(&t, &kind)),
            (None, Some(c)) => files::parse(c, &kind),
            _ => {
                return Err(
                    "path（ファイルの場所）か content（中身）のどちらかを指定してください".into(),
                )
            }
        }
        .map_err(|e| format!("{e:#}"))?;
        let shift = match &args["shift"] {
            Value::Null => 0.0,
            v => v.as_f64().ok_or("shift は数で指定してください")?,
        };
        let replace = match args["mode"].as_str().unwrap_or("merge") {
            "merge" => false,
            "replace" => true,
            m => return Err(format!("mode「{m}」はありません（merge か replace）")),
        };
        let total = read.len();
        let (mut items, mut dup) = (vec![], 0);
        {
            let st = self.0.st.lock().unwrap();
            // 同じ内容のものは入れない。id がかぶれば振り直す（js/app.js の newComments と同じ）
            let mut keys: HashSet<_> = match replace {
                true => HashSet::new(),
                false => st.store.sorted().into_iter().map(content_key).collect(),
            };
            let mut ids: HashSet<String> = HashSet::new();
            let mut new = vec![];
            for i in read {
                if i.text.trim().is_empty() || !i.t.is_finite() {
                    continue;
                }
                let id = i.id.map(|i| i.to_ascii_lowercase()).filter(|i| is_uuid(i));
                let mut c = Comment {
                    id: id.unwrap_or_else(uuid_v7),
                    t: round2((i.t + shift).clamp(0.0, TIME_MAX)),
                    cmd: norm_cmd(&i.cmd).chars().take(CMD_LEN_MAX).collect(),
                    text: norm_text(&i.text),
                };
                if !keys.insert(content_key(&c)) {
                    dup += 1;
                    continue;
                }
                if ids.contains(&c.id) || (!replace && st.store.get(&c.id).is_some()) {
                    c.id = uuid_v7();
                }
                ids.insert(c.id.clone());
                new.push(c);
            }
            if replace {
                let next = Store::new(new);
                for op in st.store.ops_to(&next) {
                    let at = next.get(op.id()).or(st.store.get(op.id()));
                    items.push((at.cloned().ok_or("読み込めませんでした")?, op));
                }
            } else {
                items.extend(new.into_iter().map(|c| {
                    let op = add_op(&c);
                    (c, op)
                }));
            }
        }
        let head = format!("ファイルのコメント: {total} 件（同じ内容で除いたもの {dup} 件）");
        if args["dry_run"].as_bool() == Some(true) {
            let count = |f: fn(&Op) -> bool| items.iter().filter(|(_, o)| f(o)).count();
            return Ok(Reply::ok(format!(
                "試しただけで、まだ何も変えていません（dry_run）\n{head}\n足す {} 件・変える {} 件・消す {} 件",
                count(|o| matches!(o, Op::Add { .. })),
                count(|o| matches!(o, Op::Update { .. })),
                count(|o| matches!(o, Op::Delete { .. }))
            )));
        }
        if items.is_empty() {
            return Ok(Reply::ok(format!(
                "{head}\n新しく入れるものはありませんでした"
            )));
        }
        let mut r = self.write("読み込み", items, true, false, to).await;
        r.text = format!("{head}\n{}", r.text);
        Ok(r)
    }

    pub(super) async fn tool_export(&self, args: &Value) -> Result<Reply, String> {
        let f = self.filter(args)?;
        let items: Vec<Item> = {
            let st = self.0.st.lock().unwrap();
            let list = st.store.sorted().into_iter();
            list.filter(|c| f.matches(c)).map(item_of).collect()
        };
        let format = args["format"].as_str().unwrap_or("json").to_lowercase();
        let media = &self.0.media;
        let text = match format.as_str() {
            "json" => files::to_json(&items),
            "csv" => files::to_csv(&items),
            "xml" => files::to_xml(&items),
            // 動画に重ねて再生できる字幕（mpv など）
            "ass" => {
                let (_, h) = media
                    .video()
                    .and_then(|v| v.size)
                    .unwrap_or((1920.0, 1080.0));
                let (w, h) = render::even_size(h.round() as u32, media.aspect());
                media.ass(&items, w, h, 0.0, None)
            }
            _ => {
                return Err(format!(
                    "形式「{format}」はありません（json・csv・xml・ass）"
                ))
            }
        };
        let n = items.len();
        if args["inline"].as_bool() == Some(true) {
            if text.chars().count() > INLINE_MAX {
                return Err(format!("大きいので結果には入れられません（{n} 件）。from・to で絞るか、inline を外してファイルに書き出してください"));
            }
            return Ok(Reply::ok(text));
        }
        let project = self.0.project.lock().unwrap().1.clone();
        let name: String = project
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || "-_.".contains(c) {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let path = media
            .new_file(
                &format!("{}.comments", name.trim_start_matches('.')),
                &format,
            )
            .and_then(|p| {
                render::write_new_file(&p, text.as_bytes())?;
                Ok(p)
            })
            .map_err(|e| format!("書き出せませんでした: {e:#}"))?;
        Ok(Reply::ok(format!(
            "{n} 件のコメントを書き出しました: {}",
            path.display()
        )))
    }
}

/// コマンドの長さの上限（文字。画面の CMD_MAX と同じ）
const CMD_LEN_MAX: usize = 1000;

fn check_cmd(cmd: &str) -> Result<(), String> {
    if cmd.chars().count() > CMD_LEN_MAX {
        return Err("cmd が長すぎます".into());
    }
    Ok(())
}

fn is_uuid(s: &str) -> bool {
    s.len() == 36
        && s.char_indices().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(id: &str, t: f64, cmd: &str, text: &str) -> Comment {
        Comment {
            id: id.into(),
            t,
            cmd: cmd.into(),
            text: text.into(),
        }
    }

    #[test]
    fn filters_by_effective_command() {
        assert!(has_command("", "naka") && has_command("red", "medium"));
        assert!(has_command("ue red", "#f00") && has_command("#FF0000", "red"));
        assert!(!has_command("ue shita", "shita") && has_command("ue shita", "ue"));
        assert!(has_command("full", "full") && !has_command("", "full"));
        assert!(has_command("@3", "@3") && has_command("", "@3") && !has_command("@5", "@3"));
        let f = Filter {
            from: Some(1.0),
            to: Some(2.0),
            regex: Some(build_regex("^w+$", false).unwrap()),
            ..Default::default()
        };
        assert!(f.matches(&c("a", 1.0, "", "www")) && !f.matches(&c("a", 1.0, "", "awww")));
        assert!(!f.matches(&c("a", 2.5, "", "www")));
        assert!(Filter::default().is_empty() && !f.is_empty());
    }

    #[test]
    fn edits_commands_by_kind() {
        let w = |s: &str| -> Vec<String> { s.split_whitespace().map(str::to_string).collect() };
        // 足すと、同じ種類のものは置き換わる
        assert_eq!(edit_cmd("ue red big", &w("blue"), &[]), "ue blue big");
        assert_eq!(edit_cmd("", &w("shita @5"), &[]), "shita @5");
        assert_eq!(
            edit_cmd("full red", &w("full ender"), &[]),
            "full red ender"
        );
        assert_eq!(edit_cmd("ue red #00ff00 big", &[], &w("color big")), "ue");
        assert_eq!(edit_cmd("184 ue", &w("184"), &w("pos")), "184");
    }

    #[test]
    fn bulk_edits() {
        let b = |v: Value| Bulk::parse(&v);
        let a = c("a", 10.0, "red", "ABCw");
        let r = b(json!({ "shift": -0.5, "cmd_add": "ue" })).unwrap();
        assert_eq!(r.apply(&a), Ok(c("a", 9.5, "red ue", "ABCw")));
        let r = b(json!({ "shift": -20 })).unwrap();
        assert_eq!(r.apply(&a).unwrap().t, 0.0);
        let r = b(json!({ "scale": { "by": 0.5, "origin": "0:02" } })).unwrap();
        assert_eq!(r.apply(&a).unwrap().t, 6.0);
        // 正規表現でなければ $ や . は文字どおり
        let r =
            b(json!({ "replace": { "find": "b", "with": "$1", "ignore_case": true } })).unwrap();
        assert_eq!(r.apply(&a).unwrap().text, "A$1Cw");
        let r =
            b(json!({ "replace": { "find": "(A)(B)", "with": "$2$1", "regex": true } })).unwrap();
        assert_eq!(r.apply(&a).unwrap().text, "BACw");
        assert!(
            b(json!({ "replace": { "find": ".*", "with": "", "regex": true } }))
                .unwrap()
                .apply(&a)
                .is_err()
        );
        for bad in [
            json!({ "replace": { "find": "(", "regex": true } }),
            json!({ "replace": { "with": "x" } }),
            json!({ "scale": { "by": 0 } }),
            json!({ "scale": {} }),
            json!({ "shift": "x" }),
        ] {
            assert!(b(bad).is_err());
        }
        assert!(b(json!({})).unwrap().is_empty());
    }

    #[test]
    fn finds_problems() {
        let mut list: Vec<Comment> = (0..20)
            .map(|i| c(&format!("s{i:02}"), 5.0, "ue big", &format!("弾幕{i}")))
            .collect();
        list.push(c("typo", 1.0, "uee redd shita ue", "x"));
        list.push(c("late", 40.0, "", "おそい"));
        list.push(c("d1", 20.0, "", "同じ"));
        list.push(c("d2", 20.0, "", "同じ"));
        list.push(c("long", 25.0, "", &"あ".repeat(200)));
        list.push(c("ok", 15.0, "red 184", "ふつう"));
        let refs: Vec<&Comment> = list.iter().collect();
        let found = problems(&refs, 16.0 / 9.0, Some(30.0), None);
        let of = |id: &str| {
            found
                .iter()
                .find(|(i, _)| list[*i].id == id)
                .map(|(_, n)| n.join("|"))
                .unwrap_or_default()
        };
        assert!(of("typo").contains("「uee」") && of("typo").contains("「redd」"));
        assert!(of("typo").contains("「ue」は無視されます"));
        assert!(of("late").contains("0:30.00") && of("d1").contains("同じ時刻"));
        assert!(of("long").contains("速く流れます") && of("ok").is_empty());
        let over = found.iter().filter(|(_, n)| n[0].contains("重なります"));
        // big は 384 の高さに 8 段（39 * 1.11 = 43 ずつ）入る
        assert_eq!(over.count(), 12);
        // 一部だけを見るときも、重なりは全体の配置で決まる
        let only = HashSet::from(["ok".to_string()]);
        assert!(problems(&refs, 16.0 / 9.0, Some(30.0), Some(&only)).is_empty());
        let (max, peaks) = busiest(&refs, 16.0 / 9.0);
        assert_eq!(
            (max, &peaks[0]["count"], &peaks[0]["t"]),
            (20, &json!(20), &json!(5.0))
        );
    }

    #[test]
    fn uuid_check() {
        assert!(is_uuid(&uuid_v7()));
        assert!(!is_uuid("x") && !is_uuid(&"0".repeat(36)));
    }
}
