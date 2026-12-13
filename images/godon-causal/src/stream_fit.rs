//! The un-mixing (the fit) and the alarm on its residual — pure, in-memory, no I/O.
//!
//! Chain 0 of the keeping order (godon-mind-chime/godon/sessions/
//! 2026-12-03-keeping-the-map-true-workorder.md): the proof of feasibility runs in CI on
//! a synthetic bench world before anything is built on the estate. Nothing here is wired
//! into the request path yet (chains 1–2 do that); the module is kept pure so its tests
//! ARE the proof.
//!
//! The idea in one paragraph. Every tender publishes, per trial, (time, its dial as
//! applied, its reading). A listener's reading is the SUM of the dials' shares:
//! reading = rest + Σ gains × (dial − neutral). With the trajectories known — the
//! timestamps are the code phase; no shared clock is needed — a least-squares fit of the
//! readings on the resampled dial columns recovers every share at once. What the fit
//! cannot explain is the residual. A relationship's alarm input is that residual
//! DEMODULATED by the dial's own pattern (residual × sign of the dial's deviation): a
//! gain change under a symmetric murmur leaves the residual's mean at zero and changes
//! its energy, and the demodulation turns that into a sustained shift — a lock-in. A
//! two-sided CUSUM on the demodulated residual, in units of its own measured scatter,
//! decides when the relationship has moved (k and h derived from the two policy wants,
//! never set). Today's push − pause is the one-dial, two-level special case.
//!
//! The 2026-07-13 record (godon skill, `references/detection-coordinator.md:416–437`)
//! holds: a CUSUM on the RAW stream cannot tell its own dial from a neighbour's push from
//! the world. It runs here on the leftover of a fit that already used every dial's
//! trajectory — fit first, detector second.
#![allow(dead_code)] // chain 1 wires the buffer; chain 2 the fit and the alarm — drop this then
#![allow(clippy::needless_range_loop)]

use std::collections::VecDeque;

// ─── The stream ────────────────────────────────────────────────────────────────

/// A row of the stream carries its own time — the tender's clock, seconds since the epoch.
pub trait Timed {
    fn t(&self) -> f64;
}

/// One published reading of one tender at one trial: when (the tender's own clock), its
/// dial as applied (read back, not intended), and what it read — the proof's one-dial form.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    pub t: f64,
    pub dial: f64,
    pub reading: f64,
}

impl Timed for Sample {
    fn t(&self) -> f64 {
        self.t
    }
}

/// What a tender publishes per trial over `POST /stream`: the reading's time — the
/// tender's clock at the trial's end, seconds since the epoch (the convention the fit's
/// step-hold alignment relies on) — its dials as applied (read back where the
/// effectuation reports it), its readings, the coordinator state and the lease phase it
/// was in. The fit's columns come from the dials, its rows from the readings.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct StreamRow {
    pub group_id: String,
    pub tender_id: String,
    pub trial: i64,
    pub t: f64,
    pub state: String,
    #[serde(default)]
    pub dials: std::collections::BTreeMap<String, f64>,
    #[serde(default)]
    pub readings: std::collections::BTreeMap<String, f64>,
    #[serde(default)]
    pub lease_phase: Option<String>,
}

impl Timed for StreamRow {
    fn t(&self) -> f64 {
        self.t
    }
}

/// The stream's bound per tender until chain 2 derives the fit's window and re-derives
/// these from it: 2,400 rows = twenty minutes at the bench's ~2 trials a second; 1,200 s
/// of age. The cold start's visible, documented numbers (the order's §4).
pub const STREAM_MAX_ROWS: usize = 2_400;
pub const STREAM_MAX_AGE_SECS: f64 = 1_200.0;

/// A bounded in-memory buffer per tender — the stream. Bounded by count and by age: the
/// oldest row leaves when either bound is exceeded. Rows arrive in time order; a row
/// older than the newest is dropped (a late row is a gap, not a rewind); the age bound
/// is applied on push, so a quiet tender's rows age in place until its next row or until
/// the owner evicts the buffer — the health view's `last_t` is that signal. Nothing here
/// touches a database; the logs stay the record.
#[derive(Debug, Clone)]
pub struct TenderBuffer<T: Timed + Clone> {
    pub tender: String,
    rows: VecDeque<T>,
    pub max_rows: usize,
    pub max_age: f64,
}

impl<T: Timed + Clone> TenderBuffer<T> {
    pub fn new(tender: impl Into<String>, max_rows: usize, max_age: f64) -> Self {
        Self {
            tender: tender.into(),
            rows: VecDeque::with_capacity(max_rows.min(16)),
            max_rows,
            max_age,
        }
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn push(&mut self, s: T) {
        if let Some(last) = self.rows.back() {
            if s.t() < last.t() {
                return;
            }
        }
        let cutoff = s.t() - self.max_age;
        self.rows.push_back(s);
        while let Some(front) = self.rows.front() {
            if front.t() < cutoff || self.rows.len() > self.max_rows {
                self.rows.pop_front();
            } else {
                break;
            }
        }
    }

    /// The rows inside [t0, t1), oldest first.
    pub fn window(&self, t0: f64, t1: f64) -> Vec<T> {
        self.rows
            .iter()
            .filter(|s| s.t() >= t0 && s.t() < t1)
            .cloned()
            .collect()
    }

    pub fn first(&self) -> Option<&T> {
        self.rows.front()
    }

    pub fn last(&self) -> Option<&T> {
        self.rows.back()
    }

    /// The newest `n` rows, oldest first — the health view, without cloning the rest.
    pub fn tail(&self, n: usize) -> Vec<&T> {
        let start = self.rows.len().saturating_sub(n);
        self.rows.iter().skip(start).collect()
    }

    /// Every row, oldest first, by reference — a resampler's source (the live
    /// fit reads whole buffers without copying them).
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.rows.iter()
    }

    /// The largest gap between consecutive rows, in seconds — the stream's health number
    /// (a listener asleep shows as a gap).
    pub fn largest_gap(&self) -> Option<f64> {
        self.rows
            .iter()
            .zip(self.rows.iter().skip(1))
            .map(|(a, b)| b.t() - a.t())
            .fold(None, |acc: Option<f64>, g| {
                Some(acc.map_or(g, |m| m.max(g)))
            })
    }
}

/// The dial's value at each of the listener's timestamps — step-hold: a dial keeps its
/// last applied value until the next applies. This is what aligns trajectories without a
/// shared clock. `dial_t` is sorted ascending; before the dial's first sample the value
/// is `before_first` (the resting value the caller knows — the convention is explicit,
/// not a back-fill from the future). `dial_t` and `dial_v` must have the same length.
pub fn resample_hold(dial_t: &[f64], dial_v: &[f64], at: &[f64], before_first: f64) -> Vec<f64> {
    assert_eq!(
        dial_t.len(),
        dial_v.len(),
        "a trajectory's times and values pair up"
    );
    at.iter()
        .map(|&t| match dial_t.partition_point(|&x| x <= t) {
            0 => before_first,
            i => dial_v[i - 1],
        })
        .collect()
}

// ─── The fit ───────────────────────────────────────────────────────────────────

/// A least-squares fit of one listener's readings on the dial columns.
#[derive(Debug, Clone, PartialEq)]
pub struct Fit {
    /// The intercept first, then one coefficient per column (the shares — the gains).
    pub coef: Vec<f64>,
    /// Each coefficient's standard error — its bar. Infinite when a column is not
    /// estimable (a non-finite inverse-diagonal), never silently zero.
    pub se: Vec<f64>,
    /// reading − explained, per sample, in sample order.
    pub residual: Vec<f64>,
    /// The residual's RMS over (n − p) — the bar's scale, and the honest "is the
    /// residual structured" gauge (the MAD is blind to two-level structures).
    pub rms: f64,
    /// The residual's robust scatter (MAD × 1.4826) — what the alarm normalizes by
    /// over a short window; the long-window σ is the caller's business.
    pub sigma: f64,
    pub n: usize,
    pub p: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FitError {
    TooFewSamples {
        n: usize,
        p: usize,
    },
    /// `y` and the rows disagree in length, or the rows are ragged.
    MismatchedLengths,
    /// The columns are collinear (two dials moved identically): the shares are not
    /// identifiable. Near-collinearity does not error — it inflates the bars, which say so.
    Singular {
        col: usize,
    },
}

/// Least squares of `y` on the given columns, with an intercept added as the first
/// column. `rows[i]` is the i-th sample's column values (the dials' deviations, in dial
/// units, resampled on this listener's timestamps). The bars are the coefficients'
/// standard errors: the residual's RMS (over n − p) times the square root of the inverse
/// Gram matrix's diagonal.
///
/// The Gram form squares the condition number; adequate for the handful of columns a
/// fit group has today (≤ 10). When the fit group grows, switch to a QR — the bars'
/// meaning does not change.
pub fn fit(rows: &[Vec<f64>], y: &[f64]) -> Result<Fit, FitError> {
    let n = rows.len();
    let cols = rows.first().map_or(0, Vec::len);
    if y.len() != n || rows.iter().any(|r| r.len() != cols) {
        return Err(FitError::MismatchedLengths);
    }
    let p = cols + 1;
    if n <= p {
        return Err(FitError::TooFewSamples { n, p });
    }

    let mut gram = vec![vec![0.0; p]; p];
    let mut gty = vec![0.0; p];
    for (i, row) in rows.iter().enumerate() {
        gram[0][0] += 1.0;
        gty[0] += y[i];
        for a in 0..cols {
            gty[1 + a] += row[a] * y[i];
            gram[0][1 + a] += row[a];
            gram[1 + a][0] += row[a];
            for b in 0..cols {
                gram[1 + a][1 + b] += row[a] * row[b];
            }
        }
    }
    let inv = invert(&gram)?;

    let coef: Vec<f64> = (0..p)
        .map(|a| (0..p).map(|b| inv[a][b] * gty[b]).sum())
        .collect();
    let residual: Vec<f64> = rows
        .iter()
        .zip(y)
        .map(|(row, yi)| {
            let explained: f64 =
                coef[0] + row.iter().zip(&coef[1..]).map(|(v, c)| c * v).sum::<f64>();
            yi - explained
        })
        .collect();
    let rss: f64 = residual.iter().map(|r| r * r).sum();
    let rms = (rss / (n - p) as f64).sqrt();
    let se: Vec<f64> = (0..p)
        .map(|a| {
            let d = inv[a][a];
            if d.is_finite() && d > 0.0 {
                rms * d.sqrt()
            } else {
                f64::INFINITY
            }
        })
        .collect();
    Ok(Fit {
        coef,
        se,
        rms,
        sigma: robust_scatter(&residual),
        residual,
        n,
        p,
    })
}

/// The inverse of a symmetric positive (semi-)definite matrix by Gauss–Jordan with
/// partial pivoting; `Singular` when the best pivot is below 1e-12 × the matrix's scale.
fn invert(g: &[Vec<f64>]) -> Result<Vec<Vec<f64>>, FitError> {
    let p = g.len();
    let mut a = vec![vec![0.0; 2 * p]; p];
    for i in 0..p {
        a[i][..p].copy_from_slice(&g[i]);
        a[i][p + i] = 1.0;
    }
    let scale = g
        .iter()
        .flat_map(|r| r.iter())
        .map(|v| v.abs())
        .fold(0.0, f64::max);
    for col in 0..p {
        let mut piv = col;
        for r in (col + 1)..p {
            if a[r][col].abs() > a[piv][col].abs() {
                piv = r;
            }
        }
        if a[piv][col].abs() <= 1e-12 * scale.max(1e-300) {
            return Err(FitError::Singular { col });
        }
        a.swap(col, piv);
        let d = a[col][col];
        for v in &mut a[col] {
            *v /= d;
        }
        for r in 0..p {
            if r == col {
                continue;
            }
            let f = a[r][col];
            if f != 0.0 {
                for j in 0..(2 * p) {
                    a[r][j] -= f * a[col][j];
                }
            }
        }
    }
    Ok((0..p).map(|i| a[i][p..].to_vec()).collect())
}

/// The median of a slice (0.0 for an empty one — the house convention).
pub fn median(v: &[f64]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    let m = s.len() / 2;
    if s.len() == 2 * m {
        0.5 * (s[m - 1] + s[m])
    } else {
        s[m]
    }
}

/// Robust scatter: the median absolute deviation × 1.4826 — the same estimator the
/// round's bar uses (`trial_reader::mad`), so the two speak one unit.
pub fn robust_scatter(v: &[f64]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let m = median(v);
    let dev: Vec<f64> = v.iter().map(|x| (x - m).abs()).collect();
    1.4826 * median(&dev)
}

/// Lag-1 autocorrelation (Pearson) — the residual's memory. Settling makes residuals
/// correlated; the alarm's effective sample rate is the nominal one × (1 − ρ).
pub fn lag1(v: &[f64]) -> f64 {
    if v.len() < 3 {
        return 0.0;
    }
    let m = v.iter().sum::<f64>() / v.len() as f64;
    let mut num = 0.0;
    let mut den = 0.0;
    for i in 1..v.len() {
        num += (v[i] - m) * (v[i - 1] - m);
    }
    for x in v {
        den += (x - m) * (x - m);
    }
    if den <= 0.0 {
        0.0
    } else {
        num / den
    }
}

// ─── The alarm ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Drift {
    Up,
    Down,
}

/// A two-sided CUSUM on a relationship's alarm input in units of its own scatter. `k`
/// is the move that matters (half the wanted shift, in σ units); `h` the threshold, set
/// from the false-alarm budget by [`h_for_arl0`]. An episode speaks once: on crossing,
/// the sum resets and the caller re-bases or aims a round.
///
/// The input is the residual demodulated by the dial's pattern (see the module docs);
/// samples where the dial's pattern is zero carry no information and are skipped by
/// the caller, not fed as zeros.
#[derive(Debug, Clone)]
pub struct Cusum {
    pub k: f64,
    pub h: f64,
    s_pos: f64,
    s_neg: f64,
}

impl Cusum {
    pub fn new(k: f64, h: f64) -> Self {
        Self {
            k,
            h,
            s_pos: 0.0,
            s_neg: 0.0,
        }
    }

    /// The two sums as they stand — a replay's change-point estimate reads them
    /// (a run begins where its side's sum last stood at zero).
    pub fn sums(&self) -> (f64, f64) {
        (self.s_pos, self.s_neg)
    }

    pub fn update(&mut self, z: f64) -> Option<Drift> {
        self.s_pos = (self.s_pos + z - self.k).max(0.0);
        self.s_neg = (self.s_neg + z + self.k).min(0.0);
        if self.s_pos > self.h {
            self.s_pos = 0.0;
            Some(Drift::Up)
        } else if self.s_neg < -self.h {
            self.s_neg = 0.0;
            Some(Drift::Down)
        } else {
            None
        }
    }

    /// The weighted update: the row's evidence `z` and its allowance `k·w` both scale
    /// with the row's information `w` — a row without excitation (`w = 0`) adds
    /// exactly nothing, and no row is skipped for being at rest. `update(z)` is
    /// `update_weighted(z, 1.0)`.
    #[cfg(test)]
    pub fn update_weighted(&mut self, z: f64, w: f64) -> Option<Drift> {
        let _ = (z, w); // the behaviour lands with the GREEN commit
        todo!("the weighted CUSUM update: the evidence and the allowance scale with the row's information")
    }
}

/// The in-control average run length of a standardized ONE-SIDED CUSUM, in samples —
/// the standard first-order relation. A two-sided alarm splits the false-alarm budget
/// between its sides, so size each side at TWICE the two-sided target. The measured rate
/// on a recorded no-change residual is the referee; this only sizes h to start from.
pub fn arl0_approx(k: f64, h: f64) -> f64 {
    let two_kh = 2.0 * k * h;
    (two_kh.exp() - two_kh + 1.0) / (2.0 * k)
}

/// The threshold that gives the wanted in-control run length (in samples), by bisection
/// on the monotone relation above. `k` must be positive.
pub fn h_for_arl0(k: f64, arl0: f64) -> f64 {
    debug_assert!(k > 0.0, "the CUSUM reference k must be positive");
    let mut lo = 0.0;
    let mut hi = 1.0;
    while arl0_approx(k, hi) < arl0 {
        hi *= 2.0;
    }
    for _ in 0..80 {
        let mid = 0.5 * (lo + hi);
        if arl0_approx(k, mid) < arl0 {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    0.5 * (lo + hi)
}

/// The first-order detection delay, in samples, for a sustained shift of `delta_z` σ:
/// once past `k` the sums drift by `delta_z − k` per sample. `None` when the shift is
/// at or below `k` — the frontier's way of saying "not noticeable at this murmur".
pub fn delay_samples(k: f64, h: f64, delta_z: f64) -> Option<f64> {
    let drift = delta_z - k;
    if drift <= 0.0 {
        None
    } else {
        Some((h + k) / drift)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ─── The synthetic bench world ──────────────────────────────────────────
    //
    // The bench's own model (godon-bench-generic 0.6.2, sim.rs): a node's readout is its
    // own map of its own dial plus the incoming edges' shares of the LOWER nodes'
    // readouts — all pairs i < j at 0.7, so the gains cascade by distance (0.7, 1.19,
    // 2.023, 3.439, 5.846). Own maps are linear, truth = gain · (L − 50) / 100; one test
    // gives node 6 the saturation tent (World B). Trials are asynchronous — every tender
    // keeps its own clock, lengths drawn from 0.15–0.6 s — and the readings carry
    // Gaussian noise of σ = 0.01 (the cured engine's within-round MAD). A deterministic
    // generator makes every run identical.

    const N: usize = 6;
    const NEUTRAL: f64 = 50.0;
    const NOISE: f64 = 0.01;

    /// An LCG — the estate's asynchrony and noise, reproduced identically on every run.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> f64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 11) as f64) / ((1u64 << 53) as f64)
        }
        fn uniform(&mut self, a: f64, b: f64) -> f64 {
            a + (b - a) * self.next()
        }
        fn gauss(&mut self) -> f64 {
            let u = self.next().max(1e-12);
            let v = self.next();
            (-2.0 * u.ln()).sqrt() * (2.0 * std::f64::consts::PI * v).cos()
        }
    }

    fn sat(x: f64) -> f64 {
        x / (1.0 + 4.0 * (x - 0.5).abs())
    }

    struct World {
        strength: [[f64; N]; N],
        tent: Option<usize>,
        /// an interaction: `Some((a, b, w))` adds w · dev_a · dev_b to node N's readout
        interaction: Option<(usize, usize, f64)>,
    }

    impl World {
        fn mesh() -> Self {
            let mut strength = [[0.0; N]; N];
            for i in 0..N {
                for j in 0..i {
                    strength[i][j] = 0.7;
                }
            }
            Self {
                strength,
                tent: None,
                interaction: None,
            }
        }

        fn own_map(&self, i: usize, dial: f64) -> f64 {
            match self.tent {
                Some(k) if k == i => 1.5 * (sat(dial / 100.0) - 0.5),
                _ => (dial - NEUTRAL) / 100.0,
            }
        }

        /// The readout of node `i` given every dial's current value (instant settling —
        /// the bench's physics).
        fn readout(&self, dial: &[f64; N], i: usize) -> f64 {
            let mut incoming = 0.0;
            for j in 0..i {
                incoming += self.strength[i][j] * self.readout(dial, j);
            }
            let mut r = self.own_map(i, dial[i]) + incoming;
            if i == N - 1 {
                if let Some((a, b, w)) = self.interaction {
                    r += w * (dial[a] - NEUTRAL) / 100.0 * (dial[b] - NEUTRAL) / 100.0;
                }
            }
            r
        }

        /// The composed (linear) gain from dial `j` into listener `i`, per unit of
        /// (L − 50) / 100 — the recursion of the model. Valid for the linear own maps;
        /// zero for the upper triangle (edges run lower → higher only).
        fn composed_gain(&self, i: usize, j: usize) -> f64 {
            if i == j {
                return 1.0;
            }
            let mut s = 0.0;
            for m in j..i {
                s += self.strength[i][m] * self.composed_gain(m, j);
            }
            s
        }
    }

    /// How a dial moves. `Murmur { period }` is a square wave of that many trials
    /// (distinct rhythms per dial); `Sparse` is a random-sparse pattern; `Follower`
    /// copies the leader dial's held value with a small jitter (the collinearity case).
    #[derive(Clone, Copy)]
    enum Motion {
        Murmur(u64),
        Sparse,
        Follower,
    }

    /// The square wave of a `period`-trial rhythm: positive for the first half, negative
    /// for the rest (odd periods are 1-positive-to-many-negative — distinct all the same).
    fn square(period: u64, k: u64) -> f64 {
        if k % period < (period / 2).max(1) {
            1.0
        } else {
            -1.0
        }
    }

    fn motions(same_as_first: bool) -> Vec<Motion> {
        if same_as_first {
            // a slow leader (one sign for twenty trials) and a follower on its own clock
            return vec![
                Motion::Murmur(40),
                Motion::Follower,
                Motion::Murmur(4),
                Motion::Murmur(6),
                Motion::Murmur(8),
                Motion::Murmur(10),
            ];
        }
        vec![
            Motion::Murmur(2),
            Motion::Murmur(3),
            Motion::Murmur(4),
            Motion::Murmur(5),
            Motion::Murmur(6),
            Motion::Sparse,
        ]
    }

    struct Trajectory {
        t: Vec<f64>,
        dial: Vec<f64>,
        reading: Vec<f64>,
    }

    /// Fly the world: every tender keeps its own clock; at each of its trials its reading
    /// is the world's readout of every dial's CURRENT value (step-hold from the other
    /// tenders' trajectories) plus noise. `flip_at` inverts the edge node-1 → node-6
    /// (strength[5][0] = −0.7) from that time on.
    fn fly(
        world: &World,
        delta: f64,
        until: f64,
        flip_at: Option<f64>,
        same_as_first: bool,
    ) -> Vec<Trajectory> {
        let motion = motions(same_as_first);
        let mut rng = Rng(0x5eed_1234_5678_9abc);
        // Draw every tender's random draws and trial lengths first, in a fixed order, so
        // they do not depend on the interleaving of the clocks.
        let mut draws: Vec<Vec<f64>> = (0..N).map(|_| Vec::new()).collect();
        let mut lengths: Vec<Vec<f64>> = (0..N).map(|_| Vec::new()).collect();
        for i in 0..N {
            let mut t = 60.0 + 10.0 * i as f64;
            while t < until {
                draws[i].push(rng.next());
                lengths[i].push(rng.uniform(0.15, 0.6));
                t += lengths[i][lengths[i].len() - 1];
            }
        }
        let noise: Vec<Vec<f64>> = {
            let mut v: Vec<Vec<f64>> = (0..N).map(|_| Vec::new()).collect();
            for i in 0..N {
                for _ in 0..draws[i].len() {
                    v[i].push(rng.gauss());
                }
            }
            v
        };
        let mut world_now = World {
            strength: world.strength,
            tent: world.tent,
            interaction: world.interaction,
        };
        let mut trajs: Vec<Trajectory> = (0..N)
            .map(|i| Trajectory {
                t: vec![60.0 + 10.0 * i as f64],
                dial: vec![NEUTRAL],
                reading: vec![f64::NAN],
            })
            .collect();
        let mut next_k = [0usize; N];
        let mut current = [NEUTRAL; N];
        // Event loop: the earliest next trial among the tenders not yet exhausted fires;
        // once that earliest trial lies past `until`, every later one does too.
        loop {
            let mut best: Option<(usize, f64)> = None;
            for j in 0..N {
                if let Some(&len) = lengths[j].get(next_k[j]) {
                    let t_j = trajs[j].t[trajs[j].t.len() - 1] + len;
                    if best.is_none_or(|(_, tb)| t_j < tb) {
                        best = Some((j, t_j));
                    }
                }
            }
            let (i, t) = match best {
                Some(b) => b,
                None => break,
            };
            if t >= until {
                break;
            }
            if let Some(f) = flip_at {
                if t >= f {
                    world_now.strength[N - 1][0] = -0.7;
                }
            }
            let k = next_k[i];
            current[i] = match motion[i] {
                Motion::Murmur(period) => NEUTRAL + delta * square(period, k as u64),
                Motion::Sparse => {
                    let r = draws[i][k];
                    NEUTRAL
                        + delta
                            * if r < 0.25 {
                                0.0
                            } else if r < 0.625 {
                                1.0
                            } else {
                                -1.0
                            }
                }
                Motion::Follower => current[0] + delta * 0.05 * (2.0 * draws[i][k] - 1.0),
            };
            trajs[i].t.push(t);
            trajs[i].dial.push(current[i]);
            trajs[i]
                .reading
                .push(world_now.readout(&current, i) + NOISE * noise[i][k]);
            next_k[i] += 1;
        }
        // Drop the synthetic first row (t = start, no reading).
        for tr in &mut trajs {
            tr.t.remove(0);
            tr.dial.remove(0);
            tr.reading.remove(0);
        }
        trajs
    }

    /// An extra column per sample — the product or the tent basis.
    type Basis<'a> = &'a dyn Fn(&[f64; N]) -> f64;

    /// The fit of listener `i` over [t0, t1): rows = the six dials' deviations (in
    /// (L − 50) / 100 units) resampled on the listener's timestamps; y = its readings.
    /// `extra` names an additional column per sample (the product or tent basis).
    fn fit_listener(
        trajs: &[Trajectory],
        i: usize,
        t0: f64,
        t1: f64,
        extra: Option<Basis<'_>>,
    ) -> Result<Fit, FitError> {
        let at: Vec<f64> = trajs[i]
            .t
            .iter()
            .copied()
            .filter(|&t| t >= t0 && t < t1)
            .collect();
        let y: Vec<f64> = trajs[i]
            .reading
            .iter()
            .zip(&trajs[i].t)
            .filter(|(_, &t)| t >= t0 && t < t1)
            .map(|(r, _)| *r)
            .collect();
        let dials: Vec<Vec<f64>> = (0..N)
            .map(|j| resample_hold(&trajs[j].t, &trajs[j].dial, &at, NEUTRAL))
            .collect();
        let rows: Vec<Vec<f64>> = (0..at.len())
            .map(|s| {
                let mut row: Vec<f64> = (0..N).map(|j| (dials[j][s] - NEUTRAL) / 100.0).collect();
                if let Some(f) = extra {
                    let mut d = [0.0; N];
                    for j in 0..N {
                        d[j] = dials[j][s];
                    }
                    row.push(f(&d));
                }
                row
            })
            .collect();
        fit(&rows, &y)
    }

    fn within_k_bars(value: f64, truth: f64, se: f64, k: f64) -> bool {
        (value - truth).abs() <= k * se
    }

    // ─── (a) every gain within k bars of the topology ───────────────────────

    #[test]
    fn gains_recovered_from_six_murmuring_dials_without_a_shared_clock() {
        let world = World::mesh();
        let trajs = fly(&world, 2.0, 420.0, None, false);
        let mut cross = 0;
        let mut worst = 0.0f64;
        for i in 0..N {
            let f = fit_listener(&trajs, i, 300.0, 400.0, None).expect("fit");
            assert!(f.n > 150, "listener {i}: {} samples", f.n);
            for j in 0..N {
                let truth = world.composed_gain(i, j);
                let got = f.coef[1 + j];
                let se = f.se[1 + j];
                let in_bars = (got - truth).abs() / se;
                worst = worst.max(in_bars);
                // a 4-bar bound over the 36 coefficients (the worst observed with this
                // seed is about 2.3; 3 bars leaves too little over 36 draws)
                assert!(
                    within_k_bars(got, truth, se, 4.0),
                    "listener {} ← dial {j}: got {got:.4} ± {se:.5}, truth {truth:.4}",
                    i + 1
                );
                if j < i {
                    cross += 1;
                }
            }
            // The rest value: every dial's share at neutral is zero, so the intercept is zero.
            assert!(
                within_k_bars(f.coef[0], 0.0, f.se[0], 4.0),
                "intercept {}",
                f.coef[0]
            );
        }
        assert_eq!(
            cross,
            N * (N - 1) / 2,
            "the fifteen cross pairs (the upper triangle is zero and checked so)"
        );
        assert!(worst < 3.5, "worst coefficient {worst:.2} bars from truth");
    }

    // ─── (b) the residual is white noise under no change ────────────────────

    #[test]
    fn residual_under_no_change_is_noise_within_twenty_percent() {
        let world = World::mesh();
        let trajs = fly(&world, 2.0, 420.0, None, false);
        for i in 0..N {
            let f = fit_listener(&trajs, i, 300.0, 400.0, None).expect("fit");
            assert!(
                (f.sigma / NOISE - 1.0).abs() < 0.20,
                "listener {i}: residual MAD×1.4826 = {}, noise {NOISE}",
                f.sigma
            );
            assert!(
                (f.rms / NOISE - 1.0).abs() < 0.20,
                "listener {i}: residual RMS = {}, noise {NOISE}",
                f.rms
            );
            let rho = lag1(&f.residual);
            assert!(
                rho.abs() < 0.25,
                "listener {i}: lag-1 autocorrelation {rho:.3}"
            );
        }
    }

    // ─── (c) a mid-run flip alarms within the notice window ─────────────────

    #[test]
    fn an_inverted_edge_alarms_within_the_notice_window_on_the_right_relationship() {
        let world = World::mesh();
        let flip_at = 420.0;
        let trajs = fly(&world, 2.0, 480.0, Some(flip_at), false);
        let listener = N - 1;
        let dial = 0; // node-1 → node-6 is the flipped edge
        let f = fit_listener(&trajs, listener, 300.0, 400.0, None).expect("fit");
        let old_gain = f.coef[1 + dial];
        let truth_before = world.composed_gain(listener, dial);
        assert!(within_k_bars(old_gain, truth_before, f.se[1 + dial], 4.0));

        // The alarm's parameters from the two wants: a 2σ move matters (k = 1); the
        // false-alarm budget is per system over the fifteen relationships at the measured
        // sample rate, split between the two sides.
        let k = 1.0;
        let span = trajs[listener].t[trajs[listener].t.len() - 1] - trajs[listener].t[0];
        let rate = trajs[listener].t.len() as f64 / span;
        let arl0_one_side = 2.0 * rate * 3600.0 * 15.0 / 1.0;
        let h = h_for_arl0(k, arl0_one_side);
        let mut cusum = Cusum::new(k, h);
        let mut alarm_at: Option<(f64, Drift)> = None;
        for (idx, &t) in trajs[listener].t.iter().enumerate() {
            if t < 300.0 {
                continue;
            }
            let leader = resample_hold(&trajs[dial].t, &trajs[dial].dial, &[t], NEUTRAL)[0];
            let sign = (leader - NEUTRAL).signum();
            if sign == 0.0 {
                continue; // a zero pattern carries no information — skipped, not fed
            }
            let mut dials = [0.0; N];
            for j in 0..N {
                dials[j] = resample_hold(&trajs[j].t, &trajs[j].dial, &[t], NEUTRAL)[0];
            }
            let predicted: f64 = f.coef[0]
                + (0..N)
                    .map(|j| f.coef[1 + j] * (dials[j] - NEUTRAL) / 100.0)
                    .sum::<f64>();
            let z = (trajs[listener].reading[idx] - predicted) / f.sigma;
            if let Some(d) = cusum.update(sign * z) {
                alarm_at = Some((t, d));
                break;
            }
        }
        let (at, direction) = alarm_at.expect("an alarm");
        assert!(at >= flip_at, "no alarm before the change: alarmed at {at}");
        assert_eq!(direction, Drift::Down, "the inverted edge lowers the share");
        assert!(
            at - flip_at <= 30.0,
            "noticed within the notice window: {} s after the flip (h = {h:.2}, rate {rate:.2}/s)",
            at - flip_at
        );
    }

    // ─── (d) collinear dials are not identifiable; near-collinear inflate ────

    #[test]
    fn collinear_columns_are_refused_and_near_collinear_ones_inflate_the_bars() {
        // Exactly identical columns: two dials moved identically.
        let rows: Vec<Vec<f64>> = (0..50)
            .map(|i| {
                let v = 1.0 - 2.0 * (i as f64 % 2.0);
                vec![v, v]
            })
            .collect();
        let y: Vec<f64> = rows.iter().map(|r| 0.7 * r[0] + 0.1).collect();
        assert_eq!(fit(&rows, &y), Err(FitError::Singular { col: 2 }));
        assert_eq!(
            fit(&rows[..3], &y[..3]),
            Err(FitError::TooFewSamples { n: 3, p: 3 })
        );
        assert_eq!(fit(&rows, &y[..49]), Err(FitError::MismatchedLengths));

        // Near-collinear: a follower dial copies the slow leader with a small jitter on
        // its own clock — the bars say so.
        let world = World::mesh();
        let distinct = fly(&world, 2.0, 420.0, None, false);
        let alike = fly(&world, 2.0, 420.0, None, true);
        let f_distinct = fit_listener(&distinct, N - 1, 300.0, 400.0, None).expect("fit");
        let f_alike = fit_listener(&alike, N - 1, 300.0, 400.0, None).expect("fit");
        let inflation = (f_alike.se[1] / f_distinct.se[1]).max(f_alike.se[2] / f_distinct.se[2]);
        assert!(
            inflation > 3.0,
            "the look-alike dials' bars inflate: ×{inflation:.1} ({} and {} vs {} and {})",
            f_alike.se[1],
            f_alike.se[2],
            f_distinct.se[1],
            f_distinct.se[2]
        );
        assert!(
            within_k_bars(
                f_alike.coef[1] + f_alike.coef[2],
                world.composed_gain(N - 1, 0) + world.composed_gain(N - 1, 1),
                (f_alike.se[1] + f_alike.se[2]) * 4.0,
                1.0
            ),
            "their SUM stays identified: {} + {} vs {}",
            f_alike.coef[1],
            f_alike.coef[2],
            world.composed_gain(N - 1, 0)
        );
    }

    // ─── (e) an interaction shows as structured residual; its column absorbs it ──

    #[test]
    fn an_interaction_between_two_dials_shows_in_the_residual_and_its_column_absorbs_it() {
        let mut world = World::mesh();
        world.interaction = Some((0, 1, 0.5));
        // Loud dials for this test: the product term is second order in the deviations.
        let trajs = fly(&world, 25.0, 420.0, None, false);
        let listener = N - 1;
        let plain = fit_listener(&trajs, listener, 300.0, 400.0, None).expect("fit");
        assert!(
            plain.rms > 2.0 * NOISE,
            "the product term is unexplained noise to a linear fit: {}",
            plain.rms
        );
        let product = |d: &[f64; N]| (d[0] - NEUTRAL) / 100.0 * (d[1] - NEUTRAL) / 100.0;
        let with = fit_listener(&trajs, listener, 300.0, 400.0, Some(&product)).expect("fit");
        assert!(
            (with.rms / NOISE - 1.0).abs() < 0.25,
            "with the product column the residual is noise again: {}",
            with.rms
        );
        let w = with.coef[with.p - 1];
        let se = with.se[with.p - 1];
        assert!(
            within_k_bars(w, 0.5, se, 4.0),
            "product coefficient {w:.3} ± {se:.3}"
        );
    }

    // ─── (e2) a knee in the own curve: the basis column absorbs it ───────────

    #[test]
    fn a_knee_in_the_own_curve_is_a_structured_residual_until_its_basis_column_is_added() {
        let mut world = World::mesh();
        world.tent = Some(N - 1);
        let trajs = fly(&world, 25.0, 420.0, None, false);
        let listener = N - 1;
        let plain = fit_listener(&trajs, listener, 300.0, 400.0, None).expect("fit");
        assert!(
            plain.rms > 2.0 * NOISE,
            "the tent is not a line: {}",
            plain.rms
        );
        // The cross gains survive the unmodeled own curvature (the dials' rhythms are
        // uncorrelated) — within five bars, looser than the linear test's four.
        for j in 0..(N - 1) {
            let truth = world.composed_gain(listener, j);
            assert!(
                within_k_bars(plain.coef[1 + j], truth, plain.se[1 + j], 5.0),
                "cross gain {} ← {}: {} ± {} vs {truth}",
                listener + 1,
                j + 1,
                plain.coef[1 + j],
                plain.se[1 + j]
            );
        }
        let tent = |d: &[f64; N]| 1.5 * (sat(d[N - 1] / 100.0) - 0.5);
        let with = fit_listener(&trajs, listener, 300.0, 400.0, Some(&tent)).expect("fit");
        assert!(
            (with.rms / NOISE - 1.0).abs() < 0.25,
            "with the tent column the residual is noise again: {}",
            with.rms
        );
    }

    // ─── (f) the buffer is bounded ──────────────────────────────────────────

    #[test]
    fn the_buffer_is_bounded_by_count_and_by_age_and_never_rewinds() {
        let mut buf = TenderBuffer::new("a", 2_400, 1_200.0);
        for i in 0..3_000 {
            buf.push(Sample {
                t: i as f64 * 0.375,
                dial: NEUTRAL,
                reading: 0.0,
            });
        }
        assert_eq!(buf.len(), 2_400, "the count bound holds");
        let newest = buf.window(0.0, f64::INFINITY).last().unwrap().t;
        assert!(newest >= 1_100.0, "newest {newest}");
        let before = buf.len();
        buf.push(Sample {
            t: 1.0,
            dial: NEUTRAL,
            reading: 0.0,
        });
        assert_eq!(buf.len(), before, "a late row is dropped, not inserted");
        assert_eq!(
            buf.last().unwrap().t,
            newest,
            "and never becomes the newest"
        );

        let mut by_age = TenderBuffer::new("b", 100_000, 600.0);
        for i in 0..3_000 {
            by_age.push(Sample {
                t: i as f64 * 0.375,
                dial: NEUTRAL,
                reading: 0.0,
            });
        }
        let rows = by_age.window(0.0, f64::INFINITY);
        let oldest = rows.first().unwrap().t;
        let newest = rows.last().unwrap().t;
        assert!(
            rows.len() < 1_650 && rows.len() > 1_580,
            "{} rows",
            rows.len()
        );
        assert!(
            newest - oldest <= 600.0 + 0.375,
            "age span {}",
            newest - oldest
        );
    }

    // ─── (g) step-hold resampling and the alarm's parameters ────────────────

    #[test]
    fn resample_holds_the_last_applied_value() {
        let got = resample_hold(
            &[0.0, 1.0, 2.0],
            &[50.0, 52.0, 49.0],
            &[-1.0, 0.0, 0.5, 1.0, 1.9, 2.0, 3.0],
            NEUTRAL,
        );
        assert_eq!(got, vec![NEUTRAL, 50.0, 50.0, 52.0, 52.0, 49.0, 49.0]);
    }

    #[test]
    fn the_threshold_round_trips_the_run_length_and_the_delay_is_first_order() {
        let k = 1.0;
        let arl0 = 108_000.0;
        let h = h_for_arl0(k, arl0);
        assert!((arl0_approx(k, h) / arl0 - 1.0).abs() < 0.01, "h = {h}");
        assert!(h > 5.5 && h < 7.0, "h = {h}");
        let d = delay_samples(k, h, 1.4).expect("a 1.4σ shift is noticeable past k = 1");
        assert!(d > 15.0 && d < 22.0, "delay {d} samples");
        assert_eq!(
            delay_samples(k, h, 0.8),
            None,
            "a shift at or below k is not noticeable"
        );

        let mut c = Cusum::new(k, h);
        for _ in 0..50 {
            assert_eq!(c.update(0.0), None, "no information, no alarm");
        }
        let mut raised_up = false;
        let mut first_neg: Option<(usize, Drift)> = None;
        for i in 0..50 {
            if let Some(d) = c.update(-2.8) {
                raised_up |= d == Drift::Up;
                if first_neg.is_none() {
                    first_neg = Some((i, d));
                }
            }
        }
        assert!(!raised_up, "a negative move never raises the positive side");
        assert_eq!(
            first_neg,
            Some((3, Drift::Down)),
            "a sustained −2.8σ move alarms on the fourth sample, downward"
        );
        let mut c = Cusum::new(k, h);
        let mut alarm = None;
        for i in 0..50 {
            if let Some(d) = c.update(3.0) {
                alarm = Some((i, d));
                break;
            }
        }
        assert_eq!(
            alarm.map(|(i, _)| i),
            Some(3),
            "a sustained 3σ move alarms on the fourth sample, upward"
        );
    }

    #[test]
    fn a_weighted_cusum_equals_the_plain_one_at_unit_weight_and_a_zero_weight_row_changes_nothing()
    {
        let (k, h) = (1.0, 5.0);
        let zs = [0.4, -1.2, 2.0, -0.3, 0.9, -2.2, 1.1, -0.6, 1.9];
        // unit weight: the weighted update IS the plain update — the same sums, the
        // same crossings
        let mut plain = Cusum::new(k, h);
        let mut weighted = Cusum::new(k, h);
        for &z in &zs {
            assert_eq!(
                plain.update(z),
                weighted.update_weighted(z, 1.0),
                "z {z}: the same feed, the same answer"
            );
            let (sp, sn) = plain.sums();
            let (wp, wn) = weighted.sums();
            assert!(
                (sp - wp).abs() < 1e-12 && (sn - wn).abs() < 1e-12,
                "z {z}: the sums diverged"
            );
        }
        // a row without excitation: no evidence, no allowance, no crossing — and no
        // trace on the sums
        let mut a = Cusum::new(k, h);
        let mut b = Cusum::new(k, h);
        a.update(0.8);
        b.update(0.8);
        assert!(
            b.update_weighted(0.0, 0.0).is_none(),
            "a zero-weight row cannot cross"
        );
        let (sp, sn) = a.sums();
        let (bp, bn) = b.sums();
        assert!(
            (sp - bp).abs() < 1e-12 && (sn - bn).abs() < 1e-12,
            "the zero-weight row left no trace"
        );
        // the allowance scales with the weight: w = 2 pays a 2k allowance per row
        let mut c = Cusum::new(k, h);
        assert!(
            c.update_weighted(4.0, 2.0).is_none(),
            "2.0 of drift per row, under h"
        );
        assert!(c.update_weighted(4.0, 2.0).is_none());
        assert!(
            c.update_weighted(4.0, 2.0).is_some(),
            "the drift is z − k·w = 2 per row: over h on the third row"
        );
        // the same z at unit weight drifts 3 per row and crosses sooner — the
        // allowance is what the weight pays
        let mut d = Cusum::new(k, h);
        assert!(d.update_weighted(4.0, 1.0).is_none());
        assert!(
            d.update_weighted(4.0, 1.0).is_some(),
            "3 per row: over h on the second row"
        );
    }
}
