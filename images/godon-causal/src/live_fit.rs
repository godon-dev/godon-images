//! The fit on the live stream — keeping chain 2, the fit (the work order
//! `sessions/2026-12-03-keeping-the-map-true-workorder.md` §3, chain 2; the design
//! `designs/2026-12-03-the-engine-as-it-is.md` §2).
//!
//! Per listener, per window W: rows = the listener's readings (every reading key it
//! publishes), columns = every tender's dial trajectory in the group, resampled on the
//! listener's timestamps ([`stream_fit::resample_hold`]) — the listener's own dial
//! included — plus the intercept. The chain-0 module ([`stream_fit::fit`]) does the
//! least squares; this module decides WHICH rows and columns, derives the parameters in
//! force from the wants (§4 — derived, reported, never hand-set), and shapes the view the
//! walk and the rooms read: `GET /fit/{tender}`.
//!
//! The speaker-column consistency: at a round's end the speaker's fitted gain, read at
//! the dial's own applied values in the round's two windows, must reproduce the round's
//! shift within both bars — one line per receiver and channel (Room A's check 4).
//!
//! Nothing here moves a dial and nothing here writes: read-only on the buffers. The alarm
//! (the CUSUM on the demodulated residual, the aimed round) and the murmur arrive in
//! their own PRs.

use std::collections::BTreeMap;

use crate::stream_fit::{self, StreamRow, TenderBuffer};

/// The stream as the buffers hold it, keyed (group, tender).
pub type Buffers = BTreeMap<(String, String), TenderBuffer<StreamRow>>;

/// The two wants (§4) and the fit's own needs, as the engine is given them. The wants are
/// instance-wide policy vars; until the stream rows carry them, the view takes them from
/// its query and defaults to the ruled values (X = 30 s, Y = 1 per hour, 2026-12-03).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct Wants {
    /// X: seconds from a change to the alarm.
    pub notice_within_secs: f64,
    /// Y: false alarms per hour under no change, for the whole system.
    pub false_alarms_per_hour: f64,
    /// The least samples a column needs inside W for its bar to mean anything.
    pub min_samples_per_column: usize,
    /// The longest window over which gains may be assumed constant (on the bench ~60 s);
    /// W is this ceiling unless the need is smaller — W bounds the RE-estimate, never the
    /// detection.
    pub max_window_secs: f64,
    /// The murmur's chip — one full pattern of the slowest dial, in seconds; W holds at
    /// least two.
    pub chip_secs: f64,
}

impl Default for Wants {
    fn default() -> Self {
        Self {
            notice_within_secs: 30.0,
            false_alarms_per_hour: 1.0,
            min_samples_per_column: 4,
            max_window_secs: 60.0,
            chip_secs: 3.0,
        }
    }
}

/// The parameters in force — derived from the wants and the measured facts, reported in
/// every view, never hand-set (§4).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct FitParams {
    /// W, seconds.
    pub window_secs: f64,
    /// k: the move that matters, in σ units (given — from the wish's band where one
    /// exists, else "a 2σ move matters" until the murmur's ripple is known).
    pub k: f64,
    /// h: the CUSUM threshold, from the false-alarm budget shared over the relationships.
    pub h: f64,
    /// The listener's rows per second over the window, as measured.
    pub rate: f64,
    /// The rate corrected for the residual's lag-1 autocorrelation — what the alarm counts.
    pub rate_eff: f64,
    /// The residual's lag-1 autocorrelation the correction used (clamped to [−0.5, 0.9]).
    pub rho1: f64,
    /// The relationships the budget is shared over: every (listener, dial) pair in the
    /// group that is not the listener's own dial.
    pub relationships: usize,
    /// The first-order delay, in samples, of a sustained 2σ move; `None` when a 2σ move
    /// is at or below k — not noticeable at this k.
    pub delay_samples_2sigma: Option<f64>,
    /// The same in seconds at the corrected rate.
    pub delay_secs_2sigma: Option<f64>,
    /// Whether that delay meets X.
    pub meets_notice: Option<bool>,
    /// The fit's need (samples per column) exceeded the window ceiling: the bars say so.
    pub window_capped: bool,
}

impl FitParams {
    /// Derive the parameters: h from ARL₀ per side = 2 · (N / Y) · 3600 · rate_eff
    /// (`stream_fit::arl0_approx`), the rate corrected for the residual's lag-1
    /// autocorrelation by the AR(1) factor (1 − ρ)/(1 + ρ); W at the ceiling, flagged when
    /// the need (min samples per column × columns / rate) does not fit under it.
    pub fn derive(
        wants: &Wants,
        k: f64,
        rate_per_sec: f64,
        rho1: f64,
        columns: usize,
        relationships: usize,
    ) -> FitParams {
        let rho1 = if rho1.is_finite() {
            rho1.clamp(-0.5, 0.9)
        } else {
            0.0
        };
        // the AR(1) factor: an autocorrelated residual carries (1 − ρ)/(1 + ρ) of its
        // samples' information
        let rate = if rate_per_sec.is_finite() && rate_per_sec > 0.0 {
            rate_per_sec
        } else {
            0.0
        };
        let rate_eff = rate * (1.0 - rho1) / (1.0 + rho1);
        // one side's budget: the system's false alarms per hour, shared over the
        // relationships, in samples — no rate or no budget, and nothing can alarm
        let arl0_side = if wants.false_alarms_per_hour > 0.0 && relationships > 0 && rate_eff > 0.0
        {
            2.0 * (relationships as f64 / wants.false_alarms_per_hour) * 3600.0 * rate_eff
        } else {
            f64::INFINITY
        };
        let h = if k > 0.0 && arl0_side.is_finite() {
            stream_fit::h_for_arl0(k, arl0_side)
        } else {
            f64::INFINITY
        };
        let delay_samples_2sigma = if k > 0.0 {
            stream_fit::delay_samples(k, h, 2.0)
        } else {
            None
        };
        let delay_secs_2sigma = delay_samples_2sigma.map(|d| d / rate_eff);
        let meets_notice = delay_secs_2sigma.map(|s| s <= wants.notice_within_secs);
        // the fit's need in seconds against the ceiling the wants allow
        let need_secs = if rate_eff > 0.0 {
            (wants.min_samples_per_column * columns) as f64 / rate_eff
        } else {
            f64::INFINITY
        };
        FitParams {
            window_secs: wants.max_window_secs,
            k,
            h,
            rate,
            rate_eff,
            rho1,
            relationships,
            delay_samples_2sigma,
            delay_secs_2sigma,
            meets_notice,
            window_capped: need_secs > wants.max_window_secs,
        }
    }
}

/// One fitted relationship: a dial's share of a listener's reading, with its bar.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Relationship {
    /// The tender whose dial this column is.
    pub dial_tender: String,
    /// The dial's parameter name as the rows carry it.
    pub dial_param: String,
    /// The gain: reading units per dial unit.
    pub gain: f64,
    /// The gain's standard error — infinite when the dial did not move over the window
    /// (not a column this window) or is not estimable; never silently zero.
    pub bar: f64,
    /// The listener's own dial.
    pub own: bool,
}

/// The fit of one listener's one reading over the window.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ListenerFit {
    pub listener: String,
    pub reading: String,
    /// [start, end] of the window on the listener's clock.
    pub window: (f64, f64),
    pub n: usize,
    pub p: usize,
    /// The intercept — the reading at every dial's reference, in reading units.
    pub rest: f64,
    pub relationships: Vec<Relationship>,
    /// The residual's robust scatter (MAD × 1.4826) over W.
    pub sigma_short: f64,
    /// The residual's robust scatter over the long trailing window (the buffer's age
    /// bound), floored at the short window's — the alarm normalizes by this.
    pub sigma_long: f64,
    /// The residual's lag-1 autocorrelation over W.
    pub rho1: f64,
    /// The residual's RMS over (n − p).
    pub rms: f64,
    /// Why the fit could not run, in the chain-0 module's words; `None` when it ran.
    pub error: Option<String>,
}

/// One listener's fits — one per reading key it publishes — under the parameters in force.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct GroupFit {
    pub listener: String,
    pub params: Option<FitParams>,
    pub fits: Vec<ListenerFit>,
}

/// The dial's value at each of `at` — step-hold from the tender's own rows, and before
/// its first row the earliest value the source holds (a forward-fill from the past,
/// never from the future). Rows without the dial are skipped; a dial the rows do not
/// carry is an empty column. The source is anything that yields rows by reference —
/// a buffer's `iter()` live, a slice in the tests.
pub fn column_values<'a>(
    rows: impl IntoIterator<Item = &'a StreamRow>,
    param: &str,
    at: &[f64],
) -> Vec<f64> {
    let mut dial_t = Vec::new();
    let mut dial_v = Vec::new();
    for r in rows {
        // the buffer keeps its rows in time order (push refuses an older row), as
        // the step-hold resampler requires
        if let Some(v) = r.dials.get(param) {
            if v.is_finite() {
                dial_t.push(r.t);
                dial_v.push(*v);
            }
        }
    }
    if dial_t.is_empty() {
        return Vec::new();
    }
    stream_fit::resample_hold(&dial_t, &dial_v, at, dial_v[0])
}

/// k until a wish's band or the murmur's ripple derives it: the CUSUM's reference —
/// half of a 2σ move (the ruled X and Y were derived with k = 1, 2026-12-06).
pub const K_DEFAULT: f64 = 1.0;

/// One (tender, dial) column of the group, resampled on the listener's clock.
struct Column {
    tender: String,
    param: String,
    values: Vec<f64>,
    moved: bool,
}

/// Fit one listener against its group over the window: every reading key it publishes,
/// every (tender, dial) column in the group that moved over the window. `None` when
/// the listener has no rows in the group.
pub fn fit_group(
    stream: &Buffers,
    group: &str,
    listener: &str,
    wants: &Wants,
    k: f64,
) -> Option<GroupFit> {
    let buf = stream.get(&(group.to_string(), listener.to_string()))?;
    let now = buf.last()?.t;
    let w = wants.max_window_secs;
    // the window on the listener's clock, through its last row
    let rows = buf.window(now - w, f64::INFINITY);
    if rows.is_empty() {
        return None;
    }
    let at: Vec<f64> = rows.iter().map(|r| r.t).collect();

    // every (tender, dial) column in the group, in name order: the dial's value at
    // each of the listener's timestamps, step-held from the tender's own rows — a
    // forward-fill from the past, never from the future
    let mut columns: Vec<Column> = Vec::new();
    // per tender: its reading keys inside the window, and its own moving dials — the
    // false-alarm budget is shared over every (listener, non-own dial) pair
    let mut listeners_in_group: Vec<(usize, usize)> = Vec::new();
    for ((g, tender), tbuf) in stream.iter() {
        if g != group || tbuf.is_empty() {
            continue;
        }
        let mut params: Vec<&String> = Vec::new();
        let mut keys: Vec<&String> = Vec::new();
        for r in tbuf.iter() {
            if r.t < now - w {
                continue;
            }
            for p in r.dials.keys() {
                if !params.contains(&p) {
                    params.push(p);
                }
            }
            for c in r.readings.keys() {
                if !keys.contains(&c) {
                    keys.push(c);
                }
            }
        }
        params.sort();
        // every tender hears every dial but its own: the budget is shared over the
        // group's (listener, non-own dial) pairs, so count this tender's own moving dials
        let mut own_moving = 0usize;
        for p in params {
            let values = column_values(tbuf.iter(), p, &at);
            let (lo, hi) = values
                .iter()
                .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
                    (lo.min(*v), hi.max(*v))
                });
            let moved = hi > lo;
            if moved {
                own_moving += 1;
            }
            columns.push(Column {
                tender: tender.clone(),
                param: p.clone(),
                values,
                moved,
            });
        }
        listeners_in_group.push((keys.len(), own_moving));
    }
    let moving_total = columns.iter().filter(|c| c.moved).count();
    let relationships: usize = listeners_in_group
        .iter()
        .map(|(keys, own)| keys * (moving_total - own))
        .sum();

    // the listener's reading keys over the window, in name order
    let mut keys: Vec<&String> = Vec::new();
    for r in &rows {
        for c in r.readings.keys() {
            if !keys.contains(&c) {
                keys.push(c);
            }
        }
    }
    keys.sort();

    let mut fits = Vec::new();
    for key in keys {
        let (x, y): (Vec<Vec<f64>>, Vec<f64>) = rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| {
                let v = r.readings.get(key)?;
                v.is_finite().then(|| (design_row(&columns, i), *v))
            })
            .unzip();
        let n = y.len();
        let p = moving_total + 1;
        let f = match stream_fit::fit(&x, &y) {
            Err(e) => ListenerFit {
                listener: listener.to_string(),
                reading: key.clone(),
                window: (now - w, now),
                n,
                p,
                rest: f64::NAN,
                relationships: Vec::new(),
                sigma_short: f64::NAN,
                sigma_long: f64::NAN,
                rho1: f64::NAN,
                rms: f64::NAN,
                error: Some(format!("{e:?}")),
            },
            Ok(fit) => {
                // every column reports, in order: a moving one with its gain and bar,
                // a still one as not-a-column — gain 0, an infinite bar, never a
                // silent zero
                let mut j = 0usize;
                let relationships: Vec<Relationship> = columns
                    .iter()
                    .map(|c| {
                        let (gain, bar) = if c.moved {
                            let g = fit.coef[j + 1];
                            let b = fit.se[j + 1];
                            j += 1;
                            (g, b)
                        } else {
                            (0.0, f64::INFINITY)
                        };
                        Relationship {
                            dial_tender: c.tender.clone(),
                            dial_param: c.param.clone(),
                            gain,
                            bar,
                            own: c.tender == listener,
                        }
                    })
                    .collect();
                let sigma_short = fit.sigma;
                let rho1 = stream_fit::lag1(&fit.residual).clamp(-0.5, 0.9);
                // the long trailing window: the whole buffer, explained by the gains
                // just fitted — the regime's scatter, floored at the short window's.
                // Every column from its OWN tender's rows, as in the short window.
                let (long_at, long_y): (Vec<f64>, Vec<f64>) = buf
                    .iter()
                    .filter_map(|r| r.readings.get(key).map(|v| (r.t, *v)))
                    .filter(|(_, v)| v.is_finite())
                    .unzip();
                let long_cols: Vec<Vec<f64>> = moving(&columns)
                    .map(|c| {
                        stream
                            .get(&(group.to_string(), c.tender.clone()))
                            .map_or(Vec::new(), |tbuf| {
                                column_values(tbuf.iter(), &c.param, &long_at)
                            })
                    })
                    .collect();
                let aligned = long_cols.iter().all(|col| col.len() == long_at.len());
                let residual_long: Vec<f64> = if aligned {
                    (0..long_y.len())
                        .map(|i| {
                            long_y[i]
                                - (fit.coef[0]
                                    + long_cols
                                        .iter()
                                        .zip(fit.coef.iter().skip(1))
                                        .map(|(col, g)| g * col[i])
                                        .sum::<f64>())
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let sigma_long = if residual_long.len() > 1 {
                    stream_fit::robust_scatter(&residual_long).max(sigma_short)
                } else {
                    sigma_short
                };
                ListenerFit {
                    listener: listener.to_string(),
                    reading: key.clone(),
                    window: (now - w, now),
                    n,
                    p,
                    rest: fit.coef[0],
                    relationships,
                    sigma_short,
                    sigma_long,
                    rho1,
                    rms: fit.rms,
                    error: None,
                }
            }
        };
        fits.push(f);
    }

    let first = fits.iter().find(|f| f.error.is_none()).or(fits.first());
    let n0 = first.map_or(0, |f| f.n);
    let rho = first.map_or(0.0, |f| if f.rho1.is_finite() { f.rho1 } else { 0.0 });
    let rate = if w > 0.0 { n0 as f64 / w } else { 0.0 };
    let params = FitParams::derive(wants, k, rate, rho, moving_total + 1, relationships);
    Some(GroupFit {
        listener: listener.to_string(),
        params: Some(params),
        fits,
    })
}

/// Row `i` of the fit's design matrix: the moving columns' values at the listener's
/// i-th timestamp.
fn design_row(columns: &[Column], i: usize) -> Vec<f64> {
    moving(columns).map(|c| c.values[i]).collect()
}

/// The columns that moved over the window — the fit's columns, in name order.
fn moving(columns: &[Column]) -> impl Iterator<Item = &Column> {
    columns.iter().filter(|c| c.moved)
}

/// The view `GET /fit/{tender}` returns; `reading` picks one reading key when given.
pub fn view(
    stream: &Buffers,
    group: &str,
    listener: &str,
    reading: Option<&str>,
    wants: &Wants,
    k: f64,
) -> serde_json::Value {
    use serde_json::json;
    let Some(gf) = fit_group(stream, group, listener, wants, k) else {
        return json!({
            "tender": listener,
            "group": group,
            "count": 0,
            "params": null,
            "fits": [],
        });
    };
    let fits: Vec<&ListenerFit> = gf
        .fits
        .iter()
        .filter(|f| reading.is_none_or(|r| r == f.reading))
        .collect();
    let count: usize = fits.iter().map(|f| f.relationships.len()).sum();
    json!({
        "tender": listener,
        "group": group,
        "count": count,
        "params": gf.params,
        "fits": fits,
    })
}

/// The speaker-column consistency of one round, for one receiver and channel.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Consistency {
    pub listener: String,
    pub channel: String,
    pub dial_tender: String,
    pub dial_param: String,
    /// The speaker's fitted gain into this listener, with its bar.
    pub gain: f64,
    pub bar: f64,
    /// The round's own shift (push median − pause median), with its bar.
    pub shift: f64,
    pub shift_bar: f64,
    /// The speaker's dial as applied, mean over each window, read from its own rows.
    pub dial_push: f64,
    pub dial_pause: f64,
    /// gain · (dial_push − dial_pause): what the fit says the round should have read.
    pub implied: f64,
    /// |shift − implied| ≤ shift_bar + bar · |dial_push − dial_pause|.
    pub agree: bool,
}

/// The consistency of a round: the speaker's fitted gain into the listener, read at the
/// speaker's own applied dial in the round's two windows, against the round's shift.
/// `None` when the stream cannot answer — the speaker or the listener has no rows, or the
/// fit could not run; the round's answer never depends on it.
#[allow(clippy::too_many_arguments)] // the round's own facts, named — as probe_result holds them
pub fn consistency(
    stream: &Buffers,
    group: &str,
    sender: &str,
    param: &str,
    listener: &str,
    channel: &str,
    push_start: f64,
    cut: f64,
    pause_end: f64,
    shift: f64,
    shift_bar: f64,
    wants: &Wants,
    k: f64,
) -> Option<Consistency> {
    let sbuf = stream.get(&(group.to_string(), sender.to_string()))?;
    // the speaker's dial as applied, mean over each window, from its own rows
    let (mut n_push, mut sum_push, mut n_pause, mut sum_pause) = (0usize, 0.0, 0usize, 0.0);
    for r in sbuf.iter() {
        let Some(v) = r.dials.get(param) else {
            continue;
        };
        if !v.is_finite() {
            continue;
        }
        if r.t >= push_start && r.t < cut {
            n_push += 1;
            sum_push += *v;
        } else if r.t >= cut && r.t < pause_end {
            n_pause += 1;
            sum_pause += *v;
        }
    }
    if n_push == 0 || n_pause == 0 {
        return None;
    }
    let dial_push = sum_push / n_push as f64;
    let dial_pause = sum_pause / n_pause as f64;
    let gf = fit_group(stream, group, listener, wants, k)?;
    let f = gf.fits.iter().find(|f| f.reading == channel)?;
    if f.error.is_some() {
        return None;
    }
    let r = f
        .relationships
        .iter()
        .find(|r| r.dial_tender == sender && r.dial_param == param)?;
    // a dial that did not move over the fit's window has no gain to hold a round against
    if !r.gain.is_finite() || !r.bar.is_finite() {
        return None;
    }
    let implied = r.gain * (dial_push - dial_pause);
    let agree = (shift - implied).abs() <= shift_bar + r.bar * (dial_push - dial_pause).abs();
    Some(Consistency {
        listener: listener.to_string(),
        channel: channel.to_string(),
        dial_tender: sender.to_string(),
        dial_param: param.to_string(),
        gain: r.gain,
        bar: r.bar,
        shift,
        shift_bar,
        dial_push,
        dial_pause,
        implied,
        agree,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream_fit::{fit as chain0_fit, h_for_arl0};

    // ─── The synthetic bench world, as stream rows ──────────────────────────────
    //
    // The chain-0 proof's world (stream_fit.rs): a node's readout is its own map of its
    // own dial plus the incoming edges' shares of the LOWER nodes' readouts (all pairs
    // i < j at 0.7 — the gains cascade 0.7, 1.19, 2.023, 3.439, 5.846 by distance); own
    // maps are (L − 50) / 100; noise σ = 0.01. Every tender keeps its own clock (lengths
    // 0.15–0.6 s), its dial carries a square-wave murmur of `delta` units around 50 with
    // its own period (2..6 trials; node 6 sparse). Here the rows are StreamRows in the
    // group's buffers, exactly what POST /stream receives on the estate.

    const N: usize = 6;
    const NEUTRAL: f64 = 50.0;
    const NOISE: f64 = 0.01;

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

    fn composed_gain(i: usize, j: usize) -> f64 {
        if i == j {
            return 1.0;
        }
        let mut s = 0.0;
        for m in j..i {
            s += 0.7 * composed_gain(m, j);
        }
        s
    }

    fn readout(dial: &[f64; N], i: usize) -> f64 {
        let mut r = (dial[i] - NEUTRAL) / 100.0;
        for j in 0..i {
            r += 0.7 * readout(dial, j);
        }
        r
    }

    fn square(period: u64, k: u64) -> f64 {
        if k % period < (period / 2).max(1) {
            1.0
        } else {
            -1.0
        }
    }

    fn tender(i: usize) -> String {
        format!("tender-{i}")
    }

    fn blank(id: &str) -> StreamRow {
        StreamRow {
            group_id: "g".into(),
            tender_id: id.to_string(),
            trial: 0,
            t: 0.0,
            state: "hold".into(),
            dials: Default::default(),
            readings: Default::default(),
            lease_phase: None,
        }
    }

    /// Fly the world into the buffers. `sender_round: Some((push_start, cut, pause_end))`
    /// adds a +10 dial-unit push on tender 1's dial over the push window (the round),
    /// everything else as the murmur says. Returns the buffers and every tender's last
    /// trial time.
    fn fly(delta: f64, until: f64, sender_round: Option<(f64, f64, f64)>) -> (Buffers, Vec<f64>) {
        let mut rng = Rng(0x5eed_1234_5678_9abc);
        let mut events: Vec<(f64, usize, usize)> = Vec::new();
        let mut noise: Vec<Vec<f64>> = (0..N).map(|_| Vec::new()).collect();
        for (i, noise_i) in noise.iter_mut().enumerate() {
            let mut t = 60.0 + 10.0 * i as f64;
            let mut k = 0;
            while t < until {
                events.push((t, i, k));
                noise_i.push(rng.gauss() * NOISE);
                t += rng.uniform(0.15, 0.6);
                k += 1;
            }
        }
        events.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut stream = Buffers::new();
        for i in 0..N {
            stream.insert(
                ("g".to_string(), tender(i)),
                TenderBuffer::new(tender(i), usize::MAX, f64::INFINITY),
            );
        }
        let mut dial = [NEUTRAL; N];
        let mut last = vec![0.0; N];
        for (t, i, k) in events {
            let murmur = if i == N - 1 {
                if k % 9 == 0 {
                    1.0
                } else {
                    0.0
                }
            } else {
                square((i + 2) as u64, k as u64)
            };
            let mut d = NEUTRAL + delta * murmur;
            if let Some((ps, c, _)) = sender_round {
                if i == 0 && t >= ps && t < c {
                    d += 10.0;
                }
            }
            dial[i] = d;
            let reading = readout(&dial, i) + noise[i][k];
            stream
                .get_mut(&("g".to_string(), tender(i)))
                .unwrap()
                .push(StreamRow {
                    trial: k as i64 + 1,
                    t,
                    dials: [("param_0".to_string(), d)].into_iter().collect(),
                    readings: [("objective_0".to_string(), reading)].into_iter().collect(),
                    ..blank(&tender(i))
                });
            last[i] = t;
        }
        (stream, last)
    }

    fn rel<'a>(fit: &'a ListenerFit, dial: &str) -> &'a Relationship {
        fit.relationships
            .iter()
            .find(|r| r.dial_tender == dial && r.dial_param == "param_0")
            .unwrap_or_else(|| panic!("no relationship for {dial}"))
    }

    // ─── The parameters ─────────────────────────────────────────────────────────

    #[test]
    fn the_parameters_are_derived_from_the_wants_and_the_measured_rate() {
        let w = Wants::default();
        // 2 rows/s, white residual, 7 columns, 30 relationships (6 tenders × 5 non-own dials)
        let p = FitParams::derive(&w, 1.0, 2.0, 0.0, 7, 30);
        assert_eq!(p.window_secs, 60.0);
        assert!(
            !p.window_capped,
            "the need (28 samples) fits under 60 s at 2/s"
        );
        // h sized so one side's ARL₀ is 2 · (30/1) · 3600 · 2 samples
        let want_h = h_for_arl0(1.0, 2.0 * 30.0 * 3600.0 * 2.0);
        assert!((p.h - want_h).abs() < 1e-9, "h {} vs {}", p.h, want_h);
        assert_eq!(p.rate, 2.0);
        assert_eq!(p.rate_eff, 2.0);
        let d = p.delay_secs_2sigma.expect("a 2σ move is above k = 1");
        assert!(d <= 30.0, "the delay {d} s meets X");
        assert_eq!(p.meets_notice, Some(true));

        // an autocorrelated residual counts fewer samples: the rate shrinks, h with it
        let q = FitParams::derive(&w, 1.0, 2.0, 0.5, 7, 30);
        assert!((q.rate_eff - 2.0 / 3.0).abs() < 1e-9);
        assert!(
            q.h < p.h,
            "fewer effective samples → smaller h: {} vs {}",
            q.h,
            p.h
        );
        assert_eq!(q.rho1, 0.5);

        // a slow listener whose need does not fit under the ceiling says so
        let s = FitParams::derive(&w, 1.0, 0.05, 0.0, 7, 30);
        assert!(
            s.window_capped,
            "4 × 7 / 0.05 = 560 s of need under a 60 s ceiling"
        );

        // a 2σ move at or below k is not noticeable: no delay promised
        let z = FitParams::derive(&w, 2.0, 2.0, 0.0, 7, 30);
        assert_eq!(z.delay_samples_2sigma, None);
        assert_eq!(z.meets_notice, None);
    }

    // ─── The resampling ─────────────────────────────────────────────────────────

    #[test]
    fn a_column_holds_its_last_applied_value_on_the_listeners_clock() {
        let rows = vec![
            StreamRow {
                trial: 1,
                t: 1.0,
                dials: [("param_0".to_string(), 10.0)].into_iter().collect(),
                ..blank("t")
            },
            StreamRow {
                trial: 2,
                t: 3.0,
                dials: [("param_0".to_string(), 20.0)].into_iter().collect(),
                ..blank("t")
            },
        ];
        let at = [0.5, 1.0, 1.5, 2.999, 3.0, 3.5];
        let v = column_values(&rows, "param_0", &at);
        assert_eq!(v, vec![10.0, 10.0, 10.0, 10.0, 20.0, 20.0]);
        // a dial the rows do not carry is nothing
        assert!(column_values(&rows, "param_9", &at).is_empty());
    }

    // ─── The fit on live rows ───────────────────────────────────────────────────

    #[test]
    fn the_fit_on_live_rows_reproduces_the_chain0_gains_and_bars() {
        let (stream, last) = fly(5.0, 400.0, None);
        let now = last[N - 1];
        let w = Wants::default();
        let gf = fit_group(&stream, "g", &tender(N - 1), &w, 1.0).expect("rows exist");
        let params = gf.params.expect("a fit ran");
        assert_eq!(params.window_secs, 60.0);
        assert_eq!(params.relationships, 30);
        assert_eq!(gf.fits.len(), 1, "one reading key on the bench");
        let f = &gf.fits[0];
        assert!(f.error.is_none(), "{:?}", f.error);
        assert!((100..=240).contains(&f.n), "60 s at ~2.7 rows/s: {}", f.n);
        assert_eq!(f.p, 7, "six dial columns and the intercept");
        assert_eq!(f.relationships.len(), 6);
        assert_eq!(f.window, (now - 60.0, now));
        assert!(f.n >= w.min_samples_per_column * f.p);

        // (a) every gain within k bars of the topology, per dial unit (× 100: the
        // model's gains are per (L − 50) / 100); the own column is 1
        for j in 0..N {
            let r = rel(f, &tender(j));
            assert_eq!(r.own, j == N - 1);
            let truth = composed_gain(N - 1, j) / 100.0;
            let bars = (r.gain - truth).abs() / r.bar;
            assert!(
                bars < 4.0,
                "dial {j}: gain {} vs {truth}, {bars} bars",
                r.gain
            );
        }
        // the upper triangle is zero: node 6's dial reaches nobody below it — but it IS
        // fitted for the lower listeners; check one
        let low = fit_group(&stream, "g", &tender(0), &w, 1.0).unwrap();
        for r in &low.fits[0].relationships {
            if !r.own {
                let bars = r.gain.abs() / r.bar;
                assert!(bars < 4.0, "node 1 hears nobody: {} at {bars} bars", r.gain);
            }
        }

        // (b) the residual's MAD within 20 % of σ under no change
        assert!(
            (f.sigma_short - NOISE).abs() <= 0.2 * NOISE,
            "MAD {} vs σ {NOISE}",
            f.sigma_short
        );
        assert!(
            f.sigma_long >= f.sigma_short,
            "floored at the short window's"
        );
        assert!(f.rho1.abs() < 0.2, "white under no change: {}", f.rho1);

        // the bars' formulas against the chain-0 module: the same rows, resampled by
        // hand, give the same gains and bars (the window — and every source — read
        // through the last row, as the module reads them)
        let listener_rows: Vec<StreamRow> = stream
            .get(&("g".to_string(), tender(N - 1)))
            .unwrap()
            .window(now - 60.0, f64::INFINITY);
        let at: Vec<f64> = listener_rows.iter().map(|r| r.t).collect();
        let mut rows: Vec<Vec<f64>> = vec![Vec::new(); at.len()];
        for j in 0..N {
            let src: Vec<StreamRow> = stream
                .get(&("g".to_string(), tender(j)))
                .unwrap()
                .window(now - 120.0, f64::INFINITY);
            for (i, v) in column_values(&src, "param_0", &at).into_iter().enumerate() {
                rows[i].push(v);
            }
        }
        let y: Vec<f64> = listener_rows
            .iter()
            .map(|r| r.readings["objective_0"])
            .collect();
        let direct = chain0_fit(&rows, &y).expect("the direct fit runs");
        for (r, d) in f.relationships.iter().zip(direct.coef.iter().skip(1)) {
            assert!((r.gain - d).abs() < 1e-12, "{} vs {}", r.gain, d);
        }
        for (r, s) in f.relationships.iter().zip(direct.se.iter().skip(1)) {
            assert!((r.bar - s).abs() < 1e-12, "{} vs {}", r.bar, s);
        }
        assert!((f.rest - direct.coef[0]).abs() < 1e-12);
    }

    #[test]
    fn the_long_window_sigma_never_sinks_below_the_short_one() {
        let (stream, last) = fly(5.0, 400.0, None);
        let _now = last[N - 1];
        let f = &fit_group(&stream, "g", &tender(N - 1), &Wants::default(), 1.0)
            .unwrap()
            .fits[0];
        assert!(f.sigma_long >= f.sigma_short - 1e-12);
        assert!(f.sigma_long < 10.0 * NOISE, "no change: {}", f.sigma_long);
    }

    #[test]
    fn too_few_samples_is_reported_in_the_modules_words_not_guessed() {
        let mut stream = Buffers::new();
        for i in 0..N {
            stream.insert(
                ("g".to_string(), tender(i)),
                TenderBuffer::new(tender(i), usize::MAX, f64::INFINITY),
            );
        }
        for trial in 0..5_i64 {
            for i in 0..N {
                stream
                    .get_mut(&("g".to_string(), tender(i)))
                    .unwrap()
                    .push(StreamRow {
                        trial,
                        t: 100.0 + trial as f64,
                        dials: [("param_0".to_string(), 50.0 + trial as f64)]
                            .into_iter()
                            .collect(),
                        readings: [("objective_0".to_string(), 0.1 * trial as f64)]
                            .into_iter()
                            .collect(),
                        ..blank(&tender(i))
                    });
            }
        }
        let gf = fit_group(&stream, "g", &tender(3), &Wants::default(), 1.0).unwrap();
        let f = &gf.fits[0];
        assert_eq!(f.n, 5);
        assert!(f.relationships.is_empty());
        let e = f.error.as_deref().expect("reported");
        assert!(e.contains("TooFewSamples"), "{e}");
        // no rows at all: None, and the view says count 0
        assert!(fit_group(&stream, "g", "nobody", &Wants::default(), 1.0).is_none());
        let v = view(&stream, "g", "nobody", None, &Wants::default(), 1.0);
        assert_eq!(v["count"].as_u64(), Some(0));
        assert!(v["fits"].as_array().unwrap().is_empty());
    }

    #[test]
    fn a_dial_that_did_not_move_is_not_a_column_and_says_so_with_an_infinite_bar() {
        // tender 5 holds its dial still: every listener's fit still runs, and that
        // relationship is reported with an infinite bar, never as a zero gain
        let (mut stream, _) = fly(5.0, 400.0, None);
        let still = stream.get_mut(&("g".to_string(), tender(5))).unwrap();
        let rows: Vec<StreamRow> = still
            .window(0.0, f64::INFINITY)
            .into_iter()
            .map(|mut r| {
                r.dials.insert("param_0".to_string(), NEUTRAL);
                r
            })
            .collect();
        *still = TenderBuffer::new(tender(5), usize::MAX, f64::INFINITY);
        for r in rows {
            still.push(r);
        }
        let f = &fit_group(&stream, "g", &tender(3), &Wants::default(), 1.0)
            .unwrap()
            .fits[0];
        assert!(f.error.is_none(), "{:?}", f.error);
        assert_eq!(f.relationships.len(), 6);
        let r = rel(f, &tender(5));
        assert!(r.bar.is_infinite(), "still dial: {:?}", r);
        assert_eq!(r.gain, 0.0);
        assert_eq!(f.p, 6, "five moving columns and the intercept");
        assert!(rel(f, &tender(0)).bar.is_finite());
    }

    #[test]
    fn the_view_shapes_the_fit_and_the_parameters() {
        let (stream, _) = fly(5.0, 400.0, None);
        let v = view(&stream, "g", &tender(N - 1), None, &Wants::default(), 1.0);
        assert_eq!(v["tender"].as_str(), Some(tender(N - 1).as_str()));
        assert_eq!(v["group"].as_str(), Some("g"));
        assert_eq!(v["count"].as_u64(), Some(6));
        let p = &v["params"];
        assert_eq!(p["window_secs"].as_f64(), Some(60.0));
        assert_eq!(p["k"].as_f64(), Some(1.0));
        assert!(p["h"].as_f64().unwrap() > 0.0);
        assert_eq!(p["relationships"].as_u64(), Some(30));
        assert_eq!(p["meets_notice"].as_bool(), Some(true));
        let fits = v["fits"].as_array().unwrap();
        assert_eq!(fits.len(), 1);
        assert_eq!(fits[0]["reading"].as_str(), Some("objective_0"));
        assert_eq!(fits[0]["p"].as_u64(), Some(7));
        let rels = fits[0]["relationships"].as_array().unwrap();
        assert_eq!(rels.len(), 6);
        assert_eq!(
            rels.iter()
                .filter(|r| r["own"].as_bool() == Some(true))
                .count(),
            1
        );
        for r in rels {
            assert!(r["gain"].as_f64().unwrap().is_finite());
            assert!(r["bar"].as_f64().unwrap() > 0.0);
        }
        // a reading key the rows do not carry: an empty fit list, said by name
        let none = view(
            &stream,
            "g",
            &tender(N - 1),
            Some("objective_9"),
            &Wants::default(),
            1.0,
        );
        assert!(none["fits"].as_array().unwrap().is_empty());
        assert_eq!(none["count"].as_u64(), Some(0));
    }

    // ─── The speaker-column consistency ─────────────────────────────────────────

    #[test]
    fn the_speaker_column_reproduces_the_round_within_both_bars() {
        // a round on tender 1: +10 dial units over [300, 330), neutral again over
        // [330, 360); every dial murmurs throughout
        let (stream, _) = fly(5.0, 400.0, Some((300.0, 330.0, 360.0)));
        let l = tender(N - 1);
        let rows: Vec<StreamRow> = stream
            .get(&("g".to_string(), l.clone()))
            .unwrap()
            .window(290.0, 370.0);
        let push: Vec<f64> = rows
            .iter()
            .filter(|r| r.t >= 300.0 && r.t < 330.0)
            .map(|r| r.readings["objective_0"])
            .collect();
        let pause: Vec<f64> = rows
            .iter()
            .filter(|r| r.t >= 330.0 && r.t < 360.0)
            .map(|r| r.readings["objective_0"])
            .collect();
        let med = |v: &[f64]| {
            let mut s = v.to_vec();
            s.sort_by(|a, b| a.total_cmp(b));
            s[s.len() / 2]
        };
        let mad = |v: &[f64], m: f64| {
            let mut d: Vec<f64> = v.iter().map(|x| (x - m).abs()).collect();
            d.sort_by(|a, b| a.total_cmp(b));
            d[d.len() / 2]
        };
        let shift = med(&push) - med(&pause);
        let shift_bar = ((mad(&push, med(&push)) * 1.4826).powi(2)
            + (mad(&pause, med(&pause)) * 1.4826).powi(2))
        .sqrt();
        assert!(shift > 0.4, "the round is heard: {shift}");

        let c = consistency(
            &stream,
            "g",
            &tender(0),
            "param_0",
            &l,
            "objective_0",
            300.0,
            330.0,
            360.0,
            shift,
            shift_bar,
            &Wants::default(),
            1.0,
        )
        .expect("both have rows");
        assert_eq!(c.listener, l);
        assert_eq!(c.dial_tender, tender(0));
        assert!(
            (c.dial_push - 60.0).abs() < 1.0,
            "push mean {}",
            c.dial_push
        );
        assert!(
            (c.dial_pause - 50.0).abs() < 1.0,
            "pause mean {}",
            c.dial_pause
        );
        assert!((c.implied - c.gain * (c.dial_push - c.dial_pause)).abs() < 1e-12);
        assert!(
            c.agree,
            "shift {shift} implied {} bars {} / {}",
            c.implied, c.shift_bar, c.bar
        );
        // the truth the fit should have read: the composed gain × the push, in model units
        let truth = composed_gain(N - 1, 0) / 100.0 * 10.0;
        assert!(
            (shift - truth).abs() < 0.15,
            "shift {shift} vs truth {truth}"
        );

        // a shift the fit cannot explain, three times the round's, disagrees
        let bad = consistency(
            &stream,
            "g",
            &tender(0),
            "param_0",
            &l,
            "objective_0",
            300.0,
            330.0,
            360.0,
            3.0 * shift,
            shift_bar,
            &Wants::default(),
            1.0,
        )
        .unwrap();
        assert!(!bad.agree);

        // no speaker rows in the windows: None, never a guess
        assert!(consistency(
            &stream,
            "g",
            "nobody",
            "param_0",
            &l,
            "objective_0",
            300.0,
            330.0,
            360.0,
            shift,
            shift_bar,
            &Wants::default(),
            1.0
        )
        .is_none());
        assert!(consistency(
            &stream,
            "g",
            &tender(0),
            "param_0",
            "nobody",
            "objective_0",
            300.0,
            330.0,
            360.0,
            shift,
            shift_bar,
            &Wants::default(),
            1.0
        )
        .is_none());
    }
}
