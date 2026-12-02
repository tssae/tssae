use serde::Serialize;
use tssae_common::{EvidenceItem, GapItem};
use tssae_tsrs_boundary::{
    BoundaryChecker, BoundaryImplementationInput, BoundaryImplementationOutcome,
    BoundaryImplementationTarget, BoundaryProgram, BoundarySemanticFacade,
    FirstPartyResolutionSource,
};

use crate::serve::{HandlePayload, RpcErr, SnapshotState, SourceLocation};

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedImplTargetPayload {
    pub file: String,
    pub location: SourceLocation,
    pub declaration: String,
    pub export_name: Option<String>,
    pub package_name: Option<String>,
    pub resolution_source: FirstPartyResolutionSource,
    pub declaration_file: Option<String>,
}

#[derive(Serialize)]
#[serde(tag = "status")]
pub enum ImplementationResolutionRow {
    #[serde(rename = "resolved", rename_all = "camelCase")]
    Resolved {
        target: String,
        implementation: ResolvedImplTargetPayload,
        evidence: Vec<EvidenceItem>,
    },
    #[serde(rename = "external", rename_all = "camelCase")]
    External {
        target: String,
        package_name: Option<String>,
        declaration_file: Option<String>,
        evidence: Vec<EvidenceItem>,
    },
    #[serde(rename = "inconclusive", rename_all = "camelCase")]
    Inconclusive {
        target: String,
        declaration_file: Option<String>,
        gaps: Vec<GapItem>,
        evidence: Vec<EvidenceItem>,
    },
}

pub fn to_resolved_impl_payload(
    snapshot: &mut SnapshotState,
    project_id: &str,
    target: BoundaryImplementationTarget,
) -> ResolvedImplTargetPayload {
    let declaration = snapshot.alloc_source_declaration(
        project_id,
        target.declaration_node,
        target.declaration_symbol,
        &target.source_projects,
    );
    ResolvedImplTargetPayload {
        file: target.file,
        location: target.location,
        declaration,
        export_name: target.export_name,
        package_name: target.package_name,
        resolution_source: target.resolution_source,
        declaration_file: target.declaration_file,
    }
}

pub fn run_resolve_implementations(
    snapshot: &mut SnapshotState,
    project_id: &str,
    program: BoundaryProgram,
    checker: &mut BoundaryChecker<'_>,
    targets: &[String],
) -> Result<Vec<ImplementationResolutionRow>, RpcErr> {
    let mut inputs = Vec::with_capacity(targets.len());
    for handle_id in targets {
        let entry = snapshot.get_entry(project_id, handle_id)?;
        let input = match entry.payload {
            HandlePayload::Call(node) | HandlePayload::Syntax(node) => {
                BoundaryImplementationInput::Node(node)
            }
            HandlePayload::Declaration { node, symbol } => {
                BoundaryImplementationInput::Declaration(node, symbol)
            }
            _ => {
                return Err(RpcErr::new(
                    "INVALID_REFERENCE_KIND",
                    format!(
                        "Program reference {handle_id} cannot be used with resolveImplementations."
                    ),
                ));
            }
        };
        inputs.push((handle_id.clone(), input, entry.source_projects.clone()));
    }

    let cwd = snapshot.cwd.clone();
    let workspace_programs = snapshot.workspace_programs();
    let sourcemap_cache = snapshot.sourcemap_cache.clone();

    let mut outcomes = Vec::with_capacity(inputs.len());
    for (target_id, input, origins) in inputs {
        let outcome = BoundarySemanticFacade::new(&cwd, program, checker).resolve_implementation(
            input,
            &origins,
            &workspace_programs,
            &sourcemap_cache,
        );
        outcomes.push((target_id, outcome));
    }

    let mut rows = Vec::with_capacity(outcomes.len());
    for (target_id, outcome) in outcomes {
        let row = match outcome {
            BoundaryImplementationOutcome::Resolved(impl_target) => {
                let mut evidence = Vec::new();
                if let Some(ref decl_file) = impl_target.declaration_file {
                    evidence.push(EvidenceItem::simple(
                        "source",
                        format!(
                            "Mapped first-party declaration '{}' to implementation '{}'",
                            decl_file, impl_target.file
                        ),
                        Some(impl_target.location.clone()),
                    ));
                } else {
                    evidence.push(EvidenceItem::simple(
                        "source",
                        format!("Implementation is available in '{}'", impl_target.file),
                        Some(impl_target.location.clone()),
                    ));
                }
                let implementation = to_resolved_impl_payload(snapshot, project_id, impl_target);
                ImplementationResolutionRow::Resolved {
                    target: target_id,
                    implementation,
                    evidence,
                }
            }
            BoundaryImplementationOutcome::External {
                package_name,
                declaration_file,
                evidence,
            } => ImplementationResolutionRow::External {
                target: target_id,
                package_name,
                declaration_file,
                evidence,
            },
            BoundaryImplementationOutcome::Inconclusive {
                declaration_file,
                gaps,
                evidence,
            } => ImplementationResolutionRow::Inconclusive {
                target: target_id,
                declaration_file,
                gaps,
                evidence,
            },
        };
        rows.push(row);
    }

    Ok(rows)
}
