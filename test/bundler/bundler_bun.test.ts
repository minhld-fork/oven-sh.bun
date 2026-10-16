import { Database } from "bun:sqlite";
import { describe, expect, test } from "bun:test";
import { bunEnv, bunExe, tempDir } from "harness";
import { join } from "node:path";
import { itBundled } from "./expectBundled";

/** The `// @bun @bun-cjs` file that `bun build --target=bun --format=cjs` writes for `source`. */
async function bunCjsFile(name: string, source: string, options: Partial<Bun.BuildConfig> = {}) {
  using dir = tempDir("bun-cjs-file", { [name]: source });
  const build = await Bun.build({
    entrypoints: [join(String(dir), name)],
    target: "bun",
    format: "cjs",
    ...options,
  });
  return await build.outputs.find(output => output.kind === "entry-point")!.text();
}

const bunCjsLibrary = /* js */ `
  export const version = "1.2.3";
  export function add(a, b) { return a + b; }
  export default "the default";
`;
const bunCjs = {
  library: await bunCjsFile("lib.mjs", bunCjsLibrary),
  bytecode: await bunCjsFile("lib.mjs", bunCjsLibrary, { bytecode: true }),
  hashbang: await bunCjsFile("lib.mjs", "#!/usr/bin/env bun\n" + bunCjsLibrary),
  banner: await bunCjsFile("lib.mjs", bunCjsLibrary, { banner: "var fromBanner = 1;" }),
  useStrict: await bunCjsFile("lib.mjs", `"use strict";\n` + bunCjsLibrary),
  minified: await bunCjsFile("lib.mjs", bunCjsLibrary, { minify: true }),
  sideEffect: await bunCjsFile("side.mjs", `console.log("side effect");`),
  empty: await bunCjsFile("empty.mjs", `function unused() {}`),
  topLevelReturn: await bunCjsFile("return.cjs", `exports.a = 1;\nif (exports.a) return;\nexports.b = 2;`),
  externalRequire: await bunCjsFile(
    "external.mjs",
    `import { dependency } from "a-dependency";\nexport const fromDependency = dependency;`,
    { packages: "external" },
  ),
};
/** Every way to load `./dist/lib.cjs`, in one file with no top-level await. */
const bunCjsEveryImport = /* js */ `
  import theDefault, { add, version } from "./dist/lib.cjs";
  import * as namespace from "./dist/lib.cjs";
  const required = require("./dist/lib.cjs");
  import("./dist/lib.cjs").then(imported => {
    console.log(add(1, 2), version, theDefault, namespace.add === add, required.add === add, imported.version);
  });
`;
const bunCjsEveryImportOutput = "3 1.2.3 the default true true 1.2.3";
/** A hand-written `// @bun @bun-cjs` file. */
const bunCjsWrapper = (body: string, parameters = "exports, require, module, __filename, __dirname") =>
  `// @bun @bun-cjs\n(function(${parameters}) {${body}})\n`;
const notABunCjsWrapper =
  '"// @bun @bun-cjs" must be followed by the CommonJS wrapper "(function(exports, require, module, __filename, __dirname) {...})"';
const codeAfterBunCjsWrapper = 'Unexpected code after the CommonJS wrapper of a "// @bun @bun-cjs" file';

const nestedFunctions = /* js */ `
  export function outer() {
    function middle() {
      function inner() {
        return "world";
      }
      return inner();
    }
    return middle();
  }
  console.log(outer());
`;

describe("bundler", () => {
  for (const backend of ["cli", "api"] as const) {
    itBundled(`bun/bytecode-depth-${backend}`, {
      backend,
      target: "bun",
      format: "cjs",
      bytecode: true,
      bytecodeDepth: 0,
      outdir: "/out",
      files: { "/entry.ts": nestedFunctions },
      run: { stdout: "world\n" },
      async onAfterBundle(api) {
        const shallow = Bun.file(api.join("out/entry.js.jsc")).size;
        const full = await Bun.build({
          entrypoints: [api.join("entry.ts")],
          outdir: api.join("full"),
          target: "bun",
          format: "cjs",
          bytecode: true,
        });
        expect(full.outputs[1].kind).toBe("bytecode");
        expect(shallow).toBeGreaterThan(0);
        expect(shallow).toBeLessThan(full.outputs[1].size);
      },
    });
  }

  // https://github.com/oven-sh/bun/issues/18899
  itBundled("bun/import-bun-format-cjs", {
    target: "bun",
    format: "cjs",
    bytecode: true,
    outdir: "/out",
    files: {
      "/entry.ts": /* js */ `
        import {RedisClient} from 'bun';
        import * as BunStar from 'bun';
        const bunRequire = require("bun");
        if (RedisClient.name !== "RedisClient") {
          throw new Error("RedisClient.name is not RedisClient");
        }
        if (BunStar.RedisClient.name !== "RedisClient") {
          throw new Error("BunStar.RedisClient.name is not RedisClient");
        }
        if (bunRequire.RedisClient.name !== "RedisClient") {
          throw new Error("bunRequire.RedisClient.name is not RedisClient");
        }

        console.log(RedisClient.name);
        console.log(BunStar.RedisClient.name);
        console.log(bunRequire.RedisClient.name);

        export class RedisCache {
          constructor(config: any) {
            this.connectServer(config);
          }
          
        }
      `,
    },
    run: { stdout: "RedisClient\nRedisClient\nRedisClient\n" },
  });
  itBundled("bun/embedded-sqlite-file", {
    target: "bun",
    outfile: "",
    outdir: "/out",
    files: {
      "/entry.ts": /* js */ `
        import db from './db.sqlite' with {type: "sqlite", embed: "true"};
        console.log(db.query("select message from messages LIMIT 1").get().message);
      `,
      "/db.sqlite": (() => {
        const db = new Database(":memory:");
        db.exec("create table messages (message text)");
        db.exec("insert into messages values ('Hello, world!')");
        return db.serialize();
      })(),
    },
    run: { stdout: "Hello, world!" },
  });
  itBundled("bun/sqlite-file", {
    target: "bun",
    files: {
      "/entry.ts": /* js */ `
        import db from './db.sqlite' with {type: "sqlite"};
        console.log(db.query("select message from messages LIMIT 1").get().message);
      `,
    },
    runtimeFiles: {
      "/db.sqlite": (() => {
        const db = new Database(":memory:");
        db.exec("create table messages (message text)");
        db.exec("insert into messages values ('Hello, world!')");
        return db.serialize();
      })(),
    },
    run: { stdout: "Hello, world!", setCwd: true },
  });
  itBundled("bun/TargetBunNoSourcemapMessage", {
    target: "bun",
    files: {
      "/entry.ts": /* js */ `
        // this file has comments and weird whitespace, intentionally
        // to make it obvious if sourcemaps were generated and mapped properly
        if           (true) code();
        function code() {
          // hello world
                  throw new
            Error("Hello World");
        }
      `,
    },
    run: {
      exitCode: 1,
      validate({ stderr }) {
        expect(stderr).toInclude("\nnote: missing sourcemaps for ");
        expect(stderr).toInclude("\nnote: consider bundling with '--sourcemap' to get unminified traces\n");
      },
    },
  });
  itBundled("bun/TargetBunSourcemapInline", {
    target: "bun",
    files: {
      "/entry.ts": /* js */ `
        // this file has comments and weird whitespace, intentionally
        // to make it obvious if sourcemaps were generated and mapped properly
        if           (true) code();
        function code() {
          // hello world
                  throw   new
            Error("Hello World");
        }
      `,
    },
    sourceMap: "inline",
    run: {
      exitCode: 1,
      validate({ stderr }) {
        expect(stderr).toStartWith(
          `1 | // this file has comments and weird whitespace, intentionally
2 | // to make it obvious if sourcemaps were generated and mapped properly
3 | if           (true) code();
4 | function code() {
5 |   // hello world
6 |           throw   new
                      ^
error: Hello World`,
        );
        expect(stderr).toInclude("entry.ts:6:19");
      },
    },
  });
  itBundled("bun/unicode comment", {
    target: "bun",
    files: {
      "/a.ts": /* js */ `
        /* æ */
      `,
    },
    run: { stdout: "" },
  });
  if (Bun.version.startsWith("1.4") || Bun.version.startsWith("1.3") || Bun.version.startsWith("1.2")) {
    for (const backend of ["api", "cli"] as const) {
      itBundled("bun/ExportsConditionsDevelopment" + backend.toUpperCase(), {
        files: {
          "src/entry.js": `import 'pkg1'`,
          "node_modules/pkg1/package.json": /* json */ `
        {
          "exports": {
            "development": "./custom1.js",
            "default": "./default.js"
          }
        }
      `,
          "node_modules/pkg1/custom1.js": `console.log('SUCCESS')`,
          "node_modules/pkg1/default.js": `console.log('FAIL')`,
        },
        backend,
        outfile: "out.js",
        define: { "process.env.NODE_ENV": '"development"' },
        run: {
          stdout: "SUCCESS",
        },
      });
      itBundled("bun/ExportsConditionsDevelopmentInProduction" + backend.toUpperCase(), {
        files: {
          "src/entry.js": `import 'pkg1'`,
          "node_modules/pkg1/package.json": /* json */ `
        {
          "exports": {
            "development": "./custom1.js",
            "default": "./default.js"
          }
        }
      `,
          "node_modules/pkg1/custom1.js": `console.log('FAIL')`,
          "node_modules/pkg1/default.js": `console.log('SUCCESS')`,
        },
        backend,
        outfile: "/Users/user/project/out.js",
        define: { "process.env.NODE_ENV": '"production"' },
        run: {
          stdout: "SUCCESS",
        },
      });
    }
  }

  // A `// @bun @bun-cjs` file is one function expression that the module loader calls. The bundler reads the
  // CommonJS module inside the function.
  test("bun/BunCjsFile fixtures are `// @bun @bun-cjs` files", () => {
    const header = "(function(exports, require, module, __filename, __dirname) {";
    for (const [name, text] of Object.entries(bunCjs)) {
      const pragma = name === "bytecode" ? "// @bun @bytecode @bun-cjs\n" : "// @bun @bun-cjs\n";
      const hashbang = name === "hashbang" ? "#!/usr/bin/env bun\n" : "";
      expect(text).toStartWith(hashbang + pragma + header);
      expect(text.trimEnd()).toEndWith("})");
    }
    expect(bunCjs.banner).toContain(header + "var fromBanner = 1;");
    expect(bunCjs.useStrict).toContain(header + '"use strict";');
  });
  for (const backend of ["cli", "api"] as const) {
    itBundled(`bun/BunCjsFileNamedImport-${backend}`, {
      backend,
      target: "bun",
      files: {
        "/entry.ts": /* js */ `
          import { add, version } from "./dist/lib.cjs";
          console.log("app: " + add(1, 2) + " " + version);
        `,
        "/dist/lib.cjs": bunCjs.library,
      },
      run: { stdout: "app: 3 1.2.3" },
    });
    itBundled(`bun/BunCjsFileEveryImport-${backend}`, {
      backend,
      target: "bun",
      files: { "/entry.ts": bunCjsEveryImport, "/dist/lib.cjs": bunCjs.library },
      run: { stdout: bunCjsEveryImportOutput },
    });
    itBundled(`bun/BunCjsFileEntryPoint-${backend}`, {
      backend,
      target: "bun",
      files: { "/main.cjs": bunCjs.sideEffect },
      run: { stdout: "side effect" },
    });
  }
  itBundled("bun/BunCjsFileDefaultImport", {
    target: "bun",
    files: {
      "/entry.ts": /* js */ `
        import theDefault from "./dist/lib.cjs";
        console.log(theDefault);
      `,
      "/dist/lib.cjs": bunCjs.library,
    },
    run: { stdout: "the default" },
  });
  itBundled("bun/BunCjsFileNamespaceImport", {
    target: "bun",
    files: {
      "/entry.ts": /* js */ `
        import * as namespace from "./dist/lib.cjs";
        console.log(namespace.add(1, 2), namespace.version, namespace.default);
      `,
      "/dist/lib.cjs": bunCjs.library,
    },
    run: { stdout: "3 1.2.3 the default" },
  });
  itBundled("bun/BunCjsFileBareImport", {
    target: "bun",
    files: {
      "/entry.ts": /* js */ `
        import "./dist/side.cjs";
        console.log("app");
      `,
      "/dist/side.cjs": bunCjs.sideEffect,
    },
    run: { stdout: "side effect\napp" },
  });
  itBundled("bun/BunCjsFileRequire", {
    target: "bun",
    files: {
      "/entry.cjs": /* js */ `
        const lib = require("./dist/lib.cjs");
        console.log(lib.add(1, 2), lib.version, lib.default);
      `,
      "/dist/lib.cjs": bunCjs.library,
    },
    run: { stdout: "3 1.2.3 the default" },
  });
  itBundled("bun/BunCjsFileDynamicImport", {
    target: "bun",
    files: {
      "/entry.ts": /* js */ `
        const lib = await import("./dist/lib.cjs");
        console.log(lib.add(1, 2), lib.version);
      `,
      "/dist/lib.cjs": bunCjs.library,
    },
    run: { stdout: "3 1.2.3" },
  });
  for (const variant of ["bytecode", "hashbang", "banner", "useStrict", "minified"] as const) {
    itBundled(`bun/BunCjsFileBuiltWith-${variant}`, {
      target: "bun",
      files: { "/entry.ts": bunCjsEveryImport, "/dist/lib.cjs": bunCjs[variant] },
      run: { stdout: bunCjsEveryImportOutput },
    });
  }
  itBundled("bun/BunCjsFileToCjs", {
    target: "bun",
    format: "cjs",
    files: { "/entry.ts": bunCjsEveryImport, "/dist/lib.cjs": bunCjs.library },
    run: { stdout: bunCjsEveryImportOutput },
  });
  itBundled("bun/BunCjsFileToNode", {
    target: "node",
    files: { "/entry.ts": bunCjsEveryImport, "/dist/lib.cjs": bunCjs.library },
    run: { stdout: bunCjsEveryImportOutput },
  });
  itBundled("bun/BunCjsFileSplitting", {
    target: "bun",
    splitting: true,
    outdir: "/out",
    files: { "/entry.ts": bunCjsEveryImport, "/dist/lib.cjs": bunCjs.library },
    run: { file: "/out/entry.js", stdout: bunCjsEveryImportOutput },
  });
  itBundled("bun/BunCjsFileMinify", {
    target: "bun",
    minifySyntax: true,
    minifyIdentifiers: true,
    minifyWhitespace: true,
    files: { "/entry.ts": bunCjsEveryImport, "/dist/lib.cjs": bunCjs.library },
    run: { stdout: bunCjsEveryImportOutput },
  });
  // The file is CommonJS whatever its extension or its package.json says.
  itBundled("bun/BunCjsFileInTypeModulePackage", {
    target: "bun",
    files: {
      "/entry.ts": /* js */ `
        import { add, version } from "lib";
        import { add as addFromMjs } from "./dist/lib.mjs";
        console.log(add(1, 2), version, addFromMjs(2, 3));
      `,
      "/node_modules/lib/package.json": JSON.stringify({ name: "lib", type: "module", main: "./index.js" }),
      "/node_modules/lib/index.js": bunCjs.library,
      "/dist/lib.mjs": bunCjs.library,
    },
    run: { stdout: "3 1.2.3 5" },
  });
  // The first build left this `require()` for run time. The second build sees it.
  itBundled("bun/BunCjsFileExternalRequire", {
    target: "bun",
    files: {
      "/entry.ts": /* js */ `
        import { fromDependency } from "./dist/external.cjs";
        console.log(fromDependency);
      `,
      "/dist/external.cjs": bunCjs.externalRequire,
      "/node_modules/a-dependency/index.js": `exports.dependency = "bundled dependency";`,
    },
    onAfterBundle(api) {
      api.expectFile("/out.js").toContain("bundled dependency");
    },
    run: { stdout: "bundled dependency" },
  });
  itBundled("bun/BunCjsFileEmptyWrapper", {
    target: "bun",
    files: {
      "/entry.ts": /* js */ `
        import "./dist/empty.cjs";
        console.log(JSON.stringify(require("./dist/empty.cjs")));
      `,
      "/dist/empty.cjs": bunCjs.empty,
    },
    run: { stdout: "{}" },
  });
  // A statement that is valid only in a function: the module stays in one.
  itBundled("bun/BunCjsFileTopLevelReturn", {
    target: "bun",
    files: {
      "/entry.ts": /* js */ `
        import * as returned from "./dist/return.cjs";
        console.log(returned.a, returned.b);
      `,
      "/dist/return.cjs": bunCjs.topLevelReturn,
    },
    run: { stdout: "1 undefined" },
  });
  // The module loader passes `import.meta` to a wrapper that has a sixth parameter, and `module` as `this`.
  itBundled("bun/BunCjsFileSixthParameterAndThis", {
    target: "bun",
    files: {
      "/entry.ts": /* js */ `
        import { meta, thisIsModule } from "./lib.cjs";
        console.log(meta, thisIsModule);
      `,
      "/lib.cjs": bunCjsWrapper(
        `"use strict"; exports.meta = typeof importMeta.url; exports.thisIsModule = this === module;`,
        "exports, require, module, __filename, __dirname, importMeta",
      ),
    },
    run: { stdout: "string true" },
  });
  for (const [name, file, error] of [
    ["CodeAfter", bunCjsWrapper(`module.exports = 1;`) + `console.log("after");\n`, codeAfterBunCjsWrapper],
    ["Called", bunCjsWrapper(`module.exports = 1;`).trimEnd() + `();\n`, codeAfterBunCjsWrapper],
    ["OtherParameters", bunCjsWrapper(`c.exports = 1;`, "a, b, c"), notABunCjsWrapper],
    [
      "ArrowFunction",
      `// @bun @bun-cjs\n((exports, require, module, __filename, __dirname) => { module.exports = 1; })\n`,
      notABunCjsWrapper,
    ],
    [
      "TopLevelAwait",
      bunCjsWrapper(`module.exports = await 1;`),
      '"await" can only be used inside an "async" function',
    ],
  ] as const) {
    itBundled(`bun/BunCjsFileRefused-${name}`, {
      target: "bun",
      files: {
        "/entry.ts": `import lib from "./lib.cjs"; console.log(lib);`,
        "/lib.cjs": file,
      },
      bundleErrors: { "/lib.cjs": [error] },
    });
  }
  test("bun/BunCjsFile from a plugin and from the `files` map", async () => {
    using dir = tempDir("bun-cjs-file-virtual", {
      "entry.ts": /* js */ `
        import { add } from "virtual:lib";
        import { version } from "./in-memory.cjs";
        console.log(add(1, 2), version);
      `,
    });
    const build = await Bun.build({
      entrypoints: [join(String(dir), "entry.ts")],
      outdir: join(String(dir), "out"),
      target: "bun",
      files: { [join(String(dir), "in-memory.cjs")]: bunCjs.library },
      plugins: [
        {
          name: "virtual",
          setup(builder) {
            builder.onResolve({ filter: /^virtual:lib$/ }, () => ({ path: "lib", namespace: "virtual" }));
            builder.onLoad({ filter: /.*/, namespace: "virtual" }, () => ({
              contents: bunCjs.library,
              loader: "js",
            }));
          },
        },
      ],
    });
    expect(build.success).toBe(true);
    await using proc = Bun.spawn({
      cmd: [bunExe(), join(String(dir), "out", "entry.js")],
      env: bunEnv,
      stdout: "pipe",
      stderr: "pipe",
    });
    const [stdout, stderr, exitCode] = await Promise.all([proc.stdout.text(), proc.stderr.text(), proc.exited]);
    expect(stderr).toBe("");
    expect(stdout).toBe("3 1.2.3\n");
    expect(exitCode).toBe(0);
  });
  itBundled("bun/BunCjsFileCompileEntryPoint", {
    backend: "cli",
    compile: true,
    files: {
      "/entry.cjs": bunCjsWrapper(`console.log("Hello from", require("node:path").basename("/dist/main.cjs"));`),
    },
    run: { stdout: "Hello from main.cjs", stderr: "" },
  });
  itBundled("bun/BunCjsFileCompileImported", {
    backend: "cli",
    compile: true,
    files: {
      "/entry.ts": /* js */ `
        import { add, version } from "./dist/lib.cjs";
        console.log(add(1, 2), version);
      `,
      "/dist/lib.cjs": bunCjs.library,
    },
    run: { stdout: "3 1.2.3", stderr: "" },
  });
  describe("bun/BunCjsFile with --no-bundle", () => {
    const body = `exports.add = (a, b) => a + b;\nexports.version = "1.2.3";\n`;
    async function noBundle(file: string) {
      using dir = tempDir("bun-cjs-file-no-bundle", { "lib.cjs": file });
      await using proc = Bun.spawn({
        cmd: [bunExe(), "build", "--no-bundle", "--target=bun", "lib.cjs"],
        env: bunEnv,
        cwd: String(dir),
        stdout: "pipe",
        stderr: "pipe",
      });
      const [stdout, stderr, exitCode] = await Promise.all([proc.stdout.text(), proc.stderr.text(), proc.exited]);
      return { stdout, stderr, exitCode };
    }

    test("prints the CommonJS module inside the wrapper", async () => {
      expect(await noBundle(bunCjsWrapper(body))).toEqual({ stdout: body, stderr: "", exitCode: 0 });
    });

    test("fails for a wrapper that is not the one the module loader calls", async () => {
      const { stdout, stderr, exitCode } = await noBundle(bunCjsWrapper("c.exports = 1;", "a, b, c"));
      expect(stderr).toContain(notABunCjsWrapper);
      expect(stdout).toBe("");
      expect(exitCode).toBe(1);
    });
  });
  // Not the wrapper: the file is ordinary source, as before.
  itBundled("bun/BunPragmaIsOrdinarySource", {
    target: "bun",
    files: {
      "/entry.ts": /* js */ `
        import { esm } from "./esm.mjs";
        import plain from "./plain.cjs";
        console.log(esm, plain.plain);
      `,
      "/esm.mjs": `// @bun\nexport const esm = "esm";\n`,
      "/plain.cjs": `// @bun @bun-cjs\nmodule.exports = { plain: "plain" };\n`,
    },
    run: { stdout: "esm plain" },
  });
});
