use crate::cli::Args;
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Options extracted from `cargo vip plan ...` before forwarding Cargo flags to
/// `$CARGO build -Z unstable-options --unit-graph`.
#[derive(Debug, Default)]
pub(super) struct PlanRequest {
    pub(super) emit_source_graph: Option<PathBuf>,
    pub(super) every_unit_root: bool,
    pub(super) language_roots: Option<PathBuf>,
    pub(super) compile_with: Option<PathBuf>,
    pub(super) socket: Option<PathBuf>,
    pub(super) out_dir: Option<PathBuf>,
    pub(super) opt_level: Option<String>,
    pub(super) timing: bool,
    pub(super) cargo_build_args: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct SerializedUnitGraph {
    version: u32,
    units: Vec<SerializedUnit>,
    roots: Vec<usize>,
}

#[derive(Debug, Deserialize)]
struct SerializedUnit {
    pkg_id: String,
    target: SerializedTarget,
    profile: SerializedProfile,
    platform: Option<String>,
    mode: String,
    #[serde(default)]
    features: Vec<String>,
    #[serde(default)]
    dependencies: Vec<SerializedUnitDep>,
}

#[derive(Debug, Deserialize)]
struct SerializedTarget {
    kind: Vec<String>,
    name: String,
    src_path: Option<PathBuf>,
    edition: String,
}

#[derive(Debug, Deserialize)]
struct SerializedProfile {
    name: String,
    opt_level: String,
    debug_assertions: bool,
    overflow_checks: bool,
    #[serde(default)]
    panic: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SerializedUnitDep {
    index: usize,
    extern_crate_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PackageCoords {
    pub(super) namespace: String,
    pub(super) name: String,
    pub(super) version: String,
}

pub(super) fn parse_plan_request(rest: &[String]) -> Result<PlanRequest> {
    let mut request = PlanRequest::default();
    let mut iter = rest.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--emit-source-graph" => {
                request.emit_source_graph = Some(PathBuf::from(next_value(&mut iter, arg)?));
            }
            "--every-unit-root" => request.every_unit_root = true,
            "--language-roots" => {
                request.language_roots = Some(PathBuf::from(next_value(&mut iter, arg)?));
            }
            "--compile-with" | "--compile-with-ekors" => {
                request.compile_with = Some(PathBuf::from(next_value(&mut iter, arg)?));
            }
            "--socket" => {
                request.socket = Some(PathBuf::from(next_value(&mut iter, arg)?));
            }
            "--out-dir" => {
                request.out_dir = Some(PathBuf::from(next_value(&mut iter, arg)?));
            }
            "--opt-level" => {
                request.opt_level = Some(validate_opt_level(&next_value(&mut iter, arg)?)?);
            }
            "--timing" => request.timing = true,
            other => {
                if let Some(value) = other.strip_prefix("--emit-source-graph=") {
                    ensure!(!value.is_empty(), "--emit-source-graph needs a path");
                    request.emit_source_graph = Some(PathBuf::from(value));
                } else if let Some(value) = other.strip_prefix("--language-roots=") {
                    ensure!(!value.is_empty(), "--language-roots needs a path");
                    request.language_roots = Some(PathBuf::from(value));
                } else if let Some(value) = other
                    .strip_prefix("--compile-with=")
                    .or_else(|| other.strip_prefix("--compile-with-ekors="))
                {
                    ensure!(!value.is_empty(), "--compile-with needs an executable path");
                    request.compile_with = Some(PathBuf::from(value));
                } else if let Some(value) = other.strip_prefix("--socket=") {
                    ensure!(!value.is_empty(), "--socket needs a path");
                    request.socket = Some(PathBuf::from(value));
                } else if let Some(value) = other.strip_prefix("--out-dir=") {
                    ensure!(!value.is_empty(), "--out-dir needs a path");
                    request.out_dir = Some(PathBuf::from(value));
                } else if let Some(value) = other.strip_prefix("--opt-level=") {
                    request.opt_level = Some(validate_opt_level(value)?);
                } else {
                    request.cargo_build_args.push(arg.clone());
                }
            }
        }
    }
    if request.compile_with.is_some() {
        ensure!(
            request.socket.is_some() || std::env::var_os("EKOD_SOCKET").is_some(),
            "--socket (or EKOD_SOCKET) is required when --compile-with is used"
        );
        ensure!(
            request.out_dir.is_some(),
            "--out-dir is required when --compile-with is used"
        );
    }
    Ok(request)
}

fn next_value<'a>(iter: &mut impl Iterator<Item = &'a String>, flag: &str) -> Result<String> {
    let value = iter
        .next()
        .with_context(|| format!("missing argument to {flag}"))?;
    ensure!(!value.is_empty(), "empty argument to {flag}");
    Ok(value.clone())
}

fn validate_opt_level(level: &str) -> Result<String> {
    ensure!(
        matches!(level, "O0" | "O1" | "O2" | "O3" | "Os" | "Oz" | "Ofast"),
        "unsupported --opt-level {level}; expected O0, O1, O2, O3, Os, Oz, or Ofast"
    );
    Ok(level.to_owned())
}

pub(super) async fn execute_plan(
    _args: &Args,
    request: &PlanRequest,
    config: &[String],
    envs: Vec<(String, String)>,
) -> Result<()> {
    let cargo_bin = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let host = discover_host_triple(&cargo_bin).await?;
    let manifest_dir = manifest_working_dir(&request.cargo_build_args)?;

    let mut command = tokio::process::Command::new(&cargo_bin);
    command
        .current_dir(&manifest_dir)
        .envs(envs)
        .env("RUSTC_BOOTSTRAP", "1")
        .args(config)
        .arg("build")
        .arg("-Z")
        .arg("unstable-options")
        .arg("--unit-graph")
        .args(&request.cargo_build_args);
    let output = command
        .output()
        .await
        .with_context(|| format!("running `{cargo_bin} build --unit-graph`"))?;
    if !output.stderr.is_empty() {
        use std::io::Write;
        let _ = std::io::stderr().write_all(&output.stderr);
    }
    if !output.status.success() {
        std::process::exit(output.status.code().unwrap_or(1));
    }

    let graph: SerializedUnitGraph =
        serde_json::from_slice(&output.stdout).context("parsing Cargo `--unit-graph` JSON")?;
    ensure!(
        graph.version == 1,
        "unsupported Cargo `--unit-graph` schema version {}",
        graph.version
    );

    print_plan_report(&graph, &host)?;

    if request.emit_source_graph.is_some() || request.compile_with.is_some() {
        let graph_dir = match &request.emit_source_graph {
            Some(dir) => dir.clone(),
            None => request
                .out_dir
                .as_deref()
                .context(
                    "--out-dir is required when --compile-with is used without --emit-source-graph",
                )?
                .join("source-graphs"),
        };
        let language_roots = request
            .language_roots
            .clone()
            .unwrap_or_else(|| infer_language_roots(&graph, &manifest_dir));
        let selected_roots: Vec<usize> = if request.every_unit_root {
            (0..graph.units.len())
                .filter(|&index| graph.units[index].mode != "run-custom-build")
                .collect()
        } else {
            graph.roots.clone()
        };
        let emitted =
            emit_source_graphs(&selected_roots, &graph, &host, &language_roots, &graph_dir)?;
        if let Some(compiler_client) = &request.compile_with {
            let socket =
                match &request.socket {
                    Some(path) => path.clone(),
                    None => PathBuf::from(std::env::var_os("EKOD_SOCKET").context(
                        "--socket or EKOD_SOCKET is required when --compile-with is used",
                    )?),
                };
            let out_dir = request
                .out_dir
                .as_deref()
                .context("--out-dir is required when --compile-with is used")?;
            compile_emitted_graphs(
                compiler_client,
                &socket,
                out_dir,
                request.opt_level.as_deref(),
                request.timing,
                &emitted,
            )
            .await?;
        }
    } else {
        println!("PLAN-ONLY no source-graph emission or compiler execution requested");
    }
    Ok(())
}

async fn discover_host_triple(cargo_bin: &str) -> Result<String> {
    if let Ok(output) = tokio::process::Command::new("rustc")
        .env("RUSTC_WRAPPER", "")
        .arg("-vV")
        .output()
        .await
    {
        if output.status.success() {
            if let Ok(text) = std::str::from_utf8(&output.stdout) {
                if let Some(host) = text.lines().find_map(|line| line.strip_prefix("host: ")) {
                    return Ok(host.trim().to_owned());
                }
            }
        }
    }
    let _ = cargo_bin;
    Ok(default_host_triple().to_owned())
}

const fn default_host_triple() -> &'static str {
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    {
        "aarch64-apple-darwin"
    }
    #[cfg(all(target_arch = "x86_64", target_os = "macos"))]
    {
        "x86_64-apple-darwin"
    }
    #[cfg(all(target_arch = "aarch64", target_os = "linux"))]
    {
        "aarch64-unknown-linux-gnu"
    }
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    {
        "x86_64-unknown-linux-gnu"
    }
    #[cfg(not(any(
        all(target_arch = "aarch64", target_os = "macos"),
        all(target_arch = "x86_64", target_os = "macos"),
        all(target_arch = "aarch64", target_os = "linux"),
        all(target_arch = "x86_64", target_os = "linux"),
    )))]
    {
        "unknown"
    }
}

fn manifest_working_dir(cargo_build_args: &[String]) -> Result<PathBuf> {
    let mut iter = cargo_build_args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--manifest-path" {
            if let Some(path) = iter.next() {
                let canonical = PathBuf::from(path)
                    .canonicalize()
                    .with_context(|| format!("locating manifest `{path}`"))?;
                return Ok(canonical
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .to_path_buf());
            }
        } else if let Some(path) = arg.strip_prefix("--manifest-path=") {
            let canonical = PathBuf::from(path)
                .canonicalize()
                .with_context(|| format!("locating manifest `{path}`"))?;
            return Ok(canonical
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf());
        }
    }
    std::env::current_dir().context("getting current directory")
}

/// Infer `<bootstrap>` when a configured `core` library unit lives at `<bootstrap>/core/src/lib.rs`.
fn infer_language_roots(graph: &SerializedUnitGraph, workspace_dir: &Path) -> PathBuf {
    for unit in &graph.units {
        if target_kind_str(&unit.target) == "library" && crate_name(&unit.target) == "core" {
            if let Some(src_path) = &unit.target.src_path {
                if let Some(core_dir) = src_path.parent().and_then(Path::parent) {
                    if core_dir.file_name().is_some_and(|name| name == "core") {
                        if let Some(bootstrap) = core_dir.parent() {
                            return bootstrap.to_path_buf();
                        }
                    }
                }
            }
        }
    }
    workspace_dir.join("bootstrap")
}

pub(super) fn parse_pkg_id(pkg_id: &str) -> Result<PackageCoords> {
    let (location, fragment) = pkg_id
        .split_once('#')
        .with_context(|| format!("unexpected Cargo PackageIdSpec `{pkg_id}`"))?;
    let namespace = if location.starts_with("registry+") {
        "crates.io".to_owned()
    } else {
        location.to_owned()
    };
    if let Some((name, version)) = fragment.split_once('@') {
        ensure!(
            !name.is_empty() && !version.is_empty(),
            "malformed Cargo PackageIdSpec `{pkg_id}`"
        );
        return Ok(PackageCoords {
            namespace,
            name: name.to_owned(),
            version: version.to_owned(),
        });
    }
    let trimmed = location.trim_end_matches('/');
    let name = trimmed
        .rsplit('/')
        .next()
        .filter(|segment| !segment.is_empty())
        .with_context(|| format!("missing package name in Cargo PackageIdSpec `{pkg_id}`"))?;
    ensure!(
        !fragment.is_empty(),
        "missing package version in Cargo PackageIdSpec `{pkg_id}`"
    );
    Ok(PackageCoords {
        namespace,
        name: name.to_owned(),
        version: fragment.to_owned(),
    })
}

fn crate_name(target: &SerializedTarget) -> String {
    target.name.replace('-', "_")
}

fn target_kind_str(target: &SerializedTarget) -> &'static str {
    let has = |wanted: &str| target.kind.iter().any(|kind| kind == wanted);
    if has("custom-build") {
        "build-script"
    } else if has("bin") {
        "binary"
    } else if has("proc-macro") {
        "proc-macro"
    } else if has("lib") || has("rlib") || has("dylib") || has("cdylib") || has("staticlib") {
        "library"
    } else if has("test") {
        "test"
    } else if has("bench") {
        "bench"
    } else if has("example") {
        "example"
    } else {
        "library"
    }
}

fn unit_role_and_triple(unit: &SerializedUnit, host: &str) -> (&'static str, String) {
    match &unit.platform {
        None => ("host", host.to_owned()),
        Some(triple) => ("target", triple.clone()),
    }
}

fn mode_label(mode: &str) -> &'static str {
    match mode {
        "check" => "Check",
        "test" => "Test",
        "doctest" => "Doctest",
        "doc" => "Doc",
        "docscrape" => "Docscrape",
        "run-custom-build" => "RunCustomBuild",
        _ => "Build",
    }
}

fn kind_label(unit: &SerializedUnit) -> String {
    match &unit.platform {
        None => "Host".to_owned(),
        Some(triple) => format!("Target(CompileTarget {{ name: {triple:?} }})"),
    }
}

fn sorted_features(unit: &SerializedUnit) -> BTreeSet<&str> {
    unit.features.iter().map(String::as_str).collect()
}

fn unit_summary(unit: &SerializedUnit) -> Result<String> {
    let pkg = parse_pkg_id(&unit.pkg_id)?;
    Ok(format!(
        "package={} target={} mode={} kind={} features={:?} profile={} opt={} debug_assertions={}",
        pkg.name,
        unit.target.name,
        mode_label(&unit.mode),
        kind_label(unit),
        sorted_features(unit),
        unit.profile.name,
        unit.profile.opt_level,
        unit.profile.debug_assertions,
    ))
}

fn print_plan_report(graph: &SerializedUnitGraph, host: &str) -> Result<()> {
    println!(
        "GRAPH roots={} units={} host={host}",
        graph.roots.len(),
        graph.units.len()
    );
    for &root_idx in &graph.roots {
        if let Some(root) = graph.units.get(root_idx) {
            println!("ROOT {}", unit_summary(root)?);
        }
    }
    for unit in &graph.units {
        println!("UNIT {}", unit_summary(unit)?);
        for dep in &unit.dependencies {
            if let Some(dep_unit) = graph.units.get(dep.index) {
                let dep_pkg = parse_pkg_id(&dep_unit.pkg_id)?;
                println!(
                    "  EDGE alias={} package={} target={} mode={} kind={} features={:?}",
                    dep.extern_crate_name,
                    dep_pkg.name,
                    dep_unit.target.name,
                    mode_label(&dep_unit.mode),
                    kind_label(dep_unit),
                    sorted_features(dep_unit),
                );
            }
        }
    }
    Ok(())
}

fn unit_key(index: usize) -> String {
    format!("unit-{index}")
}

fn topo_closure(root: usize, graph: &SerializedUnitGraph) -> Vec<usize> {
    fn visit(
        index: usize,
        graph: &SerializedUnitGraph,
        visited: &mut HashSet<usize>,
        order: &mut Vec<usize>,
    ) {
        if !visited.insert(index) {
            return;
        }
        if let Some(unit) = graph.units.get(index) {
            let mut deps: Vec<usize> = unit.dependencies.iter().map(|dep| dep.index).collect();
            deps.sort_by_key(|&dep_idx| unit_key(dep_idx));
            for dep_idx in deps {
                visit(dep_idx, graph, visited, order);
            }
        }
        order.push(index);
    }

    let mut visited = HashSet::new();
    let mut order = Vec::new();
    visit(root, graph, &mut visited, &mut order);
    order
}

fn build_language_roots(
    root_unit: &SerializedUnit,
    bootstrap_dir: &Path,
    closure: &[usize],
    graph: &SerializedUnitGraph,
    host: &str,
) -> Result<(Vec<Value>, HashSet<usize>)> {
    let (root_role, root_triple) = unit_role_and_triple(root_unit, host);
    let root_panic = effective_panic_strategy(root_unit);
    let mut roots = Vec::new();
    let mut language_units = HashSet::new();
    for language_name in ["core", "alloc"] {
        let candidate = bootstrap_dir.join(language_name).join("src/lib.rs");
        let Ok(wanted) = candidate.canonicalize() else {
            continue;
        };
        let mut matches = closure.iter().copied().filter(|&index| {
            let unit = &graph.units[index];
            target_kind_str(&unit.target) == "library"
                && crate_name(&unit.target) == language_name
                && unit_role_and_triple(unit, host) == (root_role, root_triple.clone())
                && effective_panic_strategy(unit) == root_panic
                && unit
                    .target
                    .src_path
                    .as_deref()
                    .and_then(|path| path.canonicalize().ok())
                    .as_deref()
                    == Some(wanted.as_path())
        });
        let Some(matched_idx) = matches.next() else {
            continue;
        };
        ensure!(
            matches.next().is_none(),
            "more than one configured `{language_name}` unit in one closure"
        );
        language_units.insert(matched_idx);
        let unit = &graph.units[matched_idx];
        let (_, triple) = unit_role_and_triple(unit, host);
        let panic_strategy = effective_panic_strategy(unit);
        roots.push(json!({
            "crate": language_name,
            "crate_root": unit
                .target
                .src_path
                .as_deref()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
            "edition": unit.target.edition,
            "panic_strategy": panic_strategy,
            "target_triple": triple,
            "cfg": []
        }));
    }
    Ok((roots, language_units))
}

fn effective_panic_strategy(unit: &SerializedUnit) -> &str {
    match unit.profile.panic.as_deref() {
        Some("unwind") => "unwind",
        Some("immediate-abort") => "immediate-abort",
        _ => "abort",
    }
}

#[cfg(test)]
pub(super) fn emit_source_graphs_from_json(
    unit_graph_json: &[u8],
    every_unit_root: bool,
    host: &str,
    language_roots: Option<&Path>,
    out_dir: &Path,
) -> Result<Vec<(String, PathBuf)>> {
    let graph: SerializedUnitGraph =
        serde_json::from_slice(unit_graph_json).context("parsing Cargo `--unit-graph` JSON")?;
    ensure!(
        graph.version == 1,
        "unsupported Cargo `--unit-graph` schema version {}",
        graph.version
    );
    let inferred =
        language_roots.map_or_else(|| infer_language_roots(&graph, out_dir), Path::to_path_buf);
    let selected_roots: Vec<usize> = if every_unit_root {
        (0..graph.units.len())
            .filter(|&index| graph.units[index].mode != "run-custom-build")
            .collect()
    } else {
        graph.roots.clone()
    };
    emit_source_graphs(&selected_roots, &graph, host, &inferred, out_dir)
}

#[allow(clippy::too_many_lines)]
fn emit_source_graphs(
    roots: &[usize],
    graph: &SerializedUnitGraph,
    host: &str,
    bootstrap_dir: &Path,
    out_dir: &Path,
) -> Result<Vec<(String, PathBuf)>> {
    fs::create_dir_all(out_dir).with_context(|| {
        format!(
            "creating source-graph output directory {}",
            out_dir.display()
        )
    })?;
    let mut sorted_roots: Vec<usize> = roots.to_vec();
    sorted_roots.sort_by_key(|&idx| unit_key(idx));

    let mut emitted = Vec::new();
    for root_idx in sorted_roots {
        let root_unit = graph
            .units
            .get(root_idx)
            .with_context(|| format!("root unit index {root_idx} out of bounds"))?;
        let root_key = unit_key(root_idx);
        if roots.len() > 1 && target_kind_str(&root_unit.target) == "proc-macro" {
            let root_pkg = parse_pkg_id(&root_unit.pkg_id)?;
            println!(
                "SOURCE-GRAPH-SKIPPED root={root_key} package={} reason=proc-macro-unit",
                root_pkg.name
            );
            continue;
        }
        let closure = topo_closure(root_idx, graph);
        let (mut language_roots, language_units) =
            build_language_roots(root_unit, bootstrap_dir, &closure, graph, host)?;
        if language_units.contains(&root_idx) {
            let root_pkg = parse_pkg_id(&root_unit.pkg_id)?;
            println!(
                "SOURCE-GRAPH-SKIPPED root={root_key} package={} reason=language-unit",
                root_pkg.name
            );
            continue;
        }

        let mut units_json = Vec::with_capacity(closure.len());
        let mut edges_json = Vec::new();
        let mut identities = HashMap::<String, usize>::new();

        for &unit_idx in &closure {
            let unit = &graph.units[unit_idx];
            if unit.mode == "run-custom-build" {
                continue;
            }
            let key = unit_key(unit_idx);
            let (role, triple) = unit_role_and_triple(unit, host);
            let pkg = parse_pkg_id(&unit.pkg_id)?;
            let crate_root = unit
                .target
                .src_path
                .as_deref()
                .map(|path| path.display().to_string())
                .unwrap_or_default();
            let features: Vec<String> = sorted_features(unit)
                .into_iter()
                .map(str::to_owned)
                .collect();
            let panic_strategy = effective_panic_strategy(unit);
            let rustflags = if panic_strategy == "abort" {
                vec!["-Cpanic=abort".to_owned()]
            } else {
                Vec::new()
            };
            let projected = json!({
                "key": key,
                "identity": {
                    "package_namespace": pkg.namespace,
                    "package_name": pkg.name,
                    "package_version": pkg.version,
                    "crate_name": crate_name(&unit.target),
                    "logical_target": unit.target.name,
                    "logical_root": unit.target.name,
                    "kind": target_kind_str(&unit.target),
                    "role": role,
                    "target_triple": triple,
                    "edition": unit.target.edition,
                    "panic_strategy": panic_strategy,
                    "features": features,
                    "cfg": []
                },
                "crate_root": crate_root,
                "generator": "none",
                "semantics": {
                    "debug_assertions": unit.profile.debug_assertions,
                    "overflow_checks": unit.profile.overflow_checks,
                    "rustflags": rustflags
                }
            });
            if let Some(previous) = identities.insert(projected["identity"].to_string(), unit_idx) {
                ensure!(
                    previous == unit_idx,
                    "distinct Cargo units {} and {} collapse to one source identity; refusing lossy projection",
                    unit_key(previous),
                    key
                );
            }
            units_json.push(projected);

            let mut sorted_deps: Vec<&SerializedUnitDep> = unit.dependencies.iter().collect();
            sorted_deps.sort_by_key(|dep| (dep.extern_crate_name.clone(), unit_key(dep.index)));
            for dep in sorted_deps {
                if language_units.contains(&unit_idx) || language_units.contains(&dep.index) {
                    continue;
                }
                let dep_unit = graph.units.get(dep.index).with_context(|| {
                    format!("dependency unit index {} out of bounds", dep.index)
                })?;
                if dep_unit.mode == "run-custom-build" {
                    for build_dep in &dep_unit.dependencies {
                        if language_units.contains(&build_dep.index) {
                            continue;
                        }
                        let build_unit = graph.units.get(build_dep.index).with_context(|| {
                            format!("dependency unit index {} out of bounds", build_dep.index)
                        })?;
                        if build_unit.mode == "build"
                            && target_kind_str(&build_unit.target) == "build-script"
                        {
                            edges_json.push(json!({
                                "from": key,
                                "extern_name": dep.extern_crate_name,
                                "to": unit_key(build_dep.index),
                                "kind": "build",
                                "role": "host"
                            }));
                        }
                    }
                    continue;
                }
                let (dep_role, _) = unit_role_and_triple(dep_unit, host);
                let (edge_kind, edge_role) = if target_kind_str(&dep_unit.target) == "proc-macro" {
                    ("proc-macro", "host")
                } else {
                    ("rust", dep_role)
                };
                edges_json.push(json!({
                    "from": key,
                    "extern_name": dep.extern_crate_name,
                    "to": unit_key(dep.index),
                    "kind": edge_kind,
                    "role": edge_role
                }));
            }
        }

        let core_lib = bootstrap_dir.join("core/src/lib.rs");
        let alloc_lib = bootstrap_dir.join("alloc/src/lib.rs");
        if language_roots.is_empty() && core_lib.is_file() && alloc_lib.is_file() {
            let (root_role, root_triple) = unit_role_and_triple(root_unit, host);
            let root_panic = effective_panic_strategy(root_unit);
            let rustflags: Vec<String> = if root_panic == "abort" {
                vec!["-Cpanic=abort".to_owned()]
            } else {
                Vec::new()
            };

            language_roots.push(json!({
                "crate": "core",
                "crate_root": core_lib.display().to_string(),
                "edition": "2024",
                "panic_strategy": root_panic,
                "target_triple": root_triple,
                "cfg": []
            }));
            language_roots.push(json!({
                "crate": "alloc",
                "crate_root": alloc_lib.display().to_string(),
                "edition": "2024",
                "panic_strategy": root_panic,
                "target_triple": root_triple,
                "cfg": []
            }));

            let make_sysroot_unit = |key: &str,
                                     pkg_name: &str,
                                     crate_name: &str,
                                     crate_root: &Path,
                                     role: &str,
                                     triple: &str,
                                     features: Vec<&str>,
                                     cfg: Vec<&str>| {
                json!({
                    "key": key,
                    "identity": {
                        "package_namespace": "ps-rust-stdlib",
                        "package_name": pkg_name,
                        "package_version": "0.0.0",
                        "crate_name": crate_name,
                        "logical_target": pkg_name,
                        "logical_root": pkg_name,
                        "kind": "library",
                        "role": role,
                        "target_triple": triple,
                        "edition": "2024",
                        "panic_strategy": root_panic,
                        "features": features,
                        "cfg": cfg
                    },
                    "crate_root": crate_root.display().to_string(),
                    "generator": "none",
                    "semantics": {
                        "debug_assertions": root_unit.profile.debug_assertions,
                        "overflow_checks": root_unit.profile.overflow_checks,
                        "rustflags": rustflags.clone()
                    }
                })
            };

            units_json.push(make_sysroot_unit(
                "sysroot-core",
                "core",
                "core",
                &core_lib,
                root_role,
                &root_triple,
                vec![],
                vec![],
            ));
            units_json.push(make_sysroot_unit(
                "sysroot-alloc",
                "alloc",
                "alloc",
                &alloc_lib,
                root_role,
                &root_triple,
                vec![],
                vec![],
            ));

            let eko_pm_lib = bootstrap_dir.join("eko_proc_macro/src/lib.rs");
            if eko_pm_lib.is_file() {
                let pm_keys: Vec<String> = units_json
                    .iter()
                    .filter(|u| u["identity"]["kind"].as_str() == Some("proc-macro"))
                    .filter_map(|u| u["key"].as_str().map(str::to_owned))
                    .collect();
                if !pm_keys.is_empty() {
                    units_json.push(json!({
                        "key": "sysroot-proc-macro",
                        "identity": {
                            "package_namespace": "ps-rust-stdlib",
                            "package_name": "proc_macro",
                            "package_version": "0.0.0",
                            "crate_name": "proc_macro",
                            "logical_target": "proc_macro",
                            "logical_root": "proc_macro",
                            "kind": "library",
                            "role": "host",
                            "target_triple": host,
                            "edition": "2024",
                            "panic_strategy": "abort",
                            "features": [],
                            "cfg": []
                        },
                        "crate_root": eko_pm_lib.display().to_string(),
                        "generator": "none",
                        "semantics": {
                            "debug_assertions": root_unit.profile.debug_assertions,
                            "overflow_checks": root_unit.profile.overflow_checks,
                            "rustflags": ["-Cpanic=abort"]
                        }
                    }));
                    for pm_key in pm_keys {
                        edges_json.push(json!({
                            "from": pm_key,
                            "extern_name": "proc_macro",
                            "to": "sysroot-proc-macro",
                            "kind": "rust",
                            "role": "host"
                        }));
                    }
                }
            }

            let std_lib = bootstrap_dir.join("std/src/lib.rs");
            let std_detect_lib = bootstrap_dir.join("std_detect/src/lib.rs");
            let unwind_lib = bootstrap_dir.join("unwind/src/lib.rs");
            let panic_abort_lib = bootstrap_dir.join("panic_abort/src/lib.rs");
            let rsw_core_lib = bootstrap_dir.join("rustc-std-workspace-core/lib.rs");
            let rsw_alloc_lib = bootstrap_dir.join("rustc-std-workspace-alloc/lib.rs");
            let cb_lib = bootstrap_dir.join("compiler-builtins/compiler-builtins/src/lib.rs");
            if std_lib.is_file()
                && std_detect_lib.is_file()
                && unwind_lib.is_file()
                && panic_abort_lib.is_file()
                && rsw_core_lib.is_file()
                && rsw_alloc_lib.is_file()
                && cb_lib.is_file()
            {
                if let (Some(libc_lib), Some(hashbrown_lib), Some(cfg_if_lib), Some(demangle_lib)) = (
                    find_cargo_registry_crate("libc-0.2."),
                    find_cargo_registry_crate("hashbrown-"),
                    find_cargo_registry_crate("cfg-if-1."),
                    find_cargo_registry_crate("rustc-demangle-0.1."),
                ) {
                    let non_sysroot_keys: Vec<String> = units_json
                        .iter()
                        .filter(|u| {
                            u["identity"]["package_namespace"].as_str() != Some("ps-rust-stdlib")
                                && u["identity"]["role"].as_str() == Some(root_role)
                                && u["identity"]["kind"].as_str() != Some("proc-macro")
                        })
                        .filter_map(|u| u["key"].as_str().map(str::to_owned))
                        .collect();

                    units_json.push(make_sysroot_unit(
                        "sysroot-std",
                        "std",
                        "std",
                        &std_lib,
                        root_role,
                        &root_triple,
                        vec![],
                        vec!["backtrace_in_libstd"],
                    ));
                    units_json.push(make_sysroot_unit(
                        "sysroot-std-detect",
                        "std_detect",
                        "std_detect",
                        &std_detect_lib,
                        root_role,
                        &root_triple,
                        vec![],
                        vec![],
                    ));
                    units_json.push(make_sysroot_unit(
                        "sysroot-unwind",
                        "unwind",
                        "unwind",
                        &unwind_lib,
                        root_role,
                        &root_triple,
                        vec![],
                        vec![],
                    ));
                    units_json.push(make_sysroot_unit(
                        "sysroot-panic-abort",
                        "panic_abort",
                        "panic_abort",
                        &panic_abort_lib,
                        root_role,
                        &root_triple,
                        vec![],
                        vec![],
                    ));
                    units_json.push(make_sysroot_unit(
                        "sysroot-rustc-std-workspace-core",
                        "rustc-std-workspace-core",
                        "rustc_std_workspace_core",
                        &rsw_core_lib,
                        root_role,
                        &root_triple,
                        vec![],
                        vec![],
                    ));
                    units_json.push(make_sysroot_unit(
                        "sysroot-rustc-std-workspace-alloc",
                        "rustc-std-workspace-alloc",
                        "rustc_std_workspace_alloc",
                        &rsw_alloc_lib,
                        root_role,
                        &root_triple,
                        vec![],
                        vec![],
                    ));
                    units_json.push(make_sysroot_unit(
                        "sysroot-compiler-builtins",
                        "compiler_builtins",
                        "compiler_builtins",
                        &cb_lib,
                        root_role,
                        &root_triple,
                        vec!["arch", "compiler-builtins", "default", "unmangled-names"],
                        vec![],
                    ));
                    units_json.push(make_sysroot_unit(
                        "sysroot-libc",
                        "libc",
                        "libc",
                        &libc_lib,
                        root_role,
                        &root_triple,
                        vec!["align", "rustc-dep-of-std"],
                        vec![],
                    ));
                    units_json.push(make_sysroot_unit(
                        "sysroot-hashbrown",
                        "hashbrown",
                        "hashbrown",
                        &hashbrown_lib,
                        root_role,
                        &root_triple,
                        vec![
                            "alloc",
                            "core",
                            "nightly",
                            "rustc-dep-of-std",
                            "rustc-internal-api",
                        ],
                        vec![],
                    ));
                    units_json.push(make_sysroot_unit(
                        "sysroot-cfg-if",
                        "cfg-if",
                        "cfg_if",
                        &cfg_if_lib,
                        root_role,
                        &root_triple,
                        vec!["core", "rustc-dep-of-std"],
                        vec![],
                    ));
                    units_json.push(make_sysroot_unit(
                        "sysroot-rustc-demangle",
                        "rustc-demangle",
                        "rustc_demangle",
                        &demangle_lib,
                        root_role,
                        &root_triple,
                        vec!["core", "rustc-dep-of-std"],
                        vec![],
                    ));

                    for (from, extern_name, to) in [
                        ("sysroot-std", "core", "sysroot-core"),
                        ("sysroot-std", "alloc", "sysroot-alloc"),
                        ("sysroot-std", "libc", "sysroot-libc"),
                        ("sysroot-std", "hashbrown", "sysroot-hashbrown"),
                        ("sysroot-std", "cfg_if", "sysroot-cfg-if"),
                        ("sysroot-std", "rustc_demangle", "sysroot-rustc-demangle"),
                        ("sysroot-std", "std_detect", "sysroot-std-detect"),
                        ("sysroot-std", "unwind", "sysroot-unwind"),
                        ("sysroot-std", "panic_abort", "sysroot-panic-abort"),
                        (
                            "sysroot-rustc-std-workspace-core",
                            "core",
                            "sysroot-core",
                        ),
                        (
                            "sysroot-rustc-std-workspace-alloc",
                            "alloc",
                            "sysroot-alloc",
                        ),
                        (
                            "sysroot-compiler-builtins",
                            "core",
                            "sysroot-rustc-std-workspace-core",
                        ),
                        ("sysroot-libc", "core", "sysroot-rustc-std-workspace-core"),
                        ("sysroot-hashbrown", "core", "sysroot-rustc-std-workspace-core"),
                        (
                            "sysroot-hashbrown",
                            "alloc",
                            "sysroot-rustc-std-workspace-alloc",
                        ),
                        ("sysroot-cfg-if", "core", "sysroot-rustc-std-workspace-core"),
                        (
                            "sysroot-rustc-demangle",
                            "core",
                            "sysroot-rustc-std-workspace-core",
                        ),
                    ] {
                        edges_json.push(json!({
                            "from": from,
                            "extern_name": extern_name,
                            "to": to,
                            "kind": "rust",
                            "role": root_role
                        }));
                    }

                    for u_key in non_sysroot_keys {
                        edges_json.push(json!({
                            "from": u_key,
                            "extern_name": "std",
                            "to": "sysroot-std",
                            "kind": "rust",
                            "role": root_role
                        }));
                    }
                }
            }
        }

        let source_graph = json!({
            "schema": "eko.source-graph/1",
            "root": root_key,
            "units": units_json,
            "edges": edges_json,
            "language_roots": language_roots,
        });
        let safe_name = root_key.replace(['/', ':', '@'], "_");
        let graph_path = out_dir.join(format!("{safe_name}.source-graph.json"));
        let body = serde_json::to_string_pretty(&source_graph)? + "\n";
        fs::write(&graph_path, body)
            .with_context(|| format!("writing source-graph {}", graph_path.display()))?;
        println!("SOURCE-GRAPH root={root_key} path={}", graph_path.display());
        emitted.push((root_key, graph_path));
    }
    Ok(emitted)
}

fn toon_cells(line: &str) -> Result<Vec<String>> {
    let bytes = line.as_bytes();
    let mut cells = Vec::new();
    let mut at = 0;
    loop {
        if bytes.get(at) == Some(&b'"') {
            let start = at;
            at += 1;
            let mut escaped = false;
            let mut closed = false;
            while at < bytes.len() {
                let byte = bytes[at];
                at += 1;
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    closed = true;
                    break;
                }
            }
            ensure!(closed, "unterminated function_objects quoted cell");
            cells.push(serde_json::from_str::<String>(&line[start..at])?);
        } else {
            let end = line[at..].find(',').map_or(line.len(), |end| at + end);
            cells.push(line[at..end].to_owned());
            at = end;
        }
        if at == bytes.len() {
            break;
        }
        ensure!(bytes[at] == b',', "invalid function_objects delimiter");
        at += 1;
        if at == bytes.len() {
            cells.push(String::new());
            break;
        }
    }
    Ok(cells)
}

fn parse_pack_object_location(cell: &str) -> Result<(&Path, u64, u64)> {
    let (pack_raw, range_raw) = cell
        .rsplit_once('#')
        .context("reported function object path must be <pack path>#<offset>+<len>")?;
    let (offset_raw, len_raw) = range_raw
        .split_once('+')
        .context("reported function object range must be <offset>+<len>")?;
    let byte_offset: u64 = offset_raw
        .parse()
        .context("invalid function object pack offset")?;
    let byte_len: u64 = len_raw
        .parse()
        .context("invalid function object pack length")?;
    ensure!(
        byte_offset >= 64 && byte_offset % 16 == 0 && byte_len > 0,
        "invalid function object pack byte range {byte_offset}+{byte_len}"
    );
    let pack_path = Path::new(pack_raw);
    ensure!(
        pack_path.is_absolute() && pack_path.extension().is_some_and(|ext| ext == "pack"),
        "reported function object pack path must be an absolute .pack file"
    );
    Ok((pack_path, byte_offset, byte_len))
}

fn reported_function_objects(stdout: &[u8]) -> Result<usize> {
    let text = std::str::from_utf8(stdout).context("compiler stdout is not valid UTF-8")?;
    let lines = text.lines().collect::<Vec<_>>();
    for (index, line) in lines.iter().enumerate() {
        let Some(header) = line.strip_prefix("function_objects[") else {
            continue;
        };
        let (count_raw, fields) = header
            .split_once("]{")
            .context("malformed function_objects header")?;
        let count: usize = count_raw
            .parse()
            .context("invalid function_objects count")?;
        ensure!(count <= 1_000_000, "function_objects count bound exceeded");
        let fields = fields
            .strip_suffix("}:")
            .context("malformed function_objects columns")?
            .split(',')
            .collect::<Vec<_>>();
        let path_col = fields
            .iter()
            .position(|field| *field == "path")
            .context("function_objects table has no path column")?;
        for offset in 1..=count {
            let row = lines
                .get(index + offset)
                .context("truncated function_objects table")?
                .strip_prefix("  ")
                .context("invalid function_objects row")?;
            let values = toon_cells(row)?;
            ensure!(values.len() == fields.len(), "invalid function_objects row width");
            parse_pack_object_location(&values[path_col])?;
        }
        return Ok(count);
    }
    bail!("missing function_objects table in compiler receipt")
}

async fn compile_emitted_graphs(
    compiler_client: &Path,
    socket: &Path,
    out_dir: &Path,
    opt_level: Option<&str>,
    timing: bool,
    emitted: &[(String, PathBuf)],
) -> Result<()> {
    fs::create_dir_all(out_dir)
        .with_context(|| format!("creating compile output directory {}", out_dir.display()))?;
    let mut rows = Vec::with_capacity(emitted.len());
    let mut failures = Vec::new();

    for (root_key, graph_path) in emitted {
        let safe_name = root_key.replace(['/', ':', '@'], "_");
        let obj_dir = out_dir.join(format!("obj-{safe_name}"));
        fs::create_dir(&obj_dir).with_context(|| {
            format!(
                "creating fresh object directory {}; use a fresh --out-dir to avoid counting stale objects",
                obj_dir.display()
            )
        })?;
        let started = Instant::now();
        let mut command = tokio::process::Command::new(compiler_client);
        command.arg("--socket").arg(socket).arg("compile");
        if let Some(level) = opt_level {
            command.arg(format!("-{level}"));
        }
        if timing {
            command.arg("--timing");
        }
        command
            .arg(format!("--source-graph={}", graph_path.display()))
            .arg("--target")
            .arg(format!("dir={}", obj_dir.display()));
        let output = command
            .output()
            .await
            .with_context(|| format!("invoking {} for {root_key}", compiler_client.display()))?;
        let elapsed = started.elapsed().as_secs();
        let status = match output.status.code() {
            Some(code) => format!("exit-{code}"),
            None => "signal".to_owned(),
        };
        let stdout_path = out_dir.join(format!("{safe_name}.stdout.log"));
        let stderr_path = out_dir.join(format!("{safe_name}.stderr.log"));
        fs::write(&stdout_path, &output.stdout)
            .with_context(|| format!("writing compile receipt {}", stdout_path.display()))?;
        fs::write(&stderr_path, &output.stderr)
            .with_context(|| format!("writing compile diagnostics {}", stderr_path.display()))?;
        let (objects, receipt_err) = match reported_function_objects(&output.stdout) {
            Ok(count) => (count, None),
            Err(err) => (0, Some(err)),
        };
        rows.push(format!(
            "{root_key}\t{status}\t{elapsed}s\tobjects={objects}\tstdout={}\tstderr={}",
            stdout_path.display(),
            stderr_path.display(),
        ));
        if !output.status.success() {
            failures.push(format!("{root_key} ({status})"));
        } else if let Some(err) = receipt_err {
            failures.push(format!("{root_key} ({err})"));
        }
    }

    let summary_path = out_dir.join("summary.tsv");
    fs::write(&summary_path, rows.join("\n") + "\n")
        .with_context(|| format!("writing {}", summary_path.display()))?;
    println!("COMPILE-SUMMARY path={}", summary_path.display());
    if !failures.is_empty() {
        bail!(
            "source-graph compilation failed for: {}",
            failures.join(", ")
        );
    }
    Ok(())
}

fn find_cargo_registry_crate(prefix: &str) -> Option<PathBuf> {
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo")))?;
    let registry_src = cargo_home.join("registry/src");
    let index_entries = fs::read_dir(registry_src).ok()?;
    let mut best: Option<(String, PathBuf)> = None;
    for index_entry in index_entries.flatten() {
        let Ok(crate_entries) = fs::read_dir(index_entry.path()) else {
            continue;
        };
        for crate_entry in crate_entries.flatten() {
            let name = crate_entry.file_name();
            let name_str = name.to_string_lossy();
            if !name_str.starts_with(prefix) {
                continue;
            }
            let lib_rs = crate_entry.path().join("src/lib.rs");
            if lib_rs.is_file()
                && best
                    .as_ref()
                    .is_none_or(|(best_name, _)| name_str.as_ref() > best_name.as_str())
            {
                best = Some((name_str.into_owned(), lib_rs));
            }
        }
    }
    best.map(|(_, path)| path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinct_package_namespaces_prevent_collision() {
        let tmp = std::env::temp_dir().join("cargo_vip_plan_ns_test");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let unit_graph = json!({
            "version": 1,
            "roots": [0],
            "units": [
                {
                    "pkg_id": "path+file:///home/user/code/app#app@0.1.0",
                    "target": {
                        "name": "app",
                        "kind": ["bin"],
                        "src_path": "/home/user/code/app/src/main.rs",
                        "edition": "2024"
                    },
                    "profile": {
                        "name": "dev",
                        "opt_level": "0",
                        "debug_assertions": true,
                        "overflow_checks": true,
                        "panic": "abort"
                    },
                    "features": [],
                    "mode": "build",
                    "dependencies": [
                        { "index": 1, "extern_crate_name": "dep_a" },
                        { "index": 2, "extern_crate_name": "dep_b" }
                    ]
                },
                {
                    "pkg_id": "path+file:///home/user/code/DataBucket/codegen#data_bucket_derive@0.3.18",
                    "target": {
                        "name": "data_bucket_derive",
                        "kind": ["proc-macro"],
                        "src_path": "/home/user/code/DataBucket/codegen/src/lib.rs",
                        "edition": "2021"
                    },
                    "profile": {
                        "name": "dev",
                        "opt_level": "0",
                        "debug_assertions": true,
                        "overflow_checks": true,
                        "panic": "abort"
                    },
                    "features": [],
                    "mode": "build",
                    "dependencies": []
                },
                {
                    "pkg_id": "registry+https://github.com/rust-lang/crates.io-index#data_bucket_derive@0.3.18",
                    "target": {
                        "name": "data_bucket_derive",
                        "kind": ["proc-macro"],
                        "src_path": "/home/user/.cargo/registry/src/index/data_bucket_derive-0.3.18/src/lib.rs",
                        "edition": "2021"
                    },
                    "profile": {
                        "name": "dev",
                        "opt_level": "0",
                        "debug_assertions": true,
                        "overflow_checks": true,
                        "panic": "abort"
                    },
                    "features": [],
                    "mode": "build",
                    "dependencies": []
                }
            ]
        });
        let json_bytes = serde_json::to_vec(&unit_graph).unwrap();
        let emitted = emit_source_graphs_from_json(
            &json_bytes,
            false,
            "aarch64-apple-darwin",
            None,
            &tmp,
        )
        .unwrap();
        assert_eq!(emitted.len(), 1);
        let body: Value = serde_json::from_slice(&fs::read(&emitted[0].1).unwrap()).unwrap();
        let units = body["units"].as_array().unwrap();
        let ns1 = units.iter().find(|u| u["key"] == "unit-1").unwrap()["identity"]["package_namespace"].as_str().unwrap();
        let ns2 = units.iter().find(|u| u["key"] == "unit-2").unwrap()["identity"]["package_namespace"].as_str().unwrap();
        assert_ne!(ns1, ns2);
        assert_eq!(ns1, "path+file:///home/user/code/DataBucket/codegen");
        assert_eq!(ns2, "crates.io");
        let _ = fs::remove_dir_all(&tmp);
    }
}
