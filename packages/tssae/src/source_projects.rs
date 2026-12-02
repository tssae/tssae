use crate::serve::{RpcErr, SnapshotState};
use tssae_common::GapItem;
use tssae_tsrs_boundary::{BoundaryChecker, BoundaryNode, BoundaryProgram};
pub fn with_source_checker<T>(
    snapshot: &SnapshotState,
    program: BoundaryProgram,
    checker: &mut BoundaryChecker<'_>,
    origin: Option<&String>,
    query: impl FnOnce(BoundaryProgram, &mut BoundaryChecker<'_>) -> T,
) -> Result<T, RpcErr> {
    let Some(origin) = origin.filter(|id| id.as_str() != program.config_name()) else {
        return Ok(query(program, checker));
    };
    let owner = source_program(snapshot, origin)?;
    Ok(owner.with_type_checker(|c| query(owner, c)))
}

/// Run a projection with each possible source checker, keeping the SDK caller's snapshot.
pub fn source_results<T>(
    snapshot: &SnapshotState,
    program: BoundaryProgram,
    checker: &mut BoundaryChecker<'_>,
    origins: &[String],
    mut query: impl FnMut(BoundaryProgram, &mut BoundaryChecker<'_>) -> Result<T, RpcErr>,
) -> Result<Vec<T>, RpcErr> {
    if origins.is_empty() {
        return Ok(vec![query(program, checker)?]);
    }
    origins
        .iter()
        .map(|origin| with_source_checker(snapshot, program, checker, Some(origin), &mut query)?)
        .collect()
}

pub fn local_node(
    node: BoundaryNode,
    owner: BoundaryProgram,
    origins: &[String],
) -> Result<BoundaryNode, RpcErr> {
    if origins.is_empty() {
        Ok(node)
    } else {
        node.in_program(owner)
            .ok_or_else(unavailable_projection_node)
    }
}

pub fn disagreement<T>(
    cwd: &str,
    origins: &[String],
    at: Option<BoundaryNode>,
    subject: &str,
    results: &[T],
    describe: impl Fn(&T) -> String,
) -> Option<GapItem> {
    if results.len() < 2 {
        return None;
    }
    let targets: Vec<_> = results.iter().map(describe).collect();
    if targets.windows(2).all(|w| w[0] == w[1]) {
        return None;
    }
    let details = origins
        .iter()
        .zip(targets)
        .map(|(p, target)| {
            format!(
                "{} resolves to {target}",
                tssae_tsrs_boundary::relative_to_cwd(cwd, p)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    Some(GapItem::new(
        "ambiguous-project-resolution",
        format!("Projects disagree on the {subject}: {details}."),
        at.and_then(|n| n.relative_location(cwd)),
    ))
}

pub fn describe_declaration(cwd: &str, node: Option<BoundaryNode>) -> String {
    node.and_then(|n| n.relative_location(cwd)).map_or_else(
        || "unresolved".to_owned(),
        |l| {
            format!(
                "{}:{}:{}-{}:{}",
                l.file, l.line, l.column, l.end_line, l.end_column
            )
        },
    )
}

pub fn unavailable_projection_node() -> RpcErr {
    RpcErr::new(
        "STALE_REFERENCE",
        "Source node is unavailable in its originating project.".to_owned(),
    )
}

fn source_program(snapshot: &SnapshotState, origin: &str) -> Result<BoundaryProgram, RpcErr> {
    let project_id = tssae_tsrs_boundary::relative_to_cwd(&snapshot.cwd, origin);
    let id = snapshot.project_ids.get(&project_id).ok_or_else(|| {
        RpcErr::new(
            "STALE_REFERENCE",
            format!("Source project {project_id} is unavailable."),
        )
    })?;
    snapshot
        .snapshot_data
        .get_program(id)
        .map_err(|err| RpcErr::new("PROJECT_LOAD_ERROR", err))
}

type ProjectGroup = Vec<(usize, String)>;

/// Evaluate each input in its source programs while retaining request order and caller-owned handles.
pub fn source_batch<T>(
    snapshot: &mut SnapshotState,
    project_id: &str,
    program: BoundaryProgram,
    checker: &mut BoundaryChecker<'_>,
    targets: &[String],
    mut query: impl FnMut(
        &mut SnapshotState,
        &str,
        BoundaryProgram,
        &mut BoundaryChecker<'_>,
        &[String],
    ) -> Result<Vec<T>, RpcErr>,
) -> Result<Vec<Vec<T>>, RpcErr> {
    let mut groups: std::collections::BTreeMap<String, ProjectGroup> =
        std::collections::BTreeMap::new();
    for (index, id) in targets.iter().enumerate() {
        let entry = snapshot.get_entry(project_id, id)?;
        if entry.source_projects.is_empty() {
            groups
                .entry(program.config_name().to_owned())
                .or_default()
                .push((index, id.clone()));
        } else {
            for origin in &entry.source_projects {
                groups
                    .entry(origin.clone())
                    .or_default()
                    .push((index, id.clone()));
            }
        }
    }
    let mut candidates: Vec<Vec<T>> = (0..targets.len()).map(|_| Vec::new()).collect();
    for (name, group) in groups {
        let ids: Vec<_> = group.iter().map(|(_, id)| id.clone()).collect();
        let rows = if name == program.config_name() {
            query(snapshot, project_id, program, checker, &ids)?
        } else {
            let owner = source_program(snapshot, &name)?;
            let owner_id = tssae_tsrs_boundary::relative_to_cwd(&snapshot.cwd, &name);
            owner.with_type_checker(|c| query(snapshot, &owner_id, owner, c, &ids))?
        };
        for ((index, _), row) in group.into_iter().zip(rows) {
            candidates[index].push(row);
        }
    }
    Ok(candidates)
}
