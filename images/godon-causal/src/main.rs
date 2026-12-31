mod ambience_store;
mod ambiences;
mod artifact;
mod characterizer;
mod curve_store;
mod detector;
mod graph;
mod live_fit;
mod otel;
mod planner;
mod positions;
mod probe_curves;
mod seek_plan;
mod steer;
mod stream_fit;
mod trial_reader;
mod wirkwit_store;
mod wish_book;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::Json,
    routing::{delete, get, post},
    Router,
};
use log::{debug, info};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::RwLock;
use tower_http::cors::CorsLayer;

use detector::{CfarDetector, EdgeDetector};
use graph::{CausalGraph, CausalNode};
use serde_json::Value;
use stream_fit::{StreamRow, TenderBuffer, STREAM_MAX_AGE_SECS, STREAM_MAX_ROWS};
use trial_reader::{mad, TrialReader};

// ─── App State ──────────────────────────────────────────────────────

struct AppState {
    reader: TrialReader,
    /// The completion memory (ruled 12-21): per relationship, the instant its
    /// reference first became identifiable — remembered while it stays so, spent
    /// when it does not. Owned here; the evaluation itself stays pure.
    completions: std::sync::Mutex<live_fit::Completions>,
    wirkwits: RwLock<HashMap<String, CausalGraph>>,
    build_status: RwLock<BuildStatus>,
    curves: RwLock<probe_curves::CurveRegistry>,
    /// The banked neutral reading per outcome channel, keyed
    /// (receiver, channel) -> (neutral, bar): what the outcome
    /// shows at rest. Wish bands are absolute (thermometer units);
    /// curves are movements from this anchor. Keyed by outcome
    /// channel alone, like the curve registry — the receiver's uuid
    /// is globally unique, and a group-tagged key split the banking
    /// group from the wish's asking group (found live, Sep 19).
    /// Persisted in outcome_anchors with group kept as provenance,
    /// loaded at boot, refreshed by every probe's pause window.
    anchors: RwLock<HashMap<(String, String), (f64, f64)>>,
    /// The stream (keeping chain 1): every tender's published rows, per (group, tender),
    /// bounded in memory — the live window the fit runs on (chain 2). Nothing here
    /// touches a database; the capture snapshots and the logs stay the record. Kept in
    /// name order (`live_fit::Buffers`): the fit's columns follow it.
    stream: RwLock<live_fit::Buffers>,
    /// The alarm's latch (keeping chain 2): which episodes were spoken and when — the
    /// one piece of state the alarm keeps; the detection itself is a pure function of
    /// the stream's buffers.
    alarms: RwLock<live_fit::AlarmLatch>,
    /// The local ground (rung 5): ambience entries per (group, tender,
    /// param, channel, baseline) — the own-effects measured where the
    /// tender lives. Write-through on bank, boot-restored, curves
    /// idiom. The two map scopes (chain vs ambience entry) never compose.
    ambiences: ambiences::AmbienceRegistry,
    /// The derived wander floor's bank, tier 2: per (receiver, channel),
    /// the rolling judged-window P95 prices of |reading - median|.
    /// Consulted at plan time once WANDER_MIN_WINDOWS windows exist;
    /// persisted in outcome_wander with boot restore, anchors idiom.
    wander: RwLock<HashMap<(String, String), std::collections::VecDeque<f64>>>,
    /// One-shot guard: the wish book tables are ensured on the first
    /// SUCCESSFUL archive connection of the process. A boot that
    /// races ahead of the DB must not leave the book tableless
    /// forever (found live, Sep 19: "archive DB unavailable at
    /// startup" skipped ensure_wish_tables entirely).
    tables_ensured: std::sync::atomic::AtomicBool,
    walker_state: tokio::sync::OnceCell<()>,
    /// One walker per wish: the book's GET is the loop's step, and every
    /// reader of the page (controller poll, owner glance, watcher) used
    /// to drive a step of their own - concurrent walkers journaled the
    /// same probes and stamped release twice (found live, round 10:
    /// `released` appended 3x in 0.5s). In-flight wish ids only; the
    /// guard holds the step.
    walks_in_flight: tokio::sync::Mutex<std::collections::HashSet<String>>,
}

#[derive(Clone, serde::Serialize, Default)]
enum BuildStatus {
    #[default]
    Idle,
    Building,
    Done {
        at: String,
        edges: usize,
        duration_secs: f64,
    },
    Error {
        at: String,
        message: String,
    },
}

/// Boot-time archive connect with patience: Yugabyte takes minutes to
/// accept connections after a stack comes up, and a boot that races it
/// degrades to empty curves/anchors/wirkwits for the whole process
/// life (found live, Sep 25: causal started ~11 min ahead of the DB and
/// its boot loads never re-ran).
async fn connect_archive_patient(
    reader: &trial_reader::TrialReader,
    attempts: u32,
    delay: std::time::Duration,
) -> Result<tokio_postgres::Client, tokio_postgres::Error> {
    let mut last: Option<tokio_postgres::Error> = None;
    for attempt in 1..=attempts {
        match reader.connect_archive().await {
            Ok(client) => {
                if attempt > 1 {
                    info!("archive connected on attempt {}", attempt);
                }
                return Ok(client);
            }
            Err(e) => {
                log::warn!(
                    "archive connect attempt {}/{} failed: {}",
                    attempt,
                    attempts,
                    e
                );
                last = Some(e);
                tokio::time::sleep(delay).await;
            }
        }
    }
    Err(last.expect("attempts > 0"))
}

/// Durability with patience: the archive can accept a connection and
/// still refuse writes while Yugabyte's relcache settles - the race
/// class robots 0.170.9 made retryable on its side; causal writes with
/// its own tokio_postgres and needs the same tolerance. Three tries,
/// growing gaps; a final failure stays a logged error for the caller.
async fn upsert_wirkwit_with_retry(
    client: &tokio_postgres::Client,
    group_id: &str,
    artifact_json: &str,
) -> Result<(), tokio_postgres::Error> {
    let mut last: Option<tokio_postgres::Error> = None;
    for (attempt, gap_secs) in [2u64, 5, 10].into_iter().enumerate() {
        match wirkwit_store::upsert_wirkwit(client, group_id, artifact_json).await {
            Ok(()) => return Ok(()),
            Err(e) => {
                log::warn!("wirkwit persist attempt {}/3 failed: {}", attempt + 1, e);
                last = Some(e);
                tokio::time::sleep(std::time::Duration::from_secs(gap_secs)).await;
            }
        }
    }
    Err(last.expect("retries > 0"))
}

/// Run `ensure` the first time this process asks, never again. A failed
/// ensure leaves the cell empty, so the next read tries again; readers that
/// waited on a failed run all see that one error. The cell lives with the
/// process -- a database reset under a running process is not seen (the
/// wish tables' `tables_ensured` makes the same trade).
async fn ensure_once<E>(
    cell: &tokio::sync::OnceCell<()>,
    ensure: impl std::future::Future<Output = Result<(), E>>,
) -> Result<(), E> {
    cell.get_or_try_init(|| ensure).await.map(|_| ())
}

/// What one probe round owes the archive: the writes the walker used to
/// wait for before its answer (room 45828710352, 2026-11-26: six anchor
/// upserts each on a fresh connection, then the points -- most of an
/// answer's 2 s). Collected while the answer is computed; run on ONE
/// connection after the answer is sent, in the order they used to run.
/// Best-effort as before: a failure logs, and the live registry --
/// updated before the answer -- stays the truth for `/curves`.
#[derive(Default)]
struct ProbeWrites {
    group_id: String,
    sender_id: String,
    probe_param: String,
    probe_level: f64,
    convergence_fraction: f64,
    ambience: Option<String>,
    /// Set by the handler inside the ambience bank, never from the
    /// request alone: a declared takeover with nothing banked adopts nothing.
    adopt_orphans: bool,
    /// (receiver, channel, neutral, bar)
    anchors: Vec<(String, String, f64, f64)>,
    /// (receiver, channel, shift, bar)
    points: Vec<(String, String, f64, f64)>,
    ambience_rows: Vec<ambience_store::AmbienceRow>,
}

impl ProbeWrites {
    fn for_round(req: &ProbeResultRequest) -> Self {
        Self {
            group_id: req.group_id.clone(),
            sender_id: req.sender_id.clone(),
            probe_param: req.probe_param.clone(),
            probe_level: req.probe_level,
            convergence_fraction: req.convergence_fraction,
            ..Default::default()
        }
    }

    fn is_empty(&self) -> bool {
        self.anchors.is_empty()
            && self.points.is_empty()
            && self.ambience_rows.is_empty()
            && !self.adopt_orphans
    }
}

/// Run a round's writes on one archive connection: anchors, points, ambience
/// rows, then the declared adoption -- the order they ran in before, when
/// the walker still waited for them. Called after the answer is sent.
async fn run_probe_writes(state: Arc<AppState>, w: ProbeWrites) {
    let client = match state.connect_archive_ensured().await {
        Ok(c) => c,
        Err(e) => {
            log::error!(
                "probe writes NOT persisted — archive DB unreachable (sender={} param={}): {}",
                w.sender_id,
                w.probe_param,
                e
            );
            return;
        }
    };
    for (recv, ch, neutral, bar) in &w.anchors {
        let _ =
            wish_book::bank_outcome_anchor(&client, &w.group_id, recv, ch, *neutral, *bar).await;
    }
    for (recv, ch, shift, bar) in &w.points {
        curve_store::persist_point(
            &client,
            &w.group_id,
            &w.sender_id,
            recv,
            &w.probe_param,
            ch,
            w.probe_level,
            *shift,
            *bar,
            w.convergence_fraction,
            w.ambience.as_deref(),
        )
        .await;
    }
    for row in &w.ambience_rows {
        let _ = ambience_store::insert_ambience_point(&client, row).await;
    }
    // Successor adoption, declared only (rung 8): orphaned local ground on
    // this dial re-parents to the tender that banked its ground on it and
    // declares the takeover -- the handler sets the flag inside that bank.
    // DB flip and registry move together; adopted rows keep their provenance.
    if w.adopt_orphans {
        let entries = state.curves.read().await.snapshot();
        let live: Vec<String> = entries
            .iter()
            .map(|e| e.sender_id.clone())
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        let db_n = ambience_store::reparent_orphaned(
            &client,
            &w.group_id,
            &w.sender_id,
            &w.probe_param,
            &live,
        )
        .await
        .unwrap_or(0);
        let mem_n = state
            .ambiences
            .reparent(&w.group_id, &w.sender_id, &w.probe_param, &live);
        if db_n > 0 || mem_n > 0 {
            info!(
                "AMBIENCE ADOPT: {} orphaned row(s) on dial {} re-parented to tender {} (registry points moved: {})",
                db_n, w.probe_param, w.sender_id, mem_n
            );
        }
    }
}

impl AppState {
    fn new(reader: TrialReader) -> Self {
        Self {
            reader,
            wirkwits: RwLock::new(HashMap::new()),
            build_status: RwLock::new(BuildStatus::default()),
            curves: RwLock::new(probe_curves::CurveRegistry::new()),
            ambiences: ambiences::AmbienceRegistry::new(),
            anchors: RwLock::new(HashMap::new()),
            stream: RwLock::new(live_fit::Buffers::new()),
            completions: std::sync::Mutex::new(live_fit::Completions::default()),
            alarms: RwLock::new(live_fit::AlarmLatch::new()),
            wander: RwLock::new(HashMap::new()),
            tables_ensured: std::sync::atomic::AtomicBool::new(false),
            walker_state: tokio::sync::OnceCell::new(),
            walks_in_flight: tokio::sync::Mutex::new(std::collections::HashSet::new()),
        }
    }

    /// Connect to the archive DB, ensuring the wish book tables once
    /// per process on the first success. Boot's ensure is best-effort
    /// (the DB may still be booting); this is the guarantee behind it.
    pub async fn connect_archive_ensured(
        &self,
    ) -> Result<tokio_postgres::Client, tokio_postgres::Error> {
        let client = self.reader.connect_archive().await?;
        if !self
            .tables_ensured
            .load(std::sync::atomic::Ordering::Relaxed)
            && wish_book::ensure_wish_tables(&client).await.is_ok()
        {
            self.tables_ensured
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(client)
    }

    /// `walker_state` ensured once per process on the first success -- the
    /// wish tables' pattern. The walk view is read several times a second
    /// while a room runs, and each read ran the CREATE TABLE IF NOT EXISTS
    /// on a fresh archive connection: 5,166 catalog statements in ten
    /// minutes in room 45828710352 (2026-11-26), none without a room.
    pub async fn ensure_walker_state(
        &self,
        client: &tokio_postgres::Client,
    ) -> Result<(), tokio_postgres::Error> {
        ensure_once(
            &self.walker_state,
            curve_store::ensure_walker_state_table(client),
        )
        .await
    }

    /// Bank the outcome channel's neutral reading (memory now, the
    /// probe handler persists alongside).
    async fn bank_anchor(&self, receiver: &str, channel: &str, neutral: f64, bar: f64) {
        self.anchors
            .write()
            .await
            .insert((receiver.to_string(), channel.to_string()), (neutral, bar));
    }

    /// The banked neutral (and its bar) for one outcome channel.
    async fn anchor_for(&self, receiver: &str, channel: &str) -> Option<(f64, f64)> {
        self.anchors
            .read()
            .await
            .get(&(receiver.to_string(), channel.to_string()))
            .copied()
    }

    /// Bank one judged window's wander price (tier 2): the rolling deque
    /// per (receiver, channel), capped at WANDER_WINDOWS. Returns the
    /// deque's median price and its length when enough windows exist -
    /// the caller persists on change (bank_outcome_wander).
    async fn bank_wander(
        &self,
        receiver: &str,
        channel: &str,
        window_p95: f64,
    ) -> Option<(f64, usize)> {
        let mut wander = self.wander.write().await;
        let deque = wander
            .entry((receiver.to_string(), channel.to_string()))
            .or_default();
        deque.push_back(window_p95);
        while deque.len() > wish_book::WANDER_WINDOWS {
            deque.pop_front();
        }
        if deque.len() < wish_book::WANDER_MIN_WINDOWS {
            return None;
        }
        let mut sorted: Vec<f64> = deque.iter().copied().collect();
        sorted.sort_by(f64::total_cmp);
        Some((sorted[sorted.len() / 2], sorted.len()))
    }

    /// The door's consult map: per (receiver, channel), the median
    /// wander price once WANDER_MIN_WINDOWS windows exist. Keys without
    /// enough history stay absent - the planner falls back to the
    /// tier-1 bar floor for them.
    async fn wander_consult(&self) -> HashMap<(String, String), f64> {
        let wander = self.wander.read().await;
        let mut out = HashMap::new();
        for (key, deque) in wander.iter() {
            if deque.len() >= wish_book::WANDER_MIN_WINDOWS {
                let mut sorted: Vec<f64> = deque.iter().copied().collect();
                sorted.sort_by(f64::total_cmp);
                out.insert(key.clone(), sorted[sorted.len() / 2]);
            }
        }
        out
    }

    /// The map this engine currently serves (the default group).
    async fn current_graph(&self) -> Option<CausalGraph> {
        self.wirkwits
            .read()
            .await
            .get(wirkwit_store::DEFAULT_GROUP)
            .cloned()
    }

    async fn set_wirkwit(&self, group: &str, graph: CausalGraph) {
        self.wirkwits.write().await.insert(group.to_string(), graph);
    }
}

// ─── Handlers ───────────────────────────────────────────────────────

/// The stream's receive end (keeping chain 1): one row per trial per tender, into a
/// bounded in-memory buffer keyed by (group, tender). Nothing is written anywhere; the
/// capture snapshots and the logs stay the record.
async fn post_stream(
    State(state): State<Arc<AppState>>,
    Json(row): Json<StreamRow>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if row.group_id.is_empty() || row.tender_id.is_empty() || !row.t.is_finite() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "group_id, tender_id and a finite t are required"
            })),
        ));
    }
    let key = (row.group_id.clone(), row.tender_id.clone());
    let count = {
        let mut stream = state.stream.write().await;
        // a tender gone quiet for longer than the age bound takes its buffer with it
        let now = row.t;
        stream.retain(|_, b| b.last().is_none_or(|r| now - r.t <= STREAM_MAX_AGE_SECS));
        let name = format!("{}/{}", key.0, key.1);
        let buf = stream
            .entry(key)
            .or_insert_with(|| TenderBuffer::new(name, STREAM_MAX_ROWS, STREAM_MAX_AGE_SECS));
        buf.push(row);
        buf.len()
    };
    Ok(Json(serde_json::json!({ "ok": true, "count": count })))
}

#[derive(serde::Deserialize)]
struct StreamViewParams {
    group: Option<String>,
    last: Option<usize>,
}

/// The stream's health for one tender: count, first and last time, the largest gap, the
/// last rows — what the room's checks read.
async fn get_stream(
    State(state): State<Arc<AppState>>,
    Path(tender_id): Path<String>,
    Query(params): Query<StreamViewParams>,
) -> Json<serde_json::Value> {
    let group = params
        .group
        .unwrap_or_else(|| wirkwit_store::DEFAULT_GROUP.to_string());
    let stream = state.stream.read().await;
    match stream.get(&(group.clone(), tender_id.clone())) {
        None => Json(serde_json::json!({ "tender": tender_id, "group": group, "count": 0 })),
        Some(buf) => {
            let n = params.last.unwrap_or(20);
            let tail = buf.tail(n);
            Json(serde_json::json!({
                "tender": tender_id,
                "group": group,
                "count": buf.len(),
                "first_t": buf.first().map(|r| r.t),
                "last_t": buf.last().map(|r| r.t),
                "max_gap_s": buf.largest_gap(),
                "last": tail,
            }))
        }
    }
}

#[derive(serde::Deserialize)]
struct FitViewParams {
    group: Option<String>,
    /// One reading key; every key when absent.
    reading: Option<String>,
    /// X and Y (§4 of the keeping order): the ruled values until the stream rows
    /// carry them — a query value is a what-if, reported as the parameters it gives.
    notice_within_secs: Option<f64>,
    false_alarms_per_hour: Option<f64>,
    /// H, the horizon over which the fit KEEPS a gain — the murmur's floor counts
    /// rate·H (ruled 12-21); the buffer's age bound when absent.
    hold_horizon_secs: Option<f64>,
    /// The move that matters, in σ units; [`live_fit::K_DEFAULT`] when absent.
    k: Option<f64>,
}

/// The un-mixing on the live stream (keeping chain 2, the fit and its alarm): one
/// listener's readings against every dial in its group over the last window — the
/// gains with their bars, the residual's scatter short and long, the parameters in
/// force derived from the wants — and, per relationship, the CUSUM's state on the
/// demodulated residual against the reference fit, with the episodes that stand under
/// `alarms`. Read-only on the buffers; nothing here moves a dial.
async fn get_fit(
    State(state): State<Arc<AppState>>,
    Path(tender_id): Path<String>,
    Query(params): Query<FitViewParams>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let mut wants = live_fit::Wants::default();
    if let Some(x) = params.notice_within_secs {
        wants.notice_within_secs = x;
    }
    if let Some(y) = params.false_alarms_per_hour {
        wants.false_alarms_per_hour = y;
    }
    if let Some(h) = params.hold_horizon_secs {
        wants.hold_horizon_secs = h;
    }
    let k = params.k.unwrap_or(live_fit::K_DEFAULT);
    if wants.notice_within_secs <= 0.0
        || wants.false_alarms_per_hour <= 0.0
        || wants.hold_horizon_secs <= 0.0
        || k <= 0.0
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "notice_within_secs, false_alarms_per_hour, hold_horizon_secs and k must be positive"
            })),
        ));
    }
    let group = params
        .group
        .unwrap_or_else(|| wirkwit_store::DEFAULT_GROUP.to_string());
    let mut v = {
        let stream = state.stream.read().await;
        live_fit::view_with_alarms(
            &stream,
            &group,
            &tender_id,
            params.reading.as_deref(),
            &wants,
            k,
        )
        .0
    };
    // The alarm (keeping chain 2): this view reads the latch — the walk view, polled
    // by every tender at every idle trial, is the door that latches and speaks, under
    // the ruled wants; a read with ad-hoc wants never rewrites a held episode.
    // the hold the latch was filled under — the ruled wants, whatever this read asks
    let hold = live_fit::hold_secs(&live_fit::Wants::default());
    let now = wall_now();
    let active = state
        .alarms
        .read()
        .await
        .active_for_listener(&group, &tender_id, now, hold);
    v["alarms"] = serde_json::json!(active);
    Ok(Json(v))
}

#[derive(serde::Deserialize)]
struct CoverParams {
    /// The threshold to read by: the edges whose hum's hold time runs past
    /// this many seconds, the never-edges included. Absent → the full table.
    slower_than: Option<f64>,
    /// The move that matters, in σ units; [`live_fit::K_DEFAULT`] when absent.
    k: Option<f64>,
}

/// The cover view (the design's §1a): per relationship, what covers it and for
/// how long — `by` (hum | walk | none), the completion instant, the hum's hold
/// time T_r, the edge's best bars-from-zero. A read door: the same pure read
/// the pages run, with the completion memory recording as the pages' reads do;
/// no knob writes anything here.
async fn cover_view(
    State(state): State<Arc<AppState>>,
    Path(group): Path<String>,
    Query(params): Query<CoverParams>,
) -> Json<serde_json::Value> {
    let wants = live_fit::Wants::default();
    let k = params.k.unwrap_or(live_fit::K_DEFAULT);
    let edges = {
        let stream = state.stream.read().await;
        let mut completions = state.completions.lock().expect("the completion memory");
        live_fit::cover_of(&stream, &group, &wants, k, &mut completions)
    };
    let edges = if let Some(secs) = params.slower_than {
        live_fit::cover_slower_than(edges, secs)
    } else {
        edges
    };
    Json(serde_json::json!({
        "group": group,
        "slower_than": params.slower_than,
        "k": k,
        "edges": edges,
    }))
}

/// The engine's wall clock, seconds since the epoch — what the latch's hold counts.
fn wall_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

async fn health(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let graph_built = state.current_graph().await.is_some();
    let db_ok = state.reader.health_check().await;
    Json(serde_json::json!({
        "status": if db_ok { "ok" } else { "degraded" },
        "graph_built": graph_built,
        "db_reachable": db_ok,
    }))
}

#[derive(serde::Deserialize)]
struct BuildRequest {
    detection_confidence: Option<f64>,
}

async fn build(
    State(state): State<Arc<AppState>>,
    Json(req): Json<BuildRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    // Check if already building
    {
        let status = state.build_status.read().await;
        if matches!(*status, BuildStatus::Building) {
            return Ok(Json(serde_json::json!({
                "status": "already_building"
            })));
        }
    }

    *state.build_status.write().await = BuildStatus::Building;

    let confidence = req.detection_confidence.unwrap_or(
        std::env::var("GODON_DETECTION_CONFIDENCE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0.95),
    );

    let state_clone = Arc::clone(&state);

    // Spawn background task
    tokio::spawn(async move {
        let start = std::time::Instant::now();
        info!("Starting graph build (confidence={})", confidence);

        let result = build_graph_inner(&state_clone.reader, confidence).await;

        let duration = start.elapsed().as_secs_f64();

        match result {
            Ok(mut graph) => {
                // Attach the characterization output: measured response
                // curves at build time. Detection edges + curves leave
                // the service as one artifact.
                graph.curves = state_clone.curves.read().await.snapshot();
                let edges = graph.edges_detected;
                info!(
                    "Graph build complete: {} edges detected in {:.1}s",
                    edges, duration
                );
                let artifact_json =
                    serde_json::to_string(&graph).unwrap_or_else(|_| "null".to_string());
                state_clone
                    .set_wirkwit(wirkwit_store::DEFAULT_GROUP, graph)
                    .await;
                // Durability: the built map is persisted for boot restore.
                match state_clone.reader.connect_archive().await {
                    Ok(client) => {
                        if let Err(e) = upsert_wirkwit_with_retry(
                            &client,
                            wirkwit_store::DEFAULT_GROUP,
                            &artifact_json,
                        )
                        .await
                        {
                            log::error!("wirkwit persist failed: {}", e);
                        }
                    }
                    Err(e) => {
                        log::error!("wirkwit persist skipped, archive DB unreachable: {}", e)
                    }
                }
                *state_clone.build_status.write().await = BuildStatus::Done {
                    at: chrono::Utc::now().to_rfc3339(),
                    edges,
                    duration_secs: duration,
                };
            }
            Err(e) => {
                log::error!("Graph build failed: {}", e);
                *state_clone.build_status.write().await = BuildStatus::Error {
                    at: chrono::Utc::now().to_rfc3339(),
                    message: e.to_string(),
                };
            }
        }
    });

    Ok(Json(serde_json::json!({
        "status": "building",
        "detection_confidence": confidence,
    })))
}

async fn build_status(State(state): State<Arc<AppState>>) -> Json<BuildStatus> {
    let status = state.build_status.read().await;
    Json(status.clone())
}

async fn get_curves(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let curves = state.curves.read().await.snapshot();
    // k_retire rides the export so every banked curve states which
    // tolerance measured it — no archaeology of image versions.
    Json(serde_json::json!({ "curves": curves, "k_retire": crate::probe_curves::k_retire() }))
}

async fn delete_curves_for_sender(
    State(state): State<Arc<AppState>>,
    Path(sender_id): Path<String>,
) -> Json<serde_json::Value> {
    // Systemtender purged: its curves die with it — memory and persisted rows.
    // Restart replay must not resurrect them.
    let removed = state.curves.write().await.delete_sender(&sender_id);
    let mut rows_deleted: u64 = 0;
    let mut db_error: Option<String> = None;
    match state.reader.connect_archive().await {
        Ok(client) => {
            // Fresh stacks: startup table-create may have raced the DB
            // (causal up before YugaByte ready) — the write path self-heals
            // this; do the same before deleting.
            if let Err(e) = curve_store::ensure_curve_table(&client).await {
                db_error = Some(e.to_string());
            } else {
                match curve_store::delete_curve_points(&client, &sender_id).await {
                    Ok(n) => rows_deleted = n,
                    Err(e) => db_error = Some(e.to_string()),
                }
            }
        }
        Err(e) => db_error = Some(e.to_string()),
    }
    if let Some(e) = &db_error {
        log::error!(
            "curve row deletion failed for sender {} (registry cleared, rows may replay on restart): {}",
            sender_id, e
        );
    }
    Json(serde_json::json!({
        "sender_id": sender_id,
        "curves_removed": removed,
        "rows_deleted": rows_deleted,
        "db_error": db_error,
    }))
}

async fn get_graph(
    State(state): State<Arc<AppState>>,
) -> Result<Json<CausalGraph>, (StatusCode, Json<serde_json::Value>)> {
    match state.current_graph().await {
        Some(graph) => Ok(Json(graph)),
        None => Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": "no graph built yet",
                "hint": "POST /build to construct the causal graph",
            })),
        )),
    }
}

async fn get_artifact(State(state): State<Arc<AppState>>) -> Result<String, (StatusCode, String)> {
    match state.current_graph().await {
        Some(graph) => {
            let json = artifact::export_artifact(&graph)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            Ok(json)
        }
        None => Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "no graph built yet — POST /build".to_string(),
        )),
    }
}

// The artifact is a portable object: build derives it, upload
// reinstates it, the archive DB keeps it alive across restarts.
// One wirkwit per inference group; "default" is what the legacy
// routes serve.
async fn store_wirkwit(
    state: Arc<AppState>,
    group: String,
    value: serde_json::Value,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if !wirkwit_store::valid_group(&group) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "invalid group id (letters, digits, '-', '_', max 64)"
            })),
        ));
    }

    let graph = crate::artifact::import_artifact(&value.to_string()).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": format!("invalid artifact: {}", e)
            })),
        )
    })?;
    let nodes = graph.nodes.len();
    let edges = graph.edges.len();

    // Durability first: persist, then serve from memory.
    let artifact_json = serde_json::to_string(&graph).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
    })?;
    match state.reader.connect_archive().await {
        Ok(client) => {
            if let Err(e) = upsert_wirkwit_with_retry(&client, &group, &artifact_json).await {
                log::error!("wirkwit persist failed for '{}': {}", group, e);
            }
        }
        Err(e) => {
            log::error!(
                "wirkwit persist skipped for '{}', archive DB unreachable: {}",
                group,
                e
            );
        }
    }

    state.wirkwits.write().await.insert(group.clone(), graph);
    info!(
        "wirkwit '{}' loaded: {} nodes, {} edges",
        group, nodes, edges
    );
    Ok(Json(serde_json::json!({
        "status": "loaded",
        "group": group,
        "nodes": nodes,
        "edges": edges
    })))
}

async fn upload_artifact(
    State(state): State<Arc<AppState>>,
    Json(value): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    store_wirkwit(state, wirkwit_store::DEFAULT_GROUP.to_string(), value).await
}

async fn upload_artifact_group(
    State(state): State<Arc<AppState>>,
    Path(group): Path<String>,
    Json(value): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    store_wirkwit(state, group, value).await
}

async fn get_graph_group(
    State(state): State<Arc<AppState>>,
    Path(group): Path<String>,
) -> Result<Json<CausalGraph>, (StatusCode, Json<serde_json::Value>)> {
    match state.wirkwits.read().await.get(&group).cloned() {
        Some(graph) => Ok(Json(graph)),
        None => Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": format!("no wirkwit stored for group '{}'", group),
                "hint": "POST /artifact/{group} to load one, or POST /build to derive it",
            })),
        )),
    }
}

async fn get_artifact_group(
    State(state): State<Arc<AppState>>,
    Path(group): Path<String>,
) -> Result<String, (StatusCode, String)> {
    let guard = state.wirkwits.read().await;
    match guard.get(&group) {
        Some(graph) => artifact::export_artifact(graph)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
        None => Err((
            StatusCode::SERVICE_UNAVAILABLE,
            format!("no wirkwit stored for group '{}'", group),
        )),
    }
}

#[derive(serde::Deserialize)]
struct PredictRequest {
    sender_id: String,
    impulse_scale: Option<f64>,
}

async fn predict(
    State(state): State<Arc<AppState>>,
    Json(req): Json<PredictRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let graph = match state.current_graph().await {
        Some(g) => g,
        None => {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": "no graph built"})),
            ))
        }
    };

    let scale = req.impulse_scale.unwrap_or(1.0);
    let predictions = graph.predict(&req.sender_id, scale);
    Ok(Json(serde_json::json!({"predictions": predictions})))
}

async fn predict_multihop(
    State(state): State<Arc<AppState>>,
    Json(req): Json<PredictRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let graph = match state.current_graph().await {
        Some(g) => g,
        None => {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": "no graph built"})),
            ))
        }
    };

    let scale = req.impulse_scale.unwrap_or(1.0);
    let predictions = graph.predict_multihop(&req.sender_id, scale);
    Ok(Json(serde_json::json!({"predictions": predictions})))
}

async fn impact(
    State(state): State<Arc<AppState>>,
    Path(systemtender_id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let graph = match state.current_graph().await {
        Some(g) => g,
        None => {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": "no graph built"})),
            ))
        }
    };

    let edges = graph.edges_from(&systemtender_id);
    Ok(Json(serde_json::json!({
        "systemtender_id": systemtender_id,
        "edges": edges,
        "count": edges.len(),
    })))
}

async fn causes(
    State(state): State<Arc<AppState>>,
    Path(systemtender_id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let graph = match state.current_graph().await {
        Some(g) => g,
        None => {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": "no graph built"})),
            ))
        }
    };

    let edges = graph.edges_into(&systemtender_id);
    Ok(Json(serde_json::json!({
        "systemtender_id": systemtender_id,
        "edges": edges,
        "count": edges.len(),
    })))
}

// ─── Steering: the wish's plan, from the measured map ───────────────

/// The planner's local-ground consult, built per wish: for every
/// named outcome that resolves to (receiver, channel), gather the
/// receiver's ambience entries for that channel. Exact-match on the
/// canonical current baseline — the dial pinned at its CURRENT held
/// value (a patch banked at a different anchor does not match);
/// nearest-within-bars is the named later motion if churn proves
/// real. Deterministic pick among matching params: most freshest
/// points, then param name.
async fn build_ambience_consult(
    state: &AppState,
    group: &str,
    entries: &[probe_curves::CurveEntry],
    req: &planner::SteerPlanRequest,
) -> HashMap<(String, String), ambiences::AmbienceConsult> {
    let mut names: Vec<&str> = Vec::new();
    if req.claims.is_empty() {
        if !req.outcome.is_empty() {
            names.push(req.outcome.as_str());
        }
    } else {
        names.extend(req.claims.iter().map(|c| c.outcome.as_str()));
    }
    let mut out: HashMap<(String, String), ambiences::AmbienceConsult> = HashMap::new();
    if names.is_empty() {
        return out;
    }
    let standing = state.reader.read_standing_params(group).await.ok();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    for name in names {
        let Ok((receiver, channel)) = planner::resolve_outcome(entries, name) else {
            continue; // the ladder's unmeasured_outcome refusal speaks
        };
        let mut all: Vec<(String, ambiences::Patch)> = Vec::new(); // (param, patch)
        for param in state
            .ambiences
            .params_with_patches(group, &receiver, &channel)
        {
            for (key, patch) in state.ambiences.patches(group, &receiver, &param, &channel) {
                let _ = key;
                all.push((param.clone(), patch));
            }
        }
        if all.is_empty() {
            continue; // no entries: the chain ladder answers alone
        }
        let Some(held) = standing
            .as_ref()
            .and_then(|st| st.get(&receiver))
            .and_then(|v| v.as_object().cloned())
        else {
            continue;
        };
        // exact-match: the current baseline key per param
        let mut matching: Vec<(String, ambiences::Patch)> = Vec::new();
        let mut banked_spots: Vec<String> = Vec::new();
        for (param, patch) in &all {
            let Some(anchor) = held.get(param).and_then(|v| v.as_f64()) else {
                continue;
            };
            let current =
                ambiences::canonical_baseline(standing.as_ref().unwrap(), &receiver, param, anchor);
            let hit = state
                .ambiences
                .patches(group, &receiver, param, &channel)
                .iter()
                .any(|(k, _)| *k == current);
            if hit {
                matching.push((param.clone(), patch.clone()));
            }
            let short = format!("{}@{:.3}", param, patch.anchor);
            if !banked_spots.contains(&short) {
                banked_spots.push(short);
            }
        }
        let consult = if matching.is_empty() {
            let current_short = held
                .iter()
                .map(|(k, v)| format!("{}={:.3}", k, v.as_f64().unwrap_or(0.0)))
                .collect::<Vec<_>>()
                .join(",");
            ambiences::AmbienceConsult::Drift {
                current: current_short,
                banked: banked_spots,
            }
        } else {
            matching.sort_by(|a, b| {
                b.1.freshest()
                    .len()
                    .cmp(&a.1.freshest().len())
                    .then_with(|| a.0.cmp(&b.0))
            });
            let (param, patch) = matching.remove(0);
            let _ = now;
            ambiences::AmbienceConsult::Patch {
                param,
                baseline: format!("resting spot anchor {:.3}", patch.anchor),
                anchor: patch.anchor,
                points: patch
                    .freshest()
                    .into_iter()
                    .map(|p| steer::CurvePoint {
                        level: p.level,
                        shift: p.shift,
                        bar: p.bar,
                    })
                    .collect(),
            }
        };
        out.insert((receiver, channel), consult);
    }
    out
}

async fn steer_plan(
    State(state): State<Arc<AppState>>,
    Json(raw): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    // The seek wish rides this same door (wire pinned 2026-10-12):
    // type 'seek' carries its own grammar — validate, pick the
    // serving tender, ask whether the map already reads the answer.
    // Everything else is the claims/band grammar, parsed here.
    if raw.get("type").and_then(|v| v.as_str()) == Some("seek") {
        return steer_plan_seek(state, raw).await;
    }
    let req: planner::SteerPlanRequest = serde_json::from_value(raw).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": format!("unreadable plan request: {e}") })),
        )
    })?;
    let entries = state.curves.read().await.snapshot();
    let group = req
        .group_id
        .clone()
        .unwrap_or_else(|| wirkwit_store::DEFAULT_GROUP.to_string());
    let graph = state.wirkwits.read().await.get(&group).cloned();

    // The wish band is absolute (what the outcome shows); the curves
    // speak in movements from the banked neutral. Resolve the outcome,
    // read its anchor, and let the planner do the one translation.
    // A missing anchor is the planner's named refusal, not ours.
    let anchor: Option<f64> = match planner::resolve_outcome(&entries, &req.outcome) {
        Ok((receiver, channel)) => state
            .anchor_for(&receiver, &channel)
            .await
            .map(|(neutral, _bar)| neutral),
        Err(_) => None,
    };

    // The holder's already-satisfied check, graded on the same settled
    // book the judge reads: a wish whose settled reading sits inside its
    // band needs no move at all - holding the dial as it stands is the
    // honest plan. (Found live, round 10: every planned move injects a
    // push transient the judge then reads as a miss, while the reading
    // it would settle to was in band all along. The zero-move hold
    // existed only on the refusal path; a successful inversion never
    // asked whether anything needed moving.)
    if req.wish_id.is_some() {
        // every claim's settled reading must sit in its own band for the
        // honest plan to be zero moves - a hold pushes nothing, so the
        // terms are honored by construction. (Found live, round 10:
        // every planned move injects a push transient the judge then
        // reads as a miss, while the reading it would settle to was in
        // band all along.)
        let hold_claims: Vec<(&str, &planner::Band)> = if req.claims.is_empty() {
            vec![(req.outcome.as_str(), &req.band)]
        } else {
            req.claims
                .iter()
                .map(|c| (c.outcome.as_str(), &c.band))
                .collect()
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let mut hold_predictions: Vec<serde_json::Value> = Vec::new();
        // The tending set the door needs: a zero-move plan carries no
        // path (only chains do), so the resolved receiver of every
        // claim rides the answer itself - found live 2026-10-22: the
        // door refused a planned zero-move wish as "names no tender"
        // while its receiver stood alive in the assignable list.
        let mut hold_receivers: Vec<String> = Vec::new();
        for (name, band) in &hold_claims {
            let settled = match planner::resolve_outcome(&entries, name) {
                Ok((receiver, channel)) => {
                    if !hold_receivers.iter().any(|r| r == &receiver) {
                        hold_receivers.push(receiver.clone());
                    }
                    match state
                        .reader
                        .read_receiver_observations_for(
                            &receiver,
                            now - wish_book::JUDGE_LOOKBACK_SECS,
                            now,
                        )
                        .await
                    {
                        Ok(by_ch) => match by_ch.get(channel.as_str()).cloned() {
                            Some(series) => wish_book::reading_bar(&series)
                                .map(|bar| (trial_reader::median(&series), bar)),
                            None => None,
                        },
                        Err(_) => None,
                    }
                }
                Err(_) => None,
            };
            match settled {
                Some((m, bar))
                    if wish_book::band_verdict(m, bar, band.lo, band.hi, band.target)
                        == "landed" =>
                {
                    hold_predictions.push(serde_json::json!({
                        "outcome": name, "value": m, "bars": bar,
                    }));
                }
                _ => {
                    hold_predictions.clear();
                    break;
                }
            }
        }
        if !hold_predictions.is_empty() {
            info!(
                "STEER /steer/plan: zero-move hold - every claim's settled reading already satisfies its band"
            );
            let hold_plan = serde_json::json!({
                "moves": [],
                "hold": true,
                "receivers": hold_receivers,
                "predicted": { "value": hold_predictions[0]["value"] },
                "claims": hold_predictions,
            });
            if let Ok(client) = state.connect_archive_ensured().await {
                let terms = serde_json::to_value(&req).unwrap_or(serde_json::Value::Null);
                if let Some(wish_id) = &req.wish_id {
                    let _ = wish_book::record_wish(
                        &client,
                        wish_id,
                        &terms,
                        Some(&hold_plan),
                        "planned",
                    )
                    .await;
                    let _ = wish_book::append_wish_event(&client, wish_id, "planned", None).await;
                }
            }
            return Ok(Json(serde_json::json!({
                "status": "planned",
                "wish_id": req.wish_id,
                "moves": [],
                "hold": true,
                "receivers": hold_receivers,
                "predicted": { "value": hold_predictions[0]["value"] },
                "claims": hold_predictions,
            })));
        }
    }

    let claim_anchors: HashMap<(String, String), f64> = if req.claims.is_empty() {
        HashMap::new()
    } else {
        let mut m = HashMap::new();
        for c in req.claims.iter().chain(req.terms.iter()) {
            if let Ok((receiver, channel)) = planner::resolve_outcome(&entries, &c.outcome) {
                if let Some((neutral, _bar)) = state.anchor_for(&receiver, &channel).await {
                    m.insert((receiver, channel), neutral);
                }
            }
        }
        m
    };
    let wander = state.wander_consult().await;
    // The local-ground consult (rung 5): per own-reading outcome, the
    // patch at the CURRENT resting spot (or the drift refusal's
    // facts). Chain-map work — seeks, cover_now — never consults.
    let ambiences = build_ambience_consult(&state, &group, &entries, &req).await;
    // ── the positions consult (§XIX) ─────────────────────────────────────
    // The other live wishes' claims ride the compile as terms: a plan
    // is admitted only when it keeps every incumbent's band — joint
    // reachability through the measured map, answered by the same
    // machinery with the same numbers and bars. A refusal naming a
    // claim owned by a standing position becomes position_conflict, carrying the complete
    // repair instruction; the positions as they stand keeps serving the
    // incumbent, and coexistence is found by wishers re-declaring
    // outside. Unmeasured coupling cannot refuse (honest silence);
    // the per-serve promise check and vigilance catch actual breakage.
    let positions = match state.connect_archive_ensured().await {
        Ok(client) => positions::positions_terms(&client, req.wish_id.as_deref().unwrap_or(""))
            .await
            .unwrap_or_default(),
        Err(e) => {
            info!("STEER /steer/plan: positions consult skipped - book unreachable ({e})");
            Vec::new()
        }
    };
    let mut positions_req = req.clone();
    positions_req
        .terms
        .extend(positions.iter().map(|rc| rc.as_term()));
    match planner::plan(
        &entries,
        graph.as_ref(),
        &positions_req,
        anchor,
        &claim_anchors,
        &wander,
        &ambiences,
    ) {
        // door refusal: malformed request or unresolvable outcome
        Err(door) => Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": door })),
        )),
        Ok(planner::PlanDecision::Planned {
            moves,
            predicted_value,
            predicted_bars,
            range_used,
            path,
            claim_predictions,
        }) => {
            info!(
                "STEER /steer/plan: planned {} move(s), group {}",
                moves.len(),
                group
            );
            let range_used: serde_json::Map<String, serde_json::Value> = range_used
                .into_iter()
                .map(|(param, lo, hi)| (param, serde_json::json!([lo, hi])))
                .collect();
            let moves_json: Vec<serde_json::Value> = moves
                .iter()
                .map(|m| {
                    serde_json::json!({
                        "sender": m.sender,
                        "param": m.param,
                        "setting": m.setting,
                        "bars": m.bars,
                    })
                })
                .collect();
            let claims_json: Vec<serde_json::Value> = claim_predictions
                .iter()
                .map(|c| {
                    serde_json::json!({
                        "outcome": c.outcome, "predicted": c.predicted, "bars": c.bars,
                    })
                })
                .collect();
            // Assignment completeness (godon#434 follow-up, found live
            // 2026-11-02 in the S1v2a re-flight): every outcome THIS wish
            // names gets its tender a tending role — a move's senders hold
            // dials; every OTHER claim/term tender parks as receiver so its
            // line witnesses. Without this the compose plan assigned only
            // its movers and the mid-path claim tender never judged (3 of 4
            // lines). The zero-move hold branch has carried the same list
            // since 2026-10-22; the move branch now matches it. The wish's
            // OWN lines only — positions' synthetic terms are not this
            // wish's business.
            let senders: std::collections::BTreeSet<&str> =
                moves.iter().map(|m| m.sender.as_str()).collect();
            let mut receivers: Vec<String> = Vec::new();
            for name in req
                .claims
                .iter()
                .map(|c| c.outcome.as_str())
                .chain(req.terms.iter().map(|t| t.outcome.as_str()))
            {
                if let Ok((receiver, _)) = planner::resolve_outcome(&entries, name) {
                    if !senders.contains(receiver.as_str())
                        && !receivers.iter().any(|r| r == &receiver)
                    {
                        receivers.push(receiver.clone());
                    }
                }
            }
            let plan_json = serde_json::json!({
                "moves": moves_json,
                "receivers": receivers,
                "predicted": { "value": predicted_value, "bars": predicted_bars },
                "claims": claims_json,
                "range_used": range_used,
                "path": path,
            });
            // The ask that computed the plan also seeds the book: terms in,
            // plan in, status set. The controller minted the wish_id.
            if let Some(wish_id) = &req.wish_id {
                if let Ok(client) = state.connect_archive_ensured().await {
                    let terms = serde_json::to_value(&req).unwrap_or(serde_json::Value::Null);
                    let _ = wish_book::record_wish(
                        &client,
                        wish_id,
                        &terms,
                        Some(&plan_json),
                        "planned",
                    )
                    .await;
                    let _ = wish_book::append_wish_event(&client, wish_id, "planned", None).await;
                }
            }
            Ok(Json(serde_json::json!({
                "status": "planned",
                "wish_id": req.wish_id,
                "moves": plan_json["moves"],
                "receivers": plan_json["receivers"],
                "predicted": plan_json["predicted"],
                "claims": plan_json["claims"],
                "range_used": plan_json["range_used"],
                "path": plan_json["path"],
            })))
        }
        Ok(planner::PlanDecision::Refused { reason, detail }) => {
            // a refusal is a legitimate answer: the binding constraint, named.
            // The refusal of the standing positions (§XIX): when the binding constraint is
            // another live wish's band, the refusal becomes position_conflict
            // carrying the complete repair instruction — which objective,
            // held where by which wish since when, with the compile's own
            // numbers. The mover re-declares outside; nothing is displaced.
            let (reason, detail) = match positions::owns_outcome(&positions, &detail) {
                Some(rc) => {
                    let (text, _payload) = positions::repair_instruction(rc, &detail);
                    ("position_conflict".to_string(), text)
                }
                None => (reason, detail),
            };
            info!("STEER /steer/plan: refused ({reason}) - {detail}");
            // refusals are book entries too: the wish stood, the map said no
            if let Some(wish_id) = &req.wish_id {
                if let Ok(client) = state.connect_archive_ensured().await {
                    let terms = serde_json::to_value(&req).unwrap_or(serde_json::Value::Null);
                    let plan_json =
                        serde_json::json!({ "reason": reason.clone(), "detail": detail.clone() });
                    let _ = wish_book::record_wish(
                        &client,
                        wish_id,
                        &terms,
                        Some(&plan_json),
                        "refused",
                    )
                    .await;
                    let _ = wish_book::append_wish_event(&client, wish_id, "refused", None).await;

                    // the holder's correction can re-state terms the world
                    // already satisfies: when the last judged median sits
                    // inside the band, the honest plan is zero moves - hold
                    // the dial as it is. A thin curve cannot reach the
                    // target, but nothing needs reaching.
                    if matches!(
                        reason.as_str(),
                        "outside_measured_range" | "magnitude_bound"
                    ) {
                        let judged = match wish_book::latest_event_detail(
                            &client, wish_id, "landed",
                        )
                        .await
                        {
                            Ok(Some(d)) => Some(d),
                            _ => match wish_book::latest_event_detail(
                                &client,
                                wish_id,
                                "undecidable",
                            )
                            .await
                            {
                                Ok(Some(d)) => Some(d),
                                _ => None,
                            },
                        };
                        let median = judged
                            .as_ref()
                            .and_then(|d| d.get("median"))
                            .and_then(|m| m.as_f64());
                        if let Some(m) = median {
                            if req.claims.is_empty() && req.band.lo <= m && m <= req.band.hi {
                                info!(
                                    "STEER /steer/plan: zero-move hold - the reading {m} already satisfies the corrected band"
                                );
                                let hold_plan = serde_json::json!({
                                    "moves": [],
                                    "hold": true,
                                    "predicted": { "value": m },
                                });
                                let _ = wish_book::record_wish(
                                    &client,
                                    wish_id,
                                    &terms,
                                    Some(&hold_plan),
                                    "planned",
                                )
                                .await;
                                let _ =
                                    wish_book::append_wish_event(&client, wish_id, "planned", None)
                                        .await;
                                return Ok(Json(serde_json::json!({
                                    "status": "planned",
                                    "wish_id": req.wish_id,
                                    "moves": [],
                                    "hold": true,
                                    "predicted": { "value": m },
                                })));
                            }
                        }
                    }
                }
            }
            Ok(Json(serde_json::json!({
                "status": "refused",
                "wish_id": req.wish_id,
                "reason": reason,
                "detail": detail,
            })))
        }
    }
}

// ─── The re-walk: what a miss does about it ─────────────────────────
// One GET = one walk step: observe fresh probes, journal them, run the
// gates (budget, allowance, sign flip), attempt the re-plan,
// serve the next level. Everything derived — the allowance is the
// world's own answers to the walk's asks, the stop is a decidable plan.

struct RewalkOutcome {
    status: String,
    plan: Option<serde_json::Value>,
    hint: Option<serde_json::Value>,
    walk: Option<serde_json::Value>,
}

/// Stamp the release and, when a walk was open, its closing receipt.
/// The reason is the finding — it travels in the book for the owner.
async fn release_wish(
    client: &tokio_postgres::Client,
    wish_id: &str,
    plan: Option<&Value>,
    reason: &str,
    walk_was_open: bool,
) -> RewalkOutcome {
    let _ = wish_book::set_wish_status(client, wish_id, "released").await;
    let _ = wish_book::append_wish_event(
        client,
        wish_id,
        "released",
        Some(&serde_json::json!({ "reason": reason })),
    )
    .await;
    if walk_was_open {
        let _ = wish_book::append_wish_event(
            client,
            wish_id,
            "walk_closed",
            Some(&serde_json::json!({ "outcome": "released", "reason": reason })),
        )
        .await;
    }
    RewalkOutcome {
        status: "released".to_string(),
        plan: plan.cloned(),
        hint: None,
        walk: None,
    }
}

#[allow(clippy::too_many_arguments)]
async fn rewalk(
    client: &tokio_postgres::Client,
    reader: &trial_reader::TrialReader,
    entries: &[probe_curves::CurveEntry],
    graph: Option<&CausalGraph>,
    wish_id: &str,
    plan_json: Option<&Value>,
    terms: &Value,
    terms_req: &planner::SteerPlanRequest,
    outcome_pair: Option<&(String, String)>,
    _group: &str,
    // The outcome's banked neutral reading: the one translation
    // between the wish's absolute band and the walk's movement units.
    anchor: Option<f64>,
) -> RewalkOutcome {
    let keep_walking = || RewalkOutcome {
        status: "missed".to_string(),
        plan: plan_json.cloned(),
        hint: None,
        walk: None,
    };
    // A miss without its own numbers cannot seed a walk — bare word.
    let Some(miss_tsz) = wish_book::last_event_tsz(client, wish_id, "missed")
        .await
        .ok()
        .flatten()
    else {
        return keep_walking();
    };
    let Some(miss_detail) = wish_book::latest_event_detail(client, wish_id, "missed")
        .await
        .ok()
        .flatten()
    else {
        return keep_walking();
    };
    let (Some(miss_median), Some(miss_bar)) =
        (miss_detail["median"].as_f64(), miss_detail["bar"].as_f64())
    else {
        return keep_walking();
    };

    // The dial: identity, held setting, legal range, old prediction.
    let Some(plan) = plan_json else {
        return keep_walking();
    };
    let mv = &plan["moves"][0];
    let (Some(sender), Some(param), Some(held)) = (
        mv["sender"].as_str(),
        mv["param"].as_str(),
        mv["setting"].as_f64(),
    ) else {
        return keep_walking();
    };
    let Some((receiver, channel)) = outcome_pair else {
        return keep_walking();
    };
    let range = &plan["range_used"][param];
    let (range_lo, range_hi) = (
        range[0].as_f64().unwrap_or(held),
        range[1].as_f64().unwrap_or(held),
    );
    if range_lo.partial_cmp(&range_hi) != Some(std::cmp::Ordering::Less) {
        return keep_walking();
    }
    let aim = terms_req
        .band
        .target
        .unwrap_or(0.5 * (terms_req.band.lo + terms_req.band.hi));

    // The wish band is absolute; the journal, slopes, and curves are
    // movements from the neutral anchor — translate at this door only.
    // Without a banked anchor the walk cannot voice the band in
    // movement units — stay missed until a probe round banks it.
    let Some(anchor) = anchor.filter(|a| a.is_finite()) else {
        log::warn!("REWALK {wish_id}: no banked anchor for {receiver}/{channel} - walk deferred");
        return keep_walking();
    };
    let (band_lo_s, band_hi_s, miss_shift, aim_s) = (
        terms_req.band.lo - anchor,
        terms_req.band.hi - anchor,
        miss_median - anchor,
        aim - anchor,
    );

    // The journal: walk events since the miss are the walk's own record.
    let events = wish_book::list_wish_events(client, wish_id, miss_tsz)
        .await
        .unwrap_or_default();
    let opened = events.iter().any(|e| e.event == "walk_opened");
    let mut journal: Vec<wish_book::WalkPoint> = events
        .iter()
        .filter(|e| e.event == "walk_probe")
        .filter_map(|e| {
            let d = e.detail.as_ref()?;
            Some(wish_book::WalkPoint::new(
                d["level"].as_f64()?,
                d["response"].as_f64()?,
                d["bar"].as_f64()?,
            ))
        })
        .collect();

    // The dial's measured history: old map (≤ miss) carries the slope
    // and direction; fresh rows (> miss) are the walk's new evidence.
    let dial = wish_book::read_dial_points(client, sender, receiver, param, channel)
        .await
        .unwrap_or_default();
    let old_points: Vec<wish_book::WalkPoint> = dial
        .iter()
        .filter(|(t, ..)| *t <= miss_tsz)
        .map(|(_, l, s, b)| wish_book::WalkPoint::new(*l, *s, *b))
        .collect();
    let slope = wish_book::local_slope(&old_points, held);

    // Sync: journal every fresh level once — the registry's blended
    // estimate when it has one (blends are the honest current
    // knowledge), else the latest raw row.
    let mut fresh: Vec<(f64, f64, f64)> = Vec::new();
    for (t, l, s, b) in &dial {
        if *t <= miss_tsz {
            continue;
        }
        match fresh.iter_mut().find(|(fl, ..)| (fl - l).abs() < 1e-9) {
            Some(slot) => {
                slot.1 = *s;
                slot.2 = *b;
            }
            None => fresh.push((*l, *s, *b)),
        }
    }
    let blend = |level: f64| -> Option<(f64, f64)> {
        entries
            .iter()
            .find(|e| {
                e.sender_id == sender
                    && e.receiver_id == *receiver
                    && e.param == param
                    && e.channel == *channel
            })
            .and_then(|e| {
                e.state
                    .points
                    .iter()
                    .find(|(l, ..)| (l - level).abs() < 1e-9)
                    .map(|(_, s, b)| (*s, *b))
            })
    };
    for (l, raw_s, raw_b) in fresh {
        if journal.iter().any(|p| (p.level - l).abs() < 1e-9) {
            continue;
        }
        let (response, bar) = blend(l).unwrap_or((raw_s, raw_b));
        let side = wish_book::probe_side(response, bar, band_lo_s, band_hi_s);
        let _ = wish_book::append_wish_event(
            client,
            wish_id,
            "walk_probe",
            Some(&serde_json::json!({
                "level": l, "response": response, "reading": response + anchor,
                "bar": bar, "side": side,
            })),
        )
        .await;
        journal.push(wish_book::WalkPoint::new(l, response, bar));
    }

    // The owner's outer total: rounds already walked past the free one,
    // PLUS every judged miss (ruled 2026-10-31 midnight: failed attempts
    // spend — the wallet tells the truth about failed work, and the
    // treadmill is bounded by economics, not patience).
    if !opened {
        let walks_completed = wish_book::count_wish_events(client, wish_id, "walk_closed")
            .await
            .unwrap_or(0);
        let misses_spent = wish_book::count_wish_events(client, wish_id, "missed")
            .await
            .unwrap_or(0);
        if wish_book::budget_exhausted(
            terms_req.budget,
            wish_book::effort_spent(walks_completed, misses_spent),
        ) {
            return release_wish(
                client,
                wish_id,
                plan_json,
                "budget spent - the owner's round allowance is exhausted",
                false,
            )
            .await;
        }
    }

    // The repair allowance: the world answers the walk. Every settled
    // reading the receiver publishes after the miss is one answer; every
    // probe the walk journals is one ask. The walk proceeds while the
    // answers keep coming and stops the moment they dry up - liveness
    // read off the evidence stream, never off a probe recency count.
    // (Found live, round 10: the old ceiling counted trials inside the
    // quiet spell, and a wish in hold mode produces no trials - the wall
    // released a wish the bench was actively answering. Round 9's wall
    // was right for the opposite reason: a dead stream publishes no
    // answers either. One predicate now covers both worlds: answers flow
    // or the walk stops.)
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let answered = match outcome_pair {
        Some((receiver, channel)) => reader
            .read_receiver_observations_for(receiver, miss_tsz, now)
            .await
            .ok()
            .and_then(|by_ch| by_ch.get(channel).cloned())
            .map(|series| series.len())
            .unwrap_or(0),
        None => 0,
    };
    let asked = journal.len();

    let walk_view = || {
        Some(serde_json::json!({
            "answered": answered,
            "asked": asked,
            "probes": journal.len(),
        }))
    };

    // Open the walk: the miss is the gavel (prediction vs fresh settled
    // reading, combined bars, free) - the judge just heard the world
    // answer, so the old liveness gate at open is gone: a miss computed
    // from fresh settled readings IS the liveness proof.
    let mut opened_now = opened;
    if !opened {
        let predicted = plan["predicted"]["value"].as_f64().unwrap_or(miss_median);
        let predicted_bars = plan["predicted"]["bars"].as_f64().unwrap_or(0.0);
        let separated =
            wish_book::receipt_separated(predicted, predicted_bars, miss_median, miss_bar);
        let _ = wish_book::append_wish_event(
            client,
            wish_id,
            "walk_opened",
            Some(&serde_json::json!({
                "held": held,
                "predicted": predicted,
                "predicted_bars": predicted_bars,
                "miss_median": miss_median,
                "miss_bar": miss_bar,
                "separated": separated,
                "answered": answered,
            })),
        )
        .await;
        opened_now = true;
    }

    // Gate: sign flip — two consecutive probes moved the reading
    // opposite to the stored curve's direction. A finding, not a failure.
    if let Some(s) = slope {
        if wish_book::sign_flip(held, miss_shift, &journal, s) {
            return release_wish(
                client,
                wish_id,
                plan_json,
                "sign flip - the stored curve's direction is falsified",
                opened_now,
            )
            .await;
        }
    }

    // Gate: the allowance. Asked without answers, the repair is talking
    // to a world that stopped listening.
    if opened_now && asked > answered {
        return release_wish(
            client,
            wish_id,
            plan_json,
            "the world stopped answering the repair",
            opened_now,
        )
        .await;
    }

    // The receipt's fallback: prediction and miss reading do not
    // separate beyond combined bars — a probe at the old level is the
    // only thing that can sharpen "the world moved" from "was blurry".
    if journal.is_empty() {
        let predicted = plan["predicted"]["value"].as_f64().unwrap_or(miss_median);
        let predicted_bars = plan["predicted"]["bars"].as_f64().unwrap_or(0.0);
        if !wish_book::receipt_separated(predicted, predicted_bars, miss_median, miss_bar) {
            return RewalkOutcome {
                status: "missed".to_string(),
                plan: plan_json.cloned(),
                hint: Some(serde_json::json!({
                    "param": param, "level": held, "phase": "retest",
                })),
                walk: walk_view(),
            };
        }
    }

    // The re-plan, attempted on every fresh point: decidable when the
    // plan's predicted bars fit inside the band — the walk's only stop.
    if !journal.is_empty() {
        // The re-walk replans with the tier-1 bar floor only: no state
        // here to consult the bank, and a wish the door refused for
        // wander never reached a hold to re-walk. Named in the PR.
        match planner::plan(
            entries,
            graph,
            terms_req,
            Some(anchor),
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
        ) {
            Ok(planner::PlanDecision::Planned {
                moves,
                predicted_value,
                predicted_bars,
                range_used,
                path,
                claim_predictions,
            }) => {
                let decidable = predicted_value - predicted_bars >= terms_req.band.lo
                    && predicted_value + predicted_bars <= terms_req.band.hi;
                if decidable {
                    let range_used: serde_json::Map<String, serde_json::Value> = range_used
                        .into_iter()
                        .map(|(p, lo, hi)| (p, serde_json::json!([lo, hi])))
                        .collect();
                    let claims_json: Vec<serde_json::Value> = claim_predictions
                        .iter()
                        .map(|c| {
                            serde_json::json!({
                                "outcome": c.outcome, "predicted": c.predicted, "bars": c.bars,
                            })
                        })
                        .collect();
                    let new_plan = serde_json::json!({
                        "moves": moves
                            .iter()
                            .map(|m| serde_json::json!({
                                "sender": m.sender,
                                "param": m.param,
                                "setting": m.setting,
                                "bars": m.bars,
                            }))
                            .collect::<Vec<_>>(),
                        "predicted": { "value": predicted_value, "bars": predicted_bars },
                        "claims": claims_json,
                        "range_used": range_used,
                        "path": path,
                    });
                    let _ =
                        wish_book::record_wish(client, wish_id, terms, Some(&new_plan), "serving")
                            .await;
                    let _ = wish_book::append_wish_event(client, wish_id, "replanned", None).await;
                    let _ = wish_book::append_wish_event(
                        client,
                        wish_id,
                        "walk_closed",
                        Some(&serde_json::json!({
                            "outcome": "replanned", "probes": journal.len(),
                        })),
                    )
                    .await;
                    info!(
                        "STEER GET: walk closed decidable for {wish_id} after {} probes",
                        journal.len()
                    );
                    return RewalkOutcome {
                        status: "serving".to_string(),
                        plan: Some(new_plan),
                        hint: None,
                        walk: walk_view(),
                    };
                }
                // planned but bars too wide: keep remeasuring below.
            }
            Ok(planner::PlanDecision::Refused { reason, detail }) => {
                // No crossing in the legal range — a substrate finding;
                // the walk just re-measured these curves, they are the
                // freshest knowledge in the atlas. Release, do not mark.
                return release_wish(
                    client,
                    wish_id,
                    plan_json,
                    &format!("no keepable setting in range - {reason}: {detail}"),
                    opened_now,
                )
                .await;
            }
            Err(door) => {
                info!("STEER GET: re-plan refused at the door for {wish_id}: {door}");
            }
        }
    }

    // The next level: one per refresh, pure function of the evidence —
    // the same level repeats until its point lands.
    let hint = wish_book::next_hint(
        held, miss_shift, &journal, band_lo_s, band_hi_s, range_lo, range_hi, slope, aim_s,
    )
    .or_else(|| {
        journal.last().map(|p| wish_book::WalkHint {
            level: p.level,
            phase: "refine",
        })
    });
    RewalkOutcome {
        status: "missed".to_string(),
        plan: plan_json.cloned(),
        hint: hint
            .map(|h| serde_json::json!({ "param": param, "level": h.level, "phase": h.phase })),
        walk: walk_view(),
    }
}

/// The wish's read door: the tender's pulse hits this. Serves the book,
/// runs the judge over fresh hold readings, and re-plans when fresh probe
/// evidence has arrived since a miss. The call never triggers world-touching
/// work — it only judges what already landed.
/// POST /steer/plan, type 'seek' — the commissioned walk's door.
/// Validate (mirroring the two doors before it), pick the one serving
/// tender, and ask the one honest question: can the map read the
/// answer already? A readable FIND-BEST refuses WITH the reading
/// inside the refusal — the refusal is the answer. Anything else
/// admits the seek and records it for the serving tender's pulse.
async fn steer_plan_seek(
    state: Arc<AppState>,
    raw: serde_json::Value,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let wish_id = raw
        .get("wish_id")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let body_raw = raw.get("seek").cloned().unwrap_or(serde_json::Value::Null);

    let body = match seek_plan::validate(&body_raw) {
        Ok(b) => b,
        Err(reason) => {
            info!("STEER /steer/plan (seek): refused at the door - {reason}");
            if let (Some(w), Ok(client)) = (&wish_id, state.connect_archive_ensured().await) {
                let _ = wish_book::record_wish(&client, w, &raw, None, "refused").await;
                let _ = wish_book::append_wish_event(
                    &client,
                    w,
                    "refused",
                    Some(&serde_json::json!({ "reason": reason })),
                )
                .await;
            }
            return Ok(Json(serde_json::json!({
                "status": "refused", "wish_id": wish_id,
                "reason": "malformed_seek", "detail": reason,
            })));
        }
    };

    let entries = state.curves.read().await.snapshot();

    // The wish names its walking tender (the collision cure,
    // 2026-10-23): dial names repeat across tenders, so the old global
    // holder-lookup could never answer for a shared name — the named
    // dial-set IS the answer. The controller's acceptance door stands
    // behind this: a named tender that is not alive refuses there.
    let sender = body.tender.clone();

    // The map-read: find_best with a resolvable outcome only. An
    // unresolvable outcome admits the seek — the walk will learn what
    // the map never measured.
    let map_read = if body.form == seek_plan::FIND_BEST {
        match &body.criterion {
            Some((outcome, _)) => match planner::resolve_outcome(&entries, outcome) {
                Ok((receiver, channel)) => {
                    seek_plan::read_off_map(&entries, &body, &receiver, &channel)
                }
                Err(_) => None,
            },
            None => None,
        }
    } else {
        None
    };

    if let Some(read) = map_read {
        info!("STEER /steer/plan (seek): refused - the map reads it");
        if let (Some(w), Ok(client)) = (&wish_id, state.connect_archive_ensured().await) {
            let _ = wish_book::record_wish(&client, w, &raw, None, "refused").await;
            let _ = wish_book::append_wish_event(
                &client,
                w,
                "refused",
                Some(&serde_json::json!({
                    "reason": "map_reads_it", "detail": read,
                })),
            )
            .await;
        }
        return Ok(Json(serde_json::json!({
            "status": "refused", "wish_id": wish_id,
            "reason": "map_reads_it", "detail": read,
        })));
    }

    info!("STEER /steer/plan (seek): planned for tender {sender}");
    let plan_json = serde_json::json!({
        "type": "seek", "sender": sender, "seek": body_raw,
    });
    if let (Some(w), Ok(client)) = (&wish_id, state.connect_archive_ensured().await) {
        let terms = serde_json::json!({
            "type": "seek",
            "group_id": raw.get("group_id").cloned()
                .unwrap_or(serde_json::Value::Null),
            "seek": body_raw,
        });
        let _ = wish_book::record_wish(&client, w, &terms, Some(&plan_json), "planned").await;
        let _ = wish_book::append_wish_event(
            &client,
            w,
            "planned",
            Some(&serde_json::json!({ "sender": sender })),
        )
        .await;
    }
    Ok(Json(serde_json::json!({
        "status": "planned", "wish_id": wish_id, "sender": sender,
    })))
}

/// The walk's guards (§XIX spillover, pre-step prevention): for every
/// region dial of a served seek, the claims of other live wishes that
/// MEASURED coupling connects to this tender's dial. Each guard states
/// the standing band, the reading now (the judge's own source — the
/// receiver's recent observations), the standing plan's error bar, and
/// the measured curve (level, shift pairs) from this dial to that
/// reading. The walk avoids the settings that would push the band out;
/// unmeasured ground publishes no guard — detection still covers it,
/// and the ground gets measured next. Computed fresh on every page
/// serve, never stored.
async fn build_seek_guards(
    state: &Arc<AppState>,
    client: &tokio_postgres::Client,
    row: &wish_book::WishRow,
) -> Vec<serde_json::Value> {
    let Some(sender) = row
        .plan
        .as_ref()
        .and_then(|p| p.get("sender"))
        .and_then(|s| s.as_str())
        .map(str::to_string)
    else {
        return Vec::new();
    };
    let body = row
        .plan
        .as_ref()
        .and_then(|p| p.get("seek").cloned())
        .or_else(|| row.terms.get("seek").cloned())
        .unwrap_or(serde_json::Value::Null);
    let Some(region) = body.get("region").and_then(|r| r.as_object()) else {
        return Vec::new();
    };
    let Ok(standing) = positions::positions_terms(client, &row.wish_id).await else {
        return Vec::new();
    };
    if standing.is_empty() {
        return Vec::new();
    }
    let entries = state.curves.read().await.snapshot();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let mut guards: Vec<serde_json::Value> = Vec::new();
    for (param, _spec) in region {
        for c in &standing {
            let Ok((receiver, channel)) = planner::resolve_outcome(&entries, &c.outcome) else {
                continue;
            };
            let Some(curve) = entries.iter().find(|e| {
                e.sender_id == sender
                    && e.param == *param
                    && e.receiver_id == receiver
                    && e.channel == channel
            }) else {
                continue; // no measured coupling: no guard, honest
            };
            if curve.state.points.len() < 2 {
                continue;
            }
            // the reading now: the judge's own source
            let reading_now = state
                .reader
                .read_receiver_observations_for(
                    &receiver,
                    now - wish_book::JUDGE_LOOKBACK_SECS,
                    now,
                )
                .await
                .ok()
                .and_then(|by_ch| by_ch.get(channel.as_str()).cloned())
                .and_then(|series| {
                    if series.is_empty() {
                        None
                    } else {
                        Some(trial_reader::median(&series))
                    }
                });
            let Some(reading_now) = reading_now else {
                continue; // no live reading to protect from: detection covers
            };
            guards.push(serde_json::json!({
                "param": param,
                "outcome": c.outcome,
                "lo": c.lo,
                "hi": c.hi,
                "margin": c.bars.unwrap_or(0.0),
                "now": reading_now,
                "held_by": c.wish_id,
                "curve": curve.state.points.iter()
                    .map(|(l, s, _b)| serde_json::json!([l, s]))
                    .collect::<Vec<_>>(),
            }));
        }
    }
    if !guards.is_empty() {
        info!(
            "SEEK page {wish_id}: {} guard(s) published - the walk avoids the measured breakers",
            guards.len(),
            wish_id = row.wish_id
        );
    }
    guards
}

/// The broken-promise streak (ruled 2026-10-31 midnight, the (a)+(c)
/// mixture): consecutive `missed` events whose judged median sits
/// outside the served plan's OWN confidence — the map convicted by
/// its own ruler, not by the wish's band. Room 16's receipt: predicted
/// 0.808 with bars 0.012, delivered 0.879 — eight times the promised
/// error. The plan may have been replanned between misses; each miss
/// is tried against the current promise (under persistent drift every
/// promise breaks alike — the count is the honest reading).
fn promise_streak(events: &[wish_book::WalkEventRow], plan: Option<&serde_json::Value>) -> usize {
    let Some(plan) = plan else { return 0 };
    let Some(claim) = plan
        .get("claims")
        .and_then(|c| c.as_array())
        .and_then(|a| a.first())
    else {
        return 0;
    };
    let (Some(predicted), Some(bars)) = (
        claim.get("predicted").and_then(|p| p.as_f64()),
        claim.get("bars").and_then(|b| b.as_f64()),
    ) else {
        return 0;
    };
    if bars <= 0.0 {
        return 0;
    }
    // Evidence, not labels: the conviction is the judged MEDIAN versus
    // the promise — the judge interleaves `missed`, `undecidable` and
    // `replanned` (room 16: 109/48/116), so the streak counts judged
    // events of ANY kind whose median broke the promise, skips events
    // that carry no median (replans are not evidence of promise-
    // keeping), and breaks only on a covered median: the world agreed
    // with the map, conviction over.
    let mut streak = 0;
    for e in events.iter().rev() {
        let median = e
            .detail
            .as_ref()
            .and_then(|d| d.get("judged"))
            .and_then(|j| j.as_array())
            .and_then(|a| a.first())
            .and_then(|j| j.get("median"))
            .and_then(|m| m.as_f64());
        match median {
            Some(m) if (m - predicted).abs() > bars => streak += 1,
            Some(_) => break,
            None => continue,
        }
    }
    streak
}

/// Consecutive broken promises that arm the aimed remeasure regardless
/// of fresh evidence (the treadmill breaker). Streak fires before the
/// wallet concludes at the default budget 5 — the look gets its turn.
const PROMISE_STREAK: usize = 3;

/// The streak's own arming edge: PROMISE_STREAK in a row convicts the
/// map. Pure on purpose — the DB pulls (list_wish_events, row.plan)
/// live at the steer_plan_get call site; the edge lives here where a
/// test can reach it.
fn promise_broke(streak: usize) -> bool {
    streak >= PROMISE_STREAK
}

/// The remeasure arming: a re-serve only when the map went stale (the
/// curve fingerprint moved off the served one) OR the plan's promises
/// broke PROMISE_STREAK times in row. Pure on purpose, same seam.
fn remeasure_armed(
    fingerprint: &serde_json::Value,
    served_fp: &serde_json::Value,
    streak: usize,
) -> bool {
    fingerprint == served_fp || promise_broke(streak)
}

async fn steer_plan_get(
    State(state): State<Arc<AppState>>,
    Path(wish_id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let client = state.connect_archive_ensured().await.map_err(|e| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": format!("archive DB unavailable: {e}") })),
        )
    })?;
    let row = wish_book::get_wish(&client, &wish_id).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("wish book read failed: {e}") })),
        )
    })?;
    let Some(mut row) = row else {
        return Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": format!("unknown wish: {wish_id}") })),
        ));
    };

    // The seek wish's page: its own grammar, served BEFORE the claims
    // parse — a seek's terms are not a SteerPlanRequest. The worker's
    // pulse reads this page; instruction stays 'seek' until the book
    // releases the wish.
    if row.terms.get("type").and_then(|v| v.as_str()) == Some("seek") {
        let instruction = if row.status == "released" || row.status == "closed" {
            "release"
        } else {
            "seek"
        };
        let body = row
            .plan
            .as_ref()
            .and_then(|p| p.get("seek").cloned())
            .or_else(|| row.terms.get("seek").cloned())
            .unwrap_or(serde_json::Value::Null);
        let guards = build_seek_guards(&state, &client, &row).await;
        return Ok(Json(serde_json::json!({
            "wish_id": wish_id,
            "type": "seek",
            "instruction": instruction,
            "status": row.status,
            "seek": body,
            "guards": guards,
        })));
    }

    let entries = state.curves.read().await.snapshot();
    let group = row
        .terms
        .get("group_id")
        .and_then(|g| g.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| wirkwit_store::DEFAULT_GROUP.to_string());
    let graph = state.wirkwits.read().await.get(&group).cloned();
    let terms_req: planner::SteerPlanRequest =
        serde_json::from_value(row.terms.clone()).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": format!("stored terms unreadable: {e}") })),
            )
        })?;
    let outcome_pair = planner::resolve_outcome(&entries, &terms_req.outcome).ok();

    let mut status = row.status.clone();
    let mut verdict_detail: Option<serde_json::Value> = None;

    // ─── Judge: bars vs band over fresh hold readings ───────────────
    // Suspended while a walk is active (status "missed"): probe pushes
    // move the dial, and the judge cannot tell readings taken at a test
    // level from readings at the held one — a probe landing in band
    // would stamp "landed" at a setting that still misses. The walk's
    // own rule (a decidable re-plan) is the only verdict then.
    // "landed" is judged too: a standing wish holds UNTIL drift breaks
    // it. A landed wish that is never re-read can never miss — the
    // gavel, the walk, and the re-plan would be unreachable from the
    // one state a successful hold lives in (found live Sep 20, flight
    // 7: 6x drift, 60 minutes, landed throughout).
    if matches!(
        status.as_str(),
        "planned" | "serving" | "undecidable" | "landed"
    ) && row.plan.is_some()
    {
        // The wish's readings, in gavel order: claims (the aims), then
        // terms (the price - a term broken is a miss with the same
        // standing). The gavel judges per reading; the wish's verdict
        // is the conjunction: any miss dooms it, landed only when all
        // land, undecidable while any reading sits under its own blur.
        let judged: Vec<(&str, &planner::Band, bool)> = if terms_req.claims.is_empty() {
            vec![(terms_req.outcome.as_str(), &terms_req.band, false)]
        } else {
            terms_req
                .claims
                .iter()
                .map(|c| (c.outcome.as_str(), &c.band, false))
                .chain(
                    terms_req
                        .terms
                        .iter()
                        .map(|t| (t.outcome.as_str(), &t.band, true)),
                )
                .collect()
        };
        let clock = {
            let mut clock = 0.0f64;
            for event in ["landed", "missed", "undecidable", "replanned", "corrected"] {
                if let Ok(Some(t)) = wish_book::last_event_tsz(&client, &wish_id, event).await {
                    clock = clock.max(t);
                }
            }
            clock
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let since = if clock > 0.0 {
            // The horizon cap: judge the living window, never a history
            // a transient poisoned. The settle slide after a re-serve
            // (found live Sep 29: 1.10 → 0.77 → 0.91 in one hold) sits
            // in since-last-event forever, inflating σ until every
            // recompute reads undecidable — and the clock, which only
            // advances on verdict CHANGES, never moves past it. The same
            // cap lets a landed wish notice drift: a since-landing
            // window dilutes the drift into invisibility, the last 90
            // seconds report it straight.
            clock.max(now - wish_book::JUDGE_LOOKBACK_SECS)
        } else {
            now - wish_book::JUDGE_LOOKBACK_SECS
        };
        // The judge reads by uuid, not by room: the wish names no
        // group, and the readings live wherever they were banked.
        let mut judged_lines: Vec<serde_json::Value> = Vec::new();
        let mut receipts: Vec<(String, String, String, f64, f64)> = Vec::new();
        for (name, band, is_term) in &judged {
            let Some((receiver, channel)) = planner::resolve_outcome(&entries, name).ok() else {
                continue;
            };
            // The judge's read: only readings the receiver published
            // while TENDING (hold phase - it parks under its
            // assignment). The ambient walk stream publishes under the
            // sender's phase names and never counts: no assignment, no
            // verdict (the acceptance spec, 2026-10-21).
            let Ok(by_ch) = state
                .reader
                .read_tended_observations_for(&receiver, since, now)
                .await
            else {
                continue;
            };
            let Some(series) = by_ch.get(channel.as_str()) else {
                continue;
            };
            let Some(bar) = wish_book::reading_bar(series) else {
                continue;
            };
            let m = trial_reader::median(series);
            let v = wish_book::band_verdict(m, bar, band.lo, band.hi, band.target);
            receipts.push((name.to_string(), receiver.clone(), channel.clone(), m, bar));
            // The same window prices the derived wander floor (tier 2):
            // what the reading actually did at hold, banked per channel
            // and persisted when the rolling median moves.
            if let Some(window_p95) = wish_book::series_wander_p95(series) {
                if let Some((median_p95, windows)) =
                    state.bank_wander(&receiver, &channel, window_p95).await
                {
                    let _ = wish_book::bank_outcome_wander(
                        &client,
                        wirkwit_store::DEFAULT_GROUP,
                        &receiver,
                        &channel,
                        median_p95,
                        windows,
                    )
                    .await;
                }
            }
            judged_lines.push(serde_json::json!({
                "reading": name,
                "kind": if *is_term { "term" } else { "claim" },
                "verdict": v,
                "median": m,
                "bar": bar,
                "n": series.len(),
            }));
        }
        if !judged_lines.is_empty() {
            let verdicts: Vec<&str> = judged_lines
                .iter()
                .map(|l| l["verdict"].as_str().unwrap_or("undecidable"))
                .collect();
            let v: &'static str = if verdicts.contains(&"missed") {
                "missed"
            } else if verdicts.iter().all(|&x| x == "landed") {
                "landed"
            } else {
                "undecidable"
            };
            if v != status {
                let detail = serde_json::json!({
                    "judged": judged_lines,
                    "n": judged_lines.len(),
                });
                let _ = wish_book::set_wish_status(&client, &wish_id, v).await;
                let _ = wish_book::append_wish_event(&client, &wish_id, v, Some(&detail)).await;
                status = v.to_string();
                verdict_detail = Some(detail);
                // ─── Hold-receipt: the serve's own evidence banks ─────
                // While this wish held its dial, the receiver was parked
                // by wish-role and the sender held (no probe of its own):
                // a decided stamp's settled median at the held setting is
                // the cleanest measurement the stack ever takes. Bank it
                // into the curve the plan rode, so the next re-walk
                // re-compiles from what the serve actually taught, not
                // from the chord the declare guessed on. Decided stamps
                // only (an undecidable window is still blur), single-move
                // plans only (multi-dial receipts are a later rung), and
                // only curves that already exist — a receipt refines a
                // measured path, it never invents one.
                if let (true, Some(plan)) = ((v == "missed" || v == "landed"), row.plan.as_ref()) {
                    let moves = plan["moves"].as_array().cloned().unwrap_or_default();
                    if moves.len() == 1 {
                        let dial_sender = moves[0]["sender"].as_str().map(str::to_string);
                        let dial_param = moves[0]["param"].as_str().map(str::to_string);
                        let setting = moves[0]["setting"].as_f64();
                        if let (Some(dial_sender), Some(dial_param), Some(setting)) =
                            (dial_sender, dial_param, setting)
                        {
                            let mut candidates: Vec<(String, String, f64, f64)> = Vec::new();
                            for (_name, receiver, channel, median, bar) in &receipts {
                                if let Some((neutral, _)) =
                                    state.anchor_for(receiver, channel).await
                                {
                                    candidates.push((
                                        receiver.clone(),
                                        channel.clone(),
                                        median - neutral,
                                        *bar,
                                    ));
                                }
                            }
                            let mut to_bank: Vec<(String, String, f64, f64, f64)> = Vec::new();
                            {
                                let curves = state.curves.read().await;
                                for (receiver, channel, shift, bar) in &candidates {
                                    if let Some(curve) = curves.get_curve(
                                        &dial_sender,
                                        receiver,
                                        &dial_param,
                                        channel,
                                    ) {
                                        to_bank.push((
                                            receiver.clone(),
                                            channel.clone(),
                                            *shift,
                                            *bar,
                                            curve.provenance_fraction(),
                                        ));
                                    }
                                }
                            }
                            if !to_bank.is_empty() {
                                {
                                    let mut curves = state.curves.write().await;
                                    for (receiver, channel, shift, _bar, thr) in &to_bank {
                                        curves.add_point(
                                            &dial_sender,
                                            receiver,
                                            &dial_param,
                                            channel,
                                            setting,
                                            *shift,
                                            *thr,
                                        );
                                    }
                                }
                                if let Ok(arch) = state.reader.connect_archive().await {
                                    for (receiver, channel, shift, bar, thr) in &to_bank {
                                        curve_store::persist_point(
                                            &arch,
                                            &group,
                                            &dial_sender,
                                            receiver,
                                            &dial_param,
                                            channel,
                                            setting,
                                            *shift,
                                            *bar,
                                            *thr,
                                            None,
                                        )
                                        .await;
                                    }
                                }
                                info!(
                                    "JUDGE {wish_id}: hold-receipt banked {} point(s), dial {}:{} @ {}",
                                    to_bank.len(), dial_sender, dial_param, setting
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    // ─── The walk: a miss opens a bracket search for the new doorstep ─
    // Single-claim machinery for now: a multi-claim wish's miss stamps
    // and the holder corrects - the stack's walk rung follows.
    let mut probe_hint: Option<serde_json::Value> = None;
    let mut walk_state: Option<serde_json::Value> = None;
    if status == "missed" && terms_req.claims.is_empty() {
        // The walk speaks movement units; the wish band is absolute.
        // The outcome's banked neutral is the one translation.
        let walk_anchor: Option<f64> = match outcome_pair.as_ref() {
            Some((receiver, channel)) => state
                .anchor_for(receiver, channel)
                .await
                .map(|(neutral, _bar)| neutral),
            None => None,
        };
        // One walker per wish: concurrent page readers (controller poll,
        // owner glance, watcher) each used to drive their own step -
        // double journals, double releases. Whoever holds the wish's
        // slot walks; the others observe the page as it stands.
        let walker_slot_free = state.walks_in_flight.lock().await.insert(wish_id.clone());
        let out = if walker_slot_free {
            let out = rewalk(
                &client,
                &state.reader,
                &entries,
                graph.as_ref(),
                &wish_id,
                row.plan.as_ref(),
                &row.terms,
                &terms_req,
                outcome_pair.as_ref(),
                &group,
                walk_anchor,
            )
            .await;
            state.walks_in_flight.lock().await.remove(&wish_id);
            out
        } else {
            RewalkOutcome {
                status: status.clone(),
                plan: None,
                hint: None,
                walk: None,
            }
        };
        status = out.status.clone();
        if out.plan.is_some() {
            row.plan = out.plan.clone();
        }
        probe_hint = out.hint;
        walk_state = out.walk;
    } else if status == "missed" && !terms_req.claims.is_empty() {
        // ─── The claims-grammar re-walk: remeasure, then re-serve ─────
        // A miss suspends the judge and opens a remeasure phase: the
        // sender keeps probing, and the registry drinks fresh points.
        // When the curves the plan rode have actually moved (the curve
        // fingerprint differs from the served plan's), the joint compile
        // runs again on the refreshed map — and the re-served plan sends
        // the sender back to the dial (the worker already follows
        // re-plans: it re-reads the setting and re-holds). No fresh
        // evidence, no re-serve — the same plan served twice teaches
        // nothing. (Found live Sep 28: the corridor wish 5233dff0
        // planned on the TRUE lever, missed on the pre-move stamp, and
        // spun in remeasure — this branch did not exist.)
        let fingerprint = planner::curve_fingerprint(&entries, &terms_req.claims, &terms_req.terms);
        let served_fp = row
            .plan
            .as_ref()
            .and_then(|p| p.get("curve_fp"))
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        // The broken-promise streak (the ruled treadmill breaker): when
        // the plan's own confidence failed to cover the delivered
        // reading PROMISE_STREAK times in a row, the aimed remeasure
        // speaks regardless of fresh evidence — fresh points on a
        // convicted map teach nothing until it is re-measured.
        let streak = promise_streak(
            &wish_book::list_wish_events(&client, &wish_id, 0.0)
                .await
                .unwrap_or_default(),
            row.plan.as_ref(),
        );
        if remeasure_armed(&fingerprint, &served_fp, streak) {
            if promise_broke(streak) {
                info!(
                    "REWALK {wish_id}: the promises broke {streak} times in a row — \
                     the map is convicted by its own ruler; measuring"
                );
            }
            // The stall speaks: name the next level to re-measure on the
            // plan's own curve — the aimed remeasure. The worker arms its
            // probe override from this hint (one level per refresh), the
            // walk pins its push blocks there, fresh points land on the
            // plan's curve, the fingerprint moves, the re-serve fires.
            // The grid is the curve's own measured levels, revisited
            // round-robin: refresh what the plan rode, in order. Found
            // live 2026-10-22: three walks, three remeasure instructions,
            // zero aimed probes — the hint was never spoken for claims
            // wishes (the chain grammar speaks; this branch did not).
            let mut hint: Option<(String, f64)> = None;
            if let Some(plan) = row.plan.as_ref() {
                if let Some(mv) = plan
                    .get("moves")
                    .and_then(|m| m.as_array())
                    .and_then(|a| a.first())
                {
                    let param = mv
                        .get("param")
                        .and_then(|p| p.as_str())
                        .map(|s| s.to_string());
                    let sender = mv
                        .get("sender")
                        .and_then(|p| p.as_str())
                        .map(|s| s.to_string());
                    if let (Some(param), Some(sender), Some(claim)) =
                        (param, sender, terms_req.claims.first())
                    {
                        if let Ok((receiver, channel)) =
                            planner::resolve_outcome(&entries, &claim.outcome)
                        {
                            if let Some(entry) = entries.iter().find(|e| {
                                e.sender_id == sender
                                    && e.receiver_id == receiver
                                    && e.channel == channel
                                    && e.param == param
                            }) {
                                let mut levels: Vec<f64> =
                                    entry.state.points.iter().map(|(l, _, _)| *l).collect();
                                levels.sort_by(|a, b| {
                                    a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal)
                                });
                                levels.dedup_by(|a, b| (*a - *b).abs() < 1e-9);
                                if !levels.is_empty() {
                                    let walked =
                                        wish_book::list_wish_events(&client, &wish_id, 0.0)
                                            .await
                                            .unwrap_or_default()
                                            .iter()
                                            .filter(|e| e.event == "walk_probe")
                                            .count();
                                    let level = levels[walked % levels.len()];
                                    hint = Some((param, level));
                                }
                            }
                        }
                    }
                }
            }
            if let Some((param, level)) = hint {
                info!(
                    "REWALK {wish_id}: remeasure hint — {param} at {level} (the plan's own grid, revisited)"
                );
                probe_hint = Some(serde_json::json!({ "param": param, "level": level }));
            }
            walk_state = Some(serde_json::json!({
                "outcome": "remeasuring",
                "detail": "no fresh evidence on the plan's curves since the last serve",
            }));
        } else {
            // Round 10's lesson first: if every claim's settled reading
            // already sits in its band, the honest serve is a hold — a
            // planned move would inject a push transient the judge reads
            // as a miss, while the reading it would settle to is in band
            // all along.
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            let mut hold_predictions: Vec<serde_json::Value> = Vec::new();
            let mut hold_receivers: Vec<String> = Vec::new();
            for c in &terms_req.claims {
                let settled = match planner::resolve_outcome(&entries, &c.outcome) {
                    Ok((receiver, channel)) => {
                        if !hold_receivers.iter().any(|r| r == &receiver) {
                            hold_receivers.push(receiver.clone());
                        }
                        match state
                            .reader
                            .read_receiver_observations_for(
                                &receiver,
                                now - wish_book::JUDGE_LOOKBACK_SECS,
                                now,
                            )
                            .await
                        {
                            Ok(by_ch) => match by_ch.get(channel.as_str()).cloned() {
                                Some(series) => wish_book::reading_bar(&series)
                                    .map(|bar| (trial_reader::median(&series), bar)),
                                None => None,
                            },
                            Err(_) => None,
                        }
                    }
                    Err(_) => None,
                };
                match settled {
                    Some((m, bar))
                        if wish_book::band_verdict(m, bar, c.band.lo, c.band.hi, c.band.target)
                            == "landed" =>
                    {
                        hold_predictions.push(serde_json::json!({
                            "outcome": c.outcome, "value": m, "bars": bar,
                        }));
                    }
                    _ => {
                        hold_predictions.clear();
                        break;
                    }
                }
            }
            if !hold_predictions.is_empty() {
                info!(
                    "REWALK {wish_id}: claims re-walk re-serves a hold - the settled reading already lands"
                );
                let hold_plan = serde_json::json!({
                    "moves": [],
                    "hold": true,
                    "receivers": hold_receivers,
                    "predicted": { "value": hold_predictions[0]["value"] },
                    "claims": hold_predictions,
                    "curve_fp": fingerprint,
                });
                let _ = wish_book::record_wish(
                    &client,
                    &wish_id,
                    &row.terms,
                    Some(&hold_plan),
                    "serving",
                )
                .await;
                let _ = wish_book::append_wish_event(&client, &wish_id, "replanned", None).await;
                row.plan = Some(hold_plan);
                status = "serving".to_string();
                walk_state = Some(serde_json::json!({ "outcome": "replanned", "hold": true }));
            } else {
                let claim_anchors: HashMap<(String, String), f64> = {
                    let mut m = HashMap::new();
                    for c in terms_req.claims.iter().chain(terms_req.terms.iter()) {
                        if let Ok((receiver, channel)) =
                            planner::resolve_outcome(&entries, &c.outcome)
                        {
                            if let Some((neutral, _bar)) =
                                state.anchor_for(&receiver, &channel).await
                            {
                                m.insert((receiver, channel), neutral);
                            }
                        }
                    }
                    m
                };
                let wander = state.wander_consult().await;
                // The positions consult rides the re-walk too (§XIX): every
                // repair move is checked against the standing positions — the plans negotiate by
                // refusing. A repair that would break another held band
                // is refused with numbers; the wish freezes at the
                // boundary and the standing event keeps the record.
                let positions = positions::positions_terms(&client, &wish_id)
                    .await
                    .unwrap_or_default();
                let mut positions_req = terms_req.clone();
                positions_req
                    .terms
                    .extend(positions.iter().map(|rc| rc.as_term()));
                match planner::plan(
                    &entries,
                    graph.as_ref(),
                    &positions_req,
                    None,
                    &claim_anchors,
                    &wander,
                    &HashMap::new(),
                ) {
                    Ok(planner::PlanDecision::Planned {
                        moves,
                        predicted_value,
                        predicted_bars,
                        range_used,
                        path,
                        claim_predictions,
                    }) => {
                        info!(
                            "REWALK {wish_id}: claims re-walk re-served {} move(s) after fresh evidence",
                            moves.len()
                        );
                        let range_used: serde_json::Map<String, serde_json::Value> = range_used
                            .into_iter()
                            .map(|(param, lo, hi)| (param, serde_json::json!([lo, hi])))
                            .collect();
                        let mut new_plan = serde_json::json!({
                            "moves": moves
                                .iter()
                                .map(|m| serde_json::json!({
                                    "sender": m.sender,
                                    "param": m.param,
                                    "setting": m.setting,
                                    "bars": m.bars,
                                }))
                                .collect::<Vec<_>>(),
                            "predicted": { "value": predicted_value, "bars": predicted_bars },
                            "claims": claim_predictions
                                .iter()
                                .map(|c| serde_json::json!({
                                    "outcome": c.outcome, "predicted": c.predicted, "bars": c.bars,
                                }))
                                .collect::<Vec<_>>(),
                            "range_used": range_used,
                            "path": path,
                        });
                        new_plan["curve_fp"] = fingerprint.clone();
                        let _ = wish_book::record_wish(
                            &client,
                            &wish_id,
                            &row.terms,
                            Some(&new_plan),
                            "serving",
                        )
                        .await;
                        let _ = wish_book::append_wish_event(
                            &client,
                            &wish_id,
                            "replanned",
                            Some(&serde_json::json!({ "moves": moves.len() })),
                        )
                        .await;
                        row.plan = Some(new_plan);
                        status = "serving".to_string();
                        walk_state = Some(serde_json::json!({ "outcome": "replanned" }));
                    }
                    Ok(planner::PlanDecision::Refused { reason, detail }) => {
                        // Fresh evidence, and the compile still says no:
                        // the refusal is named, the evidence is consumed,
                        // and the wish stays in remeasure until the map
                        // moves again. A positions-attributed refusal (§XIX)
                        // becomes position_conflict with the complete repair
                        // instruction, and the standing event keeps the
                        // record while the wish sits refused at the
                        // boundary — the freeze, with numbers standing.
                        let (reason, detail) = match positions::owns_outcome(&positions, &detail) {
                            Some(rc) => {
                                let (text, _payload) = positions::repair_instruction(rc, &detail);
                                ("position_conflict".to_string(), text)
                            }
                            None => (reason, detail),
                        };
                        info!(
                            "REWALK {wish_id}: re-compile refused ({reason}) - staying in remeasure"
                        );
                        if let Some(plan) = row.plan.as_mut() {
                            plan["curve_fp"] = fingerprint.clone();
                        }
                        positions::standing_refusal(&client, &wish_id, &reason, &detail).await;
                        walk_state = Some(serde_json::json!({
                            "outcome": "refused",
                            "reason": reason,
                            "detail": detail,
                        }));
                    }
                    Err(door) => {
                        walk_state = Some(serde_json::json!({
                            "outcome": "refused",
                            "reason": "door",
                            "detail": door,
                        }));
                    }
                }
            }
        }
    }

    // The page's event tail — the controller's lazy fold-in reads this.
    let events_tail: Vec<serde_json::Value> = wish_book::list_wish_events(&client, &wish_id, 0.0)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|e| {
            serde_json::json!({
                "tsz": e.tsz, "event": e.event, "detail": e.detail,
            })
        })
        .collect();

    Ok(Json(serde_json::json!({
        "wish_id": wish_id,
        "status": status,
        "instruction": wish_book::instruction_for(&status),
        "plan": row.plan,
        "verdict": verdict_detail,
        "probe": probe_hint,
        "walk": walk_state,
        "events": events_tail,
    })))
}

/// GET /positions — the derived positions view (§XIX): what every live wish
/// holds, computed fresh from the book's plan journals on every read,
/// never stored, nothing to go stale. Three row kinds and no more —
/// held (a hold wish's dial, level and bands), measuring (a seek's
/// walked window), orphaned (a live wish whose serving tender no
/// longer appears in the map: history — hints speak, promises never,
/// until re-measured). Wishers get outcomes, never settings;
/// observers may see the machinery.
async fn positions_view_handler(
    State(state): State<Arc<AppState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let client = state.connect_archive_ensured().await.map_err(|e| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": format!("archive DB unavailable: {e}") })),
        )
    })?;
    let entries = state.curves.read().await.snapshot();
    let live: Vec<String> = entries
        .iter()
        .map(|e| e.sender_id.clone())
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    let rows = positions::positions_view(&client, &live)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": format!("positions view failed: {e}") })),
            )
        })?;
    Ok(Json(serde_json::json!({ "positions": rows })))
}

/// Discovery — the tender's per-beat ask: any open wish naming me?
/// Replaces the assignment row: nothing is ever delivered to a dead
/// address, because nothing is delivered at all — the living hand asks.
async fn steer_for(
    State(state): State<Arc<AppState>>,
    Path(uuid): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let client = state.connect_archive_ensured().await.map_err(|e| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": format!("archive DB unavailable: {e}") })),
        )
    })?;
    let found = wish_book::wish_for(&client, &uuid).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("wish discovery failed: {e}") })),
        )
    })?;
    let body = match found {
        Some((wish_id, role)) => serde_json::json!({ "wish_id": wish_id, "role": role }),
        None => serde_json::json!({ "wish_id": null }),
    };
    Ok(Json(body))
}

/// DELETE /steer/plan/{wish_id} - the holder purges the wish: the
/// book's half of forgetting (events first, then the card). The
/// registry side is the controller's delete.
async fn steer_plan_delete(
    State(state): State<Arc<AppState>>,
    Path(wish_id): Path<String>,
) -> Json<serde_json::Value> {
    let client = match state.connect_archive_ensured().await {
        Ok(c) => c,
        Err(e) => {
            return Json(serde_json::json!({
                "error": format!("archive DB unavailable: {e}")
            }))
        }
    };
    let _ = client
        .execute("DELETE FROM wish_events WHERE wish_id = $1", &[&wish_id])
        .await;
    let gone = client
        .execute("DELETE FROM wishes WHERE wish_id = $1", &[&wish_id])
        .await
        .unwrap_or(0);
    info!(
        "STEER /steer/plan/{wish_id}: purged (card removed: {})",
        gone > 0
    );
    Json(serde_json::json!({ "wish_id": wish_id, "purged": gone > 0 }))
}

/// Owner close, from the book's side: the registry stamped 'closed' and
/// now the book must stop offering the wish to hands. Idempotent — a
/// second close for an already-released wish is a no-op, not a dup event.
async fn steer_close(
    State(state): State<Arc<AppState>>,
    Path(wish_id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let client = state.connect_archive_ensured().await.map_err(|e| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": format!("archive DB unavailable: {e}") })),
        )
    })?;
    let row = wish_book::get_wish(&client, &wish_id).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("wish book read failed: {e}") })),
        )
    })?;
    let Some(row) = row else {
        return Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": format!("unknown wish: {wish_id}") })),
        ));
    };
    if row.status != "released" {
        wish_book::set_wish_status(&client, &wish_id, "released")
            .await
            .map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "error": format!("wish release failed: {e}") })),
                )
            })?;
        wish_book::append_wish_event(&client, &wish_id, "released", None)
            .await
            .map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "error": format!("wish event failed: {e}") })),
                )
            })?;
    }
    Ok(Json(
        serde_json::json!({ "wish_id": wish_id, "status": "released" }),
    ))
}

// ─── Graph Building ─────────────────────────────────────────────────

async fn build_graph_inner(
    reader: &TrialReader,
    confidence: f64,
) -> Result<CausalGraph, Box<dyn std::error::Error + Send + Sync>> {
    let detector = CfarDetector::new(confidence);

    let systemtenders = reader.list_systemtenders().await?;
    info!("Found {} systemtenders", systemtenders.len());

    // Load probe trials for all systemtenders
    let mut all_trials: std::collections::HashMap<String, trial_reader::ProbeTrials> =
        std::collections::HashMap::new();

    for systemtender_id in &systemtenders {
        match reader.read_probe_trials(systemtender_id).await {
            Ok(probe) => {
                info!(
                    "Systemtender {}: {} push, {} pause, {} hold_calib, {} receiver_hold",
                    systemtender_id,
                    probe.push_trials.len(),
                    probe.pause_trials.len(),
                    probe.hold_calib_trials.len(),
                    probe.receiver_hold_trials.len()
                );
                all_trials.insert(systemtender_id.clone(), probe);
            }
            Err(e) => {
                info!(
                    "Skipping systemtender {} (read error: {})",
                    systemtender_id, e
                );
            }
        }
    }

    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    let mut pairs_evaluated = 0usize;

    for sender_id in &systemtenders {
        for receiver_id in &systemtenders {
            if sender_id == receiver_id {
                continue;
            }

            let sender = match all_trials.get(sender_id) {
                Some(s) => s,
                None => continue,
            };
            let receiver = match all_trials.get(receiver_id) {
                Some(r) => r,
                None => continue,
            };

            // Skip if sender never probed
            if sender.push_trials.is_empty() {
                continue;
            }

            pairs_evaluated += 1;

            let detections = detector.detect(sender, receiver);

            for d in &detections {
                if d.detected {
                    let edge = characterizer::characterize(d, sender);
                    edges.push(edge);
                }
            }

            // Also store non-detected edges for completeness
            for d in &detections {
                if !d.detected {
                    let edge = characterizer::characterize(d, sender);
                    edges.push(edge);
                }
            }
        }
    }

    // Build nodes
    for systemtender_id in &systemtenders {
        nodes.push(CausalNode {
            id: systemtender_id.clone(),
            label: systemtender_id.clone(),
            objectives: Vec::new(),
            observations: Vec::new(),
        });
    }

    let edges_detected = edges.iter().filter(|e| e.detected).count();

    let graph = CausalGraph {
        nodes,
        edges,
        curves: Vec::new(),
        built_at: chrono::Utc::now().to_rfc3339(),
        detector: detector.name().to_string(),
        detector_params: detector.params(),
        systemtenders_scanned: systemtenders.len(),
        pairs_evaluated,
        edges_detected,
    };

    Ok(graph)
}

// ─── Main ───────────────────────────────────────────────────────────

// ─── Real-Time Per-Pair Detection ───────────────────────────────────
//
// Reads trials for one sender/receiver pair, runs CFAR, returns result
// immediately. Does NOT touch the graph cache. This is the real-time
// endpoint the observer dashboard calls for "are they coupled right now?"

async fn detect_pair(
    State(state): State<Arc<AppState>>,
    axum::extract::Path((sender_id, receiver_id)): axum::extract::Path<(String, String)>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let confidence = std::env::var("GODON_DETECTION_CONFIDENCE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.95);

    let detector = CfarDetector::new(confidence);

    let sender = state
        .reader
        .read_probe_trials(&sender_id)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": format!("failed to read sender trials: {}", e)
                })),
            )
        })?;

    let receiver = state
        .reader
        .read_probe_trials(&receiver_id)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": format!("failed to read receiver trials: {}", e)
                })),
            )
        })?;

    if sender.push_trials.is_empty() {
        return Ok(Json(serde_json::json!({
            "detected": false,
            "reason": "no push trials from sender",
            "method": "cfar_block_step",
            "sender_id": sender_id,
            "receiver_id": receiver_id,
        })));
    }

    let detections = detector.detect(&sender, &receiver);

    let any_detected = detections.iter().any(|d| d.detected);

    Ok(Json(serde_json::json!({
        "detected": any_detected,
        "method": "cfar_block_step",
        "sender_id": sender_id,
        "receiver_id": receiver_id,
        "push_trials": sender.push_trials.len(),
        "pause_trials": sender.pause_trials.len(),
        "receiver_hold_trials": receiver.receiver_hold_trials.len(),
        "per_objective": detections,
    })))
}

// ─── Real-Time Per-Edge Characterization ────────────────────────────
//
// Measures a receiver's objective_0 shift between the push and pause windows
// of a single probe, records (probe_level, shift) into the per-edge response
// curve, and reports the curve's convergence delta.

#[derive(serde::Deserialize)]
struct ProbeResultRequest {
    group_id: String,
    sender_id: String,
    probe_param: String,
    probe_level: f64,
    push_start: String,
    pause_end: String,
    convergence_fraction: f64,
    /// Declared parameter range (upper - lower) from the systemtender.
    /// Scales gap ignorance; absent → observed level span.
    param_range: Option<f64>,
    /// The fenced walk's anchor (rung 5): present = this probe is a
    /// ambience trial, banked as local ground at the resting spot causal
    /// keys from its own standing-params read, pinned here.
    ambience_anchor: Option<f64>,
    /// The re-measure generation the duty page named for this walk.
    #[serde(default)]
    ambience_epoch: Option<u64>,
    /// Successor adoption (rung 8, designs/2026-10-11 XX): EXPLICIT
    /// and default-off. Only a bank that declares the takeover
    /// re-parents orphaned local ground on this dial. Nothing sets it
    /// today — the declaration point arrives with the first real
    /// takeover.
    #[serde(default)]
    adopt_orphans: Option<bool>,
}

/// The answer's delta pair: the JSON value (a number when finite,
/// null otherwise) and the state name. "No prior" covers both the
/// first point on a curve (INFINITY from the grid-distance rule)
/// and no curve at all (NAN from the callers) — anything a consumer
/// cannot compare against, it is told by name instead of a number.
fn delta_answer(d: f64) -> (serde_json::Value, &'static str) {
    if d.is_finite() {
        (serde_json::Value::from(d), "finite")
    } else {
        (serde_json::Value::Null, "no_prior")
    }
}

/// Which cut split a probe's window into its push and pause piles.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum CutKind {
    /// The sender's own ledger named the switch: its first pause trial
    /// after its last push trial, both created inside the window.
    Ledger,
    /// No such row — the window's halfway point stood in. A guess:
    /// right only while the two phases took equal time (one slow
    /// trial, a late write, and it lands inside the pause; both piles
    /// read "rest", the shift is a confident 0 — P5's zeros).
    Midpoint,
}

impl CutKind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            CutKind::Ledger => "ledger",
            CutKind::Midpoint => "midpoint",
        }
    }
}

/// The cut between a probe's push window and its pause window. The
/// walk sends only the window's ends; the switch itself is data — the
/// sender creates a trial row at every decision, kind push or pause,
/// so its first pause row after its last push row IS the moment the
/// dial went back to rest. That row is used when it leaves room on
/// both sides; otherwise the midpoint, and the answer names which.
pub(crate) fn resolve_cut(
    push_start: f64,
    pause_end: f64,
    ledger: Option<(f64, f64)>,
) -> (f64, CutKind) {
    let midpoint = (push_start + pause_end) / 2.0;
    match ledger {
        Some((_, first_pause))
            if first_pause.is_finite() && first_pause > push_start && first_pause < pause_end =>
        {
            (first_pause, CutKind::Ledger)
        }
        _ => (midpoint, CutKind::Midpoint),
    }
}

/// Where a cut sits in its window: 0 = at push_start, 1 = at
/// pause_end, 0.5 = the old guess. Rides the answer so a diary can
/// show how far the real switch was from the halfway point.
pub(crate) fn cut_fraction(push_start: f64, pause_end: f64, cut: f64) -> f64 {
    let span = pause_end - push_start;
    if span.is_finite() && span > 0.0 {
        (cut - push_start) / span
    } else {
        0.5
    }
}

/// What the engine saw in a probe's two windows when no receiver had both — the
/// numbers on the refusal line, so a room's log tells "no rows" from "rows in one
/// window" from "rows without usable values" without a debug log level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RefusalCensus {
    pub receivers_push: usize,
    pub receivers_pause: usize,
    pub rows_push: usize,
    pub rows_pause: usize,
    /// receiver/channel pairs skipped because one window was empty
    pub incomplete: usize,
}

/// The refusal line. The 422 alone said none of this: room 45570732023 (2026-11-25)
/// had 135 refusals and not one line in the engine's log, so its diary counted
/// requests, not banked points.
pub(crate) fn refusal_line(
    sender: &str,
    param: &str,
    level: f64,
    push_start: f64,
    cut: f64,
    pause_end: f64,
    c: &RefusalCensus,
) -> String {
    format!(
        "characterize: REFUSED sender={} param={} level={} window=[{:.3},{:.3},{:.3}] \
         receivers push={} pause={} rows push={} pause={} incomplete={} -- no receiver with both windows",
        sender,
        param,
        level,
        push_start,
        cut,
        pause_end,
        c.receivers_push,
        c.receivers_pause,
        c.rows_push,
        c.rows_pause,
        c.incomplete
    )
}

/// Channel values seen, over all receivers and channels of one window.
fn rows_in(
    series: &std::collections::HashMap<String, std::collections::HashMap<String, Vec<f64>>>,
) -> usize {
    series
        .values()
        .map(|per_recv| per_recv.values().map(Vec::len).sum::<usize>())
        .sum()
}

/// The gauge (keeping chain 1): one line per engine answer with its phase durations, in
/// milliseconds since the request's entry. The instrument for every timing decision after
/// — the answer-time rise of 2026-11-27 (0.8 s → 1.0–1.2 s) is its first case.
#[derive(Default)]
struct Timing {
    t0: Option<std::time::Instant>,
    marks: Vec<(&'static str, u128)>,
}

impl Timing {
    /// The clock starts here, at the request's entry, so the first mark measures
    /// everything before it.
    fn start() -> Self {
        Self {
            t0: Some(std::time::Instant::now()),
            marks: Vec::new(),
        }
    }

    fn mark(&mut self, name: &'static str) {
        let t0 = *self.t0.get_or_insert_with(std::time::Instant::now);
        self.marks.push((name, t0.elapsed().as_millis()));
    }

    fn line(&self) -> String {
        let phases: Vec<String> = self
            .marks
            .iter()
            .map(|(n, ms)| format!("{n}={ms}"))
            .collect();
        format!(
            "{} total={}",
            phases.join(" "),
            self.marks.last().map_or(0, |m| m.1)
        )
    }
}

/// The line is written when the gauge drops — on the answer and on every refusal alike,
/// so a slow failure is seen as well as a slow success.
impl Drop for Timing {
    fn drop(&mut self) {
        if !self.marks.is_empty() {
            info!("characterize: timing {}", self.line());
        }
    }
}

async fn probe_result(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ProbeResultRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let mut timing = Timing::start();
    // Parse ISO 8601 timestamps to epoch seconds for DB queries.
    let push_start = parse_iso_to_epoch(&req.push_start).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": format!("invalid push_start '{}': {}", req.push_start, e)
            })),
        )
    })?;
    let pause_end = parse_iso_to_epoch(&req.pause_end).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": format!("invalid pause_end '{}': {}", req.pause_end, e)
            })),
        )
    })?;

    // The cut between the push window and the pause window. The walk
    // sends only the ends; the switch is the sender's own ledger row
    // (its first pause trial after its last push trial). Exact when
    // the ledger holds it; the midpoint otherwise, and the answer says
    // which — a halfway cut is right only while both phases took equal
    // time, and a wrong cut turns a live edge into a confident 0.
    let ledger_cut = match state
        .reader
        .read_probe_cut(&req.sender_id, push_start, pause_end)
        .await
    {
        Ok(c) => c,
        Err(e) => {
            log::warn!(
                "characterize: sender {} ledger unreadable ({}): midpoint cut",
                req.sender_id,
                e
            );
            None
        }
    };
    let (cut, cut_kind) = resolve_cut(push_start, pause_end, ledger_cut);
    let cut_fraction = cut_fraction(push_start, pause_end, cut);
    timing.mark("cut");
    info!(
        "characterize: cut={} fraction={:.3} sender={} param={} level={}",
        cut_kind.name(),
        cut_fraction,
        req.sender_id,
        req.probe_param,
        req.probe_level
    );

    // Per-receiver, per-channel series for each window. Every holding
    // receiver's rows are in the window — each listener is characterized
    // separately (its own medians, its own curve).
    // One archive connection for this request's window reads. Each read used to
    // open its own: four handshakes on Yugabyte under a room's load were most of the
    // 0.95-1.9 s an answer took, and the walker's patience ended at 2 s (room
    // 45570732023, 2026-11-25).
    let archive = state.reader.connect_archive().await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "error": format!("failed to connect to the archive: {}", e)
            })),
        )
    })?;
    timing.mark("connect");
    let push_by_recv = state
        .reader
        .read_receiver_observations(&archive, &req.group_id, &req.sender_id, push_start, cut)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": format!("failed to read push observations: {}", e)
                })),
            )
        })?;

    timing.mark("push_read");
    let pause_by_recv = state
        .reader
        .read_receiver_observations(&archive, &req.group_id, &req.sender_id, cut, pause_end)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": format!("failed to read pause observations: {}", e)
                })),
            )
        })?;

    timing.mark("pause_read");
    // Union of receivers seen in either window.
    let mut receivers: Vec<String> = push_by_recv.keys().cloned().collect();
    for recv in pause_by_recv.keys() {
        if !receivers.contains(recv) {
            receivers.push(recv.clone());
        }
    }
    receivers.sort();

    #[derive(Clone)]
    struct ChannelResult {
        shift: f64,
        shift_bar: f64,
        z: f64,
        drift: bool,
        converged: bool,
        gaps: Vec<crate::probe_curves::GapInfo>,
    }

    #[derive(Clone)]
    struct ReceiverResult {
        channels: Vec<(String, ChannelResult)>,
    }

    impl ReceiverResult {
        /// Primary channel of this receiver: largest |shift| (stable
        /// tie-break via sorted channel order upstream).
        fn primary(&self) -> &(String, ChannelResult) {
            let mut best = &self.channels[0];
            for cr in self.channels.iter().skip(1) {
                if cr.1.shift.abs() > best.1.shift.abs() {
                    best = cr;
                }
            }
            best
        }
        fn all_converged(&self) -> bool {
            self.channels.iter().all(|(_, c)| c.converged)
        }
    }

    // What the round owes the archive, collected here and written after
    // the answer is on its way -- see `ProbeWrites`.
    let mut writes = ProbeWrites::for_round(&req);
    let mut incomplete = 0usize;
    let mut per_receiver: Vec<(String, ReceiverResult)> = Vec::new();
    for recv in &receivers {
        let push_by_ch = push_by_recv.get(recv);
        let pause_by_ch = pause_by_recv.get(recv);

        // Union of channels seen in either window for THIS receiver.
        let mut channels: Vec<String> = push_by_ch
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        if let Some(pm) = pause_by_ch {
            for ch in pm.keys() {
                if !channels.contains(ch) {
                    channels.push(ch.clone());
                }
            }
        }
        channels.sort();

        let mut per_channel: Vec<(String, ChannelResult)> = Vec::new();
        for ch in &channels {
            let push_obs = push_by_ch
                .and_then(|m| m.get(ch))
                .cloned()
                .unwrap_or_default();
            let pause_obs = pause_by_ch
                .and_then(|m| m.get(ch))
                .cloned()
                .unwrap_or_default();
            // A cross-edge delta needs BOTH windows, exactly like the self
            // delta below: median_f64 of an empty window is 0.0, so a
            // one-windowed probe records the receiver's ABSOLUTE reading
            // (or its negation) as a "shift" --- the ±7 garbage on live
            // cross edges (P5 transfer room, root-caused 2026-11-23;
            // regression of the receiver-keyed-curves rewrite). Skip
            // instead: a probe without both windows is not a measurement.
            if !windows_complete(&push_obs, &pause_obs) {
                incomplete += 1;
                continue;
            }
            let push_median = median_f64(&push_obs);
            let pause_median = median_f64(&pause_obs);
            let shift = push_median - pause_median;

            // Measurement uncertainty of the shift: MAD of the raw samples in
            // each window (the same robust estimator CFAR uses), combined in
            // quadrature. Conservative by construction — sample-scale scatter,
            // not median-of-N — so it errs toward blending; drift fires only
            // on movements larger than the raw scatter.
            let push_mad = mad(&push_obs);
            let pause_mad = mad(&pause_obs);
            let shift_bar = (push_mad * push_mad + pause_mad * pause_mad).sqrt();
            writes
                .points
                .push((recv.clone(), ch.clone(), shift, shift_bar));

            // The pause window is the walked dial at neutral: its median
            // is what this outcome channel shows at rest — the anchor
            // that voices absolute wish bands in the curves' movement
            // units. Banked on every probe round, freshest wins.
            if !pause_obs.is_empty() {
                state.bank_anchor(recv, ch, pause_median, pause_mad).await;
                writes
                    .anchors
                    .push((recv.clone(), ch.clone(), pause_median, pause_mad));
            }

            let outcome = {
                let mut curves = state.curves.write().await;
                curves.probe(
                    &req.sender_id,
                    recv,
                    &req.probe_param,
                    ch,
                    req.probe_level,
                    shift,
                    shift_bar,
                    req.convergence_fraction,
                    req.param_range,
                )
            };
            let converged =
                state
                    .curves
                    .read()
                    .await
                    .is_converged(&req.sender_id, recv, &req.probe_param, ch);
            let gaps = state
                .curves
                .read()
                .await
                .get_curve(&req.sender_id, recv, &req.probe_param, ch)
                .map(|c| c.gaps())
                .unwrap_or_default();
            per_channel.push((
                ch.clone(),
                ChannelResult {
                    shift,
                    shift_bar,
                    z: outcome.z,
                    drift: outcome.drift,
                    converged,
                    gaps,
                },
            ));
        }

        if !per_channel.is_empty() {
            per_receiver.push((
                recv.clone(),
                ReceiverResult {
                    channels: per_channel,
                },
            ));
        }
    }

    if per_receiver.is_empty() {
        // The anchors banked above reach the archive as before, off the
        // walker's clock.
        if !writes.is_empty() {
            tokio::spawn(run_probe_writes(state.clone(), writes));
        }
        log::warn!(
            "{}",
            refusal_line(
                &req.sender_id,
                &req.probe_param,
                req.probe_level,
                push_start,
                cut,
                pause_end,
                &RefusalCensus {
                    receivers_push: push_by_recv.len(),
                    receivers_pause: pause_by_recv.len(),
                    rows_push: rows_in(&push_by_recv),
                    rows_pause: rows_in(&pause_by_recv),
                    incomplete,
                },
            )
        );
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "error": "no receiver observations in the probe window"
            })),
        ));
    }

    // The speaker-column consistency (keeping chain 2, the fit): the speaker's fitted
    // gain into each receiver, read at the dial's own applied values in the round's two
    // windows, against the round's shift — one line per receiver and channel. Read-only
    // on the stream; the round's answer never depends on it.
    {
        let stream = state.stream.read().await;
        let wants = live_fit::Wants::default();
        for (recv, rr) in &per_receiver {
            for (ch, c) in &rr.channels {
                if let Some(c) = live_fit::consistency(
                    &stream,
                    &req.group_id,
                    &req.sender_id,
                    &req.probe_param,
                    recv,
                    ch,
                    push_start,
                    cut,
                    pause_end,
                    c.shift,
                    c.shift_bar,
                    &wants,
                    live_fit::K_DEFAULT,
                ) {
                    info!(
                        "FIT CONSISTENCY: {recv} <- {} {}: gain {:.5} ± {:.5} | shift {:.4} ± {:.4} | dial {:.2} -> {:.2}, implied {:.4} | {}",
                        req.sender_id,
                        req.probe_param,
                        c.gain,
                        c.bar,
                        c.shift,
                        c.shift_bar,
                        c.dial_push,
                        c.dial_pause,
                        c.implied,
                        if c.agree { "agree" } else { "DISAGREE" }
                    );
                }
            }
        }
    }

    // Primary receiver: largest |shift| across all receivers and channels.
    // Top-level fields describe it — with one receiver this is exactly the
    // previous (2-systemtender) behavior.
    let mut primary_recv = &per_receiver[0];
    for rr in per_receiver.iter().skip(1) {
        if rr.1.primary().1.shift.abs() > primary_recv.1.primary().1.shift.abs() {
            primary_recv = rr;
        }
    }
    let primary_recv_name = primary_recv.0.clone();
    let primary = primary_recv.1.primary();
    let primary_name = primary.0.clone();
    let shift = primary.1.shift;
    let shift_bar = primary.1.shift_bar;

    // Retirement signal: every receiver, every channel converged.
    let mut converged = per_receiver.iter().all(|(_, rr)| rr.all_converged());
    // Gaps: union across all receivers and channels (eligibility consults
    // the union — one fat bracket anywhere keeps the param in rotation).
    let mut gaps: Vec<crate::probe_curves::GapInfo> = Vec::new();
    for (_, rr) in per_receiver.iter() {
        for (_, c) in rr.channels.iter() {
            gaps.extend(c.gaps.iter().cloned());
        }
    }
    // de-dup identical gaps across receivers/channels (same levels/jump)
    gaps.dedup_by(|a, b| {
        a.from_level == b.from_level && a.to_level == b.to_level && a.jump == b.jump
    });
    let drift = per_receiver
        .iter()
        .any(|(_, rr)| rr.channels.iter().any(|(_, c)| c.drift));
    let z = primary.1.z;

    let delta = state
        .curves
        .read()
        .await
        .get_curve(
            &req.sender_id,
            &primary_recv_name,
            &req.probe_param,
            &primary_name,
        )
        .map(|c| c.last_delta())
        .unwrap_or(f64::NAN);

    // Regime stamp: the group's standing dials at measurement time —
    // the ambience this round was measured under. Assembled from
    // purely local publications; None on failure (regime unrecorded,
    // the same honesty legacy rows carry).
    timing.mark("bank");
    let ambience_value: Option<serde_json::Value> =
        state.reader.read_standing_params(&req.group_id).await.ok();
    let ambience: Option<String> = ambience_value.as_ref().map(|v| v.to_string());

    timing.mark("standing");
    // Self-curve: the sender's own node readings in the same windows
    // (its push/pause trials publish them). The pause window is the
    // sender at neutral — its median is the join baseline, banked
    // instead of excavated. Probed into the registry like any curve
    // (receiver_id = the sender); never an edge — the graph builds
    // from detection trials, not the curve registry.
    let self_push = state
        .reader
        .read_self_observations(&archive, &req.group_id, &req.sender_id, push_start, cut)
        .await
        .unwrap_or_default();
    let self_pause = state
        .reader
        .read_self_observations(&archive, &req.group_id, &req.sender_id, cut, pause_end)
        .await
        .unwrap_or_default();

    timing.mark("self");
    let mut self_channels: Vec<(String, f64, f64)> = Vec::new();
    {
        let mut channels: Vec<String> = self_push.keys().cloned().collect();
        for ch in self_pause.keys() {
            if !channels.contains(ch) {
                channels.push(ch.clone());
            }
        }
        channels.sort();
        for ch in channels {
            let p = self_push.get(&ch).cloned().unwrap_or_default();
            let q = self_pause.get(&ch).cloned().unwrap_or_default();
            // A self delta needs both windows: the level reading and
            // the neutral baseline.
            if p.is_empty() || q.is_empty() {
                continue;
            }
            let shift = median_f64(&p) - median_f64(&q);
            let p_mad = mad(&p);
            let q_mad = mad(&q);
            let bar = (p_mad * p_mad + q_mad * q_mad).sqrt();

            // The self channel's own anchor: the sender's reading at
            // neutral, from the same pause window.
            let self_neutral = median_f64(&q);
            let self_bar = mad(&q);
            state
                .bank_anchor(&req.sender_id, &ch, self_neutral, self_bar)
                .await;
            writes
                .anchors
                .push((req.sender_id.clone(), ch.clone(), self_neutral, self_bar));
            writes
                .points
                .push((req.sender_id.clone(), ch.clone(), shift, bar));

            state.curves.write().await.probe(
                &req.sender_id,
                &req.sender_id,
                &req.probe_param,
                &ch,
                req.probe_level,
                shift,
                bar,
                req.convergence_fraction,
                req.param_range,
            );
            self_channels.push((ch, shift, bar));
        }
    }

    // Walker fix: the self-curve enters the retirement verdict — for a
    // self-walk the curve under study IS the walker's own. Enumerate it
    // with the listeners; empty self reads stay neutral (no rows yet).
    let mut self_out: Vec<SelfChannelOut> = Vec::new();
    {
        let curves = state.curves.read().await;
        for (name, shift, bar) in self_channels.iter() {
            let sc_converged =
                curves.is_converged(&req.sender_id, &req.sender_id, &req.probe_param, name);
            let sc_gaps = curves
                .get_curve(&req.sender_id, &req.sender_id, &req.probe_param, name)
                .map(|c| c.gaps())
                .unwrap_or_default();
            self_out.push(SelfChannelOut {
                name: name.clone(),
                shift: *shift,
                bar: *bar,
                converged: sc_converged,
                gaps: sc_gaps,
            });
        }
    }
    converged = fold_self_verdict(converged, &mut gaps, &self_out);

    // Write-through persistence per receiver × channel: collected in
    // `writes` above and run after the answer (`run_probe_writes`),
    // best-effort as before -- a failure logs.
    writes.ambience = ambience.clone();
    // Local ground (rung 5): the fenced walk's own-effect points,
    // keyed by the resting spot — the ambience stamp finally READ.
    // Baseline = the standing map with the walked dial pinned at
    // the declared anchor (stable across the window's levels).
    if let (Some(anchor), Some(standing)) = (req.ambience_anchor, ambience_value.as_ref()) {
        let baseline =
            ambiences::canonical_baseline(standing, &req.sender_id, &req.probe_param, anchor);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let epoch = req.ambience_epoch.unwrap_or(0);
        for (name, shift, bar) in self_channels.iter() {
            let point = ambiences::AmbiencePoint {
                level: req.probe_level,
                shift: *shift,
                bar: *bar,
                epoch,
                written_at: now,
            };
            state.ambiences.record(
                &req.group_id,
                &req.sender_id,
                &req.probe_param,
                name,
                &baseline,
                anchor,
                point,
            );
            writes.ambience_rows.push(ambience_store::AmbienceRow {
                group_id: req.group_id.clone(),
                tender_id: req.sender_id.clone(),
                ambience_param: req.probe_param.clone(),
                channel: name.clone(),
                baseline: baseline.clone(),
                anchor,
                level: req.probe_level,
                shift: *shift,
                bar: *bar,
                epoch,
                written_at: now,
            });
        }
        info!(
            "AMBIENCE BANK: tender {} param {} level {} anchor {} epoch {} — {} channel(s) at baseline {}",
            req.sender_id, req.probe_param, req.probe_level, anchor, epoch,
            self_channels.len(), baseline
        );
        // The adoption is owed only by a round that banked its ground
        // here, as before: declared AND anchored.
        writes.adopt_orphans = req.adopt_orphans == Some(true);
    }

    // The answer's delta: finite when the curve has a prior grid to
    // compare against, null when it does not — with delta_state
    // naming which. The old contract mapped "no prior" to
    // f64::MAX/2.0 (chosen because serde_json emits Infinity as
    // null), which printed as a 307-digit decimal in coordinator
    // logs and read as garbage data. Current coordinators always
    // receive z and treat a null delta as "no prior", never as
    // failure; older coordinators' >1e10 catch keeps working.
    let (delta_json, delta_state) = delta_answer(delta);

    // unresolved count over the union:
    let unresolved = gaps.iter().filter(|g| g.unresolved).count();

    // Legacy shape: the primary receiver's per-channel map (consumers
    // predating per-receiver curves read this).
    let channels_json: serde_json::Map<String, serde_json::Value> = primary_recv
        .1
        .channels
        .iter()
        .map(|(name, c)| {
            (
                name.clone(),
                serde_json::json!({
                    "shift": c.shift,
                    "shift_bar": c.shift_bar,
                    "z": c.z,
                    "drift": c.drift,
                    "converged": c.converged,
                    "gaps": c.gaps,
                }),
            )
        })
        .collect();

    // Full per-receiver map: every listener's channels, its aggregate
    // convergence, its gaps union, and its primary channel's delta.
    // Built with a plain loop — the per-receiver delta reads need .await,
    // which iterator closures cannot hold.
    let mut receivers_json: serde_json::Map<String, serde_json::Value> = serde_json::Map::new();
    for (recv, rr) in per_receiver.iter() {
        let p = rr.primary();
        let recv_delta = state
            .curves
            .read()
            .await
            .get_curve(&req.sender_id, recv, &req.probe_param, &p.0)
            .map(|c| c.last_delta())
            .unwrap_or(f64::NAN);
        let (recv_delta_json, recv_delta_state) = delta_answer(recv_delta);
        let mut recv_gaps: Vec<crate::probe_curves::GapInfo> = Vec::new();
        for (_, c) in rr.channels.iter() {
            recv_gaps.extend(c.gaps.iter().cloned());
        }
        recv_gaps.dedup_by(|a, b| {
            a.from_level == b.from_level && a.to_level == b.to_level && a.jump == b.jump
        });
        let recv_channels: serde_json::Map<String, serde_json::Value> = rr
            .channels
            .iter()
            .map(|(name, c)| {
                (
                    name.clone(),
                    serde_json::json!({
                        "shift": c.shift,
                        "shift_bar": c.shift_bar,
                        "z": c.z,
                        "drift": c.drift,
                        "converged": c.converged,
                        "gaps": c.gaps,
                    }),
                )
            })
            .collect();
        receivers_json.insert(
            recv.clone(),
            serde_json::json!({
                "primary_channel": p.0,
                "shift": p.1.shift,
                "shift_bar": p.1.shift_bar,
                "z": p.1.z,
                "drift": rr.channels.iter().any(|(_, c)| c.drift),
                "delta": recv_delta_json,
                "delta_state": recv_delta_state,
                "converged": rr.all_converged(),
                "gaps": recv_gaps,
                "unresolved_gaps": recv_gaps.iter().filter(|g| g.unresolved).count(),
                "channels": recv_channels,
            }),
        );
    }

    let self_primary = self_out
        .iter()
        .max_by(|a, b| {
            a.shift
                .abs()
                .partial_cmp(&b.shift.abs())
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|p| p.name.clone());
    let (self_delta_json, self_delta_state) = match &self_primary {
        Some(name) => {
            let d = state
                .curves
                .read()
                .await
                .get_curve(&req.sender_id, &req.sender_id, &req.probe_param, name)
                .map(|c| c.last_delta())
                .unwrap_or(f64::NAN);
            delta_answer(d)
        }
        None => delta_answer(f64::NAN),
    };
    receivers_json.insert(
        "self".to_string(),
        self_receiver_entry(&self_out, self_delta_json, self_delta_state),
    );

    let self_json: serde_json::Map<String, serde_json::Value> = self_channels
        .iter()
        .map(|(name, shift, bar)| {
            (
                name.clone(),
                serde_json::json!({"shift": shift, "shift_bar": bar}),
            )
        })
        .collect();

    let answer = serde_json::json!({
        "sender_id": req.sender_id,
        "probe_param": req.probe_param,
        "probe_level": req.probe_level,
        "primary_receiver": primary_recv_name,
        "primary_channel": primary_name,
        "shift": shift,
        "shift_bar": shift_bar,
        "z": z,
        "drift": drift,
        "delta": delta_json,
        "delta_state": delta_state,
        "converged": converged,
        "cut": {
            "kind": cut_kind.name(),
            "at": cut,
            "fraction": cut_fraction,
        },
        "gaps": gaps,
        "unresolved_gaps": unresolved,
        "channels": channels_json,
        "receivers": receivers_json,
        "self": self_json,
        "ambience": ambience,
        "k_retire": crate::probe_curves::k_retire(),
    });
    // The answer goes out now; the archive gets its writes right after,
    // on one connection, off the walker's clock.
    if !writes.is_empty() {
        tokio::spawn(run_probe_writes(state.clone(), writes));
    }
    timing.mark("answer");
    Ok(Json(answer))
}

/// One self-channel's verdict inputs, gathered by the caller (which holds
/// the registry read guard) and folded by `fold_self_verdict` /
/// `self_receiver_entry`.
pub(crate) struct SelfChannelOut {
    pub name: String,
    pub shift: f64,
    pub bar: f64,
    pub converged: bool,
    pub gaps: Vec<crate::probe_curves::GapInfo>,
}

/// Fold the self-curve into the retirement verdict. For a self-walk the
/// curve under study IS the walker's own — enumerate it with the
/// listeners: converged ANDs in, its gaps join the union (deduped).
/// Empty self reads are neutral: convergence cannot be demanded from a
/// curve with no banked rows yet.
pub(crate) fn fold_self_verdict(
    converged: bool,
    gaps: &mut Vec<crate::probe_curves::GapInfo>,
    self_out: &[SelfChannelOut],
) -> bool {
    let mut self_all = true;
    for sc in self_out {
        self_all &= sc.converged;
        gaps.extend(sc.gaps.iter().cloned());
    }
    gaps.dedup_by(|a, b| {
        a.from_level == b.from_level && a.to_level == b.to_level && a.jump == b.jump
    });
    converged && self_all
}

/// The `self` entry of the response's receivers map — same shape as a
/// listener entry so the coordinator's per-listener paper trail logs it.
/// z stays 0.0 (honest: no z is computed for the self read) and the
/// primary is never the marker star — reporting semantics unchanged.
pub(crate) fn self_receiver_entry(
    self_out: &[SelfChannelOut],
    delta_json: serde_json::Value,
    delta_state: &'static str,
) -> serde_json::Value {
    let primary = self_out.iter().max_by(|a, b| {
        a.shift
            .abs()
            .partial_cmp(&b.shift.abs())
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut union: Vec<crate::probe_curves::GapInfo> = Vec::new();
    for sc in self_out {
        union.extend(sc.gaps.iter().cloned());
    }
    union.dedup_by(|a, b| {
        a.from_level == b.from_level && a.to_level == b.to_level && a.jump == b.jump
    });
    let channels: serde_json::Map<String, serde_json::Value> = self_out
        .iter()
        .map(|sc| {
            (
                sc.name.clone(),
                serde_json::json!({
                    "shift": sc.shift,
                    "shift_bar": sc.bar,
                    "converged": sc.converged,
                    "gaps": sc.gaps,
                }),
            )
        })
        .collect();
    serde_json::json!({
        "primary_channel": primary.map(|p| p.name.clone()).unwrap_or_default(),
        "shift": primary.map(|p| p.shift).unwrap_or(0.0),
        "shift_bar": primary.map(|p| p.bar).unwrap_or(0.0),
        "z": 0.0,
        "drift": false,
        "delta": delta_json,
        "delta_state": delta_state,
        "converged": self_out.iter().all(|sc| sc.converged),
        "gaps": union,
        "unresolved_gaps": union.iter().filter(|g| g.unresolved).count(),
        "channels": channels,
    })
}

/// The notebook page: every banked curve of this sender's param, with its
/// levels, gaps (carrying each gap's own bars_sum), and convergence. The
/// walker is a pure function of this view — no RAM state to lose.
/// `aimed` is the residual alarm's level list for this dial (keeping chain 2),
/// present while an alarm on it stands — it outranks the rota; `None` otherwise.
/// `murmur` is the derived ripple this dial may tap at rest and `idle_pause_secs`
/// the derived wait between the resting trials (PR 4) — both null before the
/// first fit.
pub(crate) fn assemble_walk_view(
    sender_id: &str,
    param: &str,
    refinement_level: u32,
    entries: &[crate::probe_curves::CurveEntry],
    aimed: Option<&serde_json::Value>,
    murmur: &crate::live_fit::Murmur,
    idle_pause_secs: Option<f64>,
) -> serde_json::Value {
    let curves: Vec<serde_json::Value> = entries
        .iter()
        .filter(|e| e.sender_id == sender_id && e.param == param)
        .map(|e| {
            serde_json::json!({
                "receiver_id": e.receiver_id,
                "channel": e.channel,
                "converged": e.state.converged,
                "levels": e.state.points.iter().map(|p| p.0).collect::<Vec<f64>>(),
                "gaps": e.state.gaps,
            })
        })
        .collect();
    serde_json::json!({
        "sender_id": sender_id,
        "param": param,
        "refinement_level": refinement_level,
        "curves": curves,
        "aimed": aimed,
        "murmur": murmur,
        "idle_pause_secs": idle_pause_secs,
    })
}

#[derive(serde::Deserialize)]
struct WalkViewParams {
    param: String,
    group: Option<String>,
}

/// The notebook page for one sender's param: every banked curve with
/// levels, gaps (each carrying its own bars_sum), convergence — plus the
/// persisted refinement level, and `aimed` while a residual alarm on this
/// dial stands. The walker is a pure function of this.
// ─── Ambience duty (rung 5): the map names its local-ground debt ────

#[derive(serde::Deserialize)]
struct AmbienceDutyParams {
    group: Option<String>,
}

/// What standing duty consults at its DONE boundary: the tender's
/// named debt — dials the map carries with no patch at the current
/// resting spot (unmeasured_operating_point), and patches gone stale
/// under vigilance (window_aging). Coupled dials first (the dial's
/// curve count — more listeners, more coupling), then name order.
/// Placement stays the caller's: this page carries the window, the
/// measured levels, and the priced gaps, nothing else.
async fn ambience_duty(
    State(state): State<Arc<AppState>>,
    Path(tender_id): Path<String>,
    Query(params): Query<AmbienceDutyParams>,
) -> Json<serde_json::Value> {
    let group = params
        .group
        .unwrap_or_else(|| wirkwit_store::DEFAULT_GROUP.to_string());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);

    // The resting spot: the group's standing publications. No entry
    // for this tender = no held values to anchor windows around —
    // the duty page names nothing (coverage owns unheld dials).
    let standing = state.reader.read_standing_params(&group).await.ok();
    let Some(standing) = standing else {
        return Json(serde_json::json!({ "debt": [] }));
    };
    let Some(held) = standing
        .get(&tender_id)
        .and_then(|v| v.as_object().cloned())
    else {
        return Json(serde_json::json!({ "debt": [] }));
    };

    // Map presence: dials this tender has curves on (any receiver).
    // Coupling order rides the curve count.
    let entries = state.curves.read().await.snapshot();
    let mut presence: Vec<(String, usize)> = Vec::new();
    for e in entries.iter().filter(|e| e.sender_id == tender_id) {
        match presence.iter_mut().find(|(p, _)| *p == e.param) {
            Some((_, n)) => *n += 1,
            None => presence.push((e.param.clone(), 1)),
        }
    }
    presence.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));

    let mut debt: Vec<ambiences::DebtEntry> = Vec::new();
    for (param, _coupling) in &presence {
        let Some(anchor) = held.get(param).and_then(|v| v.as_f64()) else {
            continue; // not held: no window to fence
        };
        let baseline = ambiences::canonical_baseline(&standing, &tender_id, param, anchor);
        // the primary self channel: most points at this baseline,
        // name order on ties — the walk banks all channels at once
        let mut best: Option<(String, ambiences::Patch)> = None;
        for channel in self_channels_for(&entries, &tender_id, param) {
            for (key, patch) in state.ambiences.patches(&group, &tender_id, param, &channel) {
                if key != baseline {
                    continue;
                }
                let better = best
                    .as_ref()
                    .map(|(c, p)| {
                        patch.freshest().len() > p.freshest().len()
                            || (patch.freshest().len() == p.freshest().len() && channel < *c)
                    })
                    .unwrap_or(true);
                if better {
                    best = Some((channel.clone(), patch));
                }
            }
        }
        let Some((_channel, patch)) = best else {
            debt.push(ambiences::DebtEntry {
                param: param.clone(),
                anchor,
                baseline,
                window: [anchor, anchor],
                epoch: 0,
                reason: "unmeasured_operating_point",
                levels: Vec::new(),
                gaps: Vec::new(),
            });
            continue;
        };
        let freshest = patch.freshest();
        let age = now - patch.newest_written_at().unwrap_or(0.0);
        if age <= ambiences::AMBIENCE_AGING_SECS {
            continue; // fresh local ground: no debt
        }
        // the dial's banked declared range: the widest param span the
        // curves for this dial recorded, else the observed level span
        let mut param_range: Option<f64> = None;
        for e in entries
            .iter()
            .filter(|e| e.sender_id == tender_id && e.param == *param)
        {
            let span = e
                .state
                .points
                .iter()
                .map(|(l, _, _)| *l)
                .fold(f64::NEG_INFINITY, f64::max)
                - e.state
                    .points
                    .iter()
                    .map(|(l, _, _)| *l)
                    .fold(f64::INFINITY, f64::min);
            if span > 1e-9 {
                param_range = Some(param_range.map_or(span, |a: f64| a.max(span)));
            }
        }
        let window = ambiences::patch_window(anchor, param_range, &freshest);
        let gaps = ambiences::patch_gaps(&freshest);
        let mut levels: Vec<f64> = freshest.iter().map(|p| p.level).collect();
        levels.sort_by(f64::total_cmp);
        // the resting spot itself is the most important unmeasured
        // level: the join point the planner's consult interpolates from
        if !levels.iter().any(|l| (*l - anchor).abs() < 1e-9) {
            levels.insert(levels.partition_point(|&l| l < anchor), anchor);
        }
        debt.push(ambiences::DebtEntry {
            param: param.clone(),
            anchor,
            baseline,
            window,
            epoch: patch.max_epoch() + 1,
            reason: "window_aging",
            levels,
            gaps: gaps.into_iter().map(ambiences::GapOut::from).collect(),
        });
    }
    Json(serde_json::json!({ "debt": debt }))
}

/// The tender's self channels for a param (the diagonal's channels).
fn self_channels_for(
    entries: &[probe_curves::CurveEntry],
    tender_id: &str,
    param: &str,
) -> Vec<String> {
    let mut out: Vec<String> = entries
        .iter()
        .filter(|e| e.sender_id == tender_id && e.receiver_id == tender_id && e.param == param)
        .map(|e| e.channel.clone())
        .collect();
    out.sort();
    out.dedup();
    out
}

async fn walk_view(
    State(state): State<Arc<AppState>>,
    Path(sender_id): Path<String>,
    Query(params): Query<WalkViewParams>,
) -> Json<serde_json::Value> {
    let entries = state.curves.read().await.snapshot();
    let group = params.group.unwrap_or_else(|| "default".to_string());
    // The alarm (keeping chain 2): every listener's crossings on this dial are
    // latched under the ruled wants — a new episode speaks once — and while one
    // stands the page carries
    // the aimed levels: the held value and the loudest level this dial's curves
    // walked, else the alarm's own center and excursion. It outranks the rota.
    let wants = live_fit::Wants::default();
    let hold = live_fit::hold_secs(&wants);
    let found = {
        let stream = state.stream.read().await;
        let mut completions = state.completions.lock().expect("the completion memory");
        live_fit::alarms_for_dial_read_with(
            &stream,
            &group,
            &sender_id,
            &params.param,
            &wants,
            live_fit::K_DEFAULT,
            &mut completions,
        )
    };
    let now = wall_now();
    let fresh = state
        .alarms
        .write()
        .await
        .observe(found.crossings, hold, now);
    for a in &fresh {
        info!("{}", live_fit::alarm_line(a));
        debug!("{}", live_fit::attribution_diag_line(a));
    }
    // the tender's own doing (the known taps, 12-28): spoken once on its own
    // line, never counted against the budget, never answered with an aimed pass
    let owned = state
        .alarms
        .write()
        .await
        .observe_attributed(found.attributed, hold, now);
    for a in &owned {
        info!("{}", live_fit::attribution_line(a));
        debug!("{}", live_fit::attribution_diag_line(a));
    }
    let active =
        state
            .alarms
            .read()
            .await
            .active_for_dial(&group, &sender_id, &params.param, now, hold);
    let aimed = match active.first() {
        Some(a) => {
            let standing = state.reader.read_standing_params(&group).await.ok();
            let rest = standing
                .as_ref()
                .and_then(|s| s.get(&sender_id))
                .and_then(|v| v.get(&params.param))
                .and_then(|v| v.as_f64())
                .filter(|v| v.is_finite())
                .or(Some(a.center));
            let loudest = rest.and_then(|rest| {
                entries
                    .iter()
                    .filter(|e| e.sender_id == sender_id && e.param == params.param)
                    .flat_map(|e| e.state.points.iter().map(|(l, _, _)| (l - rest).abs()))
                    .reduce(f64::max)
                    .filter(|x| x.is_finite() && *x > 0.0)
            });
            Some(live_fit::aimed(a, rest, loudest))
        }
        None => None,
    };
    let mut refinement_level = 0u32;
    if let Ok(client) = state.reader.connect_archive().await {
        match state.ensure_walker_state(&client).await {
            Ok(()) => {
                if let Ok(n) =
                    curve_store::load_refinement_level(&client, &group, &sender_id, &params.param)
                        .await
                {
                    refinement_level = n;
                }
            }
            Err(e) => log::error!("walker_state setup failed: {} (level defaults to 0)", e),
        }
    }
    Json(assemble_walk_view(
        &sender_id,
        &params.param,
        refinement_level,
        &entries,
        aimed.as_ref(),
        &found.murmur,
        found.idle_pause_secs,
    ))
}

#[derive(serde::Deserialize)]
struct RefineRequest {
    group_id: String,
    sender_id: String,
    probe_param: String,
}

/// The walk descended a floor: advance the persisted refinement level.
/// Atomic upsert-increment; the depth CAP is enforced caller-side.
async fn walk_view_refine(
    State(state): State<Arc<AppState>>,
    Json(req): Json<RefineRequest>,
) -> Json<serde_json::Value> {
    match state.reader.connect_archive().await {
        Ok(client) => {
            if let Err(e) = state.ensure_walker_state(&client).await {
                return Json(serde_json::json!({
                    "error": format!("walker_state setup failed: {}", e)
                }));
            }
            match curve_store::increment_refinement_level(
                &client,
                &req.group_id,
                &req.sender_id,
                &req.probe_param,
            )
            .await
            {
                Ok(level) => Json(serde_json::json!({ "refinement_level": level })),
                Err(e) => Json(serde_json::json!({ "error": e.to_string() })),
            }
        }
        Err(e) => Json(serde_json::json!({
            "error": format!("archive DB unreachable: {}", e)
        })),
    }
}

/// Median of a slice of f64 (0.0 for empty slices).
fn median_f64(v: &[f64]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let mut sorted = v.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = sorted.len() / 2;
    if sorted.len().is_multiple_of(2) {
        (sorted[mid - 1] + sorted[mid]) / 2.0
    } else {
        sorted[mid]
    }
}

/// A delta between two windows is a measurement only when BOTH windows
/// hold samples. One empty window would subtract median_f64([]) == 0.0
/// and record an absolute reading as a shift (the live cross-edge
/// garbage of the P5 transfer room). Every windowed delta -- self and
/// cross -- goes through this gate.
fn windows_complete(push: &[f64], pause: &[f64]) -> bool {
    !push.is_empty() && !pause.is_empty()
}

/// Parse an ISO 8601 timestamp string to epoch seconds.
/// Handles both naive (no timezone) and timezone-aware ISO strings.
/// Naive timestamps are assumed UTC.
fn parse_iso_to_epoch(s: &str) -> Result<f64, String> {
    // Try RFC 3339 first (with timezone), fall back to naive parsing.
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Ok(dt.timestamp() as f64 + dt.timestamp_subsec_nanos() as f64 / 1e9);
    }
    // Naive datetime — assume UTC.
    let naive = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f")
        .map_err(|e| e.to_string())?;
    let utc = chrono::TimeZone::from_utc_datetime(&chrono::Utc, &naive);
    Ok(utc.timestamp() as f64 + utc.timestamp_subsec_nanos() as f64 / 1e9)
}

#[tokio::main]
async fn main() {
    otel::init();

    let host = std::env::var("HOST").unwrap_or_else(|_| "0.0.0.0".into());
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8091);

    let reader = TrialReader::from_env();
    let state = Arc::new(AppState::new(reader.clone()));

    // Restart recovery runs in the background: /health must answer
    // immediately (CI smoke, k8s probes) while the archive waits run
    // concurrently. A boot that races Yugabyte waits for the DB (patient
    // connect) instead of degrading to empty state for the process life.
    let boot_state = state.clone();
    tokio::spawn(async move {
        let client = match connect_archive_patient(
            &boot_state.reader,
            40,
            std::time::Duration::from_secs(15),
        )
        .await
        {
            Ok(client) => client,
            Err(e) => {
                log::error!(
                    "archive DB unavailable at startup, curves/anchors/wirkwits start empty: {}",
                    e
                );
                return;
            }
        };
        if let Err(e) = curve_store::ensure_curve_table(&client).await {
            log::error!("curve_points table setup failed: {}", e);
        }
        if let Err(e) = wish_book::ensure_wish_tables(&client).await {
            log::error!("wish book table setup failed: {}", e);
        }
        match curve_store::load_curve_points(&client).await {
            Ok(rows) => {
                let n = rows.len();
                let mut curves = boot_state.curves.write().await;
                for r in rows {
                    curves.probe(
                        &r.sender_id,
                        &r.receiver_id,
                        &r.probe_param,
                        &r.channel,
                        r.probe_level,
                        r.shift,
                        r.bar,
                        r.convergence_fraction,
                        None,
                    );
                }
                info!("loaded {} persisted curve points into registry", n);
            }
            Err(e) => log::error!("curve point load failed: {}", e),
        }
        // Restart recovery for the local ground (rung 5): the
        // duty page and the planner's consult read the in-memory
        // registry; without this, a restart would forget every
        // entry and name unmeasured debt for walked ground.
        if let Err(e) = ambience_store::ensure_ambience_table(&client).await {
            log::error!("ambience_points ensure failed: {} (duty starts empty)", e);
        }
        match ambience_store::load_ambience_points(&client).await {
            Ok(rows) => {
                let n = rows.len();
                for r in &rows {
                    boot_state.ambiences.record(
                        &r.group_id,
                        &r.tender_id,
                        &r.ambience_param,
                        &r.channel,
                        &r.baseline,
                        r.anchor,
                        ambiences::AmbiencePoint {
                            level: r.level,
                            shift: r.shift,
                            bar: r.bar,
                            epoch: r.epoch,
                            written_at: r.written_at,
                        },
                    );
                }
                info!("loaded {} persisted ambience points into registry", n);
            }
            Err(e) => log::error!("ambience point load failed: {}", e),
        }
        // Restart recovery for the anchors: the wish doors read the
        // in-memory map; without this, a restart would forget every
        // banked neutral and wishes would refuse until re-probed.
        match wish_book::load_outcome_anchors(&client).await {
            Ok(rows) => {
                let n = rows.len();
                let mut anchors = boot_state.anchors.write().await;
                for (_group, receiver, channel, neutral, bar) in rows {
                    anchors.insert((receiver, channel), (neutral, bar));
                }
                info!("loaded {} banked outcome anchors", n);
            }
            Err(e) => log::error!("outcome anchor load failed: {}", e),
        }
        // Restart recovery for the derived wander floor (tier 2):
        // seed each channel's deque with the persisted median price,
        // repeated min(windows, cap) times - the bank re-sharpens as
        // fresh judge windows arrive.
        match wish_book::load_outcome_wander(&client).await {
            Ok(rows) => {
                let n = rows.len();
                let mut wander = boot_state.wander.write().await;
                for (_group, receiver, channel, p95, windows) in rows {
                    let mut deque = std::collections::VecDeque::new();
                    for _ in 0..windows.min(wish_book::WANDER_WINDOWS) {
                        deque.push_back(p95);
                    }
                    wander.insert((receiver, channel), deque);
                }
                info!("loaded {} banked outcome wander prices", n);
            }
            Err(e) => log::error!("outcome wander load failed: {}", e),
        }
        // Restart recovery: wirkwits are durable per inference group.
        if let Err(e) = wirkwit_store::ensure_wirkwits_table(&client).await {
            log::error!("wirkwits table setup failed: {}", e);
        }
        match wirkwit_store::load_wirkwits(&client).await {
            Ok(pairs) => {
                let count = pairs.len();
                let map: HashMap<String, CausalGraph> = pairs.into_iter().collect();
                *boot_state.wirkwits.write().await = map;
                info!("restored {} wirkwit(s) from the archive", count);
            }
            Err(e) => log::error!("wirkwit restore failed: {}", e),
        }
    });

    let app = Router::new()
        .route("/health", get(health))
        // Real-time detection (per-pair, on-demand)
        .route("/detect/{sender_id}/{receiver_id}", get(detect_pair))
        // Real-time characterization (response curves per edge)
        .route("/characterize", post(probe_result))
        // Batch graph building
        .route("/build", post(build))
        .route("/build/status", get(build_status))
        // Cached graph endpoints
        .route("/graph", get(get_graph))
        .route("/artifact", get(get_artifact).post(upload_artifact))
        // Per-group wirkwits: durable, keyed by inference group
        .route("/graph/{group}", get(get_graph_group))
        .route(
            "/artifact/{group}",
            get(get_artifact_group).post(upload_artifact_group),
        )
        .route("/curves", get(get_curves))
        .route("/stream", post(post_stream))
        .route("/stream/{tender}", get(get_stream))
        .route("/fit/{tender}", get(get_fit))
        .route("/cover/{group}", get(cover_view))
        .route("/positions", get(positions_view_handler))
        .route("/walk-view/{sender_id}", get(walk_view))
        .route("/ambience-duty/{tender_id}", get(ambience_duty))
        .route("/walk-view/refine", post(walk_view_refine))
        .route("/curves/{sender_id}", delete(delete_curves_for_sender))
        .route("/predict", post(predict))
        .route("/predict/multihop", post(predict_multihop))
        .route("/steer/plan", post(steer_plan))
        .route("/steer/plan/{wish_id}", get(steer_plan_get))
        .route(
            "/steer/plan/{wish_id}",
            axum::routing::delete(steer_plan_delete),
        )
        .route("/steer/for/{uuid}", get(steer_for))
        .route("/steer/close/{wish_id}", post(steer_close))
        .route("/impact/{systemtender_id}", get(impact))
        .route("/causes/{systemtender_id}", get(causes))
        .layer(CorsLayer::very_permissive())
        .with_state(state);

    let addr: SocketAddr = format!("{}:{}", host, port).parse().expect("invalid addr");
    info!("godon-causal listening on {}", addr);

    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The P5 transfer-room regression (root-caused 2026-11-23): a
    /// cross-edge probe with rows in only ONE half-window recorded the
    /// receiver's absolute reading (or its negation) as a "shift",
    /// because median_f64([]) == 0.0. A windowed delta is a measurement
    /// only when both windows hold samples -- the self path always
    /// demanded it; the cross path must too.
    #[test]
    fn test_windows_complete_gates_one_windowed_deltas() {
        assert!(
            !windows_complete(&[], &[0.30, 0.31]),
            "pause-only is not a delta"
        );
        assert!(
            !windows_complete(&[7.1, 7.2], &[]),
            "push-only is not a delta"
        );
        assert!(!windows_complete(&[], &[]), "nothing is not a delta");
        assert!(
            windows_complete(&[7.1, 7.2], &[0.30, 0.31]),
            "both windows is a delta"
        );
    }

    // ─── GET /curves ──────────────────────────────────────────────

    #[tokio::test]
    async fn test_get_curves_empty_registry() {
        let state = Arc::new(AppState::new(TrialReader::from_env()));
        let res = get_curves(State(state)).await;
        let arr = res.0["curves"].as_array().expect("curves array");
        assert_eq!(arr.len(), 0);
    }

    // ─── POST /steer/plan ─────────────────────────────────────────

    /// Seed a linear curve a -> R (gain 0.5 over [0, 100]) the same way
    /// the /characterize path does, then plan through the handler.
    async fn seeded_plan_state() -> Arc<AppState> {
        let state = Arc::new(AppState::new(TrialReader::from_env()));
        {
            let mut curves = state.curves.write().await;
            curves.probe("a", "R", "p", "objective_0", 0.0, 0.0, 0.02, 0.01, None);
            curves.probe("a", "R", "p", "objective_0", 100.0, 50.0, 0.02, 0.01, None);
        }
        // The outcome's banked neutral: the reading at rest is 0.0, so
        // thermometer units and movement units coincide here.
        state.bank_anchor("R", "objective_0", 0.0, 0.02).await;
        state
    }

    fn plan_req(outcome: &str, target: f64) -> planner::SteerPlanRequest {
        planner::SteerPlanRequest {
            group_id: None,
            wish_id: None,
            answer: None,
            standard: None,
            budget: None,
            outcome: outcome.to_string(),
            band: planner::Band {
                lo: target - 5.0,
                hi: target + 5.0,
                target: Some(target),
            },
            limits: None,
            param_ranges: None,
            claims: Vec::new(),
            terms: Vec::new(),
        }
    }

    #[tokio::test]
    async fn test_steer_plan_planned_shape() {
        let state = seeded_plan_state().await;
        let res = steer_plan(
            State(state),
            Json(serde_json::to_value(plan_req("R", 25.0)).unwrap()),
        )
        .await
        .expect("planned is Ok");
        assert_eq!(res.0["status"], "planned");
        let moves = res.0["moves"].as_array().expect("moves array");
        assert_eq!(moves.len(), 1);
        assert_eq!(moves[0]["sender"], "a");
        assert_eq!(moves[0]["param"], "p");
        assert!((moves[0]["setting"].as_f64().unwrap() - 50.0).abs() < 1e-6);
        assert!((res.0["predicted"]["value"].as_f64().unwrap() - 25.0).abs() < 1e-6);
        assert!((res.0["predicted"]["bars"].as_f64().unwrap() - 0.02).abs() < 1e-9);
        assert_eq!(res.0["range_used"]["p"][0], 0.0);
        assert_eq!(res.0["range_used"]["p"][1], 100.0);
        assert_eq!(res.0["path"][0], "a");
        assert_eq!(res.0["path"][1], "R");
    }

    /// Assignment completeness (godon#434): the receivers list parks each
    /// claim/term tender exactly once and never parks a move's sender.
    /// Fixture: the planner steers the claim Q (path x->Q, move sender
    /// "x"); x->a and w->x are measured bystanders so "a" and "x" resolve
    /// as receiver names. The request claims Q once and terms Q again
    /// (duplicate), "a" (a bystander), and "x" (the move's sender).
    /// Truth: receivers == ["Q", "a"] — the sender arm drops "x", the dup
    /// arm drops the second "Q". Each guard-arm mutant admits a different
    /// wrong list, so the exact assert kills all four sites.
    #[tokio::test]
    async fn test_steer_plan_receivers_park_once_and_skip_senders() {
        let state = seeded_plan_state().await;
        {
            let mut curves = state.curves.write().await;
            // measured bystander: x -> Q reads 10 at rest, 20 at full dial
            // (slope 0.1 — direction for the compile, band still wide)
            curves.probe("x", "Q", "q", "objective_0", 0.0, 10.0, 0.02, 0.01, None);
            curves.probe("x", "Q", "q", "objective_0", 100.0, 20.0, 0.02, 0.01, None);
            // measured bystander: x -> a reads 5 at rest, 15 at full dial
            curves.probe("x", "a", "p2", "objective_0", 0.0, 5.0, 0.02, 0.01, None);
            curves.probe("x", "a", "p2", "objective_0", 100.0, 15.0, 0.02, 0.01, None);
            // measured bystander: w -> x reads 3 at rest, 7 at full dial —
            // makes "x" resolvable as a receiver name (it is the sender)
            curves.probe("w", "x", "p3", "objective_0", 0.0, 3.0, 0.02, 0.01, None);
            curves.probe("w", "x", "p3", "objective_0", 100.0, 7.0, 0.02, 0.01, None);
        }
        let wide = |target: f64| planner::Band {
            lo: 0.0,
            hi: 100.0,
            target: Some(target),
        };
        let mut req = plan_req("R", 25.0);
        req.claims = vec![planner::ClaimSpec {
            outcome: "Q".to_string(),
            band: wide(10.0),
        }];
        req.terms = vec![
            planner::ClaimSpec {
                outcome: "Q".to_string(),
                band: wide(10.0),
            },
            planner::ClaimSpec {
                outcome: "a".to_string(),
                band: wide(5.0),
            },
            planner::ClaimSpec {
                outcome: "x".to_string(),
                band: wide(3.0),
            },
        ];
        let res = steer_plan(State(state), Json(serde_json::to_value(&req).unwrap()))
            .await
            .expect("wide bands on measured curves keep the plan admitted");
        assert_eq!(res.0["status"], "planned", "body: {}", res.0);
        // the plan steers the claim: one move, sender x, dial q (as-found)
        assert_eq!(
            res.0["moves"].as_array().unwrap().len(),
            1,
            "body: {}",
            res.0
        );
        assert_eq!(res.0["moves"][0]["sender"], "x", "body: {}", res.0);
        // the receivers verdict — exact, order included: Q parked once
        // (dup term dropped), a parked, x dropped as the move's sender
        assert_eq!(
            res.0["receivers"],
            serde_json::json!(["Q", "a"]),
            "body: {}",
            res.0
        );
    }

    #[tokio::test]
    async fn test_steer_plan_refused_is_ok_json() {
        let state = seeded_plan_state().await;
        // target 75 lies outside the curve's shift range [0, 50]
        let res = steer_plan(
            State(state),
            Json(serde_json::to_value(plan_req("R", 75.0)).unwrap()),
        )
        .await
        .expect("a refusal is a legitimate answer, not an error");
        assert_eq!(res.0["status"], "refused");
        assert_eq!(res.0["reason"], "outside_measured_range");
        assert!(res.0["detail"].as_str().unwrap().contains("75"));
    }

    #[tokio::test]
    async fn test_steer_plan_seek_admits_when_the_map_cannot_read() {
        let state = seeded_plan_state().await;
        // Two probes, one big jump — the curve is NOT settled and there
        // is exactly one reaching dial: the single-dial read requires a
        // settled curve, so marginal freshness admits the seek.
        let payload = serde_json::json!({
            "wish_id": "sw-test-1",
            "type": "seek",
            "seek": {
                "tender": "a",
                "form": "find_best",
                "region": {"p": [0.0, 100.0, false]},
                "criterion": {"outcome": "R/objective_0", "direction": "maximize"},
                "budget": 50, "candidates": 2,
            },
        });
        let res = steer_plan(State(state), Json(payload))
            .await
            .expect("seek plan is Ok");
        assert_eq!(res.0["status"], "planned");
        assert_eq!(res.0["sender"], "a");
    }

    #[tokio::test]
    async fn test_steer_plan_seek_plans_the_named_tender_on_virgin_ground() {
        // The collision cure (2026-10-23): dial names repeat across
        // tenders, so the wish NAMES its walker and the plan serves it
        // outright — a dial no curve entry has ever measured is not a
        // refusal, it is exactly the ground seeks exist to walk.
        let state = seeded_plan_state().await;
        let payload = serde_json::json!({
            "type": "seek",
            "seek": {
                "tender": "a",
                "form": "find_best",
                "region": {"nobody_holds_this": [0.0, 10.0, false]},
                "criterion": {"outcome": "R/objective_0", "direction": "maximize"},
                "budget": 10, "candidates": 0,
            },
        });
        let res = steer_plan(State(state), Json(payload))
            .await
            .expect("the named tender plans");
        assert_eq!(res.0["status"], "planned");
        assert_eq!(res.0["sender"], "a");
    }

    #[tokio::test]
    async fn test_steer_plan_seek_refuses_impossible_at_the_door() {
        let state = seeded_plan_state().await;
        let payload = serde_json::json!({
            "type": "seek",
            "seek": {
                "tender": "a",
                "form": "find_best",
                "region": {"p": [0.0, 100.0, false]},
                "criterion": {"outcome": "R/objective_0", "direction": "maximize"},
                "budget": 5, "candidates": 6,
            },
        });
        let res = steer_plan(State(state), Json(payload))
            .await
            .expect("door refusal is Ok json");
        assert_eq!(res.0["status"], "refused");
        assert_eq!(res.0["reason"], "malformed_seek");
        assert!(res.0["detail"]
            .as_str()
            .unwrap()
            .contains("candidates_exceed_budget"));
    }

    #[tokio::test]
    async fn test_steer_plan_seek_cover_now_never_reads_the_map() {
        let state = seeded_plan_state().await;
        let payload = serde_json::json!({
            "type": "seek",
            "seek": {
                "tender": "a",
                "form": "cover_now",
                "region": {"p": [0.0, 100.0, false]},
            },
        });
        let res = steer_plan(State(state), Json(payload))
            .await
            .expect("cover_now plans");
        assert_eq!(res.0["status"], "planned");
        assert_eq!(res.0["sender"], "a");
    }

    #[tokio::test]
    async fn test_steer_plan_seek_without_a_tender_refuses() {
        let state = seeded_plan_state().await;
        let payload = serde_json::json!({
            "type": "seek",
            "seek": {
                "form": "find_best",
                "region": {"p": [0.0, 100.0, false]},
                "criterion": {"outcome": "R/objective_0", "direction": "maximize"},
                "budget": 50, "candidates": 2,
            },
        });
        let res = steer_plan(State(state), Json(payload))
            .await
            .expect("door refusal is Ok json");
        assert_eq!(res.0["status"], "refused");
        assert_eq!(res.0["reason"], "malformed_seek");
        assert!(res.0["detail"]
            .as_str()
            .unwrap()
            .contains("undeclared_tender"));
    }

    #[tokio::test]
    async fn test_steer_plan_unknown_outcome_is_a_refusal() {
        // §XVII's motion: an unmeasured outcome is an ANSWER, never an
        // HTTP 400 booked plan_error. The map cannot speak for the
        // reading yet, and the refusal says what it CAN name.
        let state = seeded_plan_state().await;
        let res = steer_plan(
            State(state),
            Json(serde_json::to_value(plan_req("nowhere", 25.0)).unwrap()),
        )
        .await
        .expect("unknown outcome must answer, not error");
        assert_eq!(res.0["status"], "refused");
        assert_eq!(res.0["reason"], "unmeasured_outcome");
        assert!(
            res.0["detail"].as_str().unwrap().contains("resolvable"),
            "the refusal lists what IS resolvable: {}",
            res.0["detail"]
        );
    }

    // ─── parse_iso_to_epoch ───────────────────────────────────────

    #[test]
    fn test_parse_naive_iso() {
        // Python datetime.isoformat() produces naive timestamps (no timezone).
        let epoch = parse_iso_to_epoch("2026-08-11T12:00:00.000000").unwrap();
        // Verify it's a reasonable epoch for 2026 (between 2025-01-01 and 2027-01-01)
        assert!(
            epoch > 1735689600.0,
            "expected > 2025-01-01 epoch, got {}",
            epoch
        );
        assert!(
            epoch < 1798761600.0,
            "expected < 2027-01-01 epoch, got {}",
            epoch
        );
    }

    #[test]
    fn test_parse_rfc3339_iso() {
        let epoch = parse_iso_to_epoch("2026-08-11T12:00:00Z").unwrap();
        assert!(epoch > 1700000000.0, "expected recent epoch, got {}", epoch);
    }

    #[test]
    fn test_parse_iso_with_offset() {
        let epoch = parse_iso_to_epoch("2026-08-11T12:00:00+00:00").unwrap();
        assert!(epoch > 1700000000.0);
    }

    #[test]
    fn test_parse_iso_garbage_fails() {
        assert!(parse_iso_to_epoch("not-a-date").is_err());
    }

    // ─── The broken-promise streak (ruled 2026-10-31 midnight) ──────

    fn streak_plan(predicted: f64, bars: f64) -> serde_json::Value {
        serde_json::json!({ "claims": [{ "predicted": predicted, "bars": bars }] })
    }

    fn undecidable_event(median: f64) -> wish_book::WalkEventRow {
        wish_book::WalkEventRow {
            tsz: 0.0,
            event: "undecidable".to_string(),
            detail: Some(serde_json::json!({
                "judged": [{ "median": median, "bar": 0.01, "n": 3 }]
            })),
        }
    }

    fn missed_event(median: f64) -> wish_book::WalkEventRow {
        wish_book::WalkEventRow {
            tsz: 0.0,
            event: "missed".to_string(),
            detail: Some(serde_json::json!({
                "judged": [{ "median": median, "bar": 0.01, "n": 3 }]
            })),
        }
    }

    #[test]
    fn promise_streak_counts_consecutive_convictions() {
        // room 16's shape: predicted 0.808 with bars 0.012, delivered
        // 0.879/0.864/0.878 — every miss outside the plan's own ruler
        let plan = streak_plan(0.808, 0.012);
        let mut evs = vec![
            wish_book::WalkEventRow {
                tsz: 0.0,
                event: "replanned".to_string(),
                detail: None,
            },
            undecidable_event(0.864),
            missed_event(0.878),
        ];
        assert_eq!(promise_streak(&evs, Some(&plan)), 2);
        evs.push(missed_event(0.879));
        assert_eq!(promise_streak(&evs, Some(&plan)), 3);
    }

    #[test]
    fn promise_streak_stops_at_the_first_honest_promise() {
        let plan = streak_plan(0.808, 0.012);
        // newest-first counting from the tail: a covered median ends it
        let evs = vec![
            missed_event(0.879),
            missed_event(0.815), // inside the plan's own ±0.012
            missed_event(0.878),
        ];
        assert_eq!(promise_streak(&evs, Some(&plan)), 1);
        // a replan between misses carries no median — not evidence of
        // promise-keeping; the conviction run continues through it
        // (room 16's interleaving: the labels interleave, the
        // evidence doesn't)
        let mut mixed = vec![
            missed_event(0.879),
            wish_book::WalkEventRow {
                tsz: 0.0,
                event: "replanned".to_string(),
                detail: None,
            },
            missed_event(0.878),
        ];
        assert_eq!(promise_streak(&mixed, Some(&plan)), 2);
        mixed.push(missed_event(0.9));
        assert_eq!(promise_streak(&mixed, Some(&plan)), 3);
    }

    #[test]
    fn promise_streak_silent_without_a_promise() {
        assert_eq!(promise_streak(&[], None), 0);
        let evs = vec![missed_event(0.99)];
        assert_eq!(promise_streak(&evs, None), 0);
        // zero bars = no ruler, no conviction
        assert_eq!(promise_streak(&evs, Some(&streak_plan(0.5, 0.0))), 0);
    }

    /// The streak's arming edge, planted exactly at the ruler's line:
    /// two breaks do not convict, three do, four still do.
    #[test]
    fn promise_broke_fires_at_three_in_a_row() {
        assert!(!promise_broke(0));
        assert!(!promise_broke(2));
        assert!(promise_broke(3));
        assert!(promise_broke(4));
    }

    /// The remeasure arming: stale map (served fingerprint matches) OR a
    /// convicted streak. A moved fingerprint with a short streak stays
    /// quiet; the streak alone arms at the edge; a Null served
    /// fingerprint is a moved map (nothing served yet).
    #[test]
    fn remeasure_arms_on_stale_map_or_convicted_streak() {
        let fp = serde_json::json!({ "curve": "abc" });
        let same = serde_json::json!({ "curve": "abc" });
        let moved = serde_json::json!({ "curve": "def" });
        assert!(remeasure_armed(&fp, &same, 0));
        assert!(!remeasure_armed(&fp, &moved, 2));
        assert!(remeasure_armed(&fp, &moved, 3));
        assert!(remeasure_armed(&fp, &moved, 5));
        assert!(!remeasure_armed(&fp, &serde_json::Value::Null, 0));
    }

    #[test]
    fn promise_streak_breaks_exactly_at_the_rulers_edge() {
        // The ruler's own edge: |median - predicted| == bars is COVERED —
        // the world agreed with the map, the conviction run ends there.
        // Dyadic values throughout, so the edge is exact in f64.
        let plan = streak_plan(0.5, 0.25);

        // one hair outside the ruler: a conviction
        assert_eq!(promise_streak(&[missed_event(0.751)], Some(&plan)), 1);

        // exactly ON the edge: covered, not a conviction — the run
        // breaks at it, and alone it counts nothing
        assert_eq!(promise_streak(&[missed_event(0.75)], Some(&plan)), 0);
        assert_eq!(
            promise_streak(&[missed_event(0.75), missed_event(0.751)], Some(&plan)),
            1,
            "a conviction then a covered reading: the streak stops at the edge"
        );

        // one hair inside: covered likewise
        assert_eq!(
            promise_streak(&[missed_event(0.749), missed_event(0.751)], Some(&plan)),
            1
        );
    }

    // ─── ProbeResultRequest deserialization ───────────────────────

    #[test]
    fn test_deserialize_probe_result_request_naive_iso() {
        // The coordinator sends datetime.isoformat() — naive ISO strings.
        let json = r#"{
            "group_id": "bench-char",
            "sender_id": "abc-123",
            "probe_param": "param_0",
            "probe_level": 50.0,
            "push_start": "2026-08-11T12:00:00.123456",
            "pause_end": "2026-08-11T12:05:00.654321",
            "convergence_fraction": 0.02
        }"#;
        let req: ProbeResultRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.probe_param, "param_0");
        assert!((req.probe_level - 50.0).abs() < 1e-9);
        assert_eq!(req.push_start, "2026-08-11T12:00:00.123456");
    }

    #[test]
    fn test_deserialize_probe_result_request_rejects_float_timestamps() {
        // If someone sends epoch floats instead of ISO strings, it must fail
        // (not silently parse a truncated float as a string).
        let json = r#"{
            "group_id": "test",
            "sender_id": "test",
            "probe_param": "param_0",
            "probe_level": 50.0,
            "push_start": 1723387200.0,
            "pause_end": 1723387500.0,
            "convergence_fraction": 0.02
        }"#;
        let result: Result<ProbeResultRequest, _> = serde_json::from_str(json);
        assert!(result.is_err(), "float timestamps must be rejected");
    }

    // ─── The probe's cut: ledger row first, midpoint as the named guess ──

    #[test]
    fn test_resolve_cut_ledger_names_the_switch() {
        // 6 push trials then 6 pause trials of unequal length: the real
        // switch sits at 6/11 of the window, a hair past the halfway
        // point. The ledger row is used as-is.
        let (push_start, pause_end) = (1000.0, 1110.0);
        let first_pause = 1060.0;
        let (cut, kind) = resolve_cut(push_start, pause_end, Some((1050.0, first_pause)));
        assert_eq!(kind, CutKind::Ledger);
        assert_eq!(cut, first_pause);
        let f = cut_fraction(push_start, pause_end, cut);
        assert!((f - 6.0 / 11.0).abs() < 1e-12);
    }

    #[test]
    fn test_resolve_cut_no_ledger_is_the_midpoint_and_says_so() {
        let (push_start, pause_end) = (1000.0, 1110.0);
        let (cut, kind) = resolve_cut(push_start, pause_end, None);
        assert_eq!(kind, CutKind::Midpoint);
        assert_eq!(cut, (push_start + pause_end) / 2.0);
        assert_eq!(cut_fraction(push_start, pause_end, cut), 0.5);
    }

    #[test]
    fn test_resolve_cut_ledger_row_outside_the_window_is_not_trusted() {
        // A row at or beyond either end leaves one pile empty — the
        // old exactness (both windows must hold samples) is kept by
        // refusing the row rather than cutting a window to nothing.
        let (push_start, pause_end) = (1000.0, 1110.0);
        for bad in [999.0, 1000.0, 1110.0, 1111.0, f64::NAN] {
            let (cut, kind) = resolve_cut(push_start, pause_end, Some((998.0, bad)));
            assert_eq!(kind, CutKind::Midpoint, "pause row at {bad}");
            assert_eq!(cut, 1055.0, "pause row at {bad}");
        }
    }

    #[test]
    fn test_cut_fraction_degenerate_window_is_half() {
        assert_eq!(cut_fraction(1000.0, 1000.0, 1000.0), 0.5);
        assert_eq!(cut_fraction(1000.0, 999.0, 999.5), 0.5);
    }

    // ─── JSON response serialization (the named-null contract) ─────

    #[test]
    fn test_delta_infinity_is_named_null_in_json() {
        // The first point on a ResponseCurve returns f64::INFINITY —
        // there is no prior grid to compare against, so there is no
        // delta to state. The answer says so: delta null plus
        // delta_state "no_prior". The old contract mapped it to
        // f64::MAX/2.0 (a finite sentinel, chosen because serde_json
        // emits Infinity as null), which printed as a 307-digit
        // decimal in coordinator logs and read as garbage data.
        let (dj, state) = delta_answer(f64::INFINITY);
        let s =
            serde_json::to_string(&serde_json::json!({"delta": dj, "delta_state": state})).unwrap();
        assert!(s.contains("\"delta\":null"), "no prior → null: {s}");
        assert!(s.contains("no_prior"), "state names it: {s}");

        // No curve at all (NAN from the callers) — same named answer.
        let (dj, state) = delta_answer(f64::NAN);
        assert!(dj.is_null() && state == "no_prior");

        // Finite delta round-trips as a number, state "finite".
        let (dj, state) = delta_answer(0.00348);
        let s =
            serde_json::to_string(&serde_json::json!({"delta": dj, "delta_state": state})).unwrap();
        assert!(
            s.parse::<serde_json::Value>().unwrap()["delta"]
                .as_f64()
                .is_some(),
            "finite delta must deserialize back as f64: {s}"
        );
        assert!(s.contains("finite"));
    }

    #[test]
    fn test_normal_delta_serializes_correctly() {
        let delta = 0.015_f64;
        let json = serde_json::to_string(&serde_json::json!({"delta": delta})).unwrap();
        assert!(json.contains("0.015"));
        assert!(!json.contains("null"));
    }

    // ─── walker fix: self-curve enters the retirement verdict ────

    use crate::probe_curves::GapInfo;

    fn gap(from: f64, to: f64, jump: f64, bars: f64, unresolved: bool, ign: f64) -> GapInfo {
        GapInfo {
            from_level: from,
            to_level: to,
            jump,
            bars_sum: bars,
            width: to - from,
            unresolved,
            ignorance: ign,
        }
    }

    fn self_out(name: &str, shift: f64, converged: bool, gaps: Vec<GapInfo>) -> SelfChannelOut {
        SelfChannelOut {
            name: name.to_string(),
            shift,
            bar: 0.02,
            converged,
            gaps,
        }
    }

    #[test]
    fn test_fold_self_bracket_joins_union_and_unstable_self_flips_key() {
        // Seed-48 tail defect: a stable-but-unresolved self curve (the
        // +0.996 step at L=100) must join the gap union so the systemtender's
        // blocking check sees it — retirement blocked via key 2.
        let mut gaps = vec![gap(0.0, 50.0, 0.006, 0.037, false, 0.003)];
        let self_o = vec![self_out(
            "objective_1",
            0.996,
            true,
            vec![gap(50.0, 100.0, 1.004, 0.041, true, 0.502)],
        )];
        let converged = fold_self_verdict(true, &mut gaps, &self_o);
        assert!(converged, "self stability alone does not flip key 1");
        assert!(
            gaps.iter().any(|g| g.unresolved && g.ignorance > 0.5),
            "the self bracket joins the union — key 2 now sees it"
        );

        // An UNSTABLE self curve flips key 1 — the positions-stillness AND.
        let mut gaps2 = vec![];
        let self_unstable = vec![self_out("objective_0", 0.3, false, vec![])];
        assert!(!fold_self_verdict(true, &mut gaps2, &self_unstable));
    }

    #[test]
    fn test_fold_self_dedups_and_keeps_neutral_on_empty() {
        let g = gap(0.0, 50.0, 0.006, 0.037, false, 0.003);
        let mut gaps = vec![g.clone()];
        let self_o = vec![self_out("objective_0", 0.01, true, vec![g.clone()])];
        let converged = fold_self_verdict(true, &mut gaps, &self_o);
        assert!(converged);
        assert_eq!(gaps.len(), 1, "identical gaps dedup across the fold");

        let mut untouched = vec![g.clone()];
        assert!(
            fold_self_verdict(true, &mut untouched, &[]),
            "empty self reads are neutral — cannot demand convergence from a curve with no rows"
        );
        assert_eq!(untouched.len(), 1);
    }

    #[test]
    fn test_self_receiver_entry_primary_and_union() {
        let self_o = vec![
            self_out(
                "objective_0",
                0.01,
                true,
                vec![gap(0.0, 50.0, 0.1, 0.04, true, 0.05)],
            ),
            self_out(
                "objective_1",
                -0.996,
                false,
                vec![gap(50.0, 100.0, 1.004, 0.041, true, 0.502)],
            ),
        ];
        let entry = self_receiver_entry(&self_o, serde_json::json!(0.25), "finite");
        assert_eq!(
            entry["primary_channel"], "objective_1",
            "primary = largest |shift|"
        );
        assert_eq!(entry["converged"], false);
        assert_eq!(entry["unresolved_gaps"], 2);
        assert_eq!(
            entry["z"], 0.0,
            "self has no z — keep the TELL line parseable"
        );
        let union = entry["gaps"].as_array().unwrap();
        assert_eq!(union.len(), 2, "per-channel gaps union, deduped");
    }

    #[test]
    fn test_assemble_walk_view_filters_and_carries_refinement() {
        let mk_entry = |sender: &str, recv: &str, param: &str, ch: &str, levels: Vec<f64>| {
            crate::probe_curves::CurveEntry {
                sender_id: sender.to_string(),
                receiver_id: recv.to_string(),
                param: param.to_string(),
                channel: ch.to_string(),
                state: crate::probe_curves::CurveState {
                    num_points: levels.len(),
                    last_delta: 0.0,
                    converged: false,
                    gaps: vec![],
                    points: levels.iter().map(|l| (*l, 0.0, 0.02)).collect(),
                },
            }
        };
        let entries = vec![
            mk_entry("S", "R1", "param_0", "objective_0", vec![0.0, 50.0]),
            mk_entry("S", "S", "param_0", "objective_0", vec![0.0, 50.0, 100.0]),
            mk_entry("S", "R1", "param_1", "objective_0", vec![50.0]),
            mk_entry("OTHER", "R1", "param_0", "objective_0", vec![0.0]),
        ];
        let view = assemble_walk_view(
            "S",
            "param_0",
            2,
            &entries,
            None,
            &crate::live_fit::Murmur::none(),
            None,
        );
        assert_eq!(view["refinement_level"], 2);
        assert!(view["aimed"].is_null(), "no alarm, nothing aimed");
        assert!(
            view["murmur"]["delta"].is_null() && view["idle_pause_secs"].is_null(),
            "the page's shape carries the murmur and the pause, null before a fit"
        );
        // an alarm's level list rides the page beside the curves
        let aimed = serde_json::json!({
            "dial": "param_0",
            "levels": [25.0, 50.0, 75.0],
            "reason": "RESIDUAL ALARM: R1 <- S",
        });
        let with = assemble_walk_view(
            "S",
            "param_0",
            2,
            &entries,
            Some(&aimed),
            &crate::live_fit::Murmur::none(),
            None,
        );
        assert_eq!(with["aimed"], aimed);
        assert_eq!(
            with["curves"].as_array().unwrap().len(),
            2,
            "the curves are unchanged"
        );
        let curves = view["curves"].as_array().unwrap();
        assert_eq!(curves.len(), 2, "only this sender's this-param curves");
        let self_curve = curves.iter().find(|c| c["receiver_id"] == "S").unwrap();
        assert_eq!(self_curve["levels"].as_array().unwrap().len(), 3);
    }
}

#[cfg(test)]
mod refusal_log_tests {
    //! One line per refused probe (2026-11-25). Room 45570732023: 135 refusals and
    //! not one line in the engine's log — the diary counted requests, not banked points.
    use super::*;

    fn line(c: RefusalCensus) -> String {
        refusal_line("dc329dda", "param_0", 75.0, 1000.0, 1014.0, 1027.0, &c)
    }

    #[test]
    fn no_rows_at_all_is_named() {
        let l = line(RefusalCensus {
            receivers_push: 0,
            receivers_pause: 0,
            rows_push: 0,
            rows_pause: 0,
            incomplete: 0,
        });
        assert!(l.contains("REFUSED"), "{l}");
        assert!(l.contains("sender=dc329dda param=param_0 level=75"), "{l}");
        assert!(
            l.contains("receivers push=0 pause=0 rows push=0 pause=0 incomplete=0"),
            "{l}"
        );
    }

    #[test]
    fn rows_in_one_window_only_are_told_from_no_rows() {
        let l = line(RefusalCensus {
            receivers_push: 5,
            receivers_pause: 0,
            rows_push: 9,
            rows_pause: 0,
            incomplete: 5,
        });
        assert!(
            l.contains("receivers push=5 pause=0 rows push=9 pause=0 incomplete=5"),
            "{l}"
        );
    }

    #[test]
    fn rows_without_usable_values_are_told_from_missing_rows() {
        // receivers seen in both windows, but no channel value survived (null readings)
        let l = line(RefusalCensus {
            receivers_push: 5,
            receivers_pause: 5,
            rows_push: 0,
            rows_pause: 0,
            incomplete: 0,
        });
        assert!(
            l.contains("receivers push=5 pause=5 rows push=0 pause=0 incomplete=0"),
            "{l}"
        );
    }

    #[test]
    fn the_line_carries_the_two_windows() {
        let l = line(RefusalCensus {
            receivers_push: 0,
            receivers_pause: 0,
            rows_push: 0,
            rows_pause: 0,
            incomplete: 0,
        });
        assert!(l.contains("window=[1000.000,1014.000,1027.000]"), "{l}");
    }
}

#[cfg(test)]
mod ensure_once_tests {
    //! The walk view's table is ensured once per process, not per read
    //! (2026-11-26). Room 45828710352: the walkers read the view several
    //! times a second and each read ran `CREATE TABLE IF NOT EXISTS` on a
    //! fresh archive connection -- 5,166 catalog statements in ten minutes,
    //! none without a room.
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn counting(runs: &AtomicUsize, fail_first: bool) -> Result<(), String> {
        let k = runs.fetch_add(1, Ordering::SeqCst) + 1;
        if fail_first && k == 1 {
            Err("archive unreachable".to_string())
        } else {
            Ok(())
        }
    }

    #[tokio::test]
    async fn the_ensure_runs_once_however_often_the_view_is_read() {
        let cell = tokio::sync::OnceCell::new();
        let runs = AtomicUsize::new(0);
        for _ in 0..3 {
            ensure_once(&cell, counting(&runs, false)).await.unwrap();
        }
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_failed_ensure_is_tried_again_on_the_next_read() {
        let cell = tokio::sync::OnceCell::new();
        let runs = AtomicUsize::new(0);
        assert!(ensure_once(&cell, counting(&runs, true)).await.is_err());
        ensure_once(&cell, counting(&runs, true)).await.unwrap();
        ensure_once(&cell, counting(&runs, false)).await.unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }
}

#[cfg(test)]
mod probe_writes_tests {
    //! The walker's answer no longer waits for the archive (2026-11-26):
    //! what a round owes the archive is collected first and written after.
    use super::*;

    fn round(adopt: Option<bool>) -> ProbeResultRequest {
        ProbeResultRequest {
            group_id: "room".to_string(),
            sender_id: "walker".to_string(),
            probe_param: "param_0".to_string(),
            probe_level: 75.0,
            push_start: "2026-11-26T13:25:00".to_string(),
            pause_end: "2026-11-26T13:25:07".to_string(),
            convergence_fraction: 0.9,
            param_range: None,
            ambience_anchor: None,
            ambience_epoch: None,
            adopt_orphans: adopt,
        }
    }

    #[test]
    fn a_round_that_banked_nothing_has_nothing_to_write() {
        assert!(ProbeWrites::for_round(&round(None)).is_empty());
    }

    #[test]
    fn a_banked_anchor_is_something_to_write() {
        let mut w = ProbeWrites::for_round(&round(None));
        w.anchors
            .push(("listener".to_string(), "objective_0".to_string(), 0.5, 0.1));
        assert!(!w.is_empty());
    }

    #[test]
    fn a_round_that_declares_the_takeover_but_banked_no_ground_owes_nothing() {
        // As before: the adoption ran only inside the ambience bank -- a
        // declared takeover with no anchor or no standing ambience did nothing.
        assert!(ProbeWrites::for_round(&round(Some(true))).is_empty());
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;

    fn row(t: f64, trial: i64) -> StreamRow {
        StreamRow {
            group_id: "g".into(),
            tender_id: "T".into(),
            trial,
            t,
            state: "hold".into(),
            dials: [("param_0".to_string(), 50.0)].into_iter().collect(),
            readings: [("objective_0".to_string(), 0.1)].into_iter().collect(),
            lease_phase: None,
        }
    }

    #[test]
    fn the_timing_line_names_its_phases_and_the_total() {
        let mut t = Timing::default();
        t.mark("cut");
        t.mark("connect");
        t.mark("answer");
        let line = t.line();
        for phase in ["cut=", " connect=", " answer=", " total="] {
            assert!(line.contains(phase), "{line}");
        }
        let ms: Vec<u128> = t.marks.iter().map(|m| m.1).collect();
        assert!(ms.windows(2).all(|w| w[0] <= w[1]), "monotone: {ms:?}");
        assert!(
            ms.iter().all(|m| *m < 1_000),
            "three marks take no time: {ms:?}"
        );
    }

    #[tokio::test]
    async fn a_posted_row_lands_in_a_bounded_buffer_and_the_view_reports_health() {
        let state = Arc::new(AppState::new(TrialReader::from_env()));
        for i in 0..3_000 {
            let res = post_stream(State(state.clone()), Json(row(i as f64 * 0.375, i))).await;
            assert!(res.unwrap().0["ok"].as_bool().unwrap());
        }
        let view = get_stream(
            State(state.clone()),
            Path("T".into()),
            Query(StreamViewParams {
                group: Some("g".into()),
                last: Some(3),
            }),
        )
        .await;
        assert_eq!(view["count"].as_u64(), Some(STREAM_MAX_ROWS as u64));
        assert_eq!(view["last"].as_array().unwrap().len(), 3);
        let gap = view["max_gap_s"].as_f64().unwrap();
        assert!((gap - 0.375).abs() < 1e-6, "max gap {gap}");
        let first_t = view["first_t"].as_f64().unwrap();
        let last_t = view["last_t"].as_f64().unwrap();
        assert!(
            last_t - first_t <= STREAM_MAX_AGE_SECS,
            "age span {}",
            last_t - first_t
        );

        // a late row is a gap, not a rewind
        let before = view["count"].as_u64().unwrap();
        let view = get_stream(
            State(state.clone()),
            Path("T".into()),
            Query(StreamViewParams {
                group: Some("g".into()),
                last: None,
            }),
        )
        .await;
        let _ = post_stream(State(state.clone()), Json(row(1.0, -1))).await;
        let after = get_stream(
            State(state),
            Path("T".into()),
            Query(StreamViewParams {
                group: Some("g".into()),
                last: None,
            }),
        )
        .await;
        assert_eq!(after["count"].as_u64(), Some(before));
        assert_eq!(
            after["last_t"].as_f64(),
            view["last_t"].as_f64(),
            "a late row never becomes the newest"
        );
        assert_eq!(view["tender"].as_str(), Some("T"));
    }

    #[tokio::test]
    async fn a_row_without_identity_is_refused_and_an_unknown_tender_is_empty() {
        let state = Arc::new(AppState::new(TrialReader::from_env()));
        let bad = post_stream(
            State(state.clone()),
            Json(StreamRow {
                t: f64::NAN,
                ..row(0.0, 0)
            }),
        )
        .await;
        assert!(bad.is_err());
        let view = get_stream(
            State(state),
            Path("nobody".into()),
            Query(StreamViewParams {
                group: None,
                last: None,
            }),
        )
        .await;
        assert_eq!(view["count"].as_u64(), Some(0));
    }
}

#[cfg(test)]
mod alarm_tests {
    //! The alarm's doors (keeping chain 2): `GET /fit/{tender}` carries the CUSUM's
    //! state per relationship and the latched alarms; the walk view carries the aimed
    //! levels while an alarm on its dial stands. The world is the chain-0 proof's,
    //! flown through the stream buffers (`live_fit::bench_world`), the edge node-1 →
    //! node-6 inverted at 420 s.
    use super::*;
    use crate::live_fit::bench_world::{fly_flipped, fly_world_noise, tender, until, World, N};

    fn fit_query(group: &str) -> Query<FitViewParams> {
        Query(FitViewParams {
            group: Some(group.to_string()),
            reading: None,
            notice_within_secs: None,
            hold_horizon_secs: None,
            false_alarms_per_hour: None,
            k: None,
        })
    }

    fn walk_query(group: &str) -> Query<WalkViewParams> {
        Query(WalkViewParams {
            param: "param_0".to_string(),
            group: Some(group.to_string()),
        })
    }

    async fn seeded() -> Arc<AppState> {
        let state = Arc::new(AppState::new(TrialReader::from_env()));
        let (stream, _) = fly_flipped(2.0, 456.0, 420.0);
        *state.stream.write().await = until(&stream, 450.0);
        state
    }

    /// The noise-jump world: every tender's reading noise ×3 from 420 s on, no flip.
    async fn seeded_noise_jump() -> Arc<AppState> {
        let state = Arc::new(AppState::new(TrialReader::from_env()));
        let (stream, _) = fly_world_noise(
            &World::mesh(),
            2.0,
            456.0,
            None,
            None,
            None,
            Some((420.0, 3.0)),
            N - 1,
        );
        *state.stream.write().await = until(&stream, 450.0);
        state
    }

    #[tokio::test]
    async fn the_fit_view_carries_the_cusum_state_and_the_latched_alarm() {
        let state = seeded().await;
        // the walk view is the latch's door: read once, the episode is held
        let _ = walk_view(State(state.clone()), Path(tender(0)), walk_query("g")).await;
        assert_eq!(state.alarms.read().await.len(), 1);
        let v = get_fit(State(state.clone()), Path(tender(N - 1)), fit_query("g"))
            .await
            .unwrap()
            .0;
        assert_eq!(v["tender"], tender(N - 1));
        assert_eq!(
            v["alarm"]["reference"][1], v["alarm"]["detection"][0],
            "the reference ends where the detection begins"
        );
        let rels = v["fits"][0]["relationships"].as_array().unwrap();
        let r0 = rels.iter().find(|r| r["dial_tender"] == tender(0)).unwrap();
        assert_eq!(r0["cusum"]["last"]["direction"], "down");
        assert!(r0["cusum"]["last"]["at"].as_f64().unwrap() >= 420.0);
        let alarms = v["alarms"].as_array().unwrap();
        assert_eq!(alarms.len(), 1, "one episode latched");
        assert_eq!(alarms[0]["listener"], tender(N - 1));
        assert_eq!(alarms[0]["dial_tender"], tender(0));
        assert!(alarms[0]["latched_at"].as_f64().unwrap() > 0.0);
        assert_eq!(state.alarms.read().await.len(), 1);

        // the fit view never latches: its own findings leave the latch exactly as
        // the walk view left it — and a read with ad-hoc wants rewrites nothing held
        let before = state.alarms.read().await.len();
        let held_before =
            state
                .alarms
                .read()
                .await
                .active_for_listener("g", &tender(N - 1), wall_now(), 90.0);
        let again = get_fit(State(state.clone()), Path(tender(N - 1)), fit_query("g"))
            .await
            .unwrap()
            .0;
        assert_eq!(again["alarms"].as_array().unwrap().len(), 1);
        assert_eq!(state.alarms.read().await.len(), before);
        let _ = get_fit(
            State(state.clone()),
            Path(tender(N - 1)),
            Query(FitViewParams {
                notice_within_secs: Some(5.0),
                hold_horizon_secs: None,
                ..fit_query("g").0
            }),
        )
        .await
        .unwrap()
        .0;
        let held =
            state
                .alarms
                .read()
                .await
                .active_for_listener("g", &tender(N - 1), wall_now(), 90.0);
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].at, v["alarms"][0]["at"].as_f64().unwrap());
        assert_eq!(
            held[0], held_before[0],
            "the held episode keeps every number the walk view latched"
        );

        // a listener nobody alarmed: the state is there, the latch is empty for it
        let quiet = get_fit(State(state.clone()), Path(tender(2)), fit_query("g"))
            .await
            .unwrap()
            .0;
        assert!(quiet["alarms"].as_array().unwrap().is_empty());
        assert!(quiet["fits"][0]["relationships"][0]["cusum"].is_object());

        // no rows: no alarm block, no episodes; the k=0 refusal stands
        let nobody = get_fit(
            State(state.clone()),
            Path("nobody".to_string()),
            fit_query("g"),
        )
        .await
        .unwrap()
        .0;
        assert!(nobody["alarm"].is_null());
        assert!(nobody["alarms"].as_array().unwrap().is_empty());
        let refused = get_fit(
            State(state),
            Path(tender(N - 1)),
            Query(FitViewParams {
                k: Some(0.0),
                ..fit_query("g").0
            }),
        )
        .await;
        assert!(refused.is_err());
    }

    #[tokio::test]
    async fn the_door_shows_the_unit_the_gate_and_the_regime() {
        // the flipped world: the doors carry the unit, the gate's bars (the
        // scatter bar and the t bar) with the move's t and the window's own
        // noise scale, the regime finding with its bar, the state's scale band,
        // and per relationship the hold flag and the excitation — and the mean
        // share and the lean are gone
        let state = seeded().await;
        let v = get_fit(State(state.clone()), Path(tender(N - 1)), fit_query("g"))
            .await
            .unwrap()
            .0;
        assert_eq!(v["alarm"]["unit"], "sigma_short");
        assert_eq!(
            v["alarm"]["gate"]["gate_z"].as_f64(),
            Some(live_fit::GATE_Z)
        );
        assert!(
            v["alarm"]["regime"].is_object(),
            "{:?}",
            v["alarm"]["regime"]
        );
        assert!(
            v["alarm"]["regime"]["bar"].is_number(),
            "the finding's bar is in the view: {}",
            v["alarm"]["regime"]
        );
        let rels = v["fits"][0]["relationships"].as_array().unwrap();
        let r0 = rels.iter().find(|r| r["dial_tender"] == tender(0)).unwrap();
        assert_eq!(r0["cusum"]["gate"]["held"], false, "no jump: nothing held");
        assert!(r0["cusum"]["excitation"].as_f64().unwrap() > 0.0);
        for key in [
            "ratio",
            "t",
            "t_bar",
            "sigma_hat",
            "scatter_bar",
            "n_eff",
            "n_rows_eff",
            "secs_x2",
        ] {
            assert!(
                r0["cusum"]["gate"][key].is_number(),
                "gate.{key}: {}",
                r0["cusum"]["gate"]
            );
        }
        for key in ["mean_share", "mean_share_bar", "lean", "lean_bar"] {
            assert!(
                r0["cusum"]["gate"].get(key).is_none(),
                "gate.{key} survives: {}",
                r0["cusum"]["gate"]
            );
        }
        for key in ["band_centre", "band_half"] {
            assert!(r0["cusum"][key].is_number(), "cusum.{key}: {}", r0["cusum"]);
        }
        let t = r0["cusum"]["gate"]["t"].as_f64().unwrap();
        let t_bar = r0["cusum"]["gate"]["t_bar"].as_f64().unwrap();
        assert!(
            t.abs() > t_bar,
            "the moved edge's t clears the bar: {t} vs {t_bar}"
        );

        // world 5 — the noise jump, no flip: every edge held (the numbers say
        // why — wide, and the mean within five standard errors of the current
        // noise), and the walk view aims nothing (the held edges never reach
        // the latch)
        let state = seeded_noise_jump().await;
        let v = get_fit(State(state.clone()), Path(tender(N - 1)), fit_query("g"))
            .await
            .unwrap()
            .0;
        let rels = v["fits"][0]["relationships"].as_array().unwrap();
        let r0 = rels.iter().find(|r| r["dial_tender"] == tender(0)).unwrap();
        // the unit's floor shrank the jump's z's (|gain|·1/√12 over σ_fit on
        // these edges): the hold stands — the bars are derived from the
        // circumstances and moved with it — and the jump's noise scale reads
        // smaller against the floored unit
        assert_eq!(r0["cusum"]["gate"]["held"], true);
        assert!(
            r0["cusum"]["gate"]["ratio"].as_f64().unwrap()
                > r0["cusum"]["gate"]["scatter_bar"].as_f64().unwrap(),
            "{}",
            r0["cusum"]["gate"]
        );
        assert!(
            r0["cusum"]["gate"]["t"].as_f64().unwrap().abs()
                < r0["cusum"]["gate"]["t_bar"].as_f64().unwrap(),
            "noise is within the bar: {}",
            r0["cusum"]["gate"]
        );
        // the window's own noise scale reads the jump, in floored z units:
        // ≈ 3·σ_fit/unit — the floor divided it down from the bare ×3
        let sigma_hat = r0["cusum"]["gate"]["sigma_hat"].as_f64().unwrap();
        assert!(
            (sigma_hat - 1.7).abs() < 0.6,
            "σ̂ {sigma_hat} under a ×3 jump, in floored z units"
        );
        assert!(r0["cusum"]["gate"]["secs_x2"].as_f64().unwrap() > 0.0);
        let walk = walk_view(State(state.clone()), Path(tender(0)), walk_query("g")).await;
        assert!(walk["aimed"].is_null(), "{:?}", walk["aimed"]);
    }

    #[tokio::test]
    async fn the_walk_view_carries_the_aimed_levels_while_the_alarm_stands() {
        let state = seeded().await;
        let view = walk_view(State(state.clone()), Path(tender(0)), walk_query("g")).await;
        assert_eq!(view["sender_id"], tender(0));
        assert_eq!(view["param"], "param_0");
        assert_eq!(view["curves"].as_array().unwrap().len(), 0);
        let aimed = &view["aimed"];
        assert_eq!(aimed["dial"], "param_0");
        let levels = aimed["levels"].as_array().unwrap();
        assert_eq!(levels.len(), 3, "{aimed}");
        let (l0, l1, l2) = (
            levels[0].as_f64().unwrap(),
            levels[1].as_f64().unwrap(),
            levels[2].as_f64().unwrap(),
        );
        assert!((l1 - 50.0).abs() < 0.5, "the rest {l1}");
        assert!(
            (l2 - l0 - 4.0).abs() < 0.5,
            "the murmur's amplitude as the chip: {l0} ..= {l2}"
        );
        assert!(l0 < l1 && l1 < l2);
        let reason = aimed["reason"].as_str().unwrap();
        assert!(
            reason.contains(&tender(N - 1)) && reason.contains(&tender(0)),
            "{reason}"
        );
        assert_eq!(aimed["alarm"]["direction"], "down");

        // another dial: nothing aimed
        let other = walk_view(State(state.clone()), Path(tender(3)), walk_query("g")).await;
        assert!(other["aimed"].is_null());
        // another group: nothing aimed
        let wrong = walk_view(State(state.clone()), Path(tender(0)), walk_query("default")).await;
        assert!(wrong["aimed"].is_null());
        // read again: the same episode holds, the latch never grows
        let again = walk_view(State(state.clone()), Path(tender(0)), walk_query("g")).await;
        assert_eq!(again["aimed"]["dial"], "param_0");
        assert_eq!(again["aimed"]["alarm"]["listener"], tender(N - 1));
        assert_eq!(state.alarms.read().await.len(), 1);
    }

    #[tokio::test]
    async fn the_door_says_when_the_alarm_is_still_forming_and_names_the_dials_it_cannot_see() {
        // FORMING: the listener's rows begin inside the reference window — every
        // cross relationship without a CUSUM (no gate to read), its why saying how
        // far, the number on the row and the count in the alarm block; nothing
        // latched
        let state = Arc::new(AppState::new(TrialReader::from_env()));
        let (stream, _) = fly_flipped(2.0, 480.0, 420.0);
        *state.stream.write().await = until(&stream, 150.0);
        let v = get_fit(State(state.clone()), Path(tender(N - 1)), fit_query("g"))
            .await
            .unwrap()
            .0;
        let forming = v["alarm"]["forming"]
            .as_u64()
            .expect("alarm.forming is a number");
        assert!(forming > 0, "{}", v["alarm"]);
        let rels = v["fits"][0]["relationships"].as_array().unwrap();
        let r0 = rels.iter().find(|r| r["dial_tender"] == tender(0)).unwrap();
        assert!(r0["cusum"].is_null(), "{}", r0);
        assert!(r0["why"].as_str().unwrap().contains("forming"), "{}", r0);
        assert!(r0["forming"].is_number(), "{}", r0);
        assert!(v["alarms"].as_array().unwrap().is_empty());
        assert_eq!(state.alarms.read().await.len(), 0);

        // ABSENCE: tender 4 went silent at 250 s — neither the reference window
        // [260, 320) nor the map's [290, 350) holds a row of it, and the view still
        // carries its row, saying why
        let state = Arc::new(AppState::new(TrialReader::from_env()));
        let mut stream = until(&stream, 350.0);
        let buf = stream.get_mut(&("g".to_string(), tender(4))).unwrap();
        let rows: Vec<StreamRow> = buf.window(f64::NEG_INFINITY, 250.0);
        *buf = TenderBuffer::new(tender(4), usize::MAX, f64::INFINITY);
        for r in rows {
            buf.push(r);
        }
        let last = buf.last().unwrap().t;
        *state.stream.write().await = stream;
        let v = get_fit(State(state), Path(tender(0)), fit_query("g"))
            .await
            .unwrap()
            .0;
        let rels = v["fits"][0]["relationships"].as_array().unwrap();
        let r4 = rels
            .iter()
            .find(|r| r["dial_tender"] == tender(4))
            .expect("the silent dial is in the view");
        assert!(r4["cusum"].is_null(), "{}", r4);
        assert!(r4["forming"].is_null(), "{}", r4);
        let why = r4["why"].as_str().unwrap();
        assert!(
            why.starts_with("no rows over the reference window: last row at"),
            "{why}"
        );
        assert!(why.ends_with(&format!("{last:.1}")), "{why}");
        assert_eq!(v["alarm"]["forming"], 0);
    }

    #[tokio::test]
    async fn the_walk_view_page_carries_murmur_and_idle_pause_secs_and_null_before_the_first_fit() {
        // before the first fit: an empty stream — the page's shape carries both, nulls
        // across, nothing aimed
        let state = Arc::new(AppState::new(TrialReader::from_env()));
        let v = walk_view(State(state.clone()), Path(tender(0)), walk_query("g")).await;
        assert!(v["aimed"].is_null());
        assert!(v["murmur"]["delta"].is_null(), "{}", v["murmur"]);
        assert!(v["murmur"]["floor"].is_null(), "{}", v["murmur"]);
        assert!(v["murmur"]["ceiling"].is_null(), "{}", v["murmur"]);
        assert!(v["murmur"]["refusal"].is_null(), "{}", v["murmur"]);
        assert!(v["idle_pause_secs"].is_null(), "{}", v["idle_pause_secs"]);

        // the bench world flown: the page derives both — the ripple is the ceiling,
        // the pause the order's figure
        let state = seeded().await;
        let v = walk_view(State(state.clone()), Path(tender(0)), walk_query("g")).await;
        let m = &v["murmur"];
        let delta = m["delta"]
            .as_f64()
            .expect("the murmur derives on the bench");
        assert!(delta.is_finite() && delta > 0.0, "{m}");
        assert_eq!(
            m["delta"], m["ceiling"],
            "the admissible ripple is the ceiling: {m}"
        );
        let floor = m["floor"].as_f64().expect("the floor is on the page");
        assert!(floor <= delta, "{m}");
        assert!(
            m["refusal"].is_null(),
            "the bench's floor fits under its ceiling: {m}"
        );
        let pause = v["idle_pause_secs"].as_f64().expect("the pause derives");
        assert_eq!(pause, 2.0, "the order's figure: {pause}");
        // the top node — nobody hears its dial; its own evaluation paces its page
        let top = walk_view(State(state.clone()), Path(tender(N - 1)), walk_query("g")).await;
        assert_eq!(
            top["idle_pause_secs"].as_f64(),
            Some(2.0),
            "the top node's page: {}",
            top["idle_pause_secs"]
        );
    }
}
