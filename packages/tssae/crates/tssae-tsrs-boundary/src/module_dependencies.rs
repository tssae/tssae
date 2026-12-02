use std::{collections::BTreeSet, sync::Arc};

use serde::{Deserialize, Serialize};
use tsrs_ast::{
    Kind, Node, SourceFile, get_source_file_of_node, is_external_module_augmentation,
    is_module_with_string_literal_name, is_source_file_js, is_string_literal_like,
};
use tsrs_compiler::{CheckerHandle, Program};
use tsrs_core::{ModuleKind, P, tspath};
use tssae_common::{DiagnosticLocation, EvidenceItem, GapItem};

use crate::boundary::{BoundaryChecker, BoundaryNode, BoundaryProgram, BoundarySourceFile};
use crate::impl_resolution::{
    FirstPartyResolutionSource, SourceMapCache, is_first_party_workspace_path,
    package_name_from_manifest, project_reference_source,
};
use crate::module_dependency_candidates::{
    ReferenceDependency, RequireBinding, call_resolution_mode, extended_dependency, module_target,
    reference_dependencies, resolve_call_module, resolve_module_path, resolve_reference_dependency,
};
use crate::syntax_view::{
    is_project_source_file, node_location, relative_to_cwd, resolve_against_cwd, slice_source_text,
    span_location,
};

#[derive(Clone, Copy, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "kebab-case")]
// Keep discriminants ordered by the public kind string for source-position ties.
pub enum ModuleDependencyKind {
    DynamicImport,
    Export,
    Import,
    ImportEquals,
    ImportType,
    ModuleAugmentation,
    ModuleResolve,
    ReferencePath,
    ReferenceTypes,
    Require,
}

#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum ModuleDependencyResolution {
    Resolved {
        target_file: String,
        in_current_project: bool,
        package_name: Option<String>,
        resolution_source: FirstPartyResolutionSource,
        declaration_file: Option<String>,
    },
    External {
        package_name: Option<String>,
        declaration_file: Option<String>,
    },
    Inconclusive {
        declaration_file: Option<String>,
        gaps: Vec<GapItem>,
    },
}

#[derive(Clone)]
pub struct BoundaryModuleDependencyBinding {
    pub imported_name: Option<String>,
    pub local_name: String,
    pub is_type_only: bool,
    pub syntax: BoundaryNode,
    pub location: DiagnosticLocation,
}

#[derive(Clone)]
pub struct BoundaryModuleDependency {
    pub kind: ModuleDependencyKind,
    pub specifier: Option<String>,
    pub is_type_only: bool,
    pub location: DiagnosticLocation,
    pub specifier_location: Option<DiagnosticLocation>,
    pub syntax: Option<BoundaryNode>,
    pub bindings: Vec<BoundaryModuleDependencyBinding>,
    pub resolution: ModuleDependencyResolution,
    pub evidence: Vec<EvidenceItem>,
    source: DependencySource,
    ambient_specifier: Option<P<Node>>,
}

type DependencyTarget = (ModuleDependencyResolution, Option<EvidenceItem>);

#[derive(Clone, Copy)]
enum DependencySource {
    Ast {
        outer: P<Node>,
        specifier: Option<P<Node>>,
    },
    Reference(ReferenceDependency),
}

impl DependencySource {
    fn text(self) -> Option<&'static str> {
        match self {
            Self::Ast { specifier, .. } => specifier
                .filter(|node| is_string_literal_like(*node))
                .map(|node| node.text()),
            Self::Reference(directive) => Some(&directive.reference.get().file_name),
        }
    }

    fn locations(
        self,
        sf: P<SourceFile>,
        rel_file: &str,
    ) -> (DiagnosticLocation, Option<DiagnosticLocation>) {
        match self {
            Self::Ast { outer, specifier } => (
                node_location(sf, rel_file, outer),
                specifier.map(|specifier| node_location(sf, rel_file, specifier)),
            ),
            Self::Reference(directive) => (
                span_location(sf, rel_file, directive.start, directive.end),
                Some(span_location(
                    sf,
                    rel_file,
                    directive.reference.pos(),
                    directive.reference.end(),
                )),
            ),
        }
    }
}

struct DependencyCandidate {
    kind: ModuleDependencyKind,
    is_type_only: bool,
    source: DependencySource,
    bindings: Vec<BoundaryModuleDependencyBinding>,
}

pub struct BoundaryModuleDependencies {
    pub rows: Arc<Vec<BoundaryModuleDependency>>,
    require_bindings: Vec<RequireBinding>,
}

impl BoundaryProgram {
    #[must_use]
    pub fn has_editable_module_source(self, cwd: &str, file: &str) -> bool {
        self.0
            .get_source_file(&resolve_against_cwd(cwd, file))
            .is_some_and(|sf| !sf.is_declaration_file() && is_project_source_file(self.0, sf))
    }

    /// Reports whether an edit preserved the compiler options and the project's
    /// membership and ownership of files used to classify module targets.
    #[must_use]
    pub fn has_same_module_resolution_layout(self, other: Self) -> bool {
        if std::ptr::eq(self.0, other.0) {
            return true;
        }
        let old_files = self.0.get_source_files();
        let new_files = other.0.get_source_files();
        self.0.options().get() == other.0.options().get()
            && old_files.len() == new_files.len()
            && old_files.iter().zip(new_files).all(|(&old, &new)| {
                old.file_name() == new.file_name()
                    && is_project_source_file(self.0, old) == is_project_source_file(other.0, new)
            })
    }

    #[must_use]
    pub fn module_dependency_file(self, cwd: &str, file: &str) -> Option<BoundarySourceFile> {
        self.0
            .get_source_file(&resolve_against_cwd(cwd, file))
            .filter(|&sf| {
                is_project_source_file(self.0, sf) && relative_to_cwd(cwd, sf.file_name()) == file
            })
            .map(BoundarySourceFile)
    }

    /// Enumerates only source files owned by this compiler project.
    #[must_use]
    pub fn module_dependency_files(
        self,
        cwd: &str,
        files: Option<&[String]>,
    ) -> Vec<(String, BoundarySourceFile)> {
        if let Some(files) = files {
            let filter = files
                .iter()
                .map(|file| relative_to_cwd(cwd, &resolve_against_cwd(cwd, file)))
                .collect::<BTreeSet<_>>();
            return filter
                .into_iter()
                .filter_map(|file| self.module_dependency_file(cwd, &file).map(|sf| (file, sf)))
                .collect();
        }
        let mut matched: Vec<_> = self
            .0
            .get_source_files()
            .iter()
            .copied()
            .filter(|&sf| is_project_source_file(self.0, sf))
            .map(|sf| (relative_to_cwd(cwd, sf.file_name()), BoundarySourceFile(sf)))
            .collect();
        matched.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        matched
    }
}

/// Resolves the immediate module target using the active compiler project and workspace mappings.
pub struct ModuleTargetResolver<'a> {
    cwd: &'a str,
    program: &'static Program,
    workspace_programs: Vec<&'static Program>,
    sourcemaps: &'a SourceMapCache,
}

impl<'a> ModuleTargetResolver<'a> {
    #[must_use]
    pub fn new(
        cwd: &'a str,
        program: BoundaryProgram,
        workspace_programs: &[BoundaryProgram],
        sourcemaps: &'a SourceMapCache,
    ) -> Self {
        Self {
            cwd,
            program: program.0,
            workspace_programs: workspace_programs.iter().map(|program| program.0).collect(),
            sourcemaps,
        }
    }

    #[must_use]
    pub fn collect_module_dependencies(
        &self,
        checker: &mut BoundaryChecker<'_>,
        rel_file: &str,
        file: BoundarySourceFile,
    ) -> BoundaryModuleDependencies {
        let sf = file.0;
        let mut rows: Vec<_> = reference_dependencies(file)
            .map(|directive| {
                self.build_dependency(
                    checker,
                    rel_file,
                    file,
                    DependencyCandidate {
                        kind: directive.kind,
                        is_type_only: directive.kind == ModuleDependencyKind::ReferenceTypes,
                        source: DependencySource::Reference(directive),
                        bindings: Vec::new(),
                    },
                )
            })
            .collect();
        let include_jsdoc = is_source_file_js(sf);
        let mut pending = vec![sf.as_node()];
        let mut require_bindings = Vec::new();
        while let Some(node) = pending.pop() {
            node.for_each_child(&mut |child| {
                pending.push(child);
                false
            });
            if include_jsdoc {
                pending.extend_from_slice(node.jsdoc(Some(sf.get())));
            }
            let (kind, specifier, is_type_only, bindings) =
                if let Some((kind, specifier)) = static_dependency(node) {
                    let (is_type_only, bindings) = static_bindings(node, sf, rel_file);
                    (kind, Some(specifier), is_type_only, bindings)
                } else if let Some((kind, specifier, is_type_only)) =
                    extended_dependency(checker, file, node, &mut require_bindings)
                {
                    (kind, specifier, is_type_only, Vec::new())
                } else {
                    continue;
                };
            rows.push(self.build_dependency(
                checker,
                rel_file,
                file,
                DependencyCandidate {
                    kind,
                    is_type_only,
                    source: DependencySource::Ast {
                        outer: node,
                        specifier,
                    },
                    bindings,
                },
            ));
        }
        rows.sort_by_key(|row| (row.location.start, row.location.end, row.kind));
        // The compiler can attach the same authored JSDoc to multiple AST nodes.
        rows.dedup_by_key(|row| (row.location.start, row.location.end, row.kind));
        BoundaryModuleDependencies {
            rows: Arc::new(rows),
            require_bindings,
        }
    }

    fn build_dependency(
        &self,
        checker: &mut BoundaryChecker<'_>,
        rel_file: &str,
        file: BoundarySourceFile,
        candidate: DependencyCandidate,
    ) -> BoundaryModuleDependency {
        let DependencyCandidate {
            kind,
            is_type_only,
            source,
            bindings,
        } = candidate;
        let (location, specifier_location) = source.locations(file.0, rel_file);
        let syntax = match source {
            DependencySource::Ast { outer, .. } => Some(BoundaryNode(outer)),
            DependencySource::Reference(_) => None,
        };
        let at = specifier_location.as_ref().unwrap_or(&location);
        let ((resolution, target_evidence), ambient_specifier) =
            self.resolve_dependency_target(checker, file, kind, source, at);
        let mut evidence = vec![EvidenceItem::simple(
            "source",
            source_snippet(&slice_source_text(file.0, location.start, location.end)),
            Some(location.clone()),
        )];
        evidence.extend(target_evidence);
        BoundaryModuleDependency {
            kind,
            specifier: source.text().map(str::to_owned),
            is_type_only,
            location,
            specifier_location,
            syntax,
            bindings,
            resolution,
            evidence,
            source,
            ambient_specifier,
        }
    }

    /// Revalidates a reused AST against the new project scope and compiler resolutions.
    /// Returns whether any dependency, immediate target, or gap changed.
    #[must_use]
    pub fn refresh_module_dependencies(
        &self,
        checker: &mut BoundaryChecker<'_>,
        rel_file: &str,
        file: BoundarySourceFile,
        cached: &mut BoundaryModuleDependencies,
        refresh_paths: bool,
    ) -> bool {
        if cached
            .require_bindings
            .iter()
            .any(|binding| !binding.is_current(checker, file))
        {
            *cached = self.collect_module_dependencies(checker, rel_file, file);
            return true;
        }
        let mut changed = false;
        for index in 0..cached.rows.len() {
            let row = &cached.rows[index];
            let at = row.specifier_location.as_ref().unwrap_or(&row.location);
            let ((resolution, target), ambient_specifier) = if refresh_paths {
                self.resolve_dependency_target(checker, file, row.kind, row.source, at)
            } else if let Some(specifier) = row.ambient_specifier {
                (
                    self.resolve_ambient_dependency(checker, specifier, at),
                    Some(specifier),
                )
            } else {
                continue;
            };
            let row_changed =
                resolution != row.resolution || target.as_ref() != row.evidence.get(1);
            if row_changed || ambient_specifier != row.ambient_specifier {
                let updated = &mut Arc::make_mut(&mut cached.rows)[index];
                updated.resolution = resolution;
                updated.evidence.truncate(1);
                updated.evidence.extend(target);
                updated.ambient_specifier = ambient_specifier;
                changed |= row_changed;
            }
        }
        changed
    }

    fn resolve_dependency_target(
        &self,
        checker: &mut BoundaryChecker<'_>,
        file: BoundarySourceFile,
        kind: ModuleDependencyKind,
        source: DependencySource,
        at: &DiagnosticLocation,
    ) -> (DependencyTarget, Option<P<Node>>) {
        match self.resolve_physical_dependency(file, kind, source, at) {
            Ok(target) => (target, None),
            Err(specifier) => (
                self.resolve_ambient_dependency(checker, specifier, at),
                Some(specifier),
            ),
        }
    }

    fn resolve_physical_dependency(
        &self,
        file: BoundarySourceFile,
        kind: ModuleDependencyKind,
        source: DependencySource,
        at: &DiagnosticLocation,
    ) -> Result<DependencyTarget, P<Node>> {
        let Some(text) = source.text() else {
            return Ok((
                gap(
                    "dynamic-module-specifier",
                    "Module specifier is not a static string.".into(),
                    None,
                    at,
                ),
                None,
            ));
        };
        let program = BoundaryProgram(self.program);
        let DependencySource::Ast {
            outer,
            specifier: Some(specifier),
        } = source
        else {
            if let DependencySource::Reference(directive) = source
                && let Some((target, package_name)) =
                    resolve_reference_dependency(program, file, &directive)
            {
                return Ok(self.classify(&target, package_name, at, None));
            }
            return Ok((unresolved_module(text, at), None));
        };
        if let Some(mode) = call_resolution_mode(program, file, kind, outer, specifier) {
            if let Some((target, package_name)) = resolve_call_module(
                program,
                file,
                text,
                mode,
                self.sourcemaps.filesystem(self.program),
            ) {
                return Ok(self.classify(&target, package_name, at, Some((file, text, mode))));
            }
        } else if let Some(resolved) = self
            .program
            .get_resolved_module_from_module_specifier(file.0, specifier)
            .filter(|resolved| resolved.is_resolved())
        {
            let (target, package_name) = module_target(&resolved);
            let mode = self.program.get_mode_for_usage_location(file.0, specifier);
            return Ok(self.classify(&target, package_name, at, Some((file, text, mode))));
        }
        Err(specifier)
    }

    fn resolve_ambient_dependency(
        &self,
        checker: &mut BoundaryChecker<'_>,
        specifier: P<Node>,
        at: &DiagnosticLocation,
    ) -> DependencyTarget {
        if let Some((declaration, sf)) = ambient_module_declaration(checker.0, specifier) {
            let file_name = sf.file_name();
            let declaration_file = relative_to_cwd(self.cwd, file_name);
            let (resolution, mut evidence) = if !sf.is_declaration_file()
                && !self.program.is_source_file_default_library(sf.path())
                && is_first_party_workspace_path(self.cwd, file_name)
            {
                // A script can declare a virtual module without implementing it.
                missing_first_party_source(&declaration_file, at)
            } else {
                self.classify(file_name, None, at, None)
            };
            if !matches!(&resolution, ModuleDependencyResolution::Resolved { .. })
                && let Some(evidence) = &mut evidence
            {
                evidence.at = Some(node_location(sf, &declaration_file, declaration));
            }
            return (resolution, evidence);
        }
        (unresolved_module(specifier.text(), at), None)
    }

    fn classify(
        &self,
        file_name: &str,
        package_name: Option<String>,
        at: &DiagnosticLocation,
        import: Option<(BoundarySourceFile, &str, ModuleKind)>,
    ) -> (ModuleDependencyResolution, Option<EvidenceItem>) {
        let sf = self.program.get_source_file(file_name);
        let is_default_library =
            sf.is_some_and(|sf| self.program.is_source_file_default_library(sf.path()));
        let is_declaration = tspath::is_declaration_file_name(file_name);
        let target_file = relative_to_cwd(self.cwd, file_name);
        if is_default_library || !is_first_party_workspace_path(self.cwd, file_name) {
            let package_name = package_name.or_else(|| {
                (!is_default_library)
                    .then(|| package_name_from_manifest(self.program, file_name))
                    .flatten()
            });
            let declaration_file = is_declaration.then(|| target_file.clone());
            return (
                ModuleDependencyResolution::External {
                    package_name,
                    declaration_file,
                },
                Some(target_evidence("External module", &target_file)),
            );
        }
        if !is_declaration {
            let in_current_project = sf.is_some_and(|sf| is_project_source_file(self.program, sf));
            let resolution_source =
                if sf.is_some_and(|sf| self.program.is_source_from_project_reference(sf.path())) {
                    FirstPartyResolutionSource::ProjectReference
                } else if !in_current_project
                    && import.is_some_and(|(file, specifier, mode)| {
                        self.uses_custom_conditions(file, specifier, mode, file_name)
                    })
                {
                    FirstPartyResolutionSource::CustomConditions
                } else {
                    FirstPartyResolutionSource::CurrentProject
                };
            let package_name = package_name.or_else(|| {
                (!in_current_project)
                    .then(|| package_name_from_manifest(self.program, file_name))
                    .flatten()
            });
            return self.resolved(file_name, package_name, resolution_source, None);
        }

        let package_name =
            package_name.or_else(|| package_name_from_manifest(self.program, file_name));
        if let Some((_, source)) =
            project_reference_source(self.cwd, self.program, &self.workspace_programs, file_name)
        {
            return self.resolved(
                source.file_name(),
                package_name,
                FirstPartyResolutionSource::ProjectReference,
                Some(target_file),
            );
        }
        if let Some(source) = self.declaration_map_entry(file_name) {
            return self.resolved(
                &source,
                package_name,
                FirstPartyResolutionSource::DeclarationMap,
                Some(target_file),
            );
        }
        missing_first_party_source(&target_file, at)
    }

    fn uses_custom_conditions(
        &self,
        file: BoundarySourceFile,
        specifier: &str,
        mode: ModuleKind,
        target: &str,
    ) -> bool {
        if tspath::is_external_module_name_relative(specifier)
            || self
                .program
                .options()
                .custom_conditions
                .as_deref()
                .is_none_or(<[_]>::is_empty)
        {
            return false;
        }
        // Several conditions can lead to the same file. Read the branch selected
        // by the compiler's resolver for this mode and verify its target.
        resolve_module_path(
            BoundaryProgram(self.program),
            file,
            specifier,
            mode,
            self.sourcemaps.filesystem(self.program),
            true,
        )
        .is_some_and(|result| result.used_custom_conditions && result.target.0 == target)
    }

    fn declaration_map_entry(&self, file_name: &str) -> Option<String> {
        let source = self.sourcemaps.declaration_entry_source(
            self.program,
            &self.workspace_programs,
            file_name,
        )?;
        (!tspath::is_declaration_file_name(&source)
            && is_first_party_workspace_path(self.cwd, &source)
            && self
                .sourcemaps
                .filesystem(self.program)
                .file_exists(&source))
        .then_some(source)
    }

    fn resolved(
        &self,
        file_name: &str,
        package_name: Option<String>,
        resolution_source: FirstPartyResolutionSource,
        declaration_file: Option<String>,
    ) -> (ModuleDependencyResolution, Option<EvidenceItem>) {
        let target_file = relative_to_cwd(self.cwd, file_name);
        let in_current_project = self
            .program
            .get_source_file(file_name)
            .is_some_and(|sf| is_project_source_file(self.program, sf));
        let evidence = target_evidence("Resolved module", &target_file);
        (
            ModuleDependencyResolution::Resolved {
                in_current_project,
                package_name,
                resolution_source,
                declaration_file,
                target_file,
            },
            Some(evidence),
        )
    }
}

/// After physical resolution fails, only a visible ambient module can supply the
/// target. A file found in the checker's default import mode or a module
/// augmentation alone does not establish an ambient module.
pub(crate) fn ambient_module_declaration(
    checker: &mut CheckerHandle,
    specifier: P<Node>,
) -> Option<(P<Node>, P<SourceFile>)> {
    checker
        .resolve_external_module_name_exported(specifier, None)?
        .declarations()
        .iter()
        .copied()
        .filter(|&node| {
            is_module_with_string_literal_name(node) && !is_external_module_augmentation(node)
        })
        .find_map(|node| get_source_file_of_node(node).map(|sf| (node, sf)))
}

fn unresolved_module(text: &str, at: &DiagnosticLocation) -> ModuleDependencyResolution {
    gap(
        "unresolved-module",
        format!("Module specifier '{text}' could not be resolved."),
        None,
        at,
    )
}

fn missing_first_party_source(target_file: &str, at: &DiagnosticLocation) -> DependencyTarget {
    (
        gap(
            "missing-first-party-source",
            format!("No first-party source mapping was found for '{target_file}'."),
            Some(target_file.to_owned()),
            at,
        ),
        Some(target_evidence("First-party declaration", target_file)),
    )
}

fn static_dependency(node: P<Node>) -> Option<(ModuleDependencyKind, P<Node>)> {
    match node.kind() {
        Kind::ImportDeclaration => Some((
            ModuleDependencyKind::Import,
            node.as_import_declaration().module_specifier(),
        )),
        Kind::ExportDeclaration => Some((
            ModuleDependencyKind::Export,
            node.as_export_declaration().module_specifier()?,
        )),
        Kind::ImportEqualsDeclaration => {
            let reference = node.as_import_equals_declaration().module_reference();
            (reference.kind() == Kind::ExternalModuleReference).then(|| {
                (
                    ModuleDependencyKind::ImportEquals,
                    reference.as_external_module_reference().expression(),
                )
            })
        }
        _ => None,
    }
}

fn static_bindings(
    node: P<Node>,
    sf: P<SourceFile>,
    rel_file: &str,
) -> (bool, Vec<BoundaryModuleDependencyBinding>) {
    let binding = |imported_name: Option<&str>, local_name: P<Node>, is_type_only, syntax| {
        BoundaryModuleDependencyBinding {
            imported_name: imported_name.map(str::to_owned),
            local_name: local_name.text().to_owned(),
            is_type_only,
            syntax: BoundaryNode(syntax),
            location: node_location(sf, rel_file, syntax),
        }
    };

    let mut bindings = Vec::new();
    let whole_type_only = match node.kind() {
        Kind::ImportDeclaration => {
            let Some(clause) = node.as_import_declaration().import_clause() else {
                return (false, bindings);
            };
            let clause = clause.as_import_clause();
            let type_only = clause.phase_modifier() == Kind::TypeKeyword;
            if let Some(name) = clause.name() {
                bindings.push(binding(Some("default"), name, type_only, name));
            }
            if let Some(named) = clause.named_bindings() {
                if named.kind() == Kind::NamespaceImport {
                    bindings.push(binding(
                        Some("*"),
                        named.as_namespace_import().name(),
                        type_only,
                        named,
                    ));
                } else {
                    bindings.extend(named.as_named_imports().elements().nodes().iter().map(
                        |&item| {
                            let spec = item.as_import_specifier();
                            binding(
                                Some(spec.property_name().unwrap_or_else(|| spec.name()).text()),
                                spec.name(),
                                type_only || spec.is_type_only(),
                                item,
                            )
                        },
                    ));
                }
            }
            type_only
        }
        Kind::ExportDeclaration => {
            let decl = node.as_export_declaration();
            let type_only = decl.is_type_only();
            if let Some(clause) = decl.export_clause() {
                if clause.kind() == Kind::NamespaceExport {
                    bindings.push(binding(
                        Some("*"),
                        clause.as_namespace_export().name(),
                        type_only,
                        clause,
                    ));
                } else {
                    bindings.extend(clause.as_named_exports().elements().nodes().iter().map(
                        |&item| {
                            let spec = item.as_export_specifier();
                            binding(
                                Some(spec.property_name().unwrap_or_else(|| spec.name()).text()),
                                spec.name(),
                                type_only || spec.is_type_only(),
                                item,
                            )
                        },
                    ));
                }
            }
            type_only
        }
        Kind::ImportEqualsDeclaration => {
            let decl = node.as_import_equals_declaration();
            bindings.push(binding(None, decl.name(), decl.is_type_only(), node));
            decl.is_type_only()
        }
        _ => false,
    };
    (
        whole_type_only
            || (!bindings.is_empty() && bindings.iter().all(|binding| binding.is_type_only)),
        bindings,
    )
}

fn gap(
    kind: &'static str,
    message: String,
    declaration_file: Option<String>,
    at: &DiagnosticLocation,
) -> ModuleDependencyResolution {
    ModuleDependencyResolution::Inconclusive {
        declaration_file,
        gaps: vec![GapItem::new(kind, message, Some(at.clone()))],
    }
}

fn target_evidence(label: &str, target_file: &str) -> EvidenceItem {
    EvidenceItem::simple(
        "source",
        format!("{label} '{target_file}'."),
        Some(DiagnosticLocation {
            file: target_file.to_owned(),
            line: 1,
            column: 1,
            end_line: 1,
            end_column: 1,
            start: 0,
            end: 0,
        }),
    )
}

fn source_snippet(text: &str) -> String {
    let mut snippet = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((end, _)) = snippet.char_indices().nth(60) {
        snippet.truncate(end);
        snippet.push_str("...");
    }
    snippet
}
