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
//! Nothing here moves a dial and nothing here writes: read-only on the buffers. The
//! alarm (the CUSUM fed the score, the aimed round) and the murmur arrived and arrive
//! in their own PRs.
//!
//! The murmur (the derived ripple, PR 4): every dial at rest taps a tiny pattern, so
//! every link is measured continuously from the first window on. The dial's page
//! derives the admissible ripple from the reference fits the alarm already reads —
//! per live relationship `listener <- dial`, a floor (the least ripple whose fitted
//! gain stands k bars from zero within X) and a ceiling (the largest that stays under
//! one σ per sample on that listener); the dial's floor is the max over its listeners,
//! its ceiling the min, and the ripple published is the ceiling — refused with its
//! numbers when the floor exceeds it. The idle pause (the slowest cadence that still
//! gives the alarm and the fit what they need within X and W) is a field of
//! [`FitParams`]. The ceiling is the unit σ today; a DECLARED band (a wish's band, a
//! guardrail, the own band over the own slope) replaces σ when one exists — none
//! exists yet, and that seam is not this PR's.

use std::collections::BTreeMap;

use crate::stream_fit::{self, StreamRow, TenderBuffer};

/// The stream as the buffers hold it, keyed (group, tender).
pub type Buffers = BTreeMap<(String, String), TenderBuffer<StreamRow>>;

/// The murmur's slice — the robots' `WATCH_SLICE_SECS`: the wake door's latency, the
/// one number the system already derives. The idle pause is published in whole
/// slices of this size, never below one; the robots' lane cites it.
pub const IDLE_PAUSE_SLICE_SECS: f64 = 0.5;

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
    /// The slowest murmur pattern the tender's index can name — the robots' patterns
    /// run periods 2..=7 trials. The chip rule "W holds at least two" of that slowest
    pub slowest_pattern_trials: u64,
    /// H: the horizon over which the fit KEEPS a gain — the buffer's age bound
    /// (`STREAM_MAX_AGE_SECS`, 1,200 s). The murmur's floor counts rate·H: the
    /// hum's job is holding the gain over the horizon the fit actually keeps,
    /// not identifying it within the alarm's notice deadline X (ruled 12-21).
    pub hold_horizon_secs: f64,
}

impl Default for Wants {
    fn default() -> Self {
        Self {
            notice_within_secs: 30.0,
            false_alarms_per_hour: 1.0,
            min_samples_per_column: 4,
            max_window_secs: 60.0,
            chip_secs: 3.0,
            slowest_pattern_trials: 7,
            hold_horizon_secs: stream_fit::STREAM_MAX_AGE_SECS,
        }
    }
}

/// The completion memory (ruled 12-21): per relationship, the listener's-clock
/// instant at which its reference FIRST became identifiable, remembered while
/// it stays so and spent the moment it does not — the next completion carries
/// a new instant. Per (group, listener, reading, dial tender, dial param): a
/// tender with two moving params completes them independently, and one param's
/// held state must never spend the sibling's instant. Alongside it, the edge's
/// best bars-from-zero ever read (the cover view's `walk_bar` — a property of
/// what the walk can do to the edge, kept across completions). Owned by the
/// page's state; the evaluation itself stays pure (`alarm_group` runs with a
/// throwaway, `alarm_group_with` records).
type CompletionKey = (String, String, String, String, String);

#[derive(Debug, Default)]
pub struct Completions {
    first: std::collections::HashMap<CompletionKey, f64>,
    best: std::collections::HashMap<CompletionKey, f64>,
    released: std::collections::HashSet<CompletionKey>,
}

impl Completions {
    /// Observe one relationship: identifiable → its first instant (remembered
    /// or newly stamped); not → `None`, and the memory is spent — unless the
    /// completion stands under a release, which a truth alarm keeps standing.
    pub fn observe(
        &mut self,
        key: CompletionKey,
        identifiable: bool,
        now: Option<f64>,
    ) -> Option<f64> {
        if !identifiable {
            // the release (ruled 12-26): a completion under a truth alarm is
            // not spent — the reference proved it can see a flip
            if !self.released.contains(&key) {
                self.first.remove(&key);
            }
            return None;
        }
        let now = now?;
        Some(*self.first.entry(key).or_insert(now))
    }

    /// The remembered instant, `None` while never-completed or held (the
    /// checks read the memory back).
    #[cfg(test)]
    pub fn at(&self, key: &CompletionKey) -> Option<f64> {
        self.first.get(key).copied()
    }

    /// Note the read's bars-from-zero; the best ever seen is kept (finite
    /// reads only — a degenerate bar says nothing about the edge).
    pub fn note_bars(&mut self, key: CompletionKey, bars: f64) {
        if !bars.is_finite() {
            return;
        }
        let best = self.best.entry(key).or_insert(bars);
        *best = best.max(bars);
    }

    /// The edge's best bars-from-zero ever read, `None` before any scored read.
    pub fn best_bar(&self, key: &CompletionKey) -> Option<f64> {
        self.best.get(key).copied()
    }

    /// A truth alarm on a completed edge (ruled 12-26): the reference
    /// proved alarmable — the CUSUM crossed on a relationship the completion
    /// rule calls identifiable. A completion standing under a release is not
    /// spent by the mixing, and the gate's hold does not bind the edge again;
    /// edges never completed hold exactly as before.
    pub fn release(&mut self, key: CompletionKey) {
        self.released.insert(key);
    }

    /// Whether the edge's completion stands under a release.
    pub fn is_released(&self, key: &CompletionKey) -> bool {
        self.released.contains(key)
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
    /// The idle pause a resting tender waits between its murmur's trials — the
    /// slowest cadence that still gives the alarm and the fit what they need within
    /// X and W: `min(X/(d+1), W/(min_samples_per_column·columns),
    /// W/(2·slowest_pattern_trials))`, floored DOWN to whole 0.5 s slices (the slice
    /// the robots already keep); `None` before the first evaluation (no columns —
    /// the robots' fallback covers it).
    pub idle_pause_secs: Option<f64>,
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
            // the idle pause: the slowest cadence that still gives the alarm and the
            // fit what they need within X and W — three terms, every one from numbers
            // this derivation already holds: the alarm's own (X/(d+1), absent when
            // the 2σ move is at or below k), the fit's need (W/(min samples per
            // column × columns)) and the chip rule (W holds at least two of the
            // slowest pattern: W/(2·P_max)). Floored DOWN to whole slices — the
            // robots' own (IDLE_PAUSE_SLICE_SECS) — and never below one. None before
            // the first evaluation: no columns, nothing to pace — the robots'
            // fallback covers it.
            idle_pause_secs: if columns == 0 {
                None
            } else {
                let mut terms = vec![
                    wants.max_window_secs / (wants.min_samples_per_column as f64 * columns as f64),
                    wants.max_window_secs / (2.0 * wants.slowest_pattern_trials as f64),
                ];
                if let Some(d) = delay_samples_2sigma {
                    terms.push(wants.notice_within_secs / (d + 1.0));
                }
                let raw = terms.iter().copied().fold(f64::INFINITY, f64::min);
                (raw.is_finite() && raw > 0.0).then(|| {
                    ((raw / IDLE_PAUSE_SLICE_SECS).floor() * IDLE_PAUSE_SLICE_SECS)
                        .max(IDLE_PAUSE_SLICE_SECS)
                })
            },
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
    /// bound), floored at the short window's — the alarm-era normalization, kept for
    /// the fit's view.
    pub sigma_long: f64,
    /// The same long-window robust scatter UNFLOORED — the regime finding's
    /// numerator, so a noise DROP in the long window reads below one.
    pub sigma_long_raw: f64,
    /// The rows the long-window σ was measured on (0 when the long window could not
    /// be aligned) — the regime finding's sample size.
    pub n_long: usize,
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
    fit_group_at(stream, group, listener, wants, k, None)
}

/// [`fit_group`] with the window ending at `t_end` on the listener's clock — excluded
/// — instead of through its last row: the alarm's reference fit reads the W before its
/// detection window, and never a row inside it.
fn fit_group_at(
    stream: &Buffers,
    group: &str,
    listener: &str,
    wants: &Wants,
    k: f64,
    t_end: Option<f64>,
) -> Option<GroupFit> {
    let buf = stream.get(&(group.to_string(), listener.to_string()))?;
    let now = match t_end {
        Some(t) => t,
        None => buf.last()?.t,
    };
    let w = wants.max_window_secs;
    // the window on the listener's clock, through its last row — or through t_end,
    // which it leaves out
    let t1 = t_end.unwrap_or(f64::INFINITY);
    let rows = buf.window(now - w, t1);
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
            if r.t >= t1 {
                break; // the rows are in time order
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
                sigma_long_raw: f64::NAN,
                n_long: 0,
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
                // the long trailing window: the whole buffer before the window's end,
                // explained by the gains just fitted — the regime's scatter, floored at
                // the short window's. Every column from its OWN tender's rows, as in
                // the short window.
                let (long_at, long_y): (Vec<f64>, Vec<f64>) = buf
                    .iter()
                    .filter(|r| r.t < t1)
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
                let sigma_long_raw = if residual_long.len() > 1 {
                    stream_fit::robust_scatter(&residual_long)
                } else {
                    sigma_short
                };
                let sigma_long = if residual_long.len() > 1 {
                    sigma_long_raw.max(sigma_short)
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
                    sigma_long_raw,
                    n_long: residual_long.len(),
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

// ─── The alarm: the CUSUM fed the score ────────────────────────────────────────
//
// Per relationship (listener ← dial): the input is the SCORE — the dial's own
// movement the other moving dials do not explain, times the leftover. Concretely:
// the dial's column fitted on every OTHER moving column (free, with an intercept)
// over the scored detection rows — with no other columns the fit is the intercept
// alone — its residual is x̃; the reading with this dial's REFERENCE share taken
// out, re-fitted on the others the same way, its residual is r; the fed input is
// z = x̃ · r / (σ · √S) with S = mean(x̃²) — a change on ANY other dial is
// absorbed by the fits, never demodulated along. Every scoreable row is fed
// through the weighted update: the row's evidence and its allowance both scale
// with its information w = x̃²/S — a row at rest adds exactly nothing, and no row
// is skipped for being at rest. Under no change z is white with scatter 1; under
// a gain change Δg its mean is w·Δg·√S/σ — for a square murmur exactly Δg·a/σ.
//
// The unit σ is the REFERENCE window's own scatter (the fit's σ_short): it ends
// where the detection window begins, so it is frozen by construction — a change
// inside the detection window cannot move the unit the input is scaled by, while
// a noise-regime change is followed within one reference window (σ_long would
// take ~10 min).
//
// The regime gate: the fed input's scatter (z_sd) against the reference window's
// own residual scatter measured the same way (f.rms / f.sigma_short — both in
// units of σ; under a stable regime the two agree, autocorrelation inflating both
// alike), and the MOVE's t. The score's model is z_i = μ·w_i + noise of variance
// c·w_i: a move is μ ≠ 0, a noise-regime change is c ≠ 1. The bars DERIVE from
// the circumstances at every evaluation — the holder's catch: derive from
// circumstances the timings. The scatter bar is 1 + GATE_Z·√(1/(2·n_eff) +
// 1/(2·n_ref_eff)) with n_eff the WEIGHTS' effective count — (Σw)²/Σw²,
// AR(1)-discounted — the concentrated input's own sample size. The t is the
// input's mean per unit excitation (z_mean — Σz/Σw, and Σw = n: the CUSUM's own
// currency, comparable to k) over its standard error: t = z_mean·√n_rows_eff/σ̂,
// with σ̂² = Σ(z_i − z_mean·w_i)²/w_i / n the residual scatter around the fitted
// mean — the current regime's c, read from the window itself, every row one
// unit-scale term whatever its weight. The t bar is the Student-t quantile at
// the normal's GATE_Z level for ν = n_rows_eff − 1 degrees of freedom,
// GATE_Z + (GATE_Z³ + GATE_Z)/(4ν) ≈ 5.41 on the bench. Held while the input's
// scatter is beyond the scatter bar AND |t| < t_bar: the noise grew while the
// mean stayed within five standard errors of the CURRENT noise — noise moved,
// not a dial. Because σ̂ is estimated from the same window, a jump's scale
// cancels in the t: under no move t ≈ N(0,1) through a ×3 jump as through none,
// and a move's own footprint — the model's mean — never inflates σ̂. A move
// therefore reads its size in σ units per unit excitation times √n_rows_eff: the
// bench's 2.8σ move reads ≈ 25 on a dense dial and ≈ 25 on a 1-in-9 dial at the
// same amplitude in the CUSUM's currency (≈ 7 at the dense dial's amplitude —
// the sparse dial's excitation is smaller by √f), against a bar of ≈ 5.4. A
// held relationship's CUSUM is computed and shown, but `crossings` skips it —
// the latch, the log line and `aimed` never see it; the hold lasts exactly while
// the input reads unwhite, and the edges resume by themselves once the unit has
// followed. The gate reports secs_x2, the engagement time a ×2 jump needs at the
// relationship's own rate, its own n_eff, σ̂ and the t's ν (n_rows_eff). The long
// window's UNFLOORED scatter against the reference window's own is the Regime
// finding, report-only — it holds nothing. The state also carries the long
// room's scale band for z_sd — its centre (the two fits' degrees of freedom) and
// the half-width of its two errors — so the check under no change reads the
// numbers, never a bare factor.
//
// Known limits, by design: (1) inside a noise jump the hold takes what the t
// cannot tell from noise — a move whose size per unit excitation is under
// GATE_Z standard errors of the CURRENT noise. By CI's numbers (PR 2d): under
// a ×3 jump the 1-in-9 dial's δ-2 move reads t 6.2 — released — and its δ-1
// move ≈ 3.1 — held; the boundary sits at ≈ 0.76 in the CUSUM's currency there,
// under k = 1: a move the CUSUM could not trip on anyway. Under a ×9 jump the
// boundary is ≈ 2.3, above k. A move past the bar goes through the jump, dense
// or concentrated, its dz inflated by the stale unit until the unit follows.
// Outside a jump nothing is held — the scatter bar is not cleared. (The mean
// share the gate read before collapsed to ≈ √f on a
// concentrated dial — the resting rows carry z ≈ 0, noise included — and held
// every tripping move there in every regime: the review's major on PR 2c. The
// lean tried next did not concentrate — its noise kept sd ≈ 0.6 at every n —
// so no 5-SE bar held noise and released a sparse dial's move at once: CI's
// numbers, PR 2d. The t cures both: the move is the model's mean, the noise its
// residual.) (2) the hold needs the fed rows to see the new noise — secs_x2,
// about 10 s at ~2.7 rows/s for a ×2 jump; (3) a jump that never clears the
// scatter bar rides the unit un-held; (4) a concentrated window pays more
// false-alarm budget than the ARL formula sizes — the soak room measures it;
// h is never bent.
//
// FORMING and ABSENCE — the alarm knows when it cannot decide. The reference
// window is [now − X − W, now − X) on the listener's clock; it is FORMING while
// it is not seen from its start by BOTH buffers — the listener's first row or the
// dial's first row lies inside the window (a tender that began publishing inside
// it). While forming the relationship has no CUSUM, the row says which buffer and
// how far — (window.end − the later first row)/W of the window observed — and the
// group counts its forming relationships: the door's one-line answer to "is the
// alarm live yet?". The first minutes of a probe cell are this state: the gate
// room of 12-17 heard 50 alarms on a half-formed reference (σ̂ 13–44 while the map
// formed) and none after the first whole window. A gap INSIDE the window is not
// forming (the fit tolerates gaps); a buffer trimmed by the age bound is not
// forming — its first row predates the window while the buffer holds more than
// X + W = 90 s of rows: 2,400 rows at up to ≈ 26 rows/s, 1,200 s of age. ABSENCE:
// a tender of the group with no rows over the reference window is not a column and
// has no relationship to evaluate; it is LISTED — one row per param of its latest
// row — with the row that says so ("no rows over the reference window: last row
// at t", or "first row at t, none yet in the window" for a tender that began after
// it), cusum None, forming None; `crossings` never sees it. The limit, written: a
// tender that has NEVER published has no buffer and cannot be listed by the engine
// — the rounds know it through the api; the alarm cannot. A tender gone quiet keeps
// its buffer for the age bound (1,200 s) and then leaves the stream altogether.
//
// The reference window ends where the detection window begins, so the pre-change
// samples inside the detection window are scored against a clean map and never
// accumulate toward the wrong side; the fit's own sliding window (`fit_group`, the
// map's RE-estimate) is left as it is — W bounds the re-estimate, never the
// detection. A change the reference window has absorbed is silent: the map has
// re-estimated.
//
// The dial's center — the midhinge of its values over the REFERENCE window alone —
// and its loudest excursion survive only as the `aimed` fallback's rest and
// amplitude when no curve knows better; neither is an input to the alarm. The own
// dial has no CUSUM: the budget is shared over the cross relationships, and the
// own curve is the rounds' business.
//
// The latch is fed by the walk view — polled by every tender at every idle trial;
// `GET /fit` reads it and never writes it.
//
// The evaluation is a pure function of the buffers (no state to lose); the ONE piece
// of state is the latch — which episodes were spoken and when — so an episode speaks
// once and stays aimed while the map's windows still touch the change.

/// How long a spoken alarm stays aimed: the fit's window plus the detection window —
/// the span over which the map's own windows still touch the change.
pub fn hold_secs(wants: &Wants) -> f64 {
    wants.max_window_secs + wants.notice_within_secs
}

/// The regime finding, report-only: the long window's scatter against the reference
/// window's own. It says "the long window's noise differs from the reference
/// window's" and holds nothing — the gate on the fed input is what holds.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct Regime {
    /// The UNFLOORED long window's scatter against the reference window's own —
    /// above 1 the long window's noise grew, below 1 it shrank.
    pub ratio: f64,
    /// |ln ratio| beyond five standard errors of the two scatters' estimates (the
    /// MAD estimator's relative variance, 1.36 a row, enters the sample sizes).
    pub changed: bool,
    /// The bar `changed` reads: five standard errors of the two scatters'
    /// estimates, in ln units — carried so the finding's number is in the view,
    /// never silent. Its derivation sits at the computation.
    pub bar: f64,
}

/// The regime gate's one set constant: the bars' z — how many standard errors the
/// fed input's scatter and lean may sit from white before the gate reads a regime
/// change. The bars themselves derive from the circumstances at every evaluation —
/// the sample sizes seen, the residual's autocorrelation, k (the holder's catch:
/// derive from circumstances the timings).
pub const GATE_Z: f64 = 5.0;

/// The regime gate's read of one relationship at one evaluation. The bars are
/// derived, not set: with few fed rows they sit wide (two noisy rows prove
/// nothing), and they tighten as the window fills. `held` withholds the
/// relationship's crossings while it lasts.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct Gate {
    /// The fed input's scatter against the reference window's own residual
    /// scatter, both in units of σ: z_sd / (f.rms / f.sigma_short).
    pub ratio: f64,
    /// The move's t: the input's mean per unit excitation — z_mean = Σz/Σw, and
    /// Σw = n — over its own standard error, z_mean·√n_rows_eff/σ̂, with σ̂² the
    /// residual scatter around the FITTED mean, Σ(z_i − z_mean·w_i)²/w_i / n
    /// over the rows with w_i > 0. The score's own model is z_i = μ·w_i + noise
    /// of variance c·w_i: a move is μ ≠ 0, a noise-regime change is c ≠ 1. The
    /// move's footprint is modelled, not counted as scatter — so a 7σ push on
    /// nine rows of a 1-in-9 dial does not inflate its own noise estimate (the
    /// mean share's and the lean's fault). Under no move t ≈ N(0,1) whatever c
    /// — the jump's scale cancels in σ̂ — and whatever the weights: every row's
    /// (z_i − μw_i)²/w_i is one unit-scale term, so σ̂² pools the whole window.
    /// A move's t is its size in the CUSUM's own currency (μ, comparable to k)
    /// times √n_rows_eff over σ̂. NaN with neither residual noise nor mean
    /// (nothing to read); ±∞ with a mean and no residual noise (a noiseless
    /// one-directional input — never held).
    pub t: f64,
    /// The t bar: the Student-t quantile at the normal's GATE_Z level for
    /// ν = n_rows_eff − 1 degrees of freedom (Cornish–Fisher, first order):
    /// GATE_Z + (GATE_Z³ + GATE_Z)/(4ν) — ≈ 5.41 on the bench; +∞ when ν ≤ 0
    /// (two rows prove nothing). Held when ratio > scatter_bar AND |t| < t_bar:
    /// the input is wide and its mean is under GATE_Z standard errors of the
    /// CURRENT noise — noise moved, not a dial. Inside a jump only a move that
    /// small is held with it, and no statistic could tell that move from noise.
    pub t_bar: f64,
    /// The input's own noise scale around its fitted mean, in units of σ — the
    /// current regime's c (≈ 1 when the unit is right, ≈ 3 under a ×3 jump),
    /// read from the window's own residuals.
    pub sigma_hat: f64,
    /// The scatter bar: 1 + GATE_Z·√(1/(2·n_eff) + 1/(2·n_ref_eff)), with n_eff
    /// the weights' effective count — (Σw)²/Σw², AR(1)-discounted — and n_ref_eff
    /// the reference window's row count, AR(1)-discounted. Beyond it the input's
    /// noise — not a dial — has moved.
    pub scatter_bar: f64,
    /// The weights' effective count — (Σw)²/Σw² × the AR(1) factor: how many
    /// rows the input's evidence really occupies. The concentrated input's own
    /// sample size, and the scatter bar's.
    pub n_eff: f64,
    /// The AR(1)-discounted row count, fed·(1−ρ₁)/(1+ρ₁): the t's degrees of
    /// freedom (less one) — Σz's scatter and σ̂²'s both sit on it, whatever the
    /// weights.
    pub n_rows_eff: f64,
    /// The engagement time for a ×2 noise jump, in seconds:
    /// fed·(scatter_bar²−1)/(3·rate) — how long the hold needs to see the new
    /// noise at the relationship's own rate.
    pub secs_x2: f64,
    /// True when ratio > scatter_bar and |t| < t_bar: the input is wide AND its
    /// mean is within GATE_Z standard errors of zero — the noise moved while no
    /// move shows through it.
    pub held: bool,
}

/// Which way the dial's share moved at the crossing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Up,
    Down,
}

impl From<stream_fit::Drift> for Direction {
    fn from(d: stream_fit::Drift) -> Self {
        match d {
            stream_fit::Drift::Up => Direction::Up,
            stream_fit::Drift::Down => Direction::Down,
        }
    }
}

/// One tap the dial's own rows show: the instant the held value changed, and
/// what it changed from and to. The fit's input column IS these rows — no new
/// sensor, no new plumbing.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct TapStep {
    pub t: f64,
    pub from: f64,
    pub to: f64,
}

/// The attribution record (the known taps, ruled 2026-12-28): the trip the
/// delayed-column re-run explains away. Carried on the Alarm; the latch never
/// counts an attributed episode against the budget and never answers it with an
/// aimed pass.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Attribution {
    /// The pair's propagation lag the re-run shifted by, in seconds — derived
    /// from the two columns the evaluation already holds (the best-aligning
    /// shift, capped by W), never a picked window.
    pub lag: f64,
    /// The re-run's own run-mean shift (σ): the drift the delayed model still
    /// carries. Within the CUSUM's allowance k on an attributed trip.
    pub rerun_dz: f64,
    /// The taps on the manifest, from the dial's own rows.
    pub steps: Vec<TapStep>,
}

/// The attribution evaluation's whole decision, for the debug line (patch 1):
/// every condition's value beside the verdict, so a room's close read says
/// why each counted alarm stood — never a guess. The rule is a chain (no dial
/// buffer → no lag → no speaking re-run), so a value exists only up to the
/// point the chain stopped; the line prints what exists.
#[derive(Debug, Clone, PartialEq)]
pub struct AttrDiag {
    /// The first failed condition, in the rule's own evaluation order.
    pub verdict: AttrVerdict,
    /// The pair's derived lag; `None` when no lag was found.
    pub lag: Option<f64>,
    /// The delayed-column re-run's own shift; `None` when the re-run could
    /// not speak.
    pub rerun_dz: Option<f64>,
    /// The CUSUM's allowance the re-run is held against.
    pub k: f64,
    /// The manifest window [since − lag, last detection instant], when a lag
    /// was found.
    pub window: Option<(f64, f64)>,
    /// Taps found on the manifest window.
    pub taps: usize,
}

/// The attribution rule's verdicts, in its own evaluation order.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AttrVerdict {
    Attributed,
    NoDialBuffer,
    NoLag,
    RerunUnavailable,
    OverAllowance,
    ManifestEmpty,
}

/// The verdict for one evaluation, in the rule's own order: the allowance is
/// checked before the manifest, so a trip failing both names the allowance.
/// Pure, so the order is pinned by a test rather than by a fixture.
fn attr_verdict(within: bool, manifested: bool) -> AttrVerdict {
    if within && manifested {
        AttrVerdict::Attributed
    } else if !within {
        AttrVerdict::OverAllowance
    } else {
        AttrVerdict::ManifestEmpty
    }
}

/// The short-run guard's minimum detection-run length (patch 2 §1, PROPOSED
/// 2027-01-01, NOT ruled): a detection run shorter than this refuses the gain
/// re-estimate — the standing estimate is kept and the alarm's gain reading is
/// marked "insufficient data". Room A's REAL alarm #1 had exactly 5 rows, so
/// the threshold interacts with real alarms and cannot be tuned on n=2. The
/// fail-safe default stands (source doctrine, verbatim): an untrusted reading
/// leaves the alarm standing counted, and the guard never touches detection.
pub const MIN_RUN_ROWS: usize = 5;

/// One click is one unit of the fit's input column (the dial in clicks); within
/// a click the row's true phase lies anywhere in the step, uniformly — variance
/// step²/12 = 1/12 per row. The 12-26 unit floor's own quantization logic,
/// applied to the least-squares denominator: a run whose recorded movement is
/// ~0 still denominators at its rows' grid variance, so it cannot explode.
const CLICK_GRID_VARIANCE: f64 = 1.0 / 12.0;

/// The run's gain re-estimate over [since, the window's end): the least-squares
/// change on the dial's own movement, on top of the standing estimate — the
/// exact value the change implies, no centre in it. Pure, so the short-run
/// guard's tests pin the arithmetic itself rather than a fixture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GainReading {
    /// The gain the run implies, on top of `gain_old` — `gain_old` itself when
    /// the run is too short and the computation is refused.
    pub gain_new: f64,
    /// The least-squares denominator Σ(dial²) over the run, before the floor.
    pub denom: f64,
    /// Whether the run was too short to trust the re-estimate (patch 2 §1).
    pub insufficient_data: bool,
}

/// `run` holds the fed samples in order: (t, z, the partial residual, the
/// dial's partialled movement).
pub fn gain_reestimate(gain_old: f64, run: &[(f64, f64, f64, f64)]) -> GainReading {
    let denom: f64 = run.iter().map(|s| s.3 * s.3).sum();
    if run.len() < MIN_RUN_ROWS {
        // refuse the computation: the standing estimate stands and the reading
        // says so — the alarm itself is untouched (the fail-safe default)
        return GainReading {
            gain_new: gain_old,
            denom,
            insufficient_data: true,
        };
    }
    let numer: f64 = run.iter().map(|s| s.3 * s.2).sum();
    // floor the denominator at the rows' own click-grid variance so a run whose
    // dial barely moved apart from the others cannot explode (room B recorded
    // gain_new = −2.21 on a 4-row run where normal gains are ~0.02)
    let denom_eff = denom.max(run.len() as f64 * CLICK_GRID_VARIANCE);
    GainReading {
        gain_new: gain_old + numer / denom_eff,
        denom,
        insufficient_data: false,
    }
}

/// What one relationship's alarm says at one evaluation.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Alarm {
    pub group: String,
    pub listener: String,
    pub reading: String,
    pub dial_tender: String,
    pub dial_param: String,
    pub direction: Direction,
    /// The episode's first crossing — the detection time — on the listener's clock.
    pub at: f64,
    /// The latest crossing inside the detection window (the CUSUM re-crosses while
    /// the shift persists), on the listener's clock.
    pub last_crossing: f64,
    /// Where the run that first crossed began — the change-point estimate, on the
    /// listener's clock.
    pub since: f64,
    /// The demodulated shift over [since, the window's end), in σ_long units.
    pub dz: f64,
    /// The reference fit's gain for the relationship (reading units per dial unit),
    /// its bar, and the gain the run implies.
    pub gain_old: f64,
    pub bar: f64,
    /// The gain the run implies, over [since, the window's end), on top of gain_old —
    /// the run's least-squares change. Under the short-run guard (patch 2 §1) a
    /// too-short run keeps `gain_old` here and marks the reading below.
    pub gain_new: f64,
    /// The least-squares denominator Σ(dial²) over the detection run, before the
    /// guard's floor — logged per alarm (patch 2 §3) so short-run artifacts are
    /// read directly instead of inferred. Log-only: the walk view stays
    /// byte-identical.
    #[serde(skip)]
    pub gain_denom: f64,
    /// The short-run guard's mark (patch 2 §1): the detection run was shorter
    /// than [`MIN_RUN_ROWS`], the re-estimate was refused and the standing
    /// estimate kept. The alarm stands counted regardless (the fail-safe
    /// default); serialized only when it binds, so pages stay byte-identical
    /// otherwise.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub gain_insufficient_data: bool,
    /// The unit in force: the reference window's scatter — the fit's σ_short, which
    /// ends where the detection window begins, so a change inside it cannot move the
    /// unit the input is scaled by — floored at the click grid the dial rides
    /// (|gain|·step/√12); the fit's own scatter is kept beside it in [`Alarm::sigma_fit`].
    pub sigma: f64,
    /// The fit's σ_short as the reference window read it, before any floor —
    /// the replay reads the floor's binding from this.
    pub sigma_fit: f64,
    /// √S — the RMS of the dial's movement the other moving dials do not explain
    /// over the detection window. With [`Alarm::sigma`] it forms the σ yardstick
    /// (unit × √excitation) the diag line logs per alarm (patch 2 §3), so
    /// relative σ values convert back to absolute ones. Log-only.
    #[serde(skip)]
    pub excitation: f64,
    /// The dial's center the demodulation measured against, and its loudest
    /// excursion over the detection window — the aimed levels' rest and amplitude
    /// when no curve knows better.
    pub center: f64,
    pub excursion: f64,
    /// Samples the run counted; the detection window's fed and skipped counts; the
    /// crossings inside it (the CUSUM resets at each).
    pub run_samples: usize,
    pub fed: usize,
    /// The detection rows not fed — at the dial's center, or not scoreable (no
    /// reading, a column without a value).
    pub skipped: usize,
    pub crossings: usize,
    /// The engine's wall clock when the latch first held this episode.
    pub latched_at: f64,
    /// The attribution when the trip was the tender's own doing (the known taps,
    /// the delayed-column re-run): `None` on a counted alarm. The view carries it
    /// so a replay reads the whole decision from the log alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attributed: Option<Attribution>,
    /// The attribution evaluation's whole decision (patch 1's debug line).
    /// Skipped in the page JSON — the walk view stays byte-identical; the
    /// line rides the log only.
    #[serde(skip)]
    pub attr_diag: AttrDiag,
}

/// The CUSUM's state of one relationship at one evaluation.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct CusumState {
    pub k: f64,
    pub h: f64,
    pub s_pos: f64,
    pub s_neg: f64,
    /// [start, end) of the detection window, on the listener's clock.
    pub window: (f64, f64),
    /// The detection rows fed to the CUSUM — every scoreable row is fed, at rest or
    /// not; a row at rest carries no evidence and pays no allowance.
    pub fed: usize,
    /// The detection rows not scoreable: no reading, a column without a value.
    pub skipped: usize,
    pub crossings: usize,
    /// The regime gate's read of this relationship: the bars derived from the
    /// circumstances, and whether the hold stands. While `gate.held`, the CUSUM
    /// is computed and shown but `crossings` withholds it.
    pub gate: Gate,
    /// The fed input's excitation — √S, the RMS of the dial's movement the other
    /// moving dials do not explain, in dial units. Every fed relationship has some.
    pub excitation: f64,
    /// The fed input's mean and scatter, in units of the alarm's σ — white under
    /// no change (the mean near zero, the scatter near one); a biased or inflated
    /// input shows here before any crossing does. The mean is also the move per
    /// unit excitation, Σz/Σw with Σw = n — the CUSUM's own currency, comparable
    /// to k: under k the CUSUM's drift points away from crossing, whatever the
    /// gate says.
    pub z_mean: f64,
    pub z_sd: f64,
    /// The long room's scale band for z_sd — the numbers the check reads, never
    /// a bare factor: the centre the two fits' degrees of freedom put under it,
    /// √(((n − p_det)/n)·(n_ref/(n_ref − p_ref))) with (n, p_det) the partial
    /// fit's and (n_ref, p_ref) the reference fit's (≈ 0.98 on the bench), and
    /// the half-width of its two named errors, GATE_Z·√(1/(2·n_eff) + 1.36/n_ref_eff)
    /// — the window's internal scatter and the unit's own (a MAD estimate:
    /// relative variance 1.36/n per row). ≈ 0.61 on the bench, against the
    /// offline probe's widest departure 0.43.
    pub band_centre: f64,
    pub band_half: f64,
    pub last: Option<Alarm>,
}

/// One relationship's alarm state in the view: the CUSUM, or why there is none.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct RelationshipAlarm {
    pub dial_tender: String,
    pub dial_param: String,
    pub cusum: Option<CusumState>,
    pub why: Option<String>,
    /// THE COMPLETION RULE (ruled 12-21): a flip of the reference gain would move
    /// the residual at least k·σ per sample — |gain| ≥ k·√n/2 bars from zero,
    /// the CUSUM's own requirement — with the window's samples at least the fit's
    /// minimum: the fit's own word that the relationship is ALARMABLE. A state,
    /// never a clock: false → the CUSUM holds (no count, no alarm on a guess);
    /// true → it counts.
    pub identifiable: bool,
    /// When this relationship first became identifiable (the listener's clock),
    /// remembered while it stays so; `None` while it is not — "never" is a
    /// declared outcome, published as null.
    pub complete_at: Option<f64>,
    /// The fraction of the reference window observed while it is still forming —
    /// the window not yet seen from its start by both buffers; `None` when the
    /// reference is whole (live) or the row is not a relationship the alarm scores.
    pub forming: Option<f64>,
    /// The reference fit's gain for this relationship, as the evaluation read it —
    /// the murmur's by-product handed to the dial's page in the same pass (kept off
    /// the wire: the fit view's shape is not this PR's). `None` on every row that
    /// has no live relationship behind it.
    #[serde(skip)]
    pub gain: Option<f64>,
    /// The unit in force when the relationship was read — the reference window's
    /// scatter, the alarm's σ. The murmur's other by-product.
    #[serde(skip)]
    pub sigma: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ListenerAlarm {
    pub reading: String,
    pub error: Option<String>,
    pub relationships: Vec<RelationshipAlarm>,
}

/// One listener's alarm evaluation against one reference fit.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct GroupAlarm {
    pub listener: String,
    /// The reference window — the fit the residual is measured against.
    pub reference: (f64, f64),
    /// The detection window — [start, end] through the listener's last row, the rows
    /// the CUSUM was scored on (the reference window is [start, end), as the fit
    /// reads it, and ends where this one begins).
    pub detection: (f64, f64),
    /// Derived from the reference fit's own rate and columns.
    pub params: Option<FitParams>,
    /// How many of the listener's relationships are still forming their reference —
    /// the door's one-line answer to "is the alarm live yet?": zero when it is.
    pub forming: usize,
    /// The regime finding from the reference fit — the long window's scatter against
    /// the reference window's own. `None` when the fit has no σ.
    pub regime: Option<Regime>,
    /// The regime gate's one set constant (GATE_Z); the bars derive from the
    /// circumstances at every evaluation and each relationship carries its own.
    pub gate: f64,
    pub fits: Vec<ListenerAlarm>,
    /// Why no evaluation ran (no rows in the reference window); `None` when it ran.
    pub error: Option<String>,
}

/// The quartiles of sorted values by nearest rank — (Q1, Q3): their midpoint (the
/// midhinge) is a pattern's center — the `aimed` fallback's rest, not an input to
/// the alarm.
fn quartiles(sorted: &[f64]) -> (f64, f64) {
    if sorted.is_empty() {
        return (f64::NAN, f64::NAN);
    }
    let q = |f: f64| sorted[((sorted.len() as f64 - 1.0) * f).round() as usize];
    (q(0.25), q(0.75))
}

/// One moving column of the reference fit, resampled on the detection rows, with
/// the pattern's center as the reference window saw it — the `aimed` fallback's
/// rest, nothing more.
struct Moving {
    /// The dial's value at each detection timestamp; empty when the tender's rows do
    /// not carry the dial over them.
    values: Vec<f64>,
    center: f64,
}

/// A reference window still forming: which buffer's first row lies inside the window,
/// where it begins, and how much of the window is observed.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Forming {
    /// The listener's rows begin inside the window (else the dial's do).
    listener: bool,
    /// The later of the two buffers' first rows, on the listener's clock.
    first_t: f64,
    /// The share of the window seen so far, in [0, 1] — 0 when nothing of it is, 1 when it is whole.
    fraction: f64,
}

/// The reference window's forming state for one relationship: `Some` while the window
/// is not observed from its start by BOTH buffers (a tender that began publishing
/// inside it), with the observed fraction `(window.end − the later first row) / W`;
/// `None` when the window is whole on both sides. The caller has asked whether a first
/// row lies inside the window; this measures how far the window is: the later of the
/// two buffers is the one the window waits for, and the row names it.
fn forming_of(
    reference: (f64, f64),
    window_secs: f64,
    first_listener: Option<f64>,
    first_dial: Option<f64>,
) -> Option<Forming> {
    let (first_l, first_d) = (first_listener?, first_dial?);
    let (listener, later) = if first_l >= first_d {
        (true, first_l)
    } else {
        (false, first_d)
    };
    (later > reference.0).then(|| Forming {
        listener,
        first_t: later,
        fraction: ((reference.1 - later.max(reference.0)) / window_secs).clamp(0.0, 1.0),
    })
}

/// The forming row's `why`: which buffer and how far.
fn forming_why(f: &Forming) -> String {
    let whose = if f.listener {
        "the listener's rows"
    } else {
        "the dial's rows"
    };
    let pct = (f.fraction * 100.0).round() as usize;
    format!(
        "reference forming: {whose} begin at {:.1} — {pct} % of the window observed",
        f.first_t
    )
}

/// The silent dial's `why`: it was there and went quiet before the window, or it began
/// after the window and has no row inside it yet.
fn absent_why(tbuf: &TenderBuffer<StreamRow>, reference: (f64, f64)) -> String {
    let first = tbuf.first().map_or(f64::NAN, |r| r.t);
    if first >= reference.1 {
        return format!("first row at {first:.1}, none yet in the window");
    }
    // the last row before the window — the buffer's own last when it went quiet
    let last = tbuf
        .iter()
        .filter(|r| r.t < reference.0)
        .last()
        .map_or(first, |r| r.t);
    format!("no rows over the reference window: last row at {last:.1}")
}

/// The param a silent dial's row carries when its latest row has no dial.
const ABSENT_PARAM: &str = "unknown";

/// The rows for the group's buffers the caller found absent from the evaluation — a
/// tender with rows but none over the reference window: one row per param of its
/// latest row (one, `ABSENT_PARAM`, when it carries none), `cusum` None, `forming`
/// None, the `why` from `absent_why`. The tender is the stream's key — never the
/// buffer's own name, which the engine fills as `group/tender`.
fn absent_rows(
    absent: &[(&str, &TenderBuffer<StreamRow>)],
    reference: (f64, f64),
) -> Vec<RelationshipAlarm> {
    let mut out = Vec::new();
    for (tender, tbuf) in absent {
        let latest = tbuf.last().expect("a listed buffer has a row");
        let mut params: Vec<String> = latest.dials.keys().cloned().collect();
        if params.is_empty() {
            params.push(ABSENT_PARAM.to_string());
        }
        let why = absent_why(tbuf, reference);
        for param in params {
            out.push(RelationshipAlarm {
                dial_tender: tender.to_string(),
                dial_param: param,
                cusum: None,
                why: Some(why.clone()),
                identifiable: false,
                complete_at: None,
                forming: None,
                gain: None,
                sigma: None,
            });
        }
    }
    out
}

/// Evaluate the alarm for one listener against the group: the reference fit over the
/// W before the detection window, the CUSUM over the detection window per cross
/// relationship and reading key. `None` when the listener has no rows in the group.
pub fn alarm_group(
    stream: &Buffers,
    group: &str,
    listener: &str,
    reading: Option<&str>,
    wants: &Wants,
    k: f64,
) -> Option<GroupAlarm> {
    // the pure read: a throwaway memory — nothing remembered, nothing spent
    alarm_group_with(
        stream,
        group,
        listener,
        reading,
        wants,
        k,
        &mut Completions::default(),
    )
}

/// [`alarm_group`] with the completion memory: every relationship's first
/// identifiable instant is remembered here (the page owns the memory).
pub fn alarm_group_with(
    stream: &Buffers,
    group: &str,
    listener: &str,
    reading: Option<&str>,
    wants: &Wants,
    k: f64,
    completions: &mut Completions,
) -> Option<GroupAlarm> {
    let key = (group.to_string(), listener.to_string());
    let buf = stream.get(&key)?;
    let now = buf.last()?.t;
    let d = wants.notice_within_secs;
    let reference = (now - d - wants.max_window_secs, now - d);
    let detection = (now - d, now);
    let det = buf.window(detection.0, f64::INFINITY);
    let det_at: Vec<f64> = det.iter().map(|r| r.t).collect();
    let reference_at: Vec<f64> = buf
        .iter()
        .map(|r| r.t)
        .filter(|&t| t >= reference.0 && t < reference.1)
        .collect();

    let empty = |error: String, params: Option<FitParams>, fits: Vec<ListenerAlarm>| GroupAlarm {
        listener: listener.to_string(),
        reference,
        detection,
        params,
        forming: 0,
        regime: None,
        gate: GATE_Z,
        fits,
        error: Some(error),
    };
    let Some(gf) = fit_group_at(stream, group, listener, wants, k, Some(reference.1)) else {
        return Some(empty(
            format!(
                "no rows of this listener inside the reference window [{:.1}, {:.1})",
                reference.0, reference.1
            ),
            None,
            Vec::new(),
        ));
    };
    let fits: Vec<&ListenerFit> = gf
        .fits
        .iter()
        .filter(|f| reading.is_none_or(|r| r == f.reading))
        .collect();
    let Some(first) = fits.iter().find(|f| f.error.is_none()) else {
        let errors = fits
            .iter()
            .map(|f| ListenerAlarm {
                reading: f.reading.clone(),
                error: f.error.clone(),
                relationships: Vec::new(),
            })
            .collect();
        let error = fits
            .first()
            .and_then(|f| f.error.clone())
            .unwrap_or_else(|| "no reading key over the reference window".to_string());
        return Some(empty(error, gf.params, errors));
    };

    // The regime finding, report-only: the long window's own scatter — UNFLOORED,
    // so a drop reads below one — against the reference window's. The order's
    // regime-σ finding — it holds nothing.
    let regime = (first.sigma_short.is_finite()
        && first.sigma_short > 0.0
        && first.sigma_long_raw.is_finite())
    .then(|| {
        let ratio = first.sigma_long_raw / first.sigma_short;
        // 1.36 ≈ 1/(2·0.37): the sample SD's relative variance 1/(2n) over the MAD
        // estimator's efficiency 0.37 — the estimator's relative variance a row.
        // (1/0.37 was relative to the sample VARIANCE — a √2 too wide.)
        let bar = 5.0 * (1.36 / first.n as f64 + 1.36 / first.n_long.max(1) as f64).sqrt();
        Regime {
            ratio,
            changed: ratio > 0.0 && ratio.ln().abs() > bar,
            bar,
        }
    });

    // every column of the reference fit in its order, resampled on the detection rows,
    // with the dial's pattern as the reference window saw it (on the listener's
    // timestamps); a column that did not move is not a column and has no data here
    let columns: Vec<Option<Moving>> = first
        .relationships
        .iter()
        .map(|rel| {
            if !rel.bar.is_finite() {
                return None;
            }
            let tbuf = stream.get(&(group.to_string(), rel.dial_tender.clone()));
            let values = tbuf
                .map(|b| column_values(b.iter(), &rel.dial_param, &det_at))
                .unwrap_or_default();
            // the dial's pattern as the REFERENCE window alone saw it (on the
            // listener's timestamps): the center is its midhinge — the `aimed`
            // fallback's rest; the detection window is left out. Not an input to
            // the alarm.
            let mut sorted: Vec<f64> = tbuf
                .map(|b| column_values(b.iter(), &rel.dial_param, &reference_at))
                .unwrap_or_default();
            sorted.retain(|v| v.is_finite());
            sorted.sort_by(f64::total_cmp);
            let (q1, q3) = quartiles(&sorted);
            let center = 0.5 * (q1 + q3);
            Some(Moving { values, center })
        })
        .collect();
    let moving_idx: Vec<usize> = (0..columns.len())
        .filter(|&i| columns[i].is_some())
        .collect();

    // ABSENCE: a tender of the group with rows but none over the reference window is
    // not a column and has no relationship to evaluate — it is listed, so its silence
    // is in the view (a buffer with no row at all is a tender the engine never heard
    // of: it cannot be listed — the rounds know it through the api)
    let absent: Vec<RelationshipAlarm> = {
        let silent: Vec<(&str, &TenderBuffer<StreamRow>)> = stream
            .iter()
            .filter(|((g, tender), tbuf)| {
                g == group
                    && tender != listener
                    && !tbuf.is_empty()
                    && !first.relationships.iter().any(|r| &r.dial_tender == tender)
            })
            .map(|((_, tender), tbuf)| (tender.as_str(), tbuf))
            .collect();
        if silent.is_empty() {
            Vec::new()
        } else {
            absent_rows(&silent, reference)
        }
    };

    let mut out = Vec::new();
    for f in &fits {
        if let Some(e) = &f.error {
            out.push(ListenerAlarm {
                reading: f.reading.clone(),
                error: Some(e.clone()),
                relationships: Vec::new(),
            });
            continue;
        }
        let y: Vec<Option<f64>> = det
            .iter()
            .map(|row| {
                row.readings
                    .get(&f.reading)
                    .copied()
                    .filter(|v| v.is_finite())
            })
            .collect();
        // the detection rows this key can score: its reading finite, every moving
        // column able to speak for the row
        let scored: Vec<usize> = (0..det.len())
            .filter(|&i| y[i].is_some())
            .filter(|&i| {
                moving_idx.iter().all(|&j| {
                    columns[j]
                        .as_ref()
                        .unwrap()
                        .values
                        .get(i)
                        .is_some_and(|v| v.is_finite())
                })
            })
            .collect();
        let mut relationships = Vec::new();
        for (bi, m) in columns.iter().enumerate() {
            let rel = &first.relationships[bi];
            let this = &f.relationships[bi];
            // before the completion rule: not identifiable, no instant
            let named = |cusum: Option<CusumState>, why: &str| RelationshipAlarm {
                dial_tender: rel.dial_tender.clone(),
                dial_param: rel.dial_param.clone(),
                cusum,
                why: Some(why.to_string()),
                identifiable: false,
                complete_at: None,
                forming: None,
                gain: None,
                sigma: None,
            };
            // after it: the reference is identifiable — the instant is remembered
            let scored_named =
                |cusum: Option<CusumState>, why: &str, at: Option<f64>| RelationshipAlarm {
                    dial_tender: rel.dial_tender.clone(),
                    dial_param: rel.dial_param.clone(),
                    cusum,
                    why: Some(why.to_string()),
                    identifiable: true,
                    complete_at: at,
                    forming: None,
                    gain: None,
                    sigma: None,
                };
            // FORMING: the reference window not yet seen from its start by both buffers
            // — a cross relationship has no CUSUM until the window is whole, and the
            // row says which buffer and how far (the own dial is never scored)
            let first_dial = stream
                .get(&(group.to_string(), rel.dial_tender.clone()))
                .and_then(|b| b.first())
                .map(|r| r.t);
            let first_listener = buf.first().map(|r| r.t);
            let later_first = [first_listener, first_dial]
                .iter()
                .filter_map(|t| *t)
                .fold(f64::NEG_INFINITY, f64::max);
            if rel.dial_tender != listener && later_first > reference.0 {
                let forming =
                    forming_of(reference, wants.max_window_secs, first_listener, first_dial)
                        .expect("a first row inside the window forms the reference");
                relationships.push(RelationshipAlarm {
                    dial_tender: rel.dial_tender.clone(),
                    dial_param: rel.dial_param.clone(),
                    cusum: None,
                    why: Some(forming_why(&forming)),
                    identifiable: false,
                    complete_at: None,
                    forming: Some(forming.fraction),
                    gain: None,
                    sigma: None,
                });
                continue;
            }
            let Some(m) = m else {
                relationships.push(named(
                    None,
                    "still over the reference window: not a column, no pattern to demodulate by",
                ));
                continue;
            };
            if rel.dial_tender == listener {
                relationships.push(named(
                    None,
                    "own dial: the budget counts the cross relationships",
                ));
                continue;
            }
            let Some(params) = gf.params else {
                relationships.push(named(None, "no parameters: the reference fit has no rate"));
                continue;
            };
            let h = params.h;
            if !(h.is_finite() && h > 0.0) {
                relationships.push(named(
                    None,
                    &format!("h is {h}: no false-alarm budget to size the CUSUM"),
                ));
                continue;
            }
            if !(f.sigma_short.is_finite() && f.sigma_short > 0.0) {
                relationships.push(named(
                    None,
                    "the residual's scatter is zero: nothing to scale by",
                ));
                continue;
            }
            // THE COMPLETION RULE (ruled 12-21) — a state, never a clock: the CUSUM
            // counts only on a relationship whose reference the fit itself calls
            // ALARMABLE: a flip of the gain (+g → −g) would move the residual by
            // 2·|g|·x̃ per sample, and the CUSUM's sums grow only on shifts ≥ k·σ.
            // With bar ≈ σ/(x̃·√n), that is |gain| ≥ k·√n/2 bars from zero — the
            // CUSUM's own requirement, n cancelling in the physics; a plain k bars
            // let a true-zero edge through on a third of the reads by noise (the
            // test found it). The window also holds the fit's minimum samples per
            // column. Read on THIS reference fit (the short window), never on a long
            // held statistic. False → held, and "never" is a declared outcome (the
            // walk owns that edge).
            let key: CompletionKey = (
                group.to_string(),
                listener.to_string(),
                f.reading.clone(),
                rel.dial_tender.clone(),
                rel.dial_param.clone(),
            );
            let bars = if this.bar.is_finite() && this.bar > 0.0 {
                this.gain.abs() / this.bar
            } else if this.bar == 0.0 && this.gain != 0.0 {
                f64::INFINITY
            } else {
                0.0
            };
            completions.note_bars(key.clone(), bars);
            let samples_ok =
                (f.n as f64) >= (wants.min_samples_per_column as f64) * (f.p as f64).max(1.0);
            let needed_bars = k * (f.n as f64).sqrt() / 2.0;
            // THE RELEASE (ruled 12-26): a truth alarm on a completed edge
            // proved the reference alarmable — the hold does not bind that
            // edge again, and the mixing a flip's own transient causes does
            // not spend it. Edges never completed, and reads before any
            // alarm, hold exactly as before.
            if !(bars >= needed_bars && samples_ok) && !completions.is_released(&key) {
                completions.observe(key, false, None);
                relationships.push(RelationshipAlarm {
                    dial_tender: rel.dial_tender.clone(),
                    dial_param: rel.dial_param.clone(),
                    cusum: None,
                    why: Some(
                        format!(
                            "incomplete: |gain| {:.5} stands {:.2} bars from zero, under the {:.1} a flip needs to move the residual k = {k} per sample over {} samples{} — the reference is not yet alarmable; the CUSUM holds until it is",
                            this.gain.abs(),
                            bars,
                            needed_bars,
                            f.n,
                            if samples_ok { "" } else { " and the window holds fewer samples than the fit needs" }
                        ),
                    ),
                    identifiable: false,
                    complete_at: None,
                    forming: None,
                    // the cover view's raw material — the gain the gate read and
                    // the unit in force, kept even while the gate holds: t_r is
                    // the weak edges' story, and those are exactly the held ones
                    gain: this.gain.is_finite().then_some(this.gain),
                    sigma: Some(f.sigma_short),
                });
                continue;
            }
            let gain_old = this.gain;
            // THE UNIT IN FORCE (ruled 12-26): the fit's scatter never reads
            // thinner than the click grid the dial rides — the dial moves in
            // whole clicks and the column is step-held from the tender's own
            // rows, so a linear read across the grid carries the grid's own
            // quantization scatter: within a click the row's true phase lies
            // anywhere in the step, uniformly, and the RMS of a uniform
            // variable of half-width ½ step is step/√12. Through the gain the
            // reading's scatter from the grid alone is |gain|·step/√12
            // (q = 1/√12 ≈ 0.289, the quantization fraction — a third of a
            // click's effect on the reading). The unit := max(σ_fit,
            // |gain|/√12 — the click is one unit of the fit's input column (the
            // dial in clicks), so the grid's within-click RMS enters as a
            // fraction of a column unit; every z scales by it, and the alarm
            // line prints the floor's derivation when it binds. Derived, no
            // knob, no declared number.
            let unit = f.sigma_short.max(gain_old.abs() / (12.0f64).sqrt());
            let complete_at = completions.observe(key.clone(), true, Some(now));
            // The partial test: this dial held at its REFERENCE gain, every other
            // moving column re-fitted freely over the detection window. What the
            // others cannot explain — whichever of them moved — is this dial's
            // business alone; a change on another dial never leaks in as a big
            // zero-mean swing that could cross this CUSUM by chance.
            // the others: every other moving column that still moves over the scored
            // rows — one constant over them is the intercept's here, not a column
            let others: Vec<usize> = moving_idx
                .iter()
                .copied()
                .filter(|j| *j != bi)
                .filter(|j| {
                    let vals = &columns[*j].as_ref().unwrap().values;
                    let (lo, hi) = scored
                        .iter()
                        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), &i| {
                            (lo.min(vals[i]), hi.max(vals[i]))
                        });
                    hi > lo
                })
                .collect();
            // The score's excitation (PR 2c): the dial's own movement the other
            // moving dials do not explain. The dial's column fitted on the others
            // (free, with an intercept) over the scored rows — with no other
            // columns the fit is the intercept alone and x̃ = x − mean(x); x̃ is
            // that fit's residual, S its mean square, √S the excitation in dial
            // units. Every scored row is fed with this; nothing is skipped for
            // being at rest.
            let x_col: Vec<f64> = scored.iter().map(|&i| m.values[i]).collect();
            let x_rows: Vec<Vec<f64>> = scored
                .iter()
                .map(|&i| {
                    others
                        .iter()
                        .map(|&j| columns[j].as_ref().unwrap().values[i])
                        .collect()
                })
                .collect();
            let x_tilde: Vec<f64> = if others.is_empty() {
                let n = x_col.len() as f64;
                let mu = x_col.iter().sum::<f64>() / n;
                x_col.iter().map(|v| v - mu).collect()
            } else {
                match stream_fit::fit(&x_rows, &x_col) {
                    Ok(p) => p.residual,
                    Err(e) => {
                        relationships.push(scored_named(
                            None,
                            &format!("the dial's fit on the other dials over the detection window: {e:?}"),
                            complete_at,
                        ));
                        continue;
                    }
                }
            };
            let mean_x2 = if x_col.is_empty() {
                0.0
            } else {
                x_col.iter().map(|v| v * v).sum::<f64>() / x_col.len() as f64
            };
            let excitation_sq = if x_tilde.is_empty() {
                0.0
            } else {
                x_tilde.iter().map(|v| v * v).sum::<f64>() / x_tilde.len() as f64
            };
            if !excitation_sq.is_finite()
                || (mean_x2 > 0.0 && excitation_sq <= 1e-20 * mean_x2)
                || (mean_x2 == 0.0 && excitation_sq <= 1e-20)
            {
                // the dial did not move apart from the others over the detection
                // window — at rest anywhere, or collinear: no score to feed, and
                // saying so beats feeding silence
                relationships.push(RelationshipAlarm {
                    dial_tender: rel.dial_tender.clone(),
                    dial_param: rel.dial_param.clone(),
                    cusum: None,
                    why: Some(
                        "no excitation over the detection window: the dial did not move apart from the others"
                            .to_string(),
                    ),
                    identifiable: true,
                    complete_at,
                    forming: None,
                    gain: None,
                    sigma: None,
                });
                continue;
            }
            let sqrt_s = excitation_sq.sqrt();
            let rows: Vec<Vec<f64>> = scored
                .iter()
                .map(|&i| {
                    others
                        .iter()
                        .map(|&j| columns[j].as_ref().unwrap().values[i])
                        .collect()
                })
                .collect();
            let y_prime: Vec<f64> = scored
                .iter()
                .map(|&i| y[i].unwrap() - gain_old * m.values[i])
                .collect();
            let partial = match stream_fit::fit(&rows, &y_prime) {
                Ok(p) => p,
                Err(e) => {
                    relationships.push(scored_named(
                        None,
                        &format!("the other dials' fit over the detection window: {e:?}"),
                        complete_at,
                    ));
                    continue;
                }
            };

            let mut cusum = stream_fit::Cusum::new(k, h);
            // the fed samples in order: (t, z, the partial residual, the dial's
            // partialled movement) — every scored row is fed; a row whose dial did
            // not move apart from the others carries no evidence and pays no
            // allowance
            let mut fed: Vec<(f64, f64, f64, f64)> = Vec::new();
            // the weights' second moment — the scatter bar's effective count
            let mut sum_w_sq = 0.0f64;
            let (mut run_pos, mut run_neg) = (0usize, 0usize);
            let (mut crossings, mut excursion) = (0usize, 0.0f64);
            let mut first_since: Option<usize> = None;
            let mut first_at: Option<(usize, Direction)> = None;
            let mut last_at: Option<usize> = None;
            for (si, &i) in scored.iter().enumerate() {
                excursion = excursion.max((m.values[i] - m.center).abs());
                let xt = x_tilde[si];
                let res = partial.residual[si];
                let z = xt * res / (unit * sqrt_s);
                let w = xt * xt / excitation_sq;
                sum_w_sq += w * w;
                let (sp, sn) = cusum.sums();
                if sp == 0.0 {
                    run_pos = fed.len();
                }
                if sn == 0.0 {
                    run_neg = fed.len();
                }
                fed.push((det_at[i], z, res, xt));
                if let Some(drift) = cusum.update_weighted(z, w) {
                    let direction = Direction::from(drift);
                    crossings += 1;
                    let run_start = if direction == Direction::Up {
                        run_pos
                    } else {
                        run_neg
                    };
                    first_since.get_or_insert(run_start);
                    last_at = Some(i);
                    if first_at.is_none() {
                        first_at = Some((i, direction));
                    }
                }
            }
            let skipped = det.len() - fed.len();
            let last = first_at.map(|(i, direction)| {
                let since_idx = first_since.unwrap_or(0);
                let run = &fed[since_idx..];
                let n = run.len().max(1) as f64;
                let dz = run.iter().map(|s| s.1).sum::<f64>() / n;
                // the run's gain change by least squares on the dial's own movement:
                // the exact value the change implies, no centre in it
                let reading = gain_reestimate(gain_old, run);
                // THE ATTRIBUTION (the known taps, ruled 2026-12-28): the room
                // answers the dial late — re-running the identical scoring with
                // the dial's column shifted by the pair's own derived lag
                // separates the lag transient (the tender's own doing: the
                // re-run's drift falls within the allowance k) from a change of
                // the plant (the re-run still carries it: the alarm stands).
                // Fail-safe: no re-run, no manifest tap, or a re-run over the
                // allowance is the alarm exactly as before.
                let since_instant = fed[since_idx].0;
                // THE FAILURE-PATH DIAGNOSTIC (patch 1): the diag carries every
                // value that exists at the point the chain stops, beside the
                // first failed condition in the rule's own order. The decision
                // itself is byte-identical to before.
                let mut diag = AttrDiag {
                    verdict: AttrVerdict::NoDialBuffer,
                    lag: None,
                    rerun_dz: None,
                    k,
                    window: None,
                    taps: 0,
                };
                let owned = stream
                    .get(&(group.to_string(), rel.dial_tender.clone()))
                    .and_then(|dial_buf| {
                        let lag = pair_lag(
                            dial_buf,
                            &rel.dial_param,
                            &det_at,
                            &scored,
                            &y,
                            wants.max_window_secs,
                        );
                        // no alignment found is no lag at all: the re-run would be
                        // the live pass itself, explaining nothing — never attribute
                        if lag <= 0.0 {
                            diag.verdict = AttrVerdict::NoLag;
                            return None;
                        }
                        diag.lag = Some(lag);
                        let window = (since_instant - lag, det_at[det_at.len() - 1]);
                        diag.window = Some(window);
                        let stamps: Vec<f64> = det_at.iter().map(|t| t - lag).collect();
                        let delayed = column_values(dial_buf.iter(), &rel.dial_param, &stamps);
                        let Some(rerun_dz) = rerun_trip(
                            &scored, &det_at, &y, &others, &columns, &delayed, gain_old, unit, k, h,
                        ) else {
                            diag.verdict = AttrVerdict::RerunUnavailable;
                            return None;
                        };
                        diag.rerun_dz = Some(rerun_dz);
                        // the manifest: the taps whose transients the run's own
                        // mean carries, straight from the dial's rows
                        let steps =
                            taps_between(dial_buf.iter(), &rel.dial_param, window.0, window.1);
                        diag.taps = steps.len();
                        // within the allowance, with the taps on the manifest, and a
                        // lag that was actually found — or the alarm stands
                        let within = rerun_dz.abs() <= k;
                        diag.verdict = attr_verdict(within, !steps.is_empty());
                        if diag.verdict == AttrVerdict::Attributed {
                            Some(Attribution {
                                lag,
                                rerun_dz,
                                steps,
                            })
                        } else {
                            // the first failed condition in the rule's own order;
                            // every value rides the diag beside it
                            None
                        }
                    });
                Alarm {
                    group: group.to_string(),
                    listener: listener.to_string(),
                    reading: f.reading.clone(),
                    dial_tender: rel.dial_tender.clone(),
                    dial_param: rel.dial_param.clone(),
                    direction,
                    at: det_at[i],
                    last_crossing: det_at[last_at.unwrap_or(i)],
                    since: fed[since_idx].0,
                    dz,
                    gain_old,
                    bar: this.bar,
                    gain_new: reading.gain_new,
                    gain_denom: reading.denom,
                    gain_insufficient_data: reading.insufficient_data,
                    sigma: unit,
                    sigma_fit: f.sigma_short,
                    excitation: sqrt_s,
                    center: m.center,
                    excursion,
                    run_samples: run.len(),
                    fed: fed.len(),
                    skipped,
                    crossings,
                    latched_at: 0.0,
                    attributed: owned,
                    attr_diag: diag,
                }
            });
            // the truth alarm releases the hold (ruled 12-26): the CUSUM
            // crossed on a relationship whose completion stands — the
            // reference saw a flip move the residual
            if complete_at.is_some() && last.is_some() {
                completions.release(key);
            }
            let (s_pos, s_neg) = cusum.sums();
            let zs: Vec<f64> = fed.iter().map(|s| s.1).collect();
            let z_mean = if zs.is_empty() {
                f64::NAN
            } else {
                zs.iter().sum::<f64>() / zs.len() as f64
            };
            let z_sd = if zs.len() > 1 {
                (zs.iter().map(|z| (z - z_mean) * (z - z_mean)).sum::<f64>()
                    / (zs.len() - 1) as f64)
                    .sqrt()
            } else {
                f64::NAN
            };
            // The regime gate, on the input where it bites — the bars DERIVED from
            // the circumstances at every evaluation (the holder's catch), GATE_Z
            // the one set constant. The scatter bar's sample size is the WEIGHTS'
            // effective count — (Σw)²/Σw², AR(1)-discounted — the concentrated
            // input's own: a feed whose evidence sits on few rows has a wide
            // scatter estimate, and the bar knows it. The shape statistic is the
            // move's t: the input's mean per unit excitation (z_mean — Σz/Σw,
            // and Σw = n: the CUSUM's own currency, comparable to k) over its
            // standard error, with σ̂² the residual scatter around the FITTED
            // mean. The score's model is z_i = μ·w_i + noise of variance c·w_i:
            // a move is μ, a regime change is c, and the t tests μ = 0 against c
            // estimated from the same window — so a jump's scale cancels, a
            // sparse dial's evidence pools with its rest, and a move's own
            // footprint never inflates its noise. (The mean share this replaces
            // collapsed to ≈ √f on a concentrated dial — the resting rows carry
            // z ≈ 0 — and the lean that replaced it did not concentrate: its
            // noise kept sd ≈ 0.6 at every n, so no 5-SE bar held noise and
            // released a 1-in-9 dial's move at once. CI's numbers, PR 2d.) Held
            // while the input's scatter is beyond the scatter bar AND |t| < t_bar
            // — wide, and the mean under GATE_Z standard errors of the CURRENT
            // noise. A held relationship's CUSUM is computed and shown, but
            // `crossings` skips it; secs_x2 is the engagement time the hold
            // needs for a ×2 jump. The long room's scale band rides the state —
            // the centre the two fits' degrees of freedom put under z_sd and the
            // half-width of its two errors — so the check reads the numbers,
            // never a bare factor.
            let whiten = (1.0 - f.rho1) / (1.0 + f.rho1);
            let n_exc = if sum_w_sq > 0.0 {
                fed.len() as f64 * fed.len() as f64 / sum_w_sq
            } else {
                0.0
            };
            let n_eff = n_exc * whiten;
            let n_ref_eff = f.n as f64 * whiten;
            let scatter_bar = 1.0 + GATE_Z * (1.0 / (2.0 * n_eff) + 1.0 / (2.0 * n_ref_eff)).sqrt();
            let ref_sd = f.rms / f.sigma_short;
            let ratio = z_sd / ref_sd;
            let n_rows_eff = fed.len() as f64 * whiten;
            let (t, sigma_hat) = t_of(&fed, excitation_sq, z_mean, n_rows_eff);
            let t_bar = t_bar_of(n_rows_eff);
            let held = ratio.is_finite() && ratio > scatter_bar && t.abs() < t_bar;
            let secs_x2 = if params.rate > 0.0 {
                fed.len() as f64 * (scatter_bar * scatter_bar - 1.0) / (3.0 * params.rate)
            } else {
                f64::INFINITY
            };
            let band_centre = band_centre_of(fed.len(), partial.p, f.n, f.p);
            let band_half = band_half_of(n_eff, n_ref_eff);
            let gate_read = Gate {
                ratio,
                t,
                t_bar,
                sigma_hat,
                scatter_bar,
                n_eff,
                n_rows_eff,
                secs_x2,
                held,
            };
            relationships.push(RelationshipAlarm {
                dial_tender: rel.dial_tender.clone(),
                dial_param: rel.dial_param.clone(),
                identifiable: true,
                complete_at,
                cusum: Some(CusumState {
                    k,
                    h,
                    s_pos,
                    s_neg,
                    window: detection,
                    fed: fed.len(),
                    skipped,
                    crossings,
                    gate: gate_read,
                    excitation: sqrt_s,
                    z_mean,
                    z_sd,
                    band_centre,
                    band_half,
                    last,
                }),
                why: t.is_nan().then(|| {
                    "the input has neither residual noise nor a mean: nothing for the t to read — not held"
                        .to_string()
                }),
                forming: None,
                // the murmur's by-products: the reference fit's gain and the unit in
                // force, handed to the dial's page from this same evaluation
                gain: gain_old.is_finite().then_some(gain_old),
                sigma: Some(f.sigma_short),
            });
        }
        relationships.extend(absent.iter().cloned());
        out.push(ListenerAlarm {
            reading: f.reading.clone(),
            error: None,
            relationships,
        });
    }
    let forming = out
        .iter()
        .flat_map(|f| f.relationships.iter())
        .filter(|r| r.forming.is_some())
        .count();
    Some(GroupAlarm {
        listener: listener.to_string(),
        reference,
        detection,
        params: gf.params,
        forming,
        regime,
        gate: GATE_Z,
        fits: out,
        error: None,
    })
}

/// The move's t and the input's own noise scale. The score's model is z_i =
/// μ·w_i + noise of variance c·w_i (z_i = x̃_i·r_i/(σ√S), so the noise in r_i
/// scales with x̃_i): a move is μ ≠ 0, a noise-regime change is c ≠ 1. The
/// weighted least-squares estimate of μ is Σz/Σw = z_mean (Σw = n), of variance
/// c/n; σ̂² = Σ(z_i − z_mean·w_i)²/w_i / n over the rows with w_i > 0 is the
/// pooled estimate of c — every row contributes one unit-scale term, whatever
/// its weight. t = z_mean·√n_rows_eff/σ̂ (the AR(1) factor on the row count:
/// Σz's scatter and σ̂²'s both sit on it). Under no move t ≈ N(0,1) whatever c
/// and whatever the weights; the move's footprint, being the model's own mean,
/// never inflates σ̂. Returns (t, σ̂); t is NaN when σ̂ = 0 and z_mean = 0,
/// ±∞ when σ̂ = 0 and z_mean ≠ 0.
fn t_of(
    fed: &[(f64, f64, f64, f64)],
    excitation_sq: f64,
    z_mean: f64,
    n_rows_eff: f64,
) -> (f64, f64) {
    let n = fed.len() as f64;
    // σ̂²: every row's residual around the fitted mean, scaled by its own weight —
    // one unit-scale term per row, whatever that weight; a row without excitation
    // (w = 0, z = 0) has nothing to say and says nothing
    let mut acc = 0.0f64;
    for s in fed {
        let w = s.3 * s.3 / excitation_sq;
        if w > 0.0 {
            let r = s.1 - z_mean * w;
            acc += r * r / w;
        }
    }
    let sigma_hat = (acc / n).sqrt();
    let t = z_mean * n_rows_eff.sqrt() / sigma_hat;
    (t, sigma_hat)
}

/// The t bar: the Student-t quantile at the normal's GATE_Z level for
/// ν = n_rows_eff − 1 degrees of freedom — Cornish–Fisher to first order,
/// GATE_Z + (GATE_Z³ + GATE_Z)/(4ν): ≈ 5.41 on the bench (ν ≈ 79), wider on
/// short windows, +∞ when ν ≤ 0. So the hold's false-release probability stays
/// at the normal's five-standard-error level whatever the window's length.
fn t_bar_of(n_rows_eff: f64) -> f64 {
    let nu = n_rows_eff - 1.0;
    if nu <= 0.0 {
        return f64::INFINITY;
    }
    GATE_Z + (GATE_Z.powi(3) + GATE_Z) / (4.0 * nu)
}

/// The long room's scale band — its centre: √(((n − p_det)/n)·(n_ref/(n_ref −
/// p_ref))), the two fits' degrees of freedom as they deflate the residual's
/// variance: (n, p_det) the partial fit's over the fed rows, (n_ref, p_ref) the
/// reference fit's. ≈ 0.98 on the bench.
fn band_centre_of(n: usize, p_det: usize, n_ref: usize, p_ref: usize) -> f64 {
    let n = n as f64;
    // f64 throughout: a degenerate window (n ≤ p) gives a NaN centre — the
    // check under no change then fails loudly with the number, never a panic
    (((n - p_det as f64) / n) * (n_ref as f64 / (n_ref as f64 - p_ref as f64))).sqrt()
}

/// The long room's scale band — its half-width: GATE_Z·√(1/(2·n_eff) +
/// 1.36/n_ref_eff), two errors named — the window's internal scatter and the
/// unit's own (σ_short is a MAD estimate: relative variance 1.36 a row).
/// ≈ 0.61 on the bench.
fn band_half_of(n_eff: f64, n_ref_eff: f64) -> f64 {
    GATE_Z * (1.0 / (2.0 * n_eff) + 1.36 / n_ref_eff).sqrt()
}

/// The crossings one evaluation found. The gate holds: a gated relationship's
/// crossings are withheld — the latch, the log line and `aimed` never see them.
pub fn crossings(ga: &GroupAlarm) -> Vec<Alarm> {
    ga.fits
        .iter()
        .flat_map(|f| &f.relationships)
        .filter_map(|r| {
            r.cusum
                .as_ref()
                .filter(|c| !c.gate.held)
                .and_then(|c| c.last.clone())
        })
        .collect()
}

/// The crossings every listener in the group has on one dial — the checks' variant
/// of the walk view's read: the door itself reads the extended evaluation
/// ([`alarms_for_dial_read`]), the checks take the crossings out of that same read.
#[cfg(test)]
pub fn alarms_for_dial(
    stream: &Buffers,
    group: &str,
    dial_tender: &str,
    dial_param: &str,
    wants: &Wants,
    k: f64,
) -> Vec<Alarm> {
    alarms_for_dial_read(stream, group, dial_tender, dial_param, wants, k).crossings
}

/// The dial's taps the rows show between `lo` and `hi`: every instant the held
/// value changed, from the rows in order (the buffer keeps them in time order).
fn taps_between<'a>(
    rows: impl IntoIterator<Item = &'a StreamRow>,
    param: &str,
    lo: f64,
    hi: f64,
) -> Vec<TapStep> {
    let mut out = Vec::new();
    let mut last: Option<f64> = None;
    for r in rows {
        let Some(v) = r.dials.get(param).copied().filter(|v| v.is_finite()) else {
            continue;
        };
        if let Some(prev) = last {
            if prev != v && r.t >= lo && r.t <= hi {
                out.push(TapStep {
                    t: r.t,
                    from: prev,
                    to: v,
                });
            }
        }
        last = Some(v);
    }
    out
}

/// |Pearson| between the dial's step-held column (read at every stamp − `tau`)
/// and the listener's readings over the scored rows. `NaN` when a side has no
/// spread — no alignment to speak of.
fn lag_correlation(
    dial: &TenderBuffer<StreamRow>,
    param: &str,
    det_at: &[f64],
    scored: &[usize],
    y: &[Option<f64>],
    tau: f64,
) -> f64 {
    if tau <= 0.0 {
        return f64::NAN;
    }
    let stamps: Vec<f64> = det_at.iter().map(|t| t - tau).collect();
    let vals = column_values(dial.iter(), param, &stamps);
    if vals.len() != det_at.len() {
        return f64::NAN;
    }
    let (mut sx, mut sy, mut n) = (0.0f64, 0.0f64, 0usize);
    for &i in scored {
        let Some(v) = vals.get(i).copied() else {
            return f64::NAN;
        };
        let Some(yy) = y.get(i).copied().flatten() else {
            return f64::NAN;
        };
        sx += v;
        sy += yy;
        n += 1;
    }
    if n < 3 {
        return f64::NAN;
    }
    let (mx, my) = (sx / n as f64, sy / n as f64);
    let (mut sxy, mut sxx, mut syy) = (0.0f64, 0.0f64, 0.0f64);
    for &i in scored {
        let dv = vals[i] - mx;
        let dy = y[i].unwrap() - my;
        sxy += dv * dy;
        sxx += dv * dv;
        syy += dy * dy;
    }
    if !(sxx > 0.0 && syy > 0.0) {
        return f64::NAN;
    }
    sxy / (sxx * syy).sqrt()
}

/// The pair's propagation lag, derived from the two columns the evaluation
/// already holds: the shift ≤ `cap` that best aligns the dial's column with the
/// listener's readings over the scored rows — |Pearson| argmax over the
/// detection rows' own time offsets, refined on a grid of the rows' own median
/// gap (the data's clock; never a picked step), ties → the smallest lag. 0.0
/// when nothing aligns — the caller reads it as no lag found and never
/// attributes.
fn pair_lag(
    dial: &TenderBuffer<StreamRow>,
    param: &str,
    det_at: &[f64],
    scored: &[usize],
    y: &[Option<f64>],
    cap: f64,
) -> f64 {
    let Some(&first) = scored.first() else {
        return 0.0;
    };
    let Some(&t0) = det_at.get(first) else {
        return 0.0;
    };
    let mut coarse: Vec<f64> = scored
        .iter()
        .filter_map(|&i| {
            let tau = det_at.get(i)? - t0;
            (tau > 0.0 && tau <= cap).then_some(tau)
        })
        .collect();
    coarse.sort_by(f64::total_cmp);
    coarse.dedup_by(|a, b| *a - *b < 1e-9);
    let (mut best_tau, mut best_r) = (0.0f64, 0.0f64);
    for tau in &coarse {
        let r = lag_correlation(dial, param, det_at, scored, y, *tau);
        if r.is_finite() && r.abs() > best_r {
            best_tau = *tau;
            best_r = r.abs();
        }
    }
    if best_r <= 0.0 {
        return 0.0;
    }
    let mut gaps: Vec<f64> = det_at
        .windows(2)
        .map(|w| w[1] - w[0])
        .filter(|g| *g > 0.0 && g.is_finite())
        .collect();
    gaps.sort_by(f64::total_cmp);
    let gap = if gaps.is_empty() {
        1.0
    } else {
        gaps[gaps.len() / 2]
    };
    let fine = (gap / 8.0).max(1e-4);
    let mut tau = (best_tau - gap).max(fine);
    while tau <= best_tau + gap {
        let r = lag_correlation(dial, param, det_at, scored, y, tau);
        if r.is_finite() && r.abs() > best_r {
            best_tau = tau;
            best_r = r.abs();
        }
        tau += fine;
    }
    best_tau
}

/// One re-run scoring pass: the identical arithmetic (the dial's fit on the
/// others, the partial fit, the weighted CUSUM feed) with the blamed dial's
/// column replaced by `dial_values` — the delayed column — and a fresh CUSUM.
/// Returns the re-run's run-mean shift (σ): allowance-scale means the lag
/// transient carried the trip; over the allowance means something the taps do
/// not explain still stands. `None` → cannot re-run: never attribute.
#[allow(clippy::too_many_arguments)] // the pass is the live loop's own inputs, one for one
fn rerun_trip(
    scored: &[usize],
    det_at: &[f64],
    y: &[Option<f64>],
    others: &[usize],
    columns: &[Option<Moving>],
    dial_values: &[f64],
    gain_old: f64,
    unit: f64,
    k: f64,
    h: f64,
) -> Option<f64> {
    let x_col: Vec<f64> = scored
        .iter()
        .map(|&i| dial_values.get(i).copied())
        .collect::<Option<Vec<f64>>>()?;
    let x_rows: Vec<Vec<f64>> = scored
        .iter()
        .map(|&i| {
            others
                .iter()
                .map(|&j| columns[j].as_ref().unwrap().values[i])
                .collect()
        })
        .collect();
    let x_tilde: Vec<f64> = if others.is_empty() {
        let n = x_col.len() as f64;
        let mu = x_col.iter().sum::<f64>() / n;
        x_col.iter().map(|v| v - mu).collect()
    } else {
        stream_fit::fit(&x_rows, &x_col).ok()?.residual
    };
    let mean_x2 = if x_col.is_empty() {
        0.0
    } else {
        x_col.iter().map(|v| v * v).sum::<f64>() / x_col.len() as f64
    };
    let excitation_sq = if x_tilde.is_empty() {
        0.0
    } else {
        x_tilde.iter().map(|v| v * v).sum::<f64>() / x_tilde.len() as f64
    };
    // the live pass's own no-excitation rule, verbatim: a delayed column that
    // stops moving apart from the others gives the re-run nothing to feed — it
    // cannot speak, and a re-run that cannot speak never attributes
    if !excitation_sq.is_finite()
        || (mean_x2 > 0.0 && excitation_sq <= 1e-20 * mean_x2)
        || (mean_x2 == 0.0 && excitation_sq <= 1e-20)
    {
        return None;
    }
    let sqrt_s = excitation_sq.sqrt();
    let rows: Vec<Vec<f64>> = scored
        .iter()
        .map(|&i| {
            others
                .iter()
                .map(|&j| columns[j].as_ref().unwrap().values[i])
                .collect()
        })
        .collect();
    let y_prime: Vec<f64> = scored
        .iter()
        .map(|&i| {
            let d = dial_values.get(i).copied()?;
            Some(y[i].unwrap() - gain_old * d)
        })
        .collect::<Option<Vec<f64>>>()?;
    let partial = stream_fit::fit(&rows, &y_prime).ok()?;
    let mut cusum = stream_fit::Cusum::new(k, h);
    let mut fed: Vec<(f64, f64)> = Vec::new();
    let (mut run_pos, mut run_neg) = (0usize, 0usize);
    let mut first_since: Option<usize> = None;
    for (si, &i) in scored.iter().enumerate() {
        let xt = x_tilde[si];
        let res = partial.residual[si];
        let z = xt * res / (unit * sqrt_s);
        let w = xt * xt / excitation_sq;
        let (sp, sn) = cusum.sums();
        if sp == 0.0 {
            run_pos = fed.len();
        }
        if sn == 0.0 {
            run_neg = fed.len();
        }
        fed.push((det_at.get(i).copied()?, z));
        if let Some(drift) = cusum.update_weighted(z, w) {
            let since = if matches!(drift, stream_fit::Drift::Up) {
                run_pos
            } else {
                run_neg
            };
            first_since.get_or_insert(since);
        }
    }
    let since_idx = first_since.unwrap_or(0);
    let run = &fed[since_idx..];
    let n = run.len().max(1) as f64;
    Some(run.iter().map(|s| s.1).sum::<f64>() / n)
}

/// The murmur's derived ripple for one dial — what the dial's page publishes.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Murmur {
    /// The admissible ripple: the ceiling (σ/|ĝ|, the min over the dial's live
    /// listeners) when the floor fits under it; `None` when refused or not derivable.
    pub delta: Option<f64>,
    /// The floor — the least ripple every listener's alarm can see within X.
    pub floor: Option<f64>,
    /// The ceiling — the largest ripple that stays tiny (under one σ per sample) on
    /// every listener.
    pub ceiling: Option<f64>,
    /// Why no ripple is admissible, with the numbers, when the floor exceeds the
    /// ceiling; `None` otherwise (also when no relationship is live yet — nothing
    /// refused, the murmur has simply not started).
    pub refusal: Option<String>,
}

impl Murmur {
    /// The page's murmur before any derivation: nulls across.
    pub fn none() -> Murmur {
        Murmur {
            delta: None,
            floor: None,
            ceiling: None,
            refusal: None,
        }
    }
}

/// One live relationship's by-products, as the alarm's evaluation read them — the
/// dial's page reads these from the same pass that latches the crossings, never from
/// a second evaluation.
#[derive(Debug, Clone, PartialEq)]
pub struct MurmurInput {
    /// The listener whose reference fit read this relationship.
    pub listener: String,
    /// The reference fit's gain, reading units per dial unit.
    pub gain: f64,
    /// The unit in force — the reference window's scatter (the alarm's σ).
    pub sigma: f64,
    /// The listener's effective row rate — the rate the alarm counts.
    pub rate: f64,
}

/// The murmur's derivation, per dial (the order's chain-2 letter; the build spec's
/// design (1)). Per live relationship r (listener ← dial), from the reference fits
/// the alarm already reads:
/// - `floor_r = k · σ_r / (|ĝ_r| · √(rate_r · H))` — the least ripple whose fitted
///   gain stands k bars from zero over H, the horizon the fit KEEPS a gain (the
///   buffer's age bound; ruled 12-21 — the hum holds, it does not identify within
///   the alarm's notice deadline X, which is why X is no longer the n here);
/// - `ceiling_r = σ_r / |ĝ_r|` — its effect on that listener stays under one σ_r per
///   sample ("tiny").
///
/// The dial's floor is the max over its listeners (every listener must see it), the
/// ceiling the min (on every listener it stays tiny). The published ripple is the
/// CEILING, not the floor: every step above the floor tightens the bars and shortens
/// the detection, and the cost — the murmur's own noise inside the walker's rounds —
/// is bounded by "under one σ per sample, zero-mean over the pattern". A relationship
/// still forming (no gain, no unit) is skipped; none live → all null. When the floor
/// exceeds the ceiling the murmur is refused with its numbers. A declared band (a
/// wish's band, a guardrail, the own band over the own slope) would replace σ_r —
/// none exists yet; that seam is named in the module docs, not built here.
pub fn murmur_of(inputs: &[MurmurInput], wants: &Wants, k: f64) -> Murmur {
    let h = wants.hold_horizon_secs;
    let mut floor: Option<f64> = None;
    let mut ceiling: Option<f64> = None;
    // the relationship whose floor binds — its n names the rate the refusal reads
    let mut binding_n = 0.0f64;
    for r in inputs {
        // still forming (no gain, no unit), or numbers the derivation cannot
        // divide by: skipped
        if !(r.gain.is_finite() && r.gain != 0.0)
            || !(r.sigma.is_finite() && r.sigma > 0.0)
            || !(r.rate.is_finite() && r.rate > 0.0)
        {
            continue;
        }
        let g = r.gain.abs();
        let n = r.rate * h;
        let floor_r = k * r.sigma / (g * n.sqrt());
        let ceiling_r = r.sigma / g;
        if floor.is_none_or(|f| floor_r > f) {
            floor = Some(floor_r);
            binding_n = n;
        }
        if ceiling.is_none_or(|c| ceiling_r < c) {
            ceiling = Some(ceiling_r);
        }
    }
    let (Some(floor), Some(ceiling)) = (floor, ceiling) else {
        // none live: both null, nothing refused — the murmur has not started
        return Murmur::none();
    };
    if floor > ceiling {
        Murmur {
            delta: None,
            floor: Some(floor),
            ceiling: Some(ceiling),
            refusal: Some(format!(
                "floor {floor:.4} > ceiling {ceiling:.4}: the floor counts the hold horizon H = {h:.0} s — k² = {:.1} against n = {binding_n:.1} at the binding listener; or the listeners' ceilings spread", k * k
            )),
        }
    } else {
        Murmur {
            delta: Some(ceiling),
            floor: Some(floor),
            ceiling: Some(ceiling),
            refusal: None,
        }
    }
}

/// The idle pause a dial's page publishes, from the pieces the read already holds:
/// the tender's OWN evaluation when it yields one — its rows feed its own fit, and
/// the alarm's term is the only per-tender term — else the group's slowest pause
/// (a late joiner, a restarted tender: nothing useful of its own yet), else `None`
/// (no evaluation anywhere).
pub fn page_idle_pause(own: Option<f64>, others: impl IntoIterator<Item = f64>) -> Option<f64> {
    own.or_else(|| others.into_iter().reduce(f64::min))
}

/// [`alarms_for_dial`]'s one evaluation, extended: the crossings AND the murmur's
/// by-products the same pass already holds, plus the idle pause the evaluated
/// listeners' own parameters allow. The dial's page reads all of it from this single
/// read — never a second evaluation.
#[derive(Debug, Clone, PartialEq)]
pub struct DialAlarmRead {
    /// The crossings on this dial, as before.
    pub crossings: Vec<Alarm>,
    /// The trips the attribution carried — the tender's own doing. They never
    /// latch as alarms; the caller speaks them once on their own line.
    pub attributed: Vec<Alarm>,
    /// The derived ripple for this dial, from the same reference fits.
    pub murmur: Murmur,
    /// The page tender's own idle pause — its rows feed its own fit, so its own
    /// evaluation paces it; the group's slowest pause when its evaluation yields
    /// none yet (a late joiner, a restarted tender); `None` before any evaluation.
    pub idle_pause_secs: Option<f64>,
}

/// The dial's one read: every other tender's evaluation over the group (the crossings
/// latched from it, the murmur's numbers), and the page tender's own evaluation for
/// the pause its page publishes.
#[cfg(test)]
pub fn alarms_for_dial_read(
    stream: &Buffers,
    group: &str,
    dial_tender: &str,
    dial_param: &str,
    wants: &Wants,
    k: f64,
) -> DialAlarmRead {
    // the pure read: a throwaway memory
    alarms_for_dial_read_with(
        stream,
        group,
        dial_tender,
        dial_param,
        wants,
        k,
        &mut Completions::default(),
    )
}

/// [`alarms_for_dial_read`] with the completion memory (the page owns it).
pub fn alarms_for_dial_read_with(
    stream: &Buffers,
    group: &str,
    dial_tender: &str,
    dial_param: &str,
    wants: &Wants,
    k: f64,
    completions: &mut Completions,
) -> DialAlarmRead {
    let mut listeners: Vec<String> = stream
        .keys()
        .filter(|(g, t)| g == group && t != dial_tender)
        .filter(|(g, t)| {
            stream
                .get(&(g.clone(), t.clone()))
                .is_some_and(|b| !b.is_empty())
        })
        .map(|(_, t)| t.clone())
        .collect();
    listeners.sort();
    let mut found: Vec<Alarm> = Vec::new();
    let mut inputs: Vec<MurmurInput> = Vec::new();
    let mut owned: Vec<Alarm> = Vec::new();
    // the group's slowest pause — the fallback for a tender whose own evaluation
    // yields nothing yet (a late joiner, a restarted one)
    let mut others: Vec<f64> = Vec::new();
    for l in &listeners {
        let Some(ga) = alarm_group_with(stream, group, l, None, wants, k, completions) else {
            continue;
        };
        for a in crossings(&ga)
            .into_iter()
            .filter(|a| a.dial_tender == dial_tender && a.dial_param == dial_param)
        {
            // the tender's own doing is not a crossing: it never counts, never
            // aims — the caller speaks it once on its own line
            if a.attributed.is_some() {
                owned.push(a);
            } else {
                found.push(a);
            }
        }
        if let Some(p) = ga.params.as_ref().and_then(|p| p.idle_pause_secs) {
            others.push(p);
        }
        for f in &ga.fits {
            for r in &f.relationships {
                if r.dial_tender == dial_tender && r.dial_param == dial_param && r.cusum.is_some() {
                    if let (Some(gain), Some(sigma)) = (r.gain, r.sigma) {
                        inputs.push(MurmurInput {
                            listener: (*l).clone(),
                            gain,
                            sigma,
                            rate: ga.params.as_ref().map_or(0.0, |p| p.rate_eff),
                        });
                    }
                }
            }
        }
    }
    // the pause paces the page tender's OWN rows, which feed its OWN fit — its own
    // evaluation, the group's min when it has none yet
    let own = alarm_group(stream, group, dial_tender, None, wants, k)
        .as_ref()
        .and_then(|ga| ga.params.as_ref())
        .and_then(|p| p.idle_pause_secs);
    DialAlarmRead {
        crossings: found,
        attributed: owned,
        murmur: murmur_of(&inputs, wants, k),
        idle_pause_secs: page_idle_pause(own, others),
    }
}

/// The cover view (the design's §1a): what covers which edge, and for how
/// long. Read doors only — nothing here writes a knob; the law stays the only
/// writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CoverBy {
    /// The murmur admissible on the dial — the hum covers the edge.
    Hum,
    /// The edge completed while the dial's murmur was refused: a bigger push
    /// moved it — the walk's round. The hum never identifies here.
    Walk,
    /// Never completed — the declared outcome, published as nulls beside it.
    None,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct CoverRow {
    pub listener: String,
    pub reading: String,
    pub dial_tender: String,
    pub dial_param: String,
    pub by: CoverBy,
    pub complete_at: Option<f64>,
    /// The hum's hold time (k·σ/(|ĝ|·δ))²/rate at the dial's published ripple;
    /// null on a refused dial — the floor exceeds the ceiling at H, the hum
    /// never identifies — and where the row carries no readable gain.
    pub t_r: Option<f64>,
    /// The edge's best bars-from-zero ever read — what the walk's rounds have
    /// made of it.
    pub walk_bar: Option<f64>,
}

/// One relationship's word on its cover, from quantities the read already
/// holds: never → none; complete on a refused dial → walk (a safe ripple was
/// not what moved it); complete under an admissible murmur → hum, with the
/// hold time the formula names.
pub fn cover_classify(
    complete_at: Option<f64>,
    delta: Option<f64>,
    gain: Option<f64>,
    sigma: Option<f64>,
    rate: f64,
    k: f64,
) -> (CoverBy, Option<f64>) {
    let Some(_at) = complete_at else {
        return (CoverBy::None, None);
    };
    let Some(delta) = delta.filter(|d| d.is_finite() && *d > 0.0) else {
        return (CoverBy::Walk, None);
    };
    let t_r = match (gain, sigma) {
        (Some(g), Some(s))
            if g.is_finite() && g != 0.0 && s.is_finite() && s > 0.0 && rate > 0.0 =>
        {
            Some((k * s / (g.abs() * delta)).powi(2) / rate)
        }
        _ => None,
    };
    (CoverBy::Hum, t_r)
}

/// The group's cover table: every cross relationship the group's fits score,
/// with what covers it and for how long. One evaluation per listener — the
/// same pure read the pages run — with the completion memory recording (the
/// page's own bookkeeping, never a knob).
pub fn cover_of(
    stream: &Buffers,
    group: &str,
    wants: &Wants,
    k: f64,
    completions: &mut Completions,
) -> Vec<CoverRow> {
    let mut listeners: Vec<String> = stream
        .keys()
        .filter(|(g, _t)| g == group)
        .filter(|(g, t)| {
            stream
                .get(&(g.clone(), t.clone()))
                .is_some_and(|b| !b.is_empty())
        })
        .map(|(_, t)| t.clone())
        .collect();
    listeners.sort();
    // (dial tender, dial param) → the murmur's inputs, gathered across listeners
    let mut inputs: std::collections::HashMap<(String, String), Vec<MurmurInput>> =
        std::collections::HashMap::new();
    // (listener, rate, reading, the relationship's row)
    let mut scored: Vec<(String, f64, String, RelationshipAlarm)> = Vec::new();
    for l in &listeners {
        let Some(ga) = alarm_group_with(stream, group, l, None, wants, k, completions) else {
            continue;
        };
        let rate = ga.params.as_ref().map_or(0.0, |p| p.rate_eff);
        for f in &ga.fits {
            for r in &f.relationships {
                if r.dial_tender == *l {
                    continue; // the own dial is not an edge
                }
                if let (Some(gain), Some(sigma)) = (r.gain, r.sigma) {
                    inputs
                        .entry((r.dial_tender.clone(), r.dial_param.clone()))
                        .or_default()
                        .push(MurmurInput {
                            listener: (*l).clone(),
                            gain,
                            sigma,
                            rate,
                        });
                }
                scored.push(((*l).clone(), rate, f.reading.clone(), r.clone()));
            }
        }
    }
    // the dial's published ripple, per (dial tender, dial param)
    let deltas: std::collections::HashMap<(String, String), Option<f64>> = inputs
        .iter()
        .map(|(dial, inp)| (dial.clone(), murmur_of(inp, wants, k).delta))
        .collect();
    let mut rows: Vec<CoverRow> = scored
        .into_iter()
        .map(|(listener, rate, reading, r)| {
            let delta = deltas
                .get(&(r.dial_tender.clone(), r.dial_param.clone()))
                .copied()
                .flatten();
            let (by, t_r) = cover_classify(r.complete_at, delta, r.gain, r.sigma, rate, k);
            let key: CompletionKey = (
                group.to_string(),
                listener.clone(),
                reading.clone(),
                r.dial_tender.clone(),
                r.dial_param.clone(),
            );
            CoverRow {
                listener,
                reading,
                dial_tender: r.dial_tender,
                dial_param: r.dial_param,
                by,
                complete_at: r.complete_at,
                t_r,
                walk_bar: completions.best_bar(&key),
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        (&a.listener, &a.reading, &a.dial_tender, &a.dial_param).cmp(&(
            &b.listener,
            &b.reading,
            &b.dial_tender,
            &b.dial_param,
        ))
    });
    rows
}

/// The table's slow edges: T_r past `secs`, the never-edges included — a
/// threshold to read by, never one to tune by.
pub fn cover_slower_than(rows: Vec<CoverRow>, secs: f64) -> Vec<CoverRow> {
    rows.into_iter()
        .filter(|r| r.t_r.is_none_or(|t| t > secs))
        .collect()
}

/// The log line — one per episode:
/// `RESIDUAL ALARM: {listener}/{reading} <- {dial}/{param} moved {Δz}σ (gain {old} -> {new} ± {bar})`.
pub fn alarm_line(a: &Alarm) -> String {
    let direction = match a.direction {
        Direction::Up => "up",
        Direction::Down => "down",
    };
    let base = format!(
        "RESIDUAL ALARM: {}/{} <- {}/{} moved {:.2}sigma (gain {:.5} -> {:.5} ± {:.5}) | at {:.1} since {:.1}, {} samples, fed {} skipped {}, {} crossings, {}",
        a.listener,
        a.reading,
        a.dial_tender,
        a.dial_param,
        a.dz,
        a.gain_old,
        a.gain_new,
        a.bar,
        a.at,
        a.since,
        a.run_samples,
        a.fed,
        a.skipped,
        a.crossings,
        direction
    );
    // THE UNIT'S FLOOR (ruled 12-26): when the click grid's quantization floor
    // binds, the line carries its whole derivation — the unit in force, the
    // fit's own scatter under it, the gain, the step and the fraction's name —
    // so any replay stays checkable from the log alone. An honest unit
    // (σ_fit ≥ floor) prints byte-identically to before the floor existed.
    let floor = a.gain_old.abs() / (12.0f64).sqrt();
    let line = if a.sigma_fit < floor {
        format!(
            "{base} | unit {:.3e} over the fit's {:.3e}: floor |gain| {:.5} · 1 click · 1/√12 (the quantization fraction)",
            a.sigma,
            a.sigma_fit,
            a.gain_old.abs()
        )
    } else {
        base
    };
    // THE SHORT-RUN GUARD's mark (patch 2 §1): the re-estimate was refused, the
    // standing estimate kept — the alarm stands counted either way (fail-safe).
    if a.gain_insufficient_data {
        format!(
            "{line} | gain reading insufficient data: {} rows < {} — the standing estimate is kept, the alarm stands counted",
            a.run_samples, MIN_RUN_ROWS
        )
    } else {
        line
    }
}

/// `ATTRIBUTED: {listener}/{reading} <- {dial}/{param} moved {Δz}σ — the
/// tender's own doing: the re-run at lag {τ}s reads {Δz'}σ; taps [t from→to,
/// ...]; not counted, no aimed pass.` The replay's whole decision on one line,
/// the floor suffix's standard.
pub fn attribution_line(a: &Alarm) -> String {
    let Some(att) = &a.attributed else {
        return alarm_line(a);
    };
    let steps = att
        .steps
        .iter()
        .map(|s| format!("{:.1}s {:.4}→{:.4}", s.t, s.from, s.to))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "ATTRIBUTED: {}/{} <- {}/{} moved {:+.2}sigma — the tender's own doing: the re-run at lag {:.1}s reads {:+.2}sigma; taps [{}]; not counted, no aimed pass",
        a.listener,
        a.reading,
        a.dial_tender,
        a.dial_param,
        a.dz,
        att.lag,
        att.rerun_dz,
        steps
    )
}

/// The debug line beside every spoken alarm (patch 1): the attribution
/// evaluation's whole decision on one greppable line — the verdict (the first
/// failed condition in the rule's own order, or `attributed`) beside every
/// value that exists at the point the chain stopped. Emitted at debug next to
/// the info line; the info lines stay byte-identical. Patch 2 §3 rides here:
/// the detection-run length, the least-squares denominator and the σ yardstick
/// (unit × √excitation) per spoken alarm — counted and attributed alike — so
/// relative σ values convert back to absolute ones and short-run artifacts are
/// read directly, not inferred.
pub fn attribution_diag_line(a: &Alarm) -> String {
    let d = &a.attr_diag;
    let verdict = match d.verdict {
        AttrVerdict::Attributed => "attributed",
        AttrVerdict::NoDialBuffer => "no-dial-buffer",
        AttrVerdict::NoLag => "no-lag",
        AttrVerdict::RerunUnavailable => "rerun-unavailable",
        AttrVerdict::OverAllowance => "over-allowance",
        AttrVerdict::ManifestEmpty => "manifest-empty",
    };
    let num = |v: Option<f64>| {
        v.map(|x| format!("{x:.3}"))
            .unwrap_or_else(|| "-".to_string())
    };
    let window = d
        .window
        .map(|(w0, w1)| format!("[{w0:.1},{w1:.1}]"))
        .unwrap_or_else(|| "-".to_string());
    format!(
        "ATTR-DIAG {}/{} <- {}/{} at {:.1} verdict {} lag {} rerun_dz {} k {:.3} window {} taps {} run {} denom {:.6e} yardstick {:.6e} (unit {:.6e} × √excitation {:.6e}){}",
        a.listener,
        a.reading,
        a.dial_tender,
        a.dial_param,
        a.at,
        verdict,
        num(d.lag),
        num(d.rerun_dz),
        d.k,
        window,
        d.taps,
        a.run_samples,
        a.gain_denom,
        a.sigma * a.excitation,
        a.sigma,
        a.excitation,
        if a.gain_insufficient_data {
            " gain-reading insufficient-data"
        } else {
            ""
        }
    )
}

/// The aimed levels for the walk view of the dial's tender: the rest and the loudest
/// level the caller knows (the held value and the walked levels), else the alarm's
/// own center and excursion; `[rest − a, rest, rest + a]`, empty when no amplitude is
/// known — the alarm still stands, the view says so.
pub fn aimed(a: &Alarm, rest: Option<f64>, loudest: Option<f64>) -> serde_json::Value {
    let rest = rest.filter(|v| v.is_finite()).unwrap_or(a.center);
    let amplitude = loudest
        .filter(|x| x.is_finite() && *x > 0.0)
        .or_else(|| Some(a.excursion).filter(|x| x.is_finite() && *x > 0.0));
    let levels: Vec<f64> = amplitude
        .map(|x| vec![rest - x, rest, rest + x])
        .unwrap_or_default();
    let reason = match amplitude {
        Some(_) => alarm_line(a),
        None => format!(
            "{} | no amplitude known for the aimed levels",
            alarm_line(a)
        ),
    };
    serde_json::json!({
        "dial": a.dial_param,
        "levels": levels,
        "reason": reason,
        "alarm": a,
    })
}

/// [`view`] with the alarm beside it: each relationship's CUSUM state (or why none),
/// and the two windows under `alarm`.
pub fn view_with_alarms(
    stream: &Buffers,
    group: &str,
    listener: &str,
    reading: Option<&str>,
    wants: &Wants,
    k: f64,
) -> (serde_json::Value, Option<GroupAlarm>) {
    use serde_json::json;
    let mut v = view(stream, group, listener, reading, wants, k);
    let ga = alarm_group(stream, group, listener, reading, wants, k);
    match &ga {
        None => v["alarm"] = serde_json::Value::Null,
        Some(ga) => {
            v["alarm"] = json!({
                "reference": ga.reference,
                "detection": ga.detection,
                "hold_secs": hold_secs(wants),
                "k": k,
                "h": ga.params.map(|p| p.h),
                "unit": "sigma_short",
                "forming": ga.forming,
                "regime": ga.regime,
                "gate": {
                    "gate_z": ga.gate,
                },
                "error": ga.error,
            });
            if let Some(fits) = v["fits"].as_array_mut() {
                for f in fits.iter_mut() {
                    let la = ga
                        .fits
                        .iter()
                        .find(|x| Some(x.reading.as_str()) == f["reading"].as_str());
                    let Some(rels) = f["relationships"].as_array_mut() else {
                        continue;
                    };
                    for r in rels.iter_mut() {
                        let ra = la.and_then(|la| {
                            la.relationships.iter().find(|y| {
                                Some(y.dial_tender.as_str()) == r["dial_tender"].as_str()
                                    && Some(y.dial_param.as_str()) == r["dial_param"].as_str()
                            })
                        });
                        match ra {
                            Some(ra) => {
                                r["cusum"] = json!(ra.cusum);
                                r["why"] = json!(ra.why);
                                r["forming"] = json!(ra.forming);
                                r["identifiable"] = json!(ra.identifiable);
                                r["complete_at"] = json!(ra.complete_at);
                            }
                            None => {
                                r["cusum"] = serde_json::Value::Null;
                                r["why"] = json!(ga.error.clone().unwrap_or_else(|| {
                                    "no evaluation for this reading".to_string()
                                }));
                            }
                        }
                    }
                    // the alarm's rows the fit's view does not carry — a dial with no
                    // rows over the map's window either — appended, so an absent dial is
                    // in the view with the row that says why
                    if let Some(la) = la {
                        let listed: Vec<(String, String)> = rels
                            .iter()
                            .filter_map(|r| {
                                Some((
                                    r["dial_tender"].as_str()?.to_string(),
                                    r["dial_param"].as_str()?.to_string(),
                                ))
                            })
                            .collect();
                        for ra in &la.relationships {
                            if listed
                                .iter()
                                .any(|(t, p)| *t == ra.dial_tender && *p == ra.dial_param)
                            {
                                continue;
                            }
                            rels.push(json!({
                                "dial_tender": ra.dial_tender,
                                "dial_param": ra.dial_param,
                                "gain": null,
                                "bar": null,
                                "own": false,
                                "cusum": ra.cusum,
                                "why": ra.why,
                                "forming": ra.forming,
                                "identifiable": ra.identifiable,
                                "complete_at": ra.complete_at,
                            }));
                        }
                    }
                }
            }
        }
    }
    (v, ga)
}

/// The one piece of state: which episodes were spoken, and when — so an episode
/// speaks once and stays aimed for the hold. An episode is a (relationship, direction)
/// inside its hold; a reversal or a lapse starts a new one.
#[derive(Debug, Default)]
pub struct AlarmLatch {
    held: std::collections::HashMap<(String, String, String, String, String, Direction), Alarm>,
}

impl AlarmLatch {
    pub fn new() -> Self {
        Self::default()
    }

    fn key(a: &Alarm) -> (String, String, String, String, String, Direction) {
        (
            a.group.clone(),
            a.listener.clone(),
            a.reading.clone(),
            a.dial_tender.clone(),
            a.dial_param.clone(),
            a.direction,
        )
    }

    /// Latch the crossings of one evaluation; returns the NEW episodes (those the
    /// caller logs). An episode inside its hold keeps its first `latched_at` and takes
    /// the evaluation's sharper numbers (the run grows while the change is in view).
    /// What the hold released is dropped here.
    pub fn observe(&mut self, found: Vec<Alarm>, hold: f64, now: f64) -> Vec<Alarm> {
        self.latch(found, hold, now, false)
    }

    /// Latch the attributed trips the same way — they speak once, on their own
    /// line, and are never counted: `active_for_*` skips them. The fail-safe's
    /// asymmetry lives here: an episode that already spoke as an alarm never
    /// turns attributed afterwards, and an attributed episode a later read
    /// cannot explain escalates to the alarm it always might have been.
    pub fn observe_attributed(&mut self, found: Vec<Alarm>, hold: f64, now: f64) -> Vec<Alarm> {
        self.latch(found, hold, now, true)
    }

    fn latch(&mut self, found: Vec<Alarm>, hold: f64, now: f64, attributed: bool) -> Vec<Alarm> {
        self.held.retain(|_, h| now - h.latched_at <= hold);
        let mut fresh = Vec::new();
        for mut a in found {
            match self.held.get_mut(&Self::key(&a)) {
                Some(held) => {
                    if held.attributed.is_some() != attributed {
                        if attributed {
                            // the alarm already spoke and stands; a later read's
                            // attribution never silences it
                            continue;
                        }
                        // escalation: the episode becomes the alarm, spoken once
                        a.latched_at = now;
                        *held = a.clone();
                        fresh.push(a);
                        continue;
                    }
                    // two doors evaluate from different snapshots: the crossing that
                    // came later is the one to keep, never the snapshot that landed last
                    if a.at >= held.at {
                        a.latched_at = held.latched_at;
                        *held = a;
                    }
                }
                None => {
                    a.latched_at = now;
                    self.held.insert(Self::key(&a), a.clone());
                    fresh.push(a);
                }
            }
        }
        fresh
    }

    /// The latched alarms on one dial, any listener, inside the hold — the newest
    /// crossing first, then by name.
    pub fn active_for_dial(
        &self,
        group: &str,
        dial_tender: &str,
        dial_param: &str,
        now: f64,
        hold: f64,
    ) -> Vec<Alarm> {
        let mut out: Vec<Alarm> = self
            .held
            .values()
            .filter(|a| {
                a.group == group
                    && a.dial_tender == dial_tender
                    && a.dial_param == dial_param
                    && now - a.latched_at <= hold
                    && a.attributed.is_none()
            })
            .cloned()
            .collect();
        out.sort_by(|x, y| {
            y.at.total_cmp(&x.at)
                .then_with(|| x.listener.cmp(&y.listener))
                .then_with(|| x.reading.cmp(&y.reading))
        });
        out
    }

    /// The latched alarms of one listener, inside the hold — the newest crossing
    /// first, then by name.
    pub fn active_for_listener(
        &self,
        group: &str,
        listener: &str,
        now: f64,
        hold: f64,
    ) -> Vec<Alarm> {
        let mut out: Vec<Alarm> = self
            .held
            .values()
            .filter(|a| {
                a.group == group
                    && a.listener == listener
                    && now - a.latched_at <= hold
                    && a.attributed.is_none()
            })
            .cloned()
            .collect();
        out.sort_by(|x, y| {
            y.at.total_cmp(&x.at)
                .then_with(|| x.dial_tender.cmp(&y.dial_tender))
                .then_with(|| x.dial_param.cmp(&y.dial_param))
        });
        out
    }

    /// How many episodes stand — the tests' count.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.held.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.held.is_empty()
    }
}

/// The synthetic bench world as stream rows — the chain-0 proof's world (stream_fit.rs)
/// flown through the buffers, exactly what `POST /stream` receives on the estate: a
/// node's readout is its own map of its own dial plus the incoming edges' shares of
/// the LOWER nodes' readouts (all pairs i < j at 0.7 — the gains cascade 0.7, 1.19,
/// 2.023, 3.439, 5.846 by distance); own maps are (L − 50) / 100; noise σ = 0.01.
/// Every tender keeps its own clock (lengths 0.15–0.6 s), its dial carries a
/// square-wave murmur of `delta` units around 50 with its own period (2..6 trials;
/// node 6 sparse). Shared by this module's tests and the handlers' tests in main.rs.
#[cfg(test)]
pub(crate) mod bench_world {
    use super::{Buffers, StreamRow, TenderBuffer};

    pub const N: usize = 6;
    pub const NEUTRAL: f64 = 50.0;
    pub const NOISE: f64 = 0.01;

    pub struct Rng(pub u64);
    impl Rng {
        pub fn next(&mut self) -> f64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 11) as f64) / ((1u64 << 53) as f64)
        }
        pub fn uniform(&mut self, a: f64, b: f64) -> f64 {
            a + (b - a) * self.next()
        }
        pub fn gauss(&mut self) -> f64 {
            let u = self.next().max(1e-12);
            let v = self.next();
            (-2.0 * u.ln()).sqrt() * (2.0 * std::f64::consts::PI * v).cos()
        }
    }

    /// The world's edges: `strength[i][j]` is the share of node j's readout in node
    /// i's (edges run lower → higher).
    #[derive(Debug, Clone, Copy, PartialEq)]
    pub struct World {
        pub strength: [[f64; N]; N],
    }

    impl World {
        pub fn mesh() -> Self {
            let mut strength = [[0.0; N]; N];
            for (i, row) in strength.iter_mut().enumerate() {
                for cell in row.iter_mut().take(i) {
                    *cell = 0.7;
                }
            }
            Self { strength }
        }

        /// Invert the edge node-1 → node-6 (cell 4's change).
        pub fn inverted(self) -> Self {
            let mut w = self;
            w.strength[N - 1][0] = -0.7;
            w
        }

        /// The readout of node `i` given every dial's current value.
        pub fn readout(&self, dial: &[f64; N], i: usize) -> f64 {
            let mut r = (dial[i] - NEUTRAL) / 100.0;
            for j in 0..i {
                r += self.strength[i][j] * self.readout(dial, j);
            }
            r
        }

        /// The composed (linear) gain from dial `j` into listener `i`, per unit of
        /// (L − 50) / 100.
        pub fn composed_gain(&self, i: usize, j: usize) -> f64 {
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

    /// The composed gain of the intact mesh.
    pub fn composed_gain(i: usize, j: usize) -> f64 {
        World::mesh().composed_gain(i, j)
    }

    pub fn square(period: u64, k: u64) -> f64 {
        if k % period < (period / 2).max(1) {
            1.0
        } else {
            -1.0
        }
    }

    pub fn tender(i: usize) -> String {
        format!("tender-{i}")
    }

    pub fn blank(id: &str) -> StreamRow {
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
    /// everything else as the murmur says; `flip_at` inverts the edge node-1 → node-6
    /// from that time on; `still: Some((tender, from, value))` holds that tender's dial
    /// at VALUE from that time on — at rest anywhere, not only at its center — the
    /// readings following, as the world would write them; `noise_from: Some((from,
    /// factor))` multiplies every tender's reading noise by factor from that time on;
    /// `sparse_who` is the one tender whose murmur is the sparse pattern (one trial in
    /// nine at +δ, the rest at rest) — every other tender carries its square wave.
    /// Returns the buffers and every tender's last trial time.
    #[allow(clippy::too_many_arguments)] // the world's options are its parameters; a struct would be ceremony on a test builder
    pub fn fly_world_noise(
        world: &World,
        delta: f64,
        until: f64,
        sender_round: Option<(f64, f64, f64)>,
        flip_at: Option<f64>,
        still: Option<(usize, f64, f64)>,
        noise_from: Option<(f64, f64)>,
        sparse_who: usize,
    ) -> (Buffers, Vec<f64>) {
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
        let mut world_now = *world;
        let mut dial = [NEUTRAL; N];
        let mut last = vec![0.0; N];
        for (t, i, k) in events {
            if let Some(f) = flip_at {
                if t >= f {
                    world_now = world.inverted();
                }
            }
            let murmur = if i == sparse_who {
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
            if let Some((who, from, value)) = still {
                if i == who && t >= from {
                    d = value;
                }
            }
            dial[i] = d;
            let noise_scale = match noise_from {
                Some((from, factor)) if t >= from => factor,
                _ => 1.0,
            };
            let reading = world_now.readout(&dial, i) + noise[i][k] * noise_scale;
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

    /// Fly the world into the buffers — the plain form: `still_from` holds the dial at
    /// its center, no noise change, the sparse pattern on node 6. See [`fly_world_noise`]
    /// for the full shape.
    pub fn fly_world(
        world: &World,
        delta: f64,
        until: f64,
        sender_round: Option<(f64, f64, f64)>,
        flip_at: Option<f64>,
        still_from: Option<(usize, f64)>,
    ) -> (Buffers, Vec<f64>) {
        fly_world_noise(
            world,
            delta,
            until,
            sender_round,
            flip_at,
            still_from.map(|(who, t)| (who, t, NEUTRAL)),
            None,
            N - 1,
        )
    }

    /// The intact mesh, no round.
    pub fn fly(
        delta: f64,
        until: f64,
        sender_round: Option<(f64, f64, f64)>,
    ) -> (Buffers, Vec<f64>) {
        fly_world(&World::mesh(), delta, until, sender_round, None, None)
    }

    /// The intact mesh until `flip_at`, the edge node-1 → node-6 inverted from then on.
    pub fn fly_flipped(delta: f64, until: f64, flip_at: f64) -> (Buffers, Vec<f64>) {
        fly_world(&World::mesh(), delta, until, None, Some(flip_at), None)
    }

    /// The buffers as they stood at `t_end` on every tender's clock: the rows before
    /// it, nothing after — an earlier `now` for the alarm's evaluations.
    pub fn until(stream: &Buffers, t_end: f64) -> Buffers {
        let mut out = Buffers::new();
        for ((g, tender), buf) in stream.iter() {
            let mut b = TenderBuffer::new(tender.clone(), usize::MAX, f64::INFINITY);
            for r in buf.iter() {
                if r.t < t_end {
                    b.push(r.clone());
                }
            }
            out.insert((g.clone(), tender.clone()), b);
        }
        out
    }

    /// A group's tenders in name order.
    pub fn tenders(stream: &Buffers, group: &str) -> Vec<String> {
        stream
            .keys()
            .filter(|(g, _)| g == group)
            .map(|(_, t)| t.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::bench_world::*;
    use super::*;
    use crate::stream_fit::{fit as chain0_fit, h_for_arl0};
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

    // ─── The alarm: the CUSUM on the demodulated residual ──────────────────────
    //
    // The same world with the edge node-1 → node-6 inverted at a chosen time (cell
    // 4's change): the composed gain into node 6 from node 1 drops from 5.846 to
    // 4.446 per (L − 50) / 100 — 0.05846 → 0.04446 per dial unit. With a murmur of
    // δ = 2 dial units and σ = 0.01 the demodulated shift is 0.028 / 0.01 = 2.8σ.

    const FLIP_OLD: f64 = 5.846 / 100.0;
    const FLIP_NEW: f64 = 4.4464 / 100.0;

    fn flipped(delta: f64, until: f64, flip_at: f64) -> Buffers {
        fly_flipped(delta, until, flip_at).0
    }

    /// The lagged pair: the dial taps its square wave (±`delta` around NEUTRAL, a
    /// flip every 20 s — mostly still, the rooms' shape — held at +`delta` from
    /// `quiet_from`) and the listener answers `lag` seconds late — reading =
    /// gain · (dial(t − lag) − NEUTRAL) + noise — with the coupling inverted from
    /// `flip_at` (the rooms' sweep-inversion shape). The rooms' own-doing shape:
    /// the instantaneous model carries the response lag as evidence, and the
    /// trip it manufactures is what the attribution must separate from a real
    /// change.
    fn lagged_pair(
        delta: f64,
        lag: f64,
        gain: f64,
        until: f64,
        flip_at: Option<f64>,
        quiet_from: Option<f64>,
    ) -> Buffers {
        let mut rng = Rng(0x01ea_91a9_b0d9);
        let half = 20.0; // s — one tap flip every half period; mostly still
        let dial_at = |t: f64| {
            if let Some(q) = quiet_from {
                if t >= q {
                    return NEUTRAL + delta;
                }
            }
            if t < 10.0 {
                return NEUTRAL;
            }
            let phase = ((t - 10.0) / half).floor() as i64;
            NEUTRAL
                + if phase.rem_euclid(2) == 0 {
                    delta
                } else {
                    -delta
                }
        };
        let mut stream = Buffers::new();
        for i in 0..2 {
            stream.insert(
                ("g".to_string(), tender(i)),
                TenderBuffer::new(tender(i), usize::MAX, f64::INFINITY),
            );
        }
        let mut dt = 10.0;
        let mut kd: i64 = 0;
        while dt < until {
            stream
                .get_mut(&("g".to_string(), tender(0)))
                .unwrap()
                .push(StreamRow {
                    trial: kd + 1,
                    t: dt,
                    dials: [("param_0".to_string(), dial_at(dt))].into_iter().collect(),
                    ..blank(&tender(0))
                });
            dt += 1.0;
            kd += 1;
        }
        let mut lt = 10.0;
        let mut kl: i64 = 0;
        while lt < until {
            let g = if flip_at.is_some_and(|f| lt >= f) {
                -gain
            } else {
                gain
            };
            let reading = g * (dial_at(lt - lag) - NEUTRAL) + rng.gauss() * NOISE;
            stream
                .get_mut(&("g".to_string(), tender(1)))
                .unwrap()
                .push(StreamRow {
                    trial: kl + 1,
                    t: lt,
                    dials: [("param_0".to_string(), NEUTRAL)].into_iter().collect(),
                    readings: [("objective_0".to_string(), reading)].into_iter().collect(),
                    ..blank(&tender(1))
                });
            lt += rng.uniform(0.25, 0.5);
            kl += 1;
        }
        stream
    }

    #[test]
    fn a_tap_lag_transient_attributes_and_never_counts() {
        let w = Wants::default();
        let stream = until(&lagged_pair(2.0, 1.0, 0.05, 470.0, None, None), 470.0);
        let read = alarms_for_dial_read_with(
            &stream,
            "g",
            &tender(0),
            "param_0",
            &w,
            1.0,
            &mut Completions::default(),
        );
        assert!(
            read.crossings.is_empty(),
            "the lag transient's trips are the tender's own doing: {:?}",
            read.crossings
        );
        assert_eq!(
            read.attributed.len(),
            1,
            "{:?}\nSTATE: {:?}",
            read.attributed,
            alarm_group(&stream, "g", &tender(1), None, &w, 1.0)
                .unwrap()
                .fits
                .iter()
                .flat_map(|f| f.relationships.iter())
                .map(|r| (
                    r.dial_tender.clone(),
                    r.why.clone(),
                    r.cusum.as_ref().map(|c| (
                        c.k,
                        c.h,
                        c.fed,
                        c.crossings,
                        c.gate.held,
                        c.z_mean,
                        c.excitation,
                        c.last
                            .as_ref()
                            .map(|x| (x.dz, x.since, x.at, x.sigma, x.sigma_fit)),
                    )),
                ))
                .collect::<Vec<_>>()
        );
        let a = &read.attributed[0];
        let att = a
            .attributed
            .as_ref()
            .expect("the attribution rides the alarm");
        assert!(
            att.lag > 0.7 && att.lag < 1.3,
            "the pair's own lag {:.3}",
            att.lag
        );
        assert!(
            att.rerun_dz.abs() <= 1.0,
            "the re-run stays within the allowance: {:+.2}",
            att.rerun_dz
        );
        assert!(!att.steps.is_empty(), "the manifest names the taps");
        // the plain getter — the checks' variant — carries only counted alarms
        assert!(alarms_for_dial(&stream, "g", &tender(0), "param_0", &w, 1.0).is_empty());
        let line = attribution_line(a);
        assert!(
            line.starts_with("ATTRIBUTED: tender-1/objective_0 <- tender-0/param_0 moved "),
            "{line}"
        );
        assert!(
            line.contains("the tender's own doing") && line.contains("not counted, no aimed pass"),
            "{line}"
        );
        assert!(line.contains("→"), "the steps read on the line: {line}");
    }

    #[test]
    fn a_real_change_on_top_of_taps_still_alarms() {
        let w = Wants::default();
        // the coupling flips at 448, inside the taps: the re-run still carries the
        // flip — a gain change is no lag effect — so the alarm stands
        let stream = until(
            &lagged_pair(2.0, 1.0, 0.05, 470.0, Some(448.0), None),
            470.0,
        );
        let read = alarms_for_dial_read_with(
            &stream,
            "g",
            &tender(0),
            "param_0",
            &w,
            1.0,
            &mut Completions::default(),
        );
        assert!(
            read.attributed.is_empty(),
            "the coupling flip is no lag effect: {:?}",
            read.attributed
        );
        assert_eq!(read.crossings.len(), 1, "{:?}", read.crossings);
        let line = alarm_line(&read.crossings[0]);
        assert!(line.starts_with("RESIDUAL ALARM:"), "{line}");
    }

    #[test]
    fn a_trip_on_a_still_dial_alarms() {
        let w = Wants::default();
        // the taps stop at 452 (the dial holds at +delta); the coupling flips at
        // 455 — the trip's manifest window holds no tap: the alarm stands even
        // though the dial moved all night
        let stream = until(
            &lagged_pair(2.0, 1.0, 0.05, 470.0, Some(455.0), Some(452.0)),
            470.0,
        );
        let read = alarms_for_dial_read_with(
            &stream,
            "g",
            &tender(0),
            "param_0",
            &w,
            1.0,
            &mut Completions::default(),
        );
        assert!(
            read.attributed.is_empty(),
            "a trip with no tap on the manifest is never attributed: {:?}",
            read.attributed
        );
        assert!(read.crossings.len() == 1, "{:?}", read.crossings);
        let mut latch = AlarmLatch::new();
        let hold = hold_secs(&w);
        let fresh = latch.observe(read.crossings.clone(), hold, 470.0);
        assert_eq!(fresh.len(), 1, "the alarm speaks");
        assert_eq!(
            latch
                .active_for_dial("g", &tender(0), "param_0", 470.0, hold)
                .len(),
            1,
            "the aimed pass answers a counted alarm"
        );
    }

    #[test]
    fn the_attribution_prints_its_replay() {
        let w = Wants::default();
        let stream = until(&lagged_pair(2.0, 1.0, 0.05, 470.0, None, None), 470.0);
        let read = alarms_for_dial_read_with(
            &stream,
            "g",
            &tender(0),
            "param_0",
            &w,
            1.0,
            &mut Completions::default(),
        );
        let a = &read.attributed[0];
        let att = a.attributed.as_ref().unwrap();
        let line = attribution_line(a);
        assert!(
            line.contains(&format!("moved {:+.2}sigma", a.dz)),
            "the original trip: {line}"
        );
        assert!(
            line.contains(&format!(
                "lag {:.1}s reads {:+.2}sigma",
                att.lag, att.rerun_dz
            )),
            "the re-run's trip and the lag: {line}"
        );
        let step = &att.steps[0];
        assert!(
            line.contains(&format!("{:.4}→{:.4}", step.from, step.to)),
            "the steps read as from→to: {line}"
        );
    }

    #[test]
    fn an_attributed_episode_escalates_but_a_spoken_alarm_never_turns_attributed() {
        let w = Wants::default();
        let stream = until(&flipped(2.0, 456.0, 420.0), 450.0);
        let mut a = alarms_for_dial(&stream, "g", &tender(0), "param_0", &w, 1.0).remove(0);
        let hold = hold_secs(&w);
        let mut latch = AlarmLatch::new();
        a.attributed = Some(Attribution {
            lag: 1.0,
            rerun_dz: 0.1,
            steps: vec![TapStep {
                t: a.at - 1.0,
                from: 48.0,
                to: 52.0,
            }],
        });
        // the attributed trip speaks on its own line and is never aimed
        assert_eq!(
            latch.observe_attributed(vec![a.clone()], hold, 100.0).len(),
            1
        );
        assert!(
            latch
                .active_for_dial("g", &a.dial_tender, &a.dial_param, 100.0, hold)
                .is_empty(),
            "an attributed episode never fires the aimed pass"
        );
        // a later read that cannot explain it escalates: the alarm it always
        // might have been, spoken once
        let mut plain = a.clone();
        plain.attributed = None;
        plain.at += 1.0;
        assert_eq!(latch.observe(vec![plain], hold, 101.0).len(), 1);
        assert_eq!(
            latch
                .active_for_dial("g", &a.dial_tender, &a.dial_param, 101.0, hold)
                .len(),
            1
        );
        // and a spoken alarm is never silenced afterwards
        assert_eq!(latch.observe_attributed(vec![a], hold, 102.0).len(), 0);
    }

    #[test]
    fn the_verdict_order_is_pinned() {
        // the rule's own order: the allowance before the manifest — a trip
        // failing both names the allowance; only both-passing attributes
        assert_eq!(attr_verdict(true, true), AttrVerdict::Attributed);
        assert_eq!(attr_verdict(false, true), AttrVerdict::OverAllowance);
        assert_eq!(attr_verdict(false, false), AttrVerdict::OverAllowance);
        assert_eq!(attr_verdict(true, false), AttrVerdict::ManifestEmpty);
    }

    #[test]
    fn the_gain_reestimate_is_the_runs_own_least_squares() {
        // the extraction is verbatim: a run whose dial moved carries the exact
        // least-squares change on top of the standing estimate
        let run: Vec<(f64, f64, f64, f64)> = vec![
            (0.0, 0.0, 0.10, 1.0),
            (1.0, 0.0, -0.20, 2.0),
            (2.0, 0.0, 0.30, 1.0),
            (3.0, 0.0, 0.05, 3.0),
            (4.0, 0.0, -0.15, 2.0),
        ];
        let denom: f64 = run.iter().map(|s| s.3 * s.3).sum();
        let numer: f64 = run.iter().map(|s| s.3 * s.2).sum();
        let r = gain_reestimate(0.02, &run);
        assert_eq!(r.denom, denom);
        assert!(!r.insufficient_data, "5 rows meet the guard");
        // denom 19 stands far above the rows' grid variance (5/12): the floor
        // never binds and the value is the unfloored least squares
        assert_eq!(r.gain_new, 0.02 + numer / denom);
        // a run whose dial did not move apart from the others has no recorded
        // denominator: the floor denominators at the rows' grid variance and
        // the zero numerator reads the standing estimate — no NaN, no explosion
        // (decision changed by patch 2 §1: before the guard this read NaN)
        let still: Vec<(f64, f64, f64, f64)> =
            (0..5).map(|i| (i as f64, 0.0, 1.0, 0.0)).collect();
        let r = gain_reestimate(0.02, &still);
        assert_eq!(r.denom, 0.0);
        assert!(!r.insufficient_data, "5 rows meet the guard");
        assert_eq!(r.gain_new, 0.02, "0 over the floored denominator keeps it");
    }

    // ─── The short-run guard on the gain re-estimate (patch 2 §1) ──────────────

    #[test]
    fn a_run_shorter_than_the_guard_keeps_the_standing_estimate() {
        // receipted on the room recordings: 1–4-row detection runs are the
        // tail's shape (room B recorded gain_new = −2.21 on a 4-row run where
        // normal gains are ~0.02). Under the guard the re-estimate is refused:
        // the standing estimate is kept and the reading says insufficient data —
        // whatever the residuals carry, nothing explodes.
        for rows in 1..MIN_RUN_ROWS {
            let run: Vec<(f64, f64, f64, f64)> = (0..rows)
                .map(|i| (i as f64, 0.0, 5.0, 1e-4))
                .collect();
            let r = gain_reestimate(0.02, &run);
            assert!(r.insufficient_data, "{rows} rows must be refused");
            assert_eq!(
                r.gain_new, 0.02,
                "{rows} rows: the standing estimate is kept"
            );
            assert!(r.gain_new.is_finite(), "{rows} rows: no explosion");
        }
    }

    #[test]
    fn a_run_at_the_guard_is_trusted_and_computed() {
        // room A's REAL alarm #1 had exactly 5 rows — at N = 5 it stays trusted,
        // so the guard costs no real alarm its reading. (The threshold is
        // PROPOSED, not ruled: it interacts with real alarms and cannot be
        // tuned on n=2.)
        let run: Vec<(f64, f64, f64, f64)> = vec![
            (0.0, 0.0, 0.10, 1.0),
            (1.0, 0.0, -0.20, 2.0),
            (2.0, 0.0, 0.30, 1.0),
            (3.0, 0.0, 0.05, 3.0),
            (4.0, 0.0, -0.15, 2.0),
        ];
        let r = gain_reestimate(0.02, &run);
        assert!(!r.insufficient_data, "exactly 5 rows meet the guard");
        let denom: f64 = run.iter().map(|s| s.3 * s.3).sum();
        let numer: f64 = run.iter().map(|s| s.3 * s.2).sum();
        assert_eq!(
            r.gain_new,
            0.02 + numer / denom.max(MIN_RUN_ROWS as f64 * CLICK_GRID_VARIANCE)
        );
    }

    #[test]
    fn the_denominator_floor_bounds_a_barely_moving_dial() {
        // at/above the guard, a run whose dial barely moved apart from the
        // others: unfloored the least squares explodes (numer/denom ~ 5e4
        // here); floored at the rows' own click-grid variance it cannot.
        let run: Vec<(f64, f64, f64, f64)> =
            (0..6).map(|i| (i as f64, 0.0, 5.0, 1e-4)).collect();
        let denom: f64 = run.iter().map(|s| s.3 * s.3).sum();
        let numer: f64 = run.iter().map(|s| s.3 * s.2).sum();
        assert!(
            numer / denom > 100.0,
            "unfloored this explodes: {}",
            numer / denom
        );
        let r = gain_reestimate(0.02, &run);
        assert!(!r.insufficient_data);
        let floored = denom.max(6.0 * CLICK_GRID_VARIANCE);
        assert_eq!(r.gain_new, 0.02 + numer / floored);
        assert!(
            (r.gain_new - 0.02).abs() < 1.0,
            "no explosion: {}",
            r.gain_new
        );
    }

    #[test]
    fn a_guarded_alarms_line_marks_the_reading_insufficient_data() {
        // patch 2 §1's mark, on the info line beside the gains: the standing
        // estimate is kept and the line says why — the alarm stands counted
        let w = Wants::default();
        let stream = until(&flipped(2.0, 456.0, 420.0), 450.0);
        let ga = alarm_group(&stream, "g", &tender(N - 1), None, &w, 1.0).unwrap();
        let a = crossings(&ga).remove(0);
        let plain = alarm_line(&a);
        assert!(!plain.contains("insufficient data"), "{plain}");
        let guarded = Alarm {
            gain_insufficient_data: true,
            run_samples: MIN_RUN_ROWS - 1,
            gain_new: a.gain_old,
            ..a.clone()
        };
        let line = alarm_line(&guarded);
        assert!(
            line.contains(&format!(
                "gain reading insufficient data: {} rows < {}",
                MIN_RUN_ROWS - 1,
                MIN_RUN_ROWS
            )),
            "{line}"
        );
        assert!(
            line.contains(&format!("gain {:.5} -> {:.5}", a.gain_old, a.gain_old)),
            "the standing estimate is kept on the line: {line}"
        );
    }

    #[test]
    fn the_diag_line_carries_the_run_the_denominator_and_the_yardstick() {
        // patch 2 §3: per spoken alarm, the detection-run length, the
        // least-squares denominator and the σ yardstick (unit × √excitation) —
        // so relative σ values convert back to absolute ones and short-run
        // artifacts are read directly, not inferred
        let w = Wants::default();
        let stream = until(&flipped(2.0, 456.0, 420.0), 450.0);
        let ga = alarm_group(&stream, "g", &tender(N - 1), None, &w, 1.0).unwrap();
        let a = crossings(&ga).remove(0);
        let line = attribution_diag_line(&a);
        assert!(line.contains(&format!("run {} ", a.run_samples)), "{line}");
        assert!(
            line.contains(&format!("denom {:.6e}", a.gain_denom)),
            "{line}"
        );
        assert!(
            line.contains(&format!("yardstick {:.6e}", a.sigma * a.excitation)),
            "{line}"
        );
        assert!(!line.contains("insufficient-data"), "{line}");
        let guarded = Alarm {
            gain_insufficient_data: true,
            ..a.clone()
        };
        let line = attribution_diag_line(&guarded);
        assert!(line.contains("gain-reading insufficient-data"), "{line}");
    }

    #[test]
    fn the_diag_line_renders_every_verdict() {
        // each failure print, on a hand-set diag: the line names the verdict
        // and prints "-" where the chain stopped before a value existed
        let w = Wants::default();
        let stream = until(&lagged_pair(2.0, 1.0, 0.05, 470.0, None, None), 470.0);
        let read = alarms_for_dial_read_with(
            &stream,
            "g",
            &tender(0),
            "param_0",
            &w,
            1.0,
            &mut Completions::default(),
        );
        let base = read.attributed[0].clone();
        for (verdict, word) in [
            (AttrVerdict::NoDialBuffer, "no-dial-buffer"),
            (AttrVerdict::NoLag, "no-lag"),
            (AttrVerdict::RerunUnavailable, "rerun-unavailable"),
            (AttrVerdict::OverAllowance, "over-allowance"),
            (AttrVerdict::ManifestEmpty, "manifest-empty"),
            (AttrVerdict::Attributed, "attributed"),
        ] {
            let mut a = base.clone();
            a.attr_diag = AttrDiag {
                verdict,
                lag: None,
                rerun_dz: None,
                k: 1.0,
                window: None,
                taps: 0,
            };
            let line = attribution_diag_line(&a);
            assert!(
                line.starts_with("ATTR-DIAG tender-1/objective_0 <- tender-0/param_0 at "),
                "{line}"
            );
            assert!(line.contains(&format!("verdict {word} ")), "{line}");
            assert!(
                line.contains("lag - rerun_dz - k 1.000 window - taps 0"),
                "{line}"
            );
        }
        // a mixed production shape: the chain stopped at the re-run — lag and
        // window exist, rerun_dz does not
        let mut a = base.clone();
        a.attr_diag = AttrDiag {
            verdict: AttrVerdict::RerunUnavailable,
            lag: Some(1.023),
            rerun_dz: None,
            k: 1.0,
            window: Some((437.8, 439.8)),
            taps: 0,
        };
        let line = attribution_diag_line(&a);
        assert!(line.contains("verdict rerun-unavailable "), "{line}");
        assert!(line.contains("lag 1.023 rerun_dz - "), "{line}");
        assert!(line.contains("window [437.8,439.8] taps 0"), "{line}");
    }

    #[test]
    fn the_diag_line_carries_the_attributed_path_with_its_values() {
        // the plain lag transient: the existing attribution test pins lag,
        // rerun_dz and the manifest — the diag line must carry the same values
        let w = Wants::default();
        let stream = until(&lagged_pair(2.0, 1.0, 0.05, 470.0, None, None), 470.0);
        let read = alarms_for_dial_read_with(
            &stream,
            "g",
            &tender(0),
            "param_0",
            &w,
            1.0,
            &mut Completions::default(),
        );
        assert_eq!(read.attributed.len(), 1, "{:?}", read.attributed);
        let a = &read.attributed[0];
        let att = a
            .attributed
            .as_ref()
            .expect("the attribution rides the alarm");
        let line = attribution_diag_line(a);
        assert!(line.contains("verdict attributed "), "{line}");
        assert!(line.contains(&format!("lag {:.3} ", att.lag)), "{line}");
        assert!(
            line.contains(&format!("rerun_dz {:.3} ", att.rerun_dz)),
            "{line}"
        );
        assert!(
            line.contains(&format!("taps {}", att.steps.len())),
            "{line}"
        );
        assert!(line.contains("window ["), "{line}");
        assert!(line.contains("k 1.000"), "{line}");
    }

    #[test]
    fn a_counted_alarms_diag_names_a_failure_verdict() {
        // both standing fixtures of the existing five: the alarm stands, so
        // the diag names a failure — never `attributed` — beside the values
        for stream in [
            until(
                &lagged_pair(2.0, 1.0, 0.05, 470.0, Some(448.0), None),
                470.0,
            ),
            until(
                &lagged_pair(2.0, 1.0, 0.05, 470.0, Some(455.0), Some(452.0)),
                470.0,
            ),
        ] {
            let w = Wants::default();
            let read = alarms_for_dial_read_with(
                &stream,
                "g",
                &tender(0),
                "param_0",
                &w,
                1.0,
                &mut Completions::default(),
            );
            assert_eq!(read.crossings.len(), 1, "{:?}", read.crossings);
            assert!(read.attributed.is_empty(), "{:?}", read.attributed);
            let line = attribution_diag_line(&read.crossings[0]);
            assert!(line.starts_with("ATTR-DIAG "), "{line}");
            assert!(!line.contains("verdict attributed "), "{line}");
            assert!(line.contains("k 1.000"), "{line}");
        }
    }

    /// The CUSUM state of one (listener, reading) ← (dial, param) in an evaluation.
    fn cusum_of<'a>(ga: &'a GroupAlarm, dial: &str) -> &'a CusumState {
        ga.fits
            .iter()
            .find(|f| f.reading == "objective_0")
            .expect("the reading key")
            .relationships
            .iter()
            .find(|r| r.dial_tender == dial && r.dial_param == "param_0")
            .expect("the relationship")
            .cusum
            .as_ref()
            .expect("a CUSUM runs on a cross relationship that moved")
    }

    fn rel_state<'a>(ga: &'a GroupAlarm, dial: &str) -> &'a RelationshipAlarm {
        ga.fits
            .iter()
            .find(|f| f.reading == "objective_0")
            .unwrap()
            .relationships
            .iter()
            .find(|r| r.dial_tender == dial && r.dial_param == "param_0")
            .unwrap()
    }

    #[test]
    fn the_alarm_is_silent_under_no_change_over_a_long_room() {
        let w = Wants::default();
        let (full, _) = fly(2.0, 480.0, None);
        // every four seconds from the first full reference window on: no crossing,
        // anywhere — the residual of an unchanged world is white through the CUSUM
        let mut evaluations = 0usize;
        let mut total_crossings = 0usize;
        for now in (200..=480).step_by(4) {
            let stream = until(&full, now as f64);
            for l in tenders(&stream, "g") {
                let ga = alarm_group(&stream, "g", &l, None, &w, 1.0).expect("rows");
                assert!(ga.error.is_none(), "{:?}", ga.error);
                assert!(
                    !ga.regime.expect("a regime finding").changed,
                    "now {now}: {l}: the long window's noise differs under no change"
                );
                evaluations += 1;
                for f in &ga.fits {
                    for r in &f.relationships {
                        if let Some(c) = &r.cusum {
                            // zero is what we expect to see; the budget below is the rule.
                            // The gate never holds under no change, and every fed
                            // relationship carries excitation — the dial moved apart from
                            // the others enough to score
                            assert!(
                                !c.gate.held,
                                "now {now}: {} <- {} held: {:?}",
                                l, r.dial_tender, c.gate
                            );
                            assert!(
                                c.gate.scatter_bar > 1.0
                                    && c.gate.t_bar > 0.0
                                    && c.gate.t_bar.is_finite(),
                                "now {now}: {} <- {} bars {:?}",
                                l,
                                r.dial_tender,
                                c.gate
                            );
                            assert!(
                                c.excitation > 0.0,
                                "now {now}: {} <- {} excitation {}",
                                l,
                                r.dial_tender,
                                c.excitation
                            );
                            if let Some(a) = &c.last {
                                eprintln!(
                                    "now {now}: {} <- {} crossed at {:.1} ({:?})",
                                    l, r.dial_tender, a.at, a.direction
                                );
                            }
                            total_crossings += c.crossings;
                            assert!(
                                c.fed > 0,
                                "now {now}: {} <- {} fed nothing",
                                l,
                                r.dial_tender
                            );
                            // the sums stand wherever white noise left them — they never
                            // reached h; the input itself is white: its mean near zero,
                            // its scatter near one
                            assert!(c.s_pos < c.h && c.s_neg > -c.h);
                            // five standard errors of a white mean; and the input's
                            // scatter inside its scale band — the centre the two
                            // fits' degrees of freedom put under it (≈ 0.98 on the
                            // bench) and TWO errors, each named: the window's
                            // internal scatter (1/√(2·n_eff)) and the unit's own —
                            // σ_short is a MAD estimate, relative variance
                            // 1.36/n_ref a row (≈ 0.61 half-width on the bench).
                            // The record: the offline probe (355 windows, five
                            // pairs, this exact math) runs 0.698..1.421, centred
                            // just under one, its widest departure 0.43 from the
                            // centre — against the 0.14 the bare GATE_Z/√n_eff band
                            // left at its edge (the review's minor on PR 2c); CI
                            // had breached that band's 0.7·GATE_Z predecessor at
                            // 0.5887 and 1.4120.
                            let five = 5.0 / (c.fed.max(1) as f64).sqrt();
                            assert!(
                                c.z_mean.abs() < five,
                                "now {now}: {} <- {} fed {} z_mean {}",
                                l,
                                r.dial_tender,
                                c.fed,
                                c.z_mean
                            );
                            assert!(
                                (c.z_sd - c.band_centre).abs() < c.band_half,
                                "now {now}: {} <- {} z_sd {} vs centre {} ± {} at n_eff {}",
                                l,
                                r.dial_tender,
                                c.z_sd,
                                c.band_centre,
                                c.band_half,
                                c.gate.n_eff
                            );
                        }
                    }
                }
            }
        }
        assert!(evaluations > 300, "{evaluations} evaluations");
        // Y = 1 per relationship-hour: thirty relationships over 280 s is 2.33
        // relationship-hours, so the rule allows two; the expectation is none, and
        // every crossing is re-seen by the overlapping evaluations, so this counts
        // episodes several times over
        let relationship_hours = 30.0 * 280.0 / 3600.0;
        assert!(
            total_crossings as f64 <= w.false_alarms_per_hour * relationship_hours,
            "{total_crossings} crossings over {relationship_hours:.2} relationship-hours"
        );
    }

    #[test]
    fn an_inverted_edge_alarms_within_the_notice_window_on_the_right_relationship_only() {
        let w = Wants::default();
        let stream = until(&flipped(2.0, 456.0, 420.0), 450.0);
        let listener = tender(N - 1);
        let ga = alarm_group(&stream, "g", &listener, None, &w, 1.0).expect("rows");
        assert!(ga.error.is_none(), "{:?}", ga.error);
        // the windows: the detection window is X wide through the last row; the
        // reference is the W before it — the fit the residual is measured against
        let now = stream
            .get(&("g".to_string(), listener.clone()))
            .unwrap()
            .last()
            .unwrap()
            .t;
        assert!(now > 449.0 && now <= 450.0, "last row {now}");
        let d = w.notice_within_secs;
        let win = w.max_window_secs;
        assert!((ga.detection.0 - (now - d)).abs() < 1e-9);
        assert!((ga.detection.1 - now).abs() < 1e-9);
        assert!((ga.reference.1 - (now - d)).abs() < 1e-9);
        assert!((ga.reference.0 - (now - d - win)).abs() < 1e-9);
        assert_eq!(
            ga.reference.1, ga.detection.0,
            "the reference ends where the detection begins"
        );

        // the flipped relationship: a downward crossing within X of the flip
        let c = cusum_of(&ga, &tender(0));
        let a = c.last.as_ref().expect("the inverted edge alarms");
        assert_eq!(a.listener, listener);
        assert_eq!(a.reading, "objective_0");
        assert_eq!(a.dial_tender, tender(0));
        assert_eq!(a.dial_param, "param_0");
        assert_eq!(
            a.direction,
            Direction::Down,
            "the inverted edge lowers the share"
        );
        assert!(a.at >= 420.0, "no alarm before the change: {:?}", a.at);
        assert!(
            a.at - 420.0 <= 30.0,
            "noticed within X: {} s after the flip",
            a.at - 420.0
        );
        assert!(
            a.since >= 420.0 - 2.0 && a.since <= a.at,
            "the run began at the change: {:?}",
            a.since
        );
        assert!(a.dz < -1.5, "the demodulated shift {:+.2}σ", a.dz);
        assert!(a.dz > -4.0, "the demodulated shift {:+.2}σ", a.dz);
        assert!(a.crossings >= 1);
        assert!(a.fed >= 50, "{} samples fed over 30 s at ~2.7/s", a.fed);
        // the reference gain is the OLD truth within its bar; the run's gain is the NEW
        assert!(a.bar.is_finite() && a.bar > 0.0);
        assert!(
            (a.gain_old - FLIP_OLD).abs() <= 4.0 * a.bar,
            "gain_old {:.5} ± {:.5} vs {FLIP_OLD:.5}",
            a.gain_old,
            a.bar
        );
        assert!(
            (a.gain_new - FLIP_NEW).abs() < 0.15 * FLIP_NEW,
            "gain_new {:.5} vs {FLIP_NEW:.5}",
            a.gain_new
        );
        // the unit in force: the fit's scatter floored at the click grid —
        // this edge's floor binds (|gain|·1/√12 > σ_fit) and the unit says so
        let floor = a.gain_old.abs() / (12.0f64).sqrt();
        assert!(
            (a.sigma - a.sigma_fit.max(floor)).abs() < 1e-9,
            "the unit {} vs σ_fit {} floored at {}",
            a.sigma,
            a.sigma_fit,
            floor
        );
        assert!(
            (a.center - NEUTRAL).abs() < 0.5,
            "the dial's center {}",
            a.center
        );
        assert!(
            (a.excursion - 2.0).abs() < 0.5,
            "the murmur's amplitude {}",
            a.excursion
        );
        assert!(a.run_samples >= 50);
        // the parameters are the reference fit's own derivation
        let p = ga.params.expect("params");
        assert_eq!(p.k, 1.0);
        assert!(p.h > 4.0 && p.h < 9.0, "h {}", p.h);
        assert_eq!(c.k, p.k);
        assert_eq!(c.h, p.h);

        // every other relationship on this listener is silent, and the own dial
        // has no CUSUM — the budget counts the cross relationships
        for j in 1..N - 1 {
            let other = cusum_of(&ga, &tender(j));
            assert!(other.last.is_none(), "dial {j} crossed: {:?}", other.last);
            assert_eq!(other.crossings, 0);
        }
        let own = rel_state(&ga, &tender(N - 1));
        assert!(own.cusum.is_none());
        assert!(own.why.as_deref().unwrap().contains("own"));

        // the inversion changes only node 6 ← node 1: no other listener alarms on
        // dial 1, and nobody alarms on any other dial
        for l in 0..N - 1 {
            let ga = alarm_group(&stream, "g", &tender(l), None, &w, 1.0).expect("rows");
            assert!(
                crossings(&ga).is_empty(),
                "listener {l}: {:?}",
                crossings(&ga)
            );
        }
        let dial_alarms = alarms_for_dial(&stream, "g", &tender(0), "param_0", &w, 1.0);
        assert_eq!(dial_alarms.len(), 1, "{:?}", dial_alarms);
        assert_eq!(dial_alarms[0].listener, listener);
        assert!(alarms_for_dial(&stream, "g", &tender(3), "param_0", &w, 1.0).is_empty());
        // the same crossing from both doors
        assert_eq!(dial_alarms[0], c.last.clone().unwrap());

        // sharper every second: a later evaluation sees a longer run and a closer gain
        let later = until(&flipped(2.0, 456.0, 420.0), 455.0);
        let ga2 = alarm_group(&later, "g", &tender(N - 1), None, &w, 1.0).unwrap();
        let a2 = cusum_of(&ga2, &tender(0)).last.clone().unwrap();
        assert!(
            a2.run_samples + 5 >= a.run_samples,
            "{} vs {}",
            a2.run_samples,
            a.run_samples
        );
        assert!(
            (a2.gain_new - FLIP_NEW).abs() < 0.08 * FLIP_NEW,
            "{:.5}",
            a2.gain_new
        );
        assert_eq!(a2.direction, Direction::Down);
    }

    #[test]
    fn the_reference_window_is_what_decides_whether_a_change_still_shows() {
        let w = Wants::default();
        // a change the reference window has fully absorbed (at 300, read at 450):
        // the detection window is white — the map has re-estimated, nothing shows
        let old = until(&flipped(2.0, 456.0, 300.0), 450.0);
        let ga = alarm_group(&old, "g", &tender(N - 1), None, &w, 1.0).unwrap();
        let c = cusum_of(&ga, &tender(0));
        assert!(c.last.is_none(), "{:?}", c.last);
        assert!((c.fed as f64) > 50.0);

        // a change inside the reference window (at 400: a third of it): the
        // reference gain is a compromise, and the detection rows still carry the
        // rest of the shift — the map has not caught up and the input shows it. (A
        // third of a 2.8σ move at this murmur sits near the edge of what the CUSUM
        // can cross inside X; the crossing is not promised here — the sign is.)
        let partly = until(&flipped(2.0, 456.0, 400.0), 450.0);
        let ga = alarm_group(&partly, "g", &tender(N - 1), None, &w, 1.0).unwrap();
        let c = cusum_of(&ga, &tender(0));
        assert!(
            c.z_mean < -0.5,
            "the remaining shift shows in the input: {}",
            c.z_mean
        );
        assert!(c.z_mean > -2.0, "a third of it, not all: {}", c.z_mean);
        if let Some(a) = &c.last {
            assert_eq!(a.direction, Direction::Down, "never the wrong way");
        }
        let gf_ref = fit_group_at(&partly, "g", &tender(N - 1), &w, 1.0, Some(c.window.0)).unwrap();
        let r0 = gf_ref.fits[0]
            .relationships
            .iter()
            .find(|r| r.dial_tender == tender(0))
            .unwrap();
        assert!(
            r0.gain < FLIP_OLD && r0.gain > FLIP_NEW,
            "the reference is a compromise: {:.5}",
            r0.gain
        );

        // a change ten seconds before the read: the first crossing within a few
        // samples of it, the latest near the window's end — both inside X
        let late = until(&flipped(2.0, 456.0, 440.0), 450.0);
        let ga = alarm_group(&late, "g", &tender(N - 1), None, &w, 1.0).unwrap();
        let c = cusum_of(&ga, &tender(0));
        let a = c.last.clone().expect("a fresh change shows");
        // under the unit's floor the crossing needs a few more rows than the
        // bare fit's scatter asked — still a handful of samples, still inside X
        assert!(
            a.at >= 440.0 && a.at <= 450.0,
            "the first crossing {:?}",
            a.at
        );
        assert!(
            a.last_crossing >= a.at && a.last_crossing <= 450.0,
            "{:?}",
            a.last_crossing
        );
        assert!(
            a.since >= 438.0 && a.since <= a.at,
            "the change point {:?}",
            a.since
        );
        assert!(
            a.crossings >= 2,
            "re-crossed while the shift persisted: {}",
            a.crossings
        );
        assert!(
            a.run_samples >= 3 && a.run_samples <= 40,
            "{} run samples",
            a.run_samples
        );
    }

    #[test]
    fn a_dial_at_rest_anywhere_has_no_excitation_and_is_silent() {
        let w = Wants::default();
        // Two worlds: tender 3's dial held from 420 s on — once at NEUTRAL (its old
        // center) and once at 53.0, far off it. The readings follow, as the world
        // writes them. In both the dial did not move apart from the others over the
        // detection window: no excitation, no CUSUM, nothing crosses anywhere. This
        // is the check that discriminates the old failure — a resting dial fed with
        // a constant sign because it sat off its measured center.
        for held_at in [NEUTRAL, 53.0] {
            let (full, _) = fly_world_noise(
                &World::mesh(),
                2.0,
                456.0,
                None,
                None,
                Some((3, 420.0, held_at)),
                None,
                N - 1,
            );
            let stream = until(&full, 456.0);
            let ga = alarm_group(&stream, "g", &tender(N - 1), None, &w, 1.0).unwrap();
            let r = rel_state(&ga, &tender(3));
            assert!(r.cusum.is_none(), "held at {held_at}: {:?}", r.cusum);
            // held: by the completion rule when its reference cannot be identified
            // from stillness ("incomplete"), else by the detection window's silence
            let why = r.why.as_deref().unwrap();
            assert!(
                why.contains("no excitation") || why.starts_with("incomplete"),
                "held at {held_at}: {:?}",
                r.why
            );
            assert!(crossings(&ga).is_empty(), "held at {held_at}");
            for l in 0..N {
                let ga = alarm_group(&stream, "g", &tender(l), None, &w, 1.0).unwrap();
                assert!(
                    crossings(&ga).is_empty(),
                    "listener {l}, held at {held_at}: {:?}",
                    crossings(&ga)
                );
            }
            // the sparse dial (tender 5, at rest eight trials in nine) is NOT a rest
            // case: its scored rows are all fed — nothing is skipped for being at
            // rest — and it is silent
            let ga4 = alarm_group(&stream, "g", &tender(4), None, &w, 1.0).unwrap();
            // under the completion rule the sparse dial may instead be HELD — its
            // gain not identifiable enough from sparse movement to be alarmable
            let sparse_state = rel_state(&ga4, &tender(5));
            if let Some(c) = &sparse_state.cusum {
                let sparse = c;
                assert!(
                    sparse.skipped <= 2,
                    "held at {held_at}: skipped {}",
                    sparse.skipped
                );
                assert!(
                    sparse.excitation > 0.0,
                    "held at {held_at}: the sparse dial's excitation {}",
                    sparse.excitation
                );
                assert!(
                    sparse.last.is_none(),
                    "held at {held_at}: {:?}",
                    sparse.last
                );
            } else {
                assert!(
                    sparse_state
                        .why
                        .as_deref()
                        .is_some_and(|w| w.starts_with("incomplete")),
                    "held at {held_at}: the sparse dial held as not alarmable: {:?}",
                    sparse_state.why
                );
            }
        }
    }

    #[test]
    fn a_change_inside_the_detection_window_cannot_move_the_unit() {
        let w = Wants::default();
        // the flip at 420, and from 420 on +5.0 on every reading of every tender —
        // a level change inside the detection window. The live window's long
        // scatter sees it; the reference window's short scatter cannot: it ends
        // where the change begins. The unit is the short one — the same number as
        // the reference fit's σ_short, to the bit.
        let (full, _) = fly_flipped(2.0, 456.0, 420.0);
        let mut full = full;
        for (key, buf) in full.iter_mut() {
            let rows: Vec<StreamRow> = buf.iter().cloned().collect();
            let mut fresh = TenderBuffer::new(key.1.clone(), usize::MAX, f64::INFINITY);
            for mut r in rows {
                if r.t >= 420.0 {
                    for v in r.readings.values_mut() {
                        *v += 5.0;
                    }
                }
                fresh.push(r);
            }
            *buf = fresh;
        }
        let stream = until(&full, 450.0);
        let listener = tender(N - 1);
        let ga = alarm_group(&stream, "g", &listener, None, &w, 1.0).unwrap();
        assert!(ga.error.is_none(), "{:?}", ga.error);
        let a = cusum_of(&ga, &tender(0))
            .last
            .clone()
            .expect("the inverted edge alarms");
        // the unit is the reference window's own word, to the bit: its σ_short
        // floored at the click grid — and nothing inside the detection window
        // can move either term
        let floor = a.gain_old.abs() / (12.0f64).sqrt();
        assert!(
            (a.sigma - a.sigma_fit.max(floor)).abs() < 1e-9,
            "the unit {} vs σ_fit {} floored at {}",
            a.sigma,
            a.sigma_fit,
            floor
        );
        // the same relationship's live-window σ_long, through `now`, carries the
        // change — the number that says why the unit is the short one
        let live = fit_group_at(&stream, "g", &listener, &w, 1.0, None).unwrap();
        let lf = live
            .fits
            .iter()
            .find(|f| f.reading == "objective_0")
            .unwrap();
        assert!(
            lf.sigma_long > 1.5 * NOISE,
            "the live window's σ_long {}",
            lf.sigma_long
        );
    }

    #[test]
    fn a_noise_jump_holds_the_edges_says_so_and_releases_when_the_unit_follows() {
        let w = Wants::default();
        // noise ×3 from 420, no flip. Read at 450: the reference window is the old
        // noise — the unit reads 1×, the input 3× — every relationship held, the
        // gate says why, nothing crosses anywhere, and the ratio finding still
        // reads calm: the long and the short scatter agree from before the jump;
        // it lags, by design.
        let (full, _) = fly_world_noise(
            &World::mesh(),
            2.0,
            516.0,
            None,
            None,
            None,
            Some((420.0, 3.0)),
            N - 1,
        );
        let stream = until(&full, 450.0);
        let listener = tender(N - 1);
        let ga = alarm_group(&stream, "g", &listener, None, &w, 1.0).unwrap();
        assert!(ga.error.is_none(), "{:?}", ga.error);
        for f in &ga.fits {
            for r in &f.relationships {
                if let Some(c) = &r.cusum {
                    assert!(
                        c.gate.held,
                        "{}/{}: ratio {} vs bar {}",
                        r.dial_tender, f.reading, c.gate.ratio, c.gate.scatter_bar
                    );
                    assert!(
                        c.gate.ratio > c.gate.scatter_bar,
                        "{}/{}: the numbers must say why: {:?}",
                        r.dial_tender,
                        f.reading,
                        c.gate
                    );
                    assert!(
                        c.gate.secs_x2.is_finite() && c.gate.secs_x2 > 0.0,
                        "{}/{}: the engagement time {:?}",
                        r.dial_tender,
                        f.reading,
                        c.gate.secs_x2
                    );
                    // the held CUSUM is computed as usual — the hold withholds the
                    // report (crossings/alarms_for_dial below), not the arithmetic
                }
            }
        }
        assert!(crossings(&ga).is_empty());
        assert!(alarms_for_dial(&stream, "g", &tender(0), "param_0", &w, 1.0).is_empty());
        assert!(
            !ga.regime.expect("a regime finding").changed,
            "the ratio finding lags, by design"
        );

        // read at 510: the reference window is all new noise — the unit has
        // followed — nothing is held, and now the finding says the long window's
        // noise differs: the ratio sits well below one.
        let stream = until(&full, 510.0);
        let ga = alarm_group(&stream, "g", &listener, None, &w, 1.0).unwrap();
        assert!(ga.error.is_none(), "{:?}", ga.error);
        for f in &ga.fits {
            for r in &f.relationships {
                if let Some(c) = &r.cusum {
                    assert!(
                        !c.gate.held,
                        "{}/{} still held: ratio {} vs bar {}",
                        r.dial_tender, f.reading, c.gate.ratio, c.gate.scatter_bar
                    );
                }
            }
        }
        let regime = ga.regime.expect("a regime finding");
        assert!(regime.changed, "ratio {}", regime.ratio);
        assert!(regime.ratio < 0.75, "ratio {}", regime.ratio);
        // the finding's bar, carried in the open: 5·√(1.36/n_short + 1.36/n_long)
        // — ≈ 0.49 on the bench. 1.36 is the MAD estimator's relative variance
        // per row; the PR 2c spec's 1/0.37 was relative to the sample VARIANCE,
        // a √2 too wide (the design session's own catch, PR 2d's repair C).
        assert!(
            (0.45..=0.55).contains(&regime.bar),
            "the finding's bar {}",
            regime.bar
        );
        assert!(crossings(&ga).is_empty());
    }

    #[test]
    fn a_true_move_inside_a_noise_jump_alarms_while_the_rest_is_held() {
        let w = Wants::default();
        // The flip rides inside the noise jump: the moved relationship's mean
        // share clears the mean-share bar, so the gate does NOT hold it — a move
        // past the bar is a dial, not noise — and it alarms Down within X, its dz
        // inflated by the stale unit until the unit follows. Every other
        // relationship's mean stayed at zero: held.
        let (full, _) = fly_world_noise(
            &World::mesh(),
            2.0,
            456.0,
            None,
            Some(420.0),
            None,
            Some((420.0, 3.0)),
            N - 1,
        );
        let stream = until(&full, 450.0);
        let listener = tender(N - 1);
        let ga = alarm_group(&stream, "g", &listener, None, &w, 1.0).unwrap();
        assert!(ga.error.is_none(), "{:?}", ga.error);
        let moved = cusum_of(&ga, &tender(0));
        assert!(
            !moved.gate.held,
            "the moved edge is a dial: {:?}",
            moved.gate
        );
        assert!(
            moved.gate.t.abs() > moved.gate.t_bar,
            "the move's t must clear the bar: {:?}",
            moved.gate
        );
        let a = moved
            .last
            .as_ref()
            .expect("the moved edge alarms inside the jump");
        assert_eq!(a.direction, Direction::Down);
        assert!(
            a.at >= 420.0 && a.at - 420.0 <= w.notice_within_secs,
            "noticed within X: {:?}",
            a.at
        );
        for f in &ga.fits {
            for r in &f.relationships {
                if r.dial_tender == tender(0) {
                    continue;
                }
                if let Some(c) = &r.cusum {
                    assert!(
                        c.gate.held,
                        "{}/{} unmoved yet unheld: {:?}",
                        r.dial_tender, f.reading, c.gate
                    );
                }
            }
        }
        // the reported crossings are the moved edge's alone — the held rest is
        // computed but withheld
        let found = crossings(&ga);
        assert_eq!(found.len(), 1, "{:?}", found);
        assert_eq!(found[0].dial_tender, tender(0));
        assert_eq!(found[0].listener, listener);
        let dial_alarms = alarms_for_dial(&stream, "g", &tender(0), "param_0", &w, 1.0);
        assert_eq!(dial_alarms.len(), 1, "{:?}", dial_alarms);
    }

    #[test]
    fn a_move_on_a_sparse_dial_is_not_held_and_alarms_within_the_notice_window() {
        let w = Wants::default();
        // The review's major on PR 2c: on a dial that rests most of the time the
        // resting rows carry z ≈ 0 — x̃ ≈ 0 kills the row's noise too — so a real
        // move's own footprint was all the input's scatter and its mean share
        // collapsed to ≈ √f: the old gate's exact signature of noise, and every
        // tripping move on such a dial was held, the deeper the more surely. The
        // move's t models the footprint instead of counting it as scatter: not
        // held, with or without a noise jump, and the CUSUM crosses within X;
        // the other relationships on that listener stay silent (the leak's cure).
        //
        // The amplitude is 6.4, not the dense dial's 2: the sparse dial's move in
        // the weighted CUSUM's currency is μ = Δg·√S/σ = 0.44·δ — at δ = 2 that
        // is 0.88, UNDER k = 1, so the CUSUM's own drift points AWAY from crossing
        // and a crossing there is the window's noise (the first run's 426.4 was);
        // at 6.4 it is 2.8, the dense dial's own size, and the crossing is the
        // move's. (A sparse dial's murmur amplitude is PR 4's derivation:
        // δ ≥ k·σ/(gain·√(f·n)) for the CUSUM to trip on a move of k.)
        for noise_from in [None, Some((420.0, 3.0))] {
            let (full, _) = fly_world_noise(
                &World::mesh(),
                6.4,
                456.0,
                None,
                Some(420.0),
                None,
                noise_from,
                0,
            );
            let stream = until(&full, 450.0);
            let listener = tender(N - 1);
            let ga = alarm_group(&stream, "g", &listener, None, &w, 1.0).unwrap();
            assert!(ga.error.is_none(), "{:?}", ga.error);
            let c = cusum_of(&ga, &tender(0));
            eprintln!(
                "noise_from {noise_from:?}: t {:.2} t_bar {:.2} sigma_hat {:.2} z_mean {:.3} ratio {:.2} scatter_bar {:.2} n_eff {:.1} n_rows_eff {:.0} fed {}",
                c.gate.t,
                c.gate.t_bar,
                c.gate.sigma_hat,
                c.z_mean,
                c.gate.ratio,
                c.gate.scatter_bar,
                c.gate.n_eff,
                c.gate.n_rows_eff,
                c.fed
            );
            assert!(
                !c.gate.held,
                "noise_from {noise_from:?}: the sparse dial's move is held: {:?}",
                c.gate
            );
            assert!(
                c.gate.t.abs() >= c.gate.t_bar,
                "noise_from {noise_from:?}: t {:.2} vs bar {:.2}",
                c.gate.t,
                c.gate.t_bar
            );
            // the current noise, read from the window's own residuals: ≈ 1
            // without a jump, ≈ 3 inside it — the move's footprint does not
            // inflate it
            let regime = if noise_from.is_some() { 3.0 } else { 1.0 };
            assert!(
                (c.gate.sigma_hat - regime).abs() < 0.5 * regime,
                "noise_from {noise_from:?}: σ̂ {:.2} against the regime's {}",
                c.gate.sigma_hat,
                regime
            );
            assert!(
                c.gate.ratio > c.gate.scatter_bar,
                "the move IS the scatter — the old gate held exactly here: ratio {:.2} vs bar {:.2}",
                c.gate.ratio,
                c.gate.scatter_bar
            );
            // the move per unit excitation is above k: the crossing below is the
            // move's drift, not the window's noise
            assert!(
                c.z_mean.abs() > 1.0,
                "noise_from {noise_from:?}: z_mean {:.3} — under k a crossing is noise",
                c.z_mean
            );
            let a = c.last.as_ref().unwrap_or_else(|| {
                panic!(
                    "noise_from {noise_from:?}: no crossing on the sparse dial — fed {} s_pos {:.3} s_neg {:.3} z_mean {:.3} z_sd {:.3}",
                    c.fed, c.s_pos, c.s_neg, c.z_mean, c.z_sd
                )
            });
            assert_eq!(a.direction, Direction::Down, "noise_from {noise_from:?}");
            assert!(
                a.at >= 420.0 && a.at - 420.0 <= w.notice_within_secs,
                "noise_from {noise_from:?}: noticed within X — at {:.1} since {:.1} ({:.1} s after the flip)",
                a.at,
                a.since,
                a.at - 420.0
            );
            // the reported crossings are the moved edge's alone
            let found = crossings(&ga);
            assert_eq!(found.len(), 1, "noise_from {noise_from:?}: {:?}", found);
            assert_eq!(found[0].dial_tender, tender(0));
            assert_eq!(found[0].listener, listener);
            let dial_alarms = alarms_for_dial(&stream, "g", &tender(0), "param_0", &w, 1.0);
            assert_eq!(
                dial_alarms.len(),
                1,
                "noise_from {noise_from:?}: {:?}",
                dial_alarms
            );
        }
    }

    #[test]
    fn a_noise_jump_cannot_latch_a_sparse_dial_under_the_floor() {
        let w = Wants::default();
        // The sparse dial (at the dense dial's amplitude), no move, noise ×3 from
        // 420: the input is wide and its mean within five standard errors of the
        // CURRENT noise — held like every other edge while the unit is stale,
        // released once it has followed.
        let (full, _) = fly_world_noise(
            &World::mesh(),
            6.4,
            516.0,
            None,
            None,
            None,
            Some((420.0, 3.0)),
            0,
        );
        let stream = until(&full, 450.0);
        let listener = tender(N - 1);
        let ga = alarm_group(&stream, "g", &listener, None, &w, 1.0).unwrap();
        assert!(ga.error.is_none(), "{:?}", ga.error);
        let c = cusum_of(&ga, &tender(0));
        eprintln!(
            "the jump on the sparse dial: ratio {:.2} scatter_bar {:.2} t {:.2} t_bar {:.2} sigma_hat {:.2}",
            c.gate.ratio, c.gate.scatter_bar, c.gate.t, c.gate.t_bar, c.gate.sigma_hat
        );
        // the unit's floor shrank the jump's z's (σ_fit well under
        // |gain|·1/√12 on this edge): the gate's hold is released — and
        // superseded. The protection that matters is the latch's: the jump
        // cannot cross the floored CUSUM at all, which the two asserts below
        // pin (no crossings, no alarms).
        assert!(!c.gate.held, "the sparse dial under a jump: {:?}", c.gate);
        assert!(c.gate.ratio < c.gate.scatter_bar, "{:?}", c.gate);
        assert!(crossings(&ga).is_empty(), "{:?}", crossings(&ga));
        assert!(
            alarms_for_dial(&stream, "g", &tender(0), "param_0", &w, 1.0).is_empty(),
            "the held edge never reaches the latch"
        );
        // read at 510: the reference window is all new noise — the unit has
        // followed — the sparse dial is released with the rest
        let stream = until(&full, 510.0);
        let ga = alarm_group(&stream, "g", &listener, None, &w, 1.0).unwrap();
        let c = cusum_of(&ga, &tender(0));
        assert!(!c.gate.held, "still held at 510: {:?}", c.gate);

        // The limit, told true: the sparse dial at δ 1 — its move half the dense
        // dial's amplitude in the CUSUM's currency — flipped inside the same ×3
        // jump. Against the triple noise it is a ≈ 3σ event: under the bar, held
        // with the noise by the same two numbers. (At δ 2 CI read t −6.22 against
        // 5.38 — released: the limit sits lower than the arithmetic said, at
        // ≈ 0.76 in the CUSUM's currency under a ×3 jump — under k = 1, a move
        // the CUSUM could not trip on anyway.)
        let (full, _) = fly_world_noise(
            &World::mesh(),
            1.0,
            456.0,
            None,
            Some(420.0),
            None,
            Some((420.0, 3.0)),
            0,
        );
        let stream = until(&full, 450.0);
        let ga = alarm_group(&stream, "g", &listener, None, &w, 1.0).unwrap();
        let c = cusum_of(&ga, &tender(0));
        eprintln!(
            "the small move inside the jump: t {:.2} t_bar {:.2} sigma_hat {:.2} ratio {:.2} scatter_bar {:.2}",
            c.gate.t, c.gate.t_bar, c.gate.sigma_hat, c.gate.ratio, c.gate.scatter_bar
        );
        assert!(
            c.gate.held,
            "a ≈ 3σ event in triple noise is held with it: {:?}",
            c.gate
        );
        assert!(c.gate.ratio > c.gate.scatter_bar, "{:?}", c.gate);
        assert!(c.gate.t.abs() < c.gate.t_bar, "{:?}", c.gate);
        assert!(crossings(&ga).is_empty(), "{:?}", crossings(&ga));
    }

    #[test]
    fn a_dial_that_never_moved_has_no_cusum_and_says_so() {
        let w = Wants::default();
        // tender 4's dial never moves from its center — the readings follow
        let (full, _) = fly_world(&World::mesh(), 2.0, 456.0, None, None, Some((3, 0.0)));
        let stream = until(&full, 456.0);
        let ga = alarm_group(&stream, "g", &tender(N - 1), None, &w, 1.0).unwrap();
        let r = rel_state(&ga, &tender(3));
        assert!(r.cusum.is_none());
        assert!(r.why.as_deref().unwrap().contains("still"), "{:?}", r.why);
        let c = cusum_of(&ga, &tender(0));
        assert!(
            c.last.is_none(),
            "a consistent world alarms nowhere: {:?}",
            c.last
        );
        let five = 5.0 / (c.fed.max(1) as f64).sqrt();
        assert!(c.z_mean.abs() < five, "white: {} ({} fed)", c.z_mean, c.fed);
        assert!(
            (c.z_sd - 1.0).abs() < 0.7 * five,
            "in σ_long units: {} ({} fed)",
            c.z_sd,
            c.fed
        );
    }

    #[test]
    fn a_listener_without_a_reference_window_reports_it_and_guesses_nothing() {
        let w = Wants::default();
        let (full, _) = fly(2.0, 456.0, None);
        // the listener's rows begin inside what would be the reference window
        let mut stream = until(&full, 456.0);
        let buf = stream.get_mut(&("g".to_string(), tender(N - 1))).unwrap();
        let rows: Vec<StreamRow> = buf.window(430.0, f64::INFINITY);
        *buf = TenderBuffer::new(tender(N - 1), usize::MAX, f64::INFINITY);
        for r in rows {
            buf.push(r);
        }
        let ga = alarm_group(&stream, "g", &tender(N - 1), None, &w, 1.0).expect("rows exist");
        assert!(ga.error.is_some(), "{:?}", ga.error);
        assert!(
            ga.error.as_deref().unwrap().contains("reference"),
            "{:?}",
            ga.error
        );
        assert!(ga.fits.is_empty());
        assert!(crossings(&ga).is_empty());
        assert!(alarm_group(&stream, "g", "nobody", None, &w, 1.0).is_none());
    }

    /// Tender `who`'s buffer rebuilt from its rows at or after `from` — a dial that
    /// published nothing before; returns its first row's time.
    fn joined_from(stream: &mut Buffers, who: usize, from: f64) -> f64 {
        let buf = stream.get_mut(&("g".to_string(), tender(who))).unwrap();
        let rows: Vec<StreamRow> = buf.window(from, f64::INFINITY);
        *buf = TenderBuffer::new(tender(who), usize::MAX, f64::INFINITY);
        for r in rows {
            buf.push(r);
        }
        buf.first().unwrap().t
    }

    /// Tender `who`'s buffer rebuilt from its rows before `from` — a dial that went
    /// silent; returns its last row's time.
    fn silent_from(stream: &mut Buffers, who: usize, from: f64) -> f64 {
        let buf = stream.get_mut(&("g".to_string(), tender(who))).unwrap();
        let rows: Vec<StreamRow> = buf.window(f64::NEG_INFINITY, from);
        *buf = TenderBuffer::new(tender(who), usize::MAX, f64::INFINITY);
        for r in rows {
            buf.push(r);
        }
        buf.last().unwrap().t
    }

    #[test]
    fn a_relationship_whose_reference_is_still_forming_has_no_cusum_and_says_how_far() {
        let w = Wants::default();
        let (full, _) = fly(2.0, 480.0, None);
        // The listener is the world's late starter (rows from 110 s): at now ≈ 150
        // the reference window [now − 90, now − 30) = [60, 120) begins before its
        // first row — a sixth of it is seen — and every cross relationship is
        // forming: no CUSUM, the why naming the listener's rows and how far, the
        // group counting them, nothing to cross
        let stream = until(&full, 150.0);
        let listener = tender(N - 1);
        let ga = alarm_group(&stream, "g", &listener, None, &w, 1.0).expect("rows");
        assert!(ga.error.is_none(), "{:?}", ga.error);
        let (start, end) = ga.reference;
        let first_l = stream
            .get(&("g".to_string(), listener.clone()))
            .unwrap()
            .first()
            .unwrap()
            .t;
        assert!(
            start < first_l && first_l < end,
            "the window [{start:.1}, {end:.1}) begins before the listener's first row {first_l}"
        );
        let expected = ((end - first_l) / w.max_window_secs).clamp(0.0, 1.0);
        assert!(
            (expected - 1.0 / 6.0).abs() < 0.02,
            "a sixth of the window observed: {expected}"
        );
        let pct = (expected * 100.0).round() as usize;
        let mut cross = 0usize;
        for f in &ga.fits {
            for r in &f.relationships {
                if r.dial_tender == listener {
                    assert!(
                        r.forming.is_none(),
                        "the own dial is never scored: {:?}",
                        r.why
                    );
                    continue;
                }
                cross += 1;
                assert!(
                    r.cusum.is_none(),
                    "{listener} <- {} scored on a forming reference",
                    r.dial_tender
                );
                assert_eq!(r.forming, Some(expected), "{listener} <- {}", r.dial_tender);
                assert_eq!(
                    r.why.as_deref(),
                    Some(
                        &format!(
                            "reference forming: the listener's rows begin at {first_l:.1} — {pct} % of the window observed"
                        )[..]
                    )
                );
            }
        }
        assert!(cross > 0, "the cross relationships are listed");
        assert_eq!(ga.forming, cross);
        assert!(crossings(&ga).is_empty());
        // The window whole on both sides (every dial began by 110 s): live — a CUSUM
        // each, nothing forming
        let stream = until(&full, 220.0);
        let ga = alarm_group(&stream, "g", &listener, None, &w, 1.0).expect("rows");
        assert!(ga.error.is_none(), "{:?}", ga.error);
        assert_eq!(ga.forming, 0);
        for f in &ga.fits {
            for r in &f.relationships {
                assert!(
                    r.forming.is_none(),
                    "{listener} <- {} still forming at a whole window",
                    r.dial_tender
                );
                if r.dial_tender == listener {
                    continue;
                }
                assert!(
                    r.cusum.is_some(),
                    "{listener} <- {} has no CUSUM at a whole window: {:?}",
                    r.dial_tender,
                    r.why
                );
            }
        }
    }

    #[test]
    fn a_dial_that_joins_inside_the_window_forms_alone() {
        let w = Wants::default();
        let (full, _) = fly(2.0, 480.0, None);
        // Tender 3 published nothing before 300 s: at now ≈ 350 the reference window
        // [260, 320) holds its first rows and not its start — the relationships it
        // feeds form alone, every other one is live
        let mut stream = until(&full, 350.0);
        let joined = joined_from(&mut stream, 3, 300.0);
        let listener = tender(0);
        let ga = alarm_group(&stream, "g", &listener, None, &w, 1.0).expect("rows");
        assert!(ga.error.is_none(), "{:?}", ga.error);
        let (start, end) = ga.reference;
        assert!(
            start < joined && joined < end,
            "the dial joins inside [{start:.1}, {end:.1}): {joined}"
        );
        let expected = ((end - joined) / w.max_window_secs).clamp(0.0, 1.0);
        let pct = (expected * 100.0).round() as usize;
        let (mut forming, mut live) = (0usize, 0usize);
        for f in &ga.fits {
            for r in &f.relationships {
                if r.dial_tender == listener {
                    continue;
                }
                if r.dial_tender == tender(3) {
                    forming += 1;
                    assert!(
                        r.cusum.is_none(),
                        "{listener} <- {} scored on a forming reference",
                        r.dial_tender
                    );
                    assert_eq!(r.forming, Some(expected));
                    assert_eq!(
                        r.why.as_deref(),
                        Some(
                            &format!(
                                "reference forming: the dial's rows begin at {joined:.1} — {pct} % of the window observed"
                            )[..]
                        )
                    );
                } else {
                    live += 1;
                    assert!(
                        r.forming.is_none(),
                        "{listener} <- {} forms at a whole window: {:?}",
                        r.dial_tender,
                        r.why
                    );
                    // live past forming: a CUSUM runs, or the completion rule holds
                    // the relationship as not alarmable (a true-zero or a weak gain)
                    assert!(
                        r.cusum.is_some()
                            || r.why
                                .as_deref()
                                .is_some_and(|w| w.starts_with("incomplete")),
                        "{listener} <- {} has no CUSUM and is not held as incomplete: {:?}",
                        r.dial_tender,
                        r.why
                    );
                }
            }
        }
        assert!(forming > 0 && live > 0, "forming {forming}, live {live}");
        assert_eq!(ga.forming, forming);
        assert!(crossings(&ga).is_empty(), "a plain world crosses nowhere");
        // The window past the dial's first row: everything live
        let mut stream = until(&full, 450.0);
        joined_from(&mut stream, 3, 300.0);
        let ga = alarm_group(&stream, "g", &listener, None, &w, 1.0).expect("rows");
        assert!(ga.error.is_none(), "{:?}", ga.error);
        assert_eq!(ga.forming, 0);
        for f in &ga.fits {
            for r in &f.relationships {
                assert!(
                    r.forming.is_none(),
                    "{listener} <- {} still forming",
                    r.dial_tender
                );
                if r.dial_tender == listener {
                    continue;
                }
                // past forming: a CUSUM runs, or the completion rule holds the
                // relationship as not alarmable (a true-zero or a weak gain)
                assert!(
                    r.cusum.is_some()
                        || r.why
                            .as_deref()
                            .is_some_and(|w| w.starts_with("incomplete")),
                    "{listener} <- {} has no CUSUM and is not held as incomplete: {:?}",
                    r.dial_tender,
                    r.why
                );
            }
        }
    }

    #[test]
    fn a_dial_silent_over_the_window_is_listed_and_says_so() {
        let w = Wants::default();
        let (full, _) = fly(2.0, 480.0, None);
        // Tender 4 stopped publishing at 250 s — before the window's start — and
        // tender 5 began after it: at now ≈ 350 the reference window [260, 320)
        // holds nothing of either — not a column, no relationship — and the
        // evaluation lists both, each with the row that says why
        let mut stream = until(&full, 350.0);
        let last = silent_from(&mut stream, 4, 250.0);
        let began = joined_from(&mut stream, 5, 325.0);
        let listener = tender(0);
        let ga = alarm_group(&stream, "g", &listener, None, &w, 1.0).expect("rows");
        assert!(ga.error.is_none(), "{:?}", ga.error);
        let (start, end) = ga.reference;
        assert!(
            last < start,
            "the silent dial's last row {last} lies before the window [{start:.1}, {end:.1})"
        );
        assert!(
            began >= end,
            "the late dial's first row {began} lies after the window [{start:.1}, {end:.1})"
        );
        let (mut silent, mut late) = (0usize, 0usize);
        for f in &ga.fits {
            for r in &f.relationships {
                if r.dial_tender == tender(4) {
                    silent += 1;
                    assert!(r.cusum.is_none() && r.forming.is_none(), "{r:?}");
                    assert_eq!(r.dial_param, "param_0");
                    assert_eq!(
                        r.why.as_deref(),
                        Some(
                            &format!("no rows over the reference window: last row at {last:.1}")[..]
                        )
                    );
                } else if r.dial_tender == tender(5) {
                    late += 1;
                    assert!(r.cusum.is_none() && r.forming.is_none(), "{r:?}");
                    assert_eq!(
                        r.why.as_deref(),
                        Some(&format!("first row at {began:.1}, none yet in the window")[..])
                    );
                }
            }
        }
        assert_eq!(
            (silent, late),
            (1, 1),
            "each silent dial listed once per reading key: {silent}, {late}"
        );
        assert_eq!(ga.forming, 0);
        assert!(
            crossings(&ga).is_empty(),
            "the silent dials' rows never cross"
        );
    }

    #[test]
    fn the_reading_filter_selects_the_key_the_cusum_runs_on() {
        let w = Wants::default();
        let stream = until(&flipped(2.0, 456.0, 420.0), 450.0);
        let ga = alarm_group(&stream, "g", &tender(N - 1), Some("objective_0"), &w, 1.0).unwrap();
        assert_eq!(ga.fits.len(), 1);
        assert_eq!(crossings(&ga).len(), 1);
        let none = alarm_group(&stream, "g", &tender(N - 1), Some("objective_9"), &w, 1.0).unwrap();
        assert!(none.fits.is_empty());
        assert!(crossings(&none).is_empty());
    }

    #[test]
    fn the_alarm_line_names_the_relationship_the_move_and_the_gains() {
        let w = Wants::default();
        let stream = until(&flipped(2.0, 456.0, 420.0), 450.0);
        let ga = alarm_group(&stream, "g", &tender(N - 1), None, &w, 1.0).unwrap();
        let a = crossings(&ga).remove(0);
        let line = alarm_line(&a);
        assert!(
            line.starts_with("RESIDUAL ALARM: tender-5/objective_0 <- tender-0/param_0 moved "),
            "{line}"
        );
        assert!(
            line.contains(&format!(
                "moved {:.2}sigma (gain {:.5} -> {:.5} ± {:.5})",
                a.dz, a.gain_old, a.gain_new, a.bar
            )),
            "{line}"
        );
        assert!(
            line.contains(&format!("at {:.1} since {:.1}", a.at, a.since)),
            "{line}"
        );
        assert!(
            line.contains(&format!("{} samples", a.run_samples)),
            "{line}"
        );
        assert!(
            line.contains(&format!("fed {} skipped {}", a.fed, a.skipped)),
            "{line}"
        );
        assert!(line.contains("down"), "{line}");
        assert!(line.contains("crossings"), "{line}");
        // the whole line, once, for the eye
        eprintln!("{line}");
    }

    #[test]
    fn the_aimed_levels_are_the_rest_and_its_two_sides_at_the_loudest_known_amplitude() {
        let w = Wants::default();
        let stream = until(&flipped(2.0, 456.0, 420.0), 450.0);
        let ga = alarm_group(&stream, "g", &tender(N - 1), None, &w, 1.0).unwrap();
        let a = crossings(&ga).remove(0);
        // the caller knows the held value and the walked levels
        let v = aimed(&a, Some(50.0), Some(25.0));
        assert_eq!(v["dial"], "param_0");
        assert_eq!(v["levels"], serde_json::json!([25.0, 50.0, 75.0]));
        let reason = v["reason"].as_str().unwrap();
        assert!(reason.starts_with("RESIDUAL ALARM"), "{reason}");
        assert!(
            reason.contains("tender-5") && reason.contains("tender-0"),
            "{reason}"
        );
        assert_eq!(v["alarm"]["listener"], "tender-5");
        assert_eq!(v["alarm"]["direction"], "down");
        // nothing else known: the alarm's own center and excursion
        let fallback = aimed(&a, None, None);
        let levels = fallback["levels"].as_array().unwrap();
        assert_eq!(levels.len(), 3);
        assert!((levels[1].as_f64().unwrap() - a.center).abs() < 1e-9);
        assert!(
            (levels[2].as_f64().unwrap() - levels[0].as_f64().unwrap() - 2.0 * a.excursion).abs()
                < 1e-9
        );
        // the rest alone known: the amplitude still the alarm's
        let half = aimed(&a, Some(50.0), None);
        assert_eq!(
            half["levels"],
            serde_json::json!([(50.0 - a.excursion), 50.0, (50.0 + a.excursion)])
        );
        // no amplitude at all: the alarm stands, the levels are empty and say so
        let mute = Alarm {
            excursion: 0.0,
            ..a.clone()
        };
        let none = aimed(&mute, Some(50.0), Some(0.0));
        assert_eq!(none["levels"], serde_json::json!([]));
        assert!(
            none["reason"].as_str().unwrap().contains("no amplitude"),
            "{}",
            none["reason"]
        );
    }

    #[test]
    fn the_view_carries_the_cusum_state_per_relationship_and_the_two_windows() {
        let w = Wants::default();
        let stream = until(&flipped(2.0, 456.0, 420.0), 450.0);
        let (v, ga) = view_with_alarms(&stream, "g", &tender(N - 1), None, &w, 1.0);
        let ga = ga.expect("rows");
        // PR 1's view is intact
        assert_eq!(v["tender"], "tender-5");
        assert_eq!(v["count"].as_u64(), Some(6));
        assert_eq!(v["params"]["k"].as_f64(), Some(1.0));
        let fits = v["fits"].as_array().unwrap();
        assert_eq!(fits.len(), 1);
        let rels = fits[0]["relationships"].as_array().unwrap();
        assert_eq!(rels.len(), 6);
        // the alarm's windows beside it
        let alarm = &v["alarm"];
        assert_eq!(alarm["detection"], serde_json::json!(ga.detection));
        assert_eq!(alarm["reference"], serde_json::json!(ga.reference));
        assert_eq!(alarm["hold_secs"].as_f64(), Some(hold_secs(&w)));
        assert_eq!(alarm["h"].as_f64(), Some(ga.params.unwrap().h));
        // every cross relationship that moved carries its CUSUM; the own one says why not
        let r0 = rels
            .iter()
            .find(|r| r["dial_tender"] == "tender-0")
            .unwrap();
        let c = &r0["cusum"];
        assert_eq!(c["k"].as_f64(), Some(1.0));
        assert!(c["h"].as_f64().unwrap() > 4.0);
        assert_eq!(c["window"], serde_json::json!(ga.detection));
        assert!(c["last"]["direction"].as_str() == Some("down"));
        assert!(c["last"]["at"].as_f64().unwrap() >= 420.0);
        assert_eq!(c["last"]["listener"], "tender-5");
        assert!(
            c["z_mean"].as_f64().unwrap() < -0.5,
            "the input's mean {}",
            c["z_mean"]
        );
        assert!(
            c["z_sd"].as_f64().unwrap() > 0.3 && c["z_sd"].as_f64().unwrap() < 3.0,
            "{}",
            c["z_sd"]
        );
        for j in 1..5 {
            let r = rels
                .iter()
                .find(|r| r["dial_tender"] == format!("tender-{j}"))
                .unwrap();
            assert!(r["cusum"]["last"].is_null(), "{j}");
            assert!(r["cusum"]["fed"].as_u64().unwrap() > 0);
        }
        let own = rels
            .iter()
            .find(|r| r["dial_tender"] == "tender-5")
            .unwrap();
        assert!(own["cusum"].is_null());
        assert!(own["why"].as_str().unwrap().contains("own"));
        // the reading filter flows through
        let (none, _) =
            view_with_alarms(&stream, "g", &tender(N - 1), Some("objective_9"), &w, 1.0);
        assert!(none["fits"].as_array().unwrap().is_empty());
        // no rows: PR 1's empty view, no alarm
        let (empty, ga) = view_with_alarms(&stream, "g", "nobody", None, &w, 1.0);
        assert_eq!(empty["count"].as_u64(), Some(0));
        assert!(ga.is_none());
        assert!(empty["alarm"].is_null());
    }

    #[test]
    fn the_latch_speaks_an_episode_once_holds_it_and_hears_a_reversal_or_a_lapse() {
        let w = Wants::default();
        let hold = hold_secs(&w);
        assert_eq!(hold, 90.0);
        let stream = until(&flipped(2.0, 456.0, 420.0), 450.0);
        let found = alarms_for_dial(&stream, "g", &tender(0), "param_0", &w, 1.0);
        assert_eq!(found.len(), 1);
        let mut latch = AlarmLatch::new();
        assert!(latch.is_empty());

        // the first evaluation speaks it
        let fresh = latch.observe(found.clone(), hold, 1_000.0);
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].latched_at, 1_000.0);
        assert_eq!(latch.len(), 1);
        let active = latch.active_for_dial("g", &tender(0), "param_0", 1_001.0, hold);
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].at, found[0].at);
        assert_eq!(
            latch
                .active_for_listener("g", &tender(N - 1), 1_001.0, hold)
                .len(),
            1
        );
        assert!(latch
            .active_for_dial("g", &tender(3), "param_0", 1_001.0, hold)
            .is_empty());
        assert!(latch
            .active_for_listener("g", &tender(0), 1_001.0, hold)
            .is_empty());

        // the same episode seen again (the run sharper, the crossing later) is not
        // spoken again, and keeps its first latched_at
        let later = alarms_for_dial(
            &until(&flipped(2.0, 456.0, 420.0), 455.0),
            "g",
            &tender(0),
            "param_0",
            &w,
            1.0,
        );
        assert_eq!(later.len(), 1);
        assert!(later[0].at >= found[0].at);
        let fresh = latch.observe(later.clone(), hold, 1_005.0);
        assert!(fresh.is_empty(), "{:?}", fresh);
        assert_eq!(latch.len(), 1);
        let held = &latch.active_for_dial("g", &tender(0), "param_0", 1_005.0, hold)[0];
        assert_eq!(held.latched_at, 1_000.0);
        assert_eq!(
            held.run_samples, later[0].run_samples,
            "the sharper numbers are taken"
        );

        // nothing found for a while: still held inside the hold, gone after it
        assert!(latch.observe(Vec::new(), hold, 1_050.0).is_empty());
        assert_eq!(
            latch
                .active_for_dial("g", &tender(0), "param_0", 1_089.0, hold)
                .len(),
            1
        );
        assert!(latch
            .active_for_dial("g", &tender(0), "param_0", 1_090.0 + 1.0, hold)
            .is_empty());
        // the next observation after the lapse speaks again — a new episode
        let again = latch.observe(later.clone(), hold, 1_100.0);
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].latched_at, 1_100.0);

        // a reversal inside the hold is its own episode
        let mut up = later[0].clone();
        up.direction = Direction::Up;
        up.at += 1.0;
        let fresh = latch.observe(vec![up], hold, 1_105.0);
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].direction, Direction::Up);

        // two listeners on one dial are two episodes; the newest crossing first
        let mut other = later[0].clone();
        other.listener = tender(4);
        other.at += 5.0;
        let fresh = latch.observe(vec![other], hold, 1_106.0);
        assert_eq!(fresh.len(), 1);
        let active = latch.active_for_dial("g", &tender(0), "param_0", 1_106.0, hold);
        assert_eq!(active.len(), 3);
        assert_eq!(active[0].listener, tender(4), "the newest crossing first");
        // observe expires what the hold released
        let fresh = latch.observe(Vec::new(), hold, 1_400.0);
        assert!(fresh.is_empty());
        assert_eq!(latch.len(), 0, "every entry is past its hold");
        assert!(latch
            .active_for_dial("g", &tender(0), "param_0", 1_400.0, hold)
            .is_empty());
    }

    #[test]
    fn the_latch_keeps_the_reversal_as_its_own_entry() {
        // (the reversal occupies the key of its direction; the original stands)
        let w = Wants::default();
        let hold = hold_secs(&w);
        let stream = until(&flipped(2.0, 456.0, 420.0), 450.0);
        let found = alarms_for_dial(&stream, "g", &tender(0), "param_0", &w, 1.0);
        let mut latch = AlarmLatch::new();
        latch.observe(found.clone(), hold, 0.0);
        let mut up = found[0].clone();
        up.direction = Direction::Up;
        up.at += 1.0;
        latch.observe(vec![up], hold, 1.0);
        let active = latch.active_for_dial("g", &tender(0), "param_0", 2.0, hold);
        let dirs: Vec<&str> = active
            .iter()
            .map(|a| match a.direction {
                Direction::Up => "up",
                Direction::Down => "down",
            })
            .collect();
        assert_eq!(dirs, vec!["up", "down"], "both stand, the newest first");
        assert_eq!(latch.len(), 2);
    }

    // ─── The murmur and the idle pause (PR 4, Lane A) ───────────────────────

    #[test]
    fn murmur_interval_is_null_while_every_relationship_is_forming() {
        let w = Wants::default();
        // read at 150 s: the reference window is [60, 120) and every listener's
        // rows begin inside it — all of the dial's relationships are still
        // forming, nothing is live, and the page derives nothing: nulls across,
        // nothing refused (the murmur has simply not started)
        let (full, _) = fly_world(&World::mesh(), 2.0, 480.0, None, None, None);
        let stream = until(&full, 150.0);
        let read = alarms_for_dial_read(&stream, "g", &tender(0), "param_0", &w, 1.0);
        assert!(read.crossings.is_empty());
        let m = read.murmur;
        assert!(m.delta.is_none(), "{m:?}");
        assert!(m.floor.is_none(), "{m:?}");
        assert!(m.ceiling.is_none(), "{m:?}");
        assert!(m.refusal.is_none(), "{m:?}");
    }

    /// The oracle the murmur tests read: per listener, the SAME reference fits the
    /// alarm reads — `fit_group_at` capped at the alarm's own reference window (the
    /// plain fit view reads a different window: whole buffer, not [now−X−W, now−X)),
    /// gain, unit and rate straight from that fit. Never literals.
    fn murmur_oracle(stream: &Buffers, w: &Wants, k: f64) -> Vec<(String, f64, f64, f64, f64)> {
        // (listener, gain, sigma, rate_eff, floor_r) with ceiling_r = sigma/|gain|
        let mut out = Vec::new();
        for l in 1..N {
            let listener = tender(l);
            let ga = alarm_group(stream, "g", &listener, None, w, k).expect("rows");
            assert!(ga.error.is_none(), "{listener}: {:?}", ga.error);
            let (_, ref_end) = ga.reference;
            assert!(
                ga.fits
                    .iter()
                    .flat_map(|f| &f.relationships)
                    .any(|r| r.dial_tender == tender(0) && r.forming.is_none()),
                "{listener}: the dial's relationship is past forming"
            );
            let gf = fit_group_at(stream, "g", &listener, w, k, Some(ref_end))
                .unwrap_or_else(|| panic!("{listener}: the reference fit"));
            let params = gf.params.expect("params");
            let rate_eff = params.rate_eff;
            let f0 = gf
                .fits
                .iter()
                .find(|f| f.error.is_none())
                .expect("the reference fit ran");
            let sigma = f0.sigma_short;
            let r0 = f0
                .relationships
                .iter()
                .find(|r| r.dial_tender == tender(0))
                .expect("the dial's relationship in the reference fit");
            let gain = r0.gain;
            assert!(gain != 0.0, "{listener}: gain {gain}");
            let floor = k * sigma / (gain.abs() * (rate_eff * w.hold_horizon_secs).sqrt());
            out.push((listener, gain, sigma, rate_eff, floor));
        }
        out
    }

    #[test]
    fn murmur_floor_is_k_sigma_over_gain_root_rate_x_and_the_ceiling_sigma_over_gain() {
        let w = Wants::default();
        let (full, _) = fly(2.0, 456.0, None);
        let stream = until(&full, 450.0);
        let read = alarms_for_dial_read(&stream, "g", &tender(0), "param_0", &w, 1.0);
        assert!(read.murmur.refusal.is_none(), "{:?}", read.murmur.refusal);
        let mut floor = f64::NEG_INFINITY;
        let mut ceiling = f64::INFINITY;
        for (listener, gain, sigma, rate_eff, floor_r) in murmur_oracle(&stream, &w, 1.0) {
            let ceiling_r = sigma / gain.abs();
            floor = floor.max(floor_r);
            ceiling = ceiling.min(ceiling_r);
            eprintln!("{listener}: gain {gain:.5} sigma {sigma:.5} rate {rate_eff:.3} floor {floor_r:.4} ceiling {ceiling_r:.4}");
        }
        let m = &read.murmur;
        assert!(
            (m.floor.expect("floor") - floor).abs() < 1e-9,
            "{} vs {floor}",
            m.floor.unwrap()
        );
        assert!(
            (m.ceiling.expect("ceiling") - ceiling).abs() < 1e-9,
            "{} vs {ceiling}",
            m.ceiling.unwrap()
        );
        assert_eq!(
            m.delta,
            Some(ceiling),
            "the admissible ripple is the ceiling"
        );
    }

    #[test]
    fn the_murmur_is_refused_with_numbers_when_the_floor_exceeds_the_ceiling() {
        // a SHORT horizon refuses where the buffer's own does not: H = 1 s makes
        // n = rate·H ≈ 2.5, so k = 2 has k² above n — the floor rises by √(1200/1)
        // and tops the ceiling. (A huge k would refuse too, but the completion
        // rule then holds every relationship and the murmur has nothing live to
        // refuse — nulls, not a refusal.) The near edges stay alarmable at k = 2.
        let w = Wants {
            hold_horizon_secs: 1.0,
            ..Wants::default()
        };
        let (full, _) = fly(2.0, 456.0, None);
        let stream = until(&full, 450.0);
        let k = 2.0;
        // the binding listener: the one whose floor is the max; its n = rate·H
        let mut best = (String::new(), f64::NEG_INFINITY, 0.0);
        for (listener, _, _, rate_eff, floor_r) in murmur_oracle(&stream, &w, k) {
            let n = rate_eff * w.hold_horizon_secs;
            if floor_r > best.1 {
                best = (listener, floor_r, n);
            }
        }
        assert!(
            k * k > best.2,
            "the premise: k² = {} above the binding n = {:.1}",
            k * k,
            best.2
        );
        let read = alarms_for_dial_read(&stream, "g", &tender(0), "param_0", &w, k);
        let m = read.murmur;
        assert!(m.delta.is_none(), "{m:?}");
        let floor = m.floor.expect("the floor is on the row");
        let ceiling = m.ceiling.expect("the ceiling is on the row");
        assert!(floor > ceiling, "{floor} vs {ceiling}");
        let refusal = m.refusal.expect("the refusal says why");
        assert!(refusal.contains(&format!("floor {floor:.4}")), "{refusal}");
        assert!(
            refusal.contains(&format!("ceiling {ceiling:.4}")),
            "{refusal}"
        );
        assert!(refusal.contains(&format!("n = {:.1}", best.2)), "{refusal}");
        // both causes named: the rate's (k² against n) and the listeners' spread
        assert!(refusal.contains("k² = 4.0"), "{refusal}");
        assert!(refusal.contains("H = 1 s"), "{refusal}");
        eprintln!("{refusal}");
    }

    #[test]
    fn the_dial_s_interval_spans_all_its_listeners() {
        // the mesh's gain cascade: the smallest gain binds the floor, the largest
        // binds the ceiling — two DIFFERENT listeners, each with its own σ/ĝ
        let w = Wants::default();
        let (full, _) = fly(2.0, 456.0, None);
        let stream = until(&full, 450.0);
        let read = alarms_for_dial_read(&stream, "g", &tender(0), "param_0", &w, 1.0);
        let m = &read.murmur;
        let floor = m.floor.expect("floor");
        let ceiling = m.ceiling.expect("ceiling");
        let mut floors: Vec<(String, f64)> = Vec::new();
        let mut ceilings: Vec<(String, f64)> = Vec::new();
        for (listener, gain, sigma, _rate, floor_r) in murmur_oracle(&stream, &w, 1.0) {
            floors.push((listener.clone(), floor_r));
            ceilings.push((listener, sigma / gain.abs()));
        }
        let (fwho, fmax) = floors
            .iter()
            .cloned()
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap();
        let (cwho, cmin) = ceilings
            .iter()
            .cloned()
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap();
        assert!((floor - fmax).abs() < 1e-9, "{floor} vs {fmax}");
        assert!((ceiling - cmin).abs() < 1e-9, "{ceiling} vs {cmin}");
        assert_ne!(
            fwho, cwho,
            "two different listeners bind the two ends: floor from {fwho}, ceiling from {cwho}"
        );
    }

    #[test]
    fn fit_params_carry_the_idle_pause_floored_to_whole_slices() {
        let w = Wants::default();
        // the bench's own numbers: 2 rows/s, 7 columns, 30 relationships
        let p = FitParams::derive(&w, 1.0, 2.0, 0.0, 7, 30);
        let d = p.delay_samples_2sigma.expect("a 2σ move is above k = 1");
        let term_alarm = w.notice_within_secs / (d + 1.0);
        let term_fit = w.max_window_secs / (w.min_samples_per_column as f64 * 7.0);
        let term_chip = w.max_window_secs / (2.0 * w.slowest_pattern_trials as f64);
        let raw = term_alarm.min(term_fit).min(term_chip);
        assert_eq!(
            p.idle_pause_secs,
            Some((raw * 2.0).floor() / 2.0),
            "the three terms: alarm {term_alarm:.4}, fit {term_fit:.4}, chip {term_chip:.4}"
        );
        // the bench's shape: a raw ≈ 2.14 floored to whole 0.5 s slices is 2.0
        assert_eq!(
            p.idle_pause_secs,
            Some(2.0),
            "terms: {term_alarm:.4} {term_fit:.4} {term_chip:.4}"
        );
        // the 2σ move at or below k: the alarm's term is ABSENT, the pause still derives
        let p2 = FitParams::derive(&w, 2.0, 2.0, 0.0, 7, 30);
        assert!(
            p2.delay_samples_2sigma.is_none(),
            "{:?}",
            p2.delay_samples_2sigma
        );
        let raw2 = term_fit.min(term_chip);
        assert_eq!(
            p2.idle_pause_secs,
            Some((raw2 * 2.0).floor() / 2.0),
            "the alarm's term absent: fit {term_fit:.4}, chip {term_chip:.4}"
        );
        // no columns: nothing to pace — None before the first evaluation
        let p0 = FitParams::derive(&w, 1.0, 2.0, 0.0, 0, 30);
        assert_eq!(p0.idle_pause_secs, None);
        // a raw under one slice (the fit's need 60/124 ≈ 0.48): never below one slice
        let p31 = FitParams::derive(&w, 1.0, 2.0, 0.0, 31, 30);
        assert_eq!(
            p31.idle_pause_secs,
            Some(IDLE_PAUSE_SLICE_SECS),
            "the fit's need {:.4} under one slice",
            w.max_window_secs / (w.min_samples_per_column as f64 * 31.0)
        );
    }

    #[test]
    fn the_bench_pause_is_two_seconds() {
        let w = Wants::default();
        let (full, _) = fly(2.0, 456.0, None);
        let stream = until(&full, 450.0);
        let read = alarms_for_dial_read(&stream, "g", &tender(0), "param_0", &w, 1.0);
        let pause = read
            .idle_pause_secs
            .expect("the bench evaluates, the pause derives");
        // the order's figure (the STATE's idle-window paragraph). Never adjust a
        // term to meet it — print the three terms and fail.
        let p = alarm_group(&stream, "g", &tender(1), None, &w, 1.0)
            .unwrap()
            .params
            .unwrap();
        let d = p.delay_samples_2sigma.expect("d");
        let terms = format!(
            "alarm {:.4} fit {:.4} chip {:.4}",
            w.notice_within_secs / (d + 1.0),
            w.max_window_secs / (w.min_samples_per_column as f64 * 7.0),
            w.max_window_secs / (2.0 * w.slowest_pattern_trials as f64),
        );
        assert_eq!(pause, 2.0, "the bench's pause: {terms}");
    }

    #[test]
    fn page_idle_pause_prefers_the_own_evaluation_and_falls_back_to_the_group() {
        let w = Wants::default();
        // the values built from the derivation, never literals — and the literals
        // this world gives: at 3 moving columns the ALARM's term binds (X/(d+1) ≈
        // 3.4 — d ≈ 7.8 samples at rate 2, 30 relationships; the fit's need 60/12
        // = 5.0, the chip 60/14 ≈ 4.29) → 3.0; at 7 the fit's need binds
        // (60/28 ≈ 2.14) → 2.0
        let own = FitParams::derive(&w, 1.0, 2.0, 0.0, 3, 30).idle_pause_secs;
        let seven = FitParams::derive(&w, 1.0, 2.0, 0.0, 7, 30).idle_pause_secs;
        assert_eq!(own, Some(3.0), "the alarm's term binds at 3 columns");
        assert_eq!(seven, Some(2.0), "the fit's need binds at 7 columns");
        assert_eq!(
            page_idle_pause(own, [seven.unwrap()]),
            own,
            "the tender's own evaluation, not the group's min"
        );
        assert_eq!(
            page_idle_pause(None, [seven.unwrap()]),
            Some(2.0),
            "no own: the group's slowest pause"
        );
        assert_eq!(
            page_idle_pause(None, std::iter::empty::<f64>()),
            None,
            "no evaluation anywhere: None"
        );
    }

    #[test]
    fn a_tender_without_rows_is_paced_by_its_group() {
        let w = Wants::default();
        let (full, _) = fly(2.0, 456.0, None);
        let stream = until(&full, 450.0);
        // its own evaluation whole — on the bench every evaluation coincides, so the
        // two 2.0s below come from different sources (its own vs the group's min);
        // the selection's proof is `page_idle_pause_prefers_the_own_evaluation…`
        let read = alarms_for_dial_read(&stream, "g", &tender(N - 1), "param_0", &w, 1.0);
        assert_eq!(read.idle_pause_secs, Some(2.0), "its own");
        // the page tender gone — its own evaluation is None, the group's min paces
        // it. A seventh member (rows from 400 s, inside the reference windows, as a
        // late joiner arrives) keeps the group's fits at six moving columns, so the
        // group's min stays 2.0 as written
        let mut stream = stream;
        stream.remove(&("g".to_string(), tender(N - 1)));
        let mut joiner = TenderBuffer::new(tender(6), usize::MAX, f64::INFINITY);
        let mut t = 400.0;
        let mut k = 0i64;
        while t < 450.0 {
            let d = if k % 2 == 0 { 52.0 } else { 48.0 };
            joiner.push(StreamRow {
                trial: k + 1,
                t,
                dials: [("param_0".to_string(), d)].into_iter().collect(),
                readings: [("objective_0".to_string(), d + 0.01)]
                    .into_iter()
                    .collect(),
                ..blank(&tender(6))
            });
            t += 0.3;
            k += 1;
        }
        stream.insert(("g".to_string(), tender(6)), joiner);
        let read = alarms_for_dial_read(&stream, "g", &tender(N - 1), "param_0", &w, 1.0);
        assert_eq!(read.idle_pause_secs, Some(2.0), "paced by its group");
        assert_eq!(read.murmur, Murmur::none(), "nobody hears the dial");
        assert!(read.crossings.is_empty());
    }

    // ─── The horizon edit (ruled 12-21): the floor counts the fit's horizon ───

    #[test]
    fn the_floor_counts_the_hold_horizon_not_the_notice_deadline() {
        // The hum's job is holding the gain over the horizon the fit actually
        // keeps — H, the buffer's age bound — not identifying it within the
        // alarm's notice deadline X. The floor's n is rate·H. The oracle here
        // is the formula itself; the ratio law floor(H)/floor(X) = √(X/H) is
        // the statement that nothing else moved; and whatever X admitted, H
        // admits too — the floor only falls.
        let (full, _) = fly(2.0, 456.0, None);
        let stream = until(&full, 450.0);
        let w_x = Wants {
            hold_horizon_secs: Wants::default().notice_within_secs,
            ..Wants::default()
        };
        let w_h = Wants::default();
        assert_eq!(
            w_h.hold_horizon_secs,
            stream_fit::STREAM_MAX_AGE_SECS,
            "the default is the buffer's age bound, named — the two move together"
        );
        let k = 1.0;
        let read_x = alarms_for_dial_read(&stream, "g", &tender(0), "param_0", &w_x, k);
        let read_h = alarms_for_dial_read(&stream, "g", &tender(0), "param_0", &w_h, k);
        let floor_x = read_x.murmur.floor.expect("the X floor is on the row");
        let floor_h = read_h.murmur.floor.expect("the H floor is on the row");
        let ceiling = read_h.murmur.ceiling.expect("the ceiling is on the row");
        let ratio = (w_h.hold_horizon_secs / w_x.hold_horizon_secs).sqrt();
        assert!(
            (floor_x / floor_h - ratio).abs() < 1e-9 * ratio,
            "the ratio law: {floor_x}/{floor_h} against √(H/X) = {ratio}"
        );
        let mut oracle = f64::NEG_INFINITY;
        for (_l, gain, sigma, rate_eff, _) in murmur_oracle(&stream, &w_h, k) {
            let floor_r = k * sigma / (gain.abs() * (rate_eff * w_h.hold_horizon_secs).sqrt());
            oracle = oracle.max(floor_r);
        }
        assert!(
            (floor_h - oracle).abs() < 1e-9,
            "the oracle: {floor_h} against {oracle}"
        );
        if read_x.murmur.refusal.is_none() {
            assert!(
                read_h.murmur.refusal.is_none(),
                "H admits whatever X admitted"
            );
        }
        eprintln!(
            "X: floor {floor_x:.4} {}; H: floor {floor_h:.4} {}; ceiling {ceiling:.4}",
            read_x.murmur.refusal.as_deref().unwrap_or("admitted"),
            read_h.murmur.refusal.as_deref().unwrap_or("admitted")
        );
    }

    // ─── The completion rule (ruled 12-21): a state, never a clock ───

    /// A world where nobody hears the dial: every listener's gain from it sits
    /// within k bars of zero — the reference is not identifiable, by the fit's
    /// own word.
    fn unheard_world() -> World {
        let mut world = World::mesh();
        for row in world.strength.iter_mut().skip(1) {
            row[0] = 1e-5;
        }
        world
    }

    #[test]
    fn an_unidentifiable_relationship_holds_its_cusum_and_says_why() {
        let (full, _) = fly_world(&unheard_world(), 2.0, 456.0, None, Some(420.0), None);
        let stream = until(&full, 450.0);
        let w = Wants::default();
        let read = alarms_for_dial_read(&stream, "g", &tender(0), "param_0", &w, 1.0);
        assert!(
            read.crossings.is_empty(),
            "a flip on a dial nobody hears is not alarmed on a guess"
        );
        for l in 1..N {
            let ga = alarm_group(&stream, "g", &tender(l), None, &w, 1.0).expect("rows");
            let rels: Vec<_> = ga
                .fits
                .iter()
                .flat_map(|f| f.relationships.iter())
                .filter(|r| r.dial_tender == tender(0))
                .collect();
            assert!(!rels.is_empty(), "{l}: the dial is a column");
            for r in rels {
                assert!(r.cusum.is_none(), "{l}: {:?} — held, not counted", r.cusum);
                assert!(!r.identifiable, "{l}: the fit says so");
                let why = r.why.as_deref().unwrap_or("");
                assert!(why.starts_with("incomplete"), "{l}: {why}");
            }
        }
    }

    #[test]
    fn an_identifiable_relationship_still_counts_and_completes() {
        // the mesh's own relationships — gains far from zero in bars — are
        // identifiable, carry their CUSUM as before, and the flip still alarms
        // on the right relationship (the standing test, read through the gate)
        let (full, _) = fly_flipped(2.0, 456.0, 420.0);
        let stream = until(&full, 450.0);
        let w = Wants::default();
        let mut completions = Completions::default();
        let read = alarms_for_dial_read_with(
            &stream,
            "g",
            &tender(0),
            "param_0",
            &w,
            1.0,
            &mut completions,
        );
        assert!(
            !read.crossings.is_empty(),
            "the flip alarms where the reference is identifiable"
        );
        let ga = alarm_group_with(&stream, "g", &tender(1), None, &w, 1.0, &mut completions)
            .expect("rows");
        let rels: Vec<_> = ga
            .fits
            .iter()
            .flat_map(|f| f.relationships.iter())
            .filter(|r| r.dial_tender == tender(0) && r.cusum.is_some())
            .collect();
        assert!(!rels.is_empty(), "the relationship counts");
        for r in rels {
            assert!(r.identifiable, "{:?}", r.why);
            assert!(r.complete_at.is_some(), "the first instant is published");
        }
    }

    #[test]
    fn completion_remembers_its_first_instant_and_restamps_after_leaving() {
        let (full, _) = fly(2.0, 470.0, None);
        let w = Wants::default();
        let mut completions = Completions::default();
        let first = until(&full, 450.0);
        let at_first = alarm_group_with(&first, "g", &tender(1), None, &w, 1.0, &mut completions)
            .expect("rows")
            .fits
            .iter()
            .flat_map(|f| f.relationships.iter())
            .find(|r| r.dial_tender == tender(0))
            .and_then(|r| r.complete_at)
            .expect("the mesh's relationship completes");
        let later = until(&full, 460.0);
        let at_later = alarm_group_with(&later, "g", &tender(1), None, &w, 1.0, &mut completions)
            .expect("rows")
            .fits
            .iter()
            .flat_map(|f| f.relationships.iter())
            .find(|r| r.dial_tender == tender(0))
            .and_then(|r| r.complete_at)
            .expect("still complete");
        assert_eq!(
            at_first, at_later,
            "the first instant is remembered, not re-stamped"
        );
        // leaving: on a stream where the same relationship is not identifiable,
        // the memory is spent; the next completion carries a new instant
        let (deaf, _) = fly_world(&unheard_world(), 2.0, 470.0, None, None, None);
        let deaf = until(&deaf, 460.0);
        let ga_deaf = alarm_group_with(&deaf, "g", &tender(1), None, &w, 1.0, &mut completions)
            .expect("rows");
        let held = ga_deaf
            .fits
            .iter()
            .flat_map(|f| f.relationships.iter())
            .find(|r| r.dial_tender == tender(0))
            .expect("the column");
        assert!(!held.identifiable, "{:?}", held.why);
        assert!(held.complete_at.is_none(), "never complete: no instant");
        let again = until(&full, 465.0);
        let at_again = alarm_group_with(&again, "g", &tender(1), None, &w, 1.0, &mut completions)
            .expect("rows")
            .fits
            .iter()
            .flat_map(|f| f.relationships.iter())
            .find(|r| r.dial_tender == tender(0))
            .and_then(|r| r.complete_at)
            .expect("complete again");
        assert!(
            at_again > at_first,
            "re-stamped: {at_again} after {at_first}"
        );
    }

    // ─── The cover view (the design's §1a): what covers which edge, for how long ───

    #[test]
    fn the_cover_row_publishes_by_complete_at_tr_and_walk_bar() {
        // The complete edge on the admissible mesh: by hum, the instant, the
        // hum's hold time, the best bars. The never edge: by none, nulls —
        // never is a declared outcome on the table too.
        let (full, _) = fly(2.0, 456.0, None);
        let stream = until(&full, 450.0);
        let w = Wants::default();
        let mut completions = Completions::default();
        let rows = cover_of(&stream, "g", &w, 1.0, &mut completions);
        assert!(!rows.is_empty(), "the mesh's edges are on the table");
        let strong = rows
            .iter()
            .find(|r| r.listener == tender(1) && r.dial_tender == tender(0))
            .expect("the edge tender-0 → tender-1 is on the table");
        assert_eq!(strong.by, CoverBy::Hum, "the murmur admissible on the dial");
        assert!(strong.complete_at.is_some(), "the instant is published");
        let tr = strong.t_r.expect("the hum's hold time is on the row");
        assert!(tr > 0.0 && tr.is_finite(), "t_r = {tr}");
        assert!(
            strong.walk_bar.is_some(),
            "the best bars-from-zero are on the row"
        );

        let (deaf, _) = fly_world(&unheard_world(), 2.0, 456.0, None, None, None);
        let deaf = until(&deaf, 450.0);
        let mut completions = Completions::default();
        let rows = cover_of(&deaf, "g", &w, 1.0, &mut completions);
        let never = rows
            .iter()
            .find(|r| r.listener == tender(1) && r.dial_tender == tender(0))
            .expect("the unheard edge is on the table");
        assert_eq!(never.by, CoverBy::None, "never is a declared outcome");
        assert!(never.complete_at.is_none(), "null, not a clock");
        assert!(never.t_r.is_none(), "no hum's hold time on a never edge");
        assert!(
            rows.iter().any(|r| r.by == CoverBy::Hum),
            "the edges the world still hears cover by hum"
        );
    }

    #[test]
    fn the_cover_filter_keeps_the_slow_and_the_never_edges() {
        let (deaf, _) = fly_world(&unheard_world(), 2.0, 456.0, None, None, None);
        let stream = until(&deaf, 450.0);
        let w = Wants::default();
        let mut completions = Completions::default();
        let rows = cover_of(&stream, "g", &w, 1.0, &mut completions);
        assert!(
            rows.iter().any(|r| r.t_r.is_none()),
            "the world holds a never edge"
        );
        let slow = cover_slower_than(rows, 1.0e9);
        assert!(!slow.is_empty(), "the never edges survive any threshold");
        assert!(
            slow.iter().all(|r| r.t_r.is_none()),
            "nothing identifies in 1e9 s — the fast edges are gone"
        );
    }

    #[test]
    fn the_cover_classification_reads_the_refusal_and_the_formula() {
        // by is the fit's own word on what completed the edge: the hum when the
        // dial's murmur is admissible, the walk when a completed edge stands on
        // a refused dial (something bigger than a safe ripple moved it), none
        // when it never completed. t_r is the hum's hold time, its formula
        // pinned against the oracle.
        let k = 1.0;
        // never
        assert_eq!(
            cover_classify(None, Some(0.5), Some(2.0), Some(1.0), 1.4, k),
            (CoverBy::None, None),
            "never is none, and carries no hold time"
        );
        // refused dial, edge complete: the walk's doing, t_r never
        assert_eq!(
            cover_classify(Some(100.0), None, Some(2.0), Some(1.0), 1.4, k),
            (CoverBy::Walk, None),
            "a completion on a refused dial is the walk's"
        );
        // admissible: hum, and the formula
        let (delta, gain, sigma, rate) = (0.25, 2.0, 1.0, 1.4);
        let (by, tr) = cover_classify(Some(100.0), Some(delta), Some(gain), Some(sigma), rate, k);
        assert_eq!(by, CoverBy::Hum);
        let oracle = (k * sigma / (gain.abs() * delta)).powi(2) / rate;
        let tr = tr.expect("the hum's hold time");
        assert!(
            (tr - oracle).abs() < 1e-12,
            "t_r {tr} against the oracle {oracle}"
        );
        // a row without a readable gain: hum stands, the hold time does not
        assert_eq!(
            cover_classify(Some(100.0), Some(0.5), None, Some(1.0), 1.4, k),
            (CoverBy::Hum, None),
        );
    }

    #[test]
    fn a_sibling_params_incompletion_does_not_spend_the_first_instant() {
        // The completion memory is per (group, listener, reading, dial, PARAM):
        // a tender with two moving params completes them independently — one
        // param's held state must never spend the other's remembered instant.
        let mut completions = Completions::default();
        let (g, l, r, d) = (
            "g".to_string(),
            "l".to_string(),
            "r".to_string(),
            "d".to_string(),
        );
        let p1 = (g.clone(), l.clone(), r.clone(), d.clone(), "p1".to_string());
        let p2 = (g, l, r, d, "p2".to_string());
        let at = completions
            .observe(p1.clone(), true, Some(100.0))
            .expect("stamped");
        completions.observe(p2, false, None);
        assert_eq!(
            completions.at(&p1),
            Some(at),
            "the instant survives the sibling param's held read"
        );
        assert_eq!(completions.observe(p1.clone(), false, None), None);
        assert_eq!(completions.at(&p1), None, "spent by its own held read");
    }

    #[test]
    fn a_truth_alarm_on_a_completed_edge_releases_the_hold() {
        // Room A's shape, in two movements. The flip on a completed edge is a
        // truth alarm: its detection lands inside X and mints the release.
        // Then the same completion faces a held read — the reference the fit
        // cannot see a flip through (the deaf edge, the 12-21 hold's own
        // shape). Today that read spends the memory and the completion is
        // lost; under the release it stands: the FIRST instant, never
        // re-stamped, and the gate does not bind the edge again.
        let w = Wants::default();
        let (full, _) = fly_world_noise(
            &World::mesh(),
            2.0,
            460.0,
            None,
            Some(420.0),
            None,
            Some((420.0, 3.0)),
            N - 1,
        );
        let mut completions = Completions::default();
        let edge =
            |c: &mut Completions, stream: &Buffers, t_end: f64| -> (Option<f64>, Option<f64>) {
                let ga =
                    alarm_group_with(&until(stream, t_end), "g", &tender(N - 1), None, &w, 1.0, c)
                        .expect("rows");
                let r = ga
                    .fits
                    .iter()
                    .flat_map(|f| f.relationships.iter())
                    .find(|r| r.dial_tender == tender(0) && r.dial_param == "param_0")
                    .expect("the flipped edge is a column");
                let at = r.cusum.as_ref().and_then(|c| c.last.as_ref()).map(|a| a.at);
                (r.complete_at, at)
            };
        // before the flip: the edge completes
        let (done, _) = edge(&mut completions, &full, 410.0);
        let first = done.expect("the flipped edge completes before the flip");
        assert!(first < 420.0, "completed pre-flip: {first}");
        // the flip: the truth alarm lands inside X
        let mut detected: Option<f64> = None;
        for t in 415..=450 {
            let (_, at) = edge(&mut completions, &full, t as f64);
            if detected.is_none() && at.is_some_and(|a| a >= 420.0) {
                detected = at;
            }
        }
        let at = detected.expect("the flip's detection lands");
        assert!(
            at - 420.0 <= w.notice_within_secs,
            "the detection is inside X: {at}"
        );
        // the held read that would spend: under the release the completion
        // stands — the first instant, not a re-stamp
        let (deaf, _) = fly_world(&unheard_world(), 2.0, 460.0, None, None, None);
        let (held_done, _) = edge(&mut completions, &deaf, 450.0);
        assert_eq!(
            held_done,
            Some(first),
            "the completion stands under the release"
        );
        let key: CompletionKey = (
            "g".to_string(),
            tender(N - 1),
            "objective_0".to_string(),
            tender(0),
            "param_0".to_string(),
        );
        assert!(
            completions.is_released(&key),
            "the truth alarm minted the release"
        );
    }

    #[test]
    fn the_hold_still_bites_without_a_truth_alarm() {
        // A never-completed small-|gain| edge: the reference never proves
        // alarmable, so even the flip's arrival holds — the gate bites, the
        // CUSUM stays disarmed, and no release is minted. The 12-21
        // false-alarm protection stands exactly as built.
        let w = Wants::default();
        let (full, _) = fly_world(&World::mesh(), 0.05, 456.0, None, Some(420.0), None);
        let mut completions = Completions::default();
        for t in [430.0, 445.0, 455.0] {
            let ga = alarm_group_with(
                &until(&full, t),
                "g",
                &tender(N - 1),
                None,
                &w,
                1.0,
                &mut completions,
            )
            .expect("rows");
            let r = ga
                .fits
                .iter()
                .flat_map(|f| f.relationships.iter())
                .find(|r| r.dial_tender == tender(0) && r.dial_param == "param_0")
                .expect("the edge is a column");
            assert!(r.cusum.is_none(), "{t}: held, not counted: {:?}", r.cusum);
            assert!(!r.identifiable, "{t}: the gate says why: {:?}", r.why);
        }
        let key: CompletionKey = (
            "g".to_string(),
            tender(N - 1),
            "objective_0".to_string(),
            tender(0),
            "param_0".to_string(),
        );
        assert!(
            !completions.is_released(&key),
            "noise on a never-completed edge releases nothing"
        );
        assert_eq!(completions.at(&key), None, "never completed: no instant");
    }

    #[test]
    fn the_release_is_per_edge() {
        // The release rides the completion key: the flipped dial's own edge is
        // released; the sibling edges of the same listener hold and spend
        // exactly as before.
        let mut completions = Completions::default();
        let (g, l, r, d) = (
            "g".to_string(),
            "l".to_string(),
            "r".to_string(),
            "d".to_string(),
        );
        let flipped = (g.clone(), l.clone(), r.clone(), d.clone(), "p1".to_string());
        let sibling = (g, l, r, d, "p2".to_string());
        let at = completions
            .observe(flipped.clone(), true, Some(100.0))
            .expect("stamped");
        completions
            .observe(sibling.clone(), true, Some(110.0))
            .expect("stamped");
        completions.release(flipped.clone());
        // the released edge: a held read may not spend it
        completions.observe(flipped.clone(), false, None);
        assert_eq!(
            completions.at(&flipped),
            Some(at),
            "the completion stands under the release"
        );
        // the sibling: no release of its own, the held read spends it as built
        completions.observe(sibling.clone(), false, None);
        assert_eq!(
            completions.at(&sibling),
            None,
            "the sibling's completion is spent exactly as before"
        );
    }

    #[test]
    fn the_completion_rules_own_tests_stay_green() {
        // No truth alarm, no release: the 12-21 completion memory is exactly
        // as built — the first instant remembered while identifiable, spent on
        // leaving, re-stamped with a new instant on return.
        let mut completions = Completions::default();
        let key: CompletionKey = (
            "g".to_string(),
            "l".to_string(),
            "r".to_string(),
            "d".to_string(),
            "p".to_string(),
        );
        let at = completions
            .observe(key.clone(), true, Some(100.0))
            .expect("stamped");
        completions.observe(key.clone(), true, Some(140.0));
        assert_eq!(completions.at(&key), Some(at), "the first instant is kept");
        assert!(!completions.is_released(&key), "no alarm, no release");
        assert_eq!(completions.observe(key.clone(), false, None), None, "spent");
        assert_eq!(completions.at(&key), None);
        let again = completions
            .observe(key.clone(), true, Some(160.0))
            .expect("re-stamped");
        assert!(again > at, "a new instant, as built");
    }

    #[test]
    fn the_unit_is_never_thinner_than_the_click_grid() {
        // The hair-thin shape: the reference window's scatter reads far under
        // the quantization floor — the dial moves in whole clicks, the column
        // is step-held from the tender's own rows, and a linear read across
        // the click grid carries the grid's own scatter, |gain|·step/√12.
        // The unit in force prints the FLOORED number, and a noise-scale dz
        // does not fire: the CUSUM feeds floored z's, and noise cannot clear
        // the allowance it cannot see.
        let w = Wants::default();
        let (full, _) = fly_world_noise(
            &World::mesh(),
            2.0,
            460.0,
            None,
            Some(420.0),
            None,
            Some((60.0, 0.001)),
            N - 1,
        );
        let alarm_of = |t_end: f64| -> Option<Alarm> {
            alarm_group_with(
                &until(&full, t_end),
                "g",
                &tender(N - 1),
                None,
                &w,
                1.0,
                &mut Completions::default(),
            )
            .expect("rows")
            .fits
            .iter()
            .flat_map(|f| f.relationships.iter())
            .find(|r| r.dial_tender == tender(0) && r.dial_param == "param_0")
            .and_then(|r| r.cusum.as_ref().and_then(|c| c.last.clone()))
        };
        // the noise span before the flip: no dz at noise scale fires
        for t in [390.0, 410.0, 419.0] {
            assert!(
                alarm_of(t).is_none(),
                "noise on a hair-thin reference fired at {t}"
            );
        }
        // the flip (the real move): the alarm's unit is the floor, not the fit's
        let mut a = None;
        for t in 425..=450 {
            if let Some(found) = alarm_of(t as f64) {
                a = Some(found);
                break;
            }
        }
        let a = a.expect("the flip alarms on the hair-thin edge");
        let floor = a.gain_old.abs() / (12.0f64).sqrt();
        assert!(
            a.sigma_fit * 100.0 < floor,
            "the fixture is hair-thin: σ_fit {} vs floor {floor}",
            a.sigma_fit
        );
        assert!(
            (a.sigma - floor).abs() <= 1e-9 * floor,
            "the unit in force is the floor: {} vs {floor}",
            a.sigma
        );
    }

    #[test]
    fn an_honest_unit_replays_identically() {
        // σ ≥ floor: the floor never binds, the unit in force stays the fit's
        // own scatter, and the alarm line is byte-identical to the line the
        // engine printed before the floor existed — no derivation, no extra
        // word.
        let w = Wants::default();
        let (full, _) = fly_world_noise(
            &World::mesh(),
            2.0,
            460.0,
            None,
            Some(420.0),
            None,
            Some((60.0, 2.0)),
            N - 1,
        );
        let ga = alarm_group_with(
            &until(&full, 450.0),
            "g",
            &tender(N - 1),
            None,
            &w,
            1.0,
            &mut Completions::default(),
        )
        .expect("rows");
        let a = ga
            .fits
            .iter()
            .flat_map(|f| f.relationships.iter())
            .find(|r| r.dial_tender == tender(0) && r.dial_param == "param_0")
            .and_then(|r| r.cusum.as_ref().and_then(|c| c.last.clone()))
            .expect("the flip's detection lands");
        let floor = a.gain_old.abs() / (12.0f64).sqrt();
        assert!(
            a.sigma_fit >= floor,
            "the fixture is honest: σ_fit {} vs floor {floor}",
            a.sigma_fit
        );
        assert_eq!(
            a.sigma, a.sigma_fit,
            "an honest unit is the fit's own scatter, to the byte"
        );
        let line = alarm_line(&a);
        assert!(
            !line.contains("floor"),
            "no derivation on an honest line: {line}"
        );
    }

    #[test]
    fn a_flip_still_alarms_under_the_floor() {
        // Room A's shape under the floor: a unit transient hundreds of times
        // the settled unit, flip rows carrying a real fraction of a reading —
        // the flip still detects inside X, on the floored unit's own account.
        let w = Wants::default();
        let (full, _) = fly_world_noise(
            &World::mesh(),
            2.0,
            460.0,
            None,
            Some(420.0),
            None,
            Some((60.0, 0.001)),
            N - 1,
        );
        let mut a = None;
        for t in 425..=450 {
            let ga = alarm_group_with(
                &until(&full, t as f64),
                "g",
                &tender(N - 1),
                None,
                &w,
                1.0,
                &mut Completions::default(),
            )
            .expect("rows");
            if let Some(found) = ga
                .fits
                .iter()
                .flat_map(|f| f.relationships.iter())
                .find(|r| r.dial_tender == tender(0) && r.dial_param == "param_0")
                .and_then(|r| r.cusum.as_ref().and_then(|c| c.last.clone()))
            {
                a = Some(found);
                break;
            }
        }
        let a = a.expect("the flip detects under the floor");
        assert!(
            a.at - 420.0 <= w.notice_within_secs,
            "noticed within X: {}",
            a.at
        );
        let floor = a.gain_old.abs() / (12.0f64).sqrt();
        assert!(
            (a.sigma - floor).abs() <= 1e-9 * floor,
            "the detection rode the floored unit: {} vs {floor}",
            a.sigma
        );
        assert!(
            a.sigma > a.sigma_fit,
            "the fixture's floor binds: {} vs σ_fit {}",
            a.sigma,
            a.sigma_fit
        );
    }

    #[test]
    fn the_floor_prints_its_derivation() {
        // A floored alarm's line carries the floor's whole derivation — the
        // gain, the step, the fraction's name — so any replay stays checkable
        // from the log alone.
        let w = Wants::default();
        let (full, _) = fly_world_noise(
            &World::mesh(),
            2.0,
            460.0,
            None,
            Some(420.0),
            None,
            Some((60.0, 0.001)),
            N - 1,
        );
        let mut a = None;
        for t in 425..=450 {
            let ga = alarm_group_with(
                &until(&full, t as f64),
                "g",
                &tender(N - 1),
                None,
                &w,
                1.0,
                &mut Completions::default(),
            )
            .expect("rows");
            if let Some(found) = ga
                .fits
                .iter()
                .flat_map(|f| f.relationships.iter())
                .find(|r| r.dial_tender == tender(0) && r.dial_param == "param_0")
                .and_then(|r| r.cusum.as_ref().and_then(|c| c.last.clone()))
            {
                a = Some(found);
                break;
            }
        }
        let a = a.expect("the flip alarms on the hair-thin edge");
        let line = alarm_line(&a);
        assert!(
            line.contains("1/√12"),
            "the fraction's name is on the line: {line}"
        );
        assert!(line.contains("1 click"), "the step is on the line: {line}");
        assert!(
            line.contains(&format!("{:.5}", a.gain_old)),
            "the gain is on the line: {line}"
        );
        assert!(
            line.contains("the quantization fraction"),
            "the floor's name is on the line: {line}"
        );
    }

    #[test]
    fn the_three_derived_levels_stand_above_the_floor() {
        // The floor bounds the alarm's yardstick only. The trip level, the
        // murmur's floor and ceiling, and the completion threshold keep their
        // own derivations, read from the fit — never from the floored unit.
        let w = Wants::default();
        let (full, _) = fly_flipped(2.0, 456.0, 420.0);
        let stream = until(&full, 450.0);

        // the trip level: the ARL0 derivation from the room's own measured
        // rate — σ-free, exact, the relationship count straight off the params
        let ga = alarm_group(&stream, "g", &tender(N - 1), None, &w, 1.0).expect("rows");
        let p = ga.params.expect("params");
        let want_h = h_for_arl0(
            p.k,
            2.0 * (p.relationships as f64 / w.false_alarms_per_hour) * 3600.0 * p.rate_eff,
        );
        assert!(p.relationships == 30, "{} relationships", p.relationships);
        assert!((p.h - want_h).abs() < 1e-9, "h {} vs {want_h}", p.h);
        let c = cusum_of(&ga, &tender(0));
        assert_eq!(c.h, p.h, "the CUSUM reads the same trip level");
        assert_eq!(c.k, p.k);

        // the murmur's floor and ceiling: the fit's σ, not the floored unit
        let read = alarms_for_dial_read(&stream, "g", &tender(0), "param_0", &w, 1.0);
        assert!(read.murmur.refusal.is_none(), "{:?}", read.murmur.refusal);
        let mut floor = f64::NEG_INFINITY;
        let mut ceiling = f64::INFINITY;
        for (_, gain, sigma, _rate_eff, floor_r) in murmur_oracle(&stream, &w, 1.0) {
            floor = floor.max(floor_r);
            ceiling = ceiling.min(sigma / gain.abs());
        }
        assert!(
            (read.murmur.floor.expect("floor") - floor).abs() < 1e-9,
            "{} vs {floor}",
            read.murmur.floor.unwrap()
        );
        assert!(
            (read.murmur.ceiling.expect("ceiling") - ceiling).abs() < 1e-9,
            "{} vs {ceiling}",
            read.murmur.ceiling.unwrap()
        );

        // the completion threshold: every relationship's decision is the fit's
        // own bars against k·√n/2 — the floor appears in neither term. A
        // bars-shrinking leak under ~3× survives this fixture's margins (the
        // strongest counted edge sits 3.0× over its line); the murmur level
        // above carries the sharper bite (a floored σ fails it outright).
        for l in 1..N {
            let listener = tender(l);
            let ga = alarm_group(&stream, "g", &listener, None, &w, 1.0).expect("rows");
            let (_, ref_end) = ga.reference;
            let gf = fit_group_at(&stream, "g", &listener, &w, 1.0, Some(ref_end))
                .expect("the reference fit");
            for f in &gf.fits {
                if f.error.is_some() {
                    continue;
                }
                let needed = p.k * (f.n as f64).sqrt() / 2.0;
                let samples_ok =
                    (f.n as f64) >= (w.min_samples_per_column as f64) * (f.p as f64).max(1.0);
                for r in &f.relationships {
                    if r.own {
                        continue;
                    }
                    let bars = if r.bar.is_finite() && r.bar > 0.0 {
                        r.gain.abs() / r.bar
                    } else if r.bar == 0.0 && r.gain != 0.0 {
                        f64::INFINITY
                    } else {
                        0.0
                    };
                    let expected = bars >= needed && samples_ok;
                    let state = ga
                        .fits
                        .iter()
                        .flat_map(|af| &af.relationships)
                        .find(|ar| ar.dial_tender == r.dial_tender && ar.dial_param == r.dial_param)
                        .expect("the relationship is in the alarm's read");
                    assert_eq!(
                        state.cusum.is_some(),
                        expected,
                        "{} <- {}: bars {bars:.2} against needed {needed:.2}",
                        r.dial_tender,
                        listener
                    );
                }
            }
        }
    }

    #[test]
    fn the_fit_view_publishes_identifiable_and_complete_at() {
        // The fit door's rows carry the completion rule's word and the
        // never-state's null — a client reads the rule without re-running
        // the fit.
        let w = Wants::default();
        let (full, _) = fly(2.0, 456.0, None);
        let stream = until(&full, 450.0);
        let (v, ga) = view_with_alarms(&stream, "g", &tender(1), None, &w, 1.0);
        assert!(ga.is_some(), "rows");
        let row = v["fits"]
            .as_array()
            .expect("fits")
            .iter()
            .flat_map(|f| f["relationships"].as_array().unwrap().iter())
            .find(|r| r["dial_tender"].as_str() == Some(tender(0).as_str()))
            .expect("the edge's row");
        assert_eq!(row["identifiable"], serde_json::json!(true), "{}", row);
        assert!(row["complete_at"].is_number(), "{}", row);

        let (deaf, _) = fly_world(&unheard_world(), 2.0, 456.0, None, None, None);
        let deaf = until(&deaf, 450.0);
        let (v, _) = view_with_alarms(&deaf, "g", &tender(1), None, &w, 1.0);
        let row = v["fits"]
            .as_array()
            .expect("fits")
            .iter()
            .flat_map(|f| f["relationships"].as_array().unwrap().iter())
            .find(|r| r["dial_tender"].as_str() == Some(tender(0).as_str()))
            .expect("the edge's row");
        assert_eq!(row["identifiable"], serde_json::json!(false), "{}", row);
        assert!(row["complete_at"].is_null(), "{}", row);
    }
}
