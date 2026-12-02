# tssae

## 0.2.3

### Patch Changes

- Recognize visible external module declarations when resolving implementations from calls and declarations, including Node builtins with loaded type declarations.
- Resolve imports in first-party implementations using the owning project's compiler options. For shared sources, report ambiguity when the source project is unknown and projects resolve the import to different targets.

## 0.2.2

### Patch Changes

- Add an optional `documentation` field to declaration and signature projections. It returns TSDoc and JSDoc blocks with descriptions, tags, and source ranges for the selected declaration or overload.
- Accept `DeclarationRef` in `resolveDeclarations` so callers can project the exact declaration they already reference.

## 0.2.1

### Patch Changes

- Add the moduleDependencies query for single-hop module resolution and expose module-related syntax kinds.

## 0.2.0

### Minor Changes

- Migrate `tssae` to the IR-based tri-state static analysis query API, remove legacy native adapters, and broaden Node.js compatibility to `>=24.0.0`.
