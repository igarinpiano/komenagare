// SPDX-FileCopyrightText: 2026 Igarin
// SPDX-License-Identifier: Apache-2.0
//! 場面の切り替わりを見つける（`analyze_video` の scene_changes）。ffmpeg から小さな白黒のコマを順に受け取る。
//!
//! 画面全体の変化の量だけでは、暗い会場の中のスクリーンに文字が出たような小さな変化を、手ぶれや人の動きと
//! 見分けられない。次の 2 つで見る:
//!   - 落ち着いた変化: 前後それぞれ WIN コマを画素ごとに比べて、変わってそのまま落ち着いた画素の割合（面積）。
//!     手ぶれ・ズームは、前の画をずらして・拡大して重ねて打ち消す。人やカメラの動きは、画素ごとに変わる瞬間が
//!     ずれるので、ほとんどの画素が同時に変わったものだけを取る
//!   - カット: 隣のコマとの差（少しの動きでは増えない測り方）が、1 コマだけ跳ねたところ
//!
//! 値は、性質の違う動画 12 本（講演・手持ち撮影・予告編など。127 か所）で決めて、別の 6 本で確かめた。

use std::collections::VecDeque;

/// 受け取るコマの大きさと、1 秒あたりの数
pub const W: usize = 160;
pub const H: usize = 90;
pub const FPS: usize = 10;
const N: usize = W * H;
/// 前後の窓の長さと、間（切り替わりの効果の分）のコマ数
const WIN: usize = 4;
const GAP: usize = 3;
/// 山は、前後このコマ数の中で一番大きいところ
const PEAK: usize = 4;
/// 覚えておくコマの数（山だと分かるのは PEAK コマあと）
const KEEP: usize = 2 * WIN + GAP + PEAK;
/// 変わったとみなす明るさの差の下限と、窓の中のばらつきの何倍か
const DIFF_MIN: f32 = 8.0;
const DIFF_TIMES: f32 = 3.0;
const NOISE: f32 = 1.5;
/// 重ねて確かめる・山として見る面積の下限
const LOOK_MIN: f32 = 0.003;
const PEAK_MIN: f32 = 0.002;
/// 切り替わりとみなす面積の下限（よく動いている場面では大きめに）
const AREA_MIN: f32 = 0.01;
const AREA_BUSY: f32 = 0.05;
/// 同時に変わった画素の割合: 1 コマの中 / 隣り合う 2 コマの中 / よく動いている場面（1 コマの中）
const SYNC: f32 = 0.7;
const SYNC_PAIR: f32 = 0.92;
const SYNC_BUSY: f32 = 0.8;
/// よく動いている場面（隣のコマとの差のふだんの値）
const BUSY: f32 = 2.0;
/// 同じくらいの変化（SAME_LIKE 倍まで）が前後 SAME_SPAN 秒に SAME_MAX 以上あれば、流れるチャットのようなものなので取らない
const SAME_MAX: usize = 5;
const SAME_SPAN: f64 = 10.0;
const SAME_LIKE: f32 = 1.6;
/// カットとみなす差の下限と、近くのコマの何倍か
const CUT_MIN: f32 = 6.0;
const CUT_TIMES: f32 = 2.5;
/// 近い切り替わりを1つにまとめる間隔（秒。カットの近く / ほか）
const NEAR_CUT: f64 = 0.8;
const NEAR: f64 = 0.5;
/// カットを見るときの縮め方と、縮めた大きさ
const Q: usize = 4;
const QW: usize = W / Q;
const QH: usize = H / Q;

/// 場面の切り替わり。area は変わった画面の割合（0〜1）
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Scene {
    pub t: f64,
    pub area: f32,
}

/// 落ち着いた変化の山
struct Peak {
    at: usize,
    area: f32,
    sync: f32,
    pair: f32,
}

/// 画の重ね方（拡大と、ずれ）
#[derive(Clone, Copy, PartialEq)]
struct Move {
    s: f32,
    dx: f32,
    dy: f32,
}
const STILL: Move = Move {
    s: 1.0,
    dx: 0.0,
    dy: 0.0,
};

/// 窓の中の、画素ごとの平均とばらつき
struct Window {
    mean: Vec<f32>,
    sd: Vec<f32>,
}

#[derive(Default)]
pub struct Detector {
    /// 1 コマに満たない端数
    rest: Vec<u8>,
    frames: VecDeque<Vec<f32>>,
    /// 受け取ったコマの数
    n: usize,
    /// 隣のコマとの差の平均 / 少しの動きでは増えない差
    diff: Vec<f32>,
    jump: Vec<f32>,
    small: Vec<f32>,
    /// 変わった面積（ずらさない / 少しずらして重ねたあと）
    raw: Vec<f32>,
    area: Vec<f32>,
    peaks: Vec<Peak>,
}

impl Detector {
    /// コマの続き（白黒 8 ビット・W×H）
    pub fn push(&mut self, bytes: &[u8]) {
        self.rest.extend_from_slice(bytes);
        let rest = std::mem::take(&mut self.rest);
        let (whole, left) = rest.split_at(rest.len() / N * N);
        for f in whole.chunks(N) {
            self.frame(f.iter().map(|&b| b as f32).collect());
        }
        self.rest = left.to_vec();
    }

    fn frame(&mut self, f: Vec<f32>) {
        let small = shrink(&f);
        let (diff, jump) = match self.frames.back() {
            Some(p) => (
                p.iter().zip(&f).map(|(a, b)| (a - b).abs()).sum::<f32>() / N as f32,
                jump(&self.small, &small),
            ),
            None => (0.0, 0.0),
        };
        self.diff.push(diff);
        self.jump.push(jump);
        self.small = small;
        self.frames.push_back(f);
        if self.frames.len() > KEEP {
            self.frames.pop_front();
        }
        self.n += 1;
        self.raw.push(0.0);
        self.area.push(0.0);
        // 後ろの窓がそろったコマ
        if self.n >= 2 * WIN + GAP {
            let t = self.n - WIN;
            let (p, q) = self.windows(t);
            let mut a = changed(&p, &q, STILL);
            self.raw[t] = a;
            if a > LOOK_MIN {
                let (x, y) = (blur(&p.mean), blur(&q.mean));
                let steps = [(2.0, 0.0), (1.0, 0.0), (1.0, 0.01), (0.5, 0.0)];
                let (_, m) = refine(&x, &y, STILL, &steps);
                a = a.min(changed(&p, &q, m));
            }
            self.area[t] = a;
            if t >= PEAK {
                self.peak(t - PEAK);
            }
        }
    }

    /// i 番目のコマ（覚えている中から）
    fn at(&self, i: usize) -> &Vec<f32> {
        &self.frames[i + self.frames.len() - self.n]
    }

    /// t から始まる窓と、間を空けたその前の窓
    fn windows(&self, t: usize) -> (Window, Window) {
        let w = |from: usize| Window::new((from..from + WIN).map(|i| self.at(i)));
        (w(t + 1 - GAP - WIN), w(t))
    }

    /// t が山なら、カメラの動きを打ち消した面積と、同時に変わった割合を測る
    fn peak(&mut self, t: usize) {
        let s = self.area[t];
        let end = (t + PEAK + 1).min(self.area.len());
        let around = t.saturating_sub(PEAK)..end;
        if s <= PEAK_MIN || t < GAP + WIN {
            return;
        }
        if around.into_iter().any(|u| {
            let x = self.area[u];
            u != t && (x > s || (x == s && u < t))
        }) {
            return;
        }
        let (p, q) = self.windows(t);
        let (x, y) = (blur(&p.mean), blur(&q.mean));
        let e0 = error::<W, H>(&x, &y, STILL, 2);
        // 大きなずれ・拡大は、縮めた画でおおまかに探してから詰める
        let (xs, ys) = (shrink(&x), shrink(&y));
        let mut best = (f32::MAX, STILL);
        for s in [0.8, 0.87, 0.94, 1.0, 1.07, 1.15, 1.25] {
            for dx in -15..=15 {
                for dy in -6..=6 {
                    let (dx, dy) = (dx as f32, dy as f32);
                    let m = Move { s, dx, dy };
                    let e = error::<QW, QH>(&xs, &ys, m, 1);
                    if e < best.0 {
                        best = (e, m);
                    }
                }
            }
        }
        let far = Move {
            s: best.1.s,
            dx: best.1.dx * Q as f32,
            dy: best.1.dy * Q as f32,
        };
        let far = refine(
            &x,
            &y,
            far,
            &[(3.0, 0.03), (2.0, 0.02), (1.0, 0.01), (1.0, 0.01)],
        );
        let near = refine(&x, &y, STILL, &[(2.0, 0.02), (1.0, 0.01), (1.0, 0.01)]);
        let (e, m) = if far.0 < near.0 { far } else { near };
        // ほとんど良くならないなら、動かさない
        let (e, m) = if e > e0 * 0.93 { (e0, STILL) } else { (e, m) };
        let mut area = changed(&p, &q, m);
        if e < 0.6 * (e0 + 0.01) {
            area = area.min(s);
        }
        let (sync, pair) = self.sync(t, &p, &q);
        self.peaks.push(Peak {
            at: t,
            area,
            sync,
            pair,
        });
    }

    /// 変わった画素が、同じ瞬間に変わったか。画素ごとに、前後の中間の明るさを横切ったコマを数える。
    /// 一番多いコマの割合と、隣り合う 2 コマの割合
    fn sync(&self, t: usize, p: &Window, q: &Window) -> (f32, f32) {
        let mut n = [0usize; GAP + 1];
        let f: Vec<&Vec<f32>> = (0..=GAP).map(|k| self.at(t - GAP + k)).collect();
        for i in 0..N {
            if differs(p, q, i, i) {
                let (d, mid) = (q.mean[i] - p.mean[i], (p.mean[i] + q.mean[i]) / 2.0);
                let k = (0..GAP).find(|&k| (f[k][i] - mid) * d > 0.0);
                n[k.unwrap_or(GAP)] += 1;
            }
        }
        let all = n.iter().sum::<usize>().max(1) as f32;
        let one = n.iter().max().copied().unwrap_or(0);
        let two = n.windows(2).map(|w| w[0] + w[1]).max().unwrap_or(0);
        (one as f32 / all, two as f32 / all)
    }

    /// 切り替わりを、時刻の順に
    pub fn finish(mut self) -> Vec<Scene> {
        // 終わり際は、後ろの窓がそろわないコマを変化なしとして見る
        if self.n >= 2 * WIN + GAP {
            for t in self.n - WIN - PEAK + 1..=self.n - WIN {
                self.peak(t);
            }
        }
        let sec = |i: usize| i as f64 / FPS as f64;
        let ok: Vec<&Peak> = self
            .peaks
            .iter()
            .filter(|c| {
                if self.usual(c.at) <= BUSY {
                    c.area >= AREA_MIN && (c.sync >= SYNC || c.pair >= SYNC_PAIR)
                } else {
                    c.area >= AREA_BUSY && c.sync >= SYNC_BUSY
                }
            })
            .collect();
        let mut soft: Vec<&Peak> = ok
            .iter()
            .filter(|c| {
                let same = ok.iter().filter(|x| {
                    let r = x.area / c.area;
                    x.at != c.at
                        && (sec(x.at) - sec(c.at)).abs() <= SAME_SPAN
                        && (1.0 / SAME_LIKE..=SAME_LIKE).contains(&r)
                });
                same.count() < SAME_MAX
            })
            .copied()
            .collect();
        soft.sort_by(|a, b| b.area.total_cmp(&a.area));
        let mut cuts: Vec<usize> = (2..self.n.saturating_sub(1))
            .filter(|&t| self.is_cut(t))
            .collect();
        cuts.sort_by(|&a, &b| self.jump[b].total_cmp(&self.jump[a]));

        let mut out: Vec<(Scene, bool)> = vec![];
        let mut add = |t: f64, area: f32, cut: bool| {
            let far =
                |(x, c): &(Scene, bool)| (x.t - t).abs() >= if *c { NEAR_CUT } else { NEAR } - 1e-9;
            if out.iter().all(far) {
                out.push((Scene { t, area }, cut));
            }
        };
        for t in cuts {
            // 面積は、カットをまたぐ窓で測ったもの
            let near = &self.raw[t..(t + GAP + 1).min(self.n)];
            add(sec(t), near.iter().copied().fold(0.0, f32::max), true);
        }
        for c in soft {
            add(sec(c.at), c.area, false);
        }
        let mut out: Vec<Scene> = out.into_iter().map(|x| x.0).collect();
        out.sort_by(|a, b| a.t.total_cmp(&b.t));
        out
    }

    /// 隣のコマとの差の、その前後のふだんの値（切り替わりそのものは除く）
    fn usual(&self, t: usize) -> f32 {
        let part = |a: usize, b: usize| {
            let b = b.min(self.n);
            &self.diff[a.min(b)..b]
        };
        let before = part(t.saturating_sub(14).max(1), t.saturating_sub(5).max(1));
        let mut v = [before, part(t + 3, t + 12)].concat();
        v.sort_by(f32::total_cmp);
        match v.len() {
            0 => 0.0,
            n if n % 2 == 1 => v[n / 2],
            n => (v[n / 2 - 1] + v[n / 2]) / 2.0,
        }
    }

    /// 1 コマだけ跳ねたか（近くにもう1つカットがあってもよい）
    fn is_cut(&self, t: usize) -> bool {
        let mut near: Vec<f32> = (t.saturating_sub(3).max(1)..(t + 4).min(self.n))
            .filter(|&u| u != t)
            .map(|u| self.jump[u])
            .collect();
        near.sort_by(f32::total_cmp);
        let n = near.len();
        let usual = near[if n > 4 { n - 2 } else { n - 1 }];
        self.jump[t] >= CUT_MIN && self.jump[t] >= CUT_TIMES * (usual + 0.5)
    }
}

impl Window {
    fn new<'a>(frames: impl Iterator<Item = &'a Vec<f32>>) -> Window {
        let (mut mean, mut sd) = (vec![0f32; N], vec![0f32; N]);
        for f in frames {
            for ((m, s), v) in mean.iter_mut().zip(&mut sd).zip(f) {
                *m += v;
                *s += v * v;
            }
        }
        for (m, s) in mean.iter_mut().zip(&mut sd) {
            *m /= WIN as f32;
            *s = (*s / WIN as f32 - *m * *m).max(0.0).sqrt();
        }
        Window { mean, sd }
    }
}

/// p の i 番目と q の j 番目の画素が、ばらつきよりはっきり違うか
fn differs(p: &Window, q: &Window, i: usize, j: usize) -> bool {
    let d = (p.mean[i] - q.mean[j]).abs();
    d > DIFF_MIN && d > DIFF_TIMES * (NOISE + p.sd[i] + q.sd[j])
}

/// (x, y) の周り 3×3 の番号
fn around(x: usize, y: usize, w: usize, h: usize) -> impl Iterator<Item = usize> {
    (y.saturating_sub(1)..=(y + 1).min(h - 1))
        .flat_map(move |v| (x.saturating_sub(1)..=(x + 1).min(w - 1)).map(move |u| v * w + u))
}

fn range(a: &[f32], x: usize, y: usize, w: usize, h: usize) -> (f32, f32) {
    around(x, y, w, h).fold((f32::MAX, f32::MIN), |(lo, hi), i| {
        (lo.min(a[i]), hi.max(a[i]))
    })
}

fn blur(a: &[f32]) -> Vec<f32> {
    let mut o = Vec::with_capacity(N);
    for y in 0..H {
        for x in 0..W {
            let (s, n) = around(x, y, W, H).fold((0.0, 0.0), |(s, n), i| (s + a[i], n + 1.0));
            o.push(s / n);
        }
    }
    o
}

/// 縦横を 1/Q に縮める
fn shrink(a: &[f32]) -> Vec<f32> {
    let mut o = vec![0f32; QW * QH];
    for (y, row) in a.chunks(W).take(QH * Q).enumerate() {
        for (x, v) in row.iter().enumerate() {
            o[y / Q * QW + x / Q] += v / (Q * Q) as f32;
        }
    }
    o
}

/// 前のコマの周り 3×3 の明るさの幅に収まらない分の平均（少し動いただけでは増えない）
fn jump(p: &[f32], q: &[f32]) -> f32 {
    let mut s = 0.0;
    for y in 0..QH {
        for x in 0..QW {
            let (lo, hi) = range(p, x, y, QW, QH);
            let v = q[y * QW + x];
            s += (lo - v).max(v - hi).max(0.0);
        }
    }
    s / (QW * QH) as f32
}

/// 前の画を m で動かしたとき、(x, y) に来る画素
fn source(m: Move, x: usize, y: usize, w: usize, h: usize) -> Option<(usize, usize)> {
    let (cx, cy) = (w as f32 / 2.0, h as f32 / 2.0);
    let sx = ((x as f32 - cx - m.dx) / m.s + cx).round();
    let sy = ((y as f32 - cy - m.dy) / m.s + cy).round();
    (sx >= 0.0 && sy >= 0.0 && sx < w as f32 && sy < h as f32).then_some((sx as usize, sy as usize))
}

/// 重ねたときの違いの平均（step 画素おき）。重なりが半分に満たなければ使わない
fn error<const A: usize, const B: usize>(p: &[f32], q: &[f32], m: Move, step: usize) -> f32 {
    // 縦と横は別々に決まるので、先に求めておく
    let xs: Vec<(usize, usize)> = (0..A)
        .step_by(step)
        .filter_map(|x| source(m, x, B / 2, A, B).map(|s| (x, s.0)))
        .collect();
    let (mut e, mut n) = (0f32, 0usize);
    for y in (0..B).step_by(step) {
        let sy = ((y as f32 - B as f32 / 2.0 - m.dy) / m.s + B as f32 / 2.0).round();
        if sy < 0.0 || sy >= B as f32 {
            continue;
        }
        let (a, b) = (&p[sy as usize * A..][..A], &q[y * A..][..A]);
        e += xs.iter().map(|&(x, s)| (a[s] - b[x]).abs()).sum::<f32>();
        n += xs.len();
    }
    if n * step * step * 20 < A * B * 9 {
        f32::MAX
    } else {
        e / n as f32
    }
}

/// 重ね方を少しずつ詰める。steps は（ずれ, 拡大）の刻み
fn refine(p: &[f32], q: &[f32], from: Move, steps: &[(f32, f32)]) -> (f32, Move) {
    let mut best = (error::<W, H>(p, q, from, 2), from);
    for &(d, z) in steps {
        let c = best.1;
        let zooms: &[f32] = if z == 0.0 { &[0.0] } else { &[-1.0, 0.0, 1.0] };
        for k in zooms {
            for i in [-d, 0.0, d] {
                for j in [-d, 0.0, d] {
                    let m = Move {
                        s: c.s + k * z,
                        dx: c.dx + i,
                        dy: c.dy + j,
                    };
                    let e = error::<W, H>(p, q, m, 2);
                    if e < best.0 - 1e-4 {
                        best = (e, m);
                    }
                }
            }
        }
    }
    best
}

/// 変わった画素の割合。1 画素に満たないずれで縁に出る違いは数えない（周り 3×3 の明るさの幅に入ればよい）
fn changed(p: &Window, q: &Window, m: Move) -> f32 {
    let (mut n, mut all) = (0usize, 0usize);
    for y in 0..H {
        for x in 0..W {
            let Some((sx, sy)) = source(m, x, y, W, H) else {
                continue;
            };
            all += 1;
            let j = y * W + x;
            if differs(p, q, sy * W + sx, j) {
                let (lo, hi) = range(&p.mean, sx, sy, W, H);
                let v = q.mean[j];
                n += (v < lo - DIFF_MIN / 2.0 || v > hi + DIFF_MIN / 2.0) as usize;
            }
        }
    }
    n as f32 / all.max(1) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 作った映像（秒数と、時刻・画素から明るさを出す式）から切り替わりを見つける。ノイズも足す
    fn find(sec: usize, f: impl Fn(f32, f32, f32) -> f32) -> Vec<Scene> {
        let mut d = Detector::default();
        let mut seed = 1u32;
        for i in 0..sec * FPS {
            let t = i as f32 / FPS as f32;
            let mut frame = Vec::with_capacity(N);
            for y in 0..H {
                for x in 0..W {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let noise = (seed >> 24) as f32 / 128.0 - 1.0;
                    frame.push((f(t, x as f32, y as f32) + noise).clamp(0.0, 255.0) as u8);
                }
            }
            // 区切りはコマと合わない
            for part in frame.chunks(5000) {
                d.push(part);
            }
        }
        d.finish()
    }
    fn times(v: &[Scene]) -> Vec<f64> {
        v.iter().map(|s| s.t).collect()
    }
    /// 模様のある背景
    fn scenery(x: f32, y: f32) -> f32 {
        110.0 + 50.0 * (x / 9.0).sin() * (y / 7.0).cos() + 30.0 * ((x + y) / 23.0).sin()
    }

    #[test]
    fn finds_small_text_and_cuts() {
        // 5 秒で、画面の 3% ほどに文字が出る。10 秒で全体が替わる
        let v = find(15, |t, x, y| {
            if t >= 10.0 {
                return 255.0 - scenery(y, x);
            }
            let text = (60.0..100.0).contains(&x) && (40.0..52.0).contains(&y);
            if t >= 5.0 && text && (x as i32 / 2) % 2 == 0 {
                230.0
            } else {
                scenery(x, y) / 3.0
            }
        });
        assert_eq!(v.len(), 2, "{v:?}");
        assert!((v[0].t - 5.0).abs() < 0.35 && v[0].area < 0.05, "{v:?}");
        assert!((v[1].t - 10.0).abs() < 0.11 && v[1].area > 0.4, "{v:?}");
    }

    #[test]
    fn finds_fades_of_slides() {
        // 0.4 秒かけて替わる
        let v = find(10, |t, x, y| {
            let k = ((t - 5.0) / 0.4).clamp(0.0, 1.0);
            scenery(x, y) * (1.0 - k) + scenery(y + 40.0, x) * k
        });
        assert_eq!(v.len(), 1, "{v:?}");
        assert!((v[0].t - 5.2).abs() < 0.4, "{v:?}");
    }

    #[test]
    fn ignores_camera_and_people() {
        // カメラを振る・寄る
        let pan = find(12, |t, x, y| {
            scenery(x + 8.0 * (t - 4.0).clamp(0.0, 3.0), y)
        });
        assert_eq!(times(&pan), [0.0; 0], "{pan:?}");
        let zoom = find(12, |t, x, y| {
            let s = 1.0 + 0.2 * ((t - 4.0) / 1.5).clamp(0.0, 1.0);
            scenery((x - 80.0) / s + 80.0, (y - 45.0) / s + 45.0)
        });
        assert_eq!(times(&zoom), [0.0; 0], "{zoom:?}");
        // 人が横切って止まる
        let walk = find(12, |t, x, y| {
            let c = 20.0 + 25.0 * (t - 3.0).clamp(0.0, 4.0);
            if (x - c).abs() < 12.0 && y > 25.0 {
                20.0
            } else {
                scenery(x, y)
            }
        });
        assert_eq!(times(&walk), [0.0; 0], "{walk:?}");
        // 変わらない映像・短すぎる映像
        assert_eq!(find(5, |_, x, y| scenery(x, y)), []);
        assert_eq!(find(1, |t, _, _| t * 200.0), []);
        assert_eq!(Detector::default().finish(), []);
    }

    #[test]
    fn ignores_scrolling_chat() {
        // 1.5 秒ごとに 1 行ずつ流れる。20 秒で画面が替わる
        let v = find(40, |t, x, y| {
            if t >= 20.0 {
                return scenery(x, y);
            }
            let line = (y / 6.0).floor() + (t / 1.5).floor();
            let on = ((line * 7.3 + (x / 5.0).floor() * 3.1).sin() * 40.0).fract() > 0.2;
            if x < 70.0 && on {
                200.0
            } else {
                60.0
            }
        });
        assert_eq!(times(&v), [20.0], "{v:?}");
    }
}
