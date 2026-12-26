// SPDX-FileCopyrightText: 2026 Igarin
// SPDX-License-Identifier: Apache-2.0
//! 動画を AI に見せる・聞かせる（ffmpeg）。
//!
//!   コマ・範囲の切り出し（コメントを重ねることもできる。重ね方は render.rs と同じ）
//!   音声の切り出し、場面の切り替わり・無音・音量の解析
//!   文字起こし（字幕ファイル・動画の中の字幕・whisper.cpp のどれか）
//!   コメントを焼き込んだ動画の書き出し

use super::jobs::Progress;
use super::{fmt_time, round2};
use crate::files::Item;
use crate::render::{self, AssOptions, PrivateTempDir};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::io::{AsyncBufReadExt, AsyncReadExt};

/// 動画が無いときにコメントだけを見せる画面の縦横比
const WIDE: f64 = 16.0 / 9.0;
/// 無音とみなす音量（dB）
const SILENCE_DB: f64 = -50.0;
/// 場面の切り替わりとみなす変化の量の下限と、前後（SCENE_NEAR コマ）のふだんの変化の何倍か。
/// 決まった値だけで決めると、暗い会場の中の小さなスクリーンのように画面の一部だけが変わる動画では1つも見つからない
const SCENE_MIN: f64 = 0.7;
const SCENE_TIMES: f64 = 8.0;
const SCENE_NEAR: usize = 50;
/// 場面の切り替わりを調べるコマの細かさ（1 秒あたり）と、返す数の上限
const SCENE_FPS: usize = 10;
const SCENES_MAX: usize = 200;
/// 音量を測る間隔（秒）
const LOUDNESS_STEP: f64 = 0.5;

/// 切り出したコマ・動画の置き場所の既定。一時フォルダはほかのユーザーも書けるので、先回りして同じ名前の
/// フォルダやリンクを置かれないよう、起動ごとに当てられない名前にする
fn default_media_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        std::env::temp_dir().join(format!("komenagare-mcp-{}", crate::auth::random_hex(16)))
    })
}

/// 置き場所を作る（既定の場所なら、自分だけが読めるようにする）
pub fn make_dir(dir: &Path) -> std::io::Result<()> {
    #[allow(unused_mut)] // mut は Unix で 0700 を付けるときだけ使う
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    if dir == default_media_dir() {
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    }
    b.create(dir)
}

/// 動かし方（komenagare mcp のオプション）
#[derive(Clone)]
pub struct Options {
    /// 切り出したファイルの置き場所（省略すると一時フォルダ）
    pub dir: Option<PathBuf>,
    pub font: String,
    pub font_serif: String,
    /// 字幕ファイル（文字起こしとして使う）
    pub transcript: Option<PathBuf>,
    /// whisper.cpp のモデル（ggml-*.bin）
    pub whisper_model: Option<PathBuf>,
    pub whisper_lang: String,
    pub whisper_cli: PathBuf,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            dir: None,
            font: render::DEFAULT_FONT.into(),
            font_serif: render::DEFAULT_FONT_SERIF.into(),
            transcript: None,
            whisper_model: None,
            whisper_lang: "auto".into(),
            whisper_cli: "whisper-cli".into(),
        }
    }
}

/// 開いている動画
pub struct Video {
    pub path: PathBuf,
    pub duration: Option<f64>,
    /// 見た目の幅と高さ（音声だけのファイルなら None）
    pub size: Option<(f64, f64)>,
    pub fps: Option<f64>,
    pub audio: bool,
}

impl Video {
    pub fn open(path: &Path) -> Result<Video> {
        if !path.is_file() {
            bail!("動画が見つかりません: {}", path.display());
        }
        // ffmpeg は一時フォルダの中で動かすので、絶対パスにしておく
        let path = std::path::absolute(path)?;
        let out = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration:stream=codec_type,avg_frame_rate:stream_disposition=attached_pic",
                "-of",
                "json",
            ])
            .arg(&path)
            .stdin(Stdio::null())
            .output()
            .context("ffprobe を動かせません。動画を渡すには ffmpeg（ffprobe も一緒に入ります）が必要です")?;
        let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
        let streams = v["streams"].as_array().cloned().unwrap_or_default();
        let movie = streams
            .iter()
            .find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] != json!(1));
        let audio = streams.iter().any(|s| s["codec_type"] == "audio");
        if movie.is_none() && !audio {
            bail!(
                "{} は動画として読めません（映像も音声も入っていないか、対応していない形式です）",
                path.display()
            );
        }
        let ratio = |s: &str| -> Option<f64> {
            let (a, b) = s.split_once('/')?;
            let r = a.parse::<f64>().ok()? / b.parse::<f64>().ok()?;
            (r.is_finite() && r > 0.0).then_some(r)
        };
        Ok(Video {
            duration: v["format"]["duration"]
                .as_str()
                .and_then(|d| d.parse::<f64>().ok())
                .filter(|d| d.is_finite() && *d > 0.0),
            size: match movie {
                Some(_) => render::probe(&path).ok().map(|i| (i.w, i.h)),
                None => None,
            },
            fps: movie.and_then(|m| ratio(m["avg_frame_rate"].as_str()?)),
            audio,
            path,
        })
    }

    pub fn aspect(&self) -> f64 {
        self.size.map_or(WIDE, |(w, h)| w / h)
    }

    pub fn describe(&self) -> Value {
        json!({ "file": self.path.file_name().map(|n| n.to_string_lossy()), "duration": self.duration,
            "size": self.size.map(|(w, h)| json!([w.round(), h.round()])), "fps": self.fps.map(round2), "audio": self.audio })
    }
}

/// 文字起こしの1つ分
#[derive(Clone, Debug, PartialEq)]
pub struct Cue {
    pub from: f64,
    pub to: f64,
    pub text: String,
}

pub struct Media {
    pub opts: Options,
    video: Mutex<Option<Arc<Video>>>,
    /// 字幕ファイル（--transcript。初めに開いた動画のもの）
    transcript: Mutex<Option<PathBuf>>,
    /// libass の文字の大きさの補正（ゴシック体と明朝体。フォントを探すので1回だけ）
    scales: OnceLock<(f64, f64)>,
}

/// ffmpeg を動かして標準出力を返す。progress を渡すと、出力の時刻（total 秒のうち）を知らせる
async fn run(cmd: std::process::Command, progress: Option<(&Progress, f64)>) -> Result<Vec<u8>> {
    let mut cmd = tokio::process::Command::from(cmd);
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("ffmpeg を動かせません")?;
    let (mut stdout, stderr) = (
        child.stdout.take().context("ffmpeg の出力を読めません")?,
        child.stderr.take().context("ffmpeg の出力を読めません")?,
    );
    let mut out = vec![];
    let read_err = async {
        let mut last = String::new();
        let mut lines = tokio::io::BufReader::new(stderr).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            // -progress の行（キー=値）と、エラーの行が混ざって来る
            if let Some(us) = l.strip_prefix("out_time_us=") {
                if let (Some((p, total)), Ok(us)) = (progress, us.trim().parse::<f64>()) {
                    p.set(us / 1e6 / total.max(0.001));
                }
            } else if !is_progress_line(&l) && !l.trim().is_empty() {
                last = l;
            }
        }
        last
    };
    let (read, last) = tokio::join!(stdout.read_to_end(&mut out), read_err);
    read?;
    if !child.wait().await?.success() {
        bail!("ffmpeg が失敗しました: {}", last.trim());
    }
    Ok(out)
}

fn is_progress_line(l: &str) -> bool {
    l.split_once('=')
        .is_some_and(|(k, _)| k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
}

fn ffmpeg(args: impl IntoIterator<Item = OsString>) -> std::process::Command {
    let mut c = std::process::Command::new("ffmpeg");
    c.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"]);
    c.args(args);
    c
}

/// 引数の並び（文字列とパス）
fn args(list: &[&(dyn AsRef<std::ffi::OsStr> + Sync)]) -> Vec<OsString> {
    list.iter().map(|a| (*a).as_ref().to_os_string()).collect()
}

impl Media {
    pub fn new(mut opts: Options, video: Option<Video>) -> Media {
        // 置き場所は AI に返すので、どこで起動しても分かる絶対パスにする
        opts.dir = opts.dir.map(|d| std::path::absolute(&d).unwrap_or(d));
        Media {
            transcript: Mutex::new(opts.transcript.clone()),
            opts,
            video: Mutex::new(video.map(Arc::new)),
            scales: OnceLock::new(),
        }
    }
    pub fn video(&self) -> Option<Arc<Video>> {
        self.video.lock().unwrap().clone()
    }
    pub fn set_video(&self, v: Option<Video>) {
        // --transcript は前の動画の字幕なので、別の動画には使わない
        let same = |a: &Video, b: &Video| a.path == b.path;
        if !matches!((&v, self.video()), (Some(v), Some(old)) if same(v, &old)) {
            *self.transcript.lock().unwrap() = None;
        }
        *self.video.lock().unwrap() = v.map(Arc::new);
    }
    pub fn dir(&self) -> &Path {
        self.opts.dir.as_deref().unwrap_or(default_media_dir())
    }
    pub fn aspect(&self) -> f64 {
        self.video().map_or(WIDE, |v| v.aspect())
    }

    /// 置き場所の中の、まだ無い名前のパス（name.ext、name-2.ext、…）
    pub fn new_file(&self, name: &str, ext: &str) -> Result<PathBuf> {
        make_dir(self.dir()).with_context(|| format!("{} を作れません", self.dir().display()))?;
        (1..10_000)
            .map(|n| {
                self.dir().join(if n == 1 {
                    format!("{name}.{ext}")
                } else {
                    format!("{name}-{n}.{ext}")
                })
            })
            .find(|p| std::fs::symlink_metadata(p).is_err())
            .context("書き出すファイルの名前を決められません")
    }

    /// コメントを重ねる字幕（ASS）
    pub fn ass(&self, items: &[Item], w: u32, h: u32, start: f64, end: Option<f64>) -> String {
        let (scale, serif) = *self.scales.get_or_init(|| {
            (
                render::font_scale(&self.opts.font),
                render::font_scale(&self.opts.font_serif),
            )
        });
        render::to_ass(
            items,
            &AssOptions {
                width: w,
                height: h,
                font: self.opts.font.clone(),
                font_serif: self.opts.font_serif.clone(),
                start,
                end,
                size_scale: scale,
                size_scale_serif: serif,
            },
        )
    }

    /// その時刻のコマ（JPEG）。comments を渡すと、画面と同じように重ねる（動画が無ければ黒い画面に）
    pub async fn frame(&self, t: f64, width: u64, comments: Option<&[Item]>) -> Result<Vec<u8>> {
        let video = self.video();
        let size = video.as_ref().and_then(|v| v.size);
        let jpeg: [&(dyn AsRef<std::ffi::OsStr> + Sync); 9] = [
            &"-frames:v",
            &"1",
            &"-q:v",
            &"4",
            &"-f",
            &"image2pipe",
            &"-vcodec",
            &"mjpeg",
            &"-",
        ];
        let at = format!("{t:.3}");
        // 動画の幅より大きくはしない
        let w = size.map_or(width as f64, |(w, _)| (width as f64).min(w));
        let (w, h) = render::even_size((w / self.aspect()).round().max(2.0) as u32, self.aspect());
        let tmp = PrivateTempDir::new()?;
        let mut vf = render::fit_filter(w, h);
        if let Some(items) = comments {
            let ass = self.ass(items, w, h, t, Some(t + 1.0));
            render::write_new_file(&tmp.path.join("c.ass"), ass.as_bytes())?;
            vf.push_str(",ass=c.ass");
        }
        let black = format!("color=c=black:s={w}x{h}:r=10:d=1");
        let mut a = match &video {
            Some(v) if v.size.is_some() => args(&[&"-ss", &at, &"-i", &v.path]),
            _ if comments.is_some() => args(&[&"-f", &"lavfi", &"-i", &black]),
            Some(_) => bail!("このファイルには映像がありません（音声だけです）"),
            None => bail!("動画が開かれていません"),
        };
        a.extend(args(&[&"-vf", &vf]));
        a.extend(args(&jpeg));
        let mut cmd = ffmpeg(a);
        cmd.current_dir(&tmp.path);
        let data = run(cmd, None).await?;
        if data.is_empty() {
            bail!(
                "{} のコマを取り出せませんでした（動画の長さを超えていませんか）",
                fmt_time(t)
            );
        }
        Ok(data)
    }

    fn need_video(&self) -> Result<Arc<Video>> {
        self.video().context("動画が開かれていません（open_video で開くか、komenagare mcp を --video 動画ファイル 付きで起動してください）")
    }

    /// 範囲を切り出した動画（mp4。小さくして置く）
    #[allow(clippy::too_many_arguments)]
    pub async fn clip(
        &self,
        from: f64,
        to: f64,
        height: u32,
        audio: bool,
        comments: Option<Vec<Item>>,
        progress: &Progress,
    ) -> Result<PathBuf> {
        let v = self.need_video()?;
        let Some((_, src_h)) = v.size else {
            bail!("このファイルには映像がありません（音声は get_audio で取り出せます）");
        };
        make_dir(self.dir())?;
        let (w, h) = render::even_size(height.min(src_h.round() as u32).max(2), v.aspect());
        let out = std::path::absolute(self.dir())?.join(format!(
            "clip-{}-{}-{height}{}{}.mp4",
            (from * 100.0).round() as u64,
            (to * 100.0).round() as u64,
            if comments.is_some() { "-comments" } else { "" },
            if audio { "" } else { "-mute" }
        ));
        let tmp = PrivateTempDir::new()?;
        let mut vf = render::fit_filter(w, h);
        if let Some(items) = &comments {
            let ass = self.ass(items, w, h, from, Some(to));
            render::write_new_file(&tmp.path.join("c.ass"), ass.as_bytes())?;
            vf.push_str(",ass=c.ass");
        }
        let (ss, len) = (format!("{from:.3}"), format!("{:.3}", to - from));
        let mut a = args(&[
            &"-progress",
            &"pipe:2",
            &"-ss",
            &ss,
            &"-i",
            &v.path,
            &"-t",
            &len,
            &"-vf",
            &vf,
            &"-map",
            &"0:v:0",
            &"-c:v",
            &"libx264",
            &"-preset",
            &"veryfast",
            &"-crf",
            &"28",
            &"-pix_fmt",
            &"yuv420p",
            &"-movflags",
            &"+faststart",
        ]);
        a.extend(match audio {
            true => args(&[
                &"-map", &"0:a:0?", &"-c:a", &"aac", &"-b:a", &"64k", &"-ac", &"1",
            ]),
            false => args(&[&"-an"]),
        });
        a.push(out.clone().into());
        let mut cmd = ffmpeg(a);
        cmd.current_dir(&tmp.path);
        run(cmd, Some((progress, to - from))).await?;
        Ok(out)
    }

    /// 範囲の音声（mp3）
    pub async fn audio(&self, from: f64, to: f64) -> Result<PathBuf> {
        let v = self.need_video()?;
        if !v.audio {
            bail!("この動画には音声がありません");
        }
        make_dir(self.dir())?;
        let out = self.dir().join(format!(
            "audio-{}-{}.mp3",
            (from * 100.0).round() as u64,
            (to * 100.0).round() as u64
        ));
        let (ss, len) = (format!("{from:.3}"), format!("{:.3}", to - from));
        run(
            ffmpeg(args(&[
                &"-ss", &ss, &"-i", &v.path, &"-t", &len, &"-map", &"0:a:0", &"-vn", &"-ac", &"1",
                &"-ar", &"24000", &"-b:a", &"64k", &out,
            ])),
            None,
        )
        .await?;
        Ok(out)
    }

    /// 場面の切り替わり・音量・無音を調べる
    pub async fn analyze(&self, from: f64, to: Option<f64>, progress: &Progress) -> Result<Value> {
        let v = self.need_video()?;
        let len = to
            .or(v.duration)
            .map(|t| (t - from).max(0.1))
            .unwrap_or(3600.0);
        let (ss, t) = (format!("{from:.3}"), format!("{len:.3}"));
        let scenes = async {
            if v.size.is_none() {
                return Ok(vec![]);
            }
            // 基準はこちらで決めるので、scdet には変化の量（score）だけを出させる
            let vf = format!("fps={SCENE_FPS},scale=320:-2,scdet=threshold=100,metadata=mode=print:key=lavfi.scd.score:file=-");
            let out = run(
                ffmpeg(args(&[
                    &"-progress",
                    &"pipe:2",
                    &"-ss",
                    &ss,
                    &"-i",
                    &v.path,
                    &"-t",
                    &t,
                    &"-map",
                    &"0:v:0",
                    &"-an",
                    &"-vf",
                    &vf,
                    &"-f",
                    &"null",
                    &"-",
                ])),
                Some((progress, len)),
            )
            .await?;
            let scores = read_series(&String::from_utf8_lossy(&out), "scd.score=", from);
            anyhow::Ok(scene_changes(&scores))
        };
        let levels = async {
            if !v.audio {
                return Ok(vec![]);
            }
            // 1 秒あたり 16000 標本にそろえ、LOUDNESS_STEP 秒ごとの音量（RMS）を出す
            let af = format!(
                "aresample=16000,asetnsamples=n={}:p=0,astats=metadata=1:reset=1,ametadata=mode=print:key=lavfi.astats.Overall.RMS_level:file=-",
                (16000.0 * LOUDNESS_STEP) as u64
            );
            let out = run(
                ffmpeg(args(&[
                    &"-ss", &ss, &"-i", &v.path, &"-t", &t, &"-map", &"0:a:0", &"-vn", &"-af", &af,
                    &"-f", &"null", &"-",
                ])),
                None,
            )
            .await?;
            // 完全な無音は -inf
            let list = read_series(&String::from_utf8_lossy(&out), "RMS_level=", from);
            anyhow::Ok(
                list.into_iter()
                    .map(|(t, db)| (t, db.max(-100.0)))
                    .collect(),
            )
        };
        let (scenes, levels) = tokio::try_join!(scenes, levels)?;
        let mut r = v.describe();
        r["from"] = json!(from);
        r["to"] = json!(round2(from + len));
        r["scene_changes"] = scenes
            .iter()
            .map(|(t, s)| json!({ "t": t, "score": (s * 10.0).round() / 10.0 }))
            .collect();
        if v.audio {
            r["silences"] = json!(silences(&levels));
            r["loudest"] = json!(loudest(&levels));
            r["loudness_db"] = loudness(&levels);
        }
        Ok(r)
    }

    /// 文字起こし。字幕ファイル → 動画の横の字幕 → 動画の中の字幕 → whisper の順に、あるものを使う
    pub async fn transcript(&self, progress: &Progress) -> Result<(Vec<Cue>, String)> {
        let given = self.transcript.lock().unwrap().clone();
        if let Some(p) = given {
            return Ok((
                self.subtitles(&p, "0:s:0").await?,
                format!("字幕ファイル {}", p.display()),
            ));
        }
        let v = self.need_video()?;
        if let Some(p) = beside(&v.path) {
            let cues = self.subtitles(&p, "0:s:0").await?;
            return Ok((cues, format!("字幕ファイル {}", p.display())));
        }
        if let Ok(cues) = self.subtitles(&v.path, "0:s:0").await {
            if !cues.is_empty() {
                return Ok((cues, "動画の中の字幕".into()));
            }
        }
        let Some(model) = &self.opts.whisper_model else {
            bail!("文字起こしに使えるものがありません。次のどれかを用意してください: 動画と同じ名前の字幕ファイル（.srt / .vtt / .ass）を隣に置く、komenagare mcp に --transcript 字幕ファイル を付ける、whisper.cpp を入れて --whisper-model ggml-….bin を付ける。音は get_audio でも取り出せます");
        };
        if !v.audio {
            bail!("この動画には音声がありません");
        }
        let src = format!("whisper（{}）", file_name(model));
        // 同じ動画・同じモデルなら、前に作ったものを使う（置き場所を --media-dir で決めていれば、起動し直しても残る）
        let saved = self.dir().join(format!(
            "transcript-{}.srt",
            fingerprint(&v.path, model, &self.opts.whisper_lang)
        ));
        if let Ok(text) = std::fs::read_to_string(&saved) {
            return Ok((parse_srt(&text), src));
        }
        let srt = self.whisper(&v.path, model, progress).await?;
        make_dir(self.dir())?;
        std::fs::write(&saved, &srt)?;
        Ok((parse_srt(&srt), src))
    }

    async fn subtitles(&self, path: &Path, map: &str) -> Result<Vec<Cue>> {
        let out = run(
            ffmpeg(args(&[&"-i", &path, &"-map", &map, &"-f", &"srt", &"-"])),
            None,
        )
        .await
        .with_context(|| format!("{} の字幕を読めません", path.display()))?;
        Ok(parse_srt(&String::from_utf8_lossy(&out)))
    }

    async fn whisper(&self, video: &Path, model: &Path, progress: &Progress) -> Result<String> {
        let model = std::path::absolute(model)?;
        if !model.is_file() {
            bail!("whisper のモデルが見つかりません: {}", model.display());
        }
        let tmp = PrivateTempDir::new()?;
        let wav = tmp.path.join("audio.wav");
        run(
            ffmpeg(args(&[
                &"-i",
                &video,
                &"-map",
                &"0:a:0",
                &"-vn",
                &"-ac",
                &"1",
                &"-ar",
                &"16000",
                &"-c:a",
                &"pcm_s16le",
                &wav,
            ])),
            None,
        )
        .await?;
        let mut child = tokio::process::Command::new(&self.opts.whisper_cli)
            .arg("-m")
            .arg(&model)
            .arg("-f")
            .arg(&wav)
            .args(["-l", &self.opts.whisper_lang, "-osrt", "-pp", "-of"])
            .arg(tmp.path.join("out"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("whisper.cpp（{}）を動かせません。入れるか、--whisper-cli で場所を指定してください", self.opts.whisper_cli.display()))?;
        let mut last = String::new();
        if let Some(err) = child.stderr.take() {
            let mut lines = tokio::io::BufReader::new(err).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                // 「whisper_print_progress_callback: progress =  25%」
                if let Some(p) = l
                    .split_once("progress =")
                    .and_then(|(_, p)| p.trim().trim_end_matches('%').parse::<f64>().ok())
                {
                    progress.set(p / 100.0);
                } else if !l.trim().is_empty() {
                    last = l;
                }
            }
        }
        if !child.wait().await?.success() {
            bail!("文字起こしに失敗しました: {}", last.trim());
        }
        let bytes = std::fs::read(tmp.path.join("out.srt"))
            .with_context(|| format!("文字起こしの結果がありません: {}", last.trim()))?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// コメントを焼き込んだ動画を書き出す
    pub async fn export(
        &self,
        items: &[Item],
        from: Option<f64>,
        to: Option<f64>,
        height: Option<u32>,
        crf: u32,
        progress: &Progress,
    ) -> Result<PathBuf> {
        let v = self.need_video()?;
        let stem = v.path.file_stem().unwrap_or_default().to_string_lossy();
        let output = std::path::absolute(self.new_file(&format!("{stem}_comments"), "mp4")?)?;
        let opt = render::RenderOptions {
            video: v.path.clone(),
            output: output.clone(),
            height,
            wide: false,
            fps: None,
            start: from,
            end: to,
            crf,
            bitrate: None,
            font: self.opts.font.clone(),
            font_serif: self.opts.font_serif.clone(),
            font_scale: None,
        };
        let p = render::prepare(items, &opt, &["-nostdin", "-progress", "pipe:2"])?;
        let len = to.or(v.duration).unwrap_or(0.0) - from.unwrap_or(0.0);
        let r = run(p.cmd, Some((progress, len))).await;
        drop(p.tmp);
        if r.is_err() {
            let _ = std::fs::remove_file(&output);
        }
        r.map(|_| output)
    }
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// 動画と同じ名前の字幕ファイル（動画.srt、動画.ja.vtt など）
fn beside(video: &Path) -> Option<PathBuf> {
    let stem = video.file_stem()?.to_string_lossy().into_owned();
    let mut hits: Vec<PathBuf> = std::fs::read_dir(video.parent()?)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let name = file_name(p);
            let ext = p.extension().unwrap_or_default().to_string_lossy();
            name.strip_prefix(&stem).is_some_and(|r| r.starts_with('.'))
                && ["srt", "vtt", "ass", "ssa"].contains(&ext.to_lowercase().as_str())
        })
        .collect();
    hits.sort_by_key(|p| (file_name(p).len(), p.clone()));
    hits.into_iter().next()
}

/// 動画とモデルの見分け（名前・大きさ・更新時刻から）
fn fingerprint(video: &Path, model: &Path, lang: &str) -> String {
    use sha2::Digest;
    let meta = |p: &Path| {
        let m = std::fs::metadata(p).ok();
        let time = m
            .as_ref()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis());
        format!("{}|{:?}|{time:?}", p.display(), m.map(|m| m.len()))
    };
    let d = sha2::Sha256::digest(format!("{}|{}|{lang}", meta(video), meta(model)));
    d.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// metadata / ametadata の出力（「frame:0 pts:0 pts_time:0」と「キー=値」が交互）から、key の（時刻, 値）を読む
fn read_series(text: &str, key: &str, from: f64) -> Vec<(f64, f64)> {
    let mut t = 0.0;
    let mut out = vec![];
    for l in text.lines() {
        if let Some((_, p)) = l.split_once("pts_time:") {
            t = p.trim().parse().unwrap_or(t);
        } else if let Some((_, v)) = l.split_once(key) {
            if let Some(v) = v.trim().parse::<f64>().ok().filter(|v| !v.is_nan()) {
                out.push((round2(t + from), v));
            }
        }
    }
    out
}

/// 場面の切り替わり（時刻と変化の量）。前後のふだんの変化（中央値）よりはっきり大きく、前後 1 秒で一番大きいところ。
/// 多すぎれば、変化の大きいものから SCENES_MAX 個
fn scene_changes(scores: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let around = |i: usize, n: usize| &scores[i.saturating_sub(n)..scores.len().min(i + n + 1)];
    let mut out: Vec<(f64, f64)> = vec![];
    // 初めのコマは比べる相手が無い
    for (i, &(t, s)) in scores.iter().enumerate().skip(1) {
        if s < SCENE_MIN
            || around(i, SCENE_FPS)
                .iter()
                .any(|&(u, x)| x > s || (x == s && u < t))
        {
            continue;
        }
        let mut near: Vec<f64> = around(i, SCENE_NEAR).iter().map(|x| x.1).collect();
        near.sort_by(f64::total_cmp);
        if s >= near[near.len() / 2] * SCENE_TIMES {
            out.push((t, s));
        }
    }
    if out.len() > SCENES_MAX {
        out.sort_by(|a, b| b.1.total_cmp(&a.1));
        out.truncate(SCENES_MAX);
        out.sort_by(|a, b| a.0.total_cmp(&b.0));
    }
    out
}

/// 無音の範囲（1 秒以上）
fn silences(levels: &[(f64, f64)]) -> Vec<[f64; 2]> {
    let mut out: Vec<[f64; 2]> = vec![];
    let mut start = None;
    for &(t, db) in levels {
        match (db < SILENCE_DB, start) {
            (true, None) => start = Some(t),
            (false, Some(s)) => {
                out.push([s, t]);
                start = None;
            }
            _ => {}
        }
    }
    if let (Some(s), Some(&(t, _))) = (start, levels.last()) {
        out.push([s, round2(t + LOUDNESS_STEP)]);
    }
    out.retain(|[a, b]| b - a >= 1.0);
    out
}

/// 音が大きいところ（近いものはまとめて、大きい順に 10 か所）
fn loudest(levels: &[(f64, f64)]) -> Vec<Value> {
    let mut v: Vec<(f64, f64)> = levels
        .iter()
        .copied()
        .filter(|l| l.1 > SILENCE_DB)
        .collect();
    v.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.total_cmp(&b.0)));
    let mut out: Vec<(f64, f64)> = vec![];
    for l in v {
        if out.iter().all(|o| (o.0 - l.0).abs() > 3.0) {
            out.push(l);
        }
        if out.len() == 10 {
            break;
        }
    }
    out.iter()
        .map(|(t, db)| json!({ "t": t, "db": (db * 10.0).round() / 10.0 }))
        .collect()
}

/// 音量の移り変わり（多くても 120 個にまとめる。それぞれの範囲で一番大きい値）
fn loudness(levels: &[(f64, f64)]) -> Value {
    let n = levels.len().div_ceil(120).max(1);
    let db: Vec<i64> = levels
        .chunks(n)
        .map(|c| c.iter().fold(-100.0, |m: f64, l| m.max(l.1)).round() as i64)
        .collect();
    json!({ "every": n as f64 * LOUDNESS_STEP, "values": db })
}

/// SRT を読む（<i> や {\an8} のような飾りは除く）
pub fn parse_srt(text: &str) -> Vec<Cue> {
    let time = |s: &str| -> Option<f64> {
        crate::files::parse_time(&s.split_whitespace().next()?.replace(',', "."))
    };
    let text = text.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let mut out: Vec<Cue> = vec![];
    for line in text.lines() {
        if let Some((a, b)) = line.split_once("-->") {
            if let (Some(from), Some(to)) = (time(a), time(b)) {
                // 1つ前の本文に入った通し番号の行を外す
                if let Some(c) = out.last_mut() {
                    let body = c.text.trim_end().to_string();
                    let (head, last) = body.rsplit_once('\n').unwrap_or(("", &body));
                    if last.trim().parse::<u64>().is_ok() {
                        c.text = head.to_string();
                    }
                }
                out.push(Cue {
                    from,
                    to,
                    text: String::new(),
                });
                continue;
            }
        }
        if let Some(c) = out.last_mut() {
            c.text.push_str(line);
            c.text.push('\n');
        }
    }
    for c in &mut out {
        c.text = strip_marks(&c.text).trim().to_string();
    }
    out.retain(|c| !c.text.is_empty());
    out
}

/// 字幕の飾り（<…> と {\…}）を除く
fn strip_marks(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find(['<', '{']) {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let (tag, close) = if let Some(r) = rest.strip_prefix('<') {
            let name = r.starts_with(|c: char| c.is_ascii_alphabetic() || c == '/');
            (name, '>')
        } else {
            (rest.starts_with("{\\"), '}')
        };
        match rest.find(close).filter(|_| tag) {
            Some(e) => rest = &rest[e + 1..],
            None => {
                out.push_str(&rest[..1]);
                rest = &rest[1..];
            }
        }
    }
    out + rest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_srt() {
        let c = parse_srt("\u{feff}1\r\n00:00:01,500 --> 00:00:03,000\r\n<i>こんにちは</i>\r\n二行目\r\n\r\n2\n00:01:00,000 --> 00:01:02,250 X1:0\n{\\an8}a < b {c}\n\n3\n00:02:00,000 --> 00:02:01,000\n\n");
        assert_eq!(
            c,
            [
                Cue {
                    from: 1.5,
                    to: 3.0,
                    text: "こんにちは\n二行目".into()
                },
                Cue {
                    from: 60.0,
                    to: 62.25,
                    text: "a < b {c}".into()
                }
            ]
        );
        assert!(parse_srt("").is_empty());
    }

    /// 変化が小さい動画（暗い会場の中のスクリーンなど）でも、ふだんより目立つところを場面の切り替わりとする
    #[test]
    fn finds_scene_changes_by_contrast() {
        // 0.1 秒ごと、base の変化が続く中に、ところどころ大きな変化がある
        let series = |base: f64, peaks: &[(usize, f64)]| -> Vec<(f64, f64)> {
            (0..600)
                .map(|i| {
                    let wobble = base * (1.0 + (i % 7) as f64 / 10.0);
                    let peak = peaks.iter().find(|p| p.0 == i).map(|p| p.1);
                    (i as f64 / 10.0, peak.unwrap_or(wobble))
                })
                .collect()
        };
        let at = |v: Vec<(f64, f64)>| -> Vec<f64> { v.iter().map(|x| x.0).collect() };
        // 静かな動画の小さな変化。すぐ隣の少し小さい変化は、同じ切り替わりとして1つにまとめる
        let quiet = series(
            0.05,
            &[(0, 9.0), (100, 0.9), (300, 5.7), (304, 2.0), (450, 0.4)],
        );
        assert_eq!(at(scene_changes(&quiet)), [10.0, 30.0]);
        // ずっと動いている動画では、同じ大きさの変化は目立たない
        let busy = series(3.0, &[(100, 5.7), (300, 60.0)]);
        assert_eq!(at(scene_changes(&busy)), [30.0]);
        assert!(scene_changes(&[]).is_empty() && scene_changes(&quiet[..1]).is_empty());
        let many: Vec<(f64, f64)> = (0..9000)
            .map(|i| {
                (
                    i as f64 / 10.0,
                    if i % 30 == 15 { 1.0 + i as f64 } else { 0.01 },
                )
            })
            .collect();
        let v = scene_changes(&many);
        assert!(v.len() == SCENES_MAX && v.windows(2).all(|w| w[0].0 < w[1].0));
        assert!(v[0].0 > 200.0, "大きいものを残す: {:?}", v[0]);
    }

    #[test]
    fn finds_silence_and_peaks() {
        let text = "frame:0    pts:0       pts_time:0\nlavfi.astats.Overall.RMS_level=-20.5\nframe:1    pts:8000    pts_time:0.5\nlavfi.astats.Overall.RMS_level=-inf\nframe:2 pts:16000 pts_time:1\nlavfi.astats.Overall.RMS_level=-70\nframe:3 pts:24000 pts_time:1.5\nlavfi.astats.Overall.RMS_level=-10\n";
        let l: Vec<(f64, f64)> = read_series(text, "RMS_level=", 10.0)
            .into_iter()
            .map(|(t, db)| (t, db.max(-100.0)))
            .collect();
        assert_eq!(
            l,
            [(10.0, -20.5), (10.5, -100.0), (11.0, -70.0), (11.5, -10.0)]
        );
        assert_eq!(silences(&l), [[10.5, 11.5]]);
        assert_eq!(loudest(&l), [json!({ "t": 11.5, "db": -10.0 })]);
        assert_eq!(
            loudness(&l),
            json!({ "every": 0.5, "values": [-21, -100, -70, -10] })
        );
        assert!(silences(&[]).is_empty());
    }

    /// 文字起こし: whisper.cpp に渡すもの・進み具合・結果の控え（whisper-cli の代わりに、引数を書き残すだけのものを使う）
    #[cfg(unix)]
    #[tokio::test]
    async fn transcribes_with_whisper_once() {
        use std::os::unix::fs::PermissionsExt;
        let has = std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !has {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let p = |n: &str| tmp.path().join(n);
        std::fs::write(p("model.bin"), "x").unwrap();
        std::fs::write(
            p("whisper-cli"),
            "#!/bin/sh\necho \"$@\" >> \"$(dirname \"$0\")/calls\"\nwhile [ $# -gt 0 ]; do [ \"$1\" = -of ] && out=$2; [ \"$1\" = -f ] && wav=$2; shift; done\n[ -s \"$wav\" ] || exit 1\necho 'whisper_print_progress_callback: progress =  50%' >&2\nprintf '1\\n00:00:00,000 --> 00:00:01,000\\n hello\\n' > \"$out.srt\"\n",
        )
        .unwrap();
        std::fs::set_permissions(p("whisper-cli"), PermissionsExt::from_mode(0o755)).unwrap();
        let wav = args(&[&"-f", &"lavfi", &"-i", &"sine=440:d=1", &p("a.wav")]);
        assert!(ffmpeg(wav).status().unwrap().success());
        let media = |cli: &str| {
            let opts = Options {
                dir: Some(p("out")),
                whisper_model: Some(p("model.bin")),
                whisper_lang: "ja".into(),
                whisper_cli: p(cli),
                ..Default::default()
            };
            Media::new(opts, Some(Video::open(&p("a.wav")).unwrap()))
        };
        let go = |cli: &'static str| {
            let m = media(cli);
            async move {
                super::super::jobs::Jobs::default()
                    .run(
                        "k",
                        false,
                        std::time::Duration::from_secs(20),
                        &super::super::jobs::Reporter::none(),
                        "",
                        &|_| {},
                        |p| async move { Ok(json!(m.transcript(&p).await?.0[0].text)) },
                    )
                    .await
            }
        };
        assert!(go("none").await.unwrap_err().contains("--whisper-cli"));
        assert_eq!(go("whisper-cli").await, Ok(Ok(json!("hello"))));
        // 2回目は、控えておいたものを使う
        assert_eq!(go("whisper-cli").await, Ok(Ok(json!("hello"))));
        let calls = std::fs::read_to_string(p("calls")).unwrap();
        assert_eq!(calls.lines().count(), 1);
        assert!(calls.contains("-l ja -osrt -pp -of"), "{calls}");
    }

    #[test]
    fn progress_lines() {
        assert!(is_progress_line("out_time_us=123") && is_progress_line("speed= 2.3x"));
        assert!(!is_progress_line("[mov @ 0x1] a=b") && !is_progress_line("No such file"));
    }
}
