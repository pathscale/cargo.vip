// Embedded by the Stage 0 driver. Cargo owns all compiler invocations.
import { createHash } from "node:crypto";
import { appendFileSync, closeSync, existsSync, mkdirSync, openSync, readFileSync, readdirSync,
  realpathSync, renameSync, statSync, writeFileSync } from "node:fs";
import { hostname } from "node:os";
import { basename, dirname, isAbsolute, join, resolve, sep } from "node:path";
import { isDeepStrictEqual as equal } from "node:util";

const triple = "aarch64-apple-darwin";
const sha = bytes => createHash("sha256").update(bytes).digest("hex");
const sorted = values => [...values].sort();
const text = file => readFileSync(file, "utf8");
const messages = file => text(file).split(/\r?\n/).filter(Boolean).map(line => JSON.parse(line));
const check = (condition, why) => { if (!condition) throw new Error(why); };
const language = unit => ["language-core", "language-alloc"].includes(unit.key);
const builtins = unit => unit.identity.crate_name === "compiler_builtins";
const bootstrap = unit => language(unit) || builtins(unit);

function options(args) {
  const values = {};
  for (let i = 0; i < args.length; i++) {
    const [flag, ...rest] = args[i].split("=");
    if (["--offline", "--locked", "--release", "--n3-match-bootstrap"].includes(args[i])) {
      values[flag] = true;
    } else {
      check(["--target", "--target-dir", "--manifest-path", "--bin"].includes(flag), "unsupported N3 argument " + args[i]);
      const value = rest.length ? rest.join("=") : args[++i];
      check(value && !value.startsWith("--") && !values[flag], "expected one value for " + flag);
      values[flag] = value;
    }
  }
  for (const flag of ["--locked", "--release", "--target-dir", "--manifest-path", "--bin"]) {
    check(values[flag], "N3 requires " + flag);
  }
  check(values["--target"] === triple, "N3 requires --target " + triple);
  return values;
}

function packageId(id) {
  const url = new URL(id);
  const fragment = decodeURIComponent(url.hash.slice(1));
  const at = fragment.lastIndexOf("@");
  return [at < 0 ? decodeURIComponent(basename(url.pathname)) : fragment.slice(0, at), fragment.slice(at + 1)];
}

function matchUnit(units, target, pkg, features, langs) {
  const [name, version] = packageId(pkg);
  const matches = units.filter(u => {
    const id = u.identity;
    const lang = langs.find(l => l.crate === id.crate_name && u.crate_root === join(l.dir, "src/lib.rs"));
    return name === (lang?.package ?? id.package_name) && (language(u) || version === id.package_version) &&
      (language(u) || (id.logical_root === target.name &&
        (id.package_namespace === "crates.io" || id.package_namespace === pkg.split("#")[0]))) &&
      target.src_path === u.crate_root && target.name === id.logical_target &&
      target.name.replaceAll("-", "_") === id.crate_name && target.edition === id.edition &&
      equal(target.kind, [id.kind === "binary" ? "bin" : "lib"]) && equal(sorted(features), sorted(id.features));
  });
  check(matches.length === 1, "unexpected or ambiguous Cargo unit " + pkg + " " + target.src_path);
  return matches[0];
}

const edgeId = e => JSON.stringify([e.from, e.to, e.extern_name, e.kind, e.role]);
function closure(graph, key) {
  const keys = new Set([key]);
  for (const from of keys) for (const edge of graph.edges) if (edge.from === from) keys.add(edge.to);
  keys.add("language-core");
  keys.add("language-alloc");
  return keys;
}

export function readPlanFiles(dir) {
  const plans = [];
  for (const file of sorted(readdirSync(dir))) {
    const m = /^(unit-\d+)(\.source-graph\.json)?$/.exec(file);
    if (!m) continue;
    const path = m[2] ? join(dir, file) : join(dir, file, "source-graph.json");
    const bytes = readFileSync(path);
    const graph = JSON.parse(bytes);
    check(graph.schema === "eko.source-graph/1" && graph.root === m[1], "graph identity mismatch at " + path);
    const root = graph.units.find(u => u.key === graph.root);
    check(root && !plans.some(p => p.root.key === root.key), "missing or duplicate root at " + path);
    plans.push({ path, hash: sha(bytes), graph, root });
  }
  return plans;
}

export function readPlans(dir, binaryName, langs, matchPins) {
  const plans = readPlanFiles(dir);
  const bins = plans.filter(p => p.root.identity.kind === "binary" && p.root.identity.logical_target === binaryName);
  check(bins.length === 1, "expected one binary graph for " + binaryName);
  const full = bins[0].graph;
  const inventory = new Map(full.units.map(u => [u.key, u]));
  const builtin = full.units.filter(builtins);
  check(inventory.size === full.units.length && builtin.length === 1 &&
    equal(sorted(inventory.keys()), sorted([...plans.map(p => p.root.key), "language-core", "language-alloc"])),
    "binary graph and planned root inventory disagree");
  for (const unit of full.units) {
    const id = unit.identity;
    check(/^[A-Za-z0-9_][A-Za-z0-9_-]*$/.test(id.package_name) && isAbsolute(unit.crate_root) &&
      id.target_triple === triple && id.role === "target" && ["library", "binary"].includes(id.kind) &&
      id.panic_strategy === "abort" && unit.semantics.debug_assertions === false &&
      unit.semantics.overflow_checks === false && equal(unit.semantics.rustflags, ["-Cpanic=abort"]),
      "incompatible plan profile for " + unit.key);
  }
  for (const e of full.edges) {
    check(inventory.has(e.from) && inventory.has(e.to) && e.kind === "rust" && [undefined, "target"].includes(e.role),
      "invalid target dependency in the binary plan");
  }
  for (const l of langs) {
    const u = l.crate === "compiler_builtins" ? builtin[0] : inventory.get("language-" + l.crate);
    check(u?.crate_root === join(l.dir, "src/lib.rs") && u.identity.crate_name === l.crate &&
      (language(u) ? u.identity.package_namespace === "rust-language-source" : u.identity.package_name === l.package),
      "wrong bootstrap source for " + l.crate);
  }
  const languageRoots = ["language-core", "language-alloc"].map(k => {
    const { identity: id, crate_root } = inventory.get(k);
    return { crate: id.crate_name, crate_root, edition: id.edition, panic_strategy: id.panic_strategy,
      target_triple: id.target_triple, cfg: id.cfg };
  });
  for (const p of plans) {
    const keys = closure(full, p.root.key);
    check(equal(sorted(keys), sorted(p.graph.units.map(u => u.key))) &&
      p.graph.units.every(u => equal(u, inventory.get(u.key))) &&
      equal(p.graph.language_roots, languageRoots) &&
      equal(sorted(p.graph.edges.map(edgeId)), sorted(full.edges.filter(e => keys.has(e.from)).map(edgeId))),
      "inconsistent source closure for " + p.root.key);
    if (!matchPins) check(keys.has(builtin[0].key), p.root.key +
      " omits the compiler_builtins compiled for alloc. Use --n3-match-bootstrap to compare a new paired plan.");
  }
  if (matchPins) {
    // The wrapper injects this extern into every ordinary unit. Materialize it in a
    // separate comparison graph, with an explicit compiler_builtins root as before.
    const edges = [...full.edges];
    for (const u of full.units.filter(u => !bootstrap(u))) {
      const existing = edges.filter(e => e.from === u.key && e.extern_name === "compiler_builtins");
      check(existing.every(e => e.to === builtin[0].key), "conflicting compiler_builtins edge for " + u.key);
      if (!existing.length) edges.push({ from: u.key, to: builtin[0].key, extern_name: "compiler_builtins", kind: "rust", role: "target" });
    }
    for (const p of plans) {
      const keys = closure({ edges }, p.root.key);
      p.graph = { ...p.graph, units: full.units.filter(u => keys.has(u.key)), edges: edges.filter(e => keys.has(e.from)) };
    }
  }
  return { plans, binary: bins[0] };
}

// Rust dep-info's first rule lists the actual inputs, including include! and
// include_bytes!. Relative paths belong to the wrapper's recorded working directory.
export function depInputs(bytes, cwd) {
  const rule = bytes.replace(/\\\r?\n/g, " ").split(/\r?\n/).find(line => !line.startsWith("#") && line.includes(": "));
  check(rule, "missing compiler dep-info rule");
  const deps = rule.slice(rule.indexOf(": ") + 2).match(/(?:\\ |[^ \t])+/g) ?? [];
  check(deps.length, "empty compiler dep-info");
  return deps.map(p => resolve(cwd, p.replaceAll("\\ ", " ")));
}

function argsOf(args, flag) {
  return args.flatMap((arg, i) => arg === flag ? [args[i + 1]] :
    arg.startsWith(flag + "=") ? [arg.slice(flag.length + 1)] : []);
}

// The Cargo cfg query uses the codegen, unstable, crate-type, edition and cfg options
// from the actual compile. Metadata and output suffixes only distinguish output files.
function cfgOptions(args) {
  const out = [];
  for (let i = 0; i < args.length; i++) {
    const a = args[i];
    if (["-C", "-Z"].includes(a)) {
      const value = args[++i];
      if (!/^(metadata|extra-filename)=/.test(value)) out.push(a + value);
    } else if (/^-[CZ]/.test(a)) {
      if (!/^-C(metadata|extra-filename)=/.test(a)) out.push(a);
    } else if (["--cfg", "--edition", "--crate-type"].includes(a)) out.push(a, args[++i]);
    else if (/^--(cfg|edition|crate-type)=/.test(a) || a === "-O" || a === "-g") out.push(a);
  }
  return out;
}

function checkCompileProfile(opts, id, key) {
  const values = new Map();
  for (const arg of opts) {
    if (arg === "-O") values.set("opt-level", "2");
    if (arg === "-g") values.set("debuginfo", "2");
    const setting = /^-C([\w-]+)=(.*)$/.exec(arg);
    if (setting) values.set(setting[1], setting[2]);
  }
  const off = ["no", "off", "n", "false", "0"];
  const debug = values.get("debug-assertions");
  check((values.get("opt-level") ?? "0") === "0" && off.includes(debug) &&
    off.includes(values.get("overflow-checks") ?? debug) && ["0", "none"].includes(values.get("debuginfo") ?? "0") &&
    values.get("panic") === "abort" && !values.has("incremental") &&
    equal(argsOf(opts, "--edition"), [id.edition]) &&
    argsOf(opts, "--crate-type").some(t => id.kind === "binary" ? t === "bin" : ["lib", "rlib"].includes(t)),
    "wrong effective compiler profile for " + key);
}

function observedUnits(graph, phases, langs, targetDir, compiler, readCfg, input) {
  const events = new Map();
  for (const { phase, artifacts, compiles } of phases) {
    const pending = new Set(compiles);
    for (const a of artifacts.filter(m => m.reason === "compiler-artifact")) {
      const u = matchUnit(graph.units, a.target, a.package_id, a.features, langs);
      const id = u.identity;
      if (a.fresh === true) {
        check(phase === "package" && events.get(u.key)?.phase === "language", "unaccounted fresh unit " + u.key);
        continue;
      }
      check(a.fresh === false && !events.has(u.key) && phase === (bootstrap(u) ? "language" : "package"),
        "unexpected cold compile " + u.key + " in " + phase);
      const p = a.profile;
      check(p.opt_level === "0" && p.debuginfo === 0 && p.test === false &&
        p.debug_assertions === false && p.overflow_checks === false, "wrong compiled profile for " + u.key);
      const release = join(targetDir, triple, "release");
      check(a.filenames.length && a.filenames.every(f => isAbsolute(f) && resolve(f).startsWith(release + sep) && existsSync(f)) &&
        (id.kind === "binary" ? a.filenames.includes(a.executable) : a.executable === null), "wrong output for " + u.key);
      const matched = [...pending].filter(c => c.compiler === compiler && c.manifest_dir === dirname(a.manifest_path) &&
        equal(argsOf(c.args, "--crate-name"), [id.crate_name]) && c.args.some(arg => resolve(c.cwd, arg) === u.crate_root));
      check(matched.length === 1, "missing or ambiguous executed compiler for " + u.key);
      const [c] = matched;
      pending.delete(c);
      const opts = cfgOptions(c.args);
      checkCompileProfile(opts, id, u.key);
      check(argsOf(c.args, "--emit").some(v => v.split(",").includes("link")) &&
        equal(argsOf(c.args, "--target"), [triple]) && equal(argsOf(c.args, "--sysroot"), ["/dev/null"]),
        "wrong effective compiler options for " + u.key);
      const actual = readCfg(opts);
      const expectedCfg = new Set([...id.cfg, ...a.features.map(f => "feature=" + JSON.stringify(f))]);
      check(equal(sorted(actual), sorted(expectedCfg)), "effective cfg differs from plan for " + u.key +
        ": compiler-only " + JSON.stringify(actual.filter(c => !expectedCfg.has(c))) +
        ", plan-only " + JSON.stringify([...expectedCfg].filter(c => !actual.includes(c))));
      const suffix = c.args.map((arg, i) => arg === "-C" ? "-C" + c.args[i + 1] : arg)
        .find(arg => arg.startsWith("-Cextra-filename="))?.slice("-Cextra-filename=".length);
      const [out] = argsOf(c.args, "--out-dir");
      check(out && resolve(out) === join(release, "deps") && /^-[0-9a-f]+$/.test(suffix), "missing trial output identity for " + u.key);
      const dep = join(out, id.crate_name + suffix + ".d");
      const sources = depInputs(text(dep), c.cwd);
      check(sources.includes(u.crate_root), "dep-info omits crate root for " + u.key);
      for (const file of [dep, a.manifest_path, ...sources]) input(file);
      events.set(u.key, { key: u.key, phase, artifact: a });
    }
    check(!pending.size, "compiler executions without a Cargo artifact in " + phase);
  }
  check(equal(sorted(events.keys()), sorted(graph.units.map(u => u.key))), "incomplete cold closure for " + graph.root);
  return [...events.values()];
}

function checkCargoGraph(cargoGraph, graph, rootKeys, langs, phase) {
  check(cargoGraph.version === 1, "unsupported Cargo unit graph");
  const units = cargoGraph.units.map(c => {
    check(c.mode === "build" && c.platform === triple && c.profile.name === "release" &&
      c.profile.opt_level === "0" && c.profile.debug_assertions === false && c.profile.overflow_checks === false,
      "unmatched Cargo unit profile, platform or mode for " + c.pkg_id);
    return matchUnit(graph.units, c.target, c.pkg_id, c.features, langs);
  });
  check(equal(sorted(cargoGraph.roots.map(i => units[i].key)), sorted(rootKeys)) &&
    new Set(units.map(u => u.key)).size === units.length, "wrong Cargo roots or duplicate unit");
  const ordinary = graph.units.filter(u => !bootstrap(u)).map(u => u.key);
  check(equal(sorted(units.filter(u => !bootstrap(u)).map(u => u.key)), sorted(phase === "package" ? ordinary : [])),
    "Cargo selected a different closure for " + graph.root);
  // The wrapper supplies all three language externs itself. All other edges,
  // including the extern alias and the binary's own library, come from Cargo.
  const projectedEdge = (from, to, alias) => !bootstrap(from) && !language(to) &&
    !(builtins(to) && alias === "compiler_builtins");
  const edges = cargoGraph.units.flatMap((c, i) => c.dependencies
    .filter(d => projectedEdge(units[i], units[d.index], d.extern_crate_name))
    .map(d => [units[i].key, units[d.index].key, d.extern_crate_name]));
  const byKey = new Map(graph.units.map(u => [u.key, u]));
  const expected = phase === "package" ? graph.edges.filter(e => projectedEdge(byKey.get(e.from), byKey.get(e.to), e.extern_name))
    .map(e => [e.from, e.to, e.extern_name]) : [];
  check(equal(sorted(edges.map(e => JSON.stringify(e))), sorted(expected.map(e => JSON.stringify(e)))),
    "Cargo dependency edges differ for " + graph.root);
}

function pinLibraries(artifacts, langs) {
  return langs.map(l => {
    const found = artifacts.filter(a => a.reason === "compiler-artifact" && a.manifest_path === join(l.dir, "Cargo.toml") &&
      a.target.name === l.crate && a.fresh === false);
    check(found.length === 1, "missing cold language artifact for " + l.crate);
    const files = found[0].filenames.filter(f => f.endsWith(".rlib"));
    const rlib = files.find(f => basename(dirname(f)) === "deps") ?? files[0];
    check(rlib && statSync(rlib).isFile(), "missing language rlib for " + l.crate);
    return { ...l, rlib };
  });
}

function toolchainTool(name, env) {
  const rustup = Bun.which("rustup");
  check(rustup, "N3 requires the workspace rustup toolchain");
  const selected = Bun.spawnSync([rustup, "which", name], { env });
  check(selected.exitCode === 0, "rustup which " + name + " failed: " + selected.stderr.toString());
  return realpathSync(selected.stdout.toString().trim());
}

export function collect(job) {
  const opts = options(job.args);
  const { plans, binary } = readPlans(job.plan, opts["--bin"], job.language, opts["--n3-match-bootstrap"]);
  const manifest = realpathSync(opts["--manifest-path"]);
  const targetDir = resolve(realpathSync(dirname(opts["--target-dir"])), basename(opts["--target-dir"]));
  mkdirSync(targetDir); // Exclusive claim. Never adopt, clean or resume an earlier run.
  const logs = join(targetDir, "stage0-logs");
  mkdirSync(logs);
  const driverLog = join(logs, "driver.log");
  const log = line => appendFileSync(driverLog, line + "\n");
  const inputs = new Map();
  const input = path => {
    check(isAbsolute(path), "input path is not absolute: " + path);
    const hash = sha(readFileSync(path));
    check(!inputs.has(path) || inputs.get(path) === hash, "input changed during collection: " + path);
    inputs.set(path, hash);
  };
  const env = { ...process.env, RUSTUP_AUTO_INSTALL: "0", CARGO_INCREMENTAL: "0", CARGO_BUILD_JOBS: "1",
    CARGO_PROFILE_RELEASE_OPT_LEVEL: "0", CARGO_PROFILE_RELEASE_PANIC: "abort", CARGO_PROFILE_RELEASE_DEBUG: "0",
    CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS: "false", CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS: "false",
    RUSTC_WRAPPER: "", RUSTC_WORKSPACE_WRAPPER: "", CARGO_NET_OFFLINE: "true" };
  delete env.CARGO_VIP_N3_JOB;
  const compiler = toolchainTool("rustc", env);
  check(!env.RUSTC || realpathSync(env.RUSTC) === compiler, "RUSTC differs from the selected toolchain executable");
  env.RUSTC = compiler;
  const defaultCargo = toolchainTool("cargo", env);
  const requested = env.CARGO && Bun.which(env.CARGO);
  check(!env.CARGO || requested, "CARGO executable not found");
  // A rustup proxy may be a hard link. Resolve it before recording or executing Cargo.
  const proxy = statSync(Bun.which("rustup"));
  const cargoStat = requested && statSync(requested);
  const cargo = requested && !(cargoStat.dev === proxy.dev && cargoStat.ino === proxy.ino) &&
    realpathSync(requested) !== realpathSync(Bun.which("rustup")) ? realpathSync(requested) : defaultCargo;
  const setup = join(logs, "discovery");
  mkdirSync(setup);
  // Run a Cargo command with file-backed streams so retained diagnostics are complete.
  function run(args, directory, prefix, extra = {}, allowFailure = false) {
    const stdout = prefix + ".stdout", stderr = prefix + ".stderr";
    const out = openSync(stdout, "wx");
    const err = openSync(stderr, "wx");
    let result;
    try {
      result = Bun.spawnSync([cargo, ...job.cargo_config, ...args], { env: { ...env,
        CARGO_BUILD_BUILD_DIR: directory, CARGO_TARGET_DIR: directory, ...extra }, stdout: out, stderr: err });
    } finally { closeSync(out); closeSync(err); }
    log(JSON.stringify({ args, stdout, stderr, exit_code: result.exitCode, signal: result.signalCode }));
    check(!result.signalCode && (result.exitCode === 0 || allowFailure), "Cargo failed, see " + stderr);
    return { stdout, stderr, code: result.exitCode };
  }
  const common = ["--offline", "--locked", "--release", "-j", "1", "--manifest-path", manifest, "--target", triple];
  const graphQuery = { RUSTC_BOOTSTRAP: "1" }; // Cargo's unstable query only, never a measured build.
  const cfgCache = new Map();
  function readCfg(options) {
    const key = JSON.stringify(options);
    if (!cfgCache.has(key)) {
      const r = run(["rustc", "-Z", "unstable-options", "--print", "cfg", ...common, "--bin", opts["--bin"],
        "--", ...options], setup, join(setup, "cfg-" + cfgCache.size), graphQuery);
      cfgCache.set(key, text(r.stdout).trim().split(/\r?\n/));
      input(r.stdout);
    }
    return cfgCache.get(key);
  }
  const bun = realpathSync(process.execPath);
  for (const file of [compiler, cargo, bun, job.driver, manifest, join(dirname(manifest), "Cargo.lock"), ...job.configs]) input(file);
  for (const u of binary.graph.units) input(u.crate_root);
  for (const p of plans) {
    input(p.path);
    check(inputs.get(p.path) === p.hash, "plan changed: " + p.path);
  }
  // Probe the pinned compiler through Cargo in a dependency-free scratch workspace.
  // The real project config is loaded from the driver's working directory. The
  // restricted bootstrap grant names this one generated capability probe target.
  const features = [];
  const probeDir = join(job.language_roots, "probes");
  for (const file of existsSync(probeDir) ? sorted(readdirSync(probeDir)).filter(f => f.endsWith(".rs")) : []) {
    const name = basename(file, ".rs");
    check(/^\w+$/.test(name), "invalid probe name " + name);
    const dir = join(setup, name);
    mkdirSync(dir);
    const source = join(probeDir, file);
    input(source);
    const toml = join(dir, "Cargo.toml");
    writeFileSync(toml, '[workspace]\n[package]\nname="stage0-probe"\nversion="0.0.0"\nedition="2024"\nbuild=false\n[lib]\nname="stage0_probe"\npath=' +
      JSON.stringify(source) + "\n");
    const r = run(["check", "--lib", "--offline", "--release", "--target", triple, "--manifest-path", toml,
      "--message-format=json"], dir, join(dir, "probe"), { RUSTC_BOOTSTRAP: "stage0_probe" }, true);
    const diagnostics = messages(r.stdout);
    check((r.code === 0 && diagnostics.some(m => m.reason === "compiler-artifact" && m.fresh === false &&
      m.manifest_path === toml && m.target.src_path === source)) ||
      (r.code === 101 && diagnostics.some(m => m.reason === "compiler-message" &&
      m.target.src_path === source && m.message.level === "error" && m.message.spans.some(s => s.is_primary))),
      "inconclusive language capability probe, see " + r.stderr);
    features.push({ name, accepted: r.code === 0 });
    for (const file of [toml, r.stdout, r.stderr]) input(file);
  }

  if (opts["--n3-match-bootstrap"]) {
    const dir = join(targetDir, "matched-plan");
    mkdirSync(dir);
    const accepted = features.filter(f => f.accepted).map(f => f.name);
    for (const p of plans) {
      // Stage 0 exposes its accepted capability probes to all three language
      // crates. The comparison must compile those same source branches.
      const cfg = original => sorted(new Set([...original, ...accepted]));
      p.graph.units = p.graph.units.map(u => bootstrap(u) ?
        { ...u, identity: { ...u.identity, cfg: cfg(u.identity.cfg) } } : u);
      p.graph.language_roots = p.graph.language_roots.map(l => ({ ...l, cfg: cfg(l.cfg) }));
      p.root = p.graph.units.find(u => u.key === p.root.key);
      p.path = join(dir, p.root.key + ".source-graph.json");
      writeFileSync(p.path, JSON.stringify(p.graph, null, 2) + "\n", { flag: "wx" });
      input(p.path);
      p.hash = inputs.get(p.path);
    }
  }
  const rows = [];
  const snapshotTime = Date.now() + 1;
  // Select each root inside the original locked workspace. Cargo resolves dependency
  // package selections in that workspace's feature context. Verify that it did so.
  for (const p of plans) {
    const { root, graph } = p;
    const dir = p === binary ? targetDir : join(targetDir, "trials", root.key);
    const trialLogs = join(dir, "stage0-logs");
    if (p !== binary) mkdirSync(trialLogs, { recursive: true });
    const label = root.identity.package_name;
    const base = [...common, "--target-dir", dir];
    const phases = [{ phase: "language", suffix: "lang", select: ["--lib", ...job.language.flatMap(l => ["-p", l.package])],
      roots: graph.units.filter(bootstrap).map(u => u.key) }];
    if (!builtins(root)) phases.push({ phase: "package", suffix: "build", roots: [root.key],
      select: ["-p", label + "@" + root.identity.package_version,
        ...(root.identity.kind === "binary" ? ["--bin", root.identity.logical_target] : ["--lib"])] });
    for (const phase of phases) {
      phase.prefix = join(trialLogs, label + "-" + phase.suffix);
      const query = run(["build", "-Z", "unstable-options", "--unit-graph", ...base, ...phase.select],
        dir, phase.prefix + "-graph", graphQuery);
      checkCargoGraph(JSON.parse(text(query.stdout)), graph, phase.roots, job.language, phase.phase);
      input(query.stdout);
      phase.trace = phase.prefix + "-compiler.jsonl";
      writeFileSync(phase.trace, "", { flag: "wx" });
    }
    let pins = job.language;
    const start = Bun.nanoseconds();
    for (const phase of phases) {
      const spec = { roots: job.language_roots, language: pins, features, observation_log: phase.trace };
      phase.run = run(["build", ...base, ...phase.select, "--message-format=json"], dir, phase.prefix,
        { RUSTC_WRAPPER: job.driver, CARGO_VIP_STAGE0: JSON.stringify(spec) });
      if (phase.phase === "language" && phases.length === 2) pins = pinLibraries(messages(phase.run.stdout), pins);
    }
    const end = Bun.nanoseconds();
    const wall = (end - start) / 1e6;
    check(Number.isFinite(wall) && wall > 0, "invalid monotonic clock interval");
    log(JSON.stringify({ root: root.key, start_ns: start, end_ns: end }));
    const files = new Set();
    const observations = phases.map(phase => {
      for (const file of [phase.run.stdout, phase.run.stderr, phase.trace]) files.add(file);
      return { phase: phase.phase, artifacts: messages(phase.run.stdout), compiles: messages(phase.trace) };
    });
    const timed = observedUnits(graph, observations, job.language, dir, compiler, readCfg, f => files.add(f));
    if (p === binary) check(timed.find(e => e.key === root.key).artifact.manifest_path === manifest,
      "binary was built from a different manifest");
    for (const file of files) {
      if (!file.startsWith(targetDir + sep)) {
        const info = statSync(file);
        check(Math.max(info.mtimeMs, info.ctimeMs) <= snapshotTime, "source changed during collection: " + file);
      }
      input(file);
    }
    rows.push({ root: root.key, graph_sha256: p.hash, crate_root: root.crate_root, identity: root.identity,
      profile: "release", opt_level: 0, panic: "abort", debug_assertions: false, overflow_checks: false,
      scope: "cold-closure", dependencies_prepared: false, link_included: root.identity.kind === "binary",
      target_dir: dir, timed_units: timed, exit_code: 0, wall_ms: wall });
    if (p === binary) {
      const completion = "cargo vip stage0: " + label + " built for " + triple + " against the empty sysroot; logs in " + logs;
      console.log(completion);
      log(completion);
    }
    console.log("cargo vip stage0: recorded " + root.key + " (" + rows.length + "/" + plans.length + ")");
  }
  input(driverLog);
  for (const file of inputs.keys()) input(file);
  const receipt = { schema: "eko.n3-stage0/1", producer: "cargo-vip-stage0-build", host: hostname(), manifest,
    language_roots: job.language_roots, compiler_path: compiler, cargo_path: cargo, driver_path: job.driver, bun_path: bun,
    driver_log: driverLog, target_dir: targetDir, jobs: 1, incremental: false, exit_code: 0,
    language_features: features, inputs: Object.fromEntries(inputs), rows };
  const path = join(targetDir, "reference.json");
  writeFileSync(path + ".tmp", JSON.stringify(receipt) + "\n", { flag: "wx" });
  renameSync(path + ".tmp", path);
  console.log("cargo vip stage0: wrote " + path);
}

if (import.meta.main) {
  try {
    check(process.platform === "darwin" && process.arch === "arm64", "N3 requires a native Apple Silicon Mac");
    collect(JSON.parse(process.env.CARGO_VIP_N3_JOB));
  }
  catch (error) { console.error("cargo vip stage0: " + error.message); process.exitCode = 2; }
}
