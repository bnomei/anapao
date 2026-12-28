//! Step engine that advances a compiled scenario under a seeded run config.
//!
//! Owns per-run state (node values, metrics, variables, delays/queues), evaluates
//! edges and expressions, applies capacity/backpressure rules, samples stochastic
//! variable and gate draws from salted RNGs, and optionally streams ordered run
//! events. Callers should prefer [`crate::Simulator`]; this module is the
//! execution core used by single-run and batch paths.

use std::collections::{BTreeMap, VecDeque};

use smallvec::SmallVec;

use crate::error::RunError;
use crate::events::{
    EventSink, EventSinkError, MetricSnapshotEvent, RunEvent, StepEndEvent, StepStartEvent,
    TransferEvent,
};
use crate::expr::{ExprError, Program};
use crate::plan::{
    CompiledEdge, CompiledTransfer, ControlGroup, Controller, EdgeIndex, EndCondition, FireRule,
    FormulaInput, NodeIndex, ResourceEdge, RoutingPlan, TimelineNodeKind, TransferControl,
    TriggerTarget,
};
use crate::rng::{rng_from_seed, BaseRng};
use crate::stochastic::{
    chance_sampler, sample_closed_interval, sample_from_list, sample_from_matrix,
    weighted_index_sampler, ChanceSampler, WeightedIndexSampler,
};
use crate::types::{
    AggregationConfig, CaptureConfig, CaptureSchedule, MetricKey, NodeSnapshot, RunConfig,
    RunReport, Selection, SeriesPoint, SeriesTable, TransferRecord, VariableRuntimeConfig,
    VariableSnapshot, VariableSourceSpec, VariableUpdateTiming,
};
use crate::CompiledScenario;

const VALUE_SCALE: f64 = 1_000_000.0;
/// Largest magnitude whose product with [`VALUE_SCALE`] stays below 2^53.
const WHOLE_NUMBER_LIMIT: f64 = 9.0e9;
/// 1.5 * 2^52: adding and subtracting it rounds a small value to an integer.
const WHOLE_SNAP: f64 = 6_755_399_441_055_744.0;
/// 2^52: floats this large have no fractional part.
const FRACTION_LIMIT: f64 = 4_503_599_627_370_496.0;
const VARIABLE_RNG_SALT: u64 = 0xA11C_E5E0_0023_0001;
const GATE_RNG_SALT: u64 = 0xA11C_E5E0_0023_0002;

#[derive(Debug, Clone, PartialEq)]
/// Mutable step-local inventory for one run: step counter and node values.
pub(crate) struct EngineState {
    pub step: u64,
    pub node_values: Vec<f64>,
}

impl EngineState {
    fn node_value(&self, node: NodeIndex) -> f64 {
        canonicalize_float(self.node_values[node.value()])
    }
}

/// Working memory of one run. A batch reuses it for all runs of its scenario.
#[derive(Debug)]
pub(crate) struct Workspace {
    state: EngineState,
    transfer_phase: TransferPhase,
    timeline: TimelineRuntimeState,
    /// Last sample per variable source, in source-name order; `None` until first
    /// sampled.
    variables: Vec<Option<f64>>,
    /// What state connections add to each node at the end of a step.
    deltas: Vec<f64>,
    /// Whether the last run touched a random stream. If not, its seed had no effect.
    pub(crate) drew_random: bool,
}

impl Workspace {
    pub(crate) fn new(compiled: &CompiledScenario) -> Self {
        let node_count = compiled.node_count();
        Self {
            state: EngineState { step: 0, node_values: Vec::with_capacity(node_count) },
            transfer_phase: TransferPhase::new(compiled),
            timeline: TimelineRuntimeState::new(compiled),
            variables: vec![None; compiled.variables().sources.len()],
            deltas: match compiled.routing().node_modifiers() {
                [] => Vec::new(),
                _ => vec![0.0; node_count],
            },
            drew_random: false,
        }
    }

    /// Returns to the state before the first step.
    fn reset(&mut self, compiled: &CompiledScenario) {
        self.state.step = 0;
        self.state.node_values.clear();
        self.state.node_values.extend_from_slice(compiled.initial_values());
        self.transfer_phase.settled.fill([0; 4]);
        self.timeline.reset(&self.state);
        self.variables.fill(None);
    }
}

/// Private retention sink for the single shared simulation transition loop.
///
/// It owns the full single-run report shape while keeping capture policy decisions
/// separate from event emission. Transfer records are retained only when selected;
/// each step's transient records remain available long enough for live events.
struct FullReportCollector<'a> {
    capture: &'a CaptureConfig,
    report: RunReport,
    last_captured_step: Option<u64>,
    /// Selected nodes in node order.
    nodes: Vec<usize>,
    /// Selected metrics' nodes and points, in metric-key order.
    series: Vec<(NodeIndex, Vec<SeriesPoint>)>,
    step_transfers: Vec<TransferRecord>,
    emit_transfers: bool,
}

trait RunCollector {
    type Output;

    fn wants_transfer_records(&self) -> bool;
    fn record_transfer(&mut self, transfer: TransferRecord);
    fn capture_step(
        &mut self,
        compiled: &CompiledScenario,
        state: &EngineState,
        runtime_variables: &[Option<f64>],
        force: bool,
    );
    fn captures_final(&self) -> bool;
    fn drain_step_transfers(&mut self) -> impl Iterator<Item = TransferRecord>;
    fn finish(
        self,
        compiled: &CompiledScenario,
        state: &EngineState,
        completed: bool,
    ) -> Self::Output;
}

impl<'a> FullReportCollector<'a> {
    fn new(compiled: &CompiledScenario, config: &'a RunConfig, emit_transfers: bool) -> Self {
        let capture = &config.capture;
        let nodes = match capture.nodes() {
            Selection::None => Vec::new(),
            Selection::All => (0..compiled.node_count()).collect(),
            Selection::Only(nodes) => {
                nodes.iter().filter_map(|node_id| compiled.node_index(node_id)).collect()
            }
        };
        let series = match capture.metrics() {
            Selection::None => Vec::new(),
            Selection::All => {
                compiled.tracked_metric_nodes().iter().map(|node| (*node, Vec::new())).collect()
            }
            Selection::Only(metrics) => metrics
                .iter()
                .filter_map(|metric| compiled.metric_node_index(metric))
                .map(|node| (NodeIndex::new(node), Vec::new()))
                .collect(),
        };
        Self {
            capture,
            report: RunReport::new(compiled.scenario_id().clone(), config.seed),
            last_captured_step: None,
            nodes,
            series,
            step_transfers: Vec::new(),
            emit_transfers,
        }
    }
}

impl RunCollector for FullReportCollector<'_> {
    type Output = RunReport;

    fn capture_step(
        &mut self,
        compiled: &CompiledScenario,
        state: &EngineState,
        runtime_variables: &[Option<f64>],
        force: bool,
    ) {
        if !should_capture(self.capture.schedule(), state.step, force)
            || self.last_captured_step == Some(state.step)
        {
            return;
        }
        self.last_captured_step = Some(state.step);

        // Every snapshot holds the same keys, so later ones copy the previous map.
        if !self.nodes.is_empty() {
            let node_values =
                self.nodes.iter().map(|index| canonicalize_float(state.node_values[*index]));
            let values = match self.report.node_snapshots.last() {
                Some(previous) => map_with_values(&previous.values, node_values),
                None => {
                    let node_ids = compiled.node_ids();
                    self.nodes
                        .iter()
                        .map(|index| node_ids[*index].clone())
                        .zip(node_values)
                        .collect()
                }
            };
            self.report.node_snapshots.push(NodeSnapshot { step: state.step, values });
        }

        if !runtime_variables.is_empty() && !self.capture.variables().is_none() {
            let names = compiled.variables().sources.keys();
            let sampled = names.zip(runtime_variables).filter_map(|(name, value)| {
                let value = value.filter(|_| selected(self.capture.variables(), name))?;
                Some((name, canonicalize_float(value)))
            });
            // The first refresh settles which variables ever get a value.
            let values = match self.report.variable_snapshots.last() {
                Some(previous) => {
                    map_with_values(&previous.values, sampled.map(|(_, value)| value))
                }
                None => sampled.map(|(name, value)| (name.clone(), value)).collect(),
            };
            if !values.is_empty() {
                self.report.variable_snapshots.push(VariableSnapshot { step: state.step, values });
            }
        }

        for (node, points) in &mut self.series {
            let value = canonicalize_float(state.node_value(*node));
            points.push(SeriesPoint::new(state.step, value));
        }
    }

    fn captures_final(&self) -> bool {
        captures_final(self.capture.schedule())
    }

    fn drain_step_transfers(&mut self) -> impl Iterator<Item = TransferRecord> {
        self.step_transfers.drain(..)
    }

    fn finish(
        mut self,
        compiled: &CompiledScenario,
        state: &EngineState,
        completed: bool,
    ) -> RunReport {
        self.report.steps_executed = state.step;
        self.report.completed = completed;
        let node_values = state.node_values.iter().map(|value| canonicalize_float(*value));
        self.report.final_node_values = match self.report.node_snapshots.last() {
            Some(snapshot) if matches!(self.capture.nodes(), Selection::All) => {
                map_with_values(&snapshot.values, node_values)
            }
            _ => compiled.node_ids().iter().cloned().zip(node_values).collect(),
        };
        self.report.final_metrics = metric_map(compiled, state);
        if self.last_captured_step.is_some() {
            let mut add_table =
                |(metric, (_, points)): (&MetricKey, (NodeIndex, Vec<SeriesPoint>))| {
                    let table = SeriesTable { metric: metric.clone(), points };
                    self.report.series.insert(metric.clone(), table);
                };
            match self.capture.metrics() {
                Selection::None => {}
                Selection::All => {
                    compiled.tracked_metrics().iter().zip(self.series).for_each(&mut add_table);
                }
                Selection::Only(metrics) => {
                    metrics.iter().zip(self.series).for_each(&mut add_table);
                }
            }
        }
        self.report
    }

    fn wants_transfer_records(&self) -> bool {
        self.emit_transfers || !self.capture.transfers().is_none()
    }

    fn record_transfer(&mut self, transfer: TransferRecord) {
        let retained = selected(self.capture.transfers(), &transfer.edge_id);
        match (retained, self.emit_transfers) {
            (true, true) => {
                self.report.transfers.push(transfer.clone());
                self.step_transfers.push(transfer);
            }
            (true, false) => self.report.transfers.push(transfer),
            (false, true) => self.step_transfers.push(transfer),
            (false, false) => {}
        }
    }
}

/// Private compact batch result produced by the shared engine loop.
///
/// Unlike [`RunReport`], this deliberately has no snapshots, transfers, or
/// identifiers. Batch aggregation needs only final metadata plus the metric
/// observations, and parallel workers must not contend for shared metric keys.
#[derive(Debug)]
pub(crate) struct BatchSample {
    pub(crate) seed: u64,
    pub(crate) completed: bool,
    pub(crate) steps_executed: u64,
    pub(crate) rows: SampledRows,
}

/// Metric observations of one run: one row of values per captured step, with
/// columns in [`ResolvedMetrics`] order.
#[derive(Debug, Default)]
pub(crate) struct SampledRows {
    pub(crate) steps: Vec<u64>,
    pub(crate) values: Vec<f64>,
    /// Final value of every tracked metric, in metric-key order.
    pub(crate) finals: Vec<f64>,
}

/// Batch-only metric selection resolved from the immutable compiled plan before
/// any seed starts, in metric-key order. Keeping this private prevents the
/// compiled-plan lookup from leaking into the per-step compact collector path.
#[derive(Debug)]
pub(crate) struct ResolvedMetrics(Vec<(MetricKey, ResolvedMetricSource)>);

#[derive(Debug, Clone, Copy)]
enum ResolvedMetricSource {
    /// Tracked metrics are rounded once as a metric and again when captured.
    /// The second rounding can still move values beyond about 4.5e9.
    Tracked(NodeIndex),
    Node(NodeIndex),
}

impl ResolvedMetrics {
    pub(crate) fn into_keys(self) -> impl ExactSizeIterator<Item = MetricKey> {
        self.0.into_iter().map(|(metric, _)| metric)
    }

    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }
}

/// Private compact collector for batch aggregation.
///
/// It is intentionally separate from `FullReportCollector`: batch execution
/// never allocates report-only diagnostics that it would immediately discard.
struct BatchSampleCollector<'a> {
    aggregation: &'a AggregationConfig,
    metrics: &'a ResolvedMetrics,
    rows: SampledRows,
    seed: u64,
}

impl RunCollector for BatchSampleCollector<'_> {
    type Output = BatchSample;

    fn capture_step(
        &mut self,
        _compiled: &CompiledScenario,
        state: &EngineState,
        _runtime_variables: &[Option<f64>],
        force: bool,
    ) {
        if self.metrics.0.is_empty()
            || !should_capture(self.aggregation.schedule(), state.step, force)
            || self.rows.steps.last() == Some(&state.step)
        {
            return;
        }

        self.rows.steps.push(state.step);
        self.rows.values.extend(self.metrics.0.iter().map(|(_, source)| match *source {
            ResolvedMetricSource::Tracked(node) => canonicalize_float(state.node_value(node)),
            ResolvedMetricSource::Node(node) => state.node_value(node),
        }));
    }

    fn captures_final(&self) -> bool {
        captures_final(self.aggregation.schedule())
    }

    fn drain_step_transfers(&mut self) -> impl Iterator<Item = TransferRecord> {
        std::iter::empty()
    }

    fn finish(
        mut self,
        compiled: &CompiledScenario,
        state: &EngineState,
        completed: bool,
    ) -> BatchSample {
        self.rows.finals.extend(tracked_metric_values(compiled, state).map(|(_, value)| value));
        BatchSample { seed: self.seed, completed, steps_executed: state.step, rows: self.rows }
    }

    fn wants_transfer_records(&self) -> bool {
        false
    }

    fn record_transfer(&mut self, _transfer: TransferRecord) {}
}

#[derive(Debug)]
struct VariableRuntimeState<'a> {
    config: &'a VariableRuntimeConfig,
    values: &'a mut [Option<f64>],
    rng: LazyRng,
}

impl VariableRuntimeState<'_> {
    fn refresh_initial(&mut self) {
        if matches!(self.config.update_timing, VariableUpdateTiming::RunStart) {
            self.refresh_all();
        }
    }

    fn refresh_for_step(&mut self, _step: u64) {
        if !self.values.is_empty()
            && matches!(self.config.update_timing, VariableUpdateTiming::EveryStep)
        {
            self.refresh_all();
        }
    }

    fn refresh_all(&mut self) {
        for (slot, source) in self.values.iter_mut().zip(self.config.sources.values()) {
            if let Some(value) = sample_variable_source(source, &mut self.rng) {
                *slot = Some(canonicalize_float(value));
            }
        }
    }
}

/// Random stream that is seeded on its first use; most runs never draw.
#[derive(Debug)]
struct LazyRng {
    seed: u64,
    rng: Option<BaseRng>,
}

impl LazyRng {
    fn new(seed: u64) -> Self {
        Self { seed, rng: None }
    }

    fn get(&mut self) -> &mut BaseRng {
        self.rng.get_or_insert_with(|| rng_from_seed(self.seed))
    }
}

#[derive(Debug)]
struct GateRuntimeState {
    rng: LazyRng,
    /// Weighted round-robin history per gate node.
    balancers: BTreeMap<usize, Balancer>,
    /// Weights and sampling table of each gate node's last weighted routing.
    samplers: BTreeMap<usize, (LaneWeights, WeightedIndexSampler)>,
}

type LaneWeights = SmallVec<[f64; 8]>;

/// Scores of the lanes one gate last routed through.
#[derive(Debug, Default)]
struct Balancer {
    edges: Vec<Option<EdgeIndex>>,
    scores: Vec<f64>,
}

impl Balancer {
    /// Takes over new lanes: ones that sat out keep no history, new ones start at zero.
    fn follow(&mut self, lanes: &[GateRoutingLane]) {
        if self.edges.iter().copied().eq(lanes.iter().map(GateRoutingLane::edge)) {
            return;
        }
        let edges = lanes.iter().map(GateRoutingLane::edge).collect::<Vec<_>>();
        self.scores = edges
            .iter()
            .map(|edge| {
                let known = self.edges.iter().position(|key| key == edge);
                known.map_or(0.0, |position| self.scores[position])
            })
            .collect();
        self.edges = edges;
    }

    /// Whether `tokens` picks only ever produce small whole scores, which neither
    /// rounding nor the tie margin can affect.
    fn stays_whole(&self, lanes: &[GateRoutingLane], total_weight: f64, tokens: u64) -> bool {
        let largest = self.scores.iter().fold(0.0, |largest: f64, score| largest.max(score.abs()));
        largest + tokens as f64 * total_weight <= WHOLE_NUMBER_LIMIT
            && self.scores.iter().all(|score| is_small_whole(*score))
            && lanes.iter().all(|lane| is_small_whole(lane.weight))
    }
}

impl GateRuntimeState {
    fn from_seed(seed: u64) -> Self {
        Self {
            rng: LazyRng::new(seed ^ GATE_RNG_SALT),
            balancers: BTreeMap::new(),
            samplers: BTreeMap::new(),
        }
    }

    /// Resolves what every token of one routing pass shares: weights and tables.
    fn picker(
        &mut self,
        gate: usize,
        mode: GateRoutingMode,
        lanes: &[GateRoutingLane],
        tokens: u64,
    ) -> GatePicker<'_> {
        match mode {
            GateRoutingMode::Deterministic => {
                let total_weight = total_lane_weight(lanes);
                if !total_weight.is_finite() || total_weight <= 0.0 {
                    return GatePicker::Closed;
                }

                let balancer = self.balancers.entry(gate).or_default();
                balancer.follow(lanes);
                let whole = balancer.stays_whole(lanes, total_weight, tokens);
                GatePicker::Balanced { scores: &mut balancer.scores, total_weight, whole }
            }
            GateRoutingMode::Chance => self.chance_picker(gate, lanes),
        }
    }

    fn chance_picker(&mut self, gate: usize, lanes: &[GateRoutingLane]) -> GatePicker<'_> {
        if lanes.len() == 2 {
            let edge = lanes.iter().position(|lane| lane.target.is_some());
            let drop = lanes.iter().position(|lane| lane.target.is_none());
            if let (Some(edge), Some(drop)) = (edge, drop) {
                let edge_weight = lanes[edge].weight.max(0.0);
                let total = canonicalize_float(edge_weight + lanes[drop].weight.max(0.0));
                if total > 0.0 {
                    let percent = canonicalize_float(edge_weight / total * 100.0);
                    return match chance_sampler(percent) {
                        Ok(chance) => {
                            GatePicker::Percent { chance, edge, drop, rng: self.rng.get() }
                        }
                        Err(_) => GatePicker::Closed,
                    };
                }
            }
        }

        let weights = lanes
            .iter()
            .map(|lane| canonicalize_float(lane.weight.max(0.0)))
            .collect::<LaneWeights>();
        if !self.samplers.get(&gate).is_some_and(|(known, _)| *known == weights) {
            let Ok(sampler) = weighted_index_sampler(&weights) else {
                return GatePicker::Closed;
            };
            self.samplers.insert(gate, (weights, sampler));
        }
        GatePicker::Weighted { sampler: &self.samplers[&gate].1, rng: self.rng.get() }
    }
}

/// Picks one lane per token for a single routing pass of one gate.
#[derive(Debug)]
enum GatePicker<'a> {
    /// No lane can ever be picked.
    Closed,
    Balanced {
        scores: &'a mut [f64],
        total_weight: f64,
        /// See [`Balancer::stays_whole`].
        whole: bool,
    },
    Percent {
        chance: ChanceSampler,
        edge: usize,
        drop: usize,
        rng: &'a mut BaseRng,
    },
    Weighted {
        sampler: &'a WeightedIndexSampler,
        rng: &'a mut BaseRng,
    },
}

impl GatePicker<'_> {
    fn pick(&mut self, lanes: &[GateRoutingLane]) -> Option<usize> {
        match self {
            Self::Closed => None,
            Self::Balanced { scores, total_weight, whole } => {
                let selected = if *whole {
                    heaviest_whole_lane(scores, lanes)
                } else {
                    heaviest_lane(scores, lanes)
                }?;
                scores[selected] = canonicalize_float(scores[selected] - *total_weight);
                Some(selected)
            }
            Self::Percent { chance, edge, drop, rng } => {
                Some(if chance.sample(rng) { *edge } else { *drop })
            }
            Self::Weighted { sampler, rng } => Some(sampler.sample(rng)),
        }
    }
}

/// Adds every lane's weight to its score and returns the first highest one.
fn heaviest_lane(scores: &mut [f64], lanes: &[GateRoutingLane]) -> Option<usize> {
    let mut selected = None;
    let mut selected_score = f64::NEG_INFINITY;
    for (index, (score, lane)) in scores.iter_mut().zip(lanes).enumerate() {
        *score = canonicalize_float(*score + lane.weight);
        if *score > selected_score + f64::EPSILON {
            selected_score = *score;
            selected = Some(index);
        }
    }
    selected
}

/// Does the same as [`heaviest_lane`] for scores that [stay whole](Balancer::stays_whole).
fn heaviest_whole_lane(scores: &mut [f64], lanes: &[GateRoutingLane]) -> Option<usize> {
    let mut highest = f64::NEG_INFINITY;
    for (score, lane) in scores.iter_mut().zip(lanes) {
        *score += lane.weight;
        highest = if *score > highest { *score } else { highest };
    }
    scores.iter().position(|score| *score == highest)
}

fn total_lane_weight(lanes: &[GateRoutingLane]) -> f64 {
    lanes.iter().fold(0.0, |acc, lane| canonicalize_float(acc + lane.weight.max(0.0)))
}

#[derive(Debug, Clone)]
struct GateRoutingLane {
    /// Edge this lane feeds and its position in the group; `None` drops the token.
    target: Option<(EdgeIndex, usize)>,
    weight: f64,
}

impl GateRoutingLane {
    fn edge(&self) -> Option<EdgeIndex> {
        self.target.map(|(edge, _)| edge)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateRoutingMode {
    Deterministic,
    Chance,
}

/// Release bookkeeping for one delay or queue node.
#[derive(Debug)]
struct TimelineEntry {
    node: NodeIndex,
    kind: TimelineNodeKind,
    /// Delay arrivals as `(ready_step, amount)`. A node has one fixed delay, so
    /// ready steps never decrease and matured entries sit at the front.
    scheduled: VecDeque<(u64, f64)>,
    ready: f64,
    /// Queue arrivals held back until the step ends.
    incoming: f64,
    /// What this node may still release in the current step.
    budget: f64,
}

impl TimelineEntry {
    fn schedule(&mut self, ready_step: u64, amount: f64) {
        match self.scheduled.back_mut() {
            Some((step, slot)) if *step == ready_step => {
                *slot = canonicalize_float(*slot + amount);
            }
            _ => self.scheduled.push_back((ready_step, canonicalize_float(amount))),
        }
    }
}

/// Delay and queue nodes of one run, in plan order.
#[derive(Debug)]
struct TimelineRuntimeState {
    entries: Vec<TimelineEntry>,
}

impl TimelineRuntimeState {
    fn new(compiled: &CompiledScenario) -> Self {
        let entries = compiled.timeline_nodes().iter().map(|timeline_node| TimelineEntry {
            node: timeline_node.node,
            kind: timeline_node.kind,
            scheduled: VecDeque::new(),
            ready: 0.0,
            incoming: 0.0,
            budget: 0.0,
        });
        Self { entries: entries.collect() }
    }

    fn reset(&mut self, state: &EngineState) {
        for entry in &mut self.entries {
            entry.scheduled.clear();
            entry.ready = 0.0;
            entry.incoming = 0.0;
            entry.budget = 0.0;

            let value = canonicalize_float(state.node_values[entry.node.value()].max(0.0));
            if value > 0.0 {
                match entry.kind {
                    TimelineNodeKind::Delay { steps } => entry.schedule(steps, value),
                    TimelineNodeKind::Queue { .. } => entry.ready = value,
                }
            }
        }
    }

    fn begin_step(&mut self, step: u64) {
        for entry in &mut self.entries {
            let available = match entry.kind {
                TimelineNodeKind::Delay { .. } => {
                    let mut newly_ready = 0.0;
                    while let Some(&(ready_step, amount)) = entry.scheduled.front() {
                        if ready_step > step {
                            break;
                        }
                        newly_ready = canonicalize_float(newly_ready + amount);
                        entry.scheduled.pop_front();
                    }
                    if newly_ready > 0.0 {
                        entry.ready = canonicalize_float(entry.ready + newly_ready);
                    }
                    canonicalize_float(entry.ready.max(0.0))
                }
                TimelineNodeKind::Queue { release_per_step } => {
                    let ready = canonicalize_float(entry.ready.max(0.0));
                    canonicalize_float(ready.min(release_per_step as f64))
                }
            };
            entry.budget = available;
        }
    }

    fn finalize_step(&mut self) {
        for entry in &mut self.entries {
            if entry.incoming > 0.0 {
                entry.ready = canonicalize_float(entry.ready + entry.incoming);
                entry.incoming = 0.0;
            }
        }
    }

    /// Returns what the delay or queue at `slot` may still release of `held`.
    fn releasable(&self, slot: usize, held: f64) -> f64 {
        let budget = canonicalize_float(self.entries[slot].budget.max(0.0));
        canonicalize_float(held.max(0.0).min(budget))
    }

    fn record_release(&mut self, slot: usize, transfer: f64) {
        let amount = canonicalize_float(transfer.max(0.0));
        if amount <= 0.0 {
            return;
        }

        let entry = &mut self.entries[slot];
        entry.budget = canonicalize_float((entry.budget - amount).max(0.0));
        entry.ready = canonicalize_float((entry.ready - amount).max(0.0));
    }

    fn record_arrival(&mut self, slot: usize, transfer: f64, step: u64) {
        let amount = canonicalize_float(transfer.max(0.0));
        if amount <= 0.0 {
            return;
        }

        let entry = &mut self.entries[slot];
        match entry.kind {
            TimelineNodeKind::Delay { steps } => {
                entry.schedule(step.saturating_add(steps), amount);
            }
            TimelineNodeKind::Queue { .. } => {
                entry.incoming = canonicalize_float(entry.incoming + amount);
            }
        }
    }
}

fn sample_variable_source(source: &VariableSourceSpec, rng: &mut LazyRng) -> Option<f64> {
    match source {
        VariableSourceSpec::Constant { value } => value.is_finite().then_some(*value),
        VariableSourceSpec::RandomInterval { min, max } => {
            sample_closed_interval(*min, *max, rng.get()).ok()
        }
        VariableSourceSpec::RandomList { values } => sample_from_list(values, rng.get()).ok(),
        VariableSourceSpec::RandomMatrix { values } => sample_from_matrix(values, rng.get()).ok(),
    }
}

/// Receives live events; runs without a listener skip building them.
type EmitEvent<'a> = &'a mut dyn FnMut(RunEvent) -> Result<(), RunError>;

/// Advances one run from init to completion without streaming events.
pub(crate) fn run_single(
    compiled: &CompiledScenario,
    config: &RunConfig,
) -> Result<RunReport, RunError> {
    run_single_internal(compiled, config, "run-0", false, None)
}

/// Advances one run while pushing live events to `sink` as steps progress.
pub(crate) fn run_single_streaming(
    compiled: &CompiledScenario,
    config: &RunConfig,
    run_id: &str,
    sink: &mut dyn EventSink,
) -> Result<RunReport, RunError> {
    let mut emit = |event: RunEvent| sink.push(event).map_err(map_event_sink_error);
    run_single_internal(compiled, config, run_id, false, Some(&mut emit))
}

/// Streams run events but defers the terminal `step_end` for assertion interleaving.
///
/// Used by `Simulator::run_with_assertions*` so checkpoints land at the terminal
/// step before the final `step_end`.
pub(crate) fn run_single_streaming_for_assertions(
    compiled: &CompiledScenario,
    config: &RunConfig,
    run_id: &str,
    sink: &mut dyn EventSink,
) -> Result<RunReport, RunError> {
    let mut emit = |event: RunEvent| sink.push(event).map_err(map_event_sink_error);
    run_single_internal(compiled, config, run_id, true, Some(&mut emit))
}

/// Runs one batch seed through the shared transition loop without allocating a
/// full [`RunReport`]. The batch entry point validates `aggregation` once before
/// calling this helper for individual seeds. `buffer` only donates its capacity.
pub(crate) fn run_batch_sample(
    compiled: &CompiledScenario,
    config: &RunConfig,
    aggregation: &AggregationConfig,
    metrics: &ResolvedMetrics,
    workspace: &mut Workspace,
    mut buffer: SampledRows,
) -> Result<BatchSample, RunError> {
    buffer.steps.clear();
    buffer.values.clear();
    buffer.finals.clear();
    run_collected(
        compiled,
        config,
        "run-0",
        false,
        workspace,
        BatchSampleCollector { aggregation, metrics, rows: buffer, seed: config.seed },
        None,
    )
}

fn run_single_internal(
    compiled: &CompiledScenario,
    config: &RunConfig,
    run_id: &str,
    defer_terminal_step_end: bool,
    emit_event: Option<EmitEvent<'_>>,
) -> Result<RunReport, RunError> {
    validate_capture_selection(compiled, config)?;
    run_collected(
        compiled,
        config,
        run_id,
        defer_terminal_step_end,
        &mut Workspace::new(compiled),
        FullReportCollector::new(compiled, config, emit_event.is_some()),
        emit_event,
    )
}

fn run_collected<C: RunCollector>(
    compiled: &CompiledScenario,
    config: &RunConfig,
    run_id: &str,
    defer_terminal_step_end: bool,
    workspace: &mut Workspace,
    mut collector: C,
    mut emit_event: Option<EmitEvent<'_>>,
) -> Result<C::Output, RunError> {
    workspace.reset(compiled);
    let Workspace { state, transfer_phase, timeline, variables, deltas, drew_random } = workspace;
    let mut variables = VariableRuntimeState {
        config: compiled.variables(),
        values: variables,
        rng: LazyRng::new(config.seed ^ VARIABLE_RNG_SALT),
    };
    let mut gates = GateRuntimeState::from_seed(config.seed);
    variables.refresh_initial();
    collector.capture_step(compiled, state, variables.values, false);

    let mut completed = end_conditions_met(compiled, state);

    if let (true, Some(emit_event)) = (completed, emit_event.as_mut()) {
        emit_event(RunEvent::step_start(
            run_id,
            state.step,
            0,
            StepStartEvent { seed: config.seed },
        ))?;
        emit_metric_snapshots(run_id, compiled, state, emit_event)?;
        if !defer_terminal_step_end {
            emit_event(RunEvent::step_end(
                run_id,
                state.step,
                0,
                StepEndEvent { completed: true },
            ))?;
        }
    }

    while !completed && state.step < config.max_steps {
        let attempted_step = state.step + 1;
        if let Some(emit_event) = emit_event.as_mut() {
            emit_event(RunEvent::step_start(
                run_id,
                attempted_step,
                0,
                StepStartEvent { seed: config.seed },
            ))?;
        }
        variables.refresh_for_step(attempted_step);

        apply_source_generation(compiled, state);
        timeline.begin_step(attempted_step);
        apply_edge_transfers(
            compiled,
            transfer_phase,
            state,
            variables.values,
            &mut gates,
            timeline,
            attempted_step,
            &mut collector,
        )?;
        if let Some(emit_event) = emit_event.as_mut() {
            for (ordinal, transfer) in collector.drain_step_transfers().enumerate() {
                emit_event(RunEvent::transfer(
                    run_id,
                    transfer.step,
                    ordinal as u64,
                    TransferEvent {
                        edge_id: transfer.edge_id,
                        from_node_id: transfer.from_node_id,
                        to_node_id: transfer.to_node_id,
                        requested_amount: transfer.requested_amount,
                        transferred_amount: transfer.transferred_amount,
                    },
                ))?;
            }
        }
        timeline.finalize_step();
        if !deltas.is_empty() {
            apply_state_connections(compiled, state, variables.values, deltas)?;
        }
        state.step = attempted_step;
        if let Some(emit_event) = emit_event.as_mut() {
            emit_metric_snapshots(run_id, compiled, state, emit_event)?;
        }

        collector.capture_step(compiled, state, variables.values, false);
        completed = end_conditions_met(compiled, state);
        let terminal_step_reached = completed || state.step >= config.max_steps;
        if let Some(emit_event) = emit_event.as_mut() {
            if !(defer_terminal_step_end && terminal_step_reached) {
                emit_event(RunEvent::step_end(run_id, state.step, 0, StepEndEvent { completed }))?;
            }
        }
    }

    if collector.captures_final() {
        collector.capture_step(compiled, state, variables.values, true);
    }

    *drew_random = variables.rng.rng.is_some() || gates.rng.rng.is_some();
    Ok(collector.finish(compiled, state, completed))
}

fn emit_metric_snapshots(
    run_id: &str,
    compiled: &CompiledScenario,
    state: &EngineState,
    emit_event: EmitEvent<'_>,
) -> Result<(), RunError> {
    for (ordinal, (metric, value)) in tracked_metric_values(compiled, state).enumerate() {
        emit_event(RunEvent::metric_snapshot(
            run_id,
            state.step,
            ordinal as u64,
            MetricSnapshotEvent { metric: metric.clone(), value },
        ))?;
    }
    Ok(())
}

fn map_event_sink_error(error: EventSinkError) -> RunError {
    RunError::EventSink { message: error.to_string() }
}

fn formula_run_error(name: String, error: ExprError) -> RunError {
    RunError::InvalidRunConfig { name, reason: format!("formula evaluation failed: {error}") }
}

fn apply_source_generation(compiled: &CompiledScenario, state: &mut EngineState) {
    for (node, output) in compiled.generators() {
        let value = &mut state.node_values[node.value()];
        *value = canonicalize_float(*value + output);
    }
}

/// Trigger flags raised during one step, indexed by node and edge.
#[derive(Debug)]
struct StepTriggers {
    nodes: Vec<bool>,
    edges: Vec<bool>,
    grew: bool,
    raised: bool,
}

impl StepTriggers {
    fn raise(&mut self, targets: &[TriggerTarget]) {
        for target in targets {
            let flag = match target {
                TriggerTarget::Node(node) => &mut self.nodes[node.value()],
                TriggerTarget::Edge(edge) => &mut self.edges[edge.value()],
            };
            self.grew |= !*flag;
            self.raised = true;
            *flag = true;
        }
    }
}

/// Step-local transfer bookkeeping, allocated once per run.
#[derive(Debug)]
struct TransferPhase {
    triggers: StepTriggers,
    /// Step in which each controller's groups last fired, by group position.
    settled: Vec<[u64; 4]>,
}

impl TransferPhase {
    fn new(compiled: &CompiledScenario) -> Self {
        Self {
            triggers: StepTriggers {
                nodes: vec![false; compiled.node_count()],
                edges: vec![false; compiled.edge_count()],
                grew: false,
                raised: false,
            },
            settled: vec![[0; 4]; compiled.routing().controllers().len()],
        }
    }

    fn begin_step(&mut self, routing: &RoutingPlan, state: &EngineState) {
        if self.triggers.raised {
            self.triggers.nodes.fill(false);
            self.triggers.edges.fill(false);
            self.triggers.raised = false;
        }
        for (source, targets) in routing.passive_state_triggers() {
            let source_state = state.node_values[source.value()];
            if !source_state.is_finite() || source_state <= 0.0 {
                continue;
            }
            self.triggers.raise(targets);
        }
    }
}

/// Applies resource transfers for one step, iterating control groups to a fixpoint.
///
/// A single forward pass over the controllers cannot fire a passive controller
/// that sorts *before* the gate that triggers it mid-step. Triggers only grow
/// within a step and settled groups never fire twice, so another pass can change
/// something only when the last one raised a new trigger.
#[allow(clippy::too_many_arguments)]
fn apply_edge_transfers(
    compiled: &CompiledScenario,
    phase: &mut TransferPhase,
    state: &mut EngineState,
    runtime_variables: &[Option<f64>],
    gates: &mut GateRuntimeState,
    timeline: &mut TimelineRuntimeState,
    step: u64,
    collector: &mut impl RunCollector,
) -> Result<(), RunError> {
    let routing = compiled.routing();
    phase.begin_step(routing, state);
    let TransferPhase { triggers, settled } = phase;
    let mut transfer =
        TransferContext { compiled, variables: runtime_variables, timeline, step, collector };

    loop {
        triggers.grew = false;

        for (controller, settled) in routing.controllers().iter().zip(settled.iter_mut()) {
            let mut acted = false;

            for (group, settled) in controller.groups.iter().zip(settled.iter_mut()) {
                if *settled == step
                    || !controller_can_fire(controller, &group.edges, step, triggers)
                {
                    continue;
                }
                *settled = step;
                acted |= if group.routes_tokens {
                    apply_gate_edge_group(
                        &mut transfer,
                        state,
                        group,
                        controller.node.value(),
                        gates,
                    )?
                } else {
                    apply_edge_group(&mut transfer, state, group)?
                };
            }

            if !controller.is_trigger_source {
                continue;
            }
            if controller.groups.is_empty() {
                acted = controller_can_fire(controller, &[], step, triggers);
            }
            if let (true, Some(targets)) = (acted, routing.trigger_outputs(controller.node)) {
                triggers.raise(targets);
            }
        }

        if !triggers.grew {
            break;
        }
    }

    Ok(())
}

/// What every transfer of one step shares besides the node values it moves.
struct TransferContext<'a, C> {
    compiled: &'a CompiledScenario,
    variables: &'a [Option<f64>],
    timeline: &'a mut TimelineRuntimeState,
    step: u64,
    collector: &'a mut C,
}

impl<C: RunCollector> TransferContext<'_, C> {
    /// Returns what the source can give right now: delay and queue nodes only
    /// offer what they release this step.
    fn available(&self, state: &EngineState, edge: &ResourceEdge) -> f64 {
        let held = state.node_values[edge.source];
        match edge.source_timeline {
            Some(slot) => canonicalize_float(self.timeline.releasable(slot, held)),
            None => canonicalize_float(held.max(0.0)),
        }
    }

    /// Moves `transfer` along `edge`, clipped to what the target can still hold.
    /// The un-accepted remainder stays at the source, modelling backpressure.
    fn apply(
        &mut self,
        state: &mut EngineState,
        edge: &ResourceEdge,
        requested: f64,
        transfer: f64,
    ) {
        let transfer = match edge.target_capacity {
            Some(capacity) => {
                let held = state.node_values[edge.target].max(0.0);
                let remaining = canonicalize_float((capacity as f64 - held).max(0.0));
                canonicalize_float(transfer.min(remaining))
            }
            None => transfer,
        };

        let source = &mut state.node_values[edge.source];
        *source = canonicalize_float(*source - transfer);
        let target = &mut state.node_values[edge.target];
        *target = canonicalize_float(*target + transfer);

        if let Some(slot) = edge.source_timeline {
            self.timeline.record_release(slot, transfer);
        }
        if let Some(slot) = edge.target_timeline {
            self.timeline.record_arrival(slot, transfer, self.step);
        }

        if self.collector.wants_transfer_records() {
            let node_ids = self.compiled.node_ids();
            self.collector.record_transfer(TransferRecord {
                step: self.step,
                edge_id: self.compiled.edge_ids()[edge.index.value()].clone(),
                from_node_id: node_ids[edge.source].clone(),
                to_node_id: node_ids[edge.target].clone(),
                requested_amount: canonicalize_float(requested),
                transferred_amount: canonicalize_float(transfer),
            });
        }
    }
}

fn apply_edge_group<C: RunCollector>(
    context: &mut TransferContext<'_, C>,
    state: &mut EngineState,
    group: &ControlGroup,
) -> Result<bool, RunError> {
    match group.control {
        TransferControl::PullAny | TransferControl::PushAny => {
            apply_any_edge_group(context, state, &group.edges)
        }
        TransferControl::PullAll | TransferControl::PushAll => {
            apply_all_edge_group(context, state, &group.edges)
        }
    }
}

fn apply_any_edge_group<C: RunCollector>(
    context: &mut TransferContext<'_, C>,
    state: &mut EngineState,
    edges: &[ResourceEdge],
) -> Result<bool, RunError> {
    let mut acted = false;
    for edge in edges {
        let available = context.available(state, edge);
        let requested =
            transfer_request(context.compiled, state, edge, available, context.variables)?;
        let transfer = clamp_transfer_amount(edge.token_size, available, requested);
        if transfer <= 0.0 {
            continue;
        }
        context.apply(state, edge, requested, transfer);
        acted = true;
    }
    Ok(acted)
}

/// All-or-nothing transfer group: skips zero-request edges instead of aborting.
///
/// A zero quantized request means a trivially empty edge (zero fraction / scaled),
/// not failure. Atomicity is still enforced over the remaining non-zero plans.
fn apply_all_edge_group<C: RunCollector>(
    context: &mut TransferContext<'_, C>,
    state: &mut EngineState,
    edges: &[ResourceEdge],
) -> Result<bool, RunError> {
    struct SourceDemand {
        source: usize,
        available: f64,
        requested: f64,
    }
    let mut plans = SmallVec::<[(&ResourceEdge, f64, f64); 8]>::new();
    // A push group has one source and pull groups have few, so a scan beats a map.
    let mut demands = SmallVec::<[SourceDemand; 4]>::new();

    for edge in edges {
        let available = context.available(state, edge);
        let requested =
            transfer_request(context.compiled, state, edge, available, context.variables)?;
        let transfer = quantize_requested_amount(edge.token_size, requested);
        if transfer <= 0.0 {
            continue;
        }

        let position = demands.iter().position(|demand| demand.source == edge.source);
        let demand = match position {
            Some(position) => &mut demands[position],
            None => {
                demands.push(SourceDemand { source: edge.source, available, requested: 0.0 });
                demands.last_mut().expect("demand was just pushed")
            }
        };
        demand.requested = canonicalize_float(demand.requested + transfer);
        plans.push((edge, requested, transfer));
    }

    if demands
        .iter()
        .any(|demand| canonicalize_float(demand.available) + f64::EPSILON < demand.requested)
    {
        return Ok(false);
    }

    for (edge, requested, transfer) in plans {
        context.apply(state, edge, requested, transfer);
    }

    Ok(true)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateWeightKind {
    Ratio,
    Percentage,
    Chance,
}

fn apply_gate_edge_group<C: RunCollector>(
    context: &mut TransferContext<'_, C>,
    state: &mut EngineState,
    group: &ControlGroup,
    gate: usize,
    gates: &mut GateRuntimeState,
) -> Result<bool, RunError> {
    let edges = &group.edges;
    let Some((mode, lanes)) =
        gate_routing_for_group(context.compiled, state, gate, edges, context.variables)?
    else {
        return apply_edge_group(context, state, group);
    };

    let available_tokens = state.node_values[gate].max(0.0).floor() as u64;
    if available_tokens == 0 {
        return Ok(false);
    }

    let mut picker = gates.picker(gate, mode, &lanes, available_tokens);
    let mut acted = false;
    for _ in 0..available_tokens {
        let Some(lane) = picker.pick(&lanes).map(|index| &lanes[index]) else {
            continue;
        };

        match lane.target {
            Some((_, position)) => context.apply(state, &edges[position], 1.0, 1.0),
            None => {
                let value = &mut state.node_values[gate];
                *value = canonicalize_float(*value - 1.0);
            }
        }
        acted = true;
    }

    Ok(acted)
}

/// Builds weighted routing lanes; zero/non-finite weights skip that lane only.
///
/// Skipping a dead lane keeps the remaining weights usable. Returning `None` for
/// the whole group would fall back to flat dispatch and change gate outcomes.
fn gate_routing_for_group(
    compiled: &CompiledScenario,
    state: &EngineState,
    gate: usize,
    edges: &[ResourceEdge],
    runtime_variables: &[Option<f64>],
) -> Result<Option<(GateRoutingMode, Vec<GateRoutingLane>)>, RunError> {
    let mut lanes = Vec::<GateRoutingLane>::with_capacity(edges.len() + 1);
    let mut seen_ratio = false;
    let mut seen_percentage = false;
    let mut seen_chance = false;

    for (position, edge) in edges.iter().enumerate() {
        let Some((kind, weight)) = gate_weight_for_edge(compiled, state, edge, runtime_variables)?
        else {
            continue;
        };
        if weight <= 0.0 {
            continue;
        }

        match kind {
            GateWeightKind::Ratio => seen_ratio = true,
            GateWeightKind::Percentage => seen_percentage = true,
            GateWeightKind::Chance => seen_chance = true,
        }

        lanes.push(GateRoutingLane { target: Some((edge.index, position)), weight });
    }

    if lanes.is_empty() {
        return Ok(None);
    }

    if seen_ratio && seen_percentage {
        return Err(RunError::InvalidRunConfig {
            name: format!("nodes.{}.outputs", compiled.node_ids()[gate]),
            reason: "gate output distribution cannot mix percentage and whole-number ratio styles"
                .to_string(),
        });
    }

    let total_weight = total_lane_weight(&lanes);
    if total_weight <= 0.0 || !total_weight.is_finite() {
        return Ok(None);
    }

    let uses_percentage_scale = seen_percentage || (seen_chance && !seen_ratio);
    if uses_percentage_scale && total_weight + f64::EPSILON < 100.0 {
        lanes.push(GateRoutingLane {
            target: None,
            weight: canonicalize_float(100.0 - total_weight),
        });
    }

    let mode = if seen_chance { GateRoutingMode::Chance } else { GateRoutingMode::Deterministic };
    Ok(Some((mode, lanes)))
}

fn gate_weight_for_edge(
    compiled: &CompiledScenario,
    state: &EngineState,
    edge: &ResourceEdge,
    runtime_variables: &[Option<f64>],
) -> Result<Option<(GateWeightKind, f64)>, RunError> {
    match &edge.transfer {
        CompiledTransfer::Fixed { amount } => Ok(Some((GateWeightKind::Ratio, *amount))),
        CompiledTransfer::Fraction { share } => Ok((*share > 0.0)
            .then(|| (GateWeightKind::Percentage, canonicalize_float(*share * 100.0)))),
        CompiledTransfer::MetricScaled { node, factor } => {
            let weight = state.node_value(*node) * *factor;
            Ok(weight.is_finite().then_some((GateWeightKind::Chance, canonicalize_float(weight))))
        }
        CompiledTransfer::Expression => {
            let from_value = state.node_values[edge.source];
            let requested = transfer_request(compiled, state, edge, from_value, runtime_variables)?;
            Ok(requested
                .is_finite()
                .then_some((GateWeightKind::Chance, canonicalize_float(requested))))
        }
        CompiledTransfer::Remaining => Ok(Some((GateWeightKind::Chance, 100.0))),
    }
}

fn controller_can_fire(
    controller: &Controller,
    edges: &[ResourceEdge],
    step: u64,
    triggers: &StepTriggers,
) -> bool {
    match controller.fires {
        FireRule::EveryStep => true,
        FireRule::FirstStep => step == 1,
        FireRule::WhenTriggered => {
            triggers.nodes[controller.node.value()]
                || edges.iter().any(|edge| triggers.edges[edge.index.value()])
        }
        FireRule::Never => false,
    }
}

fn apply_state_connections(
    compiled: &CompiledScenario,
    state: &mut EngineState,
    runtime_variables: &[Option<f64>],
    deltas: &mut [f64],
) -> Result<(), RunError> {
    deltas.fill(0.0);

    for (edge, CompiledEdge { source, target }) in compiled.routing().node_modifiers() {
        let (from_index, to_index) = (source.value(), target.value());

        let source_state = state.node_values[from_index];
        if !source_state.is_finite() || source_state == 0.0 {
            continue;
        }
        let delta = evaluate_formula(
            compiled.expressions().state(*edge),
            &FormulaScope {
                compiled,
                state,
                variables: runtime_variables,
                origin: source_state,
                destination: state.node_values[to_index],
            },
            || format!("edges.{}.connection.state.formula", compiled.edge_ids()[edge.value()]),
        )?;

        let effect = canonicalize_float(delta * source_state);
        if effect == 0.0 {
            continue;
        }

        let slot = &mut deltas[to_index];
        *slot = canonicalize_float(*slot + effect);
    }

    for (value, delta) in state.node_values.iter_mut().zip(deltas) {
        if *delta != 0.0 {
            *value = canonicalize_float(*value + *delta);
        }
    }

    Ok(())
}

fn transfer_request(
    compiled: &CompiledScenario,
    state: &EngineState,
    edge: &ResourceEdge,
    from_value: f64,
    runtime_variables: &[Option<f64>],
) -> Result<f64, RunError> {
    let requested = match &edge.transfer {
        CompiledTransfer::Fixed { amount } => return Ok(*amount),
        CompiledTransfer::Fraction { share } => from_value * *share,
        CompiledTransfer::Remaining => from_value,
        CompiledTransfer::MetricScaled { node, factor } => state.node_value(*node) * *factor,
        CompiledTransfer::Expression => evaluate_formula(
            compiled.expressions().transfer(edge.index),
            &FormulaScope {
                compiled,
                state,
                variables: runtime_variables,
                origin: from_value,
                destination: state.node_values[edge.target],
            },
            || {
                let edge_id = &compiled.edge_ids()[edge.index.value()];
                format!("edges.{edge_id}.transfer.expression.formula")
            },
        )?,
    };

    Ok(canonicalize_float(requested))
}

fn clamp_transfer_amount(token_size: f64, from_value: f64, requested: f64) -> f64 {
    if !requested.is_finite() || requested <= 0.0 {
        return 0.0;
    }

    let available = canonicalize_float(from_value.max(0.0));
    if available <= 0.0 {
        return 0.0;
    }

    // Neither side is NaN here, which `f64::min` would spend extra work on.
    let bounded = if requested < available { requested } else { available };
    quantize_requested_amount(token_size, bounded)
}

/// Rounds a request down to whole tokens and returns the amount they carry.
fn quantize_requested_amount(token_size: f64, requested: f64) -> f64 {
    if !requested.is_finite() || requested <= 0.0 {
        return 0.0;
    }

    if token_size == 1.0 && is_small_whole(requested) {
        return requested;
    }

    // Positive floor without a library call; larger values are already whole.
    let tokens = requested / token_size;
    let tokens = if tokens < FRACTION_LIMIT { tokens as i64 as f64 } else { tokens };
    if tokens <= 0.0 {
        return 0.0;
    }

    canonicalize_float(tokens * token_size)
}

/// Everything one formula evaluation can read.
#[derive(Debug, Clone, Copy)]
struct FormulaScope<'a> {
    compiled: &'a CompiledScenario,
    state: &'a EngineState,
    variables: &'a [Option<f64>],
    origin: f64,
    destination: f64,
}

impl FormulaScope<'_> {
    /// Returns `None` for a name without a value.
    fn read(&self, input: &FormulaInput) -> Option<f64> {
        let value = match input {
            FormulaInput::Origin => self.origin,
            FormulaInput::Destination => self.destination,
            FormulaInput::Available => self.origin.max(0.0),
            FormulaInput::Step => self.state.step as f64,
            FormulaInput::NextStep => self.state.step as f64 + 1.0,
            FormulaInput::Nodes => self.state.node_values.len() as f64,
            FormulaInput::Total => total_node_value(self.state),
            FormulaInput::PositiveTotal => total_node_value(self.state).max(0.0),
            FormulaInput::Variable(slot) => return self.variables[*slot],
            FormulaInput::Undefined(_) => return None,
        };
        Some(canonicalize_float(value))
    }

    #[cold]
    fn unknown_variable(&self, input: &FormulaInput) -> ExprError {
        let name = match input {
            FormulaInput::Variable(slot) => {
                self.compiled.variables().sources.keys().nth(*slot).cloned().unwrap_or_default()
            }
            FormulaInput::Undefined(name) => name.to_string(),
            _ => unreachable!("every other input has a value"),
        };
        ExprError::UnknownVariable { name }
    }
}

fn evaluate_formula(
    formula: Option<&Program<FormulaInput>>,
    scope: &FormulaScope<'_>,
    name: impl Fn() -> String,
) -> Result<f64, RunError> {
    let formula = formula.ok_or_else(|| RunError::InvalidRunConfig {
        name: name(),
        reason: "expression was not compiled".to_string(),
    })?;
    let value = formula
        .evaluate(|input| scope.read(input).ok_or_else(|| scope.unknown_variable(input)))
        .map_err(|error| formula_run_error(name(), error))?;
    Ok(canonicalize_float(value))
}

/// Pairs the tracked metric keys with their current values.
fn tracked_metric_values<'a>(
    compiled: &'a CompiledScenario,
    state: &'a EngineState,
) -> impl Iterator<Item = (&'a MetricKey, f64)> {
    let values = compiled.tracked_metric_nodes().iter().map(|node| state.node_value(*node));
    compiled.tracked_metrics().iter().zip(values)
}

fn metric_map(compiled: &CompiledScenario, state: &EngineState) -> BTreeMap<MetricKey, f64> {
    tracked_metric_values(compiled, state).map(|(metric, value)| (metric.clone(), value)).collect()
}

/// Pairs the keys of `map` with new values, given in key order. Copying a map is
/// cheaper than building one from its keys.
pub(crate) fn map_with_values<K: Clone + Ord>(
    map: &BTreeMap<K, f64>,
    values: impl IntoIterator<Item = f64>,
) -> BTreeMap<K, f64> {
    let mut map = map.clone();
    map.values_mut().zip(values).for_each(|(slot, value)| *slot = value);
    map
}

fn total_node_value(state: &EngineState) -> f64 {
    state.node_values.iter().copied().fold(0.0, |acc, value| canonicalize_float(acc + value))
}

fn end_conditions_met(compiled: &CompiledScenario, state: &EngineState) -> bool {
    compiled.end_conditions().iter().any(|condition| end_condition_met(state, condition))
}

fn end_condition_met(state: &EngineState, condition: &EndCondition) -> bool {
    let node_scaled = |node: &NodeIndex| to_scaled_i64(state.node_values[node.value()]);
    let metric_scaled = |node: &NodeIndex| to_scaled_i64(state.node_value(*node));
    match condition {
        EndCondition::MaxSteps { steps } => state.step >= *steps,
        EndCondition::MetricAtLeast { node, value_scaled } => metric_scaled(node) >= *value_scaled,
        EndCondition::MetricAtMost { node, value_scaled } => metric_scaled(node) <= *value_scaled,
        EndCondition::NodeAtLeast { node, value_scaled } => node_scaled(node) >= *value_scaled,
        EndCondition::NodeAtMost { node, value_scaled } => node_scaled(node) <= *value_scaled,
        EndCondition::Any(conditions) => {
            conditions.iter().any(|nested| end_condition_met(state, nested))
        }
        EndCondition::All(conditions) => {
            conditions.iter().all(|nested| end_condition_met(state, nested))
        }
    }
}

/// Rejects typed capture selections that reference nothing in the compiled scenario.
/// An unknown metric key would otherwise resolve to `0.0` via
/// `metric_value` and emit a fabricated all-zero series under the wrong label; an
/// unknown node id would be silently ignored. A capture metric is valid
/// if it resolves to a node (node-backed metric) or is a tracked metric, mirroring
/// what `metric_value` can actually resolve.
fn validate_capture_selection(
    compiled: &CompiledScenario,
    config: &RunConfig,
) -> Result<(), RunError> {
    config.capture.validate().map_err(|reason| RunError::InvalidRunConfig {
        name: "run.capture".to_string(),
        reason: reason.to_string(),
    })?;

    if let Selection::Only(node_ids) = config.capture.nodes() {
        for node_id in node_ids {
            if compiled.node_index(node_id).is_none() {
                return Err(RunError::InvalidRunConfig {
                    name: format!("run.capture.nodes.{node_id}"),
                    reason: "references an unknown node".to_string(),
                });
            }
        }
    }

    if let Selection::Only(metrics) = config.capture.metrics() {
        for metric in metrics {
            if compiled.metric_node_index(metric).is_none() {
                return Err(RunError::InvalidRunConfig {
                    name: format!("run.capture.metrics.{metric}"),
                    reason: "does not resolve to a tracked metric or node".to_string(),
                });
            }
        }
    }

    if let Selection::Only(variables) = config.capture.variables() {
        for variable in variables {
            if !compiled.variables().sources.contains_key(variable) {
                return Err(RunError::InvalidRunConfig {
                    name: format!("run.capture.variables.{variable}"),
                    reason: "references an unknown scenario variable".to_string(),
                });
            }
        }
    }

    if let Selection::Only(edges) = config.capture.transfers() {
        for edge in edges {
            if compiled.edge_index(edge).is_none() {
                return Err(RunError::InvalidRunConfig {
                    name: format!("run.capture.transfers.{edge}"),
                    reason: "references an unknown edge".to_string(),
                });
            }
        }
    }

    Ok(())
}

/// Resolves concrete batch aggregation metrics against the finalized plan.
///
/// This deliberately runs once at batch entry; compact collectors consume the
/// resolved values for every derived seed and never look up compiled metrics.
pub(crate) fn resolve_aggregation_metrics(
    compiled: &CompiledScenario,
    aggregation: &AggregationConfig,
) -> Result<ResolvedMetrics, RunError> {
    aggregation.validate().map_err(|reason| RunError::InvalidRunConfig {
        name: "batch.aggregation".to_string(),
        reason: reason.to_string(),
    })?;

    match aggregation.metrics() {
        Selection::None => Ok(ResolvedMetrics(Vec::new())),
        Selection::All => Ok(ResolvedMetrics(
            compiled
                .tracked_metrics()
                .iter()
                .zip(compiled.tracked_metric_nodes())
                .map(|(metric, node)| (metric.clone(), ResolvedMetricSource::Tracked(*node)))
                .collect(),
        )),
        Selection::Only(metrics) => metrics
            .iter()
            .map(|metric| match compiled.metric_node_index(metric) {
                Some(node) => {
                    Ok((metric.clone(), ResolvedMetricSource::Node(NodeIndex::new(node))))
                }
                None => Err(RunError::InvalidRunConfig {
                    name: format!("batch.aggregation.metrics.{metric}"),
                    reason: "does not resolve to a tracked metric or node".to_string(),
                }),
            })
            .collect::<Result<Vec<_>, _>>()
            .map(ResolvedMetrics),
    }
}

fn should_capture(schedule: &CaptureSchedule, step: u64, force: bool) -> bool {
    if force {
        return true;
    }

    match schedule {
        CaptureSchedule::None | CaptureSchedule::Final => false,
        CaptureSchedule::Every { include_initial, .. } if step == 0 => *include_initial,
        CaptureSchedule::Every { stride, .. } => step % stride.get() == 0,
    }
}

fn captures_final(schedule: &CaptureSchedule) -> bool {
    matches!(schedule, CaptureSchedule::Final | CaptureSchedule::Every { include_final: true, .. })
}

fn selected<T: Ord>(selection: &Selection<T>, value: &T) -> bool {
    matches!(selection, Selection::All)
        || matches!(selection, Selection::Only(values) if values.contains(value))
}

/// Whether this is a whole number that survives scaling exactly, so rounding
/// cannot change it. Token flow is almost entirely such numbers.
fn is_small_whole(value: f64) -> bool {
    value.abs() <= WHOLE_NUMBER_LIMIT && (value + WHOLE_SNAP) - WHOLE_SNAP == value
}

/// Rounds to six decimals, half away from zero, and normalizes `-0.0` to `0.0`.
pub(crate) fn canonicalize_float(value: f64) -> f64 {
    if is_small_whole(value) {
        return value + 0.0;
    }
    if !value.is_finite() {
        return value;
    }

    let rounded = (value * VALUE_SCALE).round() / VALUE_SCALE;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

fn to_scaled_i64(value: f64) -> i64 {
    let scaled = (canonicalize_float(value) * VALUE_SCALE).round();
    if !scaled.is_finite() {
        return if scaled.is_sign_negative() { i64::MIN } else { i64::MAX };
    }
    if scaled > i64::MAX as f64 {
        i64::MAX
    } else if scaled < i64::MIN as f64 {
        i64::MIN
    } else {
        scaled as i64
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use crate::error::RunError;
    use crate::plan::EdgeIndex;
    use crate::rng::rng_from_seed;
    use crate::stochastic::{sample_closed_interval, sample_from_list, sample_from_matrix};
    use crate::types::{
        ActionMode, CaptureConfig, ConnectionKind, DelayNodeConfig, EdgeConnectionConfig, EdgeId,
        EdgeSpec, EndConditionSpec, MetricKey, NodeConfig, NodeId, NodeKind, NodeModeConfig,
        NodeSpec, PoolNodeConfig, QueueNodeConfig, RunConfig, ScenarioId, ScenarioSpec, Selection,
        StateConnectionConfig, StateConnectionRole, StateConnectionTarget, TransferSpec,
        TriggerMode, VariableRuntimeConfig, VariableSourceSpec, VariableUpdateTiming,
    };
    use crate::validation::compile_scenario;

    use super::{
        run_single, GateRoutingLane, GateRoutingMode, GateRuntimeState, VALUE_SCALE,
        VARIABLE_RNG_SALT,
    };

    #[test]
    fn run_single_is_deterministic_for_same_inputs() {
        let source = NodeId::fixture("source");
        let sink = NodeId::fixture("sink");
        let metric_sink = MetricKey::fixture("sink");

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-deterministic"))
            .with_node(NodeSpec::new(source.clone(), NodeKind::Source).with_initial_value(1.0))
            .with_node(NodeSpec::new(sink.clone(), NodeKind::Sink))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge-1"),
                source,
                sink,
                TransferSpec::Fixed { amount: 1.0 },
            ));
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 3 }];
        scenario.tracked_metrics.insert(metric_sink);

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 42, max_steps: 10, capture: CaptureConfig::default() };

        let report_a = run_single(&compiled, &config).expect("run should succeed");
        let report_b = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report_a, report_b);
        assert_eq!(report_a.steps_executed, 3);
        assert!(report_a.completed);
    }

    #[test]
    fn run_single_respects_compiled_edge_order() {
        let pool = NodeId::fixture("pool");
        let sink_a = NodeId::fixture("sink-a");
        let sink_b = NodeId::fixture("sink-b");

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-edge-order"))
            .with_node(NodeSpec::new(pool.clone(), NodeKind::Process).with_initial_value(10.0))
            .with_node(NodeSpec::new(sink_a.clone(), NodeKind::Sink))
            .with_node(NodeSpec::new(sink_b.clone(), NodeKind::Sink))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge-b"),
                pool.clone(),
                sink_b.clone(),
                TransferSpec::Remaining,
            ))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge-a"),
                pool.clone(),
                sink_a.clone(),
                TransferSpec::Fraction { numerator: 1, denominator: 2 },
            ));
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 1 }];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 1, max_steps: 5, capture: CaptureConfig::final_only() };
        let report = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report.final_node_values.get(&pool), Some(&0.0));
        assert_eq!(report.final_node_values.get(&sink_a), Some(&5.0));
        assert_eq!(report.final_node_values.get(&sink_b), Some(&5.0));
        assert_eq!(report.steps_executed, 1);
    }

    #[test]
    fn run_single_metric_scaled_edges_observe_intra_step_updates() {
        let source = NodeId::fixture("source");
        let sink_a = NodeId::fixture("sink-a");
        let sink_b = NodeId::fixture("sink-b");
        let metric_a = MetricKey::fixture("sink-a");

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-intra-step-metric"))
            .with_node(NodeSpec::new(source.clone(), NodeKind::Process).with_initial_value(20.0))
            .with_node(NodeSpec::new(sink_a.clone(), NodeKind::Sink).with_initial_value(4.0))
            .with_node(NodeSpec::new(sink_b.clone(), NodeKind::Sink))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge-1"),
                source.clone(),
                sink_a.clone(),
                TransferSpec::MetricScaled { metric: metric_a.clone(), factor: 1.0 },
            ))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge-2"),
                source.clone(),
                sink_b.clone(),
                TransferSpec::MetricScaled { metric: metric_a.clone(), factor: 1.0 },
            ));
        scenario.tracked_metrics.insert(metric_a);
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 1 }];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 1, max_steps: 5, capture: CaptureConfig::final_only() };
        let report = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report.final_node_values.get(&sink_a), Some(&8.0));
        assert_eq!(report.final_node_values.get(&sink_b), Some(&8.0));
        assert_eq!(report.final_node_values.get(&source), Some(&8.0));
        assert_eq!(report.steps_executed, 1);
    }

    #[test]
    fn deterministic_gate_balancer_uses_lane_identity_not_position() {
        let mut gates = GateRuntimeState::from_seed(42);

        let lane =
            |edge: usize| GateRoutingLane { target: Some((EdgeIndex::new(edge), 0)), weight: 1.0 };

        let mut pick = |lanes: &[GateRoutingLane]| {
            gates.picker(0, GateRoutingMode::Deterministic, lanes, 1).pick(lanes)
        };

        let first = pick(&[lane(0), lane(1)]).expect("first pick should exist");
        assert_eq!(first, 0, "first tie should pick the first lane");

        let second = pick(&[lane(2), lane(3)]).expect("second pick should exist");
        assert_eq!(
            second, 0,
            "new lane identities should not inherit prior index-scoped balancer history"
        );
    }

    #[test]
    fn run_single_sorting_gate_skips_zero_fraction_lane_keeps_weighted_routing() {
        let gate = NodeId::fixture("gate");
        let sink_a = NodeId::fixture("sink-a");
        let sink_b = NodeId::fixture("sink-b");

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-zero-fraction-gate"))
            .with_node(NodeSpec::new(gate.clone(), NodeKind::SortingGate).with_initial_value(4.0))
            .with_node(NodeSpec::new(sink_a.clone(), NodeKind::Pool))
            .with_node(NodeSpec::new(sink_b.clone(), NodeKind::Pool))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge-a"),
                gate.clone(),
                sink_a.clone(),
                TransferSpec::Fraction { numerator: 50, denominator: 100 },
            ))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge-b"),
                gate.clone(),
                sink_b.clone(),
                TransferSpec::Fraction { numerator: 0, denominator: 100 },
            ));
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 1 }];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 7, max_steps: 5, capture: CaptureConfig::final_only() };
        let report = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report.final_node_values.get(&sink_a), Some(&2.0));
        assert_eq!(report.final_node_values.get(&sink_b), Some(&0.0));
        assert_eq!(report.final_node_values.get(&gate), Some(&0.0));
    }

    #[test]
    fn run_single_push_all_group_skips_zero_request_edge() {
        let node_a = NodeId::fixture("a-source");
        let node_b = NodeId::fixture("b-sink");
        let node_c = NodeId::fixture("c-sink");

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-push-all-zero"))
            .with_node(pool_with_mode(
                "a-source",
                10.0,
                TriggerMode::Automatic,
                ActionMode::PushAll,
            ))
            .with_node(NodeSpec::new(node_b.clone(), NodeKind::Pool))
            .with_node(NodeSpec::new(node_c.clone(), NodeKind::Pool))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge-1"),
                node_a.clone(),
                node_b.clone(),
                TransferSpec::Fixed { amount: 2.0 },
            ))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge-2"),
                node_a.clone(),
                node_c.clone(),
                TransferSpec::Fraction { numerator: 0, denominator: 1 },
            ));
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 1 }];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 12, max_steps: 5, capture: CaptureConfig::final_only() };
        let report = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report.final_node_values.get(&node_a), Some(&8.0));
        assert_eq!(report.final_node_values.get(&node_b), Some(&2.0));
        assert_eq!(report.final_node_values.get(&node_c), Some(&0.0));
    }

    #[test]
    fn run_single_resource_transfer_quantizes_by_token_size() {
        let source = NodeId::fixture("source");
        let sink = NodeId::fixture("sink");

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-token-size"))
            .with_node(NodeSpec::new(source.clone(), NodeKind::Process).with_initial_value(5.0))
            .with_node(NodeSpec::new(sink.clone(), NodeKind::Sink))
            .with_edge(
                EdgeSpec::new(
                    EdgeId::fixture("edge"),
                    source.clone(),
                    sink.clone(),
                    TransferSpec::Fixed { amount: 3.0 },
                )
                .with_connection(EdgeConnectionConfig {
                    kind: ConnectionKind::Resource,
                    resource: crate::types::ResourceConnectionConfig { token_size: 2 },
                    state: StateConnectionConfig::default(),
                }),
            );
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 1 }];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 2, max_steps: 5, capture: CaptureConfig::final_only() };
        let report = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report.final_node_values.get(&source), Some(&3.0));
        assert_eq!(report.final_node_values.get(&sink), Some(&2.0));
        assert_eq!(report.steps_executed, 1);
    }

    #[test]
    fn run_single_transfer_expression_formula_is_deterministic() {
        let source = NodeId::fixture("source");
        let sink = NodeId::fixture("sink");

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-transfer-expression"))
            .with_node(NodeSpec::new(source.clone(), NodeKind::Process).with_initial_value(5.0))
            .with_node(NodeSpec::new(sink.clone(), NodeKind::Sink))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge"),
                source.clone(),
                sink.clone(),
                TransferSpec::Expression { formula: "min(available, next_step + 1)".to_string() },
            ));
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 2 }];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 8, max_steps: 10, capture: CaptureConfig::final_only() };
        let report_a = run_single(&compiled, &config).expect("run should succeed");
        let report_b = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report_a, report_b);
        assert_eq!(report_a.final_node_values.get(&source), Some(&0.0));
        assert_eq!(report_a.final_node_values.get(&sink), Some(&5.0));
    }

    #[test]
    fn run_single_transfer_expression_unknown_variable_returns_error() {
        let source = NodeId::fixture("source");
        let sink = NodeId::fixture("sink");

        let mut scenario =
            ScenarioSpec::new(ScenarioId::fixture("scenario-transfer-expression-error"))
                .with_node(NodeSpec::new(source.clone(), NodeKind::Process).with_initial_value(5.0))
                .with_node(NodeSpec::new(sink.clone(), NodeKind::Sink))
                .with_edge(EdgeSpec::new(
                    EdgeId::fixture("edge"),
                    source,
                    sink,
                    TransferSpec::Expression { formula: "missing + 1".to_string() },
                ));
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 1 }];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 8, max_steps: 10, capture: CaptureConfig::final_only() };
        let error = run_single(&compiled, &config).expect_err("unknown variable must fail");

        match error {
            RunError::InvalidRunConfig { name, reason } => {
                assert_eq!(name, "edges.edge.transfer.expression.formula");
                assert!(reason.contains("unknown variable `missing`"));
            }
            other => panic!("expected InvalidRunConfig, got {other:?}"),
        }
    }

    #[test]
    fn run_single_variable_random_interval_run_start_refreshes_once() {
        let source = NodeId::fixture("source");
        let sink = NodeId::fixture("sink");
        let seed = 171_u64;

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-variable-run-start"))
            .with_node(NodeSpec::new(source.clone(), NodeKind::Process).with_initial_value(20.0))
            .with_node(NodeSpec::new(sink.clone(), NodeKind::Sink))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge"),
                source.clone(),
                sink.clone(),
                TransferSpec::Expression { formula: "roll".to_string() },
            ));
        scenario.variables = VariableRuntimeConfig {
            update_timing: VariableUpdateTiming::RunStart,
            sources: BTreeMap::from([(
                "roll".to_string(),
                VariableSourceSpec::RandomInterval { min: 1, max: 3 },
            )]),
        };
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 3 }];

        let mut expected_rng = rng_from_seed(seed ^ VARIABLE_RNG_SALT);
        let roll = sample_closed_interval(1, 3, &mut expected_rng).expect("valid interval");

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed, max_steps: 10, capture: CaptureConfig::final_only() };
        let report_a = run_single(&compiled, &config).expect("run should succeed");
        let report_b = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report_a, report_b);
        assert_eq!(report_a.final_node_values.get(&sink), Some(&(roll * 3.0)));
        assert_eq!(report_a.final_node_values.get(&source), Some(&(20.0 - roll * 3.0)));
    }

    #[test]
    fn run_single_variable_random_interval_every_step_refreshes_each_step() {
        let source = NodeId::fixture("source");
        let sink = NodeId::fixture("sink");
        let seed = 272_u64;

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-variable-every-step"))
            .with_node(NodeSpec::new(source.clone(), NodeKind::Process).with_initial_value(20.0))
            .with_node(NodeSpec::new(sink.clone(), NodeKind::Sink))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge"),
                source.clone(),
                sink.clone(),
                TransferSpec::Expression { formula: "roll".to_string() },
            ));
        scenario.variables = VariableRuntimeConfig {
            update_timing: VariableUpdateTiming::EveryStep,
            sources: BTreeMap::from([(
                "roll".to_string(),
                VariableSourceSpec::RandomInterval { min: 1, max: 3 },
            )]),
        };
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 3 }];

        let mut expected_rng = rng_from_seed(seed ^ VARIABLE_RNG_SALT);
        let expected_total = (0..3)
            .map(|_| sample_closed_interval(1, 3, &mut expected_rng).expect("valid interval"))
            .sum::<f64>();

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed, max_steps: 10, capture: CaptureConfig::final_only() };
        let report = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report.final_node_values.get(&sink), Some(&expected_total));
        assert_eq!(report.final_node_values.get(&source), Some(&(20.0 - expected_total)));
    }

    #[test]
    fn run_single_variable_list_matrix_sampling_is_seed_stable() {
        let source = NodeId::fixture("source");
        let sink = NodeId::fixture("sink");
        let seed = 373_u64;

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-variable-list-matrix"))
            .with_node(NodeSpec::new(source.clone(), NodeKind::Process).with_initial_value(50.0))
            .with_node(NodeSpec::new(sink.clone(), NodeKind::Sink))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge"),
                source.clone(),
                sink.clone(),
                TransferSpec::Expression { formula: "list_pick + matrix_pick".to_string() },
            ));
        scenario.variables = VariableRuntimeConfig {
            update_timing: VariableUpdateTiming::EveryStep,
            sources: BTreeMap::from([
                (
                    "list_pick".to_string(),
                    VariableSourceSpec::RandomList { values: vec![1.0, 3.0, 5.0] },
                ),
                (
                    "matrix_pick".to_string(),
                    VariableSourceSpec::RandomMatrix { values: vec![vec![2.0, 4.0], vec![6.0]] },
                ),
            ]),
        };
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 2 }];

        let mut expected_rng = rng_from_seed(seed ^ VARIABLE_RNG_SALT);
        let expected_total = (0..2)
            .map(|_| {
                let list = sample_from_list(&[1.0, 3.0, 5.0], &mut expected_rng)
                    .expect("valid list source");
                let matrix = sample_from_matrix(&[vec![2.0, 4.0], vec![6.0]], &mut expected_rng)
                    .expect("valid matrix source");
                list + matrix
            })
            .sum::<f64>();

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed, max_steps: 10, capture: CaptureConfig::final_only() };
        let report_a = run_single(&compiled, &config).expect("run should succeed");
        let report_b = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report_a, report_b);
        assert_eq!(report_a.final_node_values.get(&sink), Some(&expected_total));
        assert_eq!(report_a.final_node_values.get(&source), Some(&(50.0 - expected_total)));
    }

    #[test]
    fn run_single_applies_state_modifier_to_next_step_deterministically() {
        let source = NodeId::fixture("source");
        let sink = NodeId::fixture("sink");

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-state-modifier"))
            .with_node(NodeSpec::new(source.clone(), NodeKind::Process).with_initial_value(2.0))
            .with_node(NodeSpec::new(sink.clone(), NodeKind::Sink))
            .with_edge(
                EdgeSpec::new(
                    EdgeId::fixture("state-edge"),
                    source.clone(),
                    sink.clone(),
                    TransferSpec::Remaining,
                )
                .with_connection(EdgeConnectionConfig {
                    kind: ConnectionKind::State,
                    resource: Default::default(),
                    state: StateConnectionConfig {
                        role: StateConnectionRole::Modifier,
                        formula: "+1".to_string(),
                        target: StateConnectionTarget::Node,
                        target_connection: None,
                        resource_filter: None,
                    },
                }),
            );
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 2 }];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 7, max_steps: 5, capture: CaptureConfig::final_only() };

        let report_a = run_single(&compiled, &config).expect("run should succeed");
        let report_b = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report_a, report_b);
        assert_eq!(report_a.final_node_values.get(&source), Some(&2.0));
        assert_eq!(report_a.final_node_values.get(&sink), Some(&4.0));
        assert_eq!(report_a.steps_executed, 2);
    }

    #[test]
    fn run_single_state_modifier_unknown_variable_returns_error() {
        let source = NodeId::fixture("source");
        let sink = NodeId::fixture("sink");

        let mut scenario =
            ScenarioSpec::new(ScenarioId::fixture("scenario-state-expression-error"))
                .with_node(NodeSpec::new(source.clone(), NodeKind::Process).with_initial_value(2.0))
                .with_node(NodeSpec::new(sink.clone(), NodeKind::Sink))
                .with_edge(
                    EdgeSpec::new(
                        EdgeId::fixture("state-edge"),
                        source,
                        sink,
                        TransferSpec::Remaining,
                    )
                    .with_connection(EdgeConnectionConfig {
                        kind: ConnectionKind::State,
                        resource: Default::default(),
                        state: StateConnectionConfig {
                            role: StateConnectionRole::Modifier,
                            formula: "+missing".to_string(),
                            target: StateConnectionTarget::Node,
                            target_connection: None,
                            resource_filter: None,
                        },
                    }),
                );
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 1 }];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 7, max_steps: 5, capture: CaptureConfig::final_only() };
        let error = run_single(&compiled, &config).expect_err("unknown variable must fail");

        match error {
            RunError::InvalidRunConfig { name, reason } => {
                assert_eq!(name, "edges.state-edge.connection.state.formula");
                assert!(reason.contains("unknown variable `missing`"));
            }
            other => panic!("expected InvalidRunConfig, got {other:?}"),
        }
    }

    #[test]
    fn run_single_state_formula_expression_uses_deterministic_graph_values() {
        let source = NodeId::fixture("source");
        let sink = NodeId::fixture("sink");

        let mut scenario =
            ScenarioSpec::new(ScenarioId::fixture("scenario-state-expression-graph"))
                .with_node(NodeSpec::new(source.clone(), NodeKind::Process).with_initial_value(1.0))
                .with_node(NodeSpec::new(sink.clone(), NodeKind::Sink))
                .with_edge(
                    EdgeSpec::new(
                        EdgeId::fixture("state-edge"),
                        source.clone(),
                        sink.clone(),
                        TransferSpec::Remaining,
                    )
                    .with_connection(EdgeConnectionConfig {
                        kind: ConnectionKind::State,
                        resource: Default::default(),
                        state: StateConnectionConfig {
                            role: StateConnectionRole::Modifier,
                            formula: "+next_step".to_string(),
                            target: StateConnectionTarget::Node,
                            target_connection: None,
                            resource_filter: None,
                        },
                    }),
                );
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 2 }];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 16, max_steps: 10, capture: CaptureConfig::final_only() };
        let report_a = run_single(&compiled, &config).expect("run should succeed");
        let report_b = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report_a, report_b);
        assert_eq!(report_a.final_node_values.get(&source), Some(&1.0));
        assert_eq!(report_a.final_node_values.get(&sink), Some(&3.0));
    }

    #[test]
    fn run_single_passive_trigger_mode_fires_on_state_trigger() {
        let trigger = NodeId::fixture("trigger");
        let actor = NodeId::fixture("actor");
        let sink = NodeId::fixture("sink");

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-passive-trigger"))
            .with_node(NodeSpec::new(trigger.clone(), NodeKind::Process).with_initial_value(1.0))
            .with_node(pool_with_mode("actor", 3.0, TriggerMode::Passive, ActionMode::PushAny))
            .with_node(NodeSpec::new(sink.clone(), NodeKind::Pool))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("resource-edge"),
                actor.clone(),
                sink.clone(),
                TransferSpec::Fixed { amount: 1.0 },
            ))
            .with_edge(
                EdgeSpec::new(
                    EdgeId::fixture("state-trigger"),
                    trigger,
                    actor.clone(),
                    TransferSpec::Remaining,
                )
                .with_connection(EdgeConnectionConfig {
                    kind: ConnectionKind::State,
                    resource: Default::default(),
                    state: StateConnectionConfig {
                        role: StateConnectionRole::Trigger,
                        formula: "*".to_string(),
                        target: StateConnectionTarget::Node,
                        target_connection: None,
                        resource_filter: None,
                    },
                }),
            );
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 1 }];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 9, max_steps: 5, capture: CaptureConfig::final_only() };
        let report = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report.final_node_values.get(&actor), Some(&2.0));
        assert_eq!(report.final_node_values.get(&sink), Some(&1.0));
    }

    #[test]
    fn run_single_trigger_gate_fires_passive_target_sorted_before_gate() {
        let actor = NodeId::fixture("actor");
        let gate = NodeId::fixture("gate");
        let sink = NodeId::fixture("sink");

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-gate-trigger-order"))
            .with_node(pool_with_mode("actor", 5.0, TriggerMode::Passive, ActionMode::PushAny))
            .with_node(NodeSpec::new(gate.clone(), NodeKind::TriggerGate))
            .with_node(NodeSpec::new(sink.clone(), NodeKind::Pool))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("resource-edge"),
                actor.clone(),
                sink.clone(),
                TransferSpec::Fixed { amount: 1.0 },
            ))
            .with_edge(
                EdgeSpec::new(
                    EdgeId::fixture("state-trigger"),
                    gate,
                    actor.clone(),
                    TransferSpec::Remaining,
                )
                .with_connection(EdgeConnectionConfig {
                    kind: ConnectionKind::State,
                    resource: Default::default(),
                    state: StateConnectionConfig {
                        role: StateConnectionRole::Trigger,
                        formula: "*".to_string(),
                        target: StateConnectionTarget::Node,
                        target_connection: None,
                        resource_filter: None,
                    },
                }),
            );
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 1 }];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 11, max_steps: 5, capture: CaptureConfig::final_only() };
        let report = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report.final_node_values.get(&actor), Some(&4.0));
        assert_eq!(report.final_node_values.get(&sink), Some(&1.0));
    }

    #[test]
    fn run_single_interactive_trigger_mode_does_not_fire_without_input() {
        let actor = NodeId::fixture("actor");
        let sink = NodeId::fixture("sink");

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-interactive"))
            .with_node(pool_with_mode("actor", 3.0, TriggerMode::Interactive, ActionMode::PushAny))
            .with_node(NodeSpec::new(sink.clone(), NodeKind::Pool))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("resource-edge"),
                actor.clone(),
                sink.clone(),
                TransferSpec::Fixed { amount: 1.0 },
            ));
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 1 }];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 10, max_steps: 5, capture: CaptureConfig::final_only() };
        let report = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report.final_node_values.get(&actor), Some(&3.0));
        assert_eq!(report.final_node_values.get(&sink), Some(&0.0));
    }

    #[test]
    fn run_single_enabling_trigger_mode_fires_at_start_only() {
        let actor = NodeId::fixture("actor");
        let sink = NodeId::fixture("sink");

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-enabling"))
            .with_node(pool_with_mode("actor", 3.0, TriggerMode::Enabling, ActionMode::PushAny))
            .with_node(NodeSpec::new(sink.clone(), NodeKind::Pool))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("resource-edge"),
                actor.clone(),
                sink.clone(),
                TransferSpec::Fixed { amount: 1.0 },
            ));
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 2 }];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 11, max_steps: 5, capture: CaptureConfig::final_only() };
        let report = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report.final_node_values.get(&actor), Some(&2.0));
        assert_eq!(report.final_node_values.get(&sink), Some(&1.0));
        assert_eq!(report.steps_executed, 2);
    }

    #[test]
    fn run_single_push_all_requires_full_amounts() {
        let source = NodeId::fixture("source");
        let sink_a = NodeId::fixture("sink-a");
        let sink_b = NodeId::fixture("sink-b");

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-push-all"))
            .with_node(pool_with_mode("source", 3.0, TriggerMode::Automatic, ActionMode::PushAll))
            .with_node(NodeSpec::new(sink_a.clone(), NodeKind::Pool))
            .with_node(NodeSpec::new(sink_b.clone(), NodeKind::Pool))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge-a"),
                source.clone(),
                sink_a.clone(),
                TransferSpec::Fixed { amount: 2.0 },
            ))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge-b"),
                source.clone(),
                sink_b.clone(),
                TransferSpec::Fixed { amount: 2.0 },
            ));
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 1 }];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 12, max_steps: 5, capture: CaptureConfig::final_only() };
        let report = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report.final_node_values.get(&source), Some(&3.0));
        assert_eq!(report.final_node_values.get(&sink_a), Some(&0.0));
        assert_eq!(report.final_node_values.get(&sink_b), Some(&0.0));
    }

    #[test]
    fn run_single_push_any_uses_available_amounts() {
        let source = NodeId::fixture("source");
        let sink_a = NodeId::fixture("sink-a");
        let sink_b = NodeId::fixture("sink-b");

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-push-any"))
            .with_node(pool_with_mode("source", 3.0, TriggerMode::Automatic, ActionMode::PushAny))
            .with_node(NodeSpec::new(sink_a.clone(), NodeKind::Pool))
            .with_node(NodeSpec::new(sink_b.clone(), NodeKind::Pool))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge-a"),
                source.clone(),
                sink_a.clone(),
                TransferSpec::Fixed { amount: 2.0 },
            ))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge-b"),
                source.clone(),
                sink_b.clone(),
                TransferSpec::Fixed { amount: 2.0 },
            ));
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 1 }];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 13, max_steps: 5, capture: CaptureConfig::final_only() };
        let report = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report.final_node_values.get(&source), Some(&0.0));
        assert_eq!(report.final_node_values.get(&sink_a), Some(&2.0));
        assert_eq!(report.final_node_values.get(&sink_b), Some(&1.0));
    }

    #[test]
    fn run_single_pull_all_requires_full_inputs() {
        let source_a = NodeId::fixture("source-a");
        let source_b = NodeId::fixture("source-b");
        let sink = NodeId::fixture("sink");

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-pull-all"))
            .with_node(NodeSpec::new(source_a.clone(), NodeKind::Pool).with_initial_value(2.0))
            .with_node(NodeSpec::new(source_b.clone(), NodeKind::Pool).with_initial_value(1.0))
            .with_node(pool_with_mode("sink", 0.0, TriggerMode::Automatic, ActionMode::PullAll))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge-a"),
                source_a.clone(),
                sink.clone(),
                TransferSpec::Fixed { amount: 2.0 },
            ))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge-b"),
                source_b.clone(),
                sink.clone(),
                TransferSpec::Fixed { amount: 2.0 },
            ));
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 1 }];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 14, max_steps: 5, capture: CaptureConfig::final_only() };
        let report = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report.final_node_values.get(&source_a), Some(&2.0));
        assert_eq!(report.final_node_values.get(&source_b), Some(&1.0));
        assert_eq!(report.final_node_values.get(&sink), Some(&0.0));
    }

    #[test]
    fn run_single_pull_any_uses_available_inputs() {
        let source_a = NodeId::fixture("source-a");
        let source_b = NodeId::fixture("source-b");
        let sink = NodeId::fixture("sink");

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-pull-any"))
            .with_node(NodeSpec::new(source_a.clone(), NodeKind::Pool).with_initial_value(2.0))
            .with_node(NodeSpec::new(source_b.clone(), NodeKind::Pool).with_initial_value(1.0))
            .with_node(pool_with_mode("sink", 0.0, TriggerMode::Automatic, ActionMode::PullAny))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge-a"),
                source_a.clone(),
                sink.clone(),
                TransferSpec::Fixed { amount: 2.0 },
            ))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge-b"),
                source_b.clone(),
                sink.clone(),
                TransferSpec::Fixed { amount: 2.0 },
            ));
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 1 }];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 15, max_steps: 5, capture: CaptureConfig::final_only() };
        let report = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report.final_node_values.get(&source_a), Some(&0.0));
        assert_eq!(report.final_node_values.get(&source_b), Some(&0.0));
        assert_eq!(report.final_node_values.get(&sink), Some(&3.0));
    }

    #[test]
    fn run_single_delay_node_releases_resources_after_configured_delay() {
        let source = NodeId::fixture("source");
        let delay = NodeId::fixture("delay");
        let sink = NodeId::fixture("sink");

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-delay-timeline"))
            .with_node(pool_with_mode("source", 3.0, TriggerMode::Automatic, ActionMode::PushAny))
            .with_node(NodeSpec::new(delay.clone(), NodeKind::Delay).with_config(
                NodeConfig::Delay(DelayNodeConfig {
                    delay_steps: 2,
                    mode: NodeModeConfig {
                        trigger_mode: TriggerMode::Automatic,
                        action_mode: ActionMode::PushAny,
                    },
                }),
            ))
            .with_node(NodeSpec::new(sink.clone(), NodeKind::Pool))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge-source-delay"),
                source.clone(),
                delay.clone(),
                TransferSpec::Fixed { amount: 1.0 },
            ))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge-delay-sink"),
                delay.clone(),
                sink.clone(),
                TransferSpec::Remaining,
            ));
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 4 }];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 31, max_steps: 10, capture: CaptureConfig::final_only() };
        let report = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report.final_node_values.get(&source), Some(&0.0));
        assert_eq!(report.final_node_values.get(&delay), Some(&1.0));
        assert_eq!(report.final_node_values.get(&sink), Some(&2.0));
    }

    #[test]
    fn run_single_queue_releases_one_resource_per_step() {
        let source = NodeId::fixture("source");
        let queue = NodeId::fixture("queue");
        let sink = NodeId::fixture("sink");

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-queue-timeline"))
            .with_node(pool_with_mode("source", 3.0, TriggerMode::Automatic, ActionMode::PushAny))
            .with_node(NodeSpec::new(queue.clone(), NodeKind::Queue).with_config(
                NodeConfig::Queue(QueueNodeConfig {
                    capacity: None,
                    release_per_step: 1,
                    mode: NodeModeConfig {
                        trigger_mode: TriggerMode::Automatic,
                        action_mode: ActionMode::PushAny,
                    },
                }),
            ))
            .with_node(NodeSpec::new(sink.clone(), NodeKind::Pool))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge-source-queue"),
                source.clone(),
                queue.clone(),
                TransferSpec::Remaining,
            ))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge-queue-sink"),
                queue.clone(),
                sink.clone(),
                TransferSpec::Remaining,
            ));
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 3 }];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 32, max_steps: 10, capture: CaptureConfig::final_only() };
        let report = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report.final_node_values.get(&source), Some(&0.0));
        assert_eq!(report.final_node_values.get(&queue), Some(&1.0));
        assert_eq!(report.final_node_values.get(&sink), Some(&2.0));
    }

    #[test]
    fn run_single_rejects_unresolvable_capture_keys() {
        let source = NodeId::fixture("source");
        let sink = NodeId::fixture("sink");
        let metric_sink = MetricKey::fixture("sink");

        let build = || {
            let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-capture-validate"))
                .with_node(NodeSpec::new(source.clone(), NodeKind::Source).with_initial_value(1.0))
                .with_node(NodeSpec::new(sink.clone(), NodeKind::Sink))
                .with_edge(EdgeSpec::new(
                    EdgeId::fixture("edge"),
                    source.clone(),
                    sink.clone(),
                    TransferSpec::Fixed { amount: 1.0 },
                ));
            scenario.tracked_metrics.insert(metric_sink.clone());
            scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 1 }];
            compile_scenario(&scenario).expect("scenario should compile")
        };

        let compiled = build();
        let capture = CaptureConfig::default()
            .with_metrics(Selection::Only(BTreeSet::from([MetricKey::fixture("snk")])));
        let config = RunConfig { seed: 1, max_steps: 5, capture };
        match run_single(&compiled, &config) {
            Err(RunError::InvalidRunConfig { name, .. }) => {
                assert_eq!(name, "run.capture.metrics.snk");
            }
            other => panic!("expected InvalidRunConfig, got {other:?}"),
        }

        let capture = CaptureConfig::default()
            .with_nodes(Selection::Only(BTreeSet::from([NodeId::fixture("nope")])));
        let config = RunConfig { seed: 1, max_steps: 5, capture };
        match run_single(&compiled, &config) {
            Err(RunError::InvalidRunConfig { name, .. }) => {
                assert_eq!(name, "run.capture.nodes.nope");
            }
            other => panic!("expected InvalidRunConfig, got {other:?}"),
        }

        let capture = CaptureConfig::default()
            .with_metrics(Selection::Only(BTreeSet::from([metric_sink.clone()])))
            .with_nodes(Selection::Only(BTreeSet::from([sink.clone()])));
        let config = RunConfig { seed: 1, max_steps: 5, capture };
        run_single(&compiled, &config).expect("valid capture keys should run");
    }

    #[test]
    fn run_single_pool_capacity_bounds_stored_value() {
        let source = NodeId::fixture("source");
        let pool = NodeId::fixture("pool");

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-pool-capacity"))
            .with_node(pool_with_mode("source", 100.0, TriggerMode::Automatic, ActionMode::PushAny))
            .with_node(NodeSpec::new(pool.clone(), NodeKind::Pool).with_config(NodeConfig::Pool(
                PoolNodeConfig {
                    capacity: Some(10),
                    allow_negative_start: false,
                    mode: NodeModeConfig::default(),
                },
            )))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge-source-pool"),
                source.clone(),
                pool.clone(),
                TransferSpec::Fixed { amount: 5.0 },
            ));
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 3 }];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 34, max_steps: 10, capture: CaptureConfig::final_only() };
        let report = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report.final_node_values.get(&pool), Some(&10.0));
        assert_eq!(report.final_node_values.get(&source), Some(&90.0));
    }

    #[test]
    fn run_single_queue_capacity_bounds_held_inventory() {
        let source = NodeId::fixture("source");
        let queue = NodeId::fixture("queue");

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-queue-capacity"))
            .with_node(pool_with_mode("source", 5.0, TriggerMode::Automatic, ActionMode::PushAny))
            .with_node(NodeSpec::new(queue.clone(), NodeKind::Queue).with_config(
                NodeConfig::Queue(QueueNodeConfig {
                    capacity: Some(2),
                    release_per_step: 1,
                    mode: NodeModeConfig {
                        trigger_mode: TriggerMode::Automatic,
                        action_mode: ActionMode::PushAny,
                    },
                }),
            ))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge-source-queue"),
                source.clone(),
                queue.clone(),
                TransferSpec::Remaining,
            ));
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 3 }];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 33, max_steps: 10, capture: CaptureConfig::final_only() };
        let report = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report.final_node_values.get(&queue), Some(&2.0));
        assert_eq!(report.final_node_values.get(&source), Some(&3.0));
    }

    #[test]
    fn run_single_delay_queue_timeline_replay_is_deterministic() {
        let source = NodeId::fixture("source");
        let delay = NodeId::fixture("delay");
        let queue = NodeId::fixture("queue");
        let sink = NodeId::fixture("sink");

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-delay-queue-replay"))
            .with_node(pool_with_mode("source", 4.0, TriggerMode::Automatic, ActionMode::PushAny))
            .with_node(NodeSpec::new(delay.clone(), NodeKind::Delay).with_config(
                NodeConfig::Delay(DelayNodeConfig {
                    delay_steps: 2,
                    mode: NodeModeConfig {
                        trigger_mode: TriggerMode::Automatic,
                        action_mode: ActionMode::PushAny,
                    },
                }),
            ))
            .with_node(NodeSpec::new(queue.clone(), NodeKind::Queue).with_config(
                NodeConfig::Queue(QueueNodeConfig {
                    capacity: None,
                    release_per_step: 1,
                    mode: NodeModeConfig {
                        trigger_mode: TriggerMode::Automatic,
                        action_mode: ActionMode::PushAny,
                    },
                }),
            ))
            .with_node(NodeSpec::new(sink.clone(), NodeKind::Pool))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge-source-delay"),
                source.clone(),
                delay.clone(),
                TransferSpec::Fixed { amount: 1.0 },
            ))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge-delay-queue"),
                delay.clone(),
                queue.clone(),
                TransferSpec::Remaining,
            ))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge-queue-sink"),
                queue.clone(),
                sink.clone(),
                TransferSpec::Remaining,
            ));
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 6 }];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 33, max_steps: 10, capture: CaptureConfig::final_only() };
        let report_a = run_single(&compiled, &config).expect("run should succeed");
        let report_b = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report_a, report_b);
        assert_eq!(report_a.final_node_values.get(&sink), Some(&3.0));
        assert_eq!(report_a.final_node_values.get(&queue), Some(&1.0));
    }

    #[test]
    fn run_single_stops_on_node_end_condition() {
        let source = NodeId::fixture("source");
        let sink = NodeId::fixture("sink");

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-node-end"))
            .with_node(NodeSpec::new(source.clone(), NodeKind::Source).with_initial_value(1.0))
            .with_node(NodeSpec::new(sink.clone(), NodeKind::Sink))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge"),
                source.clone(),
                sink.clone(),
                TransferSpec::Fixed { amount: 1.0 },
            ));
        scenario.end_conditions = vec![EndConditionSpec::NodeAtLeast {
            node_id: sink.clone(),
            value_scaled: scaled(2.0),
        }];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 3, max_steps: 10, capture: CaptureConfig::final_only() };
        let report = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report.steps_executed, 2);
        assert!(report.completed);
        assert_eq!(report.final_node_values.get(&sink), Some(&2.0));
    }

    #[test]
    fn run_single_stops_on_nested_metric_end_condition() {
        let source = NodeId::fixture("source");
        let sink = NodeId::fixture("sink");
        let metric_sink = MetricKey::fixture("sink");

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-metric-end"))
            .with_node(NodeSpec::new(source.clone(), NodeKind::Source).with_initial_value(1.0))
            .with_node(NodeSpec::new(sink.clone(), NodeKind::Sink))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge"),
                source,
                sink.clone(),
                TransferSpec::Fixed { amount: 1.0 },
            ));
        scenario.tracked_metrics.insert(metric_sink.clone());
        scenario.end_conditions = vec![EndConditionSpec::All(vec![
            EndConditionSpec::MetricAtLeast { metric: metric_sink, value_scaled: scaled(2.0) },
            EndConditionSpec::Any(vec![
                EndConditionSpec::NodeAtLeast { node_id: sink.clone(), value_scaled: scaled(2.0) },
                EndConditionSpec::MaxSteps { steps: 99 },
            ]),
        ])];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 4, max_steps: 10, capture: CaptureConfig::final_only() };
        let report = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report.steps_executed, 2);
        assert!(report.completed);
        assert_eq!(report.final_metrics.get(&MetricKey::fixture("sink")), Some(&2.0));
    }

    #[test]
    fn run_single_stops_at_run_max_steps_when_end_condition_is_not_met() {
        let source = NodeId::fixture("source");
        let sink = NodeId::fixture("sink");

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-run-max"))
            .with_node(NodeSpec::new(source.clone(), NodeKind::Source).with_initial_value(1.0))
            .with_node(NodeSpec::new(sink, NodeKind::Sink))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge"),
                source,
                NodeId::fixture("sink"),
                TransferSpec::Fixed { amount: 1.0 },
            ));
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 10 }];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 5, max_steps: 3, capture: CaptureConfig::final_only() };
        let report = run_single(&compiled, &config).expect("run should succeed");

        assert_eq!(report.steps_executed, 3);
        assert!(!report.completed);
    }

    #[test]
    fn run_single_capture_respects_step_zero_interval_and_final_without_duplicates() {
        let source = NodeId::fixture("source");
        let sink = NodeId::fixture("sink");
        let metric_sink = MetricKey::fixture("sink");

        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("scenario-capture"))
            .with_node(NodeSpec::new(source.clone(), NodeKind::Source).with_initial_value(1.0))
            .with_node(NodeSpec::new(sink, NodeKind::Sink))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("edge"),
                source,
                NodeId::fixture("sink"),
                TransferSpec::Fixed { amount: 1.0 },
            ));
        scenario.tracked_metrics.insert(metric_sink.clone());
        scenario.end_conditions = vec![EndConditionSpec::MaxSteps { steps: 1 }];

        let compiled = compile_scenario(&scenario).expect("scenario should compile");
        let config = RunConfig { seed: 6, max_steps: 10, capture: CaptureConfig::default() };
        let report = run_single(&compiled, &config).expect("run should succeed");

        let snapshot_steps =
            report.node_snapshots.iter().map(|snapshot| snapshot.step).collect::<Vec<_>>();
        assert_eq!(snapshot_steps, vec![0, 1]);

        let metric_steps = report
            .series
            .get(&metric_sink)
            .expect("tracked metric should be captured")
            .points
            .iter()
            .map(|point| point.step)
            .collect::<Vec<_>>();
        assert_eq!(metric_steps, vec![0, 1]);
    }

    fn scaled(value: f64) -> i64 {
        (value * VALUE_SCALE).round() as i64
    }

    fn pool_with_mode(
        id: &str,
        initial_value: f64,
        trigger_mode: TriggerMode,
        action_mode: ActionMode,
    ) -> NodeSpec {
        NodeSpec::new(NodeId::fixture(id), NodeKind::Pool)
            .with_initial_value(initial_value)
            .with_config(NodeConfig::Pool(PoolNodeConfig {
                capacity: None,
                allow_negative_start: false,
                mode: NodeModeConfig { trigger_mode, action_mode },
            }))
    }
}
