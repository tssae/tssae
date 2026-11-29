use tsrs_ast::{
    FileReference, Kind, Node, NodeFlags, SymbolFlags, get_source_file_of_node, is_external_module,
    is_import_meta, skip_parentheses,
};
use tsrs_core::{ModuleKind, P, Tristate, arena::Region};
use tsrs_diagnostics::RESOLVED_UNDER_CONDITION_0;
use tsrs_module::{
    ResolutionHost, ResolverOptions, get_conditions, is_applicable_versioned_types_key,
    new_resolver,
};
use tsrs_vfs::FS;

use crate::boundary::{BoundaryChecker, BoundaryProgram, BoundarySourceFile};
use crate::module_dependencies::ModuleDependencyKind;

pub struct RequireBinding {
    identifier: P<Node>,
    unshadowed: bool,
}

impl RequireBinding {
    pub fn is_current(&self, checker: &mut BoundaryChecker<'_>, sf: BoundarySourceFile) -> bool {
        self.unshadowed == is_unshadowed_require(checker, sf, self.identifier)
    }
}

pub fn extended_dependency(
    checker: &mut BoundaryChecker<'_>,
    sf: BoundarySourceFile,
    node: P<Node>,
    require_bindings: &mut Vec<RequireBinding>,
) -> Option<(ModuleDependencyKind, Option<P<Node>>, bool)> {
    match node.kind() {
        Kind::CallExpression => Some((
            call_dependency_kind(checker, sf, node, require_bindings)?,
            node.arguments().first().copied(),
            false,
        )),
        Kind::ImportType => {
            let argument = node.as_import_type_node().argument();
            let specifier = if argument.kind() == Kind::LiteralType {
                argument.as_literal_type_node().literal()
            } else {
                argument
            };
            Some((ModuleDependencyKind::ImportType, Some(specifier), true))
        }
        Kind::ModuleDeclaration
            if is_external_module(sf.0) && node.parent() == Some(sf.0.as_node()) =>
        {
            let name = node.as_module_declaration().name();
            (name.kind() == Kind::StringLiteral).then_some((
                ModuleDependencyKind::ModuleAugmentation,
                Some(name),
                true,
            ))
        }
        _ => None,
    }
}

fn call_dependency_kind(
    checker: &mut BoundaryChecker<'_>,
    sf: BoundarySourceFile,
    node: P<Node>,
    require_bindings: &mut Vec<RequireBinding>,
) -> Option<ModuleDependencyKind> {
    let callee = skip_parentheses(node.as_call_expression().expression());
    let kind = match callee.kind() {
        Kind::ImportKeyword => ModuleDependencyKind::DynamicImport,
        Kind::Identifier if record_require_binding(checker, sf, callee, require_bindings) => {
            ModuleDependencyKind::Require
        }
        Kind::PropertyAccessExpression => {
            let property = callee.as_property_access_expression();
            if property.name().text() != "resolve" {
                return None;
            }
            let receiver = skip_parentheses(property.expression());
            if !is_import_meta(receiver)
                && !record_require_binding(checker, sf, receiver, require_bindings)
            {
                return None;
            }
            ModuleDependencyKind::ModuleResolve
        }
        _ => return None,
    };
    Some(kind)
}

fn record_require_binding(
    checker: &mut BoundaryChecker<'_>,
    sf: BoundarySourceFile,
    node: P<Node>,
    bindings: &mut Vec<RequireBinding>,
) -> bool {
    if node.kind() != Kind::Identifier || node.text() != "require" {
        return false;
    }
    let unshadowed = is_unshadowed_require(checker, sf, node);
    // A shadowed call must remain tracked so a later snapshot can expose it.
    bindings.push(RequireBinding {
        identifier: node,
        unshadowed,
    });
    unshadowed
}

fn is_unshadowed_require(
    checker: &mut BoundaryChecker<'_>,
    sf: BoundarySourceFile,
    node: P<Node>,
) -> bool {
    checker
        .0
        .resolve_name_exported("require", node, SymbolFlags::Value, false)
        .is_none_or(|symbol| {
            // Node's intrinsic or ambient global declaration is a loader. A
            // value declaration in the source file or a runtime global shadows it.
            !symbol.declarations().iter().copied().any(|decl| {
                get_source_file_of_node(decl) == Some(sf.0)
                    || !decl.flags().intersects(NodeFlags::Ambient)
            })
        })
}

struct CompilerResolutionHost<'a> {
    fs: &'a dyn FS,
    current_directory: &'a str,
}

impl ResolutionHost for CompilerResolutionHost<'_> {
    fn fs(&self) -> &dyn FS {
        self.fs
    }

    fn get_current_directory(&self) -> &str {
        self.current_directory
    }
}

pub fn call_resolution_mode(
    program: BoundaryProgram,
    sf: BoundarySourceFile,
    kind: ModuleDependencyKind,
    outer: P<Node>,
    specifier: P<Node>,
) -> Option<ModuleKind> {
    Some(match kind {
        ModuleDependencyKind::DynamicImport => {
            program.0.get_mode_for_usage_location(sf.0, specifier)
        }
        ModuleDependencyKind::Require => ModuleKind::COMMON_JS,
        ModuleDependencyKind::ModuleResolve => {
            let callee = skip_parentheses(outer.as_call_expression().expression());
            let receiver = skip_parentheses(callee.as_property_access_expression().expression());
            if is_import_meta(receiver) {
                ModuleKind::ES_NEXT
            } else {
                ModuleKind::COMMON_JS
            }
        }
        _ => return None,
    })
}

/// Resolves a call using its import or require mode, reusing the Program's lookup when available.
pub fn resolve_call_module(
    program: BoundaryProgram,
    sf: BoundarySourceFile,
    specifier: &str,
    mode: ModuleKind,
    fs: &dyn FS,
) -> Option<(String, Option<String>)> {
    if let Some(target) = program
        .0
        .get_resolved_module(sf.0, specifier, mode)
        .filter(|target| target.is_resolved())
    {
        return Some(module_target(&target));
    }
    resolve_module_path(program, sf, specifier, mode, fs, false).map(|result| result.target)
}

pub struct ModulePathResolution {
    pub target: (String, Option<String>),
    pub used_custom_conditions: bool,
}

pub fn resolve_module_path(
    program: BoundaryProgram,
    sf: BoundarySourceFile,
    specifier: &str,
    mode: ModuleKind,
    fs: &dyn FS,
    trace_conditions: bool,
) -> Option<ModulePathResolution> {
    let host = CompilerResolutionHost {
        fs,
        current_directory: program.0.host().get_current_directory(),
    };
    // This resolver owns its caches and returns only owned path and package names.
    let arena = Region::new_scratch(0);
    let _scope = arena.enter();
    let options = if trace_conditions {
        let mut options = program.0.options().get().clone();
        options.trace_resolution = Tristate::True;
        P::new(options)
    } else {
        program.0.options()
    };
    let resolver = new_resolver(ResolverOptions::new(&host, options));
    let (target, trace) = resolver
        .resolve_module_name(specifier, sf.0.file_name(), mode, None)
        .ok()?;
    let used_custom_conditions = trace_conditions
        && options.custom_conditions.as_ref().is_some_and(|custom| {
            let mut standard_options = options.get().clone();
            standard_options.custom_conditions = None;
            let standard = get_conditions(&standard_options, mode);
            let versioned_types = standard.iter().any(|condition| condition == "types");
            trace.iter().any(|event| {
                std::ptr::eq(event.message, &raw const RESOLVED_UNDER_CONDITION_0)
                    && event.args.first().is_some_and(|condition| {
                        custom.contains(condition)
                            && condition != "default"
                            && !standard.contains(condition)
                            && !(versioned_types && is_applicable_versioned_types_key(condition))
                    })
            })
        });
    target.is_resolved().then(|| ModulePathResolution {
        target: module_target(&target),
        used_custom_conditions,
    })
}

pub fn module_target(target: &tsrs_module::ResolvedModule) -> (String, Option<String>) {
    let package = target.package_id.name;
    (
        target.resolved_file_name.to_owned(),
        (!package.is_empty()).then(|| package.to_owned()),
    )
}

#[derive(Clone, Copy)]
pub struct ReferenceDependency {
    pub kind: ModuleDependencyKind,
    pub reference: P<FileReference>,
    pub start: u32,
    pub end: u32,
}

pub fn reference_dependencies(sf: BoundarySourceFile) -> impl Iterator<Item = ReferenceDependency> {
    [
        (
            ModuleDependencyKind::ReferencePath,
            "path",
            sf.0.referenced_files(),
        ),
        (
            ModuleDependencyKind::ReferenceTypes,
            "types",
            sf.0.type_reference_directives(),
        ),
    ]
    .into_iter()
    .flat_map(move |(kind, key, references)| {
        references.iter().copied().filter_map(move |reference| {
            // FileReference retains the specifier range. Match it to the
            // compiler's pragma to recover the full directive location.
            let pragma = sf.0.pragmas().iter().find(|pragma| {
                pragma.name == "reference"
                    && pragma
                        .args
                        .get(key)
                        .is_some_and(|argument| argument.text_range == reference.text_range)
            })?;
            Some(ReferenceDependency {
                kind,
                reference,
                start: pragma.comment_range.pos(),
                end: pragma.comment_range.end(),
            })
        })
    })
}

pub fn resolve_reference_dependency(
    program: BoundaryProgram,
    sf: BoundarySourceFile,
    dependency: &ReferenceDependency,
) -> Option<(String, Option<String>)> {
    match dependency.kind {
        ModuleDependencyKind::ReferencePath => program
            .0
            .get_source_file_from_reference(sf.0, dependency.reference)
            .map(|target| (target.file_name().to_owned(), None)),
        ModuleDependencyKind::ReferenceTypes => {
            let resolved = program
                .0
                .get_resolved_type_reference_directive_from_type_reference_directive(
                    dependency.reference,
                    sf.0,
                )
                .filter(|resolved| resolved.is_resolved())?;
            let package = resolved.package_id.name;
            Some((
                resolved.resolved_file_name.to_owned(),
                (!package.is_empty()).then(|| package.to_owned()),
            ))
        }
        _ => None,
    }
}
