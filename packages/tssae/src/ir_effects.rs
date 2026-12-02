use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
};

use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;
use tssae_analysis::{
    branch_coverage::ControlFlowPathStep,
    call_effects::{
        CallEffectsBatchOutcome, CallEffectsOptions, CallEffectsOutcome, CallEffectsTargetSpec,
        CallbackInvocationData, DeclTargetRef, FieldEffectData, GuardConditionData,
        analyze_call_effects_on_ir,
    },
    call_resolution::IrCallGraph,
    instance_cleanup::{
        CleanupScopeSpec, CleanupSiteData, CleanupTargetSpec, ImplicitExceptionCleanupOutcome,
        InstanceCleanupBatchOutcome, TargetCleanupStatusData, evaluate_instance_cleanup_on_ir,
    },
    instance_identity::{InstanceOriginKind, IrFieldWriteIndex, ResolvedInstanceOrigin},
};
use tssae_common::{
    EvidenceItem, FileId, GapItem, LocalSyntaxId, SemanticModel, SummarySource, SyntaxId,
};
use tssae_tsrs_boundary::{BoundaryChecker, BoundaryNode, BoundaryProgram, BoundarySymbol};

use crate::ir_calls::SnapshotIrEnv;
use crate::ir_instances::InstanceHandleData;
use crate::observe::ObserveCollector;
use crate::serve::{HandlePayload, RpcErr, SnapshotState, SourceLocation};

const DEFAULT_MAX_EFFECT_CALL_DEPTH: usize = 12;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GuardConditionPayload {
    pub branch_syntax: String,
    pub condition: String,
    pub condition_text: String,
    pub direction: &'static str,
    pub location: SourceLocation,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FieldEffectPayload {
    pub kind: &'static str,
    pub property_name: String,
    pub operator: Option<&'static str>,
    pub syntax: String,
    pub target_syntax: String,
    pub receiver_syntax: String,
    pub receiver_declaration: Option<String>,
    pub value_syntax: Option<String>,
    pub value_text: Option<String>,
    pub location: SourceLocation,
    pub via_call: Option<String>,
    pub enclosing_function: Option<String>,
    pub enclosing_block: Option<String>,
    pub cfg_scope: Option<String>,
    pub guards: Vec<GuardConditionPayload>,
    pub evidence: Vec<EvidenceItem>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CallbackInvocationPayload {
    pub kind: &'static str,
    pub call: String,
    pub outer_call: String,
    pub syntax: String,
    pub callback_argument: String,
    pub parameter_index: Option<usize>,
    pub target_declaration: Option<String>,
    pub helper_declaration: Option<String>,
    pub resolved_targets: Vec<String>,
    pub enclosing_function: Option<String>,
    pub enclosing_block: Option<String>,
    pub cfg_scope: Option<String>,
    pub location: SourceLocation,
    pub outer_call_location: SourceLocation,
    pub evidence: Vec<EvidenceItem>,
}

#[derive(Serialize)]
#[serde(tag = "completeness", rename_all = "camelCase")]
pub enum CallEffectsRow {
    #[serde(rename = "complete", rename_all = "camelCase")]
    Complete {
        target: String,
        field_reads: Vec<FieldEffectPayload>,
        field_writes: Vec<FieldEffectPayload>,
        effects: Vec<FieldEffectPayload>,
        callback_invocations: Vec<CallbackInvocationPayload>,
        calls: Vec<String>,
        evidence: Vec<EvidenceItem>,
    },
    #[serde(rename = "incomplete", rename_all = "camelCase")]
    Incomplete {
        target: String,
        field_reads: Vec<FieldEffectPayload>,
        field_writes: Vec<FieldEffectPayload>,
        effects: Vec<FieldEffectPayload>,
        callback_invocations: Vec<CallbackInvocationPayload>,
        calls: Vec<String>,
        evidence: Vec<EvidenceItem>,
        gaps: Vec<GapItem>,
    },
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupSitePayload {
    pub instance: String,
    pub instance_key: String,
    pub allocation_location: Option<SourceLocation>,
    pub operation_kind: String,
    pub syntax: String,
    pub location: SourceLocation,
    pub via_call: Option<String>,
    pub via_call_location: Option<SourceLocation>,
    pub summary_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary_source: Option<SummarySource>,
    pub evidence: Vec<EvidenceItem>,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum ImplicitExceptionCleanupPayload {
    #[serde(rename = "proved", rename_all = "camelCase")]
    Proved {
        cleanup_sites: Vec<CleanupSitePayload>,
        evidence: Vec<EvidenceItem>,
    },
    #[serde(rename = "disproved", rename_all = "camelCase")]
    Disproved {
        may_throw_sites: Vec<SourceLocation>,
        counterexample_path: Vec<ControlFlowPathStep>,
        evidence: Vec<EvidenceItem>,
    },
    #[serde(rename = "inconclusive", rename_all = "camelCase")]
    Inconclusive {
        may_throw_sites: Vec<SourceLocation>,
        gaps: Vec<GapItem>,
        evidence: Vec<EvidenceItem>,
    },
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum TargetInstanceCleanupRow {
    #[serde(rename = "proved", rename_all = "camelCase")]
    Proved {
        instance: String,
        instance_key: String,
        allocation_location: Option<SourceLocation>,
        implicit_exceptions: ImplicitExceptionCleanupPayload,
        cleanup_sites: Vec<CleanupSitePayload>,
        evidence: Vec<EvidenceItem>,
    },
    #[serde(rename = "disproved", rename_all = "camelCase")]
    Disproved {
        instance: String,
        instance_key: String,
        allocation_location: Option<SourceLocation>,
        implicit_exceptions: ImplicitExceptionCleanupPayload,
        cleaned_on_any_path: bool,
        cleanup_sites: Vec<CleanupSitePayload>,
        uncleaned_path: Vec<ControlFlowPathStep>,
        evidence: Vec<EvidenceItem>,
    },
    #[serde(rename = "inconclusive", rename_all = "camelCase")]
    Inconclusive {
        instance: String,
        instance_key: String,
        allocation_location: Option<SourceLocation>,
        implicit_exceptions: ImplicitExceptionCleanupPayload,
        cleanup_sites: Vec<CleanupSitePayload>,
        gaps: Vec<GapItem>,
        evidence: Vec<EvidenceItem>,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceCleanupScopeRow {
    pub scope: String,
    pub resolved_functions: Vec<String>,
    pub target_results: Vec<TargetInstanceCleanupRow>,
    pub disposed_instances: Vec<CleanupSitePayload>,
    pub registered_instances: Vec<CleanupSitePayload>,
    pub detached_instances: Vec<CleanupSitePayload>,
    pub evidence: Vec<EvidenceItem>,
    pub gaps: Vec<GapItem>,
}

type MaterializedDecl = (BoundaryNode, Option<BoundarySymbol>);

struct MaterializedGuard {
    branch_syntax: Option<BoundaryNode>,
    condition: Option<BoundaryNode>,
    condition_text: String,
    direction: &'static str,
    location: SourceLocation,
}

struct MaterializedFieldEffect {
    kind: &'static str,
    property_name: String,
    operator: Option<&'static str>,
    syntax: Option<BoundaryNode>,
    target_syntax: Option<BoundaryNode>,
    receiver_syntax: Option<BoundaryNode>,
    receiver_declaration: Option<MaterializedDecl>,
    value_syntax: Option<BoundaryNode>,
    value_text: Option<String>,
    location: SourceLocation,
    via_call: Option<BoundaryNode>,
    enclosing_function: Option<BoundaryNode>,
    enclosing_block: Option<BoundaryNode>,
    cfg_scope: Option<BoundaryNode>,
    guards: Vec<MaterializedGuard>,
    evidence: Vec<EvidenceItem>,
}

struct MaterializedCallback {
    kind: &'static str,
    call: Option<BoundaryNode>,
    outer_call: Option<BoundaryNode>,
    syntax: Option<BoundaryNode>,
    callback_argument: Option<BoundaryNode>,
    parameter_index: Option<usize>,
    target_declaration: Option<MaterializedDecl>,
    helper_declaration: Option<MaterializedDecl>,
    resolved_targets: Vec<MaterializedDecl>,
    enclosing_function: Option<BoundaryNode>,
    enclosing_block: Option<BoundaryNode>,
    cfg_scope: Option<BoundaryNode>,
    location: SourceLocation,
    outer_call_location: SourceLocation,
    evidence: Vec<EvidenceItem>,
}

/// The IR file ID carries the checker of each derived reference, including nested calls.
struct EffectNodes<'a, 'b> {
    env: &'a SnapshotIrEnv<'b>,
    default_owner: Option<&'a str>,
    track_projects: bool,
    projects: FxHashMap<BoundaryNode, Vec<String>>,
}

impl EffectNodes<'_, '_> {
    fn into_projects(self) -> FxHashMap<BoundaryNode, Vec<String>> {
        self.projects
    }

    fn node(&mut self, syntax: SyntaxId) -> Option<BoundaryNode> {
        let node = self.env.semantic.node_for_syntax(syntax)?;
        if self.track_projects
            && let Some(owner) = self
                .env
                .semantic
                .source_project(syntax)
                .or_else(|| self.default_owner.map(str::to_owned))
        {
            let owners = self.projects.entry(node).or_default();
            if !owners.contains(&owner) {
                owners.push(owner);
            }
        }
        Some(node)
    }
}

struct EffectRefs<'a> {
    snapshot: &'a mut SnapshotState,
    project_id: &'a str,
    origins: &'a [String],
    projects: &'a FxHashMap<BoundaryNode, Vec<String>>,
}

impl EffectRefs<'_> {
    fn syntax(&mut self, node: BoundaryNode) -> String {
        self.snapshot.alloc_source_syntax(
            self.project_id,
            node,
            self.projects.get(&node).map_or(self.origins, Vec::as_slice),
        )
    }
    fn call(&mut self, node: BoundaryNode) -> String {
        self.snapshot.alloc_source_call(
            self.project_id,
            node,
            self.projects.get(&node).map_or(self.origins, Vec::as_slice),
        )
    }
    fn declaration(&mut self, node: BoundaryNode, symbol: Option<BoundarySymbol>) -> String {
        self.snapshot.alloc_source_declaration(
            self.project_id,
            node,
            symbol,
            self.projects.get(&node).map_or(self.origins, Vec::as_slice),
        )
    }
}

struct MaterializedCallEffects {
    projects: FxHashMap<BoundaryNode, Vec<String>>,
    source_at: Option<SourceLocation>,
    target: String,
    reads: Vec<MaterializedFieldEffect>,
    writes: Vec<MaterializedFieldEffect>,
    effects: Vec<MaterializedFieldEffect>,
    callbacks: Vec<MaterializedCallback>,
    calls: Vec<BoundaryNode>,
    evidence: Vec<EvidenceItem>,
    gaps: Vec<GapItem>,
    complete: bool,
}

fn materialize_call_effects(
    mut nodes: EffectNodes<'_, '_>,
    id: String,
    outcome: CallEffectsOutcome,
    cwd: &str,
    choices: &SourceChoices,
) -> MaterializedCallEffects {
    let (reads, writes, effects, callbacks, calls, evidence, gaps, complete) = match outcome {
        CallEffectsOutcome::Complete {
            field_reads,
            field_writes,
            effects,
            callback_invocations,
            calls,
            evidence,
        } => (
            field_reads,
            field_writes,
            effects,
            callback_invocations,
            calls,
            evidence,
            vec![],
            true,
        ),
        CallEffectsOutcome::Incomplete {
            field_reads,
            field_writes,
            effects,
            callback_invocations,
            calls,
            evidence,
            gaps,
        } => (
            field_reads,
            field_writes,
            effects,
            callback_invocations,
            calls,
            evidence,
            gaps,
            false,
        ),
    };
    let calls: Vec<_> = calls.into_iter().filter_map(|s| nodes.node(s)).collect();
    let source_at = if choices.is_empty() {
        None
    } else {
        calls
            .iter()
            .rev()
            .filter_map(|n| n.relative_location(cwd))
            .find(|l| {
                choices
                    .keys()
                    .any(|p| tssae_tsrs_boundary::relative_to_cwd(cwd, p) == l.file)
            })
    };
    MaterializedCallEffects {
        target: id,
        reads: reads
            .into_iter()
            .map(|e| materialize_field_effect(&mut nodes, e))
            .collect(),
        writes: writes
            .into_iter()
            .map(|e| materialize_field_effect(&mut nodes, e))
            .collect(),
        effects: effects
            .into_iter()
            .map(|e| materialize_field_effect(&mut nodes, e))
            .collect(),
        callbacks: callbacks
            .into_iter()
            .map(|c| materialize_callback(&mut nodes, c))
            .collect(),
        calls,
        projects: nodes.into_projects(),
        source_at,
        evidence,
        gaps,
        complete,
    }
}

struct MaterializedOrigin {
    instance_key: String,
    origin_kind: &'static str,
    allocation_location: Option<SourceLocation>,
    origin_node: Option<BoundaryNode>,
    summary_id: Option<String>,
    summary_source: Option<SummarySource>,
    evidence: Vec<EvidenceItem>,
}

struct MaterializedCleanupSite {
    source_projects: Vec<String>,
    via_projects: Vec<String>,
    origin: MaterializedOrigin,
    operation_kind: String,
    syntax: Option<BoundaryNode>,
    location: SourceLocation,
    via_call: Option<BoundaryNode>,
    via_call_location: Option<SourceLocation>,
    summary_id: Option<String>,
    summary_source: Option<SummarySource>,
    evidence: Vec<EvidenceItem>,
}

enum MaterializedImplicitOutcome {
    Proved {
        cleanup_sites: Vec<MaterializedCleanupSite>,
        evidence: Vec<EvidenceItem>,
    },
    Disproved {
        may_throw_sites: Vec<SourceLocation>,
        counterexample_path: Vec<ControlFlowPathStep>,
        evidence: Vec<EvidenceItem>,
    },
    Inconclusive {
        may_throw_sites: Vec<SourceLocation>,
        gaps: Vec<GapItem>,
        evidence: Vec<EvidenceItem>,
    },
}

enum MaterializedTargetStatus {
    Proved {
        cleanup_sites: Vec<MaterializedCleanupSite>,
        evidence: Vec<EvidenceItem>,
    },
    Disproved {
        cleaned_on_any_path: bool,
        cleanup_sites: Vec<MaterializedCleanupSite>,
        uncleaned_path: Vec<ControlFlowPathStep>,
        evidence: Vec<EvidenceItem>,
    },
    Inconclusive {
        cleanup_sites: Vec<MaterializedCleanupSite>,
        gaps: Vec<GapItem>,
        evidence: Vec<EvidenceItem>,
    },
}

struct MaterializedTargetCleanup {
    handle_id: String,
    instance_key: String,
    allocation_location: Option<SourceLocation>,
    status: MaterializedTargetStatus,
    implicit_exceptions: MaterializedImplicitOutcome,
}

struct MaterializedScopeCleanup {
    scope_handle: String,
    resolved_functions: Vec<(BoundaryNode, Vec<String>)>,
    target_results: Vec<MaterializedTargetCleanup>,
    disposed_instances: Vec<MaterializedCleanupSite>,
    registered_instances: Vec<MaterializedCleanupSite>,
    detached_instances: Vec<MaterializedCleanupSite>,
    evidence: Vec<EvidenceItem>,
    gaps: Vec<GapItem>,
}

fn conflict_rpc_err(conflict: &tssae_common::SummaryConflictError) -> RpcErr {
    let details = serde_json::to_value(conflict).unwrap_or(serde_json::Value::Null);
    RpcErr::with_details("SUMMARY_CONFLICT", conflict.format_message(), details)
}

fn resolve_target_node_and_symbol(
    snapshot: &SnapshotState,
    project_id: &str,
    handle_id: &str,
) -> Result<(BoundaryNode, Option<BoundarySymbol>), RpcErr> {
    let entry = snapshot.get_entry(project_id, handle_id)?;
    match entry.payload {
        HandlePayload::Syntax(node) | HandlePayload::Call(node) => Ok((node, None)),
        HandlePayload::Declaration { node, symbol } => Ok((node, symbol)),
        HandlePayload::Signature { .. }
        | HandlePayload::Type { .. }
        | HandlePayload::Branch(_)
        | HandlePayload::Instance(_) => Err(RpcErr::new(
            "INVALID_REFERENCE_KIND",
            format!("Program reference {handle_id} cannot be analyzed for call effects."),
        )),
    }
}

fn materialize_decl(
    nodes: &mut EffectNodes<'_, '_>,
    decl: DeclTargetRef,
) -> Option<MaterializedDecl> {
    let node = nodes.node(decl.0)?;
    let sym = decl.1.and_then(|s| nodes.env.semantic.symbol_for_id(s));
    Some((node, sym))
}

fn materialize_guard(nodes: &mut EffectNodes<'_, '_>, g: GuardConditionData) -> MaterializedGuard {
    MaterializedGuard {
        branch_syntax: nodes.node(g.branch_syntax),
        condition: nodes.node(g.condition_syntax),
        condition_text: g.condition_text,
        direction: g.direction,
        location: g.location,
    }
}

fn materialize_field_effect(
    nodes: &mut EffectNodes<'_, '_>,
    eff: FieldEffectData,
) -> MaterializedFieldEffect {
    MaterializedFieldEffect {
        kind: eff.kind,
        property_name: eff.property_name,
        operator: eff.operator,
        syntax: nodes.node(eff.syntax),
        target_syntax: nodes.node(eff.target_syntax),
        receiver_syntax: nodes.node(eff.receiver_syntax),
        receiver_declaration: eff
            .receiver_declaration
            .and_then(|d| materialize_decl(nodes, d)),
        value_syntax: eff.value_syntax.and_then(|s| nodes.node(s)),
        value_text: eff.value_text,
        location: eff.location,
        via_call: eff.via_call.and_then(|s| nodes.node(s)),
        enclosing_function: eff.enclosing_function.and_then(|s| nodes.node(s)),
        enclosing_block: eff.enclosing_block.and_then(|s| nodes.node(s)),
        cfg_scope: nodes.node(eff.cfg_scope.unwrap_or(eff.syntax)),
        guards: eff
            .guards
            .into_iter()
            .map(|g| materialize_guard(nodes, g))
            .collect(),
        evidence: eff.evidence,
    }
}

fn materialize_callback(
    nodes: &mut EffectNodes<'_, '_>,
    cb: CallbackInvocationData,
) -> MaterializedCallback {
    MaterializedCallback {
        kind: cb.kind,
        call: nodes.node(cb.call_syntax),
        outer_call: nodes.node(cb.outer_call_syntax),
        syntax: nodes.node(cb.syntax),
        callback_argument: nodes.node(cb.callback_argument_syntax),
        parameter_index: cb.parameter_index,
        target_declaration: cb
            .target_declaration
            .and_then(|d| materialize_decl(nodes, d)),
        helper_declaration: cb
            .helper_declaration
            .and_then(|d| materialize_decl(nodes, d)),
        resolved_targets: cb
            .resolved_targets
            .into_iter()
            .filter_map(|d| materialize_decl(nodes, d))
            .collect(),
        enclosing_function: cb.enclosing_function.and_then(|s| nodes.node(s)),
        enclosing_block: cb.enclosing_block.and_then(|s| nodes.node(s)),
        cfg_scope: cb.cfg_scope.and_then(|s| nodes.node(s)),
        location: cb.location,
        outer_call_location: cb.outer_call_location,
        evidence: cb.evidence,
    }
}

fn materialize_origin(
    env: &SnapshotIrEnv<'_>,
    origin: ResolvedInstanceOrigin,
) -> MaterializedOrigin {
    MaterializedOrigin {
        instance_key: origin.instance_key,
        origin_kind: origin.origin_kind.as_str(),
        allocation_location: origin.allocation_location,
        origin_node: origin
            .origin_syntax
            .and_then(|s| env.semantic.node_for_syntax(s)),
        summary_id: origin.summary_id,
        summary_source: origin.summary_source,
        evidence: origin.evidence,
    }
}

fn materialize_cleanup_site(
    env: &SnapshotIrEnv<'_>,
    site: CleanupSiteData,
) -> MaterializedCleanupSite {
    MaterializedCleanupSite {
        source_projects: env
            .semantic
            .source_project(site.site_syntax)
            .into_iter()
            .collect(),
        via_projects: site
            .via_call
            .and_then(|s| env.semantic.source_project(s))
            .into_iter()
            .collect(),
        origin: materialize_origin(env, site.origin),
        operation_kind: site.operation_kind,
        syntax: env.semantic.node_for_syntax(site.site_syntax),
        location: site.location,
        via_call: site.via_call.and_then(|s| env.semantic.node_for_syntax(s)),
        via_call_location: site.via_call_location,
        summary_id: site.summary_id,
        summary_source: site.summary_source,
        evidence: site.evidence,
    }
}

fn alloc_field_effect_payload(
    refs: &mut EffectRefs<'_>,
    fallback_node: BoundaryNode,
    mat: MaterializedFieldEffect,
) -> FieldEffectPayload {
    let syn_node = mat.syntax.unwrap_or(fallback_node);
    let syntax = refs.syntax(syn_node);
    let target_syntax = refs.syntax(mat.target_syntax.unwrap_or(syn_node));
    let receiver_syntax = refs.syntax(mat.receiver_syntax.unwrap_or(syn_node));
    let receiver_declaration = mat
        .receiver_declaration
        .map(|(n, s)| refs.declaration(n, s));
    let value_syntax = mat.value_syntax.map(|v| refs.syntax(v));
    let via_call = mat.via_call.map(|c| refs.call(c));
    let enclosing_function = mat.enclosing_function.map(|f| refs.syntax(f));
    let enclosing_block = mat.enclosing_block.map(|b| refs.syntax(b));
    let cfg_scope = mat.cfg_scope.map(|s| refs.syntax(s));
    let guards = mat
        .guards
        .into_iter()
        .map(|g| GuardConditionPayload {
            branch_syntax: refs.syntax(g.branch_syntax.unwrap_or(syn_node)),
            condition: refs.syntax(g.condition.unwrap_or(syn_node)),
            condition_text: g.condition_text,
            direction: g.direction,
            location: g.location,
        })
        .collect();

    FieldEffectPayload {
        kind: mat.kind,
        property_name: mat.property_name,
        operator: mat.operator,
        syntax,
        target_syntax,
        receiver_syntax,
        receiver_declaration,
        value_syntax,
        value_text: mat.value_text,
        location: mat.location,
        via_call,
        enclosing_function,
        enclosing_block,
        cfg_scope,
        guards,
        evidence: mat.evidence,
    }
}

fn alloc_callback_payload(
    refs: &mut EffectRefs<'_>,
    fallback_node: BoundaryNode,
    cb: MaterializedCallback,
) -> CallbackInvocationPayload {
    let call_node = cb.call.unwrap_or(fallback_node);
    let outer_node = cb.outer_call.unwrap_or(call_node);
    let syn_node = cb.syntax.unwrap_or(call_node);
    let arg_node = cb.callback_argument.unwrap_or(call_node);
    CallbackInvocationPayload {
        kind: cb.kind,
        call: refs.call(call_node),
        outer_call: refs.call(outer_node),
        syntax: refs.syntax(syn_node),
        callback_argument: refs.syntax(arg_node),
        parameter_index: cb.parameter_index,
        target_declaration: cb.target_declaration.map(|(n, s)| refs.declaration(n, s)),
        helper_declaration: cb.helper_declaration.map(|(n, s)| refs.declaration(n, s)),
        resolved_targets: cb
            .resolved_targets
            .into_iter()
            .map(|(n, s)| refs.declaration(n, s))
            .collect(),
        enclosing_function: cb.enclosing_function.map(|f| refs.syntax(f)),
        enclosing_block: cb.enclosing_block.map(|b| refs.syntax(b)),
        cfg_scope: cb.cfg_scope.map(|s| refs.syntax(s)),
        location: cb.location,
        outer_call_location: cb.outer_call_location,
        evidence: cb.evidence,
    }
}

fn alloc_cleanup_site_payload(
    snapshot: &mut SnapshotState,
    project_id: &str,
    fallback_node: BoundaryNode,
    site: MaterializedCleanupSite,
) -> CleanupSitePayload {
    let inst_ref = snapshot.alloc_instance(
        project_id,
        InstanceHandleData {
            instance_key: site.origin.instance_key.clone(),
            origin_kind: site.origin.origin_kind,
            allocation_location: site.origin.allocation_location.clone(),
            origin_syntax: site.origin.origin_node,
            summary_id: site.origin.summary_id,
            summary_source: site.origin.summary_source,
            evidence: site.origin.evidence,
        },
    );
    let syn_node = site.syntax.unwrap_or(fallback_node);
    let syntax = snapshot.alloc_source_syntax(project_id, syn_node, &site.source_projects);
    let via_call = site
        .via_call
        .map(|c| snapshot.alloc_source_call(project_id, c, &site.via_projects));
    CleanupSitePayload {
        instance: inst_ref,
        instance_key: site.origin.instance_key,
        allocation_location: site.origin.allocation_location,
        operation_kind: site.operation_kind,
        syntax,
        location: site.location,
        via_call,
        via_call_location: site.via_call_location,
        summary_id: site.summary_id,
        summary_source: site.summary_source,
        evidence: site.evidence,
    }
}

type SourceChoices = BTreeMap<String, String>;
type SourceAlternatives = BTreeMap<String, Vec<String>>;

/// Replay only mappings whose implementation was visited by the behavior query.
fn source_interpretations<T>(
    mut evaluate: impl FnMut(&SourceChoices) -> Result<(T, SourceAlternatives), RpcErr>,
) -> Result<Vec<(SourceChoices, T)>, RpcErr> {
    let mut pending = vec![SourceChoices::new()];
    let mut interpretations = Vec::new();
    while let Some(choices) = pending.pop() {
        let (materialized, alternatives) = evaluate(&choices)?;
        if let Some((file, owners)) = alternatives.into_iter().next() {
            for owner in owners {
                let mut branch = choices.clone();
                branch.insert(file.clone(), owner);
                pending.push(branch);
            }
        } else {
            interpretations.push((choices, materialized));
        }
    }
    Ok(interpretations)
}

fn visited_source_alternatives(
    env: &SnapshotIrEnv<'_>,
    registry: &RwLock<tssae_tsrs_boundary::FileIdRegistry>,
    cwd: &str,
    visited: impl Iterator<Item = FileId>,
) -> SourceAlternatives {
    let mut alternatives = env.semantic.take_source_alternatives();
    if !alternatives.is_empty() {
        let files: FxHashSet<_> = visited.collect();
        let registry = registry.read().expect("file ID registry");
        alternatives.retain(|name, owners| {
            let rel = tssae_tsrs_boundary::relative_to_cwd(cwd, name);
            owners
                .iter()
                .filter_map(|owner| registry.get(owner, &rel))
                .any(|file| files.contains(&file))
        });
    }
    alternatives
}

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "Executes IR-based callEffects analysis with summary lookup reporting and handle allocation."
)]
pub fn run_call_effects(
    snapshot: &mut SnapshotState,
    project_id: &str,
    program: BoundaryProgram,
    checker: &mut BoundaryChecker<'_>,
    targets: &[String],
    follow_callbacks: bool,
    include_reads: bool,
    include_writes: bool,
    max_depth: Option<usize>,
    observer: &mut ObserveCollector,
) -> Result<Vec<CallEffectsRow>, RpcErr> {
    let candidates = crate::source_projects::source_batch(
        snapshot,
        project_id,
        program,
        checker,
        targets,
        |snapshot, owner_id, program, checker, targets| {
            let mut target_inputs = Vec::with_capacity(targets.len());
            for handle_id in targets {
                let (node, symbol) =
                    resolve_target_node_and_symbol(snapshot, project_id, handle_id)?;
                let origins = &snapshot.handles[handle_id].source_projects;
                let local = crate::source_projects::local_node(node, program, origins)?;
                target_inputs.push((
                    handle_id.clone(),
                    local,
                    if origins.is_empty() { symbol } else { None },
                ));
            }

            if target_inputs.is_empty() {
                return Ok(Vec::new());
            }

            let callee_locations: Vec<_> = target_inputs
                .iter()
                .map(|(id, node, _)| {
                    if snapshot.handles[id].source_projects.len() < 2 {
                        return String::new();
                    }
                    let r = tssae_tsrs_boundary::BoundarySemanticFacade::new(
                        &snapshot.cwd,
                        program,
                        checker,
                    )
                    .resolve_declaration(
                        tssae_tsrs_boundary::BoundaryDeclarationTarget::Node(*node),
                        &tssae_tsrs_boundary::FacadeDeclarationSelect::default(),
                    );
                    crate::source_projects::describe_declaration(&snapshot.cwd, r.primary_decl)
                })
                .collect();
            let workspace_programs = snapshot.workspace_programs();
            let cached_graph = snapshot.ir_call_graph_cache.get(owner_id).cloned();
            let cached_field_index = snapshot.ir_field_write_cache.get(owner_id).cloned();
            let summary_index = Arc::clone(&snapshot.summary_index);

            let registry = Arc::clone(&snapshot.file_ids);
            let cwd = snapshot.cwd.clone();
            let branches = source_interpretations(|choices| {
                let mut env = SnapshotIrEnv::from_snapshot(
                    snapshot,
                    owner_id,
                    program,
                    &workspace_programs,
                    checker,
                );
                env.set_source_choices(choices);
                // Project-level caches describe the default interpretation only.
                let cached_graph = cached_graph.as_deref().filter(|_| choices.is_empty());
                let cached_field_index =
                    cached_field_index.as_deref().filter(|_| choices.is_empty());
                if let Some(g) = cached_graph
                    && let Some(conflict) = &g.conflict
                {
                    let stats = env.summary_stats.get();
                    observer.record_summary_lookup_stats(&stats);
                    let err = conflict_rpc_err(conflict);
                    drop(env);
                    return Err(err);
                }

                let specs: Vec<CallEffectsTargetSpec> = target_inputs
                    .iter()
                    .map(|(_, node, symbol)| {
                        env.semantic.intern_syntax(*node).map_or_else(
                            || CallEffectsTargetSpec {
                                syntax: SyntaxId::from_parts(
                                    FileId(u32::MAX),
                                    LocalSyntaxId(u32::MAX),
                                ),
                                symbol: None,
                            },
                            |syn| {
                                let sym = symbol
                                    .map(|s| env.semantic.intern_symbol(s))
                                    .or_else(|| env.symbol_at_syntax(syn));
                                CallEffectsTargetSpec {
                                    syntax: syn,
                                    symbol: sym,
                                }
                            },
                        )
                    })
                    .collect();

                let opts = CallEffectsOptions {
                    follow_callbacks,
                    include_reads,
                    include_writes,
                    max_depth: max_depth.unwrap_or(DEFAULT_MAX_EFFECT_CALL_DEPTH),
                };

                let (batch, _, _): (
                    CallEffectsBatchOutcome,
                    Option<IrCallGraph>,
                    Option<IrFieldWriteIndex>,
                ) = analyze_call_effects_on_ir(
                    &specs,
                    opts,
                    env.project_files(),
                    &env,
                    &env,
                    &env,
                    &summary_index,
                    cached_graph,
                    cached_field_index,
                );
                let stats = env.summary_stats.get();
                observer.record_summary_lookup_stats(&stats);

                if let Some(conflict) = batch.conflict {
                    return Err(conflict_rpc_err(&conflict));
                }
                let alternatives = visited_source_alternatives(
                    &env,
                    &registry,
                    &cwd,
                    batch.visited_files.into_iter(),
                );
                let mat_rows: Vec<_> = target_inputs
                    .iter()
                    .zip(batch.results)
                    .zip(&callee_locations)
                    .map(|(((id, node, _), outcome), callee)| {
                        let mat = materialize_call_effects(
                            EffectNodes {
                                env: &env,
                                track_projects: workspace_programs.len() > 1,
                                default_owner: (owner_id != project_id)
                                    .then_some(program.config_name()),
                                projects: FxHashMap::default(),
                            },
                            id.clone(),
                            outcome,
                            &cwd,
                            choices,
                        );
                        (*node, mat, callee.clone())
                    })
                    .collect();
                drop(env);
                Ok((mat_rows, alternatives))
            })?;
            let mut rows: Vec<Vec<_>> = (0..targets.len()).map(|_| vec![]).collect();
            for (choices, results) in branches {
                let owners = if choices.is_empty() {
                    owner_id.to_owned()
                } else {
                    choices
                        .values()
                        .map(|v| tssae_tsrs_boundary::relative_to_cwd(&cwd, v))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                for (row, (node, result, callee)) in rows.iter_mut().zip(results) {
                    row.push((node, result, callee, owners.clone()));
                }
            }
            Ok(rows)
        },
    )?;
    let mut rows = Vec::with_capacity(targets.len());
    for (id, group) in targets.iter().zip(candidates) {
        let origins = &snapshot.handles[id].source_projects.clone();
        let mut candidates = group.into_iter().flatten();
        let (node, mut common, callee, owner) = candidates.next().expect("source project");
        let mut notes = vec![];
        for (_, other, other_callee, other_owner) in candidates {
            let equal = common.intersect(&other, &snapshot.cwd);
            if !equal || callee != other_callee {
                if notes.is_empty() {
                    notes.push(format!("{owner} {callee}"));
                }
                notes.push(format!("{other_owner} {other_callee}"));
            }
        }
        if !notes.is_empty() {
            common.complete = false;
            common.gaps.push(GapItem::new(
                "ambiguous-project-resolution",
                format!(
                    "Projects disagree on the call target or its effects: {}.",
                    notes.join(", ")
                ),
                common
                    .source_at
                    .take()
                    .or_else(|| node.relative_location(&snapshot.cwd)),
            ));
        }
        let mut refs = EffectRefs {
            snapshot,
            project_id,
            origins,
            projects: &common.projects,
        };
        let mut allocate = |effects: Vec<_>| {
            effects
                .into_iter()
                .map(|e| alloc_field_effect_payload(&mut refs, node, e))
                .collect()
        };
        let field_reads = allocate(common.reads);
        let field_writes = allocate(common.writes);
        let effects = allocate(common.effects);
        let callback_invocations = common
            .callbacks
            .into_iter()
            .map(|c| alloc_callback_payload(&mut refs, node, c))
            .collect();
        let calls = common.calls.into_iter().map(|c| refs.call(c)).collect();
        let target = common.target;
        let evidence = common.evidence;
        rows.push(if common.complete {
            CallEffectsRow::Complete {
                target,
                field_reads,
                field_writes,
                effects,
                callback_invocations,
                calls,
                evidence,
            }
        } else {
            CallEffectsRow::Incomplete {
                target,
                field_reads,
                field_writes,
                effects,
                callback_invocations,
                calls,
                evidence,
                gaps: common.gaps,
            }
        });
    }

    Ok(rows)
}

/// Keep a fact only when all candidate programs agree on its source and evidence.
fn intersect_facts<T>(facts: &mut Vec<T>, peers: &[T], equal: impl Fn(&T, &T) -> bool) -> bool {
    let before = facts.len();
    facts.retain(|fact| peers.iter().any(|peer| equal(fact, peer)));
    facts.len() == before && before == peers.len()
}

impl MaterializedCallEffects {
    fn intersect(&mut self, other: &Self, cwd: &str) -> bool {
        // Across checkers the same source span can have distinct AST pointers.
        let mut by_location: FxHashMap<SourceLocation, Vec<&String>> = FxHashMap::default();
        for (node, owners) in &other.projects {
            if let Some(at) = node.relative_location(cwd) {
                by_location.entry(at).or_default().extend(owners);
            }
        }
        for (node, owners) in &mut self.projects {
            if let Some(peer) = other.projects.get(node) {
                owners.extend(peer.iter().cloned());
            } else if let Some(peer) = node
                .relative_location(cwd)
                .as_ref()
                .and_then(|at| by_location.get(at))
            {
                owners.extend(peer.iter().map(|o| (*o).clone()));
            }
            owners.sort_unstable();
            owners.dedup();
        }
        let mut equal = self.complete == other.complete;
        for (current, peers) in [
            (&mut self.reads, &other.reads),
            (&mut self.writes, &other.writes),
            (&mut self.effects, &other.effects),
        ] {
            equal &= intersect_facts(current, peers, |a, b| {
                a.kind == b.kind
                    && a.property_name == b.property_name
                    && a.operator == b.operator
                    && a.location == b.location
                    && a.evidence == b.evidence
                    && a.value_text == b.value_text
            });
        }
        equal &= intersect_facts(&mut self.callbacks, &other.callbacks, |a, b| {
            a.kind == b.kind
                && a.location == b.location
                && a.parameter_index == b.parameter_index
                && a.outer_call_location == b.outer_call_location
                && a.evidence == b.evidence
        });
        equal &= intersect_facts(&mut self.calls, &other.calls, |a, b| {
            a.relative_location(cwd) == b.relative_location(cwd)
        });
        equal &= intersect_facts(&mut self.evidence, &other.evidence, PartialEq::eq);
        equal &= intersect_facts(&mut self.gaps, &other.gaps, PartialEq::eq);
        equal
    }
}

type CleanupBatchMaterialized = (
    Vec<(BoundaryNode, MaterializedScopeCleanup)>,
    Option<tssae_common::SummaryConflictError>,
    std::collections::BTreeMap<String, Vec<String>>,
);

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "Executes IR-based dual tri-state instanceCleanup analysis with call graph caching and handle allocation."
)]
pub fn run_instance_cleanup(
    snapshot: &mut SnapshotState,
    project_id: &str,
    program: BoundaryProgram,
    checker: &mut BoundaryChecker<'_>,
    scopes: &[String],
    targets: &[String],
    lookup_files: Option<&[String]>,
    observer: &mut ObserveCollector,
) -> Result<Vec<InstanceCleanupScopeRow>, RpcErr> {
    let mut scope_inputs = Vec::with_capacity(scopes.len());
    for handle_id in scopes {
        let (node, _) = resolve_target_node_and_symbol(snapshot, project_id, handle_id)?;
        scope_inputs.push((
            handle_id.clone(),
            node,
            snapshot.handles[handle_id].source_projects.clone(),
        ));
    }

    let mut target_inputs = Vec::with_capacity(targets.len());
    for handle_id in targets {
        let data = snapshot.get_instance(project_id, handle_id)?.clone();
        target_inputs.push((handle_id.clone(), data));
    }

    if scope_inputs.is_empty() {
        return Ok(Vec::new());
    }

    let workspace_programs = snapshot.workspace_programs();
    let summary_index = Arc::clone(&snapshot.summary_index);
    let allowed_files =
        lookup_files.map(|files| snapshot.lookup_file_ids(files, &workspace_programs));

    let cwd = snapshot.cwd.clone();
    let registry = Arc::clone(&snapshot.file_ids);
    let mut interpretations = source_interpretations(|choices| {
        let (materialized, conflict_opt, alternatives): CleanupBatchMaterialized = {
            let mut env = SnapshotIrEnv::from_snapshot(
                snapshot,
                project_id,
                program,
                &workspace_programs,
                checker,
            );

            env.set_source_choices(choices);
            let scope_specs: Vec<CleanupScopeSpec> = scope_inputs
                .iter()
                .map(|(_, node, origins)| CleanupScopeSpec {
                    syntax: env.semantic.intern_source_scope(*node, origins),
                })
                .collect();

            let target_specs: Vec<CleanupTargetSpec> = target_inputs
                .iter()
                .map(|(_, data)| CleanupTargetSpec {
                    instance_key: data.instance_key.clone(),
                    origin_kind: match data.origin_kind {
                        "summary-allocation" => InstanceOriginKind::SummaryAllocation,
                        "parameter" => InstanceOriginKind::Parameter,
                        _ => InstanceOriginKind::Allocation,
                    },
                    allocation_location: data.allocation_location.clone(),
                    origin_syntax: data
                        .origin_syntax
                        .and_then(|n| env.semantic.intern_syntax(n)),
                    summary_id: data.summary_id.clone(),
                    summary_source: data.summary_source,
                    evidence: data.evidence.clone(),
                })
                .collect();

            let is_full_project = allowed_files.is_none();
            let call_target_files: Vec<FileId> = allowed_files.as_ref().map_or_else(
                || env.project_files().to_vec(),
                |allowed| {
                    env.project_files()
                        .iter()
                        .copied()
                        .filter(|f| allowed.contains(f))
                        .collect()
                },
            );
            let cached_graph =
                env.ensure_call_graph(&summary_index, &call_target_files, is_full_project);
            if let Some(conflict) = &cached_graph.conflict {
                let stats = env.summary_stats.get();
                observer.record_summary_lookup_stats(&stats);
                let err = conflict_rpc_err(conflict);
                drop(env);
                return Err(err);
            }

            let extra_field_files: FxHashSet<FileId> = scope_specs
                .iter()
                .filter_map(|s| s.syntax.as_ref().ok().map(|s| s.file_id()))
                .chain(
                    target_specs
                        .iter()
                        .filter_map(|t| t.origin_syntax.map(SyntaxId::file_id)),
                )
                .collect();
            let field_target_files: Vec<FileId> = allowed_files.as_ref().map_or_else(
                || env.project_files().to_vec(),
                |allowed| {
                    env.project_files()
                        .iter()
                        .copied()
                        .filter(|f| allowed.contains(f) || extra_field_files.contains(f))
                        .collect()
                },
            );
            let cached_field_index =
                env.ensure_field_write_index(&field_target_files, is_full_project);

            let (batch, _, _): (
                InstanceCleanupBatchOutcome,
                Option<IrCallGraph>,
                Option<IrFieldWriteIndex>,
            ) = evaluate_instance_cleanup_on_ir(
                &scope_specs,
                &target_specs,
                env.project_files(),
                allowed_files.as_ref(),
                &env,
                &env,
                &env,
                &summary_index,
                Some(cached_graph.as_ref()),
                Some(cached_field_index.as_ref()),
            );
            let stats = env.summary_stats.get();
            observer.record_summary_lookup_stats(&stats);

            let alternatives = visited_source_alternatives(
                &env,
                &registry,
                &cwd,
                batch
                    .results
                    .iter()
                    .flat_map(|row| row.visited_files.iter().copied()),
            );
            let mat_scopes = scope_inputs
                .iter()
                .cloned()
                .zip(batch.results)
                .map(|((scope_handle, scope_node, _), scope_res)| {
                    let target_results = target_inputs
                        .iter()
                        .zip(scope_res.target_results)
                        .map(|((target_handle, _), tr)| {
                            let verdict_status = match tr.status {
                                TargetCleanupStatusData::Proved {
                                    cleanup_sites,
                                    evidence,
                                } => MaterializedTargetStatus::Proved {
                                    cleanup_sites: cleanup_sites
                                        .into_iter()
                                        .map(|s| materialize_cleanup_site(&env, s))
                                        .collect(),
                                    evidence,
                                },
                                TargetCleanupStatusData::Disproved {
                                    cleaned_on_any_path,
                                    cleanup_sites,
                                    uncleaned_path,
                                    evidence,
                                } => MaterializedTargetStatus::Disproved {
                                    cleaned_on_any_path,
                                    cleanup_sites: cleanup_sites
                                        .into_iter()
                                        .map(|s| materialize_cleanup_site(&env, s))
                                        .collect(),
                                    uncleaned_path,
                                    evidence,
                                },
                                TargetCleanupStatusData::Inconclusive {
                                    cleanup_sites,
                                    gaps,
                                    evidence,
                                } => MaterializedTargetStatus::Inconclusive {
                                    cleanup_sites: cleanup_sites
                                        .into_iter()
                                        .map(|s| materialize_cleanup_site(&env, s))
                                        .collect(),
                                    gaps,
                                    evidence,
                                },
                            };
                            let implicit_exceptions = match tr.implicit_exceptions {
                                ImplicitExceptionCleanupOutcome::Proved {
                                    cleanup_sites,
                                    evidence,
                                } => MaterializedImplicitOutcome::Proved {
                                    cleanup_sites: cleanup_sites
                                        .into_iter()
                                        .map(|s| materialize_cleanup_site(&env, s))
                                        .collect(),
                                    evidence,
                                },
                                ImplicitExceptionCleanupOutcome::Disproved {
                                    may_throw_sites,
                                    counterexample_path,
                                    evidence,
                                } => MaterializedImplicitOutcome::Disproved {
                                    may_throw_sites,
                                    counterexample_path,
                                    evidence,
                                },
                                ImplicitExceptionCleanupOutcome::Inconclusive {
                                    may_throw_sites,
                                    gaps,
                                    evidence,
                                } => MaterializedImplicitOutcome::Inconclusive {
                                    may_throw_sites,
                                    gaps,
                                    evidence,
                                },
                            };
                            MaterializedTargetCleanup {
                                handle_id: target_handle.clone(),
                                instance_key: tr.instance_key,
                                allocation_location: tr.allocation_location,
                                status: verdict_status,
                                implicit_exceptions,
                            }
                        })
                        .collect();

                    let mat = MaterializedScopeCleanup {
                        scope_handle,
                        resolved_functions: scope_res
                            .resolved_functions
                            .into_iter()
                            .filter_map(|s| {
                                env.semantic.node_for_syntax(s).map(|n| {
                                    (n, env.semantic.source_project(s).into_iter().collect())
                                })
                            })
                            .collect(),
                        target_results,
                        disposed_instances: scope_res
                            .disposed_instances
                            .into_iter()
                            .map(|s| materialize_cleanup_site(&env, s))
                            .collect(),
                        registered_instances: scope_res
                            .registered_instances
                            .into_iter()
                            .map(|s| materialize_cleanup_site(&env, s))
                            .collect(),
                        detached_instances: scope_res
                            .detached_instances
                            .into_iter()
                            .map(|s| materialize_cleanup_site(&env, s))
                            .collect(),
                        evidence: scope_res.evidence,
                        gaps: scope_res.gaps,
                    };
                    (scope_node, mat)
                })
                .collect();

            drop(env);
            (mat_scopes, batch.conflict, alternatives)
        };

        if let Some(conflict) = conflict_opt {
            return Err(conflict_rpc_err(&conflict));
        }

        Ok((materialized, alternatives))
    })?;
    let (choices, mut materialized) = interpretations.pop().expect("at least one interpretation");
    for (other_choices, other_rows) in interpretations {
        for ((node, row), (_, other)) in materialized.iter_mut().zip(other_rows) {
            merge_cleanup_interpretations(
                row,
                &other,
                *node,
                &snapshot.cwd,
                &choices,
                &other_choices,
            );
        }
    }
    let mut rows = Vec::with_capacity(materialized.len());
    for (scope_node, mat) in materialized {
        let target_rows = mat
            .target_results
            .into_iter()
            .map(|tr| {
                let implicit_exceptions = match tr.implicit_exceptions {
                    MaterializedImplicitOutcome::Proved {
                        cleanup_sites,
                        evidence,
                    } => ImplicitExceptionCleanupPayload::Proved {
                        cleanup_sites: cleanup_sites
                            .into_iter()
                            .map(|s| {
                                alloc_cleanup_site_payload(snapshot, project_id, scope_node, s)
                            })
                            .collect(),
                        evidence,
                    },
                    MaterializedImplicitOutcome::Disproved {
                        may_throw_sites,
                        counterexample_path,
                        evidence,
                    } => ImplicitExceptionCleanupPayload::Disproved {
                        may_throw_sites,
                        counterexample_path,
                        evidence,
                    },
                    MaterializedImplicitOutcome::Inconclusive {
                        may_throw_sites,
                        gaps,
                        evidence,
                    } => ImplicitExceptionCleanupPayload::Inconclusive {
                        may_throw_sites,
                        gaps,
                        evidence,
                    },
                };
                match tr.status {
                    MaterializedTargetStatus::Proved {
                        cleanup_sites,
                        evidence,
                    } => TargetInstanceCleanupRow::Proved {
                        instance: tr.handle_id,
                        instance_key: tr.instance_key,
                        allocation_location: tr.allocation_location,
                        implicit_exceptions,
                        cleanup_sites: cleanup_sites
                            .into_iter()
                            .map(|s| {
                                alloc_cleanup_site_payload(snapshot, project_id, scope_node, s)
                            })
                            .collect(),
                        evidence,
                    },
                    MaterializedTargetStatus::Disproved {
                        cleaned_on_any_path,
                        cleanup_sites,
                        uncleaned_path,
                        evidence,
                    } => TargetInstanceCleanupRow::Disproved {
                        instance: tr.handle_id,
                        instance_key: tr.instance_key,
                        allocation_location: tr.allocation_location,
                        implicit_exceptions,
                        cleaned_on_any_path,
                        cleanup_sites: cleanup_sites
                            .into_iter()
                            .map(|s| {
                                alloc_cleanup_site_payload(snapshot, project_id, scope_node, s)
                            })
                            .collect(),
                        uncleaned_path,
                        evidence,
                    },
                    MaterializedTargetStatus::Inconclusive {
                        cleanup_sites,
                        gaps,
                        evidence,
                    } => TargetInstanceCleanupRow::Inconclusive {
                        instance: tr.handle_id,
                        instance_key: tr.instance_key,
                        allocation_location: tr.allocation_location,
                        implicit_exceptions,
                        cleanup_sites: cleanup_sites
                            .into_iter()
                            .map(|s| {
                                alloc_cleanup_site_payload(snapshot, project_id, scope_node, s)
                            })
                            .collect(),
                        gaps,
                        evidence,
                    },
                }
            })
            .collect();

        rows.push(InstanceCleanupScopeRow {
            scope: mat.scope_handle,
            resolved_functions: mat
                .resolved_functions
                .into_iter()
                .map(|(f, origins)| snapshot.alloc_source_syntax(project_id, f, &origins))
                .collect(),
            target_results: target_rows,
            disposed_instances: mat
                .disposed_instances
                .into_iter()
                .map(|s| alloc_cleanup_site_payload(snapshot, project_id, scope_node, s))
                .collect(),
            registered_instances: mat
                .registered_instances
                .into_iter()
                .map(|s| alloc_cleanup_site_payload(snapshot, project_id, scope_node, s))
                .collect(),
            detached_instances: mat
                .detached_instances
                .into_iter()
                .map(|s| alloc_cleanup_site_payload(snapshot, project_id, scope_node, s))
                .collect(),
            evidence: mat.evidence,
            gaps: mat.gaps,
        });
    }

    Ok(rows)
}

fn merge_resolved_scope_owners(
    functions: &mut [(BoundaryNode, Vec<String>)],
    other: &[(BoundaryNode, Vec<String>)],
    cwd: &str,
) {
    for (node, owners) in functions {
        if let Some((_, peer)) = other
            .iter()
            .find(|(n, _)| n.relative_location(cwd) == node.relative_location(cwd))
        {
            owners.extend(peer.iter().cloned());
            owners.sort_unstable();
            owners.dedup();
        }
    }
}

fn merge_cleanup_interpretations(
    row: &mut MaterializedScopeCleanup,
    other: &MaterializedScopeCleanup,
    node: BoundaryNode,
    cwd: &str,
    choices: &std::collections::BTreeMap<String, String>,
    other_choices: &std::collections::BTreeMap<String, String>,
) {
    merge_resolved_scope_owners(&mut row.resolved_functions, &other.resolved_functions, cwd);
    let before = row.disposed_instances.len()
        + row.registered_instances.len()
        + row.detached_instances.len();
    let other_count = other.disposed_instances.len()
        + other.registered_instances.len()
        + other.detached_instances.len();
    let same_site = |a: &MaterializedCleanupSite, b: &MaterializedCleanupSite| {
        a.location == b.location
            && a.origin.allocation_location == b.origin.allocation_location
            && a.operation_kind == b.operation_kind
            && a.summary_id == b.summary_id
    };

    for (sites, peers) in [
        (&mut row.disposed_instances, &other.disposed_instances),
        (&mut row.registered_instances, &other.registered_instances),
        (&mut row.detached_instances, &other.detached_instances),
    ] {
        sites.retain_mut(|site| {
            let Some(peer) = peers.iter().find(|other| same_site(site, other)) else {
                return false;
            };
            for (owners, others) in [
                (&mut site.source_projects, &peer.source_projects),
                (&mut site.via_projects, &peer.via_projects),
            ] {
                owners.extend(others.iter().cloned());
                owners.sort_unstable();
                owners.dedup();
            }
            true
        });
    }
    let common = row.disposed_instances.len()
        + row.registered_instances.len()
        + row.detached_instances.len();
    let changed = common != before
        || common != other_count
        || row.gaps != other.gaps
        || row.evidence != other.evidence;
    // Source evidence follows the call chain from its entry to the operation.
    let disagreement_at = row
        .evidence
        .iter()
        .chain(&other.evidence)
        .rev()
        .filter(|e| !row.evidence.contains(e) || !other.evidence.contains(e))
        .filter_map(|e| e.at.as_ref())
        .find(|l| {
            choices
                .keys()
                .any(|p| tssae_tsrs_boundary::relative_to_cwd(cwd, p) == l.file)
        })
        .cloned();
    row.evidence.retain(|item| other.evidence.contains(item));
    if changed {
        let owners = choices
            .iter()
            .filter_map(|(k, v)| {
                other_choices.get(k).filter(|o| *o != v).map(|o| {
                    format!(
                        "{} and {}",
                        tssae_tsrs_boundary::relative_to_cwd(cwd, v),
                        tssae_tsrs_boundary::relative_to_cwd(cwd, o)
                    )
                })
            })
            .collect::<Vec<_>>()
            .join(", ");
        let gap = GapItem::new(
            "ambiguous-project-resolution",
            format!("Projects disagree on the cleanup behavior of shared source ({owners})."),
            disagreement_at.or_else(|| node.relative_location(cwd)),
        );
        row.gaps.retain(|item| {
            other.gaps.contains(item) || item.kind == "ambiguous-project-resolution"
        });
        if !row.gaps.contains(&gap) {
            row.gaps.push(gap.clone());
        }
        for target in &mut row.target_results {
            target.status = MaterializedTargetStatus::Inconclusive {
                cleanup_sites: vec![],
                gaps: vec![gap.clone()],
                evidence: vec![],
            };
            target.implicit_exceptions = MaterializedImplicitOutcome::Inconclusive {
                may_throw_sites: vec![],
                gaps: vec![gap.clone()],
                evidence: vec![],
            };
        }
    }
}
