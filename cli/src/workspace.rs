// SPDX-FileCopyrightText: 2026 Igarin
// SPDX-License-Identifier: Apache-2.0
//! 作業フォルダ：コメント（comments.jsonl）、変更の記録（.komenagare/log.jsonl）、git の履歴。
//!
//! comments.jsonl は1行1コメント（時刻順）。git の差分やマージがコメント単位になる。
//! クライアントから変更が届くと、まず log.jsonl に書き足してから受け取ったと返し、comments.jsonl の書き込みと
//! git のコミットは書き込み担当が順に行う（溜まっていればまとめて1回で）。どこまで書き込んだかは
//! .komenagare/saved に残し、起動したときにそれより新しい記録を当て直す（途中で止まっても変更を失わない）。

use crate::store::{Change, Comment, Store};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const COMMENTS_FILE: &str = "comments.jsonl";
const META_DIR: &str = ".komenagare";
const LOG_FILE: &str = "log.jsonl";
/// --remote で打たれたコマンドの記録
pub const COMMANDS_FILE: &str = "commands.log";
/// comments.jsonl に書き込み終えた記録の通し番号（rev）
const SAVED_FILE: &str = "saved";
/// 「あとで」にした衝突（全員に見せる。解決するまで残す）
const CONFLICTS_FILE: &str = "conflicts.json";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GitMode {
    /// git があれば使い、なければ警告して履歴なしで動く
    Auto,
    /// git がなければ起動しない
    Require,
    /// 使わない
    Off,
}

pub struct Workspace {
    pub dir: PathBuf,
    /// 作業フォルダごとの id（ブラウザ側の控えを作業フォルダごとに分けるため）
    pub id: String,
    pub git: bool,
    /// git の user.name / user.email が未設定のときに補う
    git_identity: bool,
}

/// .komenagare/log.jsonl の1行
#[derive(Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub rev: u64,
    pub time: u64,
    pub author: String,
    pub change: Change,
}

/// 記録の1行を読む。けた外れの通し番号のものは使わない（.komenagare は git checkout で書き換えられることがあり、
/// 続きの番号があふれる。ブラウザは 2^53 までしか正しく扱えない）
fn parse_log(line: &str) -> Option<LogEntry> {
    serde_json::from_str::<LogEntry>(line)
        .ok()
        .filter(|e| e.rev < 1 << 53)
}

impl Workspace {
    /// 作業フォルダか（komenagare init で作ったか）
    pub fn is_workspace(dir: &Path) -> bool {
        // シンボリックリンクもたどらずに「ある」とみなす（open で読むときに断る）
        std::fs::symlink_metadata(dir.join(META_DIR).join("id")).is_ok()
    }

    /// 作業フォルダを作る（komenagare init）。git が使えれば git の管理下にして、最初のコミットをする
    pub fn init(dir: &Path, git_mode: GitMode) -> Result<Workspace> {
        Self::init_inner(dir, git_mode, None)
    }

    /// まとめフォルダ（collection.rs）に載っているプロジェクトを開く。作業用の記録（.komenagare。git に入れない）が
    /// 無ければ（git で複製した直後など）、載っている id で作る。id が違っていれば載っている方に合わせる
    /// （複製したそれぞれの場所で同じ id になり、共有のリンクが変わらないように）
    pub fn adopt(dir: &Path, git_mode: GitMode, id: &str) -> Result<Workspace> {
        if !Self::is_workspace(dir) {
            return Self::init_inner(dir, git_mode, Some(id));
        }
        let ws = Self::open(dir, git_mode)?;
        if ws.id == id {
            return Ok(ws);
        }
        write_new(&meta_dir(&ws.dir)?.join("id"), id.as_bytes())?;
        Self::open(dir, git_mode)
    }

    fn init_inner(dir: &Path, git_mode: GitMode, id: Option<&str>) -> Result<Workspace> {
        if git_mode == GitMode::Require && !git_available() {
            bail!("git が見つかりません（--require-git が指定されています）");
        }
        std::fs::create_dir_all(dir).with_context(|| format!("{} を作れません", dir.display()))?;
        let dir = dir.canonicalize()?;
        if Self::is_workspace(&dir) {
            bail!(
                "{} は既に作業フォルダです（komenagare で始められます）",
                dir.display()
            );
        }
        std::fs::create_dir_all(dir.join(META_DIR))?;
        // .komenagare がシンボリックリンクなら作業フォルダの外に書いてしまうので断る（meta_dir）
        let meta = meta_dir(&dir)?;
        create_if_missing(&dir.join(COMMENTS_FILE))?;
        let id = id.map_or_else(crate::store::uuid_v7, str::to_string);
        write_new(&meta.join("id"), id.as_bytes())?;

        // （まだ git の管理下にないこともあるので、--require-git でも止めずに開く）
        let mut ws = Self::open(
            &dir,
            if git_mode == GitMode::Off {
                GitMode::Off
            } else {
                GitMode::Auto
            },
        )?;
        if git_mode == GitMode::Off || !git_available() {
            return Ok(ws);
        }
        if !ws.git {
            ws.git = true;
            ws.git_identity = needs_identity(&ws.dir);
            ws.run_git(&["init", "-q"])?;
        }
        // 作業用の記録は履歴に入れない
        let ignore = ws.dir.join(".gitignore");
        // シンボリックリンクなら、その先（作業フォルダの外かもしれない）には書かない
        if std::fs::symlink_metadata(&ignore).is_ok_and(|m| !m.is_file()) {
            bail!("{} がファイルではありません", ignore.display());
        }
        let cur = std::fs::read_to_string(&ignore).unwrap_or_default();
        if !cur
            .lines()
            .any(|l| l.trim() == "/.komenagare/" || l.trim() == ".komenagare/")
        {
            std::fs::write(
                &ignore,
                format!(
                    "{cur}{}/.komenagare/\n",
                    if cur.is_empty() || cur.ends_with('\n') {
                        ""
                    } else {
                        "\n"
                    }
                ),
            )?;
        }
        let _git = git_lock();
        ws.run_git(&["add", "--", COMMENTS_FILE, ".gitignore"])?;
        // git で複製したフォルダを init し直したとき（どちらのファイルも変わっていない）は、空のコミットを作らない
        let unchanged = git_out(&ws.dir, &["rev-parse", "--verify", "-q", "HEAD"]).is_ok()
            && git_out(
                &ws.dir,
                &[
                    "diff",
                    "--cached",
                    "--quiet",
                    "--",
                    COMMENTS_FILE,
                    ".gitignore",
                ],
            )
            .is_ok();
        if !unchanged {
            ws.commit(
                &[COMMENTS_FILE, ".gitignore"],
                "komenagare: 作業フォルダを作成",
                "komenagare",
                "komenagare@localhost",
                &[],
            )?;
        }
        Ok(ws)
    }

    /// 作業フォルダを開く（komenagare）。作業フォルダでなければ何も作らずに止める
    pub fn open(dir: &Path, git_mode: GitMode) -> Result<Workspace> {
        if !Self::is_workspace(dir) {
            let shown = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
            let arg = if dir == Path::new(".") {
                String::new()
            } else {
                format!(" {}", dir.display())
            };
            // git で複製したフォルダには、作業用の記録（.komenagare。git に入れない）が無い
            let cloned = dir.join(COMMENTS_FILE).is_file();
            bail!(
                "{} はコメナガレの作業フォルダではありません。\n\
                 作業フォルダを作るには: komenagare init{arg}{}",
                shown.display(),
                if cloned {
                    "\n（comments.jsonl はあるので、git で複製したフォルダなら init し直すとコメントはそのままで開けます）"
                } else {
                    ""
                }
            );
        }
        let dir = dir.canonicalize()?;
        let id = read_id(&dir)?;
        create_if_missing(&dir.join(COMMENTS_FILE))?;
        let mut ws = Workspace {
            dir,
            id,
            git: false,
            git_identity: false,
        };
        if git_mode == GitMode::Off {
            return Ok(ws);
        }
        if !git_available() {
            if git_mode == GitMode::Require {
                bail!("git が見つかりません（--require-git が指定されています）");
            }
            eprintln!("警告: git が見つからないため、変更の履歴は残りません（comments.jsonl への書き込みだけ行います）");
            eprintln!("      履歴を残すには git をインストールしてください: https://git-scm.com/downloads");
            return Ok(ws);
        }
        // git のリポジトリの中身のようなファイルを置かれていたら、git は使わない（理由を知らせる）
        if let Err(e) = check_git_dir(&ws.dir) {
            eprintln!("警告: {e:#}");
        }
        // git の管理下でなければ（init --no-git で作ったときなど）履歴は残さない
        if git_out(&ws.dir, &["rev-parse", "--is-inside-work-tree"]).is_err() {
            if git_mode == GitMode::Require {
                bail!(
                    "{} は git の管理下にありません（--require-git が指定されています）",
                    ws.dir.display()
                );
            }
            return Ok(ws);
        }
        ws.git = true;
        ws.git_identity = needs_identity(&ws.dir);
        Ok(ws)
    }

    pub fn load_comments(&self) -> Result<Vec<Comment>> {
        check_place(&self.dir)?;
        let path = self.dir.join(COMMENTS_FILE);
        if is_symlink(&path) {
            bail!(
                "{} がシンボリックリンクになっています（作業フォルダの外のファイルは読みません）",
                path.display()
            );
        }
        let text = std::fs::read_to_string(path)?;
        let mut out = vec![];
        for (i, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            out.push(
                serde_json::from_str(line)
                    .with_context(|| format!("{} の {} 行目を読めません", COMMENTS_FILE, i + 1))?,
            );
        }
        Ok(out)
    }

    /// これまでに適用した変更セットの id、最後の通し番号、最近の記録（古い順に最大 keep 件）
    pub fn load_log(&self, keep: usize) -> Result<(HashSet<String>, u64, VecDeque<LogEntry>)> {
        let (mut ids, mut rev, mut recent) = (HashSet::new(), 0, VecDeque::new());
        if let Some(text) = read_meta(&self.dir, LOG_FILE) {
            for line in text.lines() {
                if let Some(e) = parse_log(line) {
                    ids.insert(e.change.id.clone());
                    rev = rev.max(e.rev);
                    recent.push_back(e);
                    if recent.len() > keep {
                        recent.pop_front();
                    }
                }
            }
        }
        Ok((ids, rev, recent))
    }

    /// 保留中の衝突（読めなければ空）
    pub fn load_conflicts(&self) -> Vec<serde_json::Value> {
        read_meta(&self.dir, CONFLICTS_FILE)
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn conflicts_path(&self) -> PathBuf {
        self.dir.join(META_DIR).join(CONFLICTS_FILE)
    }

    pub fn append_log(&self, e: &LogEntry) -> Result<()> {
        append_log_in(&self.dir, e)
    }

    /// comments.jsonl に書き込み終えた記録の通し番号（無ければ None。古い版の作業フォルダ）
    pub fn saved_rev(&self) -> Option<u64> {
        read_meta(&self.dir, SAVED_FILE)?.trim().parse().ok()
    }

    pub fn set_saved_rev(&self, rev: u64) -> Result<()> {
        let dir = meta_dir(&self.dir)?;
        let tmp = dir.join("saved.tmp");
        write_new(&tmp, rev.to_string().as_bytes())?;
        std::fs::rename(&tmp, dir.join(SAVED_FILE))?;
        Ok(())
    }

    /// 記録にあるが comments.jsonl にまだ書き込んでいない変更（通し番号が saved より大きいもの。古い順）
    pub fn unsaved_log(&self, saved: u64) -> Vec<LogEntry> {
        read_meta(&self.dir, LOG_FILE)
            .map(|text| {
                text.lines()
                    .filter_map(parse_log)
                    .filter(|e| e.rev > saved)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 前に止まったときに書き込めていなかった変更を当てて書き込む（当てた件数を返す）。
    /// 古い版の作業フォルダ（.komenagare/saved が無い）は、記録を書き込んだ後に足していたので、全部書き込み済みとみなす。
    /// 書き込んだ後に止まって saved を更新できていなかったものも、当て直すと衝突して何も変わらない
    pub fn recover(&self, store: &mut Store, rev: u64) -> Result<usize> {
        let Some(saved) = self.saved_rev() else {
            self.set_saved_rev(rev)?;
            return Ok(0);
        };
        let pending = self.unsaved_log(saved);
        if pending.is_empty() {
            if saved != rev {
                self.set_saved_rev(rev)?;
            }
            return Ok(0);
        }
        let mut changed = 0;
        for e in &pending {
            if store.apply(&e.change, false).applied.is_some() {
                changed += 1;
            }
        }
        if changed > 0 {
            let ids: Vec<(&str, &str)> = pending
                .iter()
                .map(|e| ("Change-Id", e.change.id.as_str()))
                .collect();
            self.save(
                store,
                &format!("komenagare: 前回書き込めていなかった変更 {changed} 件を書き込み"),
                "komenagare",
                "komenagare@localhost",
                &ids,
            )?;
        }
        self.set_saved_rev(rev)?;
        Ok(changed)
    }

    /// comments.jsonl を書き換え（途中で止まっても壊れないよう、別名に書いてから置き換える）、git にコミットする
    pub fn save(
        &self,
        store: &Store,
        message: &str,
        author: &str,
        email: &str,
        trailers: &[(&str, &str)],
    ) -> Result<()> {
        let mut body = String::new();
        for c in store.sorted() {
            body.push_str(&serde_json::to_string(c)?);
            body.push('\n');
        }
        let tmp = meta_dir(&self.dir)?.join("comments.jsonl.tmp");
        write_new(&tmp, body.as_bytes())?;
        std::fs::rename(&tmp, self.dir.join(COMMENTS_FILE))?;
        if self.git {
            let _git = git_lock();
            retry_locked(|| {
                self.run_git(&["add", "--", COMMENTS_FILE])?;
                self.commit(&[COMMENTS_FILE], message, author, email, trailers)
            })?;
        }
        Ok(())
    }

    /// paths（作業フォルダからの相対）だけをコミットする。1つのリポジトリに複数のプロジェクト（作業フォルダ）を
    /// 入れたときに、ほかのプロジェクトや、人が git add しておいたファイルまで一緒にコミットしないように
    fn commit(
        &self,
        paths: &[&str],
        message: &str,
        author: &str,
        email: &str,
        trailers: &[(&str, &str)],
    ) -> Result<()> {
        let mut msg = message.to_string();
        if !trailers.is_empty() {
            msg.push_str("\n\n");
            for (k, v) in trailers {
                // 値は参加者が決める（Change-Id は変更セットの id）ので、改行で勝手に
                // 別の行（偽の Co-authored-by など）を足せないよう、clean で改行を落とす
                msg.push_str(&format!("{}: {}\n", clean(k), clean(v)));
            }
        }
        let author = format!("{} <{}>", clean(author), clean(email));
        let mut args = vec![
            "commit",
            "-q",
            "--no-verify",
            "--allow-empty",
            "-m",
            &msg,
            "--author",
            &author,
            "--",
        ];
        args.extend_from_slice(paths);
        self.run_git(&args)
    }

    fn run_git(&self, args: &[&str]) -> Result<()> {
        run_git(&self.dir, self.git_identity, args)
    }
}

/// dir（とその上のフォルダ。.git のあるフォルダまで）が、git のリポジトリの中身（HEAD・objects・refs など）の
/// ように見えたら断る。git は .git が無いフォルダでも、その形のファイルがあればリポジトリとして扱い、
/// そこの config（core.sshCommand・core.fsmonitor など、プログラムを動かせる設定）を読む。
/// まとめフォルダの中のプロジェクトは自分の .git を持たないので、--remote git の参加者が checkout で
/// その形のファイルを置くと、ホストの git（自動のコミットも）に好きな設定を読ませられてしまう。
/// 新しい git には safe.bareRepository=explicit も渡すが、古い git はそれを知らないので、ここでも確かめる
pub fn check_git_dir(dir: &Path) -> Result<()> {
    let there = |p: PathBuf| std::fs::symlink_metadata(p).is_ok();
    // 上のフォルダもたどれるよう、絶対パスにしてから見る
    let abs = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let mut cur = Some(abs.as_path());
    while let Some(d) = cur {
        if there(d.join(".git")) {
            return Ok(());
        }
        if there(d.join("HEAD"))
            && (there(d.join("commondir")) || (there(d.join("objects")) && there(d.join("refs"))))
        {
            bail!(
                "{} に git のリポジトリの中身のようなファイル（HEAD・objects・refs など）があるため、git を動かしません（身に覚えがなければ、それらを消してください）",
                d.display()
            );
        }
        cur = d.parent();
    }
    Ok(())
}

/// git の決まった設定（ホストが動かす git と、--remote git の git の両方に渡す）
pub const GIT_SAFE_CONFIG: [(&str, &str); 2] = [
    // 見つけたフォルダそのものをリポジトリとして使わない（check_git_dir と同じ理由。git 2.38 から）
    ("safe.bareRepository", "explicit"),
    // シンボリックリンクを作らない（行き先を書いたふつうのファイルにする）。参加者が fetch した中身を
    // checkout して作業フォルダの外へのリンクを置くと、git diff や git blame でその先のファイルを読めたり、
    // まとめフォルダのほかのプロジェクトをリンクに差し替えて、別のフォルダで git を動かせたりする
    ("core.symlinks", "false"),
];

/// ホストが dir で動かす git（フックは動かさない・パスは書いたとおりに読む）
fn git_cmd(dir: &Path) -> Result<Command> {
    check_git_dir(dir)?;
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir);
    // フックは動かさない（--no-verify では post-commit などは止まらない。フックの置き場所が作業ツリーの
    // 中（husky など）だと、--remote git の参加者が checkout で置いたフックが自動のコミットで動いてしまう）
    cmd.arg("-c")
        .arg(format!("core.hooksPath={}", no_hooks_path().display()));
    for (k, v) in GIT_SAFE_CONFIG {
        cmd.arg("-c").arg(format!("{k}={v}"));
    }
    // パスに入った [ ] や * を、ほかのファイルにも当たる模様として読ませない（プロジェクトの名前に [ ] が
    // 入っていると、ほかのプロジェクトまで git add / git rm してしまう）。模様を使うところだけ 0 にする
    cmd.env("GIT_LITERAL_PATHSPECS", "1");
    Ok(cmd)
}

/// ホストの外の git（--remote の参加者や、ホストの人が端末で打ったもの）が動いている間は、index.lock などが
/// あって失敗する。少し待ってやり直す（やり直さないと、次に変更があるまでコミットされないまま残る）
fn retry_locked(mut f: impl FnMut() -> Result<()>) -> Result<()> {
    const TRIES: u32 = 8;
    for i in 0.. {
        match f() {
            Err(e) if i < TRIES && format!("{e:#}").contains(".lock'") => {
                std::thread::sleep(std::time::Duration::from_millis(50 << i.min(4)));
            }
            r => return r,
        }
    }
    unreachable!()
}

fn run_git(dir: &Path, identity: bool, args: &[&str]) -> Result<()> {
    let mut cmd = git_cmd(dir)?;
    if identity {
        cmd.args([
            "-c",
            "user.name=komenagare",
            "-c",
            "user.email=komenagare@localhost",
        ]);
    }
    let out = cmd.args(args).output().context("git を実行できません")?;
    if !out.status.success() {
        bail!(
            "git {} に失敗しました: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// git を動かして標準出力を返す（フックは動かさない）。identity なら名前とメールを補う。env と標準入力も渡せる。
/// まとめフォルダの取り込み・分けるときに使う
pub fn git_with(
    dir: &Path,
    identity: bool,
    args: &[&str],
    env: &[(&str, &str)],
    input: Option<&[u8]>,
) -> Result<String> {
    use std::io::Write;
    use std::process::Stdio;
    let mut cmd = git_cmd(dir)?;
    if identity {
        cmd.args([
            "-c",
            "user.name=komenagare",
            "-c",
            "user.email=komenagare@localhost",
        ]);
    }
    cmd.args(args).envs(env.iter().copied());
    cmd.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = cmd.spawn().context("git を実行できません")?;
    if let Some(data) = input {
        let mut stdin = child.stdin.take().context("git に渡せません")?;
        // 大きな入力でも詰まらないよう、書き込みは別の thread で行う
        let data = data.to_vec();
        let writer = std::thread::spawn(move || stdin.write_all(&data));
        let out = child.wait_with_output()?;
        let _ = writer.join();
        return git_result(args, out);
    }
    git_result(args, child.wait_with_output()?)
}

fn git_result(args: &[&str], out: std::process::Output) -> Result<String> {
    if !out.status.success() {
        bail!(
            "git {} に失敗しました: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// タイムマシン（画面で comments.jsonl の履歴をさかのぼる）の1コミット
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Snapshot {
    /// コミットの id（16進）
    pub id: String,
    /// コミットした時刻（ミリ秒）
    pub time: u64,
    pub author: String,
    /// コミットの説明の1行目
    pub subject: String,
    /// そのコミットで書き込んだ変更セットの id（コミットの Change-Id。画面の変更履歴と突き合わせる）
    pub changes: Vec<String>,
}

/// コミットの id として受け取ってよい形か（16進 40 文字か 64 文字。オプションや別の書き方を git に渡さない）
pub fn commit_id_ok(id: &str) -> bool {
    (id.len() == 40 || id.len() == 64)
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// git log の出力（1コミット1行、項目は \x1f 区切り）を読む
fn parse_snapshots(text: &str) -> Vec<Snapshot> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.split('\x1f');
            let id = f.next()?.to_string();
            let time = f.next()?.trim().parse::<u64>().ok()?.saturating_mul(1000);
            let author = f.next()?.to_string();
            let changes = f
                .next()?
                .split(',')
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .map(str::to_string)
                .collect();
            let subject = f.next().unwrap_or("").to_string();
            commit_id_ok(&id).then_some(Snapshot {
                id,
                time,
                author,
                subject,
                changes,
            })
        })
        .collect()
}

const SNAPSHOT_FORMAT: &str =
    "--format=%H%x1f%ct%x1f%an%x1f%(trailers:key=Change-Id,valueonly,separator=%x2C)%x1f%s";

/// タイムマシン: dir の comments.jsonl を変えたコミット（新しい順に最大 limit 件）。
/// まだコミットが無ければ空。git の管理下でなければ Err
pub fn snapshots(dir: &Path, limit: usize) -> Result<Vec<Snapshot>> {
    if !in_git(dir) {
        bail!("このプロジェクトは git で記録していないため、さかのぼれません");
    }
    if git_out(dir, &["rev-parse", "--verify", "-q", "HEAD"]).is_err() {
        return Ok(vec![]);
    }
    let n = format!("-n{limit}");
    // 署名の確かめ（gpg など）や色は使わない。パスは作業フォルダからの相対（まとめフォルダの中でも、そのプロジェクトの分だけ）
    let out = git_with(
        dir,
        false,
        &[
            "-c",
            "log.showSignature=false",
            "log",
            "--no-color",
            "--no-show-signature",
            &n,
            SNAPSHOT_FORMAT,
            "--",
            COMMENTS_FILE,
        ],
        &[],
        None,
    )?;
    Ok(parse_snapshots(&out))
}

/// タイムマシン: コミット commit のときの dir の comments.jsonl（そのコミットの説明も返す）。
/// そのときファイルが無ければコメントなし
pub fn comments_at(dir: &Path, commit: &str) -> Result<(Snapshot, Vec<Comment>)> {
    if !commit_id_ok(commit) {
        bail!("コミットの指定が正しくありません");
    }
    if !in_git(dir) {
        bail!("このプロジェクトは git で記録していないため、さかのぼれません");
    }
    let info = git_with(
        dir,
        false,
        &[
            "-c",
            "log.showSignature=false",
            "log",
            "--no-color",
            "--no-show-signature",
            "-n1",
            SNAPSHOT_FORMAT,
            commit,
            "--",
        ],
        &[],
        None,
    )
    .context("そのコミットが見つかりません")?;
    let Some(info) = parse_snapshots(&info).into_iter().next() else {
        bail!("そのコミットが見つかりません");
    };
    // 「./」で作業フォルダからの相対にする（まとめフォルダなら、そのプロジェクトのフォルダの中）
    let path = format!("{commit}:./{COMMENTS_FILE}");
    if git_with(dir, false, &["cat-file", "-e", &path], &[], None).is_err() {
        return Ok((info, vec![]));
    }
    let text = git_with(dir, false, &["cat-file", "blob", &path], &[], None)?;
    let mut out = vec![];
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        out.push(serde_json::from_str(line).with_context(|| {
            format!(
                "{} の {} 行目を読めません（コミット {}）",
                COMMENTS_FILE,
                i + 1,
                &commit[..7]
            )
        })?);
    }
    Ok((info, out))
}

/// タイムマシン: あるコミットで最後に変えたコメント（git blame。comments.jsonl は1行1コメントなので、行を最後に変えたコミット）
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Edit {
    pub commit: String,
    /// コミットした時刻（ミリ秒）
    pub time: u64,
    pub author: String,
    /// そのコミットで最後に変えたコメントの id
    pub ids: Vec<String>,
}

/// git blame --porcelain の出力を、コミットごとにまとめる（新しい順）
fn parse_blame(text: &str) -> Vec<Edit> {
    let mut by: Vec<Edit> = vec![];
    let mut cur: Option<usize> = None;
    for line in text.lines() {
        if let Some(content) = line.strip_prefix('\t') {
            let id = serde_json::from_str::<serde_json::Value>(content)
                .ok()
                .and_then(|v| v["id"].as_str().map(str::to_string));
            if let (Some(i), Some(id)) = (cur, id) {
                by[i].ids.push(id);
            }
            continue;
        }
        let mut words = line.split(' ');
        let first = words.next().unwrap_or("");
        if commit_id_ok(first) && words.next().is_some() {
            cur = Some(match by.iter().position(|e| e.commit == first) {
                Some(i) => i,
                None => {
                    by.push(Edit {
                        commit: first.to_string(),
                        time: 0,
                        author: String::new(),
                        ids: vec![],
                    });
                    by.len() - 1
                }
            });
        } else if let (Some(i), Some(t)) = (cur, line.strip_prefix("committer-time ")) {
            by[i].time = t.trim().parse::<u64>().unwrap_or(0).saturating_mul(1000);
        } else if let (Some(i), Some(a)) = (cur, line.strip_prefix("author ")) {
            by[i].author = a.to_string();
        }
    }
    by.retain(|e| !e.ids.is_empty());
    by.sort_by_key(|e| std::cmp::Reverse(e.time));
    by
}

/// タイムマシン: コミット commit のときの各コメントを、最後に変えたコミット（git blame）
pub fn edits_at(dir: &Path, commit: &str) -> Result<Vec<Edit>> {
    if !commit_id_ok(commit) {
        bail!("コミットの指定が正しくありません");
    }
    let out = git_with(
        dir,
        false,
        &[
            // リポジトリの設定で、ほかのファイルを読ませない
            "-c",
            "blame.ignoreRevsFile=",
            "blame",
            "--porcelain",
            commit,
            "--",
            COMMENTS_FILE,
        ],
        &[],
        None,
    )?;
    Ok(parse_blame(&out))
}

/// 名前とメールを補う必要があるか（git の user.email が未設定）
pub fn git_needs_identity(dir: &Path) -> bool {
    needs_identity(dir)
}

/// dir が git の管理下か
pub fn in_git(dir: &Path) -> bool {
    git_available() && git_out(dir, &["rev-parse", "--is-inside-work-tree"]).is_ok()
}

/// dir の入っている git のリポジトリの一番上（git の管理下でなければ None）
pub fn git_top(dir: &Path) -> Option<PathBuf> {
    let top = git_out(dir, &["rev-parse", "--show-toplevel"]).ok()?;
    PathBuf::from(top.trim_end_matches(['\r', '\n']))
        .canonicalize()
        .ok()
}

/// git の記録（index）にあるファイルのうち、途中のフォルダがシンボリックリンクになっているもの（あれば1つ）
pub fn tracked_through_symlink(dir: &Path) -> Option<String> {
    let top = git_top(dir)?;
    let files = git_out(&top, &["ls-files", "-z"]).ok()?;
    let mut seen: HashSet<&Path> = HashSet::new();
    for f in files.split('\0') {
        for d in Path::new(f).ancestors().skip(1) {
            // 同じフォルダは1度だけ確かめる
            if !d.as_os_str().is_empty() && seen.insert(d) && is_symlink(&top.join(d)) {
                return Some(f.to_string());
            }
        }
    }
    None
}

/// gone（dir からの相対のフォルダ）を git から外し（ファイルはそのまま）、files を足したコミットを作る。
/// ほかに git add してあるものは巻き込まない（一時の index でコミットを作り、今の index にも同じ変更だけを当てる）。
/// git の管理下でなければ何もしない
pub fn commit_removal(
    dir: &Path,
    gone: &str,
    files: &[&str],
    message: &str,
    author: &str,
    email: &str,
) -> Result<()> {
    if !in_git(dir) {
        return Ok(());
    }
    let identity = needs_identity(dir);
    let _git = git_lock();
    if git_out(dir, &["rev-parse", "--verify", "-q", "HEAD"]).is_err() {
        bail!("まだコミットがありません");
    }
    // git には git が返した形のまま（ふつうは dir からの相対）渡す。Windows の \\?\ で始まる形にすると読めないため
    let tmp_s = git_out(dir, &["rev-parse", "--git-path", "komenagare-index.tmp"])?
        .trim()
        .to_string();
    let tmp = {
        let p = PathBuf::from(&tmp_s);
        if p.is_absolute() {
            p
        } else {
            dir.join(p)
        }
    };
    let env = [("GIT_INDEX_FILE", tmp_s.as_str())];
    let r = (|| -> Result<()> {
        git_with(dir, false, &["read-tree", "HEAD"], &env, None)?;
        git_with(
            dir,
            false,
            &["rm", "-r", "-q", "--cached", "--ignore-unmatch", "--", gone],
            &env,
            None,
        )?;
        let mut add = vec!["add", "-f", "--"];
        add.extend_from_slice(files);
        git_with(dir, false, &add, &env, None)?;
        let tree = git_with(dir, false, &["write-tree"], &env, None)?;
        let a_name = clean(author);
        let a_mail = clean(email);
        let new = git_with(
            dir,
            identity,
            &["commit-tree", tree.trim(), "-p", "HEAD", "-m", message],
            &[
                ("GIT_AUTHOR_NAME", a_name.as_str()),
                ("GIT_AUTHOR_EMAIL", a_mail.as_str()),
            ],
            None,
        )?;
        git_with(
            dir,
            false,
            &["update-ref", "-m", message, "HEAD", new.trim()],
            &[],
            None,
        )?;
        Ok(())
    })();
    let _ = std::fs::remove_file(&tmp);
    r?;
    // 今の index にも同じ変更を当てる（git status をきれいにする）
    run_git(
        dir,
        false,
        &["rm", "-r", "-q", "--cached", "--ignore-unmatch", "--", gone],
    )?;
    let mut add = vec!["add", "-f", "--"];
    add.extend_from_slice(files);
    run_git(dir, false, &add)
}

/// dir にリポジトリを作る（git init）
pub fn git_init(dir: &Path) -> Result<()> {
    run_git(dir, false, &["init", "-q"])
}

/// files（dir からの相対）だけをコミットする（変わっていなければ何もしない）。git の管理下でなければ何もしない
pub fn commit_files(
    dir: &Path,
    files: &[&str],
    message: &str,
    author: &str,
    email: &str,
) -> Result<()> {
    if !in_git(dir) {
        return Ok(());
    }
    let identity = needs_identity(dir);
    let _git = git_lock();
    let mut add = vec!["add", "--"];
    add.extend_from_slice(files);
    run_git(dir, identity, &add)?;
    let mut diff = vec!["diff", "--cached", "--quiet", "--"];
    diff.extend_from_slice(files);
    if git_out(dir, &["rev-parse", "--verify", "-q", "HEAD"]).is_ok() && git_out(dir, &diff).is_ok()
    {
        return Ok(());
    }
    let author = format!("{} <{}>", clean(author), clean(email));
    let mut args = vec![
        "commit",
        "-q",
        "--no-verify",
        "-m",
        message,
        "--author",
        &author,
        "--",
    ];
    args.extend_from_slice(files);
    run_git(dir, identity, &args)
}

/// git を動かしている間持っておく。1つのリポジトリに複数のプロジェクトを入れると、プロジェクトごとの
/// 書き込み担当が同時に git を動かして index.lock を取り合うので、このプロセスの中では1つずつ動かす
fn git_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

// .komenagare は git に入れない（ignore した）ので、git の checkout や reset で、追跡されたファイルや
// シンボリックリンクに置き換えられることがある（--remote git の参加者にもできる）。そのまま書くと
// 作業フォルダの外に書いてしまうので、シンボリックリンクはたどらない

fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

/// 作業フォルダ（開いたときに canonicalize した場所）が、今もその場所そのものか。まとめフォルダやリポジトリの中の
/// 作業フォルダは、git checkout などでフォルダごとほかの場所へのリンクに差し替えられることがあり、そのまま
/// 使うと、その先のフォルダを読み書きしたり、そこでコマンドを動かしたりしてしまう
pub fn check_place(dir: &Path) -> Result<()> {
    if dir.canonicalize().is_ok_and(|d| d == dir) {
        return Ok(());
    }
    bail!(
        "{} が無くなっているか、ほかの場所へのリンクに差し替えられています",
        dir.display()
    )
}

/// .komenagare（作業用の記録の置き場所）。本物のフォルダでなければ断る
pub fn meta_dir(dir: &Path) -> Result<PathBuf> {
    check_place(dir)?;
    let d = dir.join(META_DIR);
    let m =
        std::fs::symlink_metadata(&d).with_context(|| format!("{} がありません", d.display()))?;
    if !m.is_dir() {
        bail!(
            "{} がフォルダではありません（シンボリックリンクなどに置き換えられています）",
            d.display()
        );
    }
    Ok(d)
}

/// .komenagare のファイルを読む（シンボリックリンクなら読まない）
fn read_meta(dir: &Path, file: &str) -> Option<String> {
    let path = meta_dir(dir).ok()?.join(file);
    if is_symlink(&path) {
        eprintln!(
            "警告: {} がシンボリックリンクになっているため読みません",
            path.display()
        );
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// .komenagare/id（プロジェクトの id。参加者に配る）を読む。シンボリックリンクはたどらない
/// （--remote git の checkout などで作業フォルダの外のファイルへのリンクにされても、その中身を配らない）。
/// UUID の形でなければ使わない
fn read_id(dir: &Path) -> Result<String> {
    use std::io::Read;
    let path = meta_dir(dir)?.join("id");
    if is_symlink(&path) {
        bail!(
            "{} がシンボリックリンクになっています（作業フォルダの外のファイルは読みません）",
            path.display()
        );
    }
    let mut o = std::fs::OpenOptions::new();
    o.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.custom_flags(libc::O_NOFOLLOW);
    }
    let mut text = String::new();
    o.open(&path)
        .with_context(|| format!("{} を読めません", path.display()))?
        .take(128)
        .read_to_string(&mut text)
        .with_context(|| format!("{} を読めません", path.display()))?;
    let id = text.trim();
    if !crate::is_uuid(id) {
        bail!(
            "{} の中身が正しくありません（UUID ではありません）",
            path.display()
        );
    }
    Ok(id.to_string())
}

/// 変更の記録（.komenagare/log.jsonl）に1件書き足す
pub fn append_log_in(dir: &Path, e: &LogEntry) -> Result<()> {
    append_meta(dir, LOG_FILE, &format!("{}\n", serde_json::to_string(e)?))
}

/// 書き足していく記録を開いたまま持っておくところ（hold_logs。--remote で最初のコマンドが打たれてから）。
///
/// .komenagare は作業フォルダの中にあるので、git add -f したあとの checkout や、.komenagare の入ったブランチの
/// 取り込みで、git に消されたり古い中身や偽の中身に差し替えられたりする。git は中身を書き換えずに別のファイルに
/// 置き換えるので、開いておいたファイルには本物が残る。違うファイルになっていたら、そこから書き戻す
static KEPT: std::sync::Mutex<std::collections::BTreeMap<PathBuf, std::fs::File>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

fn kept() -> std::sync::MutexGuard<'static, std::collections::BTreeMap<PathBuf, std::fs::File>> {
    KEPT.lock().unwrap_or_else(|e| e.into_inner())
}

/// 参加者のコマンドを動かす前に、書き足していく記録を開いておく（無ければ作る。偽のものを先に置かれないように）
pub fn hold_logs(dir: &Path) -> Result<()> {
    let meta = meta_dir(dir)?;
    let mut kept = kept();
    for file in [LOG_FILE, COMMANDS_FILE] {
        let path = meta.join(file);
        if let std::collections::btree_map::Entry::Vacant(e) = kept.entry(path) {
            let f = open_log(e.key())?;
            e.insert(f);
        }
    }
    Ok(())
}

/// 開いておいた記録を手放す（プロジェクトを開き直すとき。前のフォルダの中身を書き戻さないように）
pub fn release_logs(dir: &Path) {
    let meta = dir.join(META_DIR);
    kept().retain(|p, _| !p.starts_with(&meta));
}

/// 参加者のコマンドのあと、.komenagare を元に戻す（記録・id・git の index）。直したものがあれば true。
/// 保留中の衝突と、どこまで書いたかは、それぞれの持ち主（Hub・書き込み担当）が直す
pub fn repair_meta(dir: &Path, id: &str) -> Result<bool> {
    check_place(dir)?;
    let mut fixed = ensure_meta_dir(dir)?;
    let meta = dir.join(META_DIR);
    for (path, f) in kept().iter_mut().filter(|(p, _)| p.starts_with(&meta)) {
        if !same_file(f, path) {
            *f = restore_log(path, f)?;
            fixed = true;
        }
    }
    if read_id(dir).ok().as_deref() != Some(id) {
        let path = meta.join("id");
        clear_dir(&path)?;
        write_new(&path, id.as_bytes())?;
        fixed = true;
    }
    // git に入れられていたら外す（入ったままだと、次の checkout でまた差し替わる。ファイルは残す）
    if in_git(dir) {
        let _git = git_lock();
        if git_out(dir, &["ls-files", "--", META_DIR]).is_ok_and(|l| !l.trim().is_empty()) {
            let args = ["rm", "-r", "-f", "-q", "--cached", "--", META_DIR];
            retry_locked(|| run_git(dir, false, &args))?;
            fixed = true;
        }
    }
    Ok(fixed)
}

/// .komenagare が無くなっていたり、フォルダでないものに差し替えられていたりしたら、作り直す
fn ensure_meta_dir(dir: &Path) -> Result<bool> {
    let d = dir.join(META_DIR);
    match std::fs::symlink_metadata(&d) {
        Ok(m) if m.is_dir() => return Ok(false),
        // シンボリックリンクは、リンクだけが消える
        Ok(_) => std::fs::remove_file(&d)?,
        Err(_) => {}
    }
    std::fs::create_dir(&d).with_context(|| format!("{} を作れません", d.display()))?;
    Ok(true)
}

/// ファイルを置くところにフォルダを作られていたら消す
fn clear_dir(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(path),
        _ => Ok(()),
    }
}

/// 開いておいたファイルが、今もそこにあるファイルか
fn same_file(f: &std::fs::File, path: &Path) -> bool {
    let (Ok(a), Ok(b)) = (f.metadata(), std::fs::symlink_metadata(path)) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (a.dev(), a.ino()) == (b.dev(), b.ino())
    }
    #[cfg(not(unix))]
    {
        b.is_file()
            && a.len() == b.len()
            && a.modified().ok() == b.modified().ok()
            && a.created().ok() == b.created().ok()
    }
}

/// 開いておいたファイルの中身を path に書き戻して、開き直す
fn restore_log(path: &Path, f: &mut std::fs::File) -> Result<std::fs::File> {
    use std::io::{Read, Seek};
    let mut body = vec![];
    f.seek(std::io::SeekFrom::Start(0))?;
    f.read_to_end(&mut body)?;
    let tmp = path.with_extension("restore");
    clear_dir(path)?;
    clear_dir(&tmp)?;
    write_new(&tmp, &body)?;
    std::fs::rename(&tmp, path)?;
    open_log(path)
}

/// .komenagare のファイルに書き足す（シンボリックリンクならたどらずに断る）
pub fn append_meta(dir: &Path, file: &str, text: &str) -> Result<()> {
    use std::io::Write;
    let path = dir.join(META_DIR).join(file);
    let mut kept = kept();
    if let Some(f) = kept.get_mut(&path) {
        check_place(dir)?;
        if !same_file(f, &path) {
            ensure_meta_dir(dir)?;
            *f = restore_log(&path, f)?;
        }
        f.write_all(text.as_bytes())?;
        return Ok(());
    }
    drop(kept);
    open_log(&meta_dir(dir)?.join(file))?.write_all(text.as_bytes())?;
    Ok(())
}

/// 書き足していく記録を開く（無ければ作る。シンボリックリンクならたどらずに断る）
fn open_log(path: &Path) -> Result<std::fs::File> {
    if is_symlink(path) {
        bail!("{} がシンボリックリンクになっています", path.display());
    }
    let mut o = std::fs::OpenOptions::new();
    o.create(true).read(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.custom_flags(libc::O_NOFOLLOW);
    }
    o.open(path)
        .with_context(|| format!("{} に書けません", path.display()))
}

/// 無ければ空のファイルを作る。何か（行き先の無いシンボリックリンクも）あれば何もしない
/// （exists() はリンクをたどるので、行き先の無いリンクを「無い」とみなして、その先に作ってしまう）
fn create_if_missing(path: &Path) -> std::io::Result<()> {
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

/// 新しく作って書く（同じ名前のものがあれば先に消す。シンボリックリンクの先には書かない）
pub fn write_new(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let _ = std::fs::remove_file(path);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    f.write_all(data)
}

fn clean(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, '<' | '>' | '\n' | '\r'))
        .collect::<String>()
        .trim()
        .to_string()
}

/// git の user.email が未設定か（未設定ならコミットのときに補う）
/// git のフックを動かさないための core.hooksPath（フックが1つも無い場所）。
/// Unix は /dev/null（下にファイルを作れないので、ほかのユーザーが先回りしてフックを置くこともできない）。
/// Windows はユーザーごとの一時フォルダの中の、作らない名前（作業ツリーの外なので、git からは書けない）
pub fn no_hooks_path() -> PathBuf {
    if cfg!(unix) {
        PathBuf::from("/dev/null")
    } else {
        std::env::temp_dir().join("komenagare-no-hooks")
    }
}

fn needs_identity(dir: &Path) -> bool {
    git_out(dir, &["config", "user.email"])
        .map(|s| s.trim().is_empty())
        .unwrap_or(true)
}

pub fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn git_out(dir: &Path, args: &[&str]) -> Result<String> {
    let out = git_cmd(dir)?.args(args).output()?;
    if !out.status.success() {
        bail!("git {} failed", args.join(" "));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::store::{Fields, Op};

    #[test]
    fn open_needs_init() {
        let tmp = tempfile::tempdir().unwrap();
        // 作業フォルダでなければ何も作らない
        let err = Workspace::open(tmp.path(), GitMode::Off).err().unwrap();
        assert!(err.to_string().contains("komenagare init"), "{err}");
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
        // git なしで作ると、開いても git は使わない
        Workspace::init(tmp.path(), GitMode::Off).unwrap();
        assert!(!tmp.path().join(".git").exists());
        let ws = Workspace::open(tmp.path(), GitMode::Auto).unwrap();
        assert!(!ws.git);
        if git_available() {
            assert!(Workspace::open(tmp.path(), GitMode::Require).is_err());
        }
    }

    /// 作業フォルダごとほかの場所へのリンクに差し替えられたら（リポジトリの中の作業フォルダは git checkout で
    /// そうなることがある）、その先は読み書きしない
    #[cfg(unix)]
    #[test]
    fn refuses_a_replaced_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = Workspace::init(&tmp.path().join("w"), GitMode::Off).unwrap();
        let other = Workspace::init(&tmp.path().join("other"), GitMode::Off).unwrap();
        assert!(check_place(&ws.dir).is_ok() && ws.load_comments().is_ok());
        std::fs::rename(&ws.dir, tmp.path().join("moved")).unwrap();
        assert!(check_place(&ws.dir).is_err());
        std::os::unix::fs::symlink(&other.dir, &ws.dir).unwrap();
        assert!(check_place(&ws.dir).is_err());
        assert!(ws.load_comments().is_err());
        assert!(append_meta(&ws.dir, LOG_FILE, "x\n").is_err());
        assert!(ws.save(&Store::default(), "x", "x", "x@x", &[]).is_err());
        assert!(!other.dir.join(META_DIR).join(LOG_FILE).exists());
    }

    /// ほかの git が index.lock を持っている間は待って、空いたらコミットする
    #[test]
    fn waits_for_a_locked_index() {
        if !git_available() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let ws = Workspace::init(&tmp.path().join("w"), GitMode::Require).unwrap();
        let lock = ws.dir.join(".git").join("index.lock");
        std::fs::write(&lock, "").unwrap();
        let l = lock.clone();
        let h = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            std::fs::remove_file(l).unwrap();
        });
        let store = Store::new(vec![Comment {
            id: "c1".into(),
            t: 1.0,
            cmd: String::new(),
            text: "あ".into(),
        }]);
        ws.save(&store, "たろう: 追加 1", "たろう", "t@k", &[])
            .unwrap();
        h.join().unwrap();
        assert_eq!(snapshots(&ws.dir, 10).unwrap()[0].subject, "たろう: 追加 1");
    }

    /// けた外れの通し番号の記録（.komenagare を書き換えられたとき）は使わない
    #[test]
    fn ignores_huge_revisions_in_the_log() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = Workspace::init(&tmp.path().join("w"), GitMode::Off).unwrap();
        let line = |rev: u64| {
            format!("{{\"rev\":{rev},\"time\":0,\"author\":\"x\",\"change\":{{\"id\":\"c{rev}\",\"ops\":[]}}}}\n")
        };
        append_meta(&ws.dir, LOG_FILE, &(line(3) + &line(u64::MAX))).unwrap();
        let (_, rev, recent) = ws.load_log(10).unwrap();
        assert_eq!((rev, recent.len()), (3, 1));
        assert_eq!(ws.unsaved_log(3).len(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn does_not_follow_symlinks_in_meta_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = Workspace::init(&tmp.path().join("w"), GitMode::Off).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        // .komenagare の中のファイルがシンボリックリンク
        let target = outside.join("target.txt");
        std::fs::write(&target, "").unwrap();
        let meta = ws.dir.join(META_DIR);
        std::os::unix::fs::symlink(&target, meta.join(LOG_FILE)).unwrap();
        assert!(append_meta(&ws.dir, LOG_FILE, "x\n").is_err());
        std::os::unix::fs::symlink(&target, meta.join("comments.jsonl.tmp")).unwrap();
        ws.save(&Store::new(vec![]), "m", "a", "b", &[]).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "");
        assert!(!is_symlink(&ws.dir.join(COMMENTS_FILE)));
        // .komenagare そのものがシンボリックリンク
        std::fs::rename(&meta, tmp.path().join("old")).unwrap();
        std::os::unix::fs::symlink(&outside, &meta).unwrap();
        assert!(append_meta(&ws.dir, "commands.log", "x\n").is_err());
        assert!(!outside.join("commands.log").exists());
        assert!(ws.save(&Store::new(vec![]), "m", "a", "b", &[]).is_err());
    }

    /// --remote git の参加者が、.komenagare の中（操作の記録・変更の記録・id）を git で消したり差し替えたりしても元に戻る
    #[test]
    fn git_cannot_rewrite_the_meta_dir() {
        if !git_available() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let ws = Workspace::init(&tmp.path().join("w"), GitMode::Require).unwrap();
        let git = |args: &[&str]| {
            let mut c = Command::new("git");
            c.arg("-C").arg(&ws.dir).args(["-c", "user.name=t"]);
            c.args(["-c", "user.email=t@t", "-c", "core.hooksPath=/dev/null"]);
            let out = c.args(args).output().unwrap();
            assert!(out.status.success(), "{args:?} {out:?}");
        };
        let read = |f: &str| std::fs::read_to_string(ws.dir.join(META_DIR).join(f)).unwrap();
        let add = |n: u32| {
            append_meta(&ws.dir, COMMANDS_FILE, &format!("{n}\n")).unwrap();
            append_meta(&ws.dir, LOG_FILE, &format!("L{n}\n")).unwrap();
        };
        let check = |commands: &str, log: &str| {
            assert_eq!(
                (read(COMMANDS_FILE), read(LOG_FILE)),
                (commands.into(), log.into())
            );
            assert_eq!(read("id").trim(), ws.id);
            let tracked = git_out(&ws.dir, &["ls-files", "--", META_DIR]).unwrap();
            assert_eq!(tracked.trim(), "");
        };
        // 守らなければ本当に変わることも確かめる。Windows では、開いたままのファイルに書き足してもフォルダに載っている
        // 大きさがすぐには変わらず、git が「変わっていない」とみなして手を出さないことがあるので、見ない
        let changed = |f: &str, want: &str| {
            if cfg!(unix) {
                assert_eq!(read(f), want, "git で変えられる（守らないと変わる）");
            }
        };
        add(1);
        hold_logs(&ws.dir).unwrap();
        // 何もしていなければ、何も直さない
        assert!(!repair_meta(&ws.dir, &ws.id).unwrap());
        // git に入れて、そのあとの記録を消す
        git(&["add", "-f", ".komenagare"]);
        add(2);
        git(&["checkout", "--", ".komenagare"]);
        changed(COMMANDS_FILE, "1\n");
        assert!(repair_meta(&ws.dir, &ws.id).unwrap());
        check("1\n2\n", "L1\nL2\n");
        // 直す前に書き足しても失わない
        git(&["add", "-f", ".komenagare"]);
        add(3);
        git(&["checkout", "--", ".komenagare"]);
        add(4);
        assert!(repair_meta(&ws.dir, &ws.id).unwrap());
        check("1\n2\n3\n4\n", "L1\nL2\nL3\nL4\n");
        // 丸ごと片付ける
        git(&["stash", "push", "-a", "-q"]);
        assert!(cfg!(windows) || !ws.dir.join(META_DIR).exists());
        add(5);
        assert!(repair_meta(&ws.dir, &ws.id).unwrap());
        check("1\n2\n3\n4\n5\n", "L1\nL2\nL3\nL4\nL5\n");
        // 偽の記録と id の入ったブランチに切り替える
        git(&["switch", "-q", "-c", "evil"]);
        for f in [COMMANDS_FILE, "id"] {
            let blob = ws.dir.join("fake");
            std::fs::write(&blob, "fake").unwrap();
            let h = git_out(&ws.dir, &["hash-object", "-w", "fake"]).unwrap();
            let entry = format!("100644,{},{META_DIR}/{f}", h.trim());
            git(&["update-index", "--add", "--cacheinfo", &entry]);
            std::fs::remove_file(blob).unwrap();
        }
        git(&["commit", "-q", "-m", "x"]);
        git(&["switch", "-q", "-f", "-"]);
        assert!(repair_meta(&ws.dir, &ws.id).unwrap());
        git(&["switch", "-q", "evil"]);
        changed(COMMANDS_FILE, "fake");
        assert!(repair_meta(&ws.dir, &ws.id).unwrap());
        add(6);
        check("1\n2\n3\n4\n5\n6\n", "L1\nL2\nL3\nL4\nL5\nL6\n");
        // フォルダに置き換えられていても戻す
        for f in [COMMANDS_FILE, "id"] {
            let p = ws.dir.join(META_DIR).join(f);
            std::fs::remove_file(&p).unwrap();
            std::fs::create_dir_all(p.join("x")).unwrap();
        }
        assert!(repair_meta(&ws.dir, &ws.id).unwrap());
        check("1\n2\n3\n4\n5\n6\n", "L1\nL2\nL3\nL4\nL5\nL6\n");
        // 手放したあとは、今あるファイルをそのまま使う
        release_logs(&ws.dir);
        std::fs::remove_file(ws.dir.join(META_DIR).join(COMMANDS_FILE)).unwrap();
        append_meta(&ws.dir, COMMANDS_FILE, "new\n").unwrap();
        assert_eq!(read(COMMANDS_FILE), "new\n");
    }

    #[cfg(unix)]
    #[test]
    fn does_not_read_id_through_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = Workspace::init(&tmp.path().join("w"), GitMode::Off).unwrap();
        assert!(crate::is_uuid(&ws.id));
        // id が作業フォルダの外のファイルへのリンクにされた
        let secret = tmp.path().join("secret");
        std::fs::write(&secret, "ひみつ").unwrap();
        let id = ws.dir.join(META_DIR).join("id");
        std::fs::remove_file(&id).unwrap();
        std::os::unix::fs::symlink(&secret, &id).unwrap();
        let e = Workspace::open(&ws.dir, GitMode::Off).err().unwrap();
        assert!(e.to_string().contains("シンボリックリンク"), "{e}");
        // UUID でない中身も使わない
        std::fs::remove_file(&id).unwrap();
        std::fs::write(&id, "ひみつ\n").unwrap();
        assert!(Workspace::open(&ws.dir, GitMode::Off).is_err());
        std::fs::write(&id, format!("{}\n", ws.id)).unwrap();
        assert_eq!(Workspace::open(&ws.dir, GitMode::Off).unwrap().id, ws.id);
    }

    #[test]
    fn writes_jsonl_and_commits() {
        if !git_available() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        assert!(Workspace::open(tmp.path(), GitMode::Require).is_err());
        let ws = Workspace::init(tmp.path(), GitMode::Require).unwrap();
        assert!(Workspace::init(tmp.path(), GitMode::Require).is_err());
        let mut store = Store::new(ws.load_comments().unwrap());
        let change = Change {
            id: "ch1".into(),
            ops: vec![
                Op::Add {
                    id: "b".into(),
                    after: Fields {
                        t: Some(2.0),
                        cmd: Some("".into()),
                        text: Some("後".into()),
                    },
                },
                Op::Add {
                    id: "a".into(),
                    after: Fields {
                        t: Some(1.0),
                        cmd: Some("ue".into()),
                        text: Some("先".into()),
                    },
                },
            ],
        };
        store.apply(&change, false);
        ws.save(
            &store,
            "たろう: 追加 2",
            "たろう",
            "c1@komenagare",
            &[("Change-Id", "ch1")],
        )
        .unwrap();
        let text = std::fs::read_to_string(tmp.path().join(COMMENTS_FILE)).unwrap();
        assert_eq!(text, "{\"id\":\"a\",\"t\":1.0,\"cmd\":\"ue\",\"text\":\"先\"}\n{\"id\":\"b\",\"t\":2.0,\"cmd\":\"\",\"text\":\"後\"}\n");
        let log = git_out(
            tmp.path(),
            &["log", "--format=%an|%s|%(trailers:key=Change-Id,valueonly)"],
        )
        .unwrap();
        assert!(log.starts_with("たろう|たろう: 追加 2|ch1"), "{log}");
        assert_eq!(
            Workspace::open(tmp.path(), GitMode::Require)
                .unwrap()
                .load_comments()
                .unwrap()
                .len(),
            2
        );
    }

    /// 1つのリポジトリに複数のプロジェクトを入れても、それぞれ自分のファイルだけをコミットし、
    /// 同時に書き込んでも index.lock を取り合わない。複製したリポジトリでは init し直せば開ける
    #[test]
    fn several_projects_in_one_repo() {
        if !git_available() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_out(&repo, &["init", "-q"]).unwrap();
        // 人が git add しておいたファイルは、自動のコミットに入れない
        std::fs::write(repo.join("memo.txt"), "メモ").unwrap();
        git_out(&repo, &["add", "memo.txt"]).unwrap();
        let a = Workspace::init(&repo.join("a"), GitMode::Require).unwrap();
        let b = Workspace::init(&repo.join("b"), GitMode::Require).unwrap();
        assert!(!repo.join("a/.git").exists() && !repo.join("b/.git").exists());
        std::thread::scope(|sc| {
            for (ws, name) in [(&a, "a"), (&b, "b")] {
                sc.spawn(move || {
                    for i in 0..10 {
                        let mut store = Store::new(ws.load_comments().unwrap());
                        store.apply(
                            &add(&format!("{name}{i}"), &format!("{name}{i}"), i as f64, name),
                            false,
                        );
                        ws.save(
                            &store,
                            &format!("{name}: 追加 {i}"),
                            name,
                            "x@komenagare",
                            &[],
                        )
                        .unwrap();
                    }
                });
            }
        });
        let files = |rev: &str| git_out(&repo, &["show", "--format=", "--name-only", rev]).unwrap();
        let log = git_out(&repo, &["log", "--format=%H|%s"]).unwrap();
        assert_eq!(log.lines().count(), 2 + 20, "{log}");
        for line in log.lines() {
            let (h, subject) = line.split_once('|').unwrap();
            let changed = files(h);
            assert!(!changed.contains("memo.txt"), "{subject}: {changed}");
            if let Some(name) = subject
                .strip_suffix(|c: char| c.is_ascii_digit())
                .and_then(|s| s.strip_suffix(": 追加 "))
            {
                assert_eq!(
                    changed.trim(),
                    format!("{name}/comments.jsonl"),
                    "{subject}"
                );
            }
        }
        assert!(git_out(&repo, &["diff", "--cached", "--name-only"])
            .unwrap()
            .contains("memo.txt"));
        assert_eq!(a.load_comments().unwrap().len(), 10);

        // 複製したリポジトリには .komenagare（git に入れない）が無いので、init し直してから開く
        let clone = tmp.path().join("clone");
        let out = Command::new("git")
            .args(["clone", "-q"])
            .arg(&repo)
            .arg(&clone)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(Workspace::open(&clone.join("a"), GitMode::Require).is_err());
        let commits = || git_out(&clone, &["rev-list", "--count", "HEAD"]).unwrap();
        let before = commits();
        let a2 = Workspace::init(&clone.join("a"), GitMode::Require).unwrap();
        assert_eq!(commits(), before, "init し直しても空のコミットは作らない");
        assert_eq!(a2.load_comments().unwrap().len(), 10);
        assert_ne!(a2.id, a.id);
        let ignore = std::fs::read_to_string(clone.join("a/.gitignore")).unwrap();
        assert_eq!(ignore.matches(".komenagare/").count(), 1, "{ignore}");
    }

    /// フックの置き場所を作業ツリーの中にし（husky など）、動いたら印のファイルを作るフックを置く
    #[cfg(unix)]
    pub(crate) fn plant_marker_hooks(repo: &Path, marker_dir: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let hooks = repo.join(".hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        for h in [
            "pre-commit",
            "prepare-commit-msg",
            "commit-msg",
            "post-commit",
        ] {
            let p = hooks.join(h);
            let mark = marker_dir.join(format!("MARK-{h}"));
            std::fs::write(&p, format!("#!/bin/sh\ntouch '{}'\n", mark.display())).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let ok = Command::new("git")
            .args(["config", "core.hooksPath", ".hooks"])
            .current_dir(repo)
            .status()
            .unwrap()
            .success();
        assert!(ok);
    }

    #[cfg(unix)]
    #[test]
    fn auto_commit_does_not_run_hooks() {
        if !git_available() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let ws = Workspace::init(&tmp.path().join("w"), GitMode::Require).unwrap();
        plant_marker_hooks(&ws.dir, tmp.path());
        ws.save(&Store::new(vec![]), "m", "a", "b@komenagare", &[])
            .unwrap();
        let marks: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("MARK-"))
            .map(|e| e.file_name())
            .collect();
        assert!(marks.is_empty(), "フックが動きました: {marks:?}");
    }

    #[test]
    fn trailer_value_cannot_inject_extra_lines() {
        if !git_available() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let ws = Workspace::init(tmp.path(), GitMode::Require).unwrap();
        // 変更セットの id に改行と偽のトレーラーを仕込んでも、別の行にはならない
        ws.save(
            &Store::new(vec![]),
            "だれか: 追加 1",
            "だれか",
            "c1@komenagare",
            &[("Change-Id", "ch1\nCo-authored-by: 偽物 <evil@example.com>")],
        )
        .unwrap();
        // 改行が落ちるので、偽の行が独立した行にならない（Change-Id の値の一部になるだけ）
        let body = git_out(tmp.path(), &["log", "-1", "--format=%B"]).unwrap();
        assert!(
            !body.lines().any(|l| l.starts_with("Co-authored-by")),
            "{body}"
        );
        let co = git_out(
            tmp.path(),
            &[
                "log",
                "-1",
                "--format=%(trailers:key=Co-authored-by,valueonly)",
            ],
        )
        .unwrap();
        assert!(co.trim().is_empty(), "{co}");
    }

    #[test]
    fn time_machine_reads_past_comments() {
        if !git_available() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_out(&repo, &["init", "-q"]).unwrap();
        // 同じリポジトリのほかのプロジェクトのコミットは出さない
        let a = Workspace::init(&repo.join("a"), GitMode::Require).unwrap();
        let b = Workspace::init(&repo.join("b"), GitMode::Require).unwrap();
        let first = snapshots(&a.dir, 100).unwrap();
        let mut store = Store::new(vec![]);
        for i in 0..3 {
            store.apply(
                &add(&format!("c{i}"), &format!("a{i}"), i as f64, "あ"),
                false,
            );
            let cid = format!("c{i}");
            a.save(
                &store,
                &format!("たろう: 追加 {i}"),
                "たろう",
                "x@komenagare",
                &[("Change-Id", &cid), ("Change-Id", "z")],
            )
            .unwrap();
            let other = Store::new(vec![]);
            b.save(&other, "はなこ: なし", "はなこ", "y@komenagare", &[])
                .unwrap();
        }
        let list = snapshots(&a.dir, 100).unwrap();
        assert_eq!(list.len(), first.len() + 3, "{list:?}");
        assert_eq!(list[0].subject, "たろう: 追加 2");
        assert_eq!(list[0].author, "たろう");
        assert_eq!(list[0].changes, ["c2", "z"]);
        assert!(list.last().unwrap().changes.is_empty());
        assert!(list[0].time > 0 && commit_id_ok(&list[0].id));
        assert_eq!(snapshots(&a.dir, 2).unwrap().len(), 2);
        let (info, cs) = comments_at(&a.dir, &list[1].id).unwrap();
        assert_eq!(info, list[1]);
        let ids: Vec<&str> = cs.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["a0", "a1"]);
        // それぞれのコメントを最後に変えたコミット（新しい順）
        let edits = edits_at(&a.dir, &list[0].id).unwrap();
        // 同じ秒のコミットは順が決まらないので、一覧の順に並べて比べる
        let pos = |id: &str| list.iter().position(|c| c.id == id).unwrap();
        let mut got: Vec<(&str, Vec<&str>)> = edits
            .iter()
            .map(|e| {
                (
                    e.commit.as_str(),
                    e.ids.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        got.sort_by_key(|(c, _)| pos(c));
        assert_eq!(
            got,
            [
                (list[0].id.as_str(), vec!["a2"]),
                (list[1].id.as_str(), vec!["a1"]),
                (list[2].id.as_str(), vec!["a0"])
            ]
        );
        assert!(edits.iter().all(|e| e.author == "たろう"));
        assert_eq!(
            edits.iter().find(|e| e.commit == list[0].id).unwrap().time,
            list[0].time
        );
        assert!(edits_at(&a.dir, "HEAD").is_err());
        // 最初（コメントの無いとき）
        let (_, cs) = comments_at(&a.dir, &list.last().unwrap().id).unwrap();
        assert!(cs.is_empty());
        // 形の違う指定は git に渡さない
        for bad in [
            "HEAD",
            "--output=x",
            &list[0].id[..7],
            &list[0].id.to_uppercase(),
        ] {
            assert!(comments_at(&a.dir, bad).is_err(), "{bad}");
        }
        assert!(comments_at(&a.dir, &"0".repeat(40)).is_err());
        // git でなければ使えない
        let plain = tmp.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert!(snapshots(&plain, 10).is_err());
    }

    fn add(change: &str, id: &str, t: f64, text: &str) -> Change {
        Change {
            id: change.into(),
            ops: vec![Op::Add {
                id: id.into(),
                after: Fields {
                    t: Some(t),
                    cmd: Some("".into()),
                    text: Some(text.into()),
                },
            }],
        }
    }

    fn entry(rev: u64, change: Change) -> LogEntry {
        LogEntry {
            rev,
            time: 0,
            author: "たろう".into(),
            change,
        }
    }

    #[test]
    fn recovers_changes_not_yet_written() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = Workspace::init(tmp.path(), GitMode::Off).unwrap();
        // 古い版の作業フォルダ（saved が無い）は、記録を全部書き込み済みとみなす
        let mut store = Store::new(ws.load_comments().unwrap());
        let c1 = add("ch1", "a", 1.0, "書き込み済み");
        store.apply(&c1, false);
        ws.save(&store, "m", "たろう", "e", &[]).unwrap();
        ws.append_log(&entry(1, c1)).unwrap();
        assert_eq!(ws.saved_rev(), None);
        assert_eq!(ws.recover(&mut store, 1).unwrap(), 0);
        assert_eq!(ws.saved_rev(), Some(1));
        // 記録には足したが comments.jsonl に書き込む前に止まった（rev 2・3）
        ws.append_log(&entry(2, add("ch2", "b", 2.0, "未保存1")))
            .unwrap();
        ws.append_log(&entry(3, add("ch3", "c", 3.0, "未保存2")))
            .unwrap();
        let mut store = Store::new(ws.load_comments().unwrap());
        assert_eq!(store.len(), 1);
        let (_, rev, _) = ws.load_log(10).unwrap();
        assert_eq!(rev, 3);
        assert_eq!(ws.recover(&mut store, rev).unwrap(), 2);
        assert_eq!(store.len(), 3);
        assert_eq!(ws.saved_rev(), Some(3));
        assert_eq!(Store::new(ws.load_comments().unwrap()).len(), 3);
        // もう一度起動しても何もしない
        assert_eq!(ws.recover(&mut store, rev).unwrap(), 0);
        // 書き込んだ後に止まって saved を更新できなかったときは、当て直しても何も変わらない
        ws.set_saved_rev(1).unwrap();
        let mut store = Store::new(ws.load_comments().unwrap());
        assert_eq!(ws.recover(&mut store, 3).unwrap(), 0);
        assert_eq!(store.len(), 3);
        assert_eq!(ws.saved_rev(), Some(3));
    }

    /// まとめフォルダの中のプロジェクト（自分の .git が無い）に、git のリポジトリの中身のようなファイルを
    /// 置かれても、そこの設定（プログラムを動かせる）で git を動かさない
    #[cfg(unix)]
    #[test]
    fn does_not_use_a_planted_repository() {
        if !git_available() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let col = tmp.path().join("col");
        std::fs::create_dir_all(&col).unwrap();
        git_init(&col).unwrap();
        let ws = Workspace::init(&col.join("p"), GitMode::Require).unwrap();
        assert!(ws.git && !ws.dir.join(".git").exists());
        assert!(check_git_dir(&ws.dir).is_ok());
        // --remote git の参加者が checkout で置ける形（HEAD・objects・refs と config）
        let mark = tmp.path().join("MARK");
        std::fs::write(ws.dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(ws.dir.join("objects")).unwrap();
        std::fs::create_dir_all(ws.dir.join("refs")).unwrap();
        std::fs::write(
            ws.dir.join("config"),
            format!(
                "[core]\n\tbare = false\n\tworktree = .\n\tfsmonitor = \"touch '{0}'; false\"\n\tsshCommand = \"touch '{0}'; false\"\n",
                mark.display()
            ),
        )
        .unwrap();
        assert!(check_git_dir(&ws.dir).is_err());
        assert!(!in_git(&ws.dir));
        assert!(run_git(&ws.dir, false, &["status"]).is_err());
        assert!(git_with(
            &ws.dir,
            false,
            &["fetch", "ssh://example.invalid/x"],
            &[],
            None
        )
        .is_err());
        // コメントは書き込む（git のコミットだけ失敗する）
        assert!(ws
            .save(&Store::new(vec![]), "m", "a", "b@komenagare", &[])
            .is_err());
        // 確かめをすり抜けても（古い版との違いを見るため、git を直接動かす）、設定で渡したものが止める
        let out = Command::new("git")
            .arg("-C")
            .arg(&ws.dir)
            .arg("-c")
            .arg(format!("{}={}", GIT_SAFE_CONFIG[0].0, GIT_SAFE_CONFIG[0].1))
            .args(["fetch", "ssh://example.invalid/x"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(!mark.exists(), "置かれた設定のプログラムが動きました");
        // .komenagare だけのフォルダ（git の外）や、ふつうの作業フォルダは通す
        let plain = Workspace::init(&tmp.path().join("plain"), GitMode::Require).unwrap();
        assert!(check_git_dir(&plain.dir).is_ok());
        std::fs::write(plain.dir.join("HEAD"), "x").unwrap();
        assert!(
            check_git_dir(&plain.dir).is_ok(),
            ".git があればそちらが使われる"
        );
    }

    #[cfg(unix)]
    #[test]
    fn does_not_create_files_through_links() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = Workspace::init(&tmp.path().join("w"), GitMode::Off).unwrap();
        let outside = tmp.path().join("outside.txt");
        std::fs::remove_file(ws.dir.join(COMMENTS_FILE)).unwrap();
        std::os::unix::fs::symlink(&outside, ws.dir.join(COMMENTS_FILE)).unwrap();
        // 行き先の無いリンクになっていても、その先にファイルを作らない
        let _ = Workspace::open(&ws.dir, GitMode::Off);
        assert!(!outside.exists());
    }
}
