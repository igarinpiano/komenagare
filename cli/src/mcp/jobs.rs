// SPDX-FileCopyrightText: 2026 Igarin
// SPDX-License-Identifier: Apache-2.0
//! 時間のかかる道具（書き出し・動画の解析・文字起こし）を、1回の呼び出しの時間を超えて続ける。
//!
//! MCP のクライアントは 1 分ほどで見切ることが多いので、終わらなければ「まだ途中」と返し、同じ引数で
//! もう一度呼ばれたら続きを待つ。待っている呼び出しが取り消されたら（ほかに待つ人がいなければ）仕事も止める。

use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

/// 進み具合を MCP のクライアントに知らせる（notifications/progress。クライアントが求めたときだけ）
pub struct Reporter {
    to: Option<(mpsc::UnboundedSender<Value>, Value)>,
    last: Mutex<f64>,
}

impl Reporter {
    pub fn none() -> Reporter {
        Reporter {
            to: None,
            last: Mutex::new(-1.0),
        }
    }
    /// 要求の params（_meta.progressToken があれば知らせる）
    pub fn new(params: &Value, out: &mpsc::UnboundedSender<Value>) -> Reporter {
        let token = &params["_meta"]["progressToken"];
        Reporter {
            to: (token.is_string() || token.is_number()).then(|| (out.clone(), token.clone())),
            ..Reporter::none()
        }
    }
    pub fn wanted(&self) -> bool {
        self.to.is_some()
    }
    /// 進み具合（total のうち done）。値は増えるときだけ送る（MCP の決まり）
    pub fn report(&self, done: f64, total: f64, message: &str) {
        let Some((out, token)) = &self.to else { return };
        let mut last = self.last.lock().unwrap();
        if done <= *last {
            return;
        }
        *last = done;
        let _ = out.send(json!({ "jsonrpc": "2.0", "method": "notifications/progress",
            "params": { "progressToken": token, "progress": done, "total": total, "message": message } }));
    }
}

/// 仕事の側から進み具合（0〜1）を書く
#[derive(Clone)]
pub struct Progress(watch::Sender<State>);

impl Progress {
    pub fn set(&self, ratio: f64) {
        let r = ratio.clamp(0.0, 1.0);
        self.0.send_if_modified(|s| {
            let changed = r > s.ratio;
            s.ratio = s.ratio.max(r);
            changed
        });
    }
}

#[derive(Default)]
struct State {
    ratio: f64,
    done: Option<Result<Value, String>>,
}

struct Job {
    rx: watch::Receiver<State>,
    abort: tokio::task::AbortHandle,
    waiters: Arc<AtomicUsize>,
}

#[derive(Default)]
pub struct Jobs(Mutex<HashMap<String, Job>>);

/// 待っている間に取り消されたら、仕事を止めるための番人
struct Waiting<'a> {
    jobs: &'a Jobs,
    key: &'a str,
    waiters: Arc<AtomicUsize>,
    finished: bool,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let left = self.waiters.fetch_sub(1, Ordering::SeqCst) - 1;
        if !self.finished && left == 0 {
            if let Some(j) = self.jobs.0.lock().unwrap().remove(self.key) {
                j.abort.abort();
            }
        }
    }
}

impl Jobs {
    /// key の仕事を（無ければ始めて）limit まで待つ。終わらなければ Ok(Err(進み具合))。
    /// keep なら、うまくいった結果を覚えておいて次からすぐ返す。tick には進み具合（0〜1）を、1% 進むごとに渡す
    #[allow(clippy::too_many_arguments)]
    pub async fn run<F, Fut>(
        &self,
        key: &str,
        keep: bool,
        limit: Duration,
        report: &Reporter,
        what: &str,
        tick: &(dyn Fn(f64) + Sync),
        start: F,
    ) -> Result<Result<Value, f64>, String>
    where
        F: FnOnce(Progress) -> Fut,
        Fut: Future<Output = anyhow::Result<Value>> + Send + 'static,
    {
        let (mut rx, waiters) = {
            let mut jobs = self.0.lock().unwrap();
            let job = jobs.entry(key.to_string()).or_insert_with(|| {
                let (tx, rx) = watch::channel(State::default());
                let work = start(Progress(tx.clone()));
                let task = tokio::spawn(async move {
                    let r = work.await.map_err(|e| format!("{e:#}"));
                    tx.send_modify(|s| s.done = Some(r));
                });
                Job {
                    rx,
                    abort: task.abort_handle(),
                    waiters: Arc::default(),
                }
            });
            job.waiters.fetch_add(1, Ordering::SeqCst);
            (job.rx.clone(), job.waiters.clone())
        };
        let mut waiting = Waiting {
            jobs: self,
            key,
            waiters,
            finished: false,
        };
        let deadline = tokio::time::Instant::now() + limit;
        let mut told = -1.0;
        loop {
            let (ratio, done) = {
                let s = rx.borrow_and_update();
                (s.ratio, s.done.clone())
            };
            if let Some(r) = done {
                waiting.finished = true;
                if !keep || r.is_err() {
                    self.0.lock().unwrap().remove(key);
                }
                return r.map(Ok);
            }
            if ratio >= told + 0.01 {
                told = ratio;
                tick(ratio);
            }
            report.report(
                ratio * 100.0,
                100.0,
                &format!("{what}（{:.0}%）", ratio * 100.0),
            );
            match tokio::time::timeout_at(deadline, rx.changed()).await {
                Ok(Ok(())) => {}
                // 仕事が結果を残さずに終わった（落ちた）
                Ok(Err(_)) => {
                    waiting.finished = true;
                    self.0.lock().unwrap().remove(key);
                    return Err(format!("{what}が途中で終わりました"));
                }
                Err(_) => {
                    waiting.finished = true;
                    return Ok(Err(ratio));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn long_jobs_continue_across_calls() {
        let jobs = Jobs::default();
        let starts = Arc::new(AtomicUsize::new(0));
        let call = |limit: u64, keep: bool| {
            let starts = starts.clone();
            let jobs = &jobs;
            async move {
                jobs.run(
                    "k",
                    keep,
                    Duration::from_millis(limit),
                    &Reporter::none(),
                    "仕事",
                    &|_| {},
                    |p| async move {
                        starts.fetch_add(1, Ordering::SeqCst);
                        p.set(0.5);
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        Ok(json!("できた"))
                    },
                )
                .await
            }
        };
        assert_eq!(call(50, false).await, Ok(Err(0.5)));
        assert_eq!(call(5000, false).await, Ok(Ok(json!("できた"))));
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        // 覚えておかない仕事は、次は新しく始める。覚えておくものはすぐ返す
        assert_eq!(call(5000, true).await, Ok(Ok(json!("できた"))));
        assert_eq!(call(0, true).await, Ok(Ok(json!("できた"))));
        assert_eq!(starts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn cancelled_jobs_stop() {
        let jobs = Jobs::default();
        let alive = Arc::new(());
        let held = alive.clone();
        let quiet = Reporter::none();
        let wait = jobs.run(
            "k",
            false,
            Duration::from_secs(60),
            &quiet,
            "仕事",
            &|_| {},
            |_| async move {
                let _held = held;
                std::future::pending::<()>().await;
                Ok(Value::Null)
            },
        );
        assert!(tokio::time::timeout(Duration::from_millis(50), wait)
            .await
            .is_err());
        assert!(jobs.0.lock().unwrap().is_empty());
        for _ in 0..100 {
            if Arc::strong_count(&alive) == 1 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("仕事が止まりません");
    }

    #[test]
    fn progress_only_increases() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let r = Reporter::new(&json!({ "_meta": { "progressToken": 3 } }), &tx);
        r.report(1.0, 2.0, "a");
        r.report(1.0, 2.0, "b");
        r.report(2.0, 2.0, "c");
        assert_eq!(rx.try_recv().unwrap()["params"]["progress"], json!(1.0));
        assert_eq!(rx.try_recv().unwrap()["params"]["message"], json!("c"));
        assert!(rx.try_recv().is_err());
        assert!(!Reporter::new(&json!({}), &tx).wanted());
    }
}
