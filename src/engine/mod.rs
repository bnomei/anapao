//! Step engine that advances a compiled scenario under a seeded run config.
//!
//! Owns per-run state (node values, metrics, variables, delays/queues), evaluates
//! edges and expressions, applies capacity/backpressure rules, samples stochastic
//! variable and gate draws from salted RNGs, and optionally streams ordered run
//! events. Callers should prefer [`crate::Simulator`]; this module is the
//! execution core used by single-run and batch paths.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    num::NonZeroU64,
};

use crate::error::RunError;
use crate::events::{
    EventSink, EventSinkError, MetricSnapshotEvent, RunEvent, StepEndEvent, StepStartEvent,
    TransferEvent,
};
use crate::expr::{CompiledExpr, ExprError, ExprRuntime};
use crate::plan::{
    CompiledEdge, CompiledNode, CompiledTransfer, EdgeIndex, NodeIndex, RoutingPlan,
    TransferControl, TriggerTarget,
};
use crate::rng::{rng_from_seed, BaseRng};
use crate::stochastic::{
    sample_chance_percent, sample_closed_interval, sample_from_list, sample_from_matrix,
    weighted_index_sampler, WeightedIndexSampler,
};
use crate::types::{
    AggregationConfig, CaptureConfig, CaptureSchedule, EdgeId, EndConditionSpec, ManifestRef,
    MetricKey, NodeBehavior, NodeId, NodeModeConfig, NodeSnapshot, RunConfig, RunReport, Selection,
    SeriesPoint, SeriesTable, TransferRecord, TriggerMode, VariableSnapshot, VariableSourceSpec,
    VariableUpdateTiming,
};
use crate::CompiledScenario;

const VALUE_SCALE: f64 = 1_000_000.0;
/// Largest magnitude whose product with [`VALUE_SCALE`] stays below 2^53.
const WHOLE_NUMBER_LIMIT: f64 = 9.0e9;
/// 1.5 * 2^52: adding and subtracting it rounds a small value to an integer.
const WHOLE_SNAP: f64 = 6_755_399_441_055_744.0;
const VARIABLE_RNG_SALT: u64 = 0xA11C_E5E0_0023_0001;
const GATE_RNG_SALT: u64 = 0xA11C_E5E0_0023_0002;

#[derive(Debug, Clone, PartialEq)]
/// Mutable step-local inventory for one run: step counter, node values, metrics.
pub(crate) struct EngineState {
    pub step: u64,
    pub node_values: Vec<f64>,
    /// Values of [`CompiledScenario::tracked_metrics`], in the same order.
    pub metrics: Vec<f64>,
}

/// Private retention sink for the single shared simulation transition loop.
///
/// It owns the full single-run report shape while keeping capture policy decisions
/// separate from event emission. Transfer records are retained only when selected;
/// each step's transient records remain available long enough for live events.
struct FullReportCollector<'a> {
    capture: &'a CaptureConfig,
    report: RunReport,
    captured_steps: BTreeSet<u64>,
    step_transfers: Vec<TransferRecord>,
    emit_transfers: bool,
}

trait TransferCollector {
    fn wants_transfer_records(&self) -> bool;
    fn record_transfer(&mut self, transfer: TransferRecord);
}

trait RunCollector: TransferCollector {
    type Output;

    fn capture_step(
        &mut self,
        compiled: &CompiledScenario,
        state: &EngineState,
        runtime_variables: &BTreeMap<String, f64>,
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
        Self {
            capture: &config.capture,
            report: RunReport::new(compiled.scenario_id().clone(), config.seed),
            captured_steps: BTreeSet::new(),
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
        runtime_variables: &BTreeMap<String, f64>,
        force: bool,
    ) {
        if !should_capture_step(self.capture, state.step, force)
            || !self.captured_steps.insert(state.step)
        {
            return;
        }

        let mut snapshot = NodeSnapshot::new(state.step);
        for (index, node_id) in compiled.node_ids().iter().enumerate() {
            if selected(self.capture.nodes(), node_id) {
                snapshot
                    .values
                    .insert(node_id.clone(), canonicalize_float(state.node_values[index]));
            }
        }
        if !snapshot.values.is_empty() {
            self.report.node_snapshots.push(snapshot);
        }

        if !runtime_variables.is_empty() && !self.capture.variables().is_none() {
            let mut snapshot = VariableSnapshot::new(state.step);
            for (name, value) in runtime_variables {
                if selected(self.capture.variables(), name) {
                    snapshot.values.insert(name.clone(), canonicalize_float(*value));
                }
            }
            if !snapshot.values.is_empty() {
                self.report.variable_snapshots.push(snapshot);
            }
        }

        match self.capture.metrics() {
            Selection::None => {}
            Selection::All => {
                for (metric, value) in compiled.tracked_metrics().iter().zip(&state.metrics) {
                    let table = self
                        .report
                        .series
                        .entry(metric.clone())
                        .or_insert_with(|| SeriesTable::new(metric.clone()));
                    table.points.push(SeriesPoint::new(state.step, canonicalize_float(*value)));
                }
            }
            Selection::Only(metrics) => {
                for metric in metrics {
                    let value = metric_value(compiled, state, metric);
                    let table = self
                        .report
                        .series
                        .entry(metric.clone())
                        .or_insert_with(|| SeriesTable::new(metric.clone()));
                    table.points.push(SeriesPoint::new(state.step, canonicalize_float(value)));
                }
            }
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
        self.report.final_node_values = compiled
            .node_ids()
            .iter()
            .enumerate()
            .map(|(index, node_id)| (node_id.clone(), canonicalize_float(state.node_values[index])))
            .collect();
        self.report.final_metrics = metric_map(compiled, state);
        self.report
    }
}

impl TransferCollector for FullReportCollector<'_> {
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
/// terminal node map. Batch aggregation needs only final metadata plus the
/// explicitly requested metric observations.
#[derive(Debug)]
pub(crate) struct BatchSample {
    pub(crate) seed: u64,
    pub(crate) completed: bool,
    pub(crate) steps_executed: u64,
    pub(crate) final_metrics: BTreeMap<MetricKey, f64>,
    pub(crate) manifest: Option<ManifestRef>,
    pub(crate) series: BTreeMap<MetricKey, SeriesTable>,
}

/// Batch-only metric selection resolved from the immutable compiled plan before
/// any seed starts. Keeping this private prevents the compiled-plan lookup from
/// leaking into the per-step compact collector path.
#[derive(Debug)]
pub(crate) enum ResolvedAggregationSelection {
    None,
    All,
    Only(Vec<ResolvedAggregationMetric>),
}

#[derive(Debug)]
pub(crate) struct ResolvedAggregationMetric {
    metric: MetricKey,
    source: ResolvedAggregationMetricSource,
}

#[derive(Debug)]
enum ResolvedAggregationMetricSource {
    Node(usize),
    TrackedTotal,
}

impl ResolvedAggregationMetric {
    fn value(&self, state: &EngineState) -> f64 {
        match self.source {
            ResolvedAggregationMetricSource::Node(index) => {
                canonicalize_float(state.node_values[index])
            }
            ResolvedAggregationMetricSource::TrackedTotal => total_node_value(state),
        }
    }
}

/// Private compact collector for batch aggregation.
///
/// It is intentionally separate from `FullReportCollector`: batch execution
/// never allocates report-only diagnostics that it would immediately discard.
struct BatchSampleCollector<'a> {
    aggregation: &'a AggregationConfig,
    metrics: &'a ResolvedAggregationSelection,
    last_captured_step: Option<u64>,
    series: BTreeMap<MetricKey, SeriesTable>,
    seed: u64,
}

impl<'a> BatchSampleCollector<'a> {
    fn new(
        aggregation: &'a AggregationConfig,
        metrics: &'a ResolvedAggregationSelection,
        seed: u64,
    ) -> Self {
        Self { aggregation, metrics, last_captured_step: None, series: BTreeMap::new(), seed }
    }
}

impl RunCollector for BatchSampleCollector<'_> {
    type Output = BatchSample;

    fn capture_step(
        &mut self,
        compiled: &CompiledScenario,
        state: &EngineState,
        _runtime_variables: &BTreeMap<String, f64>,
        force: bool,
    ) {
        if !should_capture_aggregation_step(self.aggregation, state.step, force)
            || self.last_captured_step == Some(state.step)
        {
            return;
        }
        self.last_captured_step = Some(state.step);

        match self.metrics {
            ResolvedAggregationSelection::None => {}
            ResolvedAggregationSelection::All => {
                for (metric, value) in compiled.tracked_metrics().iter().zip(&state.metrics) {
                    let table = self
                        .series
                        .entry(metric.clone())
                        .or_insert_with(|| SeriesTable::new(metric.clone()));
                    table.points.push(SeriesPoint::new(state.step, canonicalize_float(*value)));
                }
            }
            ResolvedAggregationSelection::Only(metrics) => {
                for metric in metrics {
                    let table = self
                        .series
                        .entry(metric.metric.clone())
                        .or_insert_with(|| SeriesTable::new(metric.metric.clone()));
                    table.points.push(SeriesPoint::new(state.step, metric.value(state)));
                }
            }
        }
    }

    fn captures_final(&self) -> bool {
        captures_final(self.aggregation.schedule())
    }

    fn drain_step_transfers(&mut self) -> impl Iterator<Item = TransferRecord> {
        std::iter::empty()
    }

    fn finish(
        self,
        compiled: &CompiledScenario,
        state: &EngineState,
        completed: bool,
    ) -> BatchSample {
        BatchSample {
            seed: self.seed,
            completed,
            steps_executed: state.step,
            final_metrics: metric_map(compiled, state),
            manifest: None,
            series: self.series,
        }
    }
}

impl TransferCollector for BatchSampleCollector<'_> {
    fn wants_transfer_records(&self) -> bool {
        false
    }

    fn record_transfer(&mut self, _transfer: TransferRecord) {}
}

#[derive(Debug)]
struct VariableRuntimeState {
    timing: VariableUpdateTiming,
    sources: BTreeMap<String, VariableSourceSpec>,
    values: BTreeMap<String, f64>,
    rng: BaseRng,
}

/// Borrowed view of ASTs retained by the immutable compiled plan.
#[derive(Debug, Clone, Copy)]
struct ExpressionPlanRef<'a>(&'a CompiledScenario);

impl<'a> ExpressionPlanRef<'a> {
    fn new(compiled: &'a CompiledScenario) -> Self {
        Self(compiled)
    }

    fn transfer_expression(&self, edge_id: &EdgeId) -> Option<&'a CompiledExpr> {
        let edge = EdgeIndex::new(self.0.edge_index(edge_id)?);
        self.0.expressions().transfer(edge)
    }

    fn state_expression(&self, edge_id: &EdgeId) -> Option<&'a CompiledExpr> {
        let edge = EdgeIndex::new(self.0.edge_index(edge_id)?);
        self.0.expressions().state(edge)
    }
}

impl VariableRuntimeState {
    fn from_compiled(compiled: &CompiledScenario, seed: u64) -> Self {
        Self {
            timing: compiled.variables().update_timing.clone(),
            sources: compiled.variables().sources.clone(),
            values: BTreeMap::new(),
            rng: rng_from_seed(seed ^ VARIABLE_RNG_SALT),
        }
    }

    fn refresh_initial(&mut self) {
        if matches!(self.timing, VariableUpdateTiming::RunStart) {
            self.refresh_all();
        }
    }

    fn refresh_for_step(&mut self, _step: u64) {
        if matches!(self.timing, VariableUpdateTiming::EveryStep) {
            self.refresh_all();
        }
    }

    fn values(&self) -> &BTreeMap<String, f64> {
        &self.values
    }

    fn refresh_all(&mut self) {
        for (name, source) in &self.sources {
            if let Some(value) = sample_variable_source(source, &mut self.rng) {
                self.values.insert(name.clone(), canonicalize_float(value));
            }
        }
    }
}

#[derive(Debug)]
struct GateRuntimeState {
    rng: BaseRng,
    /// Weighted round-robin score per gate node and lane from its last routing.
    balancers: BTreeMap<usize, Vec<(Option<EdgeIndex>, f64)>>,
}

impl GateRuntimeState {
    fn from_seed(seed: u64) -> Self {
        Self { rng: rng_from_seed(seed ^ GATE_RNG_SALT), balancers: BTreeMap::new() }
    }

    /// Resolves what every token of one routing pass shares: weights and tables.
    fn picker(
        &mut self,
        gate: usize,
        mode: GateRoutingMode,
        lanes: &[GateRoutingLane],
    ) -> GatePicker<'_> {
        match mode {
            GateRoutingMode::Deterministic => {
                let total_weight = total_lane_weight(lanes);
                if !total_weight.is_finite() || total_weight <= 0.0 {
                    return GatePicker::Closed;
                }

                // Lanes that sat out keep no history; new lanes start at zero.
                let scores = self.balancers.entry(gate).or_default();
                let known = std::mem::take(scores);
                scores.extend(lanes.iter().map(|lane| {
                    let edge = lane.edge();
                    let score = known.iter().find(|(key, _)| *key == edge);
                    (edge, score.map_or(0.0, |(_, score)| *score))
                }));
                GatePicker::Balanced { scores, total_weight }
            }
            GateRoutingMode::Chance => self.chance_picker(lanes),
        }
    }

    fn chance_picker(&mut self, lanes: &[GateRoutingLane]) -> GatePicker<'_> {
        if lanes.len() == 2 {
            let edge = lanes.iter().position(|lane| lane.target.is_some());
            let drop = lanes.iter().position(|lane| lane.target.is_none());
            if let (Some(edge), Some(drop)) = (edge, drop) {
                let edge_weight = lanes[edge].weight.max(0.0);
                let total = canonicalize_float(edge_weight + lanes[drop].weight.max(0.0));
                if total > 0.0 {
                    let percent = canonicalize_float(edge_weight / total * 100.0);
                    return GatePicker::Percent { percent, edge, drop, rng: &mut self.rng };
                }
            }
        }

        let weights =
            lanes.iter().map(|lane| canonicalize_float(lane.weight.max(0.0))).collect::<Vec<_>>();
        match weighted_index_sampler(&weights) {
            Ok(sampler) => GatePicker::Weighted { sampler, rng: &mut self.rng },
            Err(_) => GatePicker::Closed,
        }
    }
}

/// Picks one lane per token for a single routing pass of one gate.
#[derive(Debug)]
enum GatePicker<'a> {
    /// No lane can ever be picked.
    Closed,
    Balanced {
        scores: &'a mut [(Option<EdgeIndex>, f64)],
        total_weight: f64,
    },
    Percent {
        percent: f64,
        edge: usize,
        drop: usize,
        rng: &'a mut BaseRng,
    },
    Weighted {
        sampler: WeightedIndexSampler,
        rng: &'a mut BaseRng,
    },
}

impl GatePicker<'_> {
    fn pick(&mut self, lanes: &[GateRoutingLane]) -> Option<usize> {
        match self {
            Self::Closed => None,
            Self::Balanced { scores, total_weight } => {
                let mut selected = None::<usize>;
                let mut selected_score = f64::NEG_INFINITY;
                for (index, ((_, score), lane)) in scores.iter_mut().zip(lanes).enumerate() {
                    *score = canonicalize_float(*score + lane.weight);
                    if *score > selected_score + f64::EPSILON {
                        selected_score = *score;
                        selected = Some(index);
                    }
                }

                let (_, score) = &mut scores[selected?];
                *score = canonicalize_float(*score - *total_weight);
                selected
            }
            Self::Percent { percent, edge, drop, rng } => {
                let route_to_edge = sample_chance_percent(*percent, rng).ok()?;
                Some(if route_to_edge { *edge } else { *drop })
            }
            Self::Weighted { sampler, rng } => Some(sampler.sample(rng)),
        }
    }
}

fn total_lane_weight(lanes: &[GateRoutingLane]) -> f64 {
    lanes.iter().fold(0.0, |acc, lane| canonicalize_float(acc + lane.weight.max(0.0)))
}

fn compiled_plan_error(detail: impl Into<String>) -> RunError {
    RunError::InvalidRunConfig { name: "compiled_plan".to_string(), reason: detail.into() }
}

#[derive(Debug, Clone)]
struct GateRoutingLane {
    /// Edge and target node this lane feeds; `None` drops the token.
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateBehavior {
    None,
    Sorting,
    Trigger,
    Mixed,
}

/// Release bookkeeping for one delay or queue node.
#[derive(Debug)]
struct TimelineNode {
    node: usize,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimelineNodeKind {
    Delay { steps: u64 },
    Queue { release_per_step: u64 },
}

impl TimelineNode {
    fn schedule(&mut self, ready_step: u64, amount: f64) {
        match self.scheduled.back_mut() {
            Some((step, slot)) if *step == ready_step => {
                *slot = canonicalize_float(*slot + amount);
            }
            _ => self.scheduled.push_back((ready_step, canonicalize_float(amount))),
        }
    }
}

/// Delay and queue nodes of one run, sorted by node index.
#[derive(Debug)]
struct TimelineRuntimeState {
    nodes: Vec<TimelineNode>,
}

impl TimelineRuntimeState {
    fn from_compiled(compiled: &CompiledScenario, state: &EngineState) -> Self {
        let mut nodes = Vec::new();

        for (index, (_, node)) in compiled.nodes().enumerate() {
            let kind = match node.behavior() {
                NodeBehavior::Delay(config) => {
                    TimelineNodeKind::Delay { steps: config.delay_steps().get() }
                }
                NodeBehavior::Queue(config) => {
                    TimelineNodeKind::Queue { release_per_step: config.release_per_step().get() }
                }
                _ => continue,
            };
            let mut entry = TimelineNode {
                node: index,
                kind,
                scheduled: VecDeque::new(),
                ready: 0.0,
                incoming: 0.0,
                budget: 0.0,
            };

            let value = canonicalize_float(state.node_values[index].max(0.0));
            if value > 0.0 {
                match kind {
                    TimelineNodeKind::Delay { steps } => entry.schedule(steps, value),
                    TimelineNodeKind::Queue { .. } => entry.ready = value,
                }
            }
            nodes.push(entry);
        }

        Self { nodes }
    }

    fn begin_step(&mut self, step: u64) {
        for entry in &mut self.nodes {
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
        for entry in &mut self.nodes {
            if entry.incoming > 0.0 {
                entry.ready = canonicalize_float(entry.ready + entry.incoming);
                entry.incoming = 0.0;
            }
        }
    }

    fn position(&self, node: usize) -> Option<usize> {
        self.nodes.binary_search_by_key(&node, |entry| entry.node).ok()
    }

    /// Returns what a delay or queue source may still release; `None` for other nodes.
    fn transfer_available_for_source(&self, state: &EngineState, node: usize) -> Option<f64> {
        let budget = canonicalize_float(self.nodes[self.position(node)?].budget.max(0.0));
        let available = state.node_values[node].max(0.0);
        Some(canonicalize_float(available.min(budget)))
    }

    fn record_release(&mut self, node: usize, transfer: f64) {
        let Some(position) = self.position(node) else {
            return;
        };

        let amount = canonicalize_float(transfer.max(0.0));
        if amount <= 0.0 {
            return;
        }

        let entry = &mut self.nodes[position];
        entry.budget = canonicalize_float((entry.budget - amount).max(0.0));
        entry.ready = canonicalize_float((entry.ready - amount).max(0.0));
    }

    fn record_arrival(&mut self, node: usize, transfer: f64, step: u64) {
        let Some(position) = self.position(node) else {
            return;
        };

        let amount = canonicalize_float(transfer.max(0.0));
        if amount <= 0.0 {
            return;
        }

        let entry = &mut self.nodes[position];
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

fn sample_variable_source(source: &VariableSourceSpec, rng: &mut BaseRng) -> Option<f64> {
    match source {
        VariableSourceSpec::Constant { value } => value.is_finite().then_some(*value),
        VariableSourceSpec::RandomInterval { min, max } => {
            sample_closed_interval(*min, *max, rng).ok()
        }
        VariableSourceSpec::RandomList { values } => sample_from_list(values, rng).ok(),
        VariableSourceSpec::RandomMatrix { values } => sample_from_matrix(values, rng).ok(),
    }
}

/// Receives live events; runs without a listener skip building them.
type EmitEvent<'a> = &'a mut dyn FnMut(RunEvent) -> Result<(), RunError>;

/// Builds initial engine state from compiled node defaults and tracked metrics.
pub(crate) fn init_state(compiled: &CompiledScenario) -> EngineState {
    let node_values = compiled
        .nodes()
        .map(|(_, node)| canonicalize_float(node.initial_value()))
        .collect::<Vec<_>>();

    let metrics = vec![0.0; compiled.tracked_metrics().len()];

    let mut state = EngineState { step: 0, node_values, metrics };
    refresh_metrics(compiled, &mut state);
    state
}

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
/// calling this helper for individual seeds.
pub(crate) fn run_batch_sample(
    compiled: &CompiledScenario,
    config: &RunConfig,
    aggregation: &AggregationConfig,
    metrics: &ResolvedAggregationSelection,
) -> Result<BatchSample, RunError> {
    run_collected(
        compiled,
        config,
        "run-0",
        false,
        BatchSampleCollector::new(aggregation, metrics, config.seed),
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
        FullReportCollector::new(compiled, config, emit_event.is_some()),
        emit_event,
    )
}

fn run_collected<C: RunCollector>(
    compiled: &CompiledScenario,
    config: &RunConfig,
    run_id: &str,
    defer_terminal_step_end: bool,
    mut collector: C,
    mut emit_event: Option<EmitEvent<'_>>,
) -> Result<C::Output, RunError> {
    let mut state = init_state(compiled);
    let runtime = ExprRuntime::new();
    let expression_cache = ExpressionPlanRef::new(compiled);
    let mut transfer_phase = TransferPhase::new(compiled);
    let mut variables = VariableRuntimeState::from_compiled(compiled, config.seed);
    let mut gates = GateRuntimeState::from_seed(config.seed);
    let mut timeline = TimelineRuntimeState::from_compiled(compiled, &state);
    variables.refresh_initial();
    collector.capture_step(compiled, &state, variables.values(), false);

    let mut completed = end_conditions_met(compiled, &state);

    if let (true, Some(emit_event)) = (completed, emit_event.as_mut()) {
        emit_event(RunEvent::step_start(
            run_id,
            state.step,
            0,
            StepStartEvent { seed: config.seed },
        ))?;
        emit_metric_snapshots(run_id, compiled, &state, emit_event)?;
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
        let attempted_step = state
            .step
            .checked_add(1)
            .ok_or(RunError::StepOverflow { attempted: u64::MAX, max: config.max_steps })?;
        if let Some(emit_event) = emit_event.as_mut() {
            emit_event(RunEvent::step_start(
                run_id,
                attempted_step,
                0,
                StepStartEvent { seed: config.seed },
            ))?;
        }
        variables.refresh_for_step(attempted_step);

        apply_source_generation(compiled, &mut state);
        timeline.begin_step(attempted_step);
        apply_edge_transfers(
            compiled,
            &mut transfer_phase,
            &mut state,
            &runtime,
            &expression_cache,
            variables.values(),
            &mut gates,
            &mut timeline,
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
        apply_state_connections(
            compiled,
            &mut state,
            &runtime,
            &expression_cache,
            variables.values(),
        )?;
        state.step = attempted_step;
        refresh_metrics(compiled, &mut state);
        if let Some(emit_event) = emit_event.as_mut() {
            emit_metric_snapshots(run_id, compiled, &state, emit_event)?;
        }

        collector.capture_step(compiled, &state, variables.values(), false);
        completed = end_conditions_met(compiled, &state);
        let terminal_step_reached = completed || state.step >= config.max_steps;
        if let Some(emit_event) = emit_event.as_mut() {
            if !(defer_terminal_step_end && terminal_step_reached) {
                emit_event(RunEvent::step_end(run_id, state.step, 0, StepEndEvent { completed }))?;
            }
        }
    }

    if collector.captures_final() {
        collector.capture_step(compiled, &state, variables.values(), true);
    }

    Ok(collector.finish(compiled, &state, completed))
}

fn emit_metric_snapshots(
    run_id: &str,
    compiled: &CompiledScenario,
    state: &EngineState,
    emit_event: EmitEvent<'_>,
) -> Result<(), RunError> {
    for (ordinal, (metric, value)) in
        compiled.tracked_metrics().iter().zip(&state.metrics).enumerate()
    {
        emit_event(RunEvent::metric_snapshot(
            run_id,
            state.step,
            ordinal as u64,
            MetricSnapshotEvent { metric: metric.clone(), value: *value },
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
    for (index, (_, node)) in compiled.nodes().enumerate() {
        if !matches!(node.behavior(), NodeBehavior::Source) {
            continue;
        }

        let generation = canonicalize_float(node.initial_value());
        if generation <= 0.0 || !generation.is_finite() {
            continue;
        }

        let value = &mut state.node_values[index];
        *value = canonicalize_float(*value + generation);
    }
}

/// Trigger flags raised during one step, indexed by node and edge.
#[derive(Debug)]
struct StepTriggers {
    nodes: Vec<bool>,
    edges: Vec<bool>,
    grew: bool,
}

impl StepTriggers {
    fn raise(&mut self, targets: &[TriggerTarget]) {
        for target in targets {
            let flag = match target {
                TriggerTarget::Node(node) => &mut self.nodes[node.value()],
                TriggerTarget::Edge(edge) => &mut self.edges[edge.value()],
            };
            self.grew |= !*flag;
            *flag = true;
        }
    }
}

/// Step-local transfer bookkeeping, allocated once per run and reset each step.
#[derive(Debug)]
struct TransferPhase {
    triggers: StepTriggers,
    /// Settled flag per controller and position in its group list.
    settled: Vec<[bool; 4]>,
}

impl TransferPhase {
    fn new(compiled: &CompiledScenario) -> Self {
        Self {
            triggers: StepTriggers {
                nodes: vec![false; compiled.node_count()],
                edges: vec![false; compiled.edge_count()],
                grew: false,
            },
            settled: vec![[false; 4]; compiled.routing().controllers().len()],
        }
    }

    fn begin_step(&mut self, routing: &RoutingPlan, state: &EngineState) {
        self.settled.fill([false; 4]);
        self.triggers.nodes.fill(false);
        self.triggers.edges.fill(false);
        for (source, targets) in routing.passive_state_triggers() {
            let source_state = state.node_values[source.value()];
            if !source_state.is_finite() || source_state <= 0.0 {
                continue;
            }
            self.triggers.raise(targets);
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct EdgeTransferPlan {
    edge: EdgeIndex,
    from_index: usize,
    to_index: usize,
    requested: f64,
    transfer: f64,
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
    runtime: &ExprRuntime,
    expression_cache: &ExpressionPlanRef<'_>,
    runtime_variables: &BTreeMap<String, f64>,
    gates: &mut GateRuntimeState,
    timeline: &mut TimelineRuntimeState,
    step: u64,
    transfer_collector: &mut dyn TransferCollector,
) -> Result<(), RunError> {
    let routing = compiled.routing();
    phase.begin_step(routing, state);
    let TransferPhase { triggers, settled } = phase;

    loop {
        triggers.grew = false;

        for (controller, settled) in routing.controllers().iter().zip(settled.iter_mut()) {
            let node_index = controller.node.value();
            let node = compiled.node_at(node_index);
            let mut node_acted = false;

            for ((control, edge_ids), settled) in controller.groups.iter().zip(settled.iter_mut()) {
                if *settled || !controller_can_fire(node, state, node_index, edge_ids, triggers) {
                    continue;
                }
                *settled = true;

                let acted = if should_use_gate_routing(compiled, node_index, *control, edge_ids)? {
                    apply_gate_edge_group(
                        compiled,
                        state,
                        node_index,
                        edge_ids,
                        *control,
                        runtime,
                        expression_cache,
                        runtime_variables,
                        gates,
                        timeline,
                        step,
                        transfer_collector,
                    )?
                } else {
                    match control {
                        TransferControl::PullAny | TransferControl::PushAny => {
                            apply_any_edge_group(
                                compiled,
                                state,
                                edge_ids,
                                runtime,
                                expression_cache,
                                runtime_variables,
                                timeline,
                                step,
                                transfer_collector,
                            )?
                        }
                        TransferControl::PullAll | TransferControl::PushAll => {
                            apply_all_edge_group(
                                compiled,
                                state,
                                edge_ids,
                                runtime,
                                expression_cache,
                                runtime_variables,
                                timeline,
                                step,
                                transfer_collector,
                            )?
                        }
                    }
                };

                node_acted |= acted;
            }

            let raises_outputs = match gate_behavior(node) {
                GateBehavior::Mixed => node_acted,
                GateBehavior::Trigger if controller.groups.is_empty() => {
                    controller_can_fire(node, state, node_index, &[], triggers)
                }
                GateBehavior::Trigger => node_acted,
                GateBehavior::None | GateBehavior::Sorting => false,
            };
            if raises_outputs {
                if let Some(targets) = routing.trigger_outputs(controller.node) {
                    triggers.raise(targets);
                }
            }
        }

        if !triggers.grew {
            break;
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_any_edge_group(
    compiled: &CompiledScenario,
    state: &mut EngineState,
    edge_ids: &[EdgeIndex],
    runtime: &ExprRuntime,
    expression_cache: &ExpressionPlanRef<'_>,
    runtime_variables: &BTreeMap<String, f64>,
    timeline: &mut TimelineRuntimeState,
    step: u64,
    transfer_collector: &mut dyn TransferCollector,
) -> Result<bool, RunError> {
    let mut acted = false;
    for edge_id in edge_ids {
        let compiled_edge = compiled.edge_at(*edge_id);
        let from_available_override =
            timeline.transfer_available_for_source(state, compiled_edge.source_index());
        let Some(plan) = plan_edge_transfer_any(
            compiled,
            state,
            *edge_id,
            compiled_edge,
            runtime,
            expression_cache,
            runtime_variables,
            from_available_override,
        )?
        else {
            continue;
        };
        apply_transfer_plan(compiled, state, plan, timeline, step, transfer_collector);
        acted = true;
    }
    Ok(acted)
}

/// All-or-nothing transfer group: skips zero-request edges instead of aborting.
///
/// `None` from planning means a trivially empty request (zero fraction / scaled),
/// not failure. Atomicity is still enforced over the remaining non-zero plans.
#[allow(clippy::too_many_arguments)]
fn apply_all_edge_group(
    compiled: &CompiledScenario,
    state: &mut EngineState,
    edge_ids: &[EdgeIndex],
    runtime: &ExprRuntime,
    expression_cache: &ExpressionPlanRef<'_>,
    runtime_variables: &BTreeMap<String, f64>,
    timeline: &mut TimelineRuntimeState,
    step: u64,
    transfer_collector: &mut dyn TransferCollector,
) -> Result<bool, RunError> {
    let mut plans = Vec::new();
    let mut total_requested_by_source = BTreeMap::<usize, f64>::new();
    let mut available_by_source = BTreeMap::<usize, f64>::new();

    for edge_id in edge_ids {
        let compiled_edge = compiled.edge_at(*edge_id);
        let from_available_override =
            timeline.transfer_available_for_source(state, compiled_edge.source_index());
        let Some(plan) = plan_edge_transfer_all(
            compiled,
            state,
            *edge_id,
            compiled_edge,
            runtime,
            expression_cache,
            runtime_variables,
            from_available_override,
        )?
        else {
            continue;
        };

        let available = canonicalize_float(
            from_available_override.unwrap_or(state.node_values[plan.from_index]).max(0.0),
        );
        available_by_source.entry(plan.from_index).or_insert(available);

        let total = total_requested_by_source.entry(plan.from_index).or_insert(0.0);
        *total = canonicalize_float(*total + plan.transfer);
        plans.push(plan);
    }

    for (from_index, requested_total) in total_requested_by_source {
        let available = available_by_source
            .get(&from_index)
            .copied()
            .unwrap_or(state.node_values[from_index].max(0.0));
        if canonicalize_float(available) + f64::EPSILON < requested_total {
            return Ok(false);
        }
    }

    for plan in plans {
        apply_transfer_plan(compiled, state, plan, timeline, step, transfer_collector);
    }

    Ok(true)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateWeightKind {
    Ratio,
    Percentage,
    Chance,
}

fn required_resource(
    edge: &CompiledEdge,
) -> Result<(&crate::types::ResourceConnection, &CompiledTransfer), RunError> {
    edge.resource().ok_or_else(|| {
        compiled_plan_error(format!("edge {} is not a compiled resource transfer", edge.id()))
    })
}

fn should_use_gate_routing(
    compiled: &CompiledScenario,
    node_index: usize,
    control: TransferControl,
    edge_ids: &[EdgeIndex],
) -> Result<bool, RunError> {
    if !matches!(control, TransferControl::PushAny | TransferControl::PushAll) {
        return Ok(false);
    }
    if !matches!(
        gate_behavior(compiled.node_at(node_index)),
        GateBehavior::Sorting | GateBehavior::Mixed
    ) {
        return Ok(false);
    }

    for edge_id in edge_ids {
        let edge = compiled.edge_at(*edge_id);
        let Some((resource, _)) = edge.resource() else {
            return Err(compiled_plan_error(format!(
                "routing contains non-resource edge {}",
                edge.id()
            )));
        };
        if edge.source_index() != node_index || resource.token_size().get() != 1 {
            return Ok(false);
        }
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn apply_gate_edge_group(
    compiled: &CompiledScenario,
    state: &mut EngineState,
    from_index: usize,
    edge_ids: &[EdgeIndex],
    control: TransferControl,
    runtime: &ExprRuntime,
    expression_cache: &ExpressionPlanRef<'_>,
    runtime_variables: &BTreeMap<String, f64>,
    gates: &mut GateRuntimeState,
    timeline: &mut TimelineRuntimeState,
    step: u64,
    transfer_collector: &mut dyn TransferCollector,
) -> Result<bool, RunError> {
    let node_id = compiled.node_id_at_index(NodeIndex::new(from_index));
    let routing = match gate_routing_for_group(
        compiled,
        state,
        node_id,
        edge_ids,
        runtime,
        expression_cache,
        runtime_variables,
    )? {
        Some(routing) => routing,
        None => {
            return Ok(match control {
                TransferControl::PullAny | TransferControl::PushAny => apply_any_edge_group(
                    compiled,
                    state,
                    edge_ids,
                    runtime,
                    expression_cache,
                    runtime_variables,
                    timeline,
                    step,
                    transfer_collector,
                )?,
                TransferControl::PullAll | TransferControl::PushAll => apply_all_edge_group(
                    compiled,
                    state,
                    edge_ids,
                    runtime,
                    expression_cache,
                    runtime_variables,
                    timeline,
                    step,
                    transfer_collector,
                )?,
            });
        }
    };

    let available_tokens = state.node_values[from_index].max(0.0).floor() as u64;
    if available_tokens == 0 {
        return Ok(false);
    }

    let (mode, lanes) = routing;
    let mut picker = gates.picker(from_index, mode, &lanes);
    let mut acted = false;
    for _ in 0..available_tokens {
        let Some(lane) = picker.pick(&lanes).map(|index| &lanes[index]) else {
            continue;
        };

        let Some((edge, to_index)) = lane.target else {
            let value = &mut state.node_values[from_index];
            *value = canonicalize_float(*value - 1.0);
            acted = true;
            continue;
        };
        if to_index == from_index {
            continue;
        }
        apply_transfer_plan(
            compiled,
            state,
            EdgeTransferPlan { edge, from_index, to_index, requested: 1.0, transfer: 1.0 },
            timeline,
            step,
            transfer_collector,
        );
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
    node_id: &NodeId,
    edge_ids: &[EdgeIndex],
    runtime: &ExprRuntime,
    expression_cache: &ExpressionPlanRef<'_>,
    runtime_variables: &BTreeMap<String, f64>,
) -> Result<Option<(GateRoutingMode, Vec<GateRoutingLane>)>, RunError> {
    let mut lanes = Vec::<GateRoutingLane>::new();
    let mut seen_ratio = false;
    let mut seen_percentage = false;
    let mut seen_chance = false;

    for edge_id in edge_ids {
        let compiled_edge = compiled.edge_at(*edge_id);
        let to_index = compiled_edge.target_index();
        let from_index = compiled_edge.source_index();
        if from_index == to_index {
            continue;
        }

        let Some((kind, weight)) = gate_weight_for_edge(
            compiled,
            state,
            compiled_edge,
            runtime,
            expression_cache,
            runtime_variables,
        )?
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

        lanes.push(GateRoutingLane { target: Some((*edge_id, to_index)), weight });
    }

    if lanes.is_empty() {
        return Ok(None);
    }

    if seen_ratio && seen_percentage {
        return Err(RunError::InvalidRunConfig {
            name: format!("nodes.{node_id}.outputs"),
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
    compiled_edge: &CompiledEdge,
    runtime: &ExprRuntime,
    expression_cache: &ExpressionPlanRef<'_>,
    runtime_variables: &BTreeMap<String, f64>,
) -> Result<Option<(GateWeightKind, f64)>, RunError> {
    let (_, transfer) = required_resource(compiled_edge)?;
    match transfer {
        CompiledTransfer::Fixed { amount } => {
            Ok(amount.is_finite().then_some((GateWeightKind::Ratio, canonicalize_float(*amount))))
        }
        CompiledTransfer::Fraction { numerator, denominator } => {
            if *numerator == 0 {
                return Ok(None);
            }
            let weight = *numerator as f64 / denominator.get() as f64 * 100.0;
            Ok(weight
                .is_finite()
                .then_some((GateWeightKind::Percentage, canonicalize_float(weight))))
        }
        CompiledTransfer::MetricScaled { metric, factor } => {
            let weight = metric_value(compiled, state, metric) * *factor;
            Ok(weight.is_finite().then_some((GateWeightKind::Chance, canonicalize_float(weight))))
        }
        CompiledTransfer::Expression => {
            let from_value = state.node_values[compiled_edge.source_index()];
            let requested = transfer_request(
                compiled,
                state,
                compiled_edge,
                from_value,
                runtime,
                expression_cache,
                runtime_variables,
            )?;
            Ok(requested
                .is_finite()
                .then_some((GateWeightKind::Chance, canonicalize_float(requested))))
        }
        CompiledTransfer::Remaining => Ok(Some((GateWeightKind::Chance, 100.0))),
    }
}

#[allow(clippy::too_many_arguments)]
fn plan_edge_transfer_any(
    compiled: &CompiledScenario,
    state: &EngineState,
    edge: EdgeIndex,
    compiled_edge: &CompiledEdge,
    runtime: &ExprRuntime,
    expression_cache: &ExpressionPlanRef<'_>,
    runtime_variables: &BTreeMap<String, f64>,
    from_value_override: Option<f64>,
) -> Result<Option<EdgeTransferPlan>, RunError> {
    let (resource, _) = required_resource(compiled_edge)?;
    let from_index = compiled_edge.source_index();
    let to_index = compiled_edge.target_index();
    if from_index == to_index {
        return Ok(None);
    }

    let from_value =
        canonicalize_float(from_value_override.unwrap_or(state.node_values[from_index]).max(0.0));
    let requested = transfer_request(
        compiled,
        state,
        compiled_edge,
        from_value,
        runtime,
        expression_cache,
        runtime_variables,
    )?;
    let transfer = clamp_transfer_amount(resource.token_size(), from_value, requested);
    if transfer <= 0.0 {
        return Ok(None);
    }

    Ok(Some(EdgeTransferPlan { edge, from_index, to_index, requested, transfer }))
}

#[allow(clippy::too_many_arguments)]
fn plan_edge_transfer_all(
    compiled: &CompiledScenario,
    state: &EngineState,
    edge: EdgeIndex,
    compiled_edge: &CompiledEdge,
    runtime: &ExprRuntime,
    expression_cache: &ExpressionPlanRef<'_>,
    runtime_variables: &BTreeMap<String, f64>,
    from_value_override: Option<f64>,
) -> Result<Option<EdgeTransferPlan>, RunError> {
    let (resource, _) = required_resource(compiled_edge)?;
    let from_index = compiled_edge.source_index();
    let to_index = compiled_edge.target_index();
    if from_index == to_index {
        return Ok(None);
    }

    let from_value =
        canonicalize_float(from_value_override.unwrap_or(state.node_values[from_index]).max(0.0));
    let requested = transfer_request(
        compiled,
        state,
        compiled_edge,
        from_value,
        runtime,
        expression_cache,
        runtime_variables,
    )?;
    let transfer = quantize_requested_amount(resource.token_size(), requested);
    if transfer <= 0.0 {
        return Ok(None);
    }

    Ok(Some(EdgeTransferPlan { edge, from_index, to_index, requested, transfer }))
}

fn apply_transfer_plan(
    compiled: &CompiledScenario,
    state: &mut EngineState,
    plan: EdgeTransferPlan,
    timeline: &mut TimelineRuntimeState,
    step: u64,
    transfer_collector: &mut dyn TransferCollector,
) {
    let transfer = accepted_arrival(compiled, state, plan.to_index, plan.transfer);

    state.node_values[plan.from_index] =
        canonicalize_float(state.node_values[plan.from_index] - transfer);
    state.node_values[plan.to_index] =
        canonicalize_float(state.node_values[plan.to_index] + transfer);

    timeline.record_release(plan.from_index, transfer);
    timeline.record_arrival(plan.to_index, transfer, step);

    if transfer_collector.wants_transfer_records() {
        let edge = compiled.edge_at(plan.edge);
        transfer_collector.record_transfer(TransferRecord {
            step,
            edge_id: edge.id().clone(),
            from_node_id: edge.from().clone(),
            to_node_id: edge.to().clone(),
            requested_amount: canonicalize_float(plan.requested),
            transferred_amount: canonicalize_float(transfer),
        });
    }
}

fn controller_can_fire(
    node: &CompiledNode,
    state: &EngineState,
    node_index: usize,
    edge_ids: &[EdgeIndex],
    triggers: &StepTriggers,
) -> bool {
    match node_mode(node).map_or(&TriggerMode::Automatic, |mode| &mode.trigger_mode) {
        TriggerMode::Automatic => true,
        TriggerMode::Interactive => false,
        TriggerMode::Enabling => state.step == 0,
        TriggerMode::Passive => {
            triggers.nodes[node_index] || edge_ids.iter().any(|edge| triggers.edges[edge.value()])
        }
        TriggerMode::Custom(_) => true,
    }
}

fn gate_behavior(node: &CompiledNode) -> GateBehavior {
    match node.behavior() {
        NodeBehavior::SortingGate(_) => GateBehavior::Sorting,
        NodeBehavior::TriggerGate(_) => GateBehavior::Trigger,
        NodeBehavior::MixedGate(_) => GateBehavior::Mixed,
        _ => GateBehavior::None,
    }
}

/// Returns the configured capacity of a capacity-bounded target node. Both Pool
/// and Queue nodes treat `capacity` as a hard upper bound on the value they store
/// (validation rejects an over-capacity initial value for each), so both are
/// enforced at runtime. Other node kinds have no stored-value capacity.
fn node_capacity(node: &CompiledNode) -> Option<u64> {
    match node.behavior() {
        NodeBehavior::Pool(config) => config.capacity(),
        NodeBehavior::Queue(config) => config.capacity().map(NonZeroU64::get),
        _ => None,
    }
}

/// Clips a transfer arriving at `to_index` so a capacity-bounded target (Pool or
/// Queue) never holds more than its configured capacity. The held inventory is
/// tracked by the node value (arrivals raise it, releases/outflows lower it), so
/// the remaining headroom is `capacity - held`. Targets without a capacity are
/// unaffected. The un-accepted remainder stays at the source node, modelling
/// buffer backpressure.
fn accepted_arrival(
    compiled: &CompiledScenario,
    state: &EngineState,
    to_index: usize,
    transfer: f64,
) -> f64 {
    let Some(capacity) = node_capacity(compiled.node_at(to_index)) else {
        return transfer;
    };
    let held = state.node_values[to_index].max(0.0);
    let remaining = canonicalize_float((capacity as f64 - held).max(0.0));
    canonicalize_float(transfer.min(remaining))
}

fn node_mode(node: &CompiledNode) -> Option<&NodeModeConfig> {
    match node.behavior() {
        NodeBehavior::Pool(config) => Some(config.mode()),
        NodeBehavior::Drain(config) => Some(config.mode()),
        NodeBehavior::SortingGate(config) => Some(config.mode()),
        NodeBehavior::TriggerGate(config) => Some(config.mode()),
        NodeBehavior::MixedGate(config) => Some(config.mode()),
        NodeBehavior::Converter(config) => Some(config.mode()),
        NodeBehavior::Trader(config) => Some(config.mode()),
        NodeBehavior::Delay(config) => Some(config.mode()),
        NodeBehavior::Queue(config) => Some(config.mode()),
        NodeBehavior::Source
        | NodeBehavior::Register(_)
        | NodeBehavior::Process
        | NodeBehavior::Sink
        | NodeBehavior::Gate
        | NodeBehavior::Custom(_) => None,
    }
}

fn apply_state_connections(
    compiled: &CompiledScenario,
    state: &mut EngineState,
    runtime: &ExprRuntime,
    expression_cache: &ExpressionPlanRef<'_>,
    runtime_variables: &BTreeMap<String, f64>,
) -> Result<(), RunError> {
    let modifiers = compiled.routing().node_modifiers();
    if modifiers.is_empty() {
        return Ok(());
    }
    let mut next_step_node_deltas = vec![0.0; state.node_values.len()];

    for edge in modifiers {
        let compiled_edge = compiled.edge_at(*edge);
        let edge_id = compiled_edge.id();
        let from_index = compiled_edge.source_index();
        let to_index = compiled_edge.target_index();

        let source_state = state.node_values[from_index];
        if !source_state.is_finite() || source_state == 0.0 {
            continue;
        }
        let target_state = state.node_values[to_index];

        let Some(delta) = evaluate_state_formula_delta(
            compiled,
            state,
            edge_id,
            source_state,
            target_state,
            runtime,
            expression_cache,
            runtime_variables,
        )?
        else {
            continue;
        };

        let effect = canonicalize_float(delta * source_state);
        if effect == 0.0 {
            continue;
        }

        let slot = &mut next_step_node_deltas[to_index];
        *slot = canonicalize_float(*slot + effect);
    }

    for (index, delta) in next_step_node_deltas.into_iter().enumerate() {
        if delta == 0.0 {
            continue;
        }
        let value = &mut state.node_values[index];
        *value = canonicalize_float(*value + delta);
    }

    Ok(())
}

fn transfer_request(
    compiled: &CompiledScenario,
    state: &EngineState,
    compiled_edge: &CompiledEdge,
    from_value: f64,
    runtime: &ExprRuntime,
    expression_cache: &ExpressionPlanRef<'_>,
    runtime_variables: &BTreeMap<String, f64>,
) -> Result<f64, RunError> {
    let (_, transfer) = required_resource(compiled_edge)?;
    let requested = match transfer {
        CompiledTransfer::Fixed { amount } => *amount,
        CompiledTransfer::Fraction { numerator, denominator } => {
            from_value * (*numerator as f64 / denominator.get() as f64)
        }
        CompiledTransfer::Remaining => from_value,
        CompiledTransfer::MetricScaled { metric, factor } => {
            metric_value(compiled, state, metric) * *factor
        }
        CompiledTransfer::Expression => {
            let Some(compiled_expression) =
                expression_cache.transfer_expression(compiled_edge.id())
            else {
                return Err(RunError::InvalidRunConfig {
                    name: format!("edges.{}.transfer.expression.formula", compiled_edge.id()),
                    reason: "expression was not compiled".to_string(),
                });
            };

            let step = state.step as f64;
            let to_value =
                Some(canonicalize_float(state.node_values[compiled_edge.target_index()]));

            evaluate_compiled_formula(
                runtime,
                compiled_expression,
                runtime_variables,
                || format!("edges.{}.transfer.expression.formula", compiled_edge.id()),
                &FormulaBindings {
                    state,
                    step: canonicalize_float(step),
                    nodes: canonicalize_float(compiled.node_count() as f64),
                    next_step: canonicalize_float(step + 1.0),
                    from: Some(canonicalize_float(from_value)),
                    to: to_value,
                    source: None,
                    target: None,
                    available: Some(canonicalize_float(from_value.max(0.0))),
                    s: None,
                },
            )?
        }
    };

    Ok(canonicalize_float(requested))
}

fn clamp_transfer_amount(token_size: NonZeroU64, from_value: f64, requested: f64) -> f64 {
    if !requested.is_finite() || requested <= 0.0 {
        return 0.0;
    }

    let available = canonicalize_float(from_value.max(0.0));
    if available <= 0.0 {
        return 0.0;
    }

    let bounded = requested.min(available);
    quantize_requested_amount(token_size, bounded)
}

fn quantize_requested_amount(token_size: NonZeroU64, requested: f64) -> f64 {
    if !requested.is_finite() || requested <= 0.0 {
        return 0.0;
    }

    let token_size = token_size.get() as f64;
    let transferable_tokens = (requested / token_size).floor();
    if transferable_tokens <= 0.0 {
        return 0.0;
    }

    canonicalize_float(transferable_tokens * token_size)
}

#[derive(Debug, Clone, Copy)]
struct FormulaBindings<'a> {
    state: &'a EngineState,
    step: f64,
    nodes: f64,
    next_step: f64,
    from: Option<f64>,
    to: Option<f64>,
    source: Option<f64>,
    target: Option<f64>,
    available: Option<f64>,
    s: Option<f64>,
}

fn evaluate_compiled_formula(
    runtime: &ExprRuntime,
    expression: &CompiledExpr,
    runtime_variables: &BTreeMap<String, f64>,
    name: impl FnOnce() -> String,
    bindings: &FormulaBindings<'_>,
) -> Result<f64, RunError> {
    let value = runtime
        .evaluate_compiled_with_resolver(expression, |name| {
            resolve_formula_variable(name, bindings, runtime_variables)
        })
        .map_err(|error| formula_run_error(name(), error))?;
    Ok(canonicalize_float(value))
}

fn resolve_formula_variable(
    name: &str,
    bindings: &FormulaBindings<'_>,
    runtime_variables: &BTreeMap<String, f64>,
) -> Option<f64> {
    match name {
        "from" => bindings.from.or_else(|| runtime_variables.get(name).copied()),
        "to" => bindings.to.or_else(|| runtime_variables.get(name).copied()),
        "source" => bindings.source.or_else(|| runtime_variables.get(name).copied()),
        "target" => bindings.target.or_else(|| runtime_variables.get(name).copied()),
        "available" => bindings.available.or_else(|| runtime_variables.get(name).copied()),
        "S" => bindings.s.or_else(|| runtime_variables.get(name).copied()),
        "step" => Some(bindings.step),
        "total" => Some(canonicalize_float(total_node_value(bindings.state))),
        "nodes" => Some(bindings.nodes),
        "next_step" => Some(bindings.next_step),
        "is_positive_total" => Some(canonicalize_float(total_node_value(bindings.state).max(0.0))),
        _ => runtime_variables.get(name).copied(),
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_state_formula_delta(
    compiled: &CompiledScenario,
    state: &EngineState,
    edge_id: &EdgeId,
    source_state: f64,
    target_state: f64,
    runtime: &ExprRuntime,
    expression_cache: &ExpressionPlanRef<'_>,
    runtime_variables: &BTreeMap<String, f64>,
) -> Result<Option<f64>, RunError> {
    let Some(compiled_expression) = expression_cache.state_expression(edge_id) else {
        return Err(RunError::InvalidRunConfig {
            name: format!("edges.{edge_id}.connection.state.formula"),
            reason: "expression was not compiled".to_string(),
        });
    };
    let step = state.step as f64;

    evaluate_compiled_formula(
        runtime,
        compiled_expression,
        runtime_variables,
        || format!("edges.{edge_id}.connection.state.formula"),
        &FormulaBindings {
            state,
            step: canonicalize_float(step),
            nodes: canonicalize_float(compiled.node_count() as f64),
            next_step: canonicalize_float(step + 1.0),
            from: None,
            to: None,
            source: Some(canonicalize_float(source_state)),
            target: Some(canonicalize_float(target_state)),
            available: Some(canonicalize_float(source_state.max(0.0))),
            s: Some(canonicalize_float(source_state)),
        },
    )
    .map(Some)
}

fn refresh_metrics(compiled: &CompiledScenario, state: &mut EngineState) {
    if state.metrics.is_empty() {
        return;
    }

    let mut total = None;
    for (slot, node) in compiled.tracked_metric_nodes().iter().enumerate() {
        let value = match node {
            Some(node) => state.node_values[node.value()],
            None => *total.get_or_insert_with(|| total_node_value(state)),
        };
        state.metrics[slot] = canonicalize_float(value);
    }
}

/// Pairs the tracked metric keys with their current values.
fn metric_map(compiled: &CompiledScenario, state: &EngineState) -> BTreeMap<MetricKey, f64> {
    compiled.tracked_metrics().iter().cloned().zip(state.metrics.iter().copied()).collect()
}

fn total_node_value(state: &EngineState) -> f64 {
    state.node_values.iter().copied().fold(0.0, |acc, value| canonicalize_float(acc + value))
}

fn metric_node_index(compiled: &CompiledScenario, metric: &MetricKey) -> Option<usize> {
    compiled.metric_node_index(metric)
}

fn node_value(compiled: &CompiledScenario, state: &EngineState, node_id: &NodeId) -> f64 {
    state.node_values[compiled.required_node_index(node_id)]
}

/// Resolves a metric for edge evaluation using live node values, not the end-of-step cache.
///
/// `state.metrics` is only refreshed via `refresh_metrics` after the step, so
/// reading it mid-step would stale `MetricScaled` transfers and gate weights that
/// depend on earlier edges in the same step.
fn metric_value(compiled: &CompiledScenario, state: &EngineState, metric: &MetricKey) -> f64 {
    if let Some(index) = metric_node_index(compiled, metric) {
        return canonicalize_float(state.node_values[index]);
    }

    if compiled.tracked_metrics().contains(metric) {
        return canonicalize_float(total_node_value(state));
    }

    0.0
}

fn end_conditions_met(compiled: &CompiledScenario, state: &EngineState) -> bool {
    compiled.end_conditions().iter().any(|condition| end_condition_met(compiled, state, condition))
}

fn end_condition_met(
    compiled: &CompiledScenario,
    state: &EngineState,
    condition: &EndConditionSpec,
) -> bool {
    match condition {
        EndConditionSpec::MaxSteps { steps } => state.step >= *steps,
        EndConditionSpec::MetricAtLeast { metric, value_scaled } => {
            to_scaled_i64(metric_value(compiled, state, metric)) >= *value_scaled
        }
        EndConditionSpec::MetricAtMost { metric, value_scaled } => {
            to_scaled_i64(metric_value(compiled, state, metric)) <= *value_scaled
        }
        EndConditionSpec::NodeAtLeast { node_id, value_scaled } => {
            to_scaled_i64(node_value(compiled, state, node_id)) >= *value_scaled
        }
        EndConditionSpec::NodeAtMost { node_id, value_scaled } => {
            to_scaled_i64(node_value(compiled, state, node_id)) <= *value_scaled
        }
        EndConditionSpec::Any(conditions) => {
            conditions.iter().any(|nested| end_condition_met(compiled, state, nested))
        }
        EndConditionSpec::All(conditions) => {
            conditions.iter().all(|nested| end_condition_met(compiled, state, nested))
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
            let resolves = metric_node_index(compiled, metric).is_some()
                || compiled.tracked_metrics().contains(metric);
            if !resolves {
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
pub(crate) fn resolve_aggregation_selection(
    compiled: &CompiledScenario,
    aggregation: &AggregationConfig,
) -> Result<ResolvedAggregationSelection, RunError> {
    aggregation.validate().map_err(|reason| RunError::InvalidRunConfig {
        name: "batch.aggregation".to_string(),
        reason: reason.to_string(),
    })?;

    match aggregation.metrics() {
        Selection::None => Ok(ResolvedAggregationSelection::None),
        Selection::All => Ok(ResolvedAggregationSelection::All),
        Selection::Only(metrics) => metrics
            .iter()
            .map(|metric| {
                let source = if let Some(index) = metric_node_index(compiled, metric) {
                    ResolvedAggregationMetricSource::Node(index)
                } else if compiled.tracked_metrics().contains(metric) {
                    ResolvedAggregationMetricSource::TrackedTotal
                } else {
                    return Err(RunError::InvalidRunConfig {
                        name: format!("batch.aggregation.metrics.{metric}"),
                        reason: "does not resolve to a tracked metric or node".to_string(),
                    });
                };
                Ok(ResolvedAggregationMetric { metric: metric.clone(), source })
            })
            .collect::<Result<Vec<_>, _>>()
            .map(ResolvedAggregationSelection::Only),
    }
}

fn should_capture_step(capture: &CaptureConfig, step: u64, force: bool) -> bool {
    if force {
        return true;
    }

    match capture.schedule() {
        CaptureSchedule::None | CaptureSchedule::Final => false,
        CaptureSchedule::Every { stride, include_initial, .. } if step == 0 => *include_initial,
        CaptureSchedule::Every { stride, .. } => step % stride.get() == 0,
    }
}

fn should_capture_aggregation_step(
    aggregation: &AggregationConfig,
    step: u64,
    force: bool,
) -> bool {
    if force {
        return true;
    }

    match aggregation.schedule() {
        CaptureSchedule::None | CaptureSchedule::Final => false,
        CaptureSchedule::Every { stride, include_initial, .. } if step == 0 => *include_initial,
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

/// Rounds to six decimals, half away from zero, and normalizes `-0.0` to `0.0`.
fn canonicalize_float(value: f64) -> f64 {
    // Whole numbers in this range survive scaling exactly, so rounding cannot
    // change them. Token flow is almost entirely whole numbers.
    if value.abs() <= WHOLE_NUMBER_LIMIT && (value + WHOLE_SNAP) - WHOLE_SNAP == value {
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
            gates.picker(0, GateRoutingMode::Deterministic, lanes).pick(lanes)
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
