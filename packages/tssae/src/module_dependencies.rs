use std::sync::Arc;

use rustc_hash::FxHashMap;
use serde::Serialize;
use tssae_common::{DiagnosticLocation, EvidenceItem};
use tssae_tsrs_boundary::module_dependencies::{
    BoundaryModuleDependencies, ModuleDependencyKind, ModuleDependencyResolution,
    ModuleTargetResolver,
};
use tssae_tsrs_boundary::{
    BoundaryChecker, BoundaryProgram, BoundarySourceFile, OpenedProjectsSnapshot,
};

use crate::serve::SnapshotState;

pub type ModuleDependenciesCache = FxHashMap<String, FxHashMap<String, CachedModuleDependencyFile>>;

pub struct CachedModuleDependencyFile {
    source_file: BoundarySourceFile,
    dependencies: BoundaryModuleDependencies,
    needs_refresh: bool,
    refresh_paths: bool,
}

pub fn inherit_module_dependencies_cache(
    old: SnapshotState,
    updated: &OpenedProjectsSnapshot,
    changed: &[String],
    topology_changed: bool,
) -> ModuleDependenciesCache {
    if old.module_dependencies_cache.is_empty() {
        return old.module_dependencies_cache;
    }
    let old_programs = old.workspace_programs();
    // File additions, removals, configuration, and metadata can change lookup
    // results even when the importing file's AST survives the update.
    let refresh_paths = topology_changed
        || old.entry_specs != updated.entry_specs
        || changed.iter().any(|file| {
            !old_programs
                .iter()
                .any(|program| program.has_editable_module_source(&old.cwd, file))
        })
        || old.project_ids.len() != updated.project_ids.len()
        || updated.project_ids.iter().any(|(id, new)| {
            let old_program = old
                .project_ids
                .get(id)
                .and_then(|old_id| old.snapshot_data.get_program(old_id).ok());
            let new_program = updated.snapshot_data.get_program(new).ok();
            !old_program
                .zip(new_program)
                .is_some_and(|(old, new)| old.has_same_module_resolution_layout(new))
        });

    let mut cache = old.module_dependencies_cache;
    cache.retain(|project_id, files| {
        let Some(program) = updated
            .project_ids
            .get(project_id)
            .and_then(|project| updated.snapshot_data.get_program(project).ok())
        else {
            return false;
        };
        files.retain(|file, cached| {
            cached.needs_refresh = true;
            // An entry may be carried through multiple updates before it is queried.
            cached.refresh_paths |= refresh_paths;
            program.module_dependency_file(&old.cwd, file) == Some(cached.source_file)
        });
        !files.is_empty()
    });
    cache
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ModuleDependencyBindingRow {
    imported_name: Option<String>,
    local_name: String,
    is_type_only: bool,
    syntax: String,
    location: DiagnosticLocation,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModuleDependencyRow {
    file: String,
    kind: ModuleDependencyKind,
    specifier: Option<String>,
    is_type_only: bool,
    location: DiagnosticLocation,
    specifier_location: Option<DiagnosticLocation>,
    syntax: Option<String>,
    bindings: Vec<ModuleDependencyBindingRow>,
    #[serde(flatten)]
    resolution: ModuleDependencyResolution,
    evidence: Vec<EvidenceItem>,
}

pub fn run_module_dependencies(
    snapshot: &mut SnapshotState,
    project_id: &str,
    program: BoundaryProgram,
    checker: &mut BoundaryChecker<'_>,
    files: Option<&[String]>,
    kinds: Option<&[ModuleDependencyKind]>,
) -> (Vec<ModuleDependencyRow>, bool) {
    if files.is_some_and(<[_]>::is_empty) || kinds.is_some_and(<[_]>::is_empty) {
        return (Vec::new(), true);
    }

    let cwd = snapshot.cwd.clone();
    let workspace_programs = snapshot.workspace_programs();
    let sourcemaps = snapshot.sourcemap_cache.clone();
    let resolver = ModuleTargetResolver::new(&cwd, program, &workspace_programs, &sourcemaps);
    let mut rows = Vec::new();
    let mut reused = true;
    for (file, source_file) in program.module_dependency_files(&snapshot.cwd, files) {
        let cached = snapshot
            .module_dependencies_cache
            .entry(project_id.to_owned())
            .or_default()
            .entry(file.clone())
            .or_insert_with(|| {
                reused = false;
                CachedModuleDependencyFile {
                    source_file,
                    dependencies: resolver.collect_module_dependencies(checker, &file, source_file),
                    needs_refresh: false,
                    refresh_paths: false,
                }
            });
        if cached.needs_refresh {
            if resolver.refresh_module_dependencies(
                checker,
                &file,
                source_file,
                &mut cached.dependencies,
                cached.refresh_paths,
            ) {
                reused = false;
            }
            cached.needs_refresh = false;
            cached.refresh_paths = false;
        }
        let dependencies = Arc::clone(&cached.dependencies.rows);
        for dep in dependencies
            .iter()
            .filter(|dep| kinds.is_none_or(|kinds| kinds.contains(&dep.kind)))
        {
            rows.push(ModuleDependencyRow {
                file: file.clone(),
                kind: dep.kind,
                specifier: dep.specifier.clone(),
                is_type_only: dep.is_type_only,
                location: dep.location.clone(),
                specifier_location: dep.specifier_location.clone(),
                syntax: dep
                    .syntax
                    .map(|node| snapshot.alloc_syntax(project_id, node)),
                bindings: dep
                    .bindings
                    .iter()
                    .map(|binding| ModuleDependencyBindingRow {
                        imported_name: binding.imported_name.clone(),
                        local_name: binding.local_name.clone(),
                        is_type_only: binding.is_type_only,
                        syntax: snapshot.alloc_syntax(project_id, binding.syntax),
                        location: binding.location.clone(),
                    })
                    .collect(),
                resolution: dep.resolution.clone(),
                evidence: dep.evidence.clone(),
            });
        }
    }
    (rows, reused)
}
