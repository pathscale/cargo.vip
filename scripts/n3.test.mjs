import { afterEach, expect, mock, spyOn, test } from "bun:test";
import { appendFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { collect, depInputs, readPlanFiles } from "../src/n3.mjs";

const scratch = [];
afterEach(() => {
  mock.restore();
  for (const dir of scratch.splice(0)) rmSync(dir, { recursive: true, force: true });
});
const read = path => JSON.parse(readFileSync(path));
const write = (path, data = "") => { mkdirSync(dirname(path), { recursive: true }); writeFileSync(path, data); };
const triple = "aarch64-apple-darwin";

// Exercise the collector with independent Cargo graph, wrapper, dep-info and artifact streams.
// No compiler, Cargo process or benchmark host is involved.
function fixture(corrupt = () => {}, extraRoots = 0) {
  const base = realpathSync(mkdtempSync(join(tmpdir(), "n3-producer-")));
  scratch.push(base);
  const repo = join(base, "project"), pkg = "sample";
  const lang = join(base, "bootstrap");
  const dir = join(base, "cold"), plan = join(base, "plan");
  const tools = Object.fromEntries(["rustup", "cargo", "rustc", "driver"].map(k => [k, join(base, "tools", k)]));
  for (const [k, p] of Object.entries(tools)) write(p, k);
  const langs = ["core", "alloc", "compiler_builtins"].map(crate => ({
    crate, package: "eko-" + crate.replaceAll("_", "-"), dir: join(lang, crate), rlib: null,
  }));
  const manifest = join(repo, pkg, "Cargo.toml");
  const configs = [join(repo, ".cargo/config.toml"), join(dirname(manifest), ".cargo/config.toml")];
  for (const p of [manifest, join(dirname(manifest), "Cargo.lock"), ...configs]) write(p);
  const included = join(repo, "a file with spaces");
  write(included, "included bytes");
  const units = [];
  function add(key, name, packageName, crateRoot, kind, features = []) {
    const bootstrap = key.startsWith("language-");
    const id = { package_name: bootstrap ? name : packageName, package_version: bootstrap ? "0.0.0" : "1.0.0",
      package_namespace: bootstrap ? "rust-language-source" : "crates.io", crate_name: name, logical_target: name,
      logical_root: bootstrap ? "library/" + name + "/src/lib.rs" : name, target_triple: triple,
      cfg: ["unix", 'panic="abort"'], role: "target", kind, edition: "2024", panic_strategy: "abort", features };
    const u = { key, crate_root: crateRoot, identity: id, semantics: {
      rustflags: ["-Cpanic=abort"], debug_assertions: false, overflow_checks: false,
    } };
    units.push(u);
    write(crateRoot, key);
    return u;
  }
  const [core, alloc, builtin] = langs.map((l, i) => {
    write(join(l.dir, "Cargo.toml"));
    return add(i === 2 ? "unit-0" : "language-" + l.crate, l.crate, l.package, join(l.dir, "src/lib.rs"), "library");
  });
  const lib = add("unit-1", pkg, pkg, join(dirname(manifest), "src/lib.rs"), "library", ["enabled"]);
  const bin = add("unit-2", pkg, pkg, join(dirname(manifest), "src/bin/" + pkg + ".rs"), "binary", ["enabled"]);
  const deps = Array.from({ length: extraRoots }, (_, i) => {
    const name = "dep" + i, dir = join(repo, name);
    write(join(dir, "Cargo.toml"));
    return add("unit-" + (i + 3), name, name, join(dir, "src/lib.rs"), "library");
  });
  const edge = (from, to) => ({ from: from.key, to: to.key, extern_name: to.identity.crate_name, kind: "rust", role: "target" });
  const edges = [lib, builtin, ...deps].map(u => edge(bin, u));
  for (const root of [builtin, lib, bin, ...deps]) {
    const members = root === bin ? units : [root, core, alloc];
    const graph = { schema: "eko.source-graph/1", root: root.key, units: members, edges: root === bin ? edges : [],
      language_roots: [core, alloc].map(u => ({ crate: u.identity.crate_name, crate_root: u.crate_root,
        target_triple: triple, edition: "2024", panic_strategy: "abort", cfg: u.identity.cfg })) };
    write(join(plan, root.key + ".source-graph.json"), JSON.stringify(graph));
  }
  const job = { args: ["--offline", "--locked", "--release", "--target", triple, "--bin", pkg, "--manifest-path", manifest,
    "--target-dir", dir, "--n3-match-bootstrap"], language: langs, plan, language_roots: lang, driver: tools.driver, configs, cargo_config: [] };
  const calls = [];
  let clock = 0;
  spyOn(Bun, "nanoseconds").mockImplementation(() => clock);
  spyOn(Bun, "which").mockImplementation(cmd => tools[cmd] ?? tools.cargo);
  spyOn(Bun, "spawnSync").mockImplementation(([exe, ...args], { env, stdout }) => {
    if (exe === tools.rustup) return { exitCode: 0, stdout: Buffer.from(tools[args[1]]), stderr: Buffer.alloc(0) };
    expect(exe).toBe(tools.cargo);
    expect(env.RUSTC).toBe(tools.rustc);
    const destination = env.CARGO_TARGET_DIR;
    const result = value => { writeFileSync(stdout, value); return { exitCode: 0 }; };
    if (args[0] === "rustc") {
      clock += 500_000_000;
      expect(args.slice(3, 5)).toEqual(["--print", "cfg"]);
      const cfg = [...core.identity.cfg, ...args.flatMap((a, i) => a === "--cfg" ? [args[i + 1]] : [])];
      return result(cfg.join("\n"));
    }
    if (args[0] === "check") {
      expect(env.RUSTC_BOOTSTRAP).toBe("stage0_probe");
      clock += 500_000_000;
      const toml = args[args.indexOf("--manifest-path") + 1];
      return result(JSON.stringify({ reason: "compiler-artifact", manifest_path: toml, fresh: false,
        target: { src_path: Bun.TOML.parse(readFileSync(toml, "utf8")).lib.path } }));
    }
    expect(args[0]).toBe("build");
    expect(env.CARGO_INCREMENTAL).toBe("0");
    expect(args[args.indexOf("-j") + 1]).toBe("1");
    const language = args.includes(langs[0].package);
    const members = language ? [core, builtin, alloc] : args.includes("--bin") ? [core, builtin, alloc, ...deps, lib, bin] :
      [deps.find(u => args.includes(u.identity.package_name + "@1.0.0")) ?? lib];
    const manifestOf = u => deps.includes(u) ? join(repo, u.identity.package_name, "Cargo.toml") :
      join(langs.find(l => l.crate === u.identity.crate_name)?.dir ?? dirname(manifest), "Cargo.toml");
    const profile = { name: "release", opt_level: "0", debug_assertions: false, overflow_checks: false, debuginfo: 0, test: false };
    const unit = u => {
      const id = u.identity;
      const name = langs.find(l => l.crate === id.crate_name)?.package ?? id.package_name;
      return { pkg_id: "path+file://" + dirname(manifestOf(u)) + "#" + (name === pkg ? "" : name + "@") + "1.0.0",
        mode: "build", platform: triple, target: { name: id.logical_target, src_path: u.crate_root, edition: id.edition,
          kind: [id.kind === "library" ? "lib" : "bin"] }, profile, features: id.features,
        dependencies: (u === bin ? [lib, builtin, ...deps] : u === alloc ? [core, builtin] : u === builtin ? [core] : [])
          .map(dep => ({ index: members.indexOf(dep), extern_crate_name: dep.identity.crate_name })) };
    };
    if (args.includes("--unit-graph")) {
      clock += 500_000_000;
      const graph = { version: 1, roots: language ? [0, 1, 2] : [members.length - 1], units: members.map(unit) };
      corrupt("graph", graph);
      return result(JSON.stringify(graph));
    }
    calls.push({ destination, language });
    clock += language ? 10_000_000 : 20_000_000;
    const spec = JSON.parse(env.CARGO_VIP_STAGE0);
    expect(env.RUSTC_WRAPPER).toBe(tools.driver);
    const events = members.map(u => {
      const id = u.identity, c = unit(u);
      const release = join(destination, triple, "release"), out = join(release, "deps");
      const isBin = u === bin, file = isBin ? join(release, pkg) : join(out, "lib" + id.crate_name + "-abc.rlib");
      const fresh = !language && [core, alloc, builtin].includes(u);
      if (!fresh) {
        if (!language) expect(spec.language.every(l => existsSync(l.rlib))).toBe(true);
        const suffix = isBin ? "-def" : "-abc";
        const dep = join(out, id.crate_name + suffix + ".d");
        write(dep, dep + ": " + u.crate_root + " " + included.replaceAll(" ", "\\ ") + "\n");
        write(file);
        const trace = { compiler: env.RUSTC, manifest_dir: dirname(manifestOf(u)), cwd: repo, args: [
          "--crate-name", id.crate_name, u.crate_root, "--target", triple, "--sysroot", "/dev/null", "-Cpanic=abort",
          "--edition=" + id.edition, "-Cdebug-assertions=off", "--crate-type", isBin ? "bin" : "lib",
          "--emit=dep-info,metadata,link", "-C", "extra-filename=" + suffix, "--out-dir", out,
          ...id.features.flatMap(f => ["--cfg", 'feature="' + f + '"']),
          ...(language ? spec.features.filter(f => f.accepted).flatMap(f => ["--cfg", f.name]) : []),
        ] };
        corrupt("compile", trace);
        appendFileSync(spec.observation_log, JSON.stringify(trace) + "\n");
      }
      const a = { reason: "compiler-artifact", package_id: c.pkg_id, manifest_path: manifestOf(u), fresh,
        profile, target: c.target, features: c.features, filenames: [file], executable: isBin ? file : null };
      corrupt("artifact", a);
      return a;
    });
    return result(events.map(e => JSON.stringify(e)).join("\n"));
  });
  spyOn(console, "log").mockImplementation(() => {});
  return { job, dir, calls, included, plan, tools };
}

test("cold builtins, library and linked binary trials produce independent rows", () => {
  const f = fixture();
  collect(f.job);
  const r = read(join(f.dir, "reference.json"));
  expect(r.compiler_path).toBe(f.tools.rustc);
  expect(r.inputs[f.included]).toBe(new Bun.CryptoHasher("sha256").update("included bytes").digest("hex"));
  expect(new Set(r.rows.map(row => row.target_dir)).size).toBe(3);
  expect(f.calls.map(c => c.language)).toEqual([true, true, false, true, false]);
  expect(r.rows.map(row => row.timed_units.map(e => e.phase))).toEqual([
    ["language", "language", "language"], ["language", "language", "language", "package"],
    ["language", "language", "language", "package", "package"],
  ]);
  expect(r.rows.map(row => row.link_included)).toEqual([false, false, true]);
  expect(r.rows.map(row => row.wall_ms)).toEqual([10, 30, 30]);
  for (const row of r.rows) {
    expect(row.wall_ms).toBeGreaterThan(0);
    expect(row.graph_sha256).toBe(r.inputs[join(f.dir, "matched-plan", row.root + ".source-graph.json")]);
  }
  expect(read(join(f.plan, "unit-1.source-graph.json")).units).toHaveLength(3);
  expect(() => collect(f.job)).toThrow(/exist/i);
});

test("paired bootstrap cfgs are observed and the resulting plan can also run byte for byte", () => {
  const f = fixture();
  write(join(f.job.language_roots, "probes", "example_capability.rs"));
  collect(f.job);
  const paired = join(f.dir, "matched-plan");
  const g = read(join(paired, "unit-0.source-graph.json"));
  expect(g.units.every(u => u.identity.cfg.includes("example_capability"))).toBe(true);
  expect(g.language_roots.every(l => l.cfg.includes("example_capability"))).toBe(true);
  f.job.plan = paired;
  f.job.args.pop();
  f.job.args[f.job.args.indexOf("--target-dir") + 1] += "-strict";
  collect(f.job);
  const strict = read(join(f.dir + "-strict", "reference.json"));
  expect(strict.rows.map(r => r.graph_sha256)).toEqual(read(join(f.dir, "reference.json")).rows.map(r => r.graph_sha256));
});

test("original graph omitting builtins fails before tool discovery", () => {
  const f = fixture();
  f.job.args.pop();
  expect(() => collect(f.job)).toThrow(/omits the compiler_builtins/);
  expect(existsSync(f.dir)).toBe(false);
});

test("64 independent roots keep the complete binary closure and all input graph hashes", () => {
  const f = fixture(undefined, 61);
  collect(f.job);
  const r = read(join(f.dir, "reference.json"));
  expect(r.rows.length).toBe(64);
  expect(r.rows.find(row => row.link_included).timed_units.length).toBe(66);
  for (const row of r.rows) expect(r.inputs[join(f.plan, row.root + ".source-graph.json")]).toHaveLength(64);
});

test("readPlanFiles reads both plan layouts and records graph hashes", () => {
  const f = fixture();
  collect(f.job);
  const plans = readPlanFiles(join(f.dir, "matched-plan"));
  expect(plans).toHaveLength(3);
  expect(plans.map(plan => plan.root.key)).toEqual(["unit-0", "unit-1", "unit-2"]);
  for (const plan of plans) {
    expect(plan.hash).toBe(read(join(f.dir, "reference.json")).inputs[plan.path]);
  }
});

for (const [label, mutate, diagnostic] of [
  ["fresh language output", (kind, x) => { if (kind === "artifact") x.fresh = true; }, /unaccounted fresh|missing cold/],
  ["different executed compiler", (kind, x) => { if (kind === "compile") x.compiler += "-shim"; }, /executed compiler/],
  ["different cfg", (kind, x) => { if (kind === "compile") x.args.push("--cfg", "other"); }, /effective cfg differs/],
  ["overridden optimization", (kind, x) => { if (kind === "compile") x.args.push("-Copt-level=3"); }, /effective compiler profile/],
  ["extra feature", (kind, x) => { if (kind === "artifact") x.features = ["extra"]; }, /unexpected or ambiguous Cargo unit/],
  ["different resolution", (kind, x) => { if (kind === "graph") x.units[0].platform = "host"; }, /platform/],
]) test(label + " prevents receipt publication", () => {
  const f = fixture(mutate);
  expect(() => collect(f.job)).toThrow(diagnostic);
  expect(existsSync(join(f.dir, "reference.json"))).toBe(false);
});

test("dep-info resolves escaped and continued relative inputs against the compiler cwd", () => {
  expect(depInputs("a.d: src/lib.rs data/a\\ b \\\n more.bin\nmore.bin:\n", "/work")).toEqual(
    ["/work/src/lib.rs", "/work/data/a b", "/work/more.bin"]);
  expect(() => depInputs("a.d:\n", "/work")).toThrow();
});
