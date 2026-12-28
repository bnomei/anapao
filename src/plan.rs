//! Immutable execution projections produced by checked scenario compilation.
//!
//! This module is the sole owner of the runtime layout behind
//! [`CompiledScenario`].  The public handle intentionally exposes only stable
//! inspection accessors; execution modules use the narrow crate-private query
//! methods below instead of rejoining the source maps and derived indexes.

use std::{collections::BTreeMap, num::NonZeroU64, sync::Arc};

use crate::{
    engine::canonicalize_float,
    expr::CompiledExpr,
    types::{
        ActionMode, ConnectionSpec, EdgeId, EndConditionSpec, MetricKey, NodeBehavior, NodeId,
        NodeModeConfig, ScenarioId, ScenarioSpec, StateConnectionRole, StateTarget, TransferSpec,
        TriggerMode, VariableRuntimeConfig,
    },
};

#[derive(Debug, Clone, PartialEq)]
pub struct CompiledScenario(Arc<ExecutionPlan>);

#[derive(Debug, PartialEq)]
struct ExecutionPlan {
    source_spec: ScenarioSpec,
    node_ids: Box<[NodeId]>,
    edge_ids: Box<[EdgeId]>,
    /// Rounded starting value of every node.
    initial_values: Box<[f64]>,
    /// Source nodes that produce, with their rounded output per step.
    generators: Box<[(NodeIndex, f64)]>,
    timeline_nodes: Box<[TimelineNode]>,
    expressions: CompiledExpressions,
    routing: RoutingPlan,
    metrics: MetricPlan,
    end_conditions: Box<[EndCondition]>,
}

/// What graph checking learned about a scenario, in the node and edge order of its
/// source document. `V` is what the formulas' variables were turned into.
pub(crate) struct CheckedGraph<V> {
    pub(crate) behaviors: Vec<NodeBehavior>,
    pub(crate) connections: Vec<ConnectionSpec>,
    pub(crate) edges: Vec<CompiledEdge>,
    pub(crate) expressions: CompiledExpressions<V>,
}

/// Expression ASTs by edge index. Edges past the last formula have no slot.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CompiledExpressions<V = FormulaInput> {
    transfer_by_edge: Vec<Option<CompiledExpr<V>>>,
    state_by_edge: Vec<Option<CompiledExpr<V>>>,
}

/// Resolves formula variable names against one scenario's variable sources.
pub(crate) struct FormulaNames<'a> {
    /// Source names in map order, so a name's position is its slot.
    sources: Vec<&'a str>,
}

/// What a formula variable reads while a step runs.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum FormulaInput {
    /// Value of the edge's source node: `from` in transfers, `source` and `S` in
    /// state formulas.
    Origin,
    /// Value of the edge's target node: `to` in transfers, `target` in state formulas.
    Destination,
    Available,
    Step,
    NextStep,
    Nodes,
    Total,
    PositiveTotal,
    /// Scenario variable by position in the ordered source map; `None` marks a
    /// name nothing defines, which fails once it is read.
    Variable {
        slot: Option<usize>,
        name: String,
    },
}

/// End condition whose metric and node references are resolved to positions.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum EndCondition {
    MaxSteps { steps: u64 },
    MetricAtLeast { node: NodeIndex, value_scaled: i64 },
    MetricAtMost { node: NodeIndex, value_scaled: i64 },
    NodeAtLeast { node: NodeIndex, value_scaled: i64 },
    NodeAtMost { node: NodeIndex, value_scaled: i64 },
    Any(Box<[EndCondition]>),
    All(Box<[EndCondition]>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum TransferControl {
    PullAny,
    PullAll,
    PushAny,
    PushAll,
}

impl TransferControl {
    const ALL: [Self; 4] = [Self::PullAny, Self::PullAll, Self::PushAny, Self::PushAll];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TriggerTarget {
    Node(NodeIndex),
    Edge(EdgeIndex),
}

/// One node that can act in the transfer phase, with its resource groups in
/// [`TransferControl`] order. Trigger gates own no groups but still act.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Controller {
    pub(crate) node: NodeIndex,
    pub(crate) fires: FireRule,
    /// Whether acting raises this node's trigger outputs.
    pub(crate) is_trigger_source: bool,
    pub(crate) groups: Box<[ControlGroup]>,
}

/// When a controller may fire within a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FireRule {
    EveryStep,
    FirstStep,
    WhenTriggered,
    Never,
}

/// A delay or queue node, which releases what it holds over time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TimelineNode {
    pub(crate) node: NodeIndex,
    pub(crate) kind: TimelineNodeKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TimelineNodeKind {
    Delay { steps: u64 },
    Queue { release_per_step: u64 },
}

/// Resource edges one controller fires together, in edge order.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ControlGroup {
    pub(crate) control: TransferControl,
    /// Whether a gate deals this group out token by token.
    pub(crate) routes_tokens: bool,
    pub(crate) edges: Box<[ResourceEdge]>,
}

/// Everything a transfer reads about its edge, kept together because every step
/// walks these. The source and target nodes always differ in a checked graph.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ResourceEdge {
    pub(crate) index: EdgeIndex,
    pub(crate) source: usize,
    pub(crate) target: usize,
    /// Positions among the timeline nodes when an end is a delay or queue.
    pub(crate) source_timeline: Option<usize>,
    pub(crate) target_timeline: Option<usize>,
    pub(crate) token_size: f64,
    pub(crate) target_capacity: Option<u64>,
    pub(crate) transfer: CompiledTransfer,
}

/// Resolved routing data used unchanged by every run.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RoutingPlan {
    /// Acting nodes in node-index order; every other node is a transfer no-op.
    controllers: Box<[Controller]>,
    /// Enabled modifier edges that write their target node, in edge order.
    node_modifiers: Box<[(EdgeIndex, CompiledEdge)]>,
    passive_state_triggers: Box<[(NodeIndex, Box<[TriggerTarget]>)]>,
    trigger_outputs_by_source: BTreeMap<NodeIndex, Box<[TriggerTarget]>>,
}

/// Deterministic metric key ordering and their resolved node projections.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MetricPlan {
    tracked: Box<[MetricKey]>,
    /// Node behind each tracked metric.
    tracked_nodes: Box<[NodeIndex]>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct CompiledEdge {
    pub(crate) source: NodeIndex,
    pub(crate) target: NodeIndex,
}

/// Transfer projection used by the engine after checked compilation.
///
/// Constants are resolved here, so execution never repairs an invalid DTO value,
/// branches around division by zero or rounds the same amount twice.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CompiledTransfer {
    /// Amount rounded like every value a run stores.
    Fixed {
        amount: f64,
    },
    /// Numerator over denominator.
    Fraction {
        share: f64,
    },
    Remaining,
    MetricScaled {
        node: NodeIndex,
        factor: f64,
    },
    Expression,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct NodeIndex(usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct EdgeIndex(usize);

impl CompiledScenario {
    /// Returns the stable scenario identifier supplied by the authoring DTO.
    pub fn scenario_id(&self) -> &ScenarioId {
        &self.0.source_spec.id
    }

    /// Returns the canonical source DTO retained for read-only inspection.
    pub fn source_spec(&self) -> &ScenarioSpec {
        &self.0.source_spec
    }

    /// Returns deterministic node IDs in source `BTreeMap` key order.
    pub fn node_ids(&self) -> &[NodeId] {
        &self.0.node_ids
    }

    /// Returns deterministic edge IDs in source `BTreeMap` key order.
    pub fn edge_ids(&self) -> &[EdgeId] {
        &self.0.edge_ids
    }

    pub fn node_count(&self) -> usize {
        self.0.node_ids.len()
    }

    pub fn edge_count(&self) -> usize {
        self.0.edge_ids.len()
    }

    /// Lays out a scenario whose graph passed every check.
    pub(crate) fn from_checked(
        source_spec: ScenarioSpec,
        graph: CheckedGraph<FormulaInput>,
    ) -> Self {
        let node_ids = source_spec.nodes.keys().cloned().collect::<Box<[_]>>();
        let edge_ids = source_spec.edges.keys().cloned().collect::<Box<[_]>>();
        let initial_values = source_spec
            .nodes
            .values()
            .map(|node| canonicalize_float(node.initial_value))
            .collect::<Box<[_]>>();
        let generators = graph
            .behaviors
            .iter()
            .zip(&initial_values)
            .enumerate()
            .filter(|(_, (behavior, output))| {
                matches!(behavior, NodeBehavior::Source) && **output > 0.0 && output.is_finite()
            })
            .map(|(node, (_, output))| (NodeIndex(node), *output))
            .collect();
        let timeline_nodes = graph
            .behaviors
            .iter()
            .enumerate()
            .filter_map(|(node, behavior)| {
                let kind = match behavior {
                    NodeBehavior::Delay(config) => {
                        TimelineNodeKind::Delay { steps: config.delay_steps().get() }
                    }
                    NodeBehavior::Queue(config) => TimelineNodeKind::Queue {
                        release_per_step: config.release_per_step().get(),
                    },
                    _ => return None,
                };
                Some(TimelineNode { node: NodeIndex(node), kind })
            })
            .collect::<Box<[_]>>();
        let routing =
            RoutingPlan::from_checked(&source_spec, &node_ids, &edge_ids, &timeline_nodes, &graph);
        let metrics = MetricPlan::from_spec(&source_spec, &node_ids);
        let end_conditions = source_spec
            .end_conditions
            .iter()
            .map(|condition| EndCondition::resolve(condition, &node_ids))
            .collect();
        Self(Arc::new(ExecutionPlan {
            source_spec,
            node_ids,
            edge_ids,
            initial_values,
            generators,
            timeline_nodes,
            expressions: graph.expressions,
            routing,
            metrics,
            end_conditions,
        }))
    }

    pub(crate) fn initial_values(&self) -> &[f64] {
        &self.0.initial_values
    }

    pub(crate) fn generators(&self) -> &[(NodeIndex, f64)] {
        &self.0.generators
    }

    pub(crate) fn timeline_nodes(&self) -> &[TimelineNode] {
        &self.0.timeline_nodes
    }

    pub(crate) fn node_index(&self, id: &NodeId) -> Option<usize> {
        self.0.node_ids.binary_search(id).ok()
    }

    pub(crate) fn edge_index(&self, id: &EdgeId) -> Option<usize> {
        self.0.edge_ids.binary_search(id).ok()
    }

    pub(crate) fn metric_node_index(&self, metric: &MetricKey) -> Option<usize> {
        node_position(&self.0.node_ids, metric.as_str())
    }

    pub(crate) fn tracked_metrics(&self) -> &[MetricKey] {
        self.0.metrics.tracked()
    }

    pub(crate) fn tracked_metric_nodes(&self) -> &[NodeIndex] {
        &self.0.metrics.tracked_nodes
    }

    pub(crate) fn variables(&self) -> &VariableRuntimeConfig {
        &self.0.source_spec.variables
    }

    pub(crate) fn end_conditions(&self) -> &[EndCondition] {
        &self.0.end_conditions
    }

    pub(crate) fn expressions(&self) -> &CompiledExpressions {
        &self.0.expressions
    }

    pub(crate) fn routing(&self) -> &RoutingPlan {
        &self.0.routing
    }
}

impl NodeIndex {
    pub(crate) fn new(value: usize) -> Self {
        Self(value)
    }

    pub(crate) fn value(self) -> usize {
        self.0
    }
}

impl EdgeIndex {
    pub(crate) fn new(value: usize) -> Self {
        Self(value)
    }

    pub(crate) fn value(self) -> usize {
        self.0
    }
}

/// Finds a name among sorted node IDs.
pub(crate) fn node_position(node_ids: &[impl AsRef<str>], name: &str) -> Option<usize> {
    node_ids.binary_search_by(|node_id| node_id.as_ref().cmp(name)).ok()
}

/// Resolves a metric that checked compilation already matched to a node.
fn checked_metric_node(node_ids: &[NodeId], metric: &MetricKey) -> NodeIndex {
    node_position(node_ids, metric.as_str()).map(NodeIndex).expect("checked metrics name a node")
}

impl CompiledTransfer {
    /// Projects a transfer that passed every graph check.
    fn from_checked(transfer: &TransferSpec, node_ids: &[NodeId]) -> Self {
        match transfer {
            TransferSpec::Fixed { amount } => Self::Fixed { amount: canonicalize_float(*amount) },
            TransferSpec::Fraction { numerator, denominator } => {
                Self::Fraction { share: *numerator as f64 / *denominator as f64 }
            }
            TransferSpec::Remaining => Self::Remaining,
            TransferSpec::MetricScaled { metric, factor } => {
                Self::MetricScaled { node: checked_metric_node(node_ids, metric), factor: *factor }
            }
            TransferSpec::Expression { .. } => Self::Expression,
        }
    }
}

impl EndCondition {
    fn resolve(condition: &EndConditionSpec, node_ids: &[NodeId]) -> Self {
        let node = |id: &NodeId| {
            node_ids.binary_search(id).map(NodeIndex).expect("checked end conditions name a node")
        };
        let nested = |conditions: &[EndConditionSpec]| {
            conditions.iter().map(|condition| Self::resolve(condition, node_ids)).collect()
        };
        match condition {
            EndConditionSpec::MaxSteps { steps } => Self::MaxSteps { steps: *steps },
            EndConditionSpec::MetricAtLeast { metric, value_scaled } => Self::MetricAtLeast {
                node: checked_metric_node(node_ids, metric),
                value_scaled: *value_scaled,
            },
            EndConditionSpec::MetricAtMost { metric, value_scaled } => Self::MetricAtMost {
                node: checked_metric_node(node_ids, metric),
                value_scaled: *value_scaled,
            },
            EndConditionSpec::NodeAtLeast { node_id, value_scaled } => {
                Self::NodeAtLeast { node: node(node_id), value_scaled: *value_scaled }
            }
            EndConditionSpec::NodeAtMost { node_id, value_scaled } => {
                Self::NodeAtMost { node: node(node_id), value_scaled: *value_scaled }
            }
            EndConditionSpec::Any(conditions) => Self::Any(nested(conditions)),
            EndConditionSpec::All(conditions) => Self::All(nested(conditions)),
        }
    }
}

impl<'a> FormulaNames<'a> {
    pub(crate) fn new(variables: &'a VariableRuntimeConfig) -> Self {
        Self { sources: variables.sources.keys().map(String::as_str).collect() }
    }

    /// Resolves a name used in a transfer formula.
    pub(crate) fn transfer(&self, name: &str) -> FormulaInput {
        match name {
            "from" => FormulaInput::Origin,
            "to" => FormulaInput::Destination,
            _ => self.shared(name),
        }
    }

    /// Resolves a name used in a state formula.
    pub(crate) fn state(&self, name: &str) -> FormulaInput {
        match name {
            "source" | "S" => FormulaInput::Origin,
            "target" => FormulaInput::Destination,
            _ => self.shared(name),
        }
    }

    fn shared(&self, name: &str) -> FormulaInput {
        match name {
            "available" => FormulaInput::Available,
            "step" => FormulaInput::Step,
            "next_step" => FormulaInput::NextStep,
            "nodes" => FormulaInput::Nodes,
            "total" => FormulaInput::Total,
            "is_positive_total" => FormulaInput::PositiveTotal,
            _ => FormulaInput::Variable {
                slot: self.sources.binary_search(&name).ok(),
                name: name.to_string(),
            },
        }
    }
}

impl<V> CompiledExpressions<V> {
    pub(crate) fn new() -> Self {
        Self { transfer_by_edge: Vec::new(), state_by_edge: Vec::new() }
    }

    /// Adds a transfer formula; edges must arrive in index order.
    pub(crate) fn push_transfer(&mut self, edge: EdgeIndex, formula: CompiledExpr<V>) {
        self.transfer_by_edge.resize_with(edge.value(), || None);
        self.transfer_by_edge.push(Some(formula));
    }

    /// Adds a state formula; edges must arrive in index order.
    pub(crate) fn push_state(&mut self, edge: EdgeIndex, formula: CompiledExpr<V>) {
        self.state_by_edge.resize_with(edge.value(), || None);
        self.state_by_edge.push(Some(formula));
    }

    /// Splits into transfer and state formulas, each by edge index.
    pub(crate) fn into_parts(self) -> [Vec<Option<CompiledExpr<V>>>; 2] {
        [self.transfer_by_edge, self.state_by_edge]
    }

    pub(crate) fn transfer(&self, edge: EdgeIndex) -> Option<&CompiledExpr<V>> {
        self.transfer_by_edge.get(edge.value()).and_then(Option::as_ref)
    }

    pub(crate) fn state(&self, edge: EdgeIndex) -> Option<&CompiledExpr<V>> {
        self.state_by_edge.get(edge.value()).and_then(Option::as_ref)
    }
}

impl RoutingPlan {
    fn from_checked(
        spec: &ScenarioSpec,
        node_ids: &[NodeId],
        edge_ids: &[EdgeId],
        timeline_nodes: &[TimelineNode],
        graph: &CheckedGraph<FormulaInput>,
    ) -> Self {
        let nodes = &graph.behaviors;
        let timeline = |node: NodeIndex| {
            timeline_nodes.binary_search_by_key(&node, |timeline_node| timeline_node.node).ok()
        };
        // One bucket per control mode, in `TransferControl` order.
        let mut groups = vec![<[Vec<ResourceEdge>; 4]>::default(); nodes.len()];
        let mut node_modifiers = Vec::new();
        let mut passive_state_triggers = Vec::new();
        let mut trigger_outputs_by_source = BTreeMap::<NodeIndex, Vec<TriggerTarget>>::new();

        for (index, ((spec_edge, edge), connection)) in
            spec.edges.values().zip(&graph.edges).zip(&graph.connections).enumerate()
        {
            if !spec_edge.enabled {
                continue;
            }
            let index = EdgeIndex::new(index);
            let CompiledEdge { source, target } = *edge;
            let state = match connection {
                ConnectionSpec::Resource(resource) => {
                    let target_control = control_mode(&nodes[target.0]);
                    let (controller, control) = match target_control {
                        TransferControl::PullAny | TransferControl::PullAll => {
                            (target, target_control)
                        }
                        TransferControl::PushAny | TransferControl::PushAll => {
                            (source, control_mode(&nodes[source.0]))
                        }
                    };
                    groups[controller.0][control as usize].push(ResourceEdge {
                        index,
                        source: source.0,
                        target: target.0,
                        source_timeline: timeline(source),
                        target_timeline: timeline(target),
                        token_size: resource.token_size().get() as f64,
                        target_capacity: node_capacity(&nodes[target.0]),
                        transfer: CompiledTransfer::from_checked(&spec_edge.transfer, node_ids),
                    });
                    continue;
                }
                ConnectionSpec::State(state) => state,
            };
            if matches!(state.role(), StateConnectionRole::Modifier)
                && matches!(state.target(), StateTarget::Node)
            {
                node_modifiers.push((index, *edge));
            }
            if !matches!(state.role(), StateConnectionRole::Trigger) {
                continue;
            }
            let targets = trigger_targets(state.target(), target, edge_ids);
            trigger_outputs_by_source.entry(source).or_default().extend(targets.iter().copied());
            if !matches!(nodes[source.0], NodeBehavior::TriggerGate(_) | NodeBehavior::MixedGate(_))
            {
                passive_state_triggers.push((source, targets.into_boxed_slice()));
            }
        }

        let controllers = groups
            .into_iter()
            .enumerate()
            .filter(|(node, groups)| {
                matches!(nodes[*node], NodeBehavior::TriggerGate(_))
                    || groups.iter().any(|edges| !edges.is_empty())
            })
            .map(|(node, groups)| Controller {
                node: NodeIndex(node),
                fires: fire_rule(&nodes[node]),
                is_trigger_source: matches!(
                    nodes[node],
                    NodeBehavior::TriggerGate(_) | NodeBehavior::MixedGate(_)
                ),
                groups: TransferControl::ALL
                    .into_iter()
                    .zip(groups)
                    .filter(|(_, edges)| !edges.is_empty())
                    .map(|(control, edges)| ControlGroup {
                        control,
                        routes_tokens: routes_tokens(&nodes[node], node, control, &edges),
                        edges: edges.into_boxed_slice(),
                    })
                    .collect(),
            })
            .collect();
        Self {
            controllers,
            node_modifiers: node_modifiers.into_boxed_slice(),
            passive_state_triggers: passive_state_triggers.into_boxed_slice(),
            trigger_outputs_by_source: trigger_outputs_by_source
                .into_iter()
                .map(|(source, targets)| (source, targets.into_boxed_slice()))
                .collect(),
        }
    }

    pub(crate) fn controllers(&self) -> &[Controller] {
        &self.controllers
    }

    pub(crate) fn node_modifiers(&self) -> &[(EdgeIndex, CompiledEdge)] {
        &self.node_modifiers
    }

    pub(crate) fn passive_state_triggers(&self) -> &[(NodeIndex, Box<[TriggerTarget]>)] {
        &self.passive_state_triggers
    }

    pub(crate) fn trigger_outputs(&self, source: NodeIndex) -> Option<&[TriggerTarget]> {
        self.trigger_outputs_by_source.get(&source).map(Box::as_ref)
    }
}

impl MetricPlan {
    pub(crate) fn from_spec(spec: &ScenarioSpec, node_ids: &[NodeId]) -> Self {
        Self {
            tracked: spec.tracked_metrics.iter().cloned().collect(),
            tracked_nodes: spec
                .tracked_metrics
                .iter()
                .map(|metric| checked_metric_node(node_ids, metric))
                .collect(),
        }
    }

    pub(crate) fn tracked(&self) -> &[MetricKey] {
        &self.tracked
    }
}

fn control_mode(node: &NodeBehavior) -> TransferControl {
    match node_mode(node).map(|mode| &mode.action_mode) {
        Some(ActionMode::PullAny) => TransferControl::PullAny,
        Some(ActionMode::PullAll) => TransferControl::PullAll,
        Some(ActionMode::PushAll) => TransferControl::PushAll,
        Some(ActionMode::PushAny | ActionMode::Custom(_)) | None => TransferControl::PushAny,
    }
}

fn fire_rule(node: &NodeBehavior) -> FireRule {
    match node_mode(node).map(|mode| &mode.trigger_mode) {
        Some(TriggerMode::Interactive) => FireRule::Never,
        Some(TriggerMode::Enabling) => FireRule::FirstStep,
        Some(TriggerMode::Passive) => FireRule::WhenTriggered,
        Some(TriggerMode::Automatic | TriggerMode::Custom(_)) | None => FireRule::EveryStep,
    }
}

/// Returns the configured capacity of a capacity-bounded target node. Both Pool
/// and Queue nodes treat `capacity` as a hard upper bound on the value they store
/// (validation rejects an over-capacity initial value for each), so both are
/// enforced at runtime. Other node kinds have no stored-value capacity.
fn node_capacity(node: &NodeBehavior) -> Option<u64> {
    match node {
        NodeBehavior::Pool(config) => config.capacity(),
        NodeBehavior::Queue(config) => config.capacity().map(NonZeroU64::get),
        _ => None,
    }
}

fn routes_tokens(
    node: &NodeBehavior,
    node_index: usize,
    control: TransferControl,
    edges: &[ResourceEdge],
) -> bool {
    matches!(control, TransferControl::PushAny | TransferControl::PushAll)
        && matches!(node, NodeBehavior::SortingGate(_) | NodeBehavior::MixedGate(_))
        && edges.iter().all(|edge| edge.source == node_index && edge.token_size == 1.0)
}

fn node_mode(behavior: &NodeBehavior) -> Option<&NodeModeConfig> {
    match behavior {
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

fn trigger_targets(
    target: &StateTarget,
    node_target: NodeIndex,
    edge_ids: &[EdgeId],
) -> Vec<TriggerTarget> {
    match target {
        StateTarget::Node => vec![TriggerTarget::Node(node_target)],
        StateTarget::ResourceConnection(id) | StateTarget::StateConnection(id) => {
            let index = edge_ids.binary_search(id).expect("checked triggers name an edge");
            vec![TriggerTarget::Edge(EdgeIndex(index))]
        }
        StateTarget::Formula(_) => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{CompiledScenario, EdgeIndex, NodeIndex, TransferControl, TriggerTarget};
    use crate::{
        testkit::{deterministic_run_config, fixture_scenario},
        types::{
            ConnectionKind, EdgeConnectionConfig, EdgeId, EdgeSpec, MetricKey, NodeId, NodeKind,
            NodeSpec, Scenario, ScenarioId, ScenarioSpec, StateConnectionConfig,
            StateConnectionRole, StateConnectionTarget, TransferSpec,
        },
        Simulator,
    };

    #[test]
    fn compiled_scenario_clones_share_one_arc_allocation() {
        let compiled = Simulator::compile(fixture_scenario()).expect("fixture should compile");
        let clone = compiled.clone();
        assert!(Arc::ptr_eq(&compiled.0, &clone.0));
    }

    #[test]
    fn compiled_scenario_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<CompiledScenario>();
    }

    #[test]
    fn source_spec_clone_isolation_preserves_the_compiled_plan() {
        let compiled = Simulator::compile(fixture_scenario()).expect("fixture should compile");
        let expected_scenario_id = compiled.scenario_id().clone();
        let expected_node_ids = compiled.node_ids().to_vec();
        let expected_edge_ids = compiled.edge_ids().to_vec();
        let expected_report = Simulator::run(&compiled, &deterministic_run_config())
            .expect("compiled fixture should run");

        let mut inspection_copy = compiled.source_spec().clone();
        inspection_copy.id = ScenarioId::fixture("mutated-inspection-copy");
        inspection_copy.nodes.clear();
        inspection_copy.edges.clear();

        assert_eq!(compiled.scenario_id(), &expected_scenario_id);
        assert_eq!(compiled.node_ids(), expected_node_ids);
        assert_eq!(compiled.edge_ids(), expected_edge_ids);
        assert_eq!(
            Simulator::run(&compiled, &deterministic_run_config())
                .expect("compiled fixture should remain runnable"),
            expected_report
        );
    }

    #[test]
    fn compile_rejects_collection_key_and_embedded_id_drift() {
        let mut scenario = fixture_scenario();
        let (_, mut edge) = scenario.edges.pop_first().expect("fixture should contain one edge");
        let collection_key = EdgeId::fixture("collection-key");
        edge.id = EdgeId::fixture("embedded-id");
        scenario.edges.insert(collection_key.clone(), edge);

        let error = Simulator::compile(scenario).expect_err("edge ID drift must fail checking");
        assert!(error.to_string().contains("edges.collection-key.id"));
    }

    #[test]
    fn compile_retains_expression_routing_and_metric_slots_by_typed_index() {
        let source = NodeId::fixture("a-source");
        let target = NodeId::fixture("b-target");
        let transfer_edge = EdgeId::fixture("a-transfer");
        let modifier_edge = EdgeId::fixture("m-modifier");
        let trigger_edge = EdgeId::fixture("z-trigger");
        let metric = MetricKey::fixture("b-target");

        let state_connection = |role| EdgeConnectionConfig {
            kind: ConnectionKind::State,
            state: StateConnectionConfig {
                role,
                formula: "+1".to_string(),
                target: StateConnectionTarget::Node,
                target_connection: None,
                resource_filter: None,
            },
            ..EdgeConnectionConfig::default()
        };
        let mut scenario = ScenarioSpec::new(ScenarioId::fixture("compiled-plan-slots"))
            .with_node(NodeSpec::new(source.clone(), NodeKind::Pool).with_initial_value(1.0))
            .with_node(NodeSpec::new(target.clone(), NodeKind::Pool))
            .with_edge(EdgeSpec::new(
                transfer_edge.clone(),
                source.clone(),
                target.clone(),
                TransferSpec::Expression { formula: "from".to_string() },
            ))
            .with_edge(
                EdgeSpec::new(
                    modifier_edge.clone(),
                    source.clone(),
                    target.clone(),
                    TransferSpec::Remaining,
                )
                .with_connection(state_connection(StateConnectionRole::Modifier)),
            )
            .with_edge(
                EdgeSpec::new(
                    trigger_edge.clone(),
                    source.clone(),
                    target.clone(),
                    TransferSpec::Remaining,
                )
                .with_connection(state_connection(StateConnectionRole::Trigger)),
            );
        scenario.tracked_metrics.insert(metric.clone());

        let compiled = Simulator::compile(scenario).expect("scenario should compile");

        assert_eq!(compiled.edge_ids(), &[transfer_edge, modifier_edge, trigger_edge]);
        assert!(compiled.expressions().transfer(EdgeIndex::new(0)).is_some());
        assert!(compiled.expressions().state(EdgeIndex::new(1)).is_some());
        assert!(compiled.expressions().transfer(EdgeIndex::new(1)).is_none());
        assert!(compiled.expressions().state(EdgeIndex::new(0)).is_none());
        assert!(compiled.expressions().state(EdgeIndex::new(2)).is_none());

        let [controller] = compiled.routing().controllers() else {
            panic!("only the source controls a transfer");
        };
        assert_eq!(controller.node, NodeIndex::new(0));
        let [group] = controller.groups.as_ref() else {
            panic!("the source pushes one group");
        };
        assert_eq!(group.control, TransferControl::PushAny);
        assert_eq!(
            group.edges.iter().map(|edge| edge.index).collect::<Vec<_>>(),
            [EdgeIndex::new(0)]
        );
        assert_eq!(
            compiled.routing().trigger_outputs(NodeIndex::new(0)),
            Some([TriggerTarget::Node(NodeIndex::new(1))].as_slice())
        );
        assert_eq!(compiled.metric_node_index(&metric), Some(1));
        assert_eq!(compiled.tracked_metrics(), [metric]);
    }

    #[test]
    fn dto_and_checked_compile_paths_produce_identical_formula_results() {
        let source = NodeId::fixture("source");
        let sink = NodeId::fixture("sink");
        let scenario = ScenarioSpec::new(ScenarioId::fixture("checked-formula-parity"))
            .with_node(NodeSpec::new(source.clone(), NodeKind::Process).with_initial_value(8.0))
            .with_node(NodeSpec::new(sink.clone(), NodeKind::Pool))
            .with_edge(EdgeSpec::new(
                EdgeId::fixture("transfer"),
                source,
                sink,
                TransferSpec::Expression { formula: "from / 2".into() },
            ));

        let dto_compiled = Simulator::compile(scenario.clone()).expect("DTO compile succeeds");
        let checked = Scenario::try_from(scenario).expect("scenario checking succeeds");
        let checked_compiled =
            Simulator::compile_checked(checked).expect("checked compile succeeds");

        let config = deterministic_run_config();
        assert_eq!(
            Simulator::run(&dto_compiled, &config).expect("DTO plan runs"),
            Simulator::run(&checked_compiled, &config).expect("checked plan runs")
        );
    }

    #[test]
    fn disabled_formula_edges_keep_their_deterministic_expression_slots() {
        let source = NodeId::fixture("source");
        let sink = NodeId::fixture("sink");
        let modifier = EdgeConnectionConfig {
            kind: ConnectionKind::State,
            state: StateConnectionConfig {
                role: StateConnectionRole::Modifier,
                formula: "+1".into(),
                target: StateConnectionTarget::Node,
                target_connection: None,
                resource_filter: None,
            },
            ..EdgeConnectionConfig::default()
        };
        let mut transfer_edge = EdgeSpec::new(
            EdgeId::fixture("a-transfer"),
            source.clone(),
            sink.clone(),
            TransferSpec::Expression { formula: "from".into() },
        );
        transfer_edge.enabled = false;
        let mut state_edge = EdgeSpec::new(
            EdgeId::fixture("b-state"),
            source.clone(),
            sink.clone(),
            TransferSpec::Remaining,
        )
        .with_connection(modifier);
        state_edge.enabled = false;
        let scenario = ScenarioSpec::new(ScenarioId::fixture("disabled-formula-slots"))
            .with_node(NodeSpec::new(source.clone(), NodeKind::Process))
            .with_node(NodeSpec::new(sink.clone(), NodeKind::Pool))
            .with_edge(transfer_edge)
            .with_edge(state_edge);

        let compiled = Simulator::compile(scenario).expect("disabled formulas still validate");
        assert!(compiled.expressions().transfer(EdgeIndex::new(0)).is_some());
        assert!(compiled.expressions().state(EdgeIndex::new(1)).is_some());
    }
}
