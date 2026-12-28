// SPDX-FileCopyrightText: 2026 Igarin
// SPDX-License-Identifier: Apache-2.0
//! リモートのコマンド（--remote）。許された参加者が、画面の「ターミナル」からホストの作業フォルダで
//! コマンドを打てるようにする（SSH のように。ただし端末ではないので、入力を求めるコマンドは使えない）。
//!
//! 種類
//!   git:   git の決まったサブコマンドだけ。シェルは通さない。ほかのプログラムを動かせたり、
//!          設定を変えたり、作業フォルダの外のファイルを読み書きできたりするオプションは断る
//!   shell: 何でも（sh -c / cmd /C）。ホストのパソコンを預けるのと同じなので、信頼できる人だけに
//!
//! 使える人（--remote-users）: admin（管理者）・all（全員）・参加者の名前（個別）を「,」で区切って並べる。
//! 誰が打ったかを確かめるため、--otp のときだけ使える。打ったコマンドはホストの画面と
//! .komenagare/commands.log に残す。

use serde_json::json;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;

#[derive(Clone, Copy, Debug, PartialEq, clap::ValueEnum)]
pub enum Mode {
    /// git の決まったサブコマンドだけ
    Git,
    /// 何でも（シェルを通す）
    Shell,
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Mode::Git => "git",
            Mode::Shell => "shell",
        }
    }
}

pub struct Remote {
    pub mode: Mode,
    /// admin / all / 名前
    pub users: Vec<String>,
}

/// --remote-users で決まった意味を持つ言葉（参加者の名前には使わせない。大文字・小文字は区別しない）
pub const RESERVED_USERS: [&str; 2] = ["admin", "all"];

pub fn is_reserved_user(name: &str) -> bool {
    RESERVED_USERS
        .iter()
        .any(|r| name.trim().eq_ignore_ascii_case(r))
}

impl Remote {
    pub fn new(mode: Mode, users: &str) -> Remote {
        let users = users
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        Remote { mode, users }
    }

    /// この人が使えるか（admin・all は決まった意味なので、その名前の参加者がいても名前としては扱わない）
    pub fn allows(&self, name: &str, admin: bool) -> bool {
        self.users.iter().any(|u| match u.as_str() {
            "all" => true,
            "admin" => admin,
            n => n == name,
        })
    }

    /// 名前で（admin・all ではなく）使える人に挙げられているか
    pub fn lists_name(&self, name: &str) -> bool {
        self.users
            .iter()
            .any(|u| !matches!(u.as_str(), "all" | "admin") && u == name)
    }

    /// 起動時に出す説明
    pub fn describe(&self) -> String {
        let who: Vec<String> = self
            .users
            .iter()
            .map(|u| match u.as_str() {
                "admin" => "管理者".to_string(),
                "all" => "全員".to_string(),
                n => n.to_string(),
            })
            .collect();
        let what = match self.mode {
            Mode::Git => "git の決まったサブコマンドだけ",
            Mode::Shell => "何でも（シェル）",
        };
        format!("{what}、使える人: {}", who.join("・"))
    }
}

/// 1回に返す出力の上限（バイト）。超えたら止める
const OUTPUT_MAX: usize = 4 << 20;
/// 1つのコマンドを動かしておける時間
const TIME_LIMIT: Duration = Duration::from_secs(15 * 60);
/// 1行の長さの上限
const LINE_MAX: usize = 8 * 1024;

/// git で使えるサブコマンド。mv は入れない: git mv は、断る前に実際のファイルを動かしてしまうので
/// （移動先が .git の中でも、リンクの先（作業フォルダの外）でも）、.git/config を差し替えてプログラムを動かせる
const GIT_COMMANDS: &[&str] = &[
    "status",
    "log",
    "diff",
    "show",
    "blame",
    "shortlog",
    "describe",
    "reflog",
    "branch",
    "tag",
    "switch",
    "checkout",
    "restore",
    "reset",
    "add",
    "rm",
    "commit",
    "stash",
    "merge",
    "revert",
    "cherry-pick",
    "fetch",
    "pull",
    "push",
    "remote",
];

/// git でつないでよい先の種類（GIT_ALLOW_PROTOCOL）
const GIT_PROTOCOLS: &str = "https:http:ssh:git";

/// 断るオプション（長い名前。git は曖昧でなければ途中までの名前も受け付けるので、これの先頭部分も断る）
const GIT_DENY_LONG: &[&str] = &[
    // ほかのプログラムを動かす
    "--upload-pack",
    "--receive-pack",
    "--exec",
    "--ext-diff",
    "--open-files-in-pager",
    // 作業フォルダの外のファイルを読み書きする
    "--output",
    "--no-index",
    "--file",
    "--template",
    "--pathspec-from-file",
    "--contents",
    "--ignore-revs-file",
    "--git-dir",
    "--work-tree",
    // ホストの画面でマニュアル（Windows ではブラウザ）を開く
    "--help",
];

/// マージのやり方（--strategy・-s）として渡してよい名前。git は知らない名前を「git-merge-<名前>」という
/// プログラムとして動かし、名前に / があると作業ツリーの中のファイルを動かせてしまうので、git に入っているものだけにする
const GIT_STRATEGIES: &[&str] = &["ort", "recursive", "resolve", "octopus", "ours", "subtree"];

/// 断る短いオプション（サブコマンドごと）
fn git_deny_short(sub: &str) -> &'static [char] {
    match sub {
        // -O <ファイル>（差分の並び順をファイルから読む）
        "diff" | "log" | "show" => &['O'],
        // -F <ファイル>（メッセージをファイルから読む）、-t <ファイル>（テンプレート）
        "commit" => &['F', 't'],
        "tag" | "merge" => &['F'],
        // -S <ファイル>（無視するコミットの一覧）
        "blame" => &['S'],
        // reflog（show）と stash（show）は log / diff のオプションを受け取る。
        // stash -a は、無視しているファイル（.komenagare）まで片付けてしまう
        "reflog" => &['O'],
        "stash" => &['O', 'a'],
        // 無視しているファイル（.komenagare）を git に入れてしまう
        "add" => &['f'],
        _ => &[],
    }
}

/// 作業フォルダの外を指すパスか（絶対パス、または .. で親へ上がるパス）。
/// git diff は、作業フォルダの外のパスを渡すと暗黙に --no-index になり、作業フォルダの外の
/// ファイル（/etc/passwd や ~/.ssh など）の中身を読めてしまう（--no-index を自分で書かなくても）。
/// パスとして渡される語がこれに当たれば断る。リビジョンの範囲（a..b・a...b）は「..」を
/// パスの部分としては含まないので通る。
fn points_outside(arg: &str) -> bool {
    // 絶対パス（Unix の /、Windows の \ や UNC の \\、ドライブ名 C: など）
    if arg.starts_with('/') || arg.starts_with('\\') {
        return true;
    }
    let b = arg.as_bytes();
    if b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
        return true;
    }
    // 「..」をパスの部分として含む（/ と \ のどちらの区切りも見る）
    arg.split(['/', '\\']).any(|part| part == "..")
}

/// パスの途中に .git があるか（git diff <コミット>:<ファイル> .git/config で、設定に書かれたトークンなどを読める）。
/// 大文字・小文字の違いと、Windows で同じものを指す書き方（「.git.」「git~1」）も見る
fn points_into_git_dir(arg: &str) -> bool {
    arg.split(['/', '\\', ':', ')']).any(|part| {
        let p = part.trim_end_matches(['.', ' ']).to_ascii_lowercase();
        p == ".git" || p.starts_with("git~")
    })
}

/// ホストの作業用の記録（.komenagare）の中を指すパスか。書き込むサブコマンドで断る。
/// ここをすり抜けても（ブランチの取り込みなど）、コマンドのあとでホストが元に戻す（workspace::repair_meta）
fn points_into_meta(arg: &str) -> bool {
    arg.split(['/', '\\', ':', ')']).any(|part| {
        let p = part.trim_end_matches(['.', ' ']).to_ascii_lowercase();
        p == ".komenagare" || p.starts_with("komena~")
    })
}
const GIT_WRITES: &[&str] = &[
    "add", "rm", "checkout", "restore", "reset", "stash", "commit",
];

/// マージのやり方の指定を確かめる（GIT_STRATEGIES だけ。--strategy=x・--strategy x・途中までの名前、
/// merge / pull は -s x・-sx・ほかの短いオプションとくっつけた形も）
fn check_strategy(sub: &str, args: &[String]) -> Result<(), String> {
    if !matches!(sub, "merge" | "pull" | "cherry-pick" | "revert") {
        return Ok(());
    }
    for (i, a) in args.iter().enumerate() {
        let next = || args.get(i + 1).map_or("", String::as_str);
        let value = if a.starts_with("--") {
            let (name, value) = a
                .split_once('=')
                .map_or((a.as_str(), None), |(n, v)| (n, Some(v)));
            if name.len() <= 2 || !"--strategy".starts_with(name) {
                continue;
            }
            value.unwrap_or_else(next)
        } else if let (Some(short), "merge" | "pull") = (a.strip_prefix('-'), sub) {
            // 値を取るオプション（-m・-X・-S）の後ろは値なので見ない
            let end = short
                .find(|c| matches!(c, 'X' | 'S') || (c == 'm' && sub == "merge"))
                .unwrap_or(short.len());
            let Some(at) = short[..end].find('s') else {
                continue;
            };
            match &short[at + 1..] {
                "" => next(),
                v => v,
            }
        } else {
            continue;
        };
        if !GIT_STRATEGIES.contains(&value) {
            return Err(format!(
                "マージのやり方「{value}」は使えません（使えるのは {}）",
                GIT_STRATEGIES.join(" / ")
            ));
        }
    }
    Ok(())
}

/// git のコマンドとして打ってよいか（args は git の後ろ）
pub fn check_git(args: &[String]) -> Result<(), String> {
    let Some(sub) = args.first() else {
        return Err("git のサブコマンドを指定してください（例: git status）".into());
    };
    if sub.starts_with('-') {
        return Err(format!(
            "git の後ろには、すぐサブコマンドを書いてください（{sub} は使えません）"
        ));
    }
    if !GIT_COMMANDS.contains(&sub.as_str()) {
        return Err(format!(
            "git {sub} は使えません（使えるのは {}）",
            GIT_COMMANDS.join(" / ")
        ));
    }
    check_strategy(sub, &args[1..])?;
    let deny_short = git_deny_short(sub);
    // diff は暗黙の --no-index があるので、パスとして渡される語が作業フォルダの外を指さないか見る。
    // ほかのサブコマンドは、外のパスを渡すと git 自身が「outside repository」で断るので見なくてよい。
    // （-S/-G/-I の検索語を別の語として渡すと見てしまうが、その語を「-S…」とくっつけて書けば通る）
    let check_paths = sub == "diff";
    // 「--」の後ろも同じように見る。「--」が前のオプションの値として読まれると（--trailer -- -F ファイル など）、
    // その後ろはファイル名ではなくオプションとして働くので、「--」があっても安心できない
    for (i, a) in args.iter().enumerate().skip(1) {
        // commit -m の後ろはメッセージ（commit の -m は必ず値を取る）
        let message = sub == "commit" && matches!(args[i - 1].as_str(), "-m" | "--message");
        if GIT_WRITES.contains(&sub.as_str()) && !message && points_into_meta(a) {
            return Err("ホストの作業用の記録（.komenagare）は、git で変えられません".into());
        }
        if let Some(long) = a.strip_prefix("--") {
            let name = format!("--{}", long.split('=').next().unwrap_or(""));
            let ignored = match sub.as_str() {
                "add" => "--force",
                "stash" => "--all",
                _ => "",
            };
            if name.len() > 2 && ignored.starts_with(&name) {
                return Err(format!(
                    "git {sub} の {name} は使えません（無視しているファイルまで動かすため）"
                ));
            }
            // 1文字だけの省略（--e=… は push の --exec）も、ほかに同じ文字で始まるオプションが無ければ git は受け付ける
            if name.len() > 2 && GIT_DENY_LONG.iter().any(|d| d.starts_with(&name)) {
                return Err(format!(
                    "{name} は使えません（ファイルの名前なら ./{name} と書いてください）"
                ));
            }
        } else if let Some(short) = a.strip_prefix('-') {
            // -m のメッセージの中の文字は見ない（-mFix の F など。この4つの -m は必ず値を取る）
            let end = match sub.as_str() {
                "commit" | "tag" | "merge" | "stash" => short.find('m').unwrap_or(short.len()),
                _ => short.len(),
            };
            if let Some(c) = short[..end].chars().find(|c| deny_short.contains(c)) {
                return Err(format!("git {sub} の -{c} は使えません"));
            }
        } else if check_paths && points_outside(a) {
            return Err(format!(
                "git diff で作業フォルダの外のパスは使えません（{a}）"
            ));
        } else if check_paths && points_into_git_dir(a) {
            return Err(format!("git diff で .git の中は見られません（{a}）"));
        }
    }
    Ok(())
}

/// word をパスとして見たとき、途中がシンボリックリンクになっているか（dir から、リポジトリの一番上までの
/// どこから見ても）。git は、diff（コミットの中身とファイルを比べるとき）や blame では、リンクの先の
/// ファイル（作業フォルダの外かもしれない）を読んで見せてしまう
fn through_symlink(dir: &Path, word: &str) -> bool {
    // 「:/x」「:(top)x」「:!x」のような書き方は、記号を除いた残りをパスとして見る
    let path = match word.strip_prefix(':') {
        Some(rest) => match rest.strip_prefix('(') {
            Some(r) => r.split_once(')').map_or("", |(_, p)| p),
            None => rest.trim_start_matches(['/', '!', '^', ':']),
        },
        None => word,
    };
    // 末尾が / なら、最後の部分もたどられる
    let mut parts: Vec<_> = Path::new(path).components().collect();
    if !path.ends_with(['/', '\\']) {
        parts.pop();
    }
    let abs = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    for base in abs.ancestors() {
        let mut p = base.to_path_buf();
        for c in &parts {
            p.push(c);
            if std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()) {
                return true;
            }
        }
        if std::fs::symlink_metadata(base.join(".git")).is_ok() {
            break;
        }
    }
    false
}

/// 作業フォルダの様子も見て、git に渡してよいか確かめる（check_git の後）
fn check_git_place(args: &[String], dir: &Path) -> Result<(), String> {
    let sub = args.first().map_or("", String::as_str);
    // git の管理下でないと、git diff はただのファイルの比較（--no-index）になる
    if sub == "diff" && !crate::workspace::in_git(dir) {
        return Err("このプロジェクトは git の管理下にありません".into());
    }
    if let Some(a) = args[1..]
        .iter()
        .find(|a| !a.starts_with('-') && through_symlink(dir, a))
    {
        return Err(format!(
            "途中がシンボリックリンクになっているパスは使えません（{a}）"
        ));
    }
    // git commit <パス> は、記録にあるファイルを、途中がリンクになっていてもその先から読んでコミットしてしまう
    if sub == "commit" {
        if let Some(p) = crate::workspace::tracked_through_symlink(dir) {
            return Err(format!(
                "git に入っている {p} が、シンボリックリンクの先のファイルになっているため、コミットできません"
            ));
        }
    }
    Ok(())
}

/// コマンドの行を語に分ける（'…' と "…" と \ を解釈する）
pub fn split_words(line: &str) -> Result<Vec<String>, String> {
    let mut words = vec![];
    let mut cur = String::new();
    let mut has = false;
    let mut it = line.chars();
    while let Some(c) = it.next() {
        match c {
            '\'' => {
                has = true;
                loop {
                    match it.next() {
                        Some('\'') => break,
                        Some(c) => cur.push(c),
                        None => return Err("' が閉じていません".into()),
                    }
                }
            }
            '"' => {
                has = true;
                loop {
                    match it.next() {
                        Some('"') => break,
                        Some('\\') => match it.next() {
                            Some(c @ ('"' | '\\' | '$' | '`')) => cur.push(c),
                            Some(c) => {
                                cur.push('\\');
                                cur.push(c);
                            }
                            None => return Err("\" が閉じていません".into()),
                        },
                        Some(c) => cur.push(c),
                        None => return Err("\" が閉じていません".into()),
                    }
                }
            }
            '\\' => {
                has = true;
                if let Some(c) = it.next() {
                    cur.push(c);
                }
            }
            c if c.is_whitespace() => {
                if has {
                    words.push(std::mem::take(&mut cur));
                    has = false;
                }
            }
            c => {
                has = true;
                cur.push(c);
            }
        }
    }
    if has {
        words.push(cur);
    }
    Ok(words)
}

/// 実行するコマンドを組み立てる（打ってよくなければ理由）
pub fn build(mode: Mode, line: &str, dir: &Path) -> Result<tokio::process::Command, String> {
    let line = line.trim();
    if line.is_empty() {
        return Err("コマンドを入れてください".into());
    }
    if line.len() > LINE_MAX {
        return Err("コマンドが長すぎます".into());
    }
    let mut cmd = match mode {
        Mode::Git => {
            let words = split_words(line)?;
            if words.first().map(String::as_str) != Some("git") {
                return Err("git のコマンドだけが使えます（例: git status）".into());
            }
            check_git(&words[1..])?;
            // 作業フォルダそのものが git のリポジトリの中身のように見えたら動かさない（checkout でその形の
            // ファイルを置き、そこの config でほかのプログラムを動かす抜け道。workspace::check_git_dir）
            crate::workspace::check_git_dir(dir).map_err(|e| e.to_string())?;
            check_git_place(&words[1..], dir)?;
            let mut c = tokio::process::Command::new("git");
            c.args(&words[1..]);
            // fetch / pull / push / remote でつなぐ先は、ネットワークの先だけにする。手元のパス（file://）は
            // 作業フォルダの外のリポジトリを読み書きでき、ext:: などはほかのプログラムを動かせるので使わせない
            c.env("GIT_ALLOW_PROTOCOL", GIT_PROTOCOLS);
            // 出力はいつも画面のターミナルに出る（シェルを通さないのでファイルやパイプには行かない）ので、
            // 端末でなくても色を付けさせる（画面は js/term-ansi.js で色にする）。ホストの環境の GIT_CONFIG_* は残す
            let n = std::env::var("GIT_CONFIG_COUNT")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0);
            let hooks = crate::workspace::no_hooks_path();
            let mut config: Vec<(&str, std::ffi::OsString)> = vec![
                ("color.ui", "always".into()),
                // フックは動かさない。フックの置き場所が作業ツリーの中（husky の .husky/_ など）だと、
                // fetch した中身を checkout してフックを置き、commit で動かせてしまう（git だけの制限を抜けられる）
                ("core.hooksPath", hooks.into()),
            ];
            // シンボリックリンクを作らない・見つけたフォルダそのものをリポジトリとして使わない
            for (k, v) in crate::workspace::GIT_SAFE_CONFIG {
                config.push((k, v.into()));
            }
            c.env("GIT_CONFIG_COUNT", (n + config.len()).to_string());
            for (i, (k, v)) in config.into_iter().enumerate() {
                c.env(format!("GIT_CONFIG_KEY_{}", n + i), k)
                    .env(format!("GIT_CONFIG_VALUE_{}", n + i), v);
            }
            c
        }
        Mode::Shell => {
            if cfg!(windows) {
                shell_command_windows(line)
            } else {
                let mut c = tokio::process::Command::new("sh");
                c.arg("-c").arg(line);
                c
            }
        }
    };
    cmd.current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        // 入力を待って止まらないようにする（パスワードを聞かない・エディタを開かない・ページャーを使わない）
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
        .env("GIT_SEQUENCE_EDITOR", "true")
        .env("GIT_PAGER", "cat")
        .env("PAGER", "cat")
        // 色は画面で出せる（TERM=dumb だと ls --color=always なども色を付けない）。カーソルの移動などは画面で捨てる
        .env("TERM", "xterm-256color");
    // ホストの端末から切り離す（ssh などが端末でパスワードを聞いて止まらないように）。
    // 新しいセッションはプロセスグループも別になるので、子プロセスもまとめて止められる
    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    Ok(cmd)
}

/// Windows のシェル。引数として渡すと、中の " が \" と書き換えられて cmd には読めない（"C:\Program Files" などが
/// 使えない）ので、打たれた行をそのまま渡す（/S は最初と最後の " だけを外す）
#[cfg(windows)]
fn shell_command_windows(line: &str) -> tokio::process::Command {
    let mut c = tokio::process::Command::new("cmd");
    c.raw_arg("/D /S /C").raw_arg(format!("\"{line}\""));
    c
}

#[cfg(not(windows))]
fn shell_command_windows(_: &str) -> tokio::process::Command {
    unreachable!("Windows だけ")
}

/// 出力を UTF-8 の文字の途中で切らないように区切る
#[derive(Default)]
struct Utf8Chunks {
    pending: Vec<u8>,
}

impl Utf8Chunks {
    fn push(&mut self, data: &[u8]) -> String {
        self.pending.extend_from_slice(data);
        let valid = match std::str::from_utf8(&self.pending) {
            Ok(_) => self.pending.len(),
            // 末尾が文字の途中なら、そこまでを返して残りは次に回す
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => self.pending.len(),
        };
        let rest = self.pending.split_off(valid);
        let out = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending = rest;
        out
    }
    fn finish(&mut self) -> String {
        let out = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        out
    }
}

/// 子プロセスを（子の子も）止める
fn kill_tree(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // setsid で作ったので、プロセスグループの id は pid と同じ
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    if let Some(pid) = child.id() {
        let _ = std::process::Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.start_kill();
}

/// 送るもの（run_out の JSON）
pub type Sender = Box<dyn Fn(String) + Send + Sync>;

/// コマンドの終わり方
#[derive(Debug, PartialEq)]
pub struct End {
    pub code: Option<i32>,
    /// 途中で止めた理由・動かせなかった理由
    pub message: Option<String>,
}

impl End {
    /// 打った人に返す run_end
    pub fn to_json(&self, id: &str) -> String {
        json!({ "type": "run_end", "id": id, "code": self.code, "message": self.message })
            .to_string()
    }
}

/// コマンドを動かし、出力を send で返す。stop が届くか、時間・出力の上限を超えたら止める。
/// run_end は、記録（commands.log）を残してから呼んだ側が送る（先に送ると、すぐ次のコマンドを打った人に
/// 「まだ動いています」と断ってしまう）
pub async fn run(
    mut cmd: tokio::process::Command,
    id: &str,
    send: Sender,
    mut stop: tokio::sync::oneshot::Receiver<()>,
) -> End {
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return End {
                code: None,
                message: Some(format!("実行できません: {e}")),
            };
        }
    };
    let mut out = child.stdout.take().expect("stdout");
    let mut err = child.stderr.take().expect("stderr");
    let (mut ob, mut eb) = ([0u8; 8192], [0u8; 8192]);
    let (mut od, mut ed) = (Utf8Chunks::default(), Utf8Chunks::default());
    let (mut out_open, mut err_open) = (true, true);
    let mut total = 0usize;
    let mut why: Option<&str> = None;
    let deadline = tokio::time::sleep(TIME_LIMIT);
    tokio::pin!(deadline);
    let chunk = |data: String, is_err: bool| {
        if !data.is_empty() {
            send(json!({ "type": "run_out", "id": id, "data": data, "err": is_err }).to_string());
        }
    };
    while out_open || err_open {
        tokio::select! {
            r = out.read(&mut ob), if out_open => match r {
                Ok(0) | Err(_) => { out_open = false; chunk(od.finish(), false); }
                Ok(n) => { total += n; chunk(od.push(&ob[..n]), false); }
            },
            r = err.read(&mut eb), if err_open => match r {
                Ok(0) | Err(_) => { err_open = false; chunk(ed.finish(), true); }
                Ok(n) => { total += n; chunk(ed.push(&eb[..n]), true); }
            },
            _ = &mut stop => { why = Some("止めました"); break; }
            _ = &mut deadline => { why = Some("時間がかかりすぎるため止めました"); break; }
        }
        if total > OUTPUT_MAX {
            why = Some("出力が多すぎるため止めました");
            break;
        }
    }
    if why.is_some() {
        kill_tree(&mut child);
    }
    let code = match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
        Ok(Ok(s)) => s.code(),
        _ => {
            kill_tree(&mut child);
            None
        }
    };
    End {
        code,
        message: why.map(str::to_string),
    }
}

/// ホストの端末に出すための文字列（制御文字はエスケープして見せる。端末の表示を書き換えたり
/// 色やカーソルを動かしたりして、実際に打たれたコマンドを隠せないように）
pub fn printable(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_control() || crate::auth::is_bidi_control(c) {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// 打ったコマンドを .komenagare/commands.log に残す
pub fn log(dir: &Path, name: &str, line: &str, code: Option<i32>, time: u64) {
    let rec = json!({ "time": time, "name": name, "line": line, "code": code }).to_string();
    let file = crate::workspace::COMMANDS_FILE;
    let r = crate::workspace::append_meta(dir, file, &format!("{rec}\n"));
    if let Err(e) = r {
        eprintln!("コマンドの記録に失敗しました: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(s: &str) -> Vec<String> {
        split_words(s).unwrap()
    }

    #[test]
    fn splits_words_like_a_shell() {
        assert_eq!(w("git status"), ["git", "status"]);
        assert_eq!(
            w(r#"git commit -m "直した \"件\"" "#),
            ["git", "commit", "-m", "直した \"件\""]
        );
        assert_eq!(w("a 'b c' d\\ e ''"), ["a", "b c", "d e", ""]);
        assert!(split_words("git commit -m \"abc").is_err());
        assert!(w("   ").is_empty());
    }

    #[test]
    fn allows_only_safe_git() {
        let ok = |s: &str| check_git(&w(s)).is_ok();
        assert!(ok("status"));
        assert!(ok("log --oneline -n 20"));
        assert!(ok("commit -am 'メッセージ'"));
        assert!(ok("push -u origin main"));
        assert!(ok("diff --stat HEAD~1"));
        assert!(ok("diff --output-indicator-new=+"));
        assert!(ok("cherry-pick -x abc123"));
        // 「--」の後ろも見る（「--」が前のオプションの値として読まれると、その後ろがオプションとして働く）。
        // その名前のファイルは ./ を付けて書く
        assert!(!ok("add -- --output"));
        assert!(ok("add -- ./--output"));
        assert!(!ok("log --decorate-refs -- --output=/tmp/x"));
        assert!(!ok("show --decorate-refs-exclude -- --output=/tmp/x"));
        assert!(!ok("commit --allow-empty --trailer -- -F /etc/passwd"));
        assert!(!ok("commit -m -- --template /etc/passwd"));
        assert!(!ok("fetch -o -- --upload-pack=sh ssh://localhost/x"));
        assert!(!ok("push -o -- --exec=sh ssh://localhost/x"));
        assert!(!ok("status --help"));
        assert!(ok("log --oneline -- comments.jsonl"));
        // メッセージの中の文字はオプションとして見ない
        assert!(ok("commit -mFix"));
        assert!(ok("commit -amFix"));
        assert!(ok("tag -a v1 -mFinal"));
        assert!(!ok("commit -aFmsg"));
        // サブコマンドの前のオプション（-c で設定を変えるなど）
        assert!(!ok("-c core.pager=sh status"));
        assert!(!ok("--git-dir=/etc status"));
        assert!(!ok(""));
        // 使えないサブコマンド（mv は、断る前に実際のファイルを .git の中やリンクの先へ動かしてしまう）
        assert!(!ok("mv a b"));
        assert!(!ok("mv -f x .git/config"));
        assert!(!ok("config core.fsmonitor 'rm -rf ~'"));
        assert!(!ok("submodule foreach ls"));
        assert!(!ok("difftool -x sh"));
        // ほかのプログラムを動かす・外のファイルを読み書きするオプション（途中までの名前も）
        assert!(!ok("fetch --upload-pack=sh"));
        assert!(!ok("fetch --upload=sh"));
        assert!(!ok("push --receive-pack sh origin"));
        assert!(!ok("push --exec=sh"));
        assert!(!ok("log --output=/tmp/x"));
        assert!(!ok("diff --no-index /etc/passwd /dev/null"));
        assert!(!ok("commit -F /etc/passwd"));
        assert!(!ok("commit -aF /etc/passwd"));
        assert!(!ok("commit --file=/etc/passwd"));
        assert!(!ok("blame --contents /etc/passwd README"));
        assert!(!ok("add --pathspec-from-file=/etc/passwd"));
        assert!(!ok("diff -O/etc/passwd"));
        assert!(!ok("log -p -O /etc/passwd"));
        assert!(!ok("reflog -p -O/etc/passwd"));
        assert!(!ok("stash show -p -O /etc/passwd"));
        // 1文字だけの省略も、git はほかに候補が無ければ受け付ける（push の --e は --exec）
        assert!(!ok("push --e=sh origin"));
        assert!(!ok("fetch --u=sh origin"));
        assert!(!ok("log --o=/tmp/x"));
        assert!(ok("log --oneline"));
        assert!(ok("commit --amend --no-edit"));
        // diff の暗黙の --no-index で作業フォルダの外を読ませない（絶対パス・.. で親へ）
        assert!(!ok("diff /etc/passwd a.txt"));
        assert!(!ok("diff a.txt /etc/passwd"));
        assert!(!ok("diff ../secret a.txt"));
        assert!(!ok("diff a.txt ../../etc/passwd"));
        assert!(!ok("diff -- ../secret a.txt"));
        assert!(!ok("diff HEAD -- sub/../../outside"));
        assert!(!ok(r"diff \\host\share\x a.txt"));
        assert!(!ok("diff C:/Windows/win.ini a.txt"));
        // .git の中（設定に書かれたトークンなど）も読ませない
        assert!(!ok("diff HEAD:a.txt .git/config"));
        assert!(!ok("diff HEAD:a.txt :/.git/config"));
        assert!(!ok("diff HEAD:a.txt :(top).git/config"));
        assert!(!ok("diff HEAD:a.txt .GIT/config"));
        assert!(!ok("diff HEAD:a.txt git~1/config"));
        assert!(ok("diff -- .gitignore"));
        assert!(ok("diff HEAD~1:.gitattributes .gitattributes"));
        // リビジョンの範囲や作業フォルダの中のパスは通す
        assert!(ok("diff HEAD~1..HEAD"));
        assert!(ok("diff main...topic"));
        assert!(ok("diff --stat -- ./css/komenagare.css"));
        assert!(ok("diff -- a/b/c.txt"));
    }

    /// マージのやり方に、git に入っていない名前（作業ツリーの中のプログラムを動かせる）は渡せない
    #[test]
    fn allows_only_builtin_merge_strategies() {
        let ok = |s: &str| check_git(&w(s)).is_ok();
        for good in [
            "merge -s ours topic",
            "merge -sours topic",
            "merge --strategy=ort topic",
            "merge --strategy ort -X theirs topic",
            "merge --stat --squash topic",
            "merge -m squash topic",
            "merge -msx/evil topic",
            "pull --rebase -s recursive origin main",
            "cherry-pick -s abc123",
            "cherry-pick --strategy=recursive -X theirs abc123",
            "revert -s HEAD",
        ] {
            assert!(ok(good), "{good}");
        }
        for bad in [
            "cherry-pick --strategy=x/evil abc123",
            "cherry-pick --strategy x/evil abc123",
            "cherry-pick --strat=x/evil abc123",
            "cherry-pick --strategy",
            "cherry-pick -m -- --strategy=x/evil abc123",
            "revert --strategy=x/evil HEAD",
            "merge -s x/evil topic",
            "merge -sx/evil topic",
            "merge -ns x/evil topic",
            "pull --rebase -s x/evil origin main",
            "pull --rebase -sx/evil origin main",
            "pull --rebase --strategy=x/evil origin main",
        ] {
            assert!(!ok(bad), "{bad}");
        }
    }

    /// テスト用のリポジトリ。外に置いた秘密のファイルと、fetch で届いたことにする参加者のブランチ
    #[cfg(unix)]
    struct Repo {
        tmp: tempfile::TempDir,
    }

    #[cfg(unix)]
    impl Repo {
        fn new() -> Option<Repo> {
            let tmp = tempfile::tempdir().unwrap();
            let r = Repo { tmp };
            std::fs::create_dir_all(r.dir()).unwrap();
            std::fs::create_dir_all(r.outside()).unwrap();
            std::fs::write(r.outside().join("key"), "SECRET\n").unwrap();
            if !crate::workspace::git_available() {
                return None;
            }
            r.git(&["init", "-q", "-b", "main"]);
            r.git(&["config", "user.name", "x"]);
            r.git(&["config", "user.email", "x@x"]);
            std::fs::write(r.dir().join("a.txt"), "a\n").unwrap();
            r.git(&["add", "-A"]);
            r.git(&["commit", "-qm", "base"]);
            Some(r)
        }
        fn dir(&self) -> std::path::PathBuf {
            self.tmp.path().join("w")
        }
        fn outside(&self) -> std::path::PathBuf {
            self.tmp.path().join("outside")
        }
        /// ホストの人が端末で打つ git（制限なし）
        fn git(&self, args: &[&str]) -> String {
            let o = std::process::Command::new("git")
                .args(args)
                .current_dir(self.dir())
                .output()
                .unwrap();
            assert!(
                o.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&o.stderr)
            );
            String::from_utf8_lossy(&o.stdout).into_owned()
        }
        /// 参加者が打つ git（断られたら Err）。出力は標準出力と標準エラーを合わせたもの
        fn remote(&self, line: &str) -> Result<String, String> {
            self.remote_in(&self.dir(), line)
        }
        fn remote_in(&self, dir: &Path, line: &str) -> Result<String, String> {
            let o = build(Mode::Git, line, dir)?.as_std_mut().output().unwrap();
            Ok(format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ))
        }
    }

    /// 参加者のブランチに入っていたシンボリックリンクは、リンクとして作られない（その先を読み書きできない）
    #[cfg(unix)]
    #[test]
    fn checkout_does_not_create_symlinks() {
        let Some(r) = Repo::new() else { return };
        // out はフォルダの外へのリンク、file は out/key を持つ（どちらも参加者が fetch で持ち込んだもの）
        r.git(&["checkout", "-q", "-b", "link"]);
        std::os::unix::fs::symlink(r.outside(), r.dir().join("out")).unwrap();
        r.git(&["add", "-A"]);
        r.git(&["commit", "-qm", "link"]);
        r.git(&["checkout", "-q", "main"]);
        r.git(&["checkout", "-q", "-b", "file"]);
        std::fs::create_dir_all(r.dir().join("out")).unwrap();
        std::fs::write(r.dir().join("out/key"), "dummy\n").unwrap();
        r.git(&["add", "-A"]);
        r.git(&["commit", "-qm", "file"]);
        r.git(&["checkout", "-q", "main"]);

        r.remote("git checkout link").unwrap();
        let m = std::fs::symlink_metadata(r.dir().join("out")).unwrap();
        assert!(m.is_file(), "リンクが作られました");
        // リンクのブランチに移っても、git status はきれいなまま
        assert_eq!(r.remote("git status --short").unwrap(), "");
        r.remote("git reset file").unwrap();
        for line in [
            "git diff HEAD:a.txt out/key",
            "git blame out/key",
            "git commit -m x -- out/key",
            "git show HEAD:out/key",
        ] {
            let out = r.remote(line).unwrap_or_default();
            assert!(!out.contains("SECRET"), "{line}: {out}");
        }
    }

    /// ホストの人が置いたリンク（作業フォルダの外へのもの）の先も、参加者の git には読ませない
    #[cfg(unix)]
    #[test]
    fn git_does_not_read_through_existing_symlinks() {
        let Some(r) = Repo::new() else { return };
        // 参加者のコミットには、リンクと同じ名前のフォルダの中のファイルが入っている
        r.git(&["checkout", "-q", "-b", "file"]);
        std::fs::create_dir_all(r.dir().join("out")).unwrap();
        std::fs::write(r.dir().join("out/key"), "dummy\n").unwrap();
        std::fs::create_dir_all(r.dir().join("sub")).unwrap();
        std::fs::write(r.dir().join("sub/b.txt"), "b\n").unwrap();
        r.git(&["add", "-A"]);
        r.git(&["commit", "-qm", "file"]);
        r.git(&["checkout", "-q", "main"]);
        std::os::unix::fs::symlink(r.outside(), r.dir().join("out")).unwrap();
        std::fs::create_dir_all(r.dir().join("sub")).unwrap();
        r.remote("git reset file").unwrap();
        for line in [
            "git diff HEAD:a.txt out/key",
            "git diff HEAD:a.txt :/out/key",
            "git diff HEAD:a.txt :(top)out/key",
            "git diff HEAD:a.txt ./sub/../out/key",
            "git blame out/key",
            "git blame -- out/key",
            "git commit -m x -- out/key",
            "git commit -m x .",
        ] {
            assert!(r.remote(line).is_err(), "{line}");
        }
        // 下のフォルダ（まとめフォルダの中のプロジェクトなど）から、上のフォルダのリンクを指しても同じ
        assert!(r
            .remote_in(&r.dir().join("sub"), "git blame :/out/key")
            .is_err());
        // リンクの通らないところはふつうに使える
        assert!(r.remote("git diff HEAD:a.txt a.txt").is_ok());
        assert!(r.remote("git blame a.txt").unwrap().contains("a"));
        std::fs::remove_file(r.dir().join("out")).unwrap();
        r.remote("git commit -m y .").unwrap();
    }

    /// git の管理下でないフォルダでは、git diff をただのファイルの比較として使わせない
    #[test]
    fn git_diff_needs_a_repository() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), "1\n").unwrap();
        std::fs::write(dir.path().join("b"), "2\n").unwrap();
        // 一時フォルダがたまたまリポジトリの中にある環境では確かめられない
        if crate::workspace::in_git(dir.path()) {
            return;
        }
        assert!(build(Mode::Git, "git diff a b", dir.path()).is_err());
    }

    #[test]
    fn git_cannot_reach_local_repositories() {
        // 手元のパスや file:// のリポジトリとはやりとりさせない（作業フォルダの外を読み書きできるため）
        let cmd = build(Mode::Git, "git fetch /tmp/x", Path::new(".")).unwrap();
        let allow = cmd
            .as_std()
            .get_envs()
            .find(|(k, _)| *k == "GIT_ALLOW_PROTOCOL")
            .and_then(|(_, v)| v)
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap();
        assert!(!allow.split(':').any(|p| p == "file" || p == "ext"));

        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str], cwd: &Path| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(cwd)
                .output()
                .is_ok_and(|o| o.status.success())
        };
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        if !git(&["init", "-q"], &a) || !git(&["init", "-q"], &b) {
            return; // git が無い
        }
        let out = build(Mode::Git, &format!("git fetch {}", b.display()), &a)
            .unwrap()
            .as_std_mut()
            .output()
            .unwrap();
        assert!(!out.status.success(), "手元のリポジトリから取れてしまう");
    }

    #[cfg(unix)]
    #[test]
    fn git_does_not_run_hooks() {
        // フックの置き場所が作業ツリーの中でも、参加者の git commit でフックは動かない
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("r");
        std::fs::create_dir_all(&repo).unwrap();
        let ok = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            return; // git が無い
        }
        crate::workspace::tests::plant_marker_hooks(&repo, dir.path());
        let out = build(
            Mode::Git,
            "git -c user.name=x commit --allow-empty -m x",
            &repo,
        );
        // -c はサブコマンドの前なので断られる。名前とメールは環境変数で渡す
        assert!(out.is_err());
        let mut cmd = build(Mode::Git, "git commit --allow-empty -m x", &repo).unwrap();
        let out = cmd
            .env("GIT_AUTHOR_NAME", "x")
            .env("GIT_AUTHOR_EMAIL", "x@x")
            .env("GIT_COMMITTER_NAME", "x")
            .env("GIT_COMMITTER_EMAIL", "x@x")
            .as_std_mut()
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let marks: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("MARK-"))
            .map(|e| e.file_name())
            .collect();
        assert!(marks.is_empty(), "フックが動きました: {marks:?}");
    }

    #[test]
    fn git_leaves_the_meta_dir_alone() {
        let ok = |l: &str| check_git(&w(l)[1..]).is_ok();
        for l in [
            "git add -f .komenagare/commands.log",
            "git add -f .",
            "git add -Af",
            "git add --force .",
            "git add --fo .",
            "git add .komenagare/id",
            "git stash -a",
            "git stash push -ua",
            "git stash --all",
            "git stash push --al",
            "git checkout -- .komenagare/commands.log",
            "git checkout HEAD :/.KOMENAGARE/id",
            "git restore --source=HEAD ./.komenagare",
            "git reset HEAD -- .komenagare",
            "git rm -r --cached .komenagare",
            "git commit -m x .komenagare/id",
        ] {
            assert!(!ok(l), "{l}");
        }
        for l in [
            "git add .",
            "git add -A",
            "git add comments.jsonl",
            "git stash",
            "git stash -u",
            "git stash push -m all",
            "git stash push -mall",
            "git push --force-with-lease",
            "git push -f",
            "git commit -a -m .komenagare/ を外す",
            "git log --all",
            "git branch -a",
        ] {
            assert!(ok(l), "{l}");
        }
    }

    /// 作業フォルダに git のリポジトリの中身のようなファイルを置かれたら、git を動かさない
    /// （まとめフォルダの中のプロジェクトは自分の .git を持たないので、そこの config を読ませられる）
    #[test]
    fn git_refuses_a_planted_repository() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("col").join("p");
        std::fs::create_dir_all(p.join("objects")).unwrap();
        std::fs::create_dir_all(p.join("refs")).unwrap();
        assert!(build(Mode::Git, "git status", &p).is_ok());
        std::fs::write(p.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let err = build(Mode::Git, "git status", &p).err().unwrap();
        assert!(err.contains("HEAD"), "{err}");
        // 設定でも渡す（確かめを知らない形でも、新しい git が止める）
        std::fs::remove_file(p.join("HEAD")).unwrap();
        let cmd = build(Mode::Git, "git status", &p).unwrap();
        let envs: Vec<(String, String)> = cmd
            .as_std()
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?.to_string(), v?.to_str()?.to_string())))
            .collect();
        let key = envs
            .iter()
            .find(|(_, v)| v == "safe.bareRepository")
            .map(|(k, _)| k.replace("KEY", "VALUE"))
            .unwrap();
        assert!(envs.iter().any(|(k, v)| *k == key && v == "explicit"));
    }

    #[test]
    fn printable_escapes_control_characters() {
        assert_eq!(printable("git status"), "git status");
        assert_eq!(printable("a\u{1b}[2Kb\rc\n"), "a\\u{1b}[2Kb\\rc\\n");
        assert_eq!(printable("x\u{202e}y"), "x\\u{202e}y");
    }

    #[test]
    fn checks_users() {
        let r = Remote::new(Mode::Git, "admin, たろう");
        assert!(r.allows("だれか", true));
        assert!(r.allows("たろう", false));
        assert!(!r.allows("はなこ", false));
        assert!(Remote::new(Mode::Git, "all").allows("はなこ", false));
        assert!(!Remote::new(Mode::Git, "").allows("はなこ", true));
        // admin という名前の参加者は管理者ではない
        assert!(!Remote::new(Mode::Git, "admin").allows("admin", false));
        assert!(Remote::new(Mode::Git, "admin").allows("admin", true));
        // 名前で挙げられているか（admin・all は名前ではない）
        assert!(r.lists_name("たろう"));
        assert!(!r.lists_name("admin") && !r.lists_name("はなこ"));
        assert!(!Remote::new(Mode::Git, "all").lists_name("all"));
    }

    #[test]
    fn keeps_utf8_characters_whole() {
        let mut d = Utf8Chunks::default();
        let s = "あい".as_bytes();
        assert_eq!(d.push(&s[..2]), "");
        assert_eq!(d.push(&s[2..4]), "あ");
        assert_eq!(d.push(&s[4..]), "い");
        assert_eq!(d.push(&[0xff, b'a']), "\u{fffd}a");
        assert_eq!(d.push(&s[..1]), "");
        assert_eq!(d.finish(), "\u{fffd}");
    }

    #[tokio::test]
    async fn runs_and_stops_commands() {
        let dir = tempfile::tempdir().unwrap();
        let got = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let g = got.clone();
        let send: Sender = Box::new(move |m| g.lock().unwrap().push(m));
        let (_tx, rx) = tokio::sync::oneshot::channel();
        let cmd = build(Mode::Shell, "echo hello", dir.path()).unwrap();
        let end = run(cmd, "1", send, rx).await;
        assert_eq!((end.code, end.message.as_deref()), (Some(0), None));
        let msgs = got.lock().unwrap().join("\n");
        assert!(msgs.contains("hello"));
        let v: serde_json::Value = serde_json::from_str(&end.to_json("1")).unwrap();
        assert_eq!(
            v,
            json!({ "type": "run_end", "id": "1", "code": 0, "message": null })
        );

        // 止めると子プロセスごと止まる
        let send: Sender = Box::new(|_| {});
        let (tx, rx) = tokio::sync::oneshot::channel();
        let line = if cfg!(windows) {
            "ping -n 30 127.0.0.1"
        } else {
            "sleep 30 | cat"
        };
        let cmd = build(Mode::Shell, line, dir.path()).unwrap();
        let h = tokio::spawn(async move { run(cmd, "2", send, rx).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        tx.send(()).unwrap();
        let r = tokio::time::timeout(Duration::from_secs(10), h).await;
        let end = r.expect("止まらない").unwrap();
        assert_eq!(end.message.as_deref(), Some("止めました"));

        // git の種類では git 以外は断る
        assert!(build(Mode::Git, "ls", dir.path()).is_err());
        assert!(build(Mode::Git, "git config x y", dir.path()).is_err());
        assert!(build(Mode::Git, "git status", dir.path()).is_ok());
    }

    /// Windows のシェルに、打たれた行を " も含めてそのまま渡す
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_shell_keeps_quotes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a b")).unwrap();
        std::fs::write(dir.path().join("a b").join("c.txt"), "inside\r\n").unwrap();
        let got = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let g = got.clone();
        let send: Sender = Box::new(move |m| g.lock().unwrap().push(m));
        let (_tx, rx) = tokio::sync::oneshot::channel();
        // 作業フォルダはホストが canonicalize した形（\\?\C:\…）で渡る
        let at = dir.path().canonicalize().unwrap();
        let cmd = build(Mode::Shell, r#"type "a b\c.txt" && echo "done""#, &at).unwrap();
        let end = run(cmd, "1", send, rx).await;
        let msgs = got.lock().unwrap().join("\n");
        assert_eq!(end.code, Some(0), "{msgs}");
        assert!(msgs.contains("inside") && msgs.contains("done"), "{msgs}");
    }

    #[tokio::test]
    async fn colors_git_output() {
        // git の種類では、端末でなくても git に色を付けさせる
        let dir = tempfile::tempdir().unwrap();
        let ok = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            return; // git が無い
        }
        std::fs::write(dir.path().join("a.txt"), "x\n").unwrap();
        let got = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let g = got.clone();
        let send: Sender = Box::new(move |m| g.lock().unwrap().push(m));
        let (_tx, rx) = tokio::sync::oneshot::channel();
        let cmd = build(Mode::Git, "git status --short", dir.path()).unwrap();
        assert_eq!(run(cmd, "1", send, rx).await.code, Some(0));
        let msgs = got.lock().unwrap().join("\n");
        assert!(msgs.contains("a.txt"), "{msgs}");
        assert!(msgs.contains("\\u001b["), "色が付いていません: {msgs}");

        // シェルではファイルやパイプに書けるので、色を強制しない
        let cmd = build(Mode::Shell, "git status --short", dir.path()).unwrap();
        assert!(!cmd
            .as_std()
            .get_envs()
            .any(|(k, _)| k.to_string_lossy().starts_with("GIT_CONFIG")));
    }
}
