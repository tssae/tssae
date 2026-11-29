import { recordSyntaxLocation, registerProvenance } from "./evidence.ts";
import type { FirstPartyResolutionSource } from "./package-impl.ts";
import {
  makeProgramRef,
  type DiagnosticLocation,
  type Evidence,
  type Gap,
  type SyntaxRef,
} from "./types.ts";

export type ModuleDependencyKind =
  | "import"
  | "export"
  | "import-equals"
  | "dynamic-import"
  | "require"
  | "import-type"
  | "module-resolve"
  | "module-augmentation"
  | "reference-path"
  | "reference-types";

export type ModuleDependencyOptions = {
  /** Relative or absolute paths matched against the project's source files. An empty list matches no files. */
  readonly files?: readonly string[];
  /** Limits the returned kinds. An empty list returns no dependencies. */
  readonly kinds?: readonly ModuleDependencyKind[];
};

export type ModuleDependencyBinding = {
  readonly importedName: string | null;
  readonly localName: string | null;
  readonly isTypeOnly: boolean;
  /** Pass to `resolveDeclarations` to follow the binding's symbol alias chain. */
  readonly syntax: SyntaxRef;
};

type ModuleDependencyResolution =
  | {
      readonly status: "resolved";
      readonly targetFile: string;
      /** Whether the target appears among the current project's source files. */
      readonly inCurrentProject: boolean;
      readonly packageName: string | null;
      readonly resolutionSource: FirstPartyResolutionSource;
      readonly declarationFile: string | null;
    }
  | {
      readonly status: "external";
      readonly packageName: string | null;
      readonly declarationFile: string | null;
    }
  | {
      readonly status: "inconclusive";
      readonly declarationFile: string | null;
      readonly gaps: readonly Gap[];
    };

type ModuleDependencySite = {
  readonly file: string;
  readonly kind: ModuleDependencyKind;
  /** The literal specifier value, or `null` when it cannot be read statically. */
  readonly specifier: string | null;
  readonly isTypeOnly: boolean;
  /** The entire statement, expression, or directive. */
  readonly location: DiagnosticLocation;
  readonly specifierLocation: DiagnosticLocation | null;
  readonly evidence: readonly Evidence[];
};

/** A module reference with its immediate target and optional symbol bindings. */
export type ModuleDependency = ModuleDependencySite &
  ModuleDependencyResolution & {
    readonly syntax: SyntaxRef | null;
    readonly bindings: readonly ModuleDependencyBinding[];
  };

type EngineModuleDependency = ModuleDependencySite &
  ModuleDependencyResolution & {
    readonly syntax: string | null;
    readonly bindings: readonly (Omit<ModuleDependencyBinding, "syntax"> & {
      readonly syntax: string;
      readonly location: DiagnosticLocation;
    })[];
  };

export type EngineModuleDependenciesResult = {
  readonly results: readonly {
    readonly items: readonly EngineModuleDependency[];
    readonly reused: boolean;
  }[];
};

export function toModuleDependency(
  raw: EngineModuleDependency,
  sessionToken: symbol,
  projectId: string,
  snapshotId: number,
  syntaxLocations: WeakMap<SyntaxRef, DiagnosticLocation>,
): ModuleDependency {
  const makeRef = (handle: string, location: DiagnosticLocation): SyntaxRef => {
    const ref = makeProgramRef(
      "syntax",
      sessionToken,
      projectId,
      snapshotId,
      handle,
    );
    recordSyntaxLocation(ref, location);
    syntaxLocations.set(ref, location);
    return ref;
  };
  const item: ModuleDependency = {
    ...raw,
    syntax: raw.syntax === null ? null : makeRef(raw.syntax, raw.location),
    bindings: raw.bindings.map(({ syntax, location, ...binding }) => ({
      ...binding,
      syntax: makeRef(syntax, location),
    })),
  };
  return registerProvenance(item, item.evidence);
}
