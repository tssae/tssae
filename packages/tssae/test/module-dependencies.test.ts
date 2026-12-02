import assert from "node:assert/strict";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { it } from "node:test";

import {
  linkNodeModulesPackage,
  withTempHost,
  writeSyntheticPackage,
} from "@tssae/test-hosts";
import {
  evidenceOf,
  extractBasisEvidence,
  openProject,
  type Gap,
  type ModuleDependency,
  type QueryCompletedEvent,
  type SyntaxKind,
} from "tssae";

void it("finds module syntax kinds and projects their source locations and text", async () => {
  const cwd = mkdtempSync(join(tmpdir(), "tssae-module-syntax-"));
  try {
    writeFileSync(join(cwd, "tsconfig.json"), '{"files":["entry.ts"]}');
    writeFileSync(
      join(cwd, "entry.ts"),
      [
        'export * as ns from "./dep";',
        'import dep = require("./dep");',
        'type T = import("./dep").T;',
        'declare module "./dep" {}',
        "const meta = import.meta;",
        "export as namespace Pkg;",
      ].join("\n"),
    );
    const session = await openProject({ cwd });
    try {
      const project = session.project();
      const entries = [
        ["ExportDeclaration", 'export * as ns from "./dep";', 1],
        ["NamespaceExportDeclaration", "export as namespace Pkg;", 6],
        ["ImportEqualsDeclaration", 'import dep = require("./dep");', 2],
        ["ExternalModuleReference", 'require("./dep")', 2],
        ["ImportType", 'import("./dep").T', 3],
        ["ModuleDeclaration", 'declare module "./dep" {}', 4],
        ["MetaProperty", "import.meta", 5],
      ] as const satisfies readonly (readonly [SyntaxKind, string, number])[];
      for (const [kind, text, line] of entries) {
        const nodes = await project.findSyntax({
          kinds: [kind],
          range: { file: "entry.ts", startLine: line, endLine: line },
        });
        assert.equal(nodes.length, 1, kind);
        const [node] = nodes;
        assert.ok(node);
        assert.equal(node.text, text);
        assert.equal(node.location.line, line);
        const [syntax] = await project.syntaxOf([node.ref], {
          select: { kind: true, text: true, location: true },
        });
        assert.equal(syntax?.kind, kind);
        assert.equal(syntax.text, text);
        assert.deepEqual(syntax.location, node.location);
      }
    } finally {
      await session.close();
    }
  } finally {
    rmSync(cwd, { recursive: true, force: true });
  }
});

void it("uses compiler aliases and distinguishes external declarations from unresolved specifiers", async () => {
  await withTempHost(
    {
      files: {
        "package.json": JSON.stringify({
          type: "module",
          imports: { "#entry": "./src/target.ts" },
        }),
        "tsconfig.json": JSON.stringify({
          compilerOptions: {
            module: "NodeNext",
            paths: { "@path/target": ["./src/target.ts"] },
            rootDirs: ["./src", "./generated"],
            types: ["node"],
          },
          files: ["src/entry.ts"],
        }),
        "src/entry.ts": [
          'import "@path/target";',
          'import "#entry";',
          'import "./virtual.js";',
          'import "external-types";',
          'import "node:fs";',
          'import "node:uninstalled";',
        ].join("\n"),
        "src/target.ts": "export {};",
        "generated/virtual.ts": "export {};",
      },
      setup: (host) => {
        writeSyntheticPackage(host.rootDir, "external-types", {
          packageJson: {
            name: "external-types",
            version: "1.0.0",
            types: "index.d.ts",
          },
          files: { "index.d.ts": "export interface External {}" },
        });
        writeSyntheticPackage(host.rootDir, "@types/node", {
          packageJson: {
            name: "@types/node",
            version: "1.0.0",
            types: "index.d.ts",
          },
          files: {
            "index.d.ts":
              'declare module "node:fs" { export function readFile(): void; }',
          },
        });
      },
    },
    async (host) => {
      const session = await openProject({ cwd: host.rootDir });
      try {
        const gaps: Gap[] = [];
        const project = session.project(undefined, {
          observer: { onGaps: (items) => gaps.push(...items) },
        });
        const rows = await project.moduleDependencies();
        assert.deepEqual(
          rows.map((row) =>
            row.status === "resolved"
              ? [row.status, row.targetFile, row.resolutionSource]
              : row.status === "external"
                ? [row.status, row.packageName, row.declarationFile]
                : [row.status, row.gaps[0]?.kind, row.declarationFile],
          ),
          [
            ["resolved", "src/target.ts", "current-project"],
            ["resolved", "src/target.ts", "current-project"],
            ["resolved", "generated/virtual.ts", "current-project"],
            [
              "external",
              "external-types",
              "node_modules/external-types/index.d.ts",
            ],
            ["external", "@types/node", "node_modules/@types/node/index.d.ts"],
            ["inconclusive", "unresolved-module", null],
          ],
        );
        const unresolved = rows[5];
        assert.equal(unresolved?.status, "inconclusive");
        assert.deepEqual(gaps, unresolved.gaps);
        assert.deepEqual(gaps[0]?.at, unresolved.specifierLocation);
        assert.deepEqual(
          await project.moduleDependencies({
            files: ["node_modules/external-types/index.d.ts"],
          }),
          [],
        );
      } finally {
        await session.close();
      }
    },
  );
});

void it("uses the visible ambient declaration for Node module calls", async () => {
  await withTempHost(
    {
      files: {
        "package.json": '{"type":"module"}',
        "tsconfig.json":
          '{"compilerOptions":{"module":"NodeNext","types":["node"]},"files":["entry.ts"]}',
        "entry.ts": [
          'import path from "node:path";',
          'export const joined = path.join("a", "b");',
          'import fictitious from "node:uninstalled";',
          'import absent from "absent-package";',
          "fictitious.join();",
          "absent.join();",
        ].join("\n"),
      },
      setup: (host) => {
        linkNodeModulesPackage(
          host.rootDir,
          "@types/node",
          dirname(
            createRequire(import.meta.url).resolve("@types/node/package.json"),
          ),
        );
      },
    },
    async (host) => {
      const session = await openProject({ cwd: host.rootDir });
      try {
        const project = session.project();
        const [dependency] = await project.moduleDependencies({
          files: ["entry.ts"],
        });
        assert.equal(dependency?.status, "external");
        assert.match(dependency.declarationFile ?? "", /\/path\.d\.ts$/u);
        assert.ok(dependency.syntax);
        const [module] = await project.resolveImplementations([
          dependency.syntax,
        ]);
        assert.equal(module?.status, "external");
        assert.equal(module.declarationFile, dependency.declarationFile);
        assert.deepEqual(module.evidence[0]?.at, dependency.evidence[1]?.at);
        const [syntax, ...unknownCalls] = await project.findSyntax({
          files: ["entry.ts"],
          kinds: ["CallExpression"],
        });
        assert.ok(syntax);
        const unknownTargets = await project.resolveImplementations(
          unknownCalls.map(({ ref }) => ref),
        );
        assert.equal(unknownTargets.length, 2);
        for (const result of unknownTargets) {
          assert.equal(result.status, "inconclusive");
          assert.equal(result.gaps[0]?.kind, "missing-package");
        }
        const [declaration] = await project.resolveDeclarations([syntax.ref], {
          select: { name: true, location: true, isExternal: true },
        });
        assert.equal(declaration?.name, "join");
        assert.equal(declaration.isExternal, true);
        assert.equal(declaration.location?.file, dependency.declarationFile);
        assert.ok(declaration.declaration);
        const [call] = await project.resolveCalls([syntax.ref]);
        assert.ok(call?.call);
        const implementations = await project.resolveImplementations([
          syntax.ref,
          call.call,
          declaration.declaration,
        ]);
        assert.equal(implementations.length, 3);
        for (const result of implementations) {
          assert.equal(result.status, "external");
          assert.equal(result.declarationFile, declaration.location?.file);
          assert.deepEqual(result.evidence[0]?.at, declaration.location);
        }
        const [callees] = await project.calleesOf([call.call]);
        assert.equal(callees?.completeness, "incomplete");
        assert.deepEqual(
          callees.gaps.map(({ kind, at }) => [kind, at]),
          [["open-external-hierarchy", syntax.location]],
        );
        const [instances] = await project.resolveInstances([call.call]);
        assert.equal(instances?.status, "inconclusive");
        assert.deepEqual(
          instances.gaps.map(({ kind, at }) => [kind, at]),
          [["missing-behavior-summary", syntax.location]],
        );
      } finally {
        await session.close();
      }

      host.writeText(
        "tsconfig.json",
        '{"compilerOptions":{"module":"NodeNext","types":[]},"files":["entry.ts"]}',
      );
      const withoutTypes = await openProject({ cwd: host.rootDir });
      try {
        const project = withoutTypes.project();
        const dependencies = await project.moduleDependencies({
          files: ["entry.ts"],
        });
        assert.equal(dependencies.length, 3);
        for (const dependency of dependencies) {
          assert.equal(dependency.status, "inconclusive");
          assert.equal(dependency.gaps[0]?.kind, "unresolved-module");
          assert.equal(dependency.declarationFile, null);
        }
        const calls = await project.findSyntax({
          files: ["entry.ts"],
          kinds: ["CallExpression"],
        });
        const implementations = await project.resolveImplementations(
          calls.map(({ ref }) => ref),
        );
        assert.equal(implementations.length, 3);
        for (const [index, result] of implementations.entries()) {
          assert.equal(result.status, "inconclusive");
          assert.equal(result.gaps[0]?.kind, "missing-package");
          assert.deepEqual(result.gaps[0]?.at, calls[index]?.location);
        }
      } finally {
        await withoutTypes.close();
      }
    },
  );
});

void it("reuses unchanged file dependencies and refreshes edited imports and target resolutions", async () => {
  await withTempHost(
    {
      files: {
        "package.json": '{"type":"module"}',
        "tsconfig.json": '{"compilerOptions":{"module":"NodeNext","types":[]}}',
        "entry.ts": 'import { value } from "./dep.js";',
        "keep.ts": 'export { value } from "./dep.js";',
        "dep.ts": "export const value = 1;",
      },
    },
    async (host) => {
      const session = await openProject({ cwd: host.rootDir });
      try {
        const events: QueryCompletedEvent[] = [];
        const project = () =>
          session.project(undefined, {
            observer: {
              observe: "detail",
              explainTarget: { file: "entry.ts", line: 1 },
              onQueryCompleted: (event) => events.push(event),
            },
          });
        const initial = await project().moduleDependencies();
        assert.deepEqual(
          initial.map((row) => row.file),
          ["entry.ts", "keep.ts"],
        );
        const originalRef = initial[0]?.syntax;
        assert.ok(originalRef);
        await project().moduleDependencies({
          files: ["keep.ts"],
          kinds: ["export"],
        });
        assert.deepEqual(
          events.map(
            ({ op, cacheStatus, candidateCount, matchedLocations }) => [
              op,
              cacheStatus,
              candidateCount,
              matchedLocations?.length,
            ],
          ),
          [
            ["moduleDependencies", "computed", 2, 1],
            ["moduleDependencies", "reused", 1, 0],
          ],
        );

        host.writeText("entry.ts", 'import { later } from "./later.js";');
        await session.update({ changed: ["entry.ts"] });
        const [retained] = await project().moduleDependencies({
          files: ["keep.ts"],
        });
        assert.equal(retained?.status, "resolved");
        assert.equal(events.at(-1)?.cacheStatus, "reused");
        const [edited] = await project().moduleDependencies({
          files: ["entry.ts"],
        });
        assert.equal(edited?.status, "inconclusive");
        assert.equal(edited.specifier, "./later.js");
        assert.equal(events.at(-1)?.cacheStatus, "computed");
        await assert.rejects(() => project().syntaxOf([originalRef]), {
          code: "STALE_REFERENCE",
        });

        host.writeText("later.ts", "export const later = 1;");
        await session.update({ created: ["later.ts"] });
        host.writeText("dep.ts", "export const value = 2;");
        await session.update({ changed: ["dep.ts"] });
        const [resolved] = await project().moduleDependencies({
          files: ["entry.ts"],
        });
        assert.equal(resolved?.status, "resolved");
        assert.equal(resolved.targetFile, "later.ts");
        assert.equal(events.at(-1)?.cacheStatus, "computed");

        host.removePath("later.ts");
        await session.update({ deleted: ["later.ts"] });
        const [removed] = await project().moduleDependencies({
          files: ["entry.ts"],
        });
        assert.equal(removed?.status, "inconclusive");
        assert.equal(events.at(-1)?.cacheStatus, "computed");

        host.writeText("entry.ts", "export {};");
        await session.update({ changed: ["entry.ts"] });
        assert.deepEqual(
          await project().moduleDependencies({ files: ["entry.ts"] }),
          [],
        );
        assert.equal(events.at(-1)?.cacheStatus, "computed");
        const fresh = await openProject({ cwd: host.rootDir });
        try {
          const signature = (rows: readonly ModuleDependency[]) =>
            rows.map(({ syntax, bindings, ...row }) => ({
              ...row,
              hasSyntax: syntax !== null,
              bindings: bindings.map(
                ({ importedName, localName, isTypeOnly }) => ({
                  importedName,
                  localName,
                  isTypeOnly,
                }),
              ),
            }));
          assert.deepEqual(
            signature(await project().moduleDependencies()),
            signature(await fresh.project().moduleDependencies()),
          );
        } finally {
          await fresh.close();
        }
      } finally {
        await session.close();
      }
    },
  );
});

void it("refreshes require dependencies when another file adds or removes a global binding", async () => {
  const unshadowed = "const unrelated = 1;";
  await withTempHost(
    {
      files: {
        "tsconfig.json": JSON.stringify({
          compilerOptions: {
            module: "commonjs",
            moduleDetection: "legacy",
            types: [],
          },
          files: ["entry.ts", "globals.ts", "keep.ts", "target.ts"],
        }),
        "entry.ts": 'require("./target");\nrequire.resolve("./target");',
        "globals.ts": unshadowed,
        "keep.ts": 'import("./target");',
        "target.ts": "export const value = 1;",
      },
    },
    async (host) => {
      const session = await openProject({ cwd: host.rootDir });
      try {
        const events: QueryCompletedEvent[] = [];
        const project = () =>
          session.project(undefined, {
            observer: {
              observe: "detail",
              onQueryCompleted: (event) => events.push(event),
            },
          });
        const entry = { files: ["entry.ts"] };
        const keep = { files: ["keep.ts"] };
        const signature = (rows: readonly ModuleDependency[]) =>
          rows.map((row) => [
            row.kind,
            row.status,
            row.status === "resolved" ? row.targetFile : null,
          ]);
        const requireDependencies = [
          ["require", "resolved", "target.ts"],
          ["module-resolve", "resolved", "target.ts"],
        ];
        const keepDependencies = [["dynamic-import", "resolved", "target.ts"]];
        assert.deepEqual(
          signature(await project().moduleDependencies(entry)),
          requireDependencies,
        );
        assert.deepEqual(
          signature(await project().moduleDependencies(keep)),
          keepDependencies,
        );

        host.writeText("globals.ts", "const unrelated = 2;");
        await session.update({ changed: ["globals.ts"] });
        assert.deepEqual(
          signature(await project().moduleDependencies(entry)),
          requireDependencies,
        );
        assert.equal(events.at(-1)?.cacheStatus, "reused");

        const shadowing = [
          "function require(specifier: string) { return specifier; }",
          "namespace require { export function resolve(specifier: string) { return specifier; } }",
        ].join("\n");
        for (const [globals, expected] of [
          [shadowing, []],
          [unshadowed, requireDependencies],
        ] as const) {
          host.writeText("globals.ts", globals);
          await session.update({ changed: ["globals.ts"] });
          const fresh = await openProject({ cwd: host.rootDir });
          try {
            const cold = signature(
              await fresh.project().moduleDependencies(entry),
            );
            assert.deepEqual(cold, expected);
            assert.deepEqual(
              signature(await project().moduleDependencies(entry)),
              cold,
            );
            assert.equal(events.at(-1)?.cacheStatus, "computed");
          } finally {
            await fresh.close();
          }
          assert.deepEqual(
            signature(await project().moduleDependencies(keep)),
            keepDependencies,
          );
          assert.equal(events.at(-1)?.cacheStatus, "reused");
        }
      } finally {
        await session.close();
      }
    },
  );
});

void it("distinguishes a first-party ambient declaration from a missing module", async () => {
  await withTempHost(
    {
      files: {
        "tsconfig.json": JSON.stringify({
          compilerOptions: {
            module: "ESNext",
            moduleResolution: "Bundler",
            moduleDetection: "legacy",
            types: [],
          },
          files: ["entry.ts", "ambient.d.ts", "globals.ts"],
        }),
        "entry.ts": 'import "present-virtual";\nimport "absent-virtual";',
        "ambient.d.ts": 'declare module "present-virtual" {}',
        "globals.ts": "const unrelated = 1;",
      },
    },
    async (host) => {
      const session = await openProject({ cwd: host.rootDir });
      try {
        const read = async () =>
          (
            await session.project().moduleDependencies({ files: ["entry.ts"] })
          ).map((row) => {
            assert.equal(row.status, "inconclusive");
            return [
              row.specifier,
              row.gaps[0]?.kind,
              row.declarationFile,
              row.evidence[1]?.at?.file ?? null,
            ];
          });
        const declaration = [
          "present-virtual",
          "missing-first-party-source",
          "ambient.d.ts",
          "ambient.d.ts",
        ];
        assert.deepEqual(await read(), [
          declaration,
          ["absent-virtual", "unresolved-module", null, null],
        ]);

        host.writeText(
          "globals.ts",
          'declare module "absent-virtual" { export const value: number; }',
        );
        await session.update({ changed: ["globals.ts"] });
        assert.deepEqual(await read(), [
          declaration,
          [
            "absent-virtual",
            "missing-first-party-source",
            "globals.ts",
            "globals.ts",
          ],
        ]);
        const project = session.project();
        const dependencies = await project.moduleDependencies({
          files: ["entry.ts"],
        });
        for (const dependency of dependencies) {
          assert.ok(dependency.syntax);
          assert.equal(dependency.status, "inconclusive");
          const [implementation] = await project.resolveImplementations([
            dependency.syntax,
          ]);
          assert.equal(implementation?.status, "inconclusive");
          assert.equal(
            implementation.declarationFile,
            dependency.declarationFile,
          );
          assert.equal(implementation.gaps[0]?.kind, "missing-source-file");
        }
      } finally {
        await session.close();
      }
    },
  );
});

void it("reports the custom condition used by loader calls regardless of static imports", async () => {
  const calls = [
    'require("pkg/conditional");',
    'require.resolve("pkg/conditional");',
    'import.meta.resolve("pkg/conditional");',
    'import.meta.resolve("pkg/default");',
    'import "pkg/custom-first";',
    'import "pkg/default-first";',
  ];
  await withTempHost(
    {
      files: {
        "package.json": '{"type":"module"}',
        "tsconfig.json": JSON.stringify({
          compilerOptions: {
            module: "NodeNext",
            customConditions: ["workspace-src", "default"],
            types: [],
          },
          files: ["entry.ts"],
        }),
        "entry.ts": calls.join("\n"),
        "packages/pkg/package.json": JSON.stringify({
          name: "pkg",
          version: "1.0.0",
          type: "module",
          exports: {
            "./conditional": {
              "workspace-src": "./src/conditional.ts",
              types: "./dist/conditional.d.ts",
            },
            "./default": { default: "./src/default.ts" },
            "./custom-first": {
              "workspace-src": "./src/default.ts",
              default: "./src/default.ts",
            },
            "./default-first": {
              default: "./src/default.ts",
              "workspace-src": "./src/default.ts",
            },
          },
        }),
        "packages/pkg/src/conditional.ts": "export {};",
        "packages/pkg/src/default.ts": "export {};",
        "packages/pkg/dist/conditional.d.ts": "export {};",
      },
      setup: (host) =>
        linkNodeModulesPackage(
          host.rootDir,
          "pkg",
          host.resolvePath("packages/pkg"),
        ),
    },
    async (host) => {
      const session = await openProject({ cwd: host.rootDir });
      try {
        const readEntries = async () => {
          const rows = await session
            .project()
            .moduleDependencies({ files: ["entry.ts"] });
          return rows.map((row) => {
            assert.equal(row.status, "resolved");
            assert.equal(row.packageName, "pkg");
            assert.equal(row.inCurrentProject, false);
            return [row.kind, row.targetFile, row.resolutionSource];
          });
        };
        const expectedCalls = [
          ["require", "packages/pkg/src/conditional.ts", "custom-conditions"],
          [
            "module-resolve",
            "packages/pkg/src/conditional.ts",
            "custom-conditions",
          ],
          [
            "module-resolve",
            "packages/pkg/src/conditional.ts",
            "custom-conditions",
          ],
          ["module-resolve", "packages/pkg/src/default.ts", "current-project"],
          ["import", "packages/pkg/src/default.ts", "custom-conditions"],
          ["import", "packages/pkg/src/default.ts", "current-project"],
        ];
        assert.deepEqual(await readEntries(), expectedCalls);
        host.writeText(
          "entry.ts",
          [...calls, 'import "pkg/conditional";', 'import "pkg/default";'].join(
            "\n",
          ),
        );
        await session.update({ changed: ["entry.ts"] });
        assert.deepEqual(await readEntries(), [
          ...expectedCalls,
          ["import", "packages/pkg/src/conditional.ts", "custom-conditions"],
          ["import", "packages/pkg/src/default.ts", "current-project"],
        ]);

        host.writeText(
          "tsconfig.json",
          '{"compilerOptions":{"module":"NodeNext","types":[]},"files":["entry.ts"]}',
        );
        await session.update({ changed: ["tsconfig.json"] });
        const changed = await session
          .project()
          .moduleDependencies({ files: ["entry.ts"] });
        const conditional = changed.filter(
          ({ specifier }) => specifier === "pkg/conditional",
        );
        assert.equal(conditional.length, 4);
        for (const row of conditional) {
          assert.equal(row.status, "inconclusive");
          assert.equal(
            row.declarationFile,
            "packages/pkg/dist/conditional.d.ts",
          );
        }
      } finally {
        await session.close();
      }
    },
  );
});

void it("resolves a static import to the immediate facade with statement and specifier evidence", async () => {
  const cwd = mkdtempSync(join(tmpdir(), "tssae-module-deps-"));
  try {
    writeFileSync(join(cwd, "package.json"), '{"type":"module"}');
    writeFileSync(
      join(cwd, "tsconfig.json"),
      '{"compilerOptions":{"module":"NodeNext","types":[]}}',
    );
    writeFileSync(
      join(cwd, "entry.ts"),
      '// Import through the public facade.\nimport {\n  tool\n} from "./facade.js";\n',
    );
    writeFileSync(join(cwd, "facade.ts"), 'export { tool } from "./impl.js";');
    writeFileSync(join(cwd, "impl.ts"), "export function tool() {}");
    const session = await openProject({ cwd });
    try {
      const project = session.project();
      const [dependency] = await project.moduleDependencies({
        files: [join(cwd, "entry.ts"), "./entry.ts", "missing.ts"],
        kinds: ["import"],
      });
      assert.ok(dependency);
      assert.equal(dependency.file, "entry.ts");
      assert.equal(dependency.kind, "import");
      assert.equal(dependency.isTypeOnly, false);
      assert.equal(dependency.specifier, "./facade.js");
      assert.equal(dependency.status, "resolved");
      assert.equal(dependency.targetFile, "facade.ts");
      assert.equal(dependency.inCurrentProject, true);
      assert.equal(dependency.resolutionSource, "current-project");
      assert.equal(dependency.declarationFile, null);
      assert.equal(dependency.location.line, 2);
      assert.equal(dependency.location.endLine, 4);
      assert.equal(dependency.specifierLocation?.line, 4);
      assert.equal(dependency.specifierLocation.column, 8);
      assert.ok(dependency.syntax);
      const [syntax] = await project.syntaxOf([dependency.syntax], {
        select: { kind: true, location: true },
      });
      assert.equal(syntax?.kind, "ImportDeclaration");
      assert.deepEqual(syntax.location, dependency.location);
      assert.match(dependency.evidence[0]?.message ?? "", /import \{ tool \}/u);
      assert.deepEqual(evidenceOf(dependency), dependency.evidence);
      assert.deepEqual(
        extractBasisEvidence([dependency]).map((item) => item.at?.file),
        ["entry.ts", "facade.ts"],
      );
      assert.deepEqual(await project.moduleDependencies({ files: [] }), []);
      assert.deepEqual(await project.moduleDependencies({ kinds: [] }), []);
    } finally {
      await session.close();
    }
  } finally {
    rmSync(cwd, { recursive: true, force: true });
  }
});

void it("reports static binding types and resolves the bindings through a re-export chain", async () => {
  const cwd = mkdtempSync(join(tmpdir(), "tssae-module-bindings-"));
  try {
    writeFileSync(join(cwd, "package.json"), '{"type":"module"}');
    writeFileSync(
      join(cwd, "tsconfig.json"),
      '{"compilerOptions":{"module":"NodeNext","verbatimModuleSyntax":true,"types":[]}}',
    );
    writeFileSync(
      join(cwd, "impl.ts"),
      "export default function tool() {}\nexport interface T {}\nexport const value = 1;",
    );
    writeFileSync(
      join(cwd, "facade.ts"),
      'export { default, type T, value } from "./impl.js";',
    );
    writeFileSync(
      join(cwd, "legacy.cts"),
      "const tool = () => 5; export = tool;",
    );
    writeFileSync(
      join(cwd, "entry.cts"),
      'import eq = require("./legacy.cjs");\nimport type eqType = require("./legacy.cjs");',
    );
    writeFileSync(
      join(cwd, "entry.ts"),
      [
        'import tool, { type T } from "./facade.js";',
        'import { type T as Only } from "./facade.js";',
        'import type { T as Whole } from "./facade.js";',
        'import { T as Implicit } from "./facade.js";',
        'import * as ns from "./facade.js";',
        'import "./facade.js";',
        'import {} from "./facade.js";',
        'export { value as renamed, type T as Mixed } from "./facade.js";',
        'export { type T as Forward } from "./facade.js";',
        'export type { T as ForwardWhole } from "./facade.js";',
        'export * as forwardNs from "./facade.js";',
        'export type * as forwardTypeNs from "./facade.js";',
        'export * from "./facade.js";',
        'export type * from "./facade.js";',
        'export {} from "./facade.js";',
        "declare namespace Local {}",
        "import Internal = Local;",
        "export { Local };",
      ].join("\n"),
    );
    const session = await openProject({ cwd });
    try {
      const project = session.project();
      const dependencies = await project.moduleDependencies({
        files: ["entry.ts", "entry.cts"],
      });
      assert.deepEqual(
        dependencies.map((item) => [
          item.file,
          item.kind,
          item.location.line,
          item.isTypeOnly,
        ]),
        [
          ["entry.cts", "import-equals", 1, false],
          ["entry.cts", "import-equals", 2, true],
          ["entry.ts", "import", 1, false],
          ["entry.ts", "import", 2, true],
          ["entry.ts", "import", 3, true],
          ["entry.ts", "import", 4, false],
          ["entry.ts", "import", 5, false],
          ["entry.ts", "import", 6, false],
          ["entry.ts", "import", 7, false],
          ["entry.ts", "export", 8, false],
          ["entry.ts", "export", 9, true],
          ["entry.ts", "export", 10, true],
          ["entry.ts", "export", 11, false],
          ["entry.ts", "export", 12, true],
          ["entry.ts", "export", 13, false],
          ["entry.ts", "export", 14, true],
          ["entry.ts", "export", 15, false],
        ],
      );
      const bindings = dependencies.flatMap(
        (dependency) => dependency.bindings,
      );
      assert.deepEqual(
        bindings.map(({ importedName, localName, isTypeOnly }) => [
          importedName,
          localName,
          isTypeOnly,
        ]),
        [
          [null, "eq", false],
          [null, "eqType", true],
          ["default", "tool", false],
          ["T", "T", true],
          ["T", "Only", true],
          ["T", "Whole", true],
          ["T", "Implicit", false],
          ["*", "ns", false],
          ["value", "renamed", false],
          ["T", "Mixed", true],
          ["T", "Forward", true],
          ["T", "ForwardWhole", true],
          ["*", "forwardNs", false],
          ["*", "forwardTypeNs", true],
        ],
      );
      const declarations = await project.resolveDeclarations(
        bindings.map((binding) => binding.syntax),
        { select: { location: true, name: true } },
      );
      assert.deepEqual(
        declarations.map((declaration) => declaration.location?.file),
        [
          "legacy.cts",
          "legacy.cts",
          "impl.ts",
          "impl.ts",
          "impl.ts",
          "impl.ts",
          "impl.ts",
          "facade.ts",
          "impl.ts",
          "impl.ts",
          "impl.ts",
          "impl.ts",
          "facade.ts",
          "facade.ts",
        ],
      );
      const defaultDeclaration = declarations[2]?.declaration;
      assert.ok(defaultDeclaration);
      const [defaultSyntax] = await project.syntaxOf([defaultDeclaration], {
        select: { text: true },
      });
      assert.equal(defaultSyntax?.text, "export default function tool() {}");
      assert.equal(declarations[8]?.name, "value");
    } finally {
      await session.close();
    }
  } finally {
    rmSync(cwd, { recursive: true, force: true });
  }
});
