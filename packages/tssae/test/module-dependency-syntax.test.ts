import assert from "node:assert/strict";
import { test } from "node:test";

import { withTempHost } from "@tssae/test-hosts";
import { openProject, type Gap } from "tssae";

void test("resolves literal module calls and reports gaps for unknown or missing arguments without counting shadowed require", async () => {
  const source = [
    'const target = "./target.cjs";',
    "export const dependencies = [",
    '  import("./target.cjs"),',
    "  import(`./target.cjs`),",
    '  require("./target.cjs"),',
    '  require.resolve("./target.cjs"),',
    '  import.meta.resolve("./target.cjs"),',
    "  import(target),",
    "  require(),",
    "  require.resolve(target),",
    "  import.meta.resolve(),",
    '  import("./missing.cjs"),',
    "];",
    "export function withParameter(require: { (id: string): string; resolve(id: string): string }) {",
    '  return [require("./target.cjs"), require.resolve("./target.cjs")];',
    "}",
    "export function withFunction() {",
    "  function require(id: string) { return id; }",
    '  return require("./target.cjs");',
    "}",
    "",
  ].join("\n");
  await withTempHost(
    {
      files: {
        "package.json": JSON.stringify({ type: "module" }),
        "tsconfig.json": JSON.stringify({
          compilerOptions: { module: "NodeNext", strict: true, types: [] },
          include: ["src"],
        }),
        "src/calls.ts": source,
        "src/target.cts": "export const value = 1;\n",
      },
    },
    async (host) => {
      const session = await openProject({ cwd: host.rootDir });
      try {
        const expected = [
          ["dynamic-import", "./target.cjs", "resolved", 3],
          ["dynamic-import", "./target.cjs", "resolved", 4],
          ["require", "./target.cjs", "resolved", 5],
          ["module-resolve", "./target.cjs", "resolved", 6],
          ["module-resolve", "./target.cjs", "resolved", 7],
          ["dynamic-import", null, "inconclusive", 8],
          ["require", null, "inconclusive", 9],
          ["module-resolve", null, "inconclusive", 10],
          ["module-resolve", null, "inconclusive", 11],
          ["dynamic-import", "./missing.cjs", "inconclusive", 12],
        ];
        const gaps: Gap[] = [];
        const ctx = session.project(undefined, {
          observer: { onGaps: (found) => gaps.push(...found) },
        });
        const dependencies = await ctx.moduleDependencies({
          files: ["src/calls.ts"],
        });

        assert.deepEqual(
          dependencies.map(({ kind, specifier, status, location }) => [
            kind,
            specifier,
            status,
            location.line,
          ]),
          expected,
        );
        for (const dependency of dependencies) {
          assert.equal(dependency.isTypeOnly, false);
          assert.deepEqual(dependency.bindings, []);
          assert.ok(dependency.syntax);
          if (dependency.status === "resolved") {
            assert.equal(dependency.targetFile, "src/target.cts");
          } else if (dependency.status === "inconclusive") {
            assert.ok(dependency.gaps.length > 0);
          }
        }
        assert.equal(dependencies[6]?.specifierLocation, null);
        assert.equal(dependencies[8]?.specifierLocation, null);
        const dynamicSpecifier = dependencies[5]?.specifierLocation;
        assert.ok(dynamicSpecifier);
        assert.equal(
          source.slice(dynamicSpecifier.start, dynamicSpecifier.end),
          "target",
        );
        assert.deepEqual(
          gaps.map(({ at }) => at?.line),
          [8, 9, 10, 11, 12],
        );
      } finally {
        await session.close();
      }
    },
  );
});

void test("reports compiler import types in TypeScript and JSDoc and excludes global ambient module declarations", async () => {
  await withTempHost(
    {
      files: {
        "package.json": JSON.stringify({ type: "module" }),
        "tsconfig.json": JSON.stringify({
          compilerOptions: { allowJs: true, module: "NodeNext", types: [] },
          include: ["src"],
        }),
        "src/globals.d.ts":
          'declare module "*.svg" {}\ndeclare module "virtual-package" {}\n',
        "src/jsdoc.js":
          '/** @type {import("./target.js").Payload} */\nexport const value = { label: "ok" };\n',
        "src/types.ts": [
          'export type Payload = import("./target.js").Payload;',
          'declare module "./target.js" {',
          "  interface Extra {}",
          "}",
          "",
        ].join("\n"),
        "src/target.ts": "export interface Payload { label: string }\n",
      },
    },
    async (host) => {
      const session = await openProject({ cwd: host.rootDir });
      try {
        const ctx = session.project();
        const dependencies = await ctx.moduleDependencies({
          kinds: ["import-type", "module-augmentation"],
        });
        assert.deepEqual(
          dependencies.map(({ file, kind, location, specifierLocation }) => [
            file,
            kind,
            location.line,
            location.column,
            specifierLocation?.column,
          ]),
          [
            ["src/jsdoc.js", "import-type", 1, 12, 19],
            ["src/types.ts", "import-type", 1, 23, 30],
            ["src/types.ts", "module-augmentation", 2, 1, 16],
          ],
        );
        const handles = [];
        for (const dependency of dependencies) {
          assert.equal(dependency.status, "resolved");
          assert.equal(dependency.targetFile, "src/target.ts");
          assert.equal(dependency.specifier, "./target.js");
          assert.equal(dependency.isTypeOnly, true);
          assert.deepEqual(dependency.bindings, []);
          assert.ok(dependency.syntax);
          handles.push(dependency.syntax);
        }
        const syntax = await ctx.syntaxOf(handles, { select: { kind: true } });
        assert.deepEqual(
          syntax.map(({ kind }) => kind),
          ["ImportType", "ImportType", "ModuleDeclaration"],
        );
      } finally {
        await session.close();
      }
    },
  );
});

void test("uses import and require conditions for module resolution calls", async () => {
  await withTempHost(
    {
      files: {
        "package.json": JSON.stringify({ type: "module" }),
        "tsconfig.json": JSON.stringify({
          compilerOptions: { module: "NodeNext", types: [] },
          include: ["src"],
        }),
        "src/calls.ts": [
          'import("dual-target");',
          'require("dual-target");',
          'require.resolve("dual-target");',
          'import.meta.resolve("dual-target");',
          'import "dual-target/import-only";',
          'require.resolve("dual-target/import-only");',
          "",
        ].join("\n"),
        "node_modules/dual-target/package.json": JSON.stringify({
          name: "dual-target",
          version: "1.0.0",
          exports: {
            ".": { import: "./esm.d.mts", require: "./cjs.d.cts" },
            "./import-only": { import: "./esm.d.mts" },
          },
        }),
        "node_modules/dual-target/esm.d.mts":
          'export declare const mode: "import";\n',
        "node_modules/dual-target/cjs.d.cts":
          'export declare const mode: "require";\n',
      },
    },
    async (host) => {
      const session = await openProject({ cwd: host.rootDir });
      try {
        const dependencies = await session.project().moduleDependencies();
        assert.deepEqual(
          dependencies.map(({ kind, status, declarationFile }) => [
            kind,
            status,
            declarationFile,
          ]),
          [
            [
              "dynamic-import",
              "external",
              "node_modules/dual-target/esm.d.mts",
            ],
            ["require", "external", "node_modules/dual-target/cjs.d.cts"],
            [
              "module-resolve",
              "external",
              "node_modules/dual-target/cjs.d.cts",
            ],
            [
              "module-resolve",
              "external",
              "node_modules/dual-target/esm.d.mts",
            ],
            ["import", "external", "node_modules/dual-target/esm.d.mts"],
            ["module-resolve", "inconclusive", null],
          ],
        );
      } finally {
        await session.close();
      }
    },
  );
});

void test("resolves path and type references with distinct ranges and excludes library directives", async () => {
  const lines = [
    '/// <reference path="./target.ts" />',
    '/// <reference types="host-types" />',
    '/// <reference path="./missing.ts" />',
    '/// <reference types="missing-types" />',
    '/// <reference lib="es2024" />',
    '/// <reference no-default-lib="true" />',
    "export {};",
    "",
  ];
  const source = lines.join("\n");
  await withTempHost(
    {
      files: {
        "tsconfig.json": JSON.stringify({
          compilerOptions: { module: "NodeNext", types: [] },
          include: ["src"],
        }),
        "src/references.ts": source,
        "src/target.ts": "export const value = 1;\n",
        "node_modules/@types/host-types/package.json": JSON.stringify({
          name: "@types/host-types",
          version: "1.0.0",
          types: "index.d.ts",
        }),
        "node_modules/@types/host-types/index.d.ts":
          "declare const hostVersion: string;\n",
      },
    },
    async (host) => {
      const session = await openProject({ cwd: host.rootDir });
      try {
        const dependencies = await session.project().moduleDependencies({
          files: ["src/references.ts"],
        });
        assert.deepEqual(
          dependencies.map(({ kind, specifier, status, isTypeOnly }) => [
            kind,
            specifier,
            status,
            isTypeOnly,
          ]),
          [
            ["reference-path", "./target.ts", "resolved", false],
            ["reference-types", "host-types", "external", true],
            ["reference-path", "./missing.ts", "inconclusive", false],
            ["reference-types", "missing-types", "inconclusive", true],
          ],
        );
        for (const [index, dependency] of dependencies.entries()) {
          const { location, specifierLocation } = dependency;
          assert.equal(
            source.slice(location.start, location.end),
            lines[index],
          );
          assert.ok(specifierLocation);
          assert.equal(
            source.slice(specifierLocation.start, specifierLocation.end),
            dependency.specifier,
          );
          assert.equal(dependency.syntax, null);
          assert.deepEqual(dependency.bindings, []);
          if (dependency.status === "inconclusive") {
            assert.ok(dependency.gaps.length > 0);
          }
        }
        const [path, types] = dependencies;
        assert.equal(path?.status, "resolved");
        assert.equal(path.targetFile, "src/target.ts");
        assert.equal(types?.status, "external");
        assert.equal(
          types.declarationFile,
          "node_modules/@types/host-types/index.d.ts",
        );
      } finally {
        await session.close();
      }
    },
  );
});
