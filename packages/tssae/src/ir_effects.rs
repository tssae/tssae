use std::sync::Arc;

use rustc_hash::FxHashSet;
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

enum MaterializedCallEffects {
    Complete {
        target: String,
        reads: Vec<MaterializedFieldEffect>,
        writes: Vec<MaterializedFieldEffect>,
        effects: Vec<MaterializedFieldEffect>,
        callbacks: Vec<MaterializedCallback>,
        calls: Vec<BoundaryNode>,
        evidence: Vec<EvidenceItem>,
    },
    Incomplete {
        target: String,
        reads: Vec<MaterializedFieldEffect>,
        writes: Vec<MaterializedFieldEffect>,
        effects: Vec<MaterializedFieldEffect>,
        callbacks: Vec<MaterializedCallback>,
        calls: Vec<BoundaryNode>,
        evidence: Vec<EvidenceItem>,
        gaps: Vec<GapItem>,
    },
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

fn materialize_decl(env: &SnapshotIrEnv<'_>, decl: DeclTargetRef) -> Option<MaterializedDecl> {
    let node = env.semantic.node_for_syntax(decl.0)?;
    let sym = decl.1.and_then(|s| env.semantic.symbol_for_id(s));
    Some((node, sym))
}

fn materialize_guard(env: &SnapshotIrEnv<'_>, g: GuardConditionData) -> MaterializedGuard {
    MaterializedGuard {
        branch_syntax: env.semantic.node_for_syntax(g.branch_syntax),
        condition: env.semantic.node_for_syntax(g.condition_syntax),
        condition_text: g.condition_text,
        direction: g.direction,
        location: g.location,
    }
}

fn materialize_field_effect(
    env: &SnapshotIrEnv<'_>,
    eff: FieldEffectData,
) -> MaterializedFieldEffect {
    MaterializedFieldEffect {
        kind: eff.kind,
        property_name: eff.property_name,
        operator: eff.operator,
        syntax: env.semantic.node_for_syntax(eff.syntax),
        target_syntax: env.semantic.node_for_syntax(eff.target_syntax),
        receiver_syntax: env.semantic.node_for_syntax(eff.receiver_syntax),
        receiver_declaration: eff
            .receiver_declaration
            .and_then(|d| materialize_decl(env, d)),
        value_syntax: eff
            .value_syntax
            .and_then(|s| env.semantic.node_for_syntax(s)),
        value_text: eff.value_text,
        location: eff.location,
        via_call: eff.via_call.and_then(|s| env.semantic.node_for_syntax(s)),
        enclosing_function: eff
            .enclosing_function
            .and_then(|s| env.semantic.node_for_syntax(s)),
        enclosing_block: eff
            .enclosing_block
            .and_then(|s| env.semantic.node_for_syntax(s)),
        cfg_scope: env
            .semantic
            .node_for_syntax(eff.cfg_scope.unwrap_or(eff.syntax)),
        guards: eff
            .guards
            .into_iter()
            .map(|g| materialize_guard(env, g))
            .collect(),
        evidence: eff.evidence,
    }
}

fn materialize_callback(
    env: &SnapshotIrEnv<'_>,
    cb: CallbackInvocationData,
) -> MaterializedCallback {
    MaterializedCallback {
        kind: cb.kind,
        call: env.semantic.node_for_syntax(cb.call_syntax),
        outer_call: env.semantic.node_for_syntax(cb.outer_call_syntax),
        syntax: env.semantic.node_for_syntax(cb.syntax),
        callback_argument: env.semantic.node_for_syntax(cb.callback_argument_syntax),
        parameter_index: cb.parameter_index,
        target_declaration: cb.target_declaration.and_then(|d| materialize_decl(env, d)),
        helper_declaration: cb.helper_declaration.and_then(|d| materialize_decl(env, d)),
        resolved_targets: cb
            .resolved_targets
            .into_iter()
            .filter_map(|d| materialize_decl(env, d))
            .collect(),
        enclosing_function: cb
            .enclosing_function
            .and_then(|s| env.semantic.node_for_syntax(s)),
        enclosing_block: cb
            .enclosing_block
            .and_then(|s| env.semantic.node_for_syntax(s)),
        cfg_scope: cb.cfg_scope.and_then(|s| env.semantic.node_for_syntax(s)),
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
    snapshot: &mut SnapshotState,
    project_id: &str,
    origins: &[String],
    fallback_node: BoundaryNode,
    mat: MaterializedFieldEffect,
) -> FieldEffectPayload {
    let syn_node = mat.syntax.unwrap_or(fallback_node);
    let syntax = snapshot.alloc_source_syntax(project_id, syn_node, origins);
    let target_syntax =
        snapshot.alloc_source_syntax(project_id, mat.target_syntax.unwrap_or(syn_node), origins);
    let receiver_syntax =
        snapshot.alloc_source_syntax(project_id, mat.receiver_syntax.unwrap_or(syn_node), origins);
    let receiver_declaration = mat
        .receiver_declaration
        .map(|(n, s)| snapshot.alloc_source_declaration(project_id, n, s, origins));
    let value_syntax = mat
        .value_syntax
        .map(|v| snapshot.alloc_source_syntax(project_id, v, origins));
    let via_call = mat
        .via_call
        .map(|c| snapshot.alloc_source_call(project_id, c, origins));
    let enclosing_function = mat
        .enclosing_function
        .map(|f| snapshot.alloc_source_syntax(project_id, f, origins));
    let enclosing_block = mat
        .enclosing_block
        .map(|b| snapshot.alloc_source_syntax(project_id, b, origins));
    let cfg_scope = mat
        .cfg_scope
        .map(|s| snapshot.alloc_source_syntax(project_id, s, origins));
    let guards = mat
        .guards
        .into_iter()
        .map(|g| GuardConditionPayload {
            branch_syntax: snapshot.alloc_source_syntax(
                project_id,
                g.branch_syntax.unwrap_or(syn_node),
                origins,
            ),
            condition: snapshot.alloc_source_syntax(
                project_id,
                g.condition.unwrap_or(syn_node),
                origins,
            ),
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
    snapshot: &mut SnapshotState,
    project_id: &str,
    origins: &[String],
    fallback_node: BoundaryNode,
    cb: MaterializedCallback,
) -> CallbackInvocationPayload {
    let call_node = cb.call.unwrap_or(fallback_node);
    let outer_node = cb.outer_call.unwrap_or(call_node);
    let syn_node = cb.syntax.unwrap_or(call_node);
    let arg_node = cb.callback_argument.unwrap_or(call_node);
    CallbackInvocationPayload {
        kind: cb.kind,
        call: snapshot.alloc_source_call(project_id, call_node, origins),
        outer_call: snapshot.alloc_source_call(project_id, outer_node, origins),
        syntax: snapshot.alloc_source_syntax(project_id, syn_node, origins),
        callback_argument: snapshot.alloc_source_syntax(project_id, arg_node, origins),
        parameter_index: cb.parameter_index,
        target_declaration: cb
            .target_declaration
            .map(|(n, s)| snapshot.alloc_source_declaration(project_id, n, s, origins)),
        helper_declaration: cb
            .helper_declaration
            .map(|(n, s)| snapshot.alloc_source_declaration(project_id, n, s, origins)),
        resolved_targets: cb
            .resolved_targets
            .into_iter()
            .map(|(n, s)| snapshot.alloc_source_declaration(project_id, n, s, origins))
            .collect(),
        enclosing_function: cb
            .enclosing_function
            .map(|f| snapshot.alloc_source_syntax(project_id, f, origins)),
        enclosing_block: cb
            .enclosing_block
            .map(|b| snapshot.alloc_source_syntax(project_id, b, origins)),
        cfg_scope: cb
            .cfg_scope
            .map(|s| snapshot.alloc_source_syntax(project_id, s, origins)),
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

type CallEffectsBatchMaterialized = (
    Vec<(BoundaryNode, MaterializedCallEffects, String)>,
    Option<tssae_common::SummaryConflictError>,
);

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

            let (materialized, conflict_opt): CallEffectsBatchMaterialized = {
                let env = SnapshotIrEnv::from_snapshot(
                    snapshot,
                    owner_id,
                    program,
                    &workspace_programs,
                    checker,
                );
                if let Some(g) = cached_graph.as_deref()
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
                    cached_graph.as_deref(),
                    cached_field_index.as_deref(),
                );
                let stats = env.summary_stats.get();
                observer.record_summary_lookup_stats(&stats);

                let mat_rows = target_inputs
                    .into_iter()
                    .zip(batch.results)
                    .zip(callee_locations)
                    .map(|(((handle_id, fallback_node, _), outcome), callee)| {
                        let mat = match outcome {
                            CallEffectsOutcome::Complete {
                                field_reads,
                                field_writes,
                                effects,
                                callback_invocations,
                                calls,
                                evidence,
                            } => MaterializedCallEffects::Complete {
                                target: handle_id,
                                reads: field_reads
                                    .into_iter()
                                    .map(|e| materialize_field_effect(&env, e))
                                    .collect(),
                                writes: field_writes
                                    .into_iter()
                                    .map(|e| materialize_field_effect(&env, e))
                                    .collect(),
                                effects: effects
                                    .into_iter()
                                    .map(|e| materialize_field_effect(&env, e))
                                    .collect(),
                                callbacks: callback_invocations
                                    .into_iter()
                                    .map(|c| materialize_callback(&env, c))
                                    .collect(),
                                calls: calls
                                    .into_iter()
                                    .filter_map(|s| env.semantic.node_for_syntax(s))
                                    .collect(),
                                evidence,
                            },
                            CallEffectsOutcome::Incomplete {
                                field_reads,
                                field_writes,
                                effects,
                                callback_invocations,
                                calls,
                                evidence,
                                gaps,
                            } => MaterializedCallEffects::Incomplete {
                                target: handle_id,
                                reads: field_reads
                                    .into_iter()
                                    .map(|e| materialize_field_effect(&env, e))
                                    .collect(),
                                writes: field_writes
                                    .into_iter()
                                    .map(|e| materialize_field_effect(&env, e))
                                    .collect(),
                                effects: effects
                                    .into_iter()
                                    .map(|e| materialize_field_effect(&env, e))
                                    .collect(),
                                callbacks: callback_invocations
                                    .into_iter()
                                    .map(|c| materialize_callback(&env, c))
                                    .collect(),
                                calls: calls
                                    .into_iter()
                                    .filter_map(|s| env.semantic.node_for_syntax(s))
                                    .collect(),
                                evidence,
                                gaps,
                            },
                        };
                        (fallback_node, mat, callee)
                    })
                    .collect();

                drop(env);
                (mat_rows, batch.conflict)
            };

            if let Some(conflict) = conflict_opt {
                return Err(conflict_rpc_err(&conflict));
            }

            Ok(materialized)
        },
    )?;
    let mut rows = Vec::with_capacity(targets.len());
    for (id, group) in targets.iter().zip(candidates) {
        let origins = &snapshot.handles[id].source_projects.clone();
        let (node, _) = resolve_target_node_and_symbol(snapshot, project_id, id)?;
        let disagreement = crate::source_projects::disagreement(
            &snapshot.cwd,
            origins,
            Some(node),
            "call behavior",
            &group,
            |(_, outcome, callee)| {
                let (reads, writes, effects, callbacks, calls, evidence, gaps) = match outcome {
                    MaterializedCallEffects::Complete {
                        reads,
                        writes,
                        effects,
                        callbacks,
                        calls,
                        evidence,
                        ..
                    } => (reads, writes, effects, callbacks, calls, evidence, &[][..]),
                    MaterializedCallEffects::Incomplete {
                        reads,
                        writes,
                        effects,
                        callbacks,
                        calls,
                        evidence,
                        gaps,
                        ..
                    } => (
                        reads,
                        writes,
                        effects,
                        callbacks,
                        calls,
                        evidence,
                        gaps.as_slice(),
                    ),
                };
                let fields: Vec<_> = reads
                    .iter()
                    .chain(writes)
                    .chain(effects)
                    .map(|f| (&f.kind, &f.property_name, &f.location))
                    .collect();
                let callbacks: Vec<_> = callbacks.iter().map(|c| &c.location).collect();
                let calls: Vec<_> = calls
                    .iter()
                    .map(|n| n.relative_location(&snapshot.cwd))
                    .collect();
                format!("{callee}: {fields:?}, {callbacks:?}, {calls:?}, {evidence:?}, {gaps:?}")
            },
        );
        if let Some(mut gap) = disagreement {
            let details = origins
                .iter()
                .zip(&group)
                .map(|(origin, (_, _, callee))| {
                    format!(
                        "{} resolves to {callee}",
                        tssae_tsrs_boundary::relative_to_cwd(&snapshot.cwd, origin)
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            gap.message =
                format!("Projects disagree on the call target or its effects: {details}.");
            rows.push(CallEffectsRow::Incomplete {
                target: id.clone(),
                field_reads: vec![],
                field_writes: vec![],
                effects: vec![],
                callback_invocations: vec![],
                calls: vec![],
                evidence: vec![],
                gaps: vec![gap],
            });
            continue;
        }
        let (fallback_node, mat, _) = group.into_iter().next().expect("source project");
        match mat {
            MaterializedCallEffects::Complete {
                target,
                reads,
                writes,
                effects,
                callbacks,
                calls,
                evidence,
            } => {
                rows.push(CallEffectsRow::Complete {
                    target,
                    field_reads: reads
                        .into_iter()
                        .map(|e| {
                            alloc_field_effect_payload(
                                snapshot,
                                project_id,
                                origins,
                                fallback_node,
                                e,
                            )
                        })
                        .collect(),
                    field_writes: writes
                        .into_iter()
                        .map(|e| {
                            alloc_field_effect_payload(
                                snapshot,
                                project_id,
                                origins,
                                fallback_node,
                                e,
                            )
                        })
                        .collect(),
                    effects: effects
                        .into_iter()
                        .map(|e| {
                            alloc_field_effect_payload(
                                snapshot,
                                project_id,
                                origins,
                                fallback_node,
                                e,
                            )
                        })
                        .collect(),
                    callback_invocations: callbacks
                        .into_iter()
                        .map(|c| {
                            alloc_callback_payload(snapshot, project_id, origins, fallback_node, c)
                        })
                        .collect(),
                    calls: calls
                        .into_iter()
                        .map(|c| snapshot.alloc_source_call(project_id, c, origins))
                        .collect(),
                    evidence,
                });
            }
            MaterializedCallEffects::Incomplete {
                target,
                reads,
                writes,
                effects,
                callbacks,
                calls,
                evidence,
                gaps,
            } => {
                rows.push(CallEffectsRow::Incomplete {
                    target,
                    field_reads: reads
                        .into_iter()
                        .map(|e| {
                            alloc_field_effect_payload(
                                snapshot,
                                project_id,
                                origins,
                                fallback_node,
                                e,
                            )
                        })
                        .collect(),
                    field_writes: writes
                        .into_iter()
                        .map(|e| {
                            alloc_field_effect_payload(
                                snapshot,
                                project_id,
                                origins,
                                fallback_node,
                                e,
                            )
                        })
                        .collect(),
                    effects: effects
                        .into_iter()
                        .map(|e| {
                            alloc_field_effect_payload(
                                snapshot,
                                project_id,
                                origins,
                                fallback_node,
                                e,
                            )
                        })
                        .collect(),
                    callback_invocations: callbacks
                        .into_iter()
                        .map(|c| {
                            alloc_callback_payload(snapshot, project_id, origins, fallback_node, c)
                        })
                        .collect(),
                    calls: calls
                        .into_iter()
                        .map(|c| snapshot.alloc_source_call(project_id, c, origins))
                        .collect(),
                    evidence,
                    gaps,
                });
            }
        }
    }

    Ok(rows)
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
    let mut pending = vec![std::collections::BTreeMap::new()];
    let mut interpretations = Vec::new();
    while let Some(choices) = pending.pop() {
        let (materialized, conflict_opt, alternatives): CleanupBatchMaterialized = {
            let mut env = SnapshotIrEnv::from_snapshot(
                snapshot,
                project_id,
                program,
                &workspace_programs,
                checker,
            );

            env.set_source_choices(&choices);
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

            let mut alternatives = env.semantic.take_source_alternatives();
            if !alternatives.is_empty() {
                let visited_files: FxHashSet<_> = batch
                    .results
                    .iter()
                    .flat_map(|row| &row.visited_files)
                    .copied()
                    .collect();
                let registry = registry.read().expect("file ID registry");
                alternatives.retain(|name, owners| {
                    let rel = tssae_tsrs_boundary::relative_to_cwd(&cwd, name);
                    owners
                        .iter()
                        .filter_map(|owner| registry.get(owner, &rel))
                        .any(|file| visited_files.contains(&file))
                });
            }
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
