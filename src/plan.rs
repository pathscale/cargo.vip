use crate::cli::Args;
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Instant;

/// Options extracted from `cargo vip plan ...` before forwarding Cargo flags to
/// `$CARGO build -Z unstable-options --unit-graph`.
#[derive(Debug, Default)]
#[allow(clippy::struct_excessive_bools)]
pub(super) struct PlanRequest {
    pub(super) isolated: bool,
    pub(super) emit_source_graph: Option<PathBuf>,
    pub(super) every_unit_root: bool,
    pub(super) language_roots: Option<PathBuf>,
    pub(super) compile_with: Option<PathBuf>,
    pub(super) socket: Option<PathBuf>,
    pub(super) out_dir: Option<PathBuf>,
    pub(super) opt_level: Option<String>,
    pub(super) filter: Vec<String>,
    pub(super) timing: bool,
    pub(super) target_cpu: Option<String>,
    /// `--enzo-device <dev>`: forwarded to the compiler as `--enzo-device=<dev>`.
    pub(super) enzo_device: Option<String>,
    pub(super) rustflags: Vec<String>,
    pub(super) no_target_cpu_flag: bool,
    /// `--unit-cfg <package>=<cfg>`: extra cfg on that package's target units (e.g. enzo).
    pub(super) unit_cfg: Vec<(String, String)>,
    pub(super) cargo_build_args: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct SerializedUnitGraph {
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
    #[serde(default, deserialize_with = "deserialize_profile_strip")]
    strip: Option<String>,
}

fn deserialize_profile_strip<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    fn extract(v: &serde_json::Value) -> Option<String> {
        match v {
            serde_json::Value::String(s) => Some(s.to_ascii_lowercase()),
            serde_json::Value::Bool(true) => Some("symbols".to_owned()),
            serde_json::Value::Bool(false) => Some("none".to_owned()),
            serde_json::Value::Object(map) => {
                if let Some(inner) = map.get("resolved") {
                    extract(inner)
                } else if let Some(inner) = map.get("Named") {
                    extract(inner)
                } else {
                    None
                }
            }
            _ => None,
        }
    }
    let value: Option<serde_json::Value> = Option::deserialize(deserializer)?;
    Ok(value.as_ref().and_then(extract))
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
    let mut cargo_config = Vec::new();
    let mut iter = rest.iter();
    while let Some(arg) = iter.next() {
        if let Some(roots) = language_roots_arg(arg, &mut iter)? {
            request.language_roots = Some(roots);
            continue;
        }
        match arg.as_str() {
            "--emit-source-graph" => {
                request.emit_source_graph = Some(PathBuf::from(next_value(&mut iter, arg)?));
            }
            "--every-unit-root" => request.every_unit_root = true,
            "--compile-with" => {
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
            "--filter" => {
                request.filter.push(next_value(&mut iter, arg)?);
            }
            "--timing" => request.timing = true,
            "--target-cpu" => {
                request.target_cpu = Some(canonical_target_cpu(&next_value(&mut iter, arg)?)?);
            }
            "--enzo-device" => {
                request.enzo_device = Some(validate_enzo_device(&next_value(&mut iter, arg)?)?);
            }
            "--rustflag" => {
                request.rustflags.push(next_value(&mut iter, arg)?);
            }
            "--no-target-cpu-flag" => request.no_target_cpu_flag = true,
            "--unit-cfg" => {
                let v = next_value(&mut iter, arg)?;
                let (pkg, cfg) = v.split_once('=').ok_or_else(|| {
                    anyhow::anyhow!("--unit-cfg expects <package>=<cfg>, got {v}")
                })?;
                request.unit_cfg.push((pkg.to_string(), cfg.to_string()));
            }
            "--config" => {
                cargo_config.push(plan_config_value(&next_value(&mut iter, arg)?)?);
            }
            other => {
                if let Some(value) = other.strip_prefix("--emit-source-graph=") {
                    ensure!(!value.is_empty(), "--emit-source-graph needs a path");
                    request.emit_source_graph = Some(PathBuf::from(value));
                } else if let Some(value) = other.strip_prefix("--compile-with=") {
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
                } else if let Some(value) = other.strip_prefix("--filter=") {
                    ensure!(!value.is_empty(), "--filter needs a rule");
                    request.filter.push(value.to_owned());
                } else if let Some(value) = other.strip_prefix("--target-cpu=") {
                    request.target_cpu = Some(canonical_target_cpu(value)?);
                } else if let Some(value) = other.strip_prefix("--enzo-device=") {
                    request.enzo_device = Some(validate_enzo_device(value)?);
                } else if let Some(value) = other.strip_prefix("--rustflag=") {
                    ensure!(!value.is_empty(), "--rustflag needs a flag");
                    request.rustflags.push(value.to_owned());
                } else if let Some(value) = other.strip_prefix("--unit-cfg=") {
                    let (pkg, cfg) = value.split_once('=').ok_or_else(|| {
                        anyhow::anyhow!("--unit-cfg expects <package>=<cfg>, got {value}")
                    })?;
                    request.unit_cfg.push((pkg.to_string(), cfg.to_string()));
                } else if let Some(value) = other.strip_prefix("--config=") {
                    cargo_config.push(plan_config_value(value)?);
                } else {
                    request.cargo_build_args.push(arg.clone());
                }
            }
        }
    }
    // Forwarded verbatim as `--config KEY=VALUE`, ahead of any `--` so Cargo reads it as its own.
    let mut forwarded: Vec<String> = cargo_config
        .into_iter()
        .flat_map(|value| ["--config".to_owned(), value])
        .collect();
    forwarded.append(&mut request.cargo_build_args);
    request.cargo_build_args = forwarded;
    if request.compile_with.is_some() {
        ensure!(
            request.socket.is_some() || compiler_socket_env().is_some(),
            "--socket (or CARGO_VIP_COMPILER_SOCKET) is required when --compile-with is used"
        );
        ensure!(
            request.out_dir.is_some(),
            "--out-dir is required when --compile-with is used"
        );
    }
    Ok(request)
}

fn validate_enzo_device(value: &str) -> Result<String> {
    ensure!(
        matches!(value, "apple-gpu" | "trn2" | "gaudi2" | "none"),
        "--enzo-device expects apple-gpu, trn2, gaudi2 or none, got {value:?}"
    );
    Ok(value.to_owned())
}

fn plan_config_value(value: &str) -> Result<String> {
    ensure!(
        value
            .split_once('=')
            .is_some_and(|(key, _)| !key.is_empty()),
        "--config needs KEY=VALUE, got {value:?}"
    );
    Ok(value.to_owned())
}

fn compiler_socket_env() -> Option<std::ffi::OsString> {
    std::env::var_os("CARGO_VIP_COMPILER_SOCKET")
        .or_else(|| std::env::var_os(concat!("EKOD", "_SOCKET")))
}

fn next_value<'a>(iter: &mut impl Iterator<Item = &'a String>, flag: &str) -> Result<String> {
    let value = iter
        .next()
        .with_context(|| format!("missing argument to {flag}"))?;
    ensure!(!value.is_empty(), "empty argument to {flag}");
    Ok(value.clone())
}

/// `--language-roots <DIR>` or `--language-roots=<DIR>`: the one spelling `plan`, `build` and
/// `check` accept (with `build` and `check` it selects the stage 0 build, src/stage0.rs).
pub(super) fn language_roots_arg<'a>(
    arg: &str,
    iter: &mut impl Iterator<Item = &'a String>,
) -> Result<Option<PathBuf>> {
    if arg == "--language-roots" {
        return Ok(Some(PathBuf::from(next_value(iter, arg)?)));
    }
    if let Some(value) = arg.strip_prefix("--language-roots=") {
        ensure!(!value.is_empty(), "--language-roots needs a path");
        return Ok(Some(PathBuf::from(value)));
    }
    Ok(None)
}

fn validate_opt_level(level: &str) -> Result<String> {
    ensure!(
        matches!(level, "O0" | "O1" | "O2" | "O3" | "Os" | "Oz" | "Ofast"),
        "unsupported --opt-level {level}; expected O0, O1, O2, O3, Os, Oz, or Ofast"
    );
    Ok(level.to_owned())
}

/// Maps CPU aliases onto the canonical names used for `-Ctarget-cpu` and the `eko_cpu`
/// cfg. Known canonical names: graviton2, graviton3, graviton4, graviton5, apple-m4,
/// generic. Unknown names pass through unchanged once they are shown to be well formed.
fn canonical_target_cpu(name: &str) -> Result<String> {
    let canonical = match name {
        "icelake" | "icelake_server" => "icelake-server",
        "sapphire-rapids" | "spr" => "sapphirerapids",
        "zen4" | "epyc" | "genoa" => "znver4",
        "x86_64_v3" => "x86-64-v3",
        "x86_64_v4" => "x86-64-v4",
        "neoverse-n1" => "graviton2",
        "neoverse-v1" => "graviton3",
        "neoverse-v2" => "graviton4",
        "neoverse-v3" => "graviton5",
        "m4" => "apple-m4",
        other => other,
    };
    ensure!(
        !canonical.is_empty()
            && canonical
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-')),
        "invalid --target-cpu {name:?}; expected only [A-Za-z0-9._+-]"
    );
    Ok(canonical.to_owned())
}

fn has_explicit_target_arg(args: &[String]) -> bool {
    args.iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| arg == "--target" || arg.starts_with("--target="))
}

/// The Solana triples ekod emits for (`ekod/src/driver/owned_sbpf.rs`).
const SOLANA_SPEC_TRIPLES: [&str; 3] = [
    "sbpfv3-solana-solana",
    "sbpf-solana-solana",
    "sbf-solana-solana",
];

/// A stable host rustc has no Solana target, so Cargo's target-info probe (`rustc - --print
/// cfg ...`, which plan sends to rustc directly with no wrapper) refuses the triple before any
/// unit is planned. Plan compiles nothing with rustc, so the triple is swapped for a generated
/// target specification named `<triple>.json` that only has to answer the probe. Returns the
/// rewritten arguments and whether a specification was substituted.
fn solana_target_spec_args(args: &[String]) -> Result<(Vec<String>, bool)> {
    let mut out = Vec::with_capacity(args.len());
    let mut substituted = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            out.push(arg.clone());
            out.extend(iter.cloned());
            break;
        }
        let (triple, joined) = if arg == "--target" {
            let Some(value) = iter.next() else {
                out.push(arg.clone());
                break;
            };
            (value.clone(), false)
        } else if let Some(value) = arg.strip_prefix("--target=") {
            (value.to_owned(), true)
        } else {
            out.push(arg.clone());
            continue;
        };
        let value = if SOLANA_SPEC_TRIPLES.contains(&triple.as_str()) {
            substituted = true;
            write_solana_target_spec(&triple)?
        } else {
            triple
        };
        if joined {
            out.push(format!("--target={value}"));
        } else {
            out.push("--target".into());
            out.push(value);
        }
    }
    Ok((out, substituted))
}

/// Writes `<tmp>/cargo-vip/target-specs/<triple>.json`. The file stem is the triple so the
/// unit graph's platform maps back to it. LLVM's `bpfel` backend answers the probe; `arch`,
/// `os` and `vendor` give the cfgs Solana crates test (`target_os = "solana"`,
/// `target_arch = "sbf"`).
fn write_solana_target_spec(triple: &str) -> Result<String> {
    let dir = std::env::temp_dir().join("cargo-vip").join("target-specs");
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let spec = json!({
        "llvm-target": "bpfel",
        "data-layout": "e-m:e-p:64:64-i64:64-i128:128-n32:64-S128",
        "arch": "sbf",
        "os": "solana",
        "vendor": "solana",
        "env": "",
        "target-endian": "little",
        "target-pointer-width": 64,
        "target-c-int-width": 32,
        "max-atomic-width": 64,
        "panic-strategy": "abort",
        "singlethread": true,
    });
    let path = dir.join(format!("{triple}.json"));
    let staging = dir.join(format!("{triple}.json.{}", std::process::id()));
    fs::write(&staging, serde_json::to_vec_pretty(&spec)?)
        .with_context(|| format!("writing {}", staging.display()))?;
    fs::rename(&staging, &path).with_context(|| format!("installing {}", path.display()))?;
    path.into_os_string()
        .into_string()
        .map_err(|_| anyhow::anyhow!("target specification path is not UTF-8"))
}

/// Cargo reports a specification target's platform as the specification path.
fn solana_spec_triple(platform: &str) -> Option<&'static str> {
    if !Path::new(platform)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
    {
        return None;
    }
    let stem = Path::new(platform).file_stem()?.to_str()?;
    SOLANA_SPEC_TRIPLES
        .iter()
        .copied()
        .find(|triple| *triple == stem)
}

/// rustc gates target specification files behind `-Zunstable-options` (accepted on stable
/// because the unit-graph run sets `RUSTC_BOOTSTRAP=1`). Cargo forwards target rustflags to
/// the probe, so the flag is appended to the caller's environment rustflags.
fn spec_target_rustflags(envs: &[(String, String)]) -> String {
    let lookup = |key: &str| {
        envs.iter()
            .rev()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.clone())
            .or_else(|| std::env::var(key).ok())
    };
    let mut flags: Vec<String> = match lookup("CARGO_ENCODED_RUSTFLAGS") {
        Some(value) => value
            .split('\x1f')
            .filter(|flag| !flag.is_empty())
            .map(str::to_owned)
            .collect(),
        None => lookup("RUSTFLAGS")
            .map(|value| value.split_whitespace().map(str::to_owned).collect())
            .unwrap_or_default(),
    };
    if !flags.iter().any(|flag| flag == "-Zunstable-options") {
        flags.push("-Zunstable-options".into());
    }
    flags.join("\x1f")
}

/// Target and build `rustflags` extracted from Cargo's merged configuration
/// (`.cargo/config.toml`, `$CARGO_HOME/config.toml`, `--config`, and `CARGO_*` env vars).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct CargoConfigRustflags {
    build: Vec<String>,
    targets: Vec<(String, Vec<String>)>,
}

impl CargoConfigRustflags {
    fn from_merged_config(merged: &Value) -> Self {
        let build = merged
            .get("build")
            .and_then(|table| table.get("rustflags"))
            .map(parse_config_rustflags_value)
            .unwrap_or_default();
        let mut targets = Vec::new();
        if let Some(map) = merged.get("target").and_then(Value::as_object) {
            let mut entries: Vec<(&str, Vec<String>)> = map
                .iter()
                .filter_map(|(key, table)| {
                    let flags = parse_config_rustflags_value(table.get("rustflags")?);
                    (!flags.is_empty()).then_some((key.as_str(), flags))
                })
                .collect();
            entries.sort_by_key(|(key, _)| *key);
            targets = entries
                .into_iter()
                .map(|(key, flags)| (key.to_owned(), flags))
                .collect();
        }
        Self { build, targets }
    }

    fn flags_for_triple(
        &self,
        triple: &str,
        with_cfg: bool,
        out_cfgs: &mut Vec<String>,
    ) -> Vec<String> {
        let mut raw = Vec::new();
        for (key, flags) in &self.targets {
            if target_config_key_matches(key, triple) {
                raw.extend(flags.iter().cloned());
            }
        }
        if raw.is_empty() {
            raw.extend(self.build.iter().cloned());
        } else {
            // Preserve any `--cfg` flags from `[build] rustflags` alongside matching
            // `[target.<...>] rustflags` so target-specific tables (such as
            // `[target.'cfg(target_os = "macos")']`) never drop `--cfg enzo`.
            for spec in collect_cfg_specs_from_flags(&self.build) {
                if !raw_flags_has_cfg(&raw, &spec) {
                    raw.push(format!("--cfg={spec}"));
                }
            }
        }
        filter_supported_config_rustflags(&raw, with_cfg, out_cfgs)
    }
}

fn parse_config_rustflags_value(value: &Value) -> Vec<String> {
    match value {
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        Value::String(text) => text.split_whitespace().map(str::to_owned).collect(),
        _ => Vec::new(),
    }
}

fn collect_cfg_specs_from_flags(flags: &[String]) -> Vec<String> {
    let mut specs = Vec::new();
    let mut i = 0;
    while i < flags.len() {
        if flags[i] == "--cfg" {
            if let Some(val) = flags.get(i + 1) {
                specs.push(val.clone());
                i += 2;
                continue;
            }
        } else if let Some(val) = flags[i].strip_prefix("--cfg=") {
            if !val.is_empty() {
                specs.push(val.to_owned());
            }
        }
        i += 1;
    }
    specs
}

fn raw_flags_has_cfg(flags: &[String], target_cfg: &str) -> bool {
    let mut i = 0;
    while i < flags.len() {
        if flags[i] == "--cfg" {
            if flags.get(i + 1).is_some_and(|v| v == target_cfg) {
                return true;
            }
            i += 2;
            continue;
        }
        if flags[i].strip_prefix("--cfg=") == Some(target_cfg) {
            return true;
        }
        i += 1;
    }
    false
}

fn is_supported_config_codegen_opt(spec: &str) -> bool {
    let key = spec.trim_start().split_once('=').map_or(spec.trim_start(), |(k, _)| k);
    matches!(
        key,
        "target-cpu"
            | "target-feature"
            | "debug-assertions"
            | "overflow-checks"
            | "opt-level"
            | "rpath"
            | "metadata"
            | "extra-filename"
            | "link-arg"
            | "link-args"
            | "link-dead-code"
            | "force-unwind-tables"
            | "codegen-units"
            | "strip"
            | "split-debuginfo"
            | "debuginfo"
            | "embed-bitcode"
            | "lto"
            | "linker"
            | "linker-flavor"
            | "code-model"
            | "relocation-model"
            | "llvm-args"
            | "prefer-dynamic"
            | "incremental"
            | "force-frame-pointers"
            | "symbol-mangling-version"
    )
}

/// Filter `.cargo/config.toml` rustflags to those accepted by EKO source-graph semantics,
/// skipping stage0-only or rustc-only flags (such as `--sysroot /dev/null`, `--check-cfg`,
/// `-W`/`-D`/`-A`/`-F`, `-Z`, `-Cpanic=...`) without leaving dangling operands.
fn filter_supported_config_rustflags(
    flags: &[String],
    with_cfg: bool,
    out_cfgs: &mut Vec<String>,
) -> Vec<String> {
    let mut kept = Vec::new();
    let mut i = 0;
    while i < flags.len() {
        let flag = flags[i].as_str();
        if flag == "--cfg" {
            if let Some(val) = flags.get(i + 1) {
                if with_cfg {
                    out_cfgs.push(val.clone());
                    kept.push(format!("--cfg={val}"));
                }
                i += 2;
                continue;
            }
            i += 1;
        } else if let Some(val) = flag.strip_prefix("--cfg=") {
            if with_cfg && !val.is_empty() {
                out_cfgs.push(val.to_owned());
                kept.push(flag.to_owned());
            }
            i += 1;
        } else if matches!(flag, "-C" | "--codegen") {
            if let Some(opt) = flags.get(i + 1) {
                if is_supported_config_codegen_opt(opt) {
                    kept.push(format!("-C{opt}"));
                }
                i += 2;
                continue;
            }
            i += 1;
        } else if let Some(opt) = flag
            .strip_prefix("-C")
            .or_else(|| flag.strip_prefix("--codegen="))
        {
            if is_supported_config_codegen_opt(opt) {
                kept.push(format!("-C{opt}"));
            }
            i += 1;
        } else if matches!(flag, "-L" | "-l" | "--target" | "--remap-path-prefix") {
            if let Some(val) = flags.get(i + 1) {
                kept.push(flag.to_owned());
                kept.push(val.clone());
                i += 2;
                continue;
            }
            i += 1;
        } else if flag.starts_with("-L")
            || flag.starts_with("-l")
            || flag.starts_with("--target=")
            || flag.starts_with("--remap-path-prefix=")
            || matches!(flag, "--test" | "-O" | "-g")
        {
            kept.push(flag.to_owned());
            i += 1;
        } else if matches!(
            flag,
            "--sysroot"
                | "--check-cfg"
                | "--cap-lints"
                | "--extern"
                | "--crate-type"
                | "--crate-name"
                | "--emit"
                | "--out-dir"
                | "--error-format"
                | "--color"
                | "--edition"
                | "-W"
                | "-A"
                | "-D"
                | "-F"
                | "-Z"
                | "-o"
        ) {
            i += if i + 1 < flags.len() { 2 } else { 1 };
        } else {
            i += 1;
        }
    }
    kept
}

fn target_config_key_matches(key: &str, triple: &str) -> bool {
    if key == triple {
        return true;
    }
    let trimmed = key.trim();
    if let Some(inner) = trimmed
        .strip_prefix("cfg(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        return cfg_expr_matches_triple(inner, triple);
    }
    false
}

struct TripleAttrs<'a> {
    arch: &'a str,
    vendor: &'a str,
    os: &'a str,
    env: &'a str,
    family: Option<&'a str>,
    pointer_width: &'a str,
}

impl<'a> TripleAttrs<'a> {
    fn from_triple(triple: &'a str) -> Self {
        let parts: Vec<&str> = triple.split('-').collect();
        let raw_arch = parts.first().copied().unwrap_or("");
        let (arch, pointer_width) = match raw_arch {
            "aarch64" | "arm64" => ("aarch64", "64"),
            "x86_64" | "x86_64h" => ("x86_64", "64"),
            "i686" | "i586" | "i386" => ("x86", "32"),
            "wasm32" => ("wasm32", "32"),
            "wasm64" => ("wasm64", "64"),
            "sbf" | "sbpf" => ("sbf", "64"),
            other if other.starts_with("riscv64") => ("riscv64", "64"),
            other if other.starts_with("riscv32") => ("riscv32", "32"),
            other if other.starts_with("arm") || other.starts_with("thumb") => ("arm", "32"),
            other => (other, if other.contains("64") { "64" } else { "32" }),
        };
        let vendor = parts.get(1).copied().unwrap_or("");
        let raw_os = parts.get(2).copied().unwrap_or("");
        let raw_env = parts.get(3).copied().unwrap_or("");
        let (os, family) = match raw_os {
            "darwin" => ("macos", Some("unix")),
            "ios" => ("ios", Some("unix")),
            "linux" => {
                if raw_env == "android" || raw_env == "androideabi" {
                    ("android", Some("unix"))
                } else {
                    ("linux", Some("unix"))
                }
            }
            "freebsd" | "netbsd" | "openbsd" | "dragonfly" => (raw_os, Some("unix")),
            "windows" => ("windows", Some("windows")),
            "uefi" => ("uefi", None),
            "solana" => ("solana", None),
            "none" | "unknown" | "" => ("none", None),
            other => (other, None),
        };
        let env = match raw_env {
            "gnu" | "gnueabi" | "gnueabihf" => "gnu",
            "musl" | "musleabi" | "musleabihf" => "musl",
            "msvc" => "msvc",
            "android" | "androideabi" => "",
            other => other,
        };
        Self {
            arch,
            vendor,
            os,
            env,
            family,
            pointer_width,
        }
    }
}

fn split_cfg_args(input: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;
    let mut start = 0usize;
    for (idx, ch) in input.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
            continue;
        }
        match ch {
            '"' => in_quotes = true,
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                let piece = input[start..idx].trim();
                if !piece.is_empty() {
                    out.push(piece);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = input[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

fn cfg_expr_matches_triple(expr: &str, triple: &str) -> bool {
    let attrs = TripleAttrs::from_triple(triple);
    eval_cfg_expr(expr.trim(), &attrs)
}

fn eval_cfg_expr(expr: &str, attrs: &TripleAttrs<'_>) -> bool {
    if let Some(inner) = expr
        .strip_prefix("all(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        return split_cfg_args(inner)
            .into_iter()
            .all(|sub| eval_cfg_expr(sub, attrs));
    }
    if let Some(inner) = expr
        .strip_prefix("any(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        return split_cfg_args(inner)
            .into_iter()
            .any(|sub| eval_cfg_expr(sub, attrs));
    }
    if let Some(inner) = expr
        .strip_prefix("not(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        return !eval_cfg_expr(inner.trim(), attrs);
    }
    if let Some((key, raw_val)) = expr.split_once('=') {
        let key = key.trim();
        let val = raw_val
            .trim()
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            .unwrap_or(raw_val.trim());
        return match key {
            "target_os" => attrs.os == val,
            "target_arch" => attrs.arch == val,
            "target_vendor" => attrs.vendor == val,
            "target_env" => attrs.env == val,
            "target_family" => attrs.family == Some(val),
            "target_pointer_width" => attrs.pointer_width == val,
            _ => false,
        };
    }
    match expr {
        "unix" => attrs.family == Some("unix"),
        "windows" => attrs.family == Some("windows"),
        _ => false,
    }
}

struct MergedCargoConfig {
    build_script_bootstrap: Option<String>,
    config_rustflags: CargoConfigRustflags,
}

/// Query Cargo's merged configuration without leaking the unit-graph-only bootstrap
/// override into the environment that native build scripts will observe.
pub(crate) async fn build_script_bootstrap(
    cargo_bin: &str,
    manifest_dir: &Path,
    config: &[String],
    envs: &[(String, String)],
    cargo_build_args: &[String],
    isolated: bool,
) -> Result<Option<String>> {
    Ok(query_merged_cargo_config(
        cargo_bin,
        manifest_dir,
        config,
        envs,
        cargo_build_args,
        isolated,
    )
    .await?
    .build_script_bootstrap)
}

#[allow(clippy::too_many_lines)]
async fn query_merged_cargo_config(
    cargo_bin: &str,
    manifest_dir: &Path,
    config: &[String],
    envs: &[(String, String)],
    cargo_build_args: &[String],
    isolated: bool,
) -> Result<MergedCargoConfig> {
    let mut config_args = config.to_vec();
    let mut args = cargo_build_args.iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        if arg == "--config" || arg == "-Z" {
            config_args.push(arg.clone());
            config_args.push(
                args.next()
                    .context("missing Cargo configuration argument")?
                    .clone(),
            );
        } else if arg.starts_with("--config=") || arg.starts_with("-Z") {
            config_args.push(arg.clone());
        }
    }
    let query = || {
        let mut command = if isolated {
            crate::publish_verify::isolated_command(cargo_bin)
        } else {
            tokio::process::Command::new(cargo_bin)
        };
        command
            .current_dir(manifest_dir)
            .envs(envs.iter().cloned())
            .env("RUSTC_BOOTSTRAP", "1")
            .args(&config_args)
            .args(["--offline", "-Z", "unstable-options", "config", "get"]);
        command
    };
    let output = query()
        .arg("--format=json-value")
        .output()
        .await
        .context("reading merged Cargo configuration for build scripts")?;
    ensure!(
        output.status.success(),
        "Cargo config get failed: {}",
        output.status
    );
    let merged: Value =
        serde_json::from_slice(&output.stdout).context("parsing merged Cargo configuration")?;
    let config_rustflags = CargoConfigRustflags::from_merged_config(&merged);
    let configured = merged.get("env").and_then(|env| env.get("RUSTC_BOOTSTRAP"));
    let caller = match envs.iter().rev().find(|(key, _)| key == "RUSTC_BOOTSTRAP") {
        Some((_, value)) => Some(std::ffi::OsString::from(value.as_str())),
        None if !isolated => std::env::var_os("RUSTC_BOOTSTRAP"),
        None => None,
    };
    let caller_utf8 = || {
        caller
            .clone()
            .map(|value| {
                value
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("RUSTC_BOOTSTRAP is not UTF-8"))
            })
            .transpose()
    };
    let build_script_bootstrap = match configured {
        None => caller_utf8()?,
        Some(configured) => {
            let (value, force, relative) = match configured {
                Value::String(value) => (value.as_str(), false, false),
                Value::Object(table) => (
                    table
                        .get("value")
                        .and_then(Value::as_str)
                        .context("env.RUSTC_BOOTSTRAP.value must be a string")?,
                    table.get("force").and_then(Value::as_bool).unwrap_or(false),
                    table
                        .get("relative")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                ),
                _ => bail!("env.RUSTC_BOOTSTRAP must be a string or table"),
            };
            if !force && caller.is_some() {
                caller_utf8()?
            } else if !relative || Path::new(value).is_absolute() {
                Some(value.to_owned())
            } else {
                // Cargo resolves relative env values against the origin of the value leaf,
                // not the origin of the merged table or the build script's directory.
                let output = query()
                    .args(["env.RUSTC_BOOTSTRAP.value", "--show-origin"])
                    .output()
                    .await
                    .context("reading Cargo bootstrap value origin")?;
                ensure!(
                    output.status.success(),
                    "Cargo bootstrap origin query failed: {}",
                    output.status
                );
                let origin_text = std::str::from_utf8(&output.stdout)
                    .context("Cargo bootstrap origin is not UTF-8")?;
                let assignment = origin_text
                    .strip_prefix("env.RUSTC_BOOTSTRAP.value = ")
                    .context("unexpected Cargo bootstrap origin output")?;
                // Find the comment delimiter outside the TOML string rather than splitting
                // on a delimiter that may itself occur in the string or origin path.
                let mut quote = None;
                let mut escaped = false;
                let mut origin = None;
                for (idx, ch) in assignment.char_indices() {
                    if escaped {
                        escaped = false;
                        continue;
                    }
                    if let Some(q) = quote {
                        if ch == '\\' && q == '"' {
                            escaped = true;
                        } else if ch == q {
                            quote = None;
                        }
                    } else if ch == '"' || ch == '\'' {
                        quote = Some(ch);
                    } else if ch == '#' {
                        origin = assignment[idx + 1..].strip_prefix(' ');
                        break;
                    }
                }
                let origin = origin
                    .context("missing Cargo bootstrap value origin")?
                    .trim_end_matches(['\r', '\n']);
                let root = if origin == "--config cli option"
                    || origin == "default"
                    || origin.starts_with("environment variable ")
                {
                    fs::canonicalize(manifest_dir).context("resolving Cargo working directory")?
                } else {
                    Path::new(origin)
                        .parent()
                        .and_then(Path::parent)
                        .context("invalid Cargo bootstrap config origin")?
                        .to_path_buf()
                };
                let resolved = root.join(value);
                Some(resolved.into_os_string().into_string().map_err(|_| {
                    anyhow::anyhow!("resolved RUSTC_BOOTSTRAP is not UTF-8")
                })?)
            }
        }
    };
    Ok(MergedCargoConfig {
        build_script_bootstrap,
        config_rustflags,
    })
}

pub(super) async fn run_cargo_unit_graph(
    cargo_bin: &str,
    manifest_dir: &Path,
    config: &[String],
    envs: &[(String, String)],
    cargo_build_args: &[String],
    extra_target: Option<&str>,
) -> Result<SerializedUnitGraph> {
    let (cargo_build_args, solana_spec) = solana_target_spec_args(cargo_build_args)?;
    let mut command = tokio::process::Command::new(cargo_bin);
    command
        .current_dir(manifest_dir)
        .envs(envs.iter().cloned())
        .env("RUSTC_BOOTSTRAP", "1")
        .args(config)
        .arg("build")
        .arg("-Z")
        .arg("unstable-options")
        .arg("--unit-graph");
    if solana_spec {
        command.arg("-Z").arg("json-target-spec");
    }
    command.args(&cargo_build_args);
    if solana_spec {
        command.env("CARGO_ENCODED_RUSTFLAGS", spec_target_rustflags(envs));
    }
    if let Some(target) = extra_target {
        command.arg("--target").arg(target);
    }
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

    let mut graph: SerializedUnitGraph =
        serde_json::from_slice(&output.stdout).context("parsing Cargo `--unit-graph` JSON")?;
    ensure!(
        graph.version == 1,
        "unsupported Cargo `--unit-graph` schema version {}",
        graph.version
    );
    if solana_spec {
        for unit in &mut graph.units {
            if let Some(triple) = unit.platform.as_deref().and_then(solana_spec_triple) {
                unit.platform = Some(triple.to_owned());
            }
        }
    }
    unify_host_unit_features(&mut graph);
    Ok(graph)
}

/// Unify additive Cargo features across identical Host build units (same `pkg_id`, target,
/// `opt_level`, `debug_assertions`, `overflow_checks`, and `panic` mode) so proc-macro and
/// build-script dependencies like `syn` compile once and hit `ekod`'s shared cache across every
/// host unit in the workspace.
fn unify_host_unit_features(graph: &mut SerializedUnitGraph) {
    let mut groups: BTreeMap<
        (String, String, Vec<String>, String, bool, bool, Option<String>),
        Vec<usize>,
    > = BTreeMap::new();
    for (idx, unit) in graph.units.iter().enumerate() {
        if unit.platform.is_none() && unit.mode.eq_ignore_ascii_case("build") {
            let key = (
                unit.pkg_id.clone(),
                unit.target.name.clone(),
                unit.target.kind.clone(),
                unit.profile.opt_level.clone(),
                unit.profile.debug_assertions,
                unit.profile.overflow_checks,
                unit.profile.panic.clone(),
            );
            groups.entry(key).or_default().push(idx);
        }
    }
    for indices in groups.into_values() {
        if indices.len() < 2 {
            continue;
        }
        let mut unified: BTreeSet<String> = BTreeSet::new();
        for &idx in &indices {
            unified.extend(graph.units[idx].features.iter().cloned());
        }
        let unified_vec: Vec<String> = unified.into_iter().collect();
        for &idx in &indices {
            graph.units[idx].features = unified_vec.clone();
        }
    }
}

/// Native eko-plan selects packages. Apply Cargo's binary selectors to its roots.
#[derive(Default)]
struct BinarySelection<'a> {
    all: bool,
    names: BTreeSet<&'a str>,
}

impl<'a> BinarySelection<'a> {
    fn parse(args: &'a [String]) -> Result<(Self, Vec<&'a str>)> {
        let mut selection = Self::default();
        let mut forwarded = Vec::new();
        let mut args = args.iter().map(String::as_str);
        while let Some(arg) = args.next() {
            match arg {
                "--" => {
                    forwarded.push(arg);
                    forwarded.extend(args);
                    break;
                }
                "--bins" => selection.all = true,
                "--bin" => {
                    let name = args.next().context("missing argument to --bin")?;
                    ensure!(
                        !name.is_empty() && !name.starts_with('-'),
                        "--bin needs a name"
                    );
                    selection.names.insert(name);
                }
                _ if arg.starts_with("--bin=") => {
                    let name = &arg["--bin=".len()..];
                    ensure!(!name.is_empty(), "--bin needs a name");
                    selection.names.insert(name);
                }
                "--config" | "-Z" | "--manifest-path" | "--target" | "--target-dir"
                | "--profile" | "-p" | "--package" | "-F" | "--features" | "-j" | "--jobs"
                | "--color" => {
                    forwarded.push(arg);
                    forwarded.push(
                        args.next()
                            .with_context(|| format!("missing argument to {arg}"))?,
                    );
                }
                _ => forwarded.push(arg),
            }
        }
        Ok((selection, forwarded))
    }

    fn apply(&self, graph: &mut SerializedUnitGraph) -> Result<()> {
        if !self.all && self.names.is_empty() {
            return Ok(());
        }
        let mut matched = BTreeSet::new();
        graph.roots.retain(|&index| {
            let target = &graph.units[index].target;
            if !target.kind.iter().any(|kind| kind == "bin") {
                return false;
            }
            let named = self.names.contains(target.name.as_str());
            if named {
                matched.insert(target.name.as_str());
            }
            self.all || named
        });
        if let Some(name) = self.names.difference(&matched).next() {
            bail!("EKO planner found no root for binary {name:?}");
        }
        ensure!(!graph.roots.is_empty(), "EKO planner found no binary roots");

        // Keep dependencies of the selected binaries, including their own libraries.
        // This also limits --every-unit-root to units in the selected graph.
        let reachable: HashSet<_> = graph
            .roots
            .iter()
            .flat_map(|&root| topo_closure(root, graph))
            .collect();
        let mut new_indices = vec![0; graph.units.len()];
        let mut index = 0;
        let mut retained = 0;
        graph.units.retain(|_| {
            let keep = reachable.contains(&index);
            if keep {
                new_indices[index] = retained;
                retained += 1;
            }
            index += 1;
            keep
        });
        for index in &mut graph.roots {
            *index = new_indices[*index];
        }
        for unit in &mut graph.units {
            for dep in &mut unit.dependencies {
                dep.index = new_indices[dep.index];
            }
        }
        Ok(())
    }
}

pub(super) async fn run_eko_unit_graph(
    planner: &str,
    working_dir: &Path,
    config: &[String],
    envs: &[(String, String)],
    cargo_build_args: &[String],
    isolated: bool,
) -> Result<SerializedUnitGraph> {
    let (selection, forwarded) = BinarySelection::parse(cargo_build_args)?;
    let mut command = if isolated {
        crate::publish_verify::isolated_command(planner)
    } else {
        let mut command = tokio::process::Command::new(planner);
        command.stderr(std::process::Stdio::inherit());
        command
    };
    let output = command
        .current_dir(working_dir)
        .envs(envs.iter().cloned())
        .args(config)
        .args(["eko-plan", "--unit-graph"])
        .args(forwarded)
        .output()
        .await
        .context("starting the Cargo EKO unit planner")?;
    // An isolated planner's stderr is captured rather than inherited; carry it in the
    // error so a refused publish says why. The isolated environment holds no credentials.
    ensure!(
        output.status.success(),
        "Cargo EKO unit planning failed ({}){}",
        output.status,
        first_diagnostic(&output.stderr)
            .map(|diagnostic| format!(": {diagnostic}"))
            .unwrap_or_default()
    );
    let mut graph: SerializedUnitGraph = serde_json::from_slice(&output.stdout)
        .context("reading the configured package unit graph")?;
    ensure!(
        graph.version == 1
            && graph.roots.iter().all(|&index| index < graph.units.len())
            && graph.units.iter().all(|unit| unit
                .dependencies
                .iter()
                .all(|dep| dep.index < graph.units.len())),
        "invalid configured Cargo unit graph"
    );
    selection.apply(&mut graph)?;
    unify_host_unit_features(&mut graph);
    Ok(graph)
}

pub(super) async fn execute_plan(
    _args: &Args,
    request: &PlanRequest,
    config: &[String],
    envs: Vec<(String, String)>,
) -> Result<()> {
    if let Some(planner) = std::env::var_os("CARGO_VIP_EKO_CARGO") {
        let manifest_dir = manifest_working_dir(&request.cargo_build_args)?;
        let cwd = std::env::current_dir().context("getting current directory")?;
        let path = PathBuf::from(planner);
        let path = if path.is_relative() && path.components().count() > 1 {
            cwd.join(path)
        } else {
            path
        };
        let planner = path
            .into_os_string()
            .into_string()
            .map_err(|_| anyhow::anyhow!("Cargo planner path is not UTF-8"))?;
        let graph = run_eko_unit_graph(
            &planner,
            &cwd,
            config,
            &envs,
            &request.cargo_build_args,
            request.isolated,
        )
        .await?;
        let host = discover_host_triple(&planner).await?;
        return execute_configured_plan(
            &planner,
            &manifest_dir,
            request,
            config,
            &envs,
            graph,
            &host,
        )
        .await;
    }
    let cargo_bin = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let host = discover_host_triple(&cargo_bin).await?;
    let manifest_dir = manifest_working_dir(&request.cargo_build_args)?;

    let mut graph = run_cargo_unit_graph(
        &cargo_bin,
        &manifest_dir,
        config,
        &envs,
        &request.cargo_build_args,
        None,
    )
    .await?;

    // When emitting or compiling source graphs without an explicit `--target` or `.cargo/config`
    // `build.target`, Cargo sets `platform: null` on target units as well as host tools. Re-query
    // with `--target <host>` so target libraries/binaries carry `role: "target"` while build
    // scripts and proc-macros stay `role: "host"`.
    if (request.emit_source_graph.is_some() || request.compile_with.is_some())
        && !has_explicit_target_arg(&request.cargo_build_args)
        && host != "unknown"
        && graph.roots.iter().any(|&idx| {
            graph.units.get(idx).is_some_and(|u| {
                u.platform.is_none()
                    && !matches!(target_kind_str(&u.target), "proc-macro" | "build-script")
            })
        })
    {
        graph = run_cargo_unit_graph(
            &cargo_bin,
            &manifest_dir,
            config,
            &envs,
            &request.cargo_build_args,
            Some(&host),
        )
        .await?;
    }

    execute_configured_plan(
        &cargo_bin,
        &manifest_dir,
        request,
        config,
        &envs,
        graph,
        &host,
    )
    .await
}

pub(super) async fn execute_configured_plan(
    cargo_bin: &str,
    manifest_dir: &Path,
    request: &PlanRequest,
    config: &[String],
    envs: &[(String, String)],
    graph: SerializedUnitGraph,
    host: &str,
) -> Result<()> {
    ensure!(
        graph.version == 1 && !graph.roots.is_empty(),
        "invalid configured Cargo unit graph"
    );
    print_plan_report(&graph, host)?;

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
            .unwrap_or_else(|| infer_language_roots(&graph, manifest_dir));
        let selected_roots: Vec<usize> = if request.every_unit_root {
            (0..graph.units.len())
                .filter(|&index| graph.units[index].mode != "run-custom-build")
                .collect()
        } else {
            graph.roots.clone()
        };
        let merged_config = query_merged_cargo_config(
            cargo_bin,
            manifest_dir,
            config,
            envs,
            &request.cargo_build_args,
            request.isolated,
        )
        .await?;
        let codegen = TargetCodegen {
            build_script_bootstrap: Some(merged_config.build_script_bootstrap.as_deref()),
            target_cpu: request.target_cpu.as_deref(),
            cpu_flag: !request.no_target_cpu_flag,
            enzo_device: request.enzo_device.as_deref(),
            config_rustflags: Some(&merged_config.config_rustflags),
            rustflags: &request.rustflags,
            unit_cfg: &request.unit_cfg,
        };
        if let Some(compiler_client) = &request.compile_with {
            let socket = match &request.socket {
                Some(path) => path.clone(),
                None => PathBuf::from(compiler_socket_env().context(
                    "--socket (or CARGO_VIP_COMPILER_SOCKET) is required when --compile-with is used",
                )?),
            };
            let out_dir = request
                .out_dir
                .as_deref()
                .context("--out-dir is required when --compile-with is used")?;
            let bs_start = std::time::Instant::now();
            let resolved_build_scripts = resolve_build_scripts(
                &graph,
                &selected_roots,
                host,
                &language_roots,
                &graph_dir,
                out_dir,
                request,
                &merged_config,
                envs,
                &codegen,
                compiler_client,
                &socket,
            )
            .await?;
            let build_scripts_ms = bs_start.elapsed().as_millis();
            let build_scripts_count = resolved_build_scripts.len();
            let emit_start = std::time::Instant::now();
            let emitted = emit_source_graphs(
                &selected_roots,
                &graph,
                host,
                &language_roots,
                &graph_dir,
                &codegen,
                Some(&resolved_build_scripts),
                true,
            )?;
            let emit_graphs_ms = emit_start.elapsed().as_millis();
            let compile_start = std::time::Instant::now();
            compile_emitted_graphs(
                compiler_client,
                &socket,
                out_dir,
                request,
                selected_roots.len(),
                &emitted,
            )
            .await?;
            let compile_roots_ms = compile_start.elapsed().as_millis();
            let total_ms = build_scripts_ms + emit_graphs_ms + compile_roots_ms;
            println!("phase-timing build_scripts_ms={build_scripts_ms} count={build_scripts_count}");
            println!("phase-timing emit_graphs_ms={emit_graphs_ms}");
            println!("phase-timing compile_roots_ms={compile_roots_ms} roots={}", emitted.len());
            println!("phase-timing total_exec_ms={total_ms}");
        } else {
            emit_source_graphs(
                &selected_roots,
                &graph,
                host,
                &language_roots,
                &graph_dir,
                &codegen,
                None,
                true,
            )?;
        }
    } else {
        println!("PLAN-ONLY no source-graph emission or compiler execution requested");
    }
    Ok(())
}

pub(super) async fn discover_host_triple(cargo_bin: &str) -> Result<String> {
    let output = crate::publish_verify::isolated_command(cargo_bin)
        .arg("-Vv")
        .output()
        .await?;
    if output.status.success() {
        if let Some(host) = std::str::from_utf8(&output.stdout)?
            .lines()
            .find_map(|line| line.strip_prefix("host: "))
        {
            return Ok(host.trim().to_owned());
        }
    }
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

pub(super) fn manifest_working_dir(cargo_build_args: &[String]) -> Result<PathBuf> {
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

/// `<bootstrap>` when a configured `core` library unit lives at `<bootstrap>/core/src/lib.rs`.
pub(super) fn configured_language_roots(graph: &SerializedUnitGraph) -> Option<PathBuf> {
    for unit in &graph.units {
        if target_kind_str(&unit.target) == "library" && crate_name(&unit.target) == "core" {
            if let Some(src_path) = &unit.target.src_path {
                if let Some(core_dir) = src_path.parent().and_then(Path::parent) {
                    if core_dir.file_name().is_some_and(|name| name == "core") {
                        if let Some(bootstrap) = core_dir.parent() {
                            return Some(bootstrap.to_path_buf());
                        }
                    }
                }
            }
        }
    }
    None
}

/// Infer `<bootstrap>` from the graph, else `<workspace>/bootstrap`.
fn infer_language_roots(graph: &SerializedUnitGraph, workspace_dir: &Path) -> PathBuf {
    configured_language_roots(graph).unwrap_or_else(|| workspace_dir.join("bootstrap"))
}

/// `<package> <version>: <target kinds>` for every build script and proc macro target in the
/// graph, once each.
pub(super) fn host_tool_units(graph: &SerializedUnitGraph) -> Result<Vec<String>> {
    let mut found = BTreeSet::new();
    for unit in &graph.units {
        if unit
            .target
            .kind
            .iter()
            .any(|kind| kind == "custom-build" || kind == "proc-macro")
        {
            let pkg = parse_pkg_id(&unit.pkg_id)?;
            found.insert(format!(
                "{} {}: {}",
                pkg.name,
                pkg.version,
                unit.target.kind.join(",")
            ));
        }
    }
    Ok(found.into_iter().collect())
}

/// The package names of the graph's roots, sorted, once each.
pub(super) fn root_package_names(graph: &SerializedUnitGraph) -> Result<Vec<String>> {
    let mut names = BTreeSet::new();
    for &index in &graph.roots {
        let unit = graph
            .units
            .get(index)
            .with_context(|| format!("root unit index {index} out of bounds"))?;
        names.insert(parse_pkg_id(&unit.pkg_id)?.name);
    }
    Ok(names.into_iter().collect())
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

fn is_builtin_host_crate_name(name: &str) -> bool {
    matches!(
        name,
        "core"
            | "alloc"
            | "std"
            | "eko"
            | "compiler_builtins"
            | "panic_abort"
            | "unwind"
            | "std_detect"
            | "proc_macro"
    )
}

fn resolve_host_ekostd_root(bootstrap_dir: &Path) -> Option<PathBuf> {
    let has_layout = |dir: &Path| {
        [
            "bootstrap/core/src/lib.rs",
            "bootstrap/alloc/src/lib.rs",
            "bootstrap/compiler_builtins/src/lib.rs",
            "bootstrap/libm-rs/src/lib.rs",
            "src/lib.rs",
            "crates/eko-host-std/src/lib.rs",
        ]
        .iter()
        .all(|rel| dir.join(rel).is_file())
    };
    let mut candidates = Vec::new();
    if let Some(raw) = std::env::var_os("EKO_STD_ROOT") {
        if !raw.is_empty() {
            candidates.push(PathBuf::from(raw));
        }
    }
    let bootstrap = bootstrap_dir
        .canonicalize()
        .unwrap_or_else(|_| bootstrap_dir.to_path_buf());
    if let Some(parent) = bootstrap.parent() {
        candidates.push(parent.to_path_buf());
    }
    candidates.push(bootstrap);
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("ekostd"));
        if let Some(parent) = cwd.parent() {
            candidates.push(parent.join("ekostd"));
        }
    }
    candidates.into_iter().find(|candidate| has_layout(candidate)).map(|found| {
        found.canonicalize().unwrap_or(found)
    })
}

fn ekostd_libm_rs_features(triple: &str) -> Vec<&'static str> {
    let mut parts = triple.split('-');
    let arch = parts.next().unwrap_or("");
    let _vendor = parts.next();
    let os = parts.next().unwrap_or("");
    if os == "macos" || os == "linux" || (arch == "aarch64" && os == "none") {
        vec!["arch", "eko-shim"]
    } else {
        vec!["eko-shim"]
    }
}

#[allow(clippy::too_many_arguments)]
fn push_host_ekostd_unit(
    units: &mut Vec<Value>,
    key: &str,
    package_name: &str,
    package_version: &str,
    crate_name: &str,
    logical_root: &str,
    edition: &str,
    target_triple: &str,
    crate_root: &Path,
    features: &[&str],
) {
    units.push(json!({
        "key": key,
        "identity": {
            "package_namespace": "ekostd",
            "package_name": package_name,
            "package_version": package_version,
            "crate_name": crate_name,
            "logical_target": crate_name,
            "logical_root": logical_root,
            "kind": "library",
            "role": "host",
            "target_triple": target_triple,
            "edition": edition,
            "panic_strategy": "abort",
            "features": features,
            "cfg": []
        },
        "crate_root": crate_root.display().to_string(),
        "generator": "none",
        "semantics": {
            "debug_assertions": false,
            "overflow_checks": false,
            "rustflags": ["-Cpanic=abort"]
        }
    }));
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
        // An explicit `alloc` language root requires `core` to be present first.
        if language_name == "alloc" && roots.is_empty() {
            break;
        }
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

fn is_solana_triple(triple: &str) -> bool {
    triple.ends_with("-solana-solana")
        || triple == "solana-solana"
        || triple.starts_with("sbf-")
        || triple.starts_with("sbpf")
}

fn effective_panic_strategy(unit: &SerializedUnit) -> &str {
    if unit.platform.as_deref().is_some_and(is_solana_triple) {
        return "abort";
    }
    match unit.profile.panic.as_deref() {
        Some("unwind") => "unwind",
        Some("immediate-abort") => "immediate-abort",
        _ => "abort",
    }
}

struct EmittedGraph {
    root_key: String,
    graph_path: PathBuf,
    target_name: String,
    target_triple: String,
    expects_linked_image: bool,
    is_host_tool: bool,
    profile_opt_level: String,
}

/// Per-plan codegen additions applied to `role == "target"` units only.
#[derive(Default)]
#[allow(clippy::option_option)]
struct TargetCodegen<'a> {
    build_script_bootstrap: Option<Option<&'a str>>,
    target_cpu: Option<&'a str>,
    cpu_flag: bool,
    enzo_device: Option<&'a str>,
    config_rustflags: Option<&'a CargoConfigRustflags>,
    rustflags: &'a [String],
    unit_cfg: &'a [(String, String)],
}

fn push_unit_cfg(unit: &mut Value, spec: &str) {
    let val = json!(spec);
    if let Some(cfg) = unit["identity"]["cfg"].as_array_mut() {
        cfg.push(val.clone());
    }
    if let Some(cfg) = unit.get_mut("cfg").and_then(Value::as_array_mut) {
        cfg.push(val);
    }
}

fn rustflags_has_cfg(flags: &[Value], target_cfg: &str) -> bool {
    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            Some("--cfg") => {
                if flags.get(i + 1).and_then(Value::as_str) == Some(target_cfg) {
                    return true;
                }
                i += 2;
            }
            Some(flag) if flag.strip_prefix("--cfg=") == Some(target_cfg) => return true,
            _ => i += 1,
        }
    }
    false
}

/// `with_cfg` is false for language-root and injected sysroot units: the compile driver matches a language
/// root to its library unit by cfg, so those units must keep exactly the cfg the language root
/// declares. They still receive the codegen flags.
fn apply_target_codegen(unit: &mut Value, codegen: &TargetCodegen<'_>, with_cfg: bool) {
    let is_target = unit["identity"]["role"].as_str() == Some("target");
    let target_triple = unit["identity"]["target_triple"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let is_solana = is_solana_triple(&target_triple);
    if is_target {
        if let Some(config_rf) = codegen.config_rustflags {
            let mut cfg_specs = Vec::new();
            let resolved = config_rf.flags_for_triple(&target_triple, with_cfg, &mut cfg_specs);
            if let Some(flags) = unit["semantics"]["rustflags"].as_array_mut() {
                flags.extend(resolved.into_iter().map(|flag| json!(flag)));
            }
            if with_cfg {
                for spec in cfg_specs {
                    push_unit_cfg(unit, &spec);
                }
            }
        }
        if !is_solana {
            if let Some(cpu) = codegen.target_cpu {
                if codegen.cpu_flag {
                    if let Some(flags) = unit["semantics"]["rustflags"].as_array_mut() {
                        flags.push(json!(format!("-Ctarget-cpu={cpu}")));
                    }
                }
                if with_cfg {
                    push_unit_cfg(unit, &format!("eko_cpu=\"{cpu}\""));
                }
            }
        }
        if let Some(flags) = unit["semantics"]["rustflags"].as_array_mut() {
            flags.extend(codegen.rustflags.iter().map(|flag| json!(flag)));
        }
        if !is_solana
            && with_cfg
            && codegen.unit_cfg.is_empty()
            && codegen.enzo_device.is_some_and(|dev| dev != "none")
        {
            push_unit_cfg(unit, "enzo");
            if let Some(flags) = unit["semantics"]["rustflags"].as_array_mut() {
                if !rustflags_has_cfg(flags, "enzo") {
                    flags.push(json!("--cfg=enzo"));
                }
            }
        }
        let pkg = unit["identity"]["package_name"]
            .as_str()
            .unwrap_or("")
            .to_string();
        for (p, c) in codegen.unit_cfg {
            if *p == pkg {
                push_unit_cfg(unit, c);
            }
        }
    }
    canonicalize_unit_cfg(unit);
    if let Some(flags) = unit["semantics"]["rustflags"].as_array_mut() {
        coalesce_codegen_flags(flags);
    }
}

fn canonicalize_unit_cfg(unit: &mut Value) {
    fn sort_cfg(cfg: &mut Vec<Value>) {
        cfg.sort_unstable_by(|a, b| a.as_str().cmp(&b.as_str()));
        cfg.dedup();
    }
    if let Some(cfg) = unit["identity"]["cfg"].as_array_mut() {
        sort_cfg(cfg);
    }
    if let Some(cfg) = unit.get_mut("cfg").and_then(Value::as_array_mut) {
        sort_cfg(cfg);
    }
}

// Keep flag order and repeated options (notably link-arg), but use the
// single-token spelling expected by source-graph compiler semantics.
fn coalesce_codegen_flags(flags: &mut Vec<Value>) {
    let mut input = std::mem::take(flags).into_iter().peekable();
    while let Some(flag) = input.next() {
        if flag.as_str() == Some("-C")
            && let Some(opt) = input.peek().and_then(Value::as_str)
            && !opt.is_empty()
            && !opt.starts_with('-')
        {
            flags.push(json!(format!("-C{opt}")));
            input.next();
        } else {
            flags.push(flag);
        }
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
    Ok(emit_source_graphs(
        &selected_roots,
        &graph,
        host,
        &inferred,
        out_dir,
        &TargetCodegen::default(),
        None,
        true,
    )?
    .into_iter()
    .map(|item| (item.root_key, item.graph_path))
    .collect())
}

/// Backend cfgs that keep `RustCrypto` and `dalek` crates on their portable code paths when
/// compiled against bootstrap language roots. Their `aarch64` and `x86_64` SIMD backends import
/// NEON/AES/SHA2 and AVX2/AVX512 intrinsics that bootstrap `core::arch` does not provide.
/// The cfg names and values are the ones each crate documents for forcing its software backend.
fn bootstrap_portable_backend_cfg(package_name: &str, triple: &str) -> Vec<String> {
    if !triple.starts_with("aarch64") && !triple.starts_with("x86_64") {
        return Vec::new();
    }
    let cfg: &[&str] = match package_name {
        "aes" => &["aes_backend=\"soft\"", "aes_force_soft"],
        "polyval" => &["polyval_backend=\"soft\"", "polyval_force_soft"],
        "poly1305" => &["poly1305_backend=\"soft\"", "poly1305_force_soft"],
        "chacha20" => &["chacha20_backend=\"soft\"", "chacha20_force_soft"],
        "sha2" => &["sha2_backend=\"soft\"", "sha2_force_soft"],
        "curve25519-dalek" => &["curve25519_dalek_backend=\"serial\""],
        _ => &[],
    };
    cfg.iter().map(|entry| (*entry).to_owned()).collect()
}

#[allow(clippy::too_many_lines)]
fn emit_source_graphs(
    roots: &[usize],
    graph: &SerializedUnitGraph,
    host: &str,
    bootstrap_dir: &Path,
    out_dir: &Path,
    codegen: &TargetCodegen<'_>,
    resolved_build_scripts: Option<&HashMap<usize, ResolvedBuildScript>>,
    announce: bool,
) -> Result<Vec<EmittedGraph>> {
    fs::create_dir_all(out_dir).with_context(|| {
        format!(
            "creating source-graph output directory {}",
            out_dir.display()
        )
    })?;
    let mut sorted_roots: Vec<usize> = roots.to_vec();
    sorted_roots.sort_by_key(|&idx| unit_key(idx));

    let sticky_fan_in = sticky_reverse_fan_in(graph);
    let sticky_env = sticky_crates_from_env();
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
        let keep_host = resolved_build_scripts.map(|_| {
            host_units_to_keep(root_idx, &closure, graph, host, &language_units)
        });
        let (root_role, root_triple) = unit_role_and_triple(root_unit, host);
        let root_kind = target_kind_str(&root_unit.target);
        let is_host_tool =
            matches!(root_kind, "build-script" | "proc-macro") && root_role == "host";
        let mut host_tool_deps: Vec<usize> = Vec::new();

        let mut units_json = Vec::with_capacity(closure.len());
        let mut edges_json = Vec::new();
        let mut identities = HashMap::<String, usize>::new();

        for &unit_idx in &closure {
            let unit = &graph.units[unit_idx];
            if unit.mode == "run-custom-build" {
                continue;
            }
            if let Some(keep) = &keep_host {
                let kind = target_kind_str(&unit.target);
                let (role, _) = unit_role_and_triple(unit, host);
                if kind == "build-script" && unit_idx != root_idx {
                    continue;
                }
                if role == "host" && !keep.contains(&unit_idx) {
                    continue;
                }
            }
            if is_host_tool
                && unit_idx != root_idx
                && is_builtin_host_crate_name(&crate_name(&unit.target))
            {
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
            let panic_strategy = if is_host_tool {
                "abort"
            } else {
                effective_panic_strategy(unit)
            };
            let mut rustflags = if panic_strategy == "abort" {
                vec!["-Cpanic=abort".to_owned()]
            } else {
                Vec::new()
            };
            if let Some(strip) = unit.profile.strip.as_deref() {
                if matches!(strip, "symbols" | "debuginfo" | "none") {
                    rustflags.push(format!("-Cstrip={strip}"));
                }
            }
            let cfg = bootstrap_portable_backend_cfg(&pkg.name, &triple);
            let mut projected = json!({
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
                    "cfg": cfg
                },
                "crate_root": crate_root,
                "generator": "none",
                "semantics": {
                    "debug_assertions": if is_host_tool {
                        false
                    } else {
                        unit.profile.debug_assertions
                    },
                    "overflow_checks": if is_host_tool {
                        false
                    } else {
                        unit.profile.overflow_checks
                    },
                    "rustflags": rustflags
                }
            });
            apply_target_codegen(&mut projected, codegen, !language_units.contains(&unit_idx));
            if let Some(resolved) = resolved_build_scripts {
                apply_resolved_build_script_outputs(
                    &mut projected,
                    unit_idx,
                    unit,
                    graph,
                    host,
                    resolved,
                )?;
                canonicalize_unit_cfg(&mut projected);
            }
            if let Some(previous) = identities.insert(projected["identity"].to_string(), unit_idx) {
                ensure!(
                    previous == unit_idx,
                    "distinct Cargo units {} and {} collapse to one source identity; refusing lossy projection",
                    unit_key(previous),
                    key
                );
            }
            if is_sticky_candidate(unit, &pkg.name, sticky_fan_in[unit_idx], &sticky_env) {
                projected["sticky"] = json!(true);
            }
            units_json.push(projected);
            if is_host_tool {
                if unit_idx != root_idx {
                    host_tool_deps.push(unit_idx);
                }
                continue;
            }

            let mut sorted_deps: Vec<&SerializedUnitDep> = unit.dependencies.iter().collect();
            sorted_deps.sort_by_key(|dep| (dep.extern_crate_name.clone(), unit_key(dep.index)));
            for dep in sorted_deps {
                if language_units.contains(&unit_idx) || language_units.contains(&dep.index) {
                    continue;
                }
                let dep_unit = graph.units.get(dep.index).with_context(|| {
                    format!("dependency unit index {} out of bounds", dep.index)
                })?;
                if let Some(keep) = &keep_host {
                    let dep_role = unit_role_and_triple(dep_unit, host).0;
                    if dep_unit.mode == "run-custom-build"
                        || (target_kind_str(&dep_unit.target) == "build-script"
                            && dep.index != root_idx)
                        || (dep_role == "host" && !keep.contains(&dep.index))
                    {
                        continue;
                    }
                }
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

        if is_host_tool {
            let ekostd_root = resolve_host_ekostd_root(bootstrap_dir).with_context(|| {
                format!(
                    "missing ekostd source tree for host build-script/proc-macro compilation: expected bootstrap/{{core,alloc,compiler_builtins,libm-rs}}, src/lib.rs and crates/eko-host-std next to --language-roots ({}) or in EKO_STD_ROOT",
                    bootstrap_dir.display()
                )
            })?;
            let core_lib = ekostd_root.join("bootstrap/core/src/lib.rs");
            let alloc_lib = ekostd_root.join("bootstrap/alloc/src/lib.rs");
            let cb_lib = ekostd_root.join("bootstrap/compiler_builtins/src/lib.rs");
            let libm_lib = ekostd_root.join("bootstrap/libm-rs/src/lib.rs");
            let eko_lib = ekostd_root.join("src/lib.rs");
            let host_std_lib = ekostd_root.join("crates/eko-host-std/src/lib.rs");
            let proc_macro_lib = ekostd_root.join("crates/eko-proc-macro/src/lib.rs");

            language_roots.clear();
            language_roots.push(json!({
                "crate": "core",
                "crate_root": core_lib.display().to_string(),
                "edition": "2024",
                "panic_strategy": "abort",
                "target_triple": root_triple,
                "cfg": []
            }));
            language_roots.push(json!({
                "crate": "alloc",
                "crate_root": alloc_lib.display().to_string(),
                "edition": "2024",
                "panic_strategy": "abort",
                "target_triple": root_triple,
                "cfg": []
            }));

            push_host_ekostd_unit(
                &mut units_json,
                "core",
                "eko-core",
                "0.0.1",
                "core",
                "bootstrap/core/src/lib.rs",
                "2024",
                &root_triple,
                &core_lib,
                &[],
            );
            push_host_ekostd_unit(
                &mut units_json,
                "alloc",
                "eko-alloc",
                "0.0.1",
                "alloc",
                "bootstrap/alloc/src/lib.rs",
                "2024",
                &root_triple,
                &alloc_lib,
                &[],
            );
            push_host_ekostd_unit(
                &mut units_json,
                "compiler_builtins",
                "eko-compiler-builtins",
                "0.0.1",
                "compiler_builtins",
                "bootstrap/compiler_builtins/src/lib.rs",
                "2021",
                &root_triple,
                &cb_lib,
                &[],
            );
            let libm_features = ekostd_libm_rs_features(&root_triple);
            push_host_ekostd_unit(
                &mut units_json,
                "libm_rs",
                "libm-rs",
                "0.1.0",
                "libm_rs",
                "bootstrap/libm-rs/src/lib.rs",
                "2021",
                &root_triple,
                &libm_lib,
                &libm_features,
            );
            push_host_ekostd_unit(
                &mut units_json,
                "eko",
                "ekostd",
                "0.2.13",
                "eko",
                "src/lib.rs",
                "2021",
                &root_triple,
                &eko_lib,
                &[],
            );
            push_host_ekostd_unit(
                &mut units_json,
                "std",
                "eko-host-std",
                "0.0.1",
                "std",
                "crates/eko-host-std/src/lib.rs",
                "2021",
                &root_triple,
                &host_std_lib,
                &[],
            );
            let has_proc_macros = host_tool_deps.iter().any(|&idx| {
                let unit = &graph.units[idx];
                target_kind_str(&unit.target) == "proc-macro"
                    || crate_name(&unit.target) == "proc_macro2"
                    || sorted_features(unit).iter().any(|f| *f == "proc-macro")
            });
            if has_proc_macros {
                ensure!(
                    proc_macro_lib.is_file(),
                    "missing {} for build-script/proc-macro host compilation",
                    proc_macro_lib.display()
                );
                push_host_ekostd_unit(
                    &mut units_json,
                    "proc_macro",
                    "eko-proc-macro",
                    "0.0.1",
                    "proc_macro",
                    "crates/eko-proc-macro/src/lib.rs",
                    "2024",
                    &root_triple,
                    &proc_macro_lib,
                    &["host-std"],
                );
            }

            edges_json.clear();
            let mut seen_edges = HashSet::<(String, String)>::new();
            let mut push_edge = |from: &str, extern_name: &str, to: &str, kind: &str| {
                if seen_edges.insert((from.to_owned(), extern_name.to_owned())) {
                    edges_json.push(json!({
                        "from": from,
                        "extern_name": extern_name,
                        "to": to,
                        "kind": kind,
                        "role": "host"
                    }));
                }
            };
            push_edge("eko", "libm_rs", "libm_rs", "rust");
            push_edge("std", "eko", "eko", "rust");
            push_edge(&root_key, "std", "std", "rust");
            push_edge(&root_key, "compiler_builtins", "compiler_builtins", "rust");
            if has_proc_macros {
                push_edge("proc_macro", "eko", "eko", "rust");
                push_edge("proc_macro", "std", "std", "rust");
            }
            for &dep_idx in &host_tool_deps {
                let dep_key = unit_key(dep_idx);
                push_edge(&dep_key, "std", "std", "rust");
                if has_proc_macros {
                    push_edge(&dep_key, "proc_macro", "proc_macro", "rust");
                }
            }
            let mut key_for = HashMap::<usize, String>::new();
            key_for.insert(root_idx, root_key.clone());
            for &dep_idx in &host_tool_deps {
                key_for.insert(dep_idx, unit_key(dep_idx));
            }
            for from_idx in std::iter::once(root_idx).chain(host_tool_deps.iter().copied()) {
                let from_key = key_for[&from_idx].clone();
                for dep in &graph.units[from_idx].dependencies {
                    let dep_unit = &graph.units[dep.index];
                    let dep_crate = crate_name(&dep_unit.target);
                    if dep_crate == "eko" {
                        push_edge(&from_key, &dep.extern_crate_name, "eko", "rust");
                        continue;
                    }
                    if has_proc_macros && dep_crate == "proc_macro" {
                        push_edge(&from_key, &dep.extern_crate_name, "proc_macro", "rust");
                        continue;
                    }
                    if is_builtin_host_crate_name(&dep_crate) {
                        continue;
                    }
                    if let Some(to_key) = key_for.get(&dep.index) {
                        let kind = if target_kind_str(&dep_unit.target) == "proc-macro" {
                            "proc-macro"
                        } else {
                            "rust"
                        };
                        push_edge(&from_key, &dep.extern_crate_name, to_key, kind);
                    }
                }
            }
        }

        let core_lib = bootstrap_dir.join("core/src/lib.rs");
        let alloc_lib = bootstrap_dir.join("alloc/src/lib.rs");
        if !is_host_tool && language_roots.is_empty() && core_lib.is_file() && alloc_lib.is_file() {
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
                let mut unit = json!({
                    "key": key,
                    "identity": {
                        "package_namespace": "sysroot",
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
                });
                apply_target_codegen(&mut unit, codegen, false);
                unit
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

            let proc_macro_lib = [
                bootstrap_dir.join("proc_macro/src/lib.rs"),
                bootstrap_dir.join(concat!("eko", "_proc_macro/src/lib.rs")),
            ]
            .into_iter()
            .find(|cand| cand.is_file())
            .or_else(|| {
                bootstrap_dir
                    .parent()
                    .map(|parent| parent.join(concat!("crates/eko", "-proc-macro/src/lib.rs")))
                    .filter(|cand| cand.is_file())
            });
            if let Some(proc_macro_lib) = proc_macro_lib {
                let pm_keys: Vec<String> = units_json
                    .iter()
                    .filter(|u| u["identity"]["kind"].as_str() == Some("proc-macro"))
                    .filter_map(|u| u["key"].as_str().map(str::to_owned))
                    .collect();
                if !pm_keys.is_empty() {
                    units_json.push(json!({
                        "key": "sysroot-proc-macro",
                        "identity": {
                            "package_namespace": "sysroot",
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
                        "crate_root": proc_macro_lib.display().to_string(),
                        "generator": "none",
                        "semantics": {
                            "debug_assertions": root_unit.profile.debug_assertions,
                            "overflow_checks": root_unit.profile.overflow_checks,
                            "rustflags": ["-Cpanic=abort"]
                        }
                    }));
                    for pm_key in pm_keys {
                        if !edges_json.iter().any(|e| {
                            e["from"].as_str() == Some(pm_key.as_str())
                                && e["extern_name"].as_str() == Some("proc_macro")
                        }) {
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
            }

            let non_sysroot_keys: Vec<String> = units_json
                .iter()
                .filter(|u| {
                    u["identity"]["package_namespace"].as_str() != Some("sysroot")
                        && u["identity"]["role"].as_str() == Some(root_role)
                        && u["identity"]["kind"].as_str() != Some("proc-macro")
                })
                .filter_map(|u| u["key"].as_str().map(str::to_owned))
                .collect();

            let is_freestanding = root_triple.ends_with("-none")
                || root_triple.ends_with("-uefi")
                || root_triple.contains("-none-");
            let std_lib = bootstrap_dir.join("std/src/lib.rs");
            let std_detect_lib = bootstrap_dir.join("std_detect/src/lib.rs");
            let unwind_lib = bootstrap_dir.join("unwind/src/lib.rs");
            let panic_abort_lib = bootstrap_dir.join("panic_abort/src/lib.rs");
            let rsw_core_lib = bootstrap_dir.join("rustc-std-workspace-core/lib.rs");
            let rsw_alloc_lib = bootstrap_dir.join("rustc-std-workspace-alloc/lib.rs");
            let cb_lib = bootstrap_dir.join("compiler-builtins/compiler-builtins/src/lib.rs");
            let std_registry_deps = if !is_freestanding
                && std_lib.is_file()
                && std_detect_lib.is_file()
                && unwind_lib.is_file()
                && panic_abort_lib.is_file()
                && rsw_core_lib.is_file()
                && rsw_alloc_lib.is_file()
                && cb_lib.is_file()
            {
                match (
                    find_cargo_registry_crate("libc-0.2."),
                    find_cargo_registry_crate("hashbrown-"),
                    find_cargo_registry_crate("cfg-if-1."),
                    find_cargo_registry_crate("rustc-demangle-0.1."),
                ) {
                    (Some(libc_lib), Some(hashbrown_lib), Some(cfg_if_lib), Some(demangle_lib)) => {
                        Some((libc_lib, hashbrown_lib, cfg_if_lib, demangle_lib))
                    }
                    _ => None,
                }
            } else {
                None
            };

            if let Some((libc_lib, hashbrown_lib, cfg_if_lib, demangle_lib)) = std_registry_deps {
                let cb_manifest_path =
                    bootstrap_dir.join("compiler-builtins/compiler-builtins/Cargo.toml");
                let cb_manifest_text = fs::read_to_string(&cb_manifest_path)
                    .with_context(|| format!("read {}", cb_manifest_path.display()))?;
                let cb_manifest: toml::Value = toml::from_str(&cb_manifest_text)
                    .with_context(|| format!("parse {}", cb_manifest_path.display()))?;
                let cb_core_facade = cb_manifest
                    .get("dependencies")
                    .and_then(toml::Value::as_table)
                    .and_then(|deps| {
                        deps.iter().find_map(|(name, spec)| {
                            let package = spec
                                .get("package")
                                .and_then(toml::Value::as_str)
                                .unwrap_or(name.as_str());
                            (package == "rustc-std-workspace-core").then(|| name.replace('-', "_"))
                        })
                    });
                let libc_manifest = libc_lib
                    .parent()
                    .and_then(Path::parent)
                    .context("libc source lacks a package directory")?
                    .join("Cargo.toml");
                let libc_manifest_text = fs::read_to_string(&libc_manifest)
                    .with_context(|| format!("read {}", libc_manifest.display()))?;
                let libc_manifest: toml::Value = toml::from_str(&libc_manifest_text)?;
                let libc_core = libc_manifest
                    .get("dependencies")
                    .and_then(toml::Value::as_table)
                    .and_then(|deps| {
                        deps.iter().find(|(name, spec)| {
                            spec.get("package")
                                .and_then(toml::Value::as_str)
                                .unwrap_or(name.as_str())
                                == "rustc-std-workspace-core"
                        })
                    })
                    .context("libc manifest lacks rustc-std-workspace-core dependency")?
                    .0
                    .replace('-', "_");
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

                // `sysroot-core` and `sysroot-alloc` are declared in `language_roots`; the
                // source-graph compiler forbids package dependency edges touching language
                // declaration units and wires `core` and `alloc` automatically for every non-core unit.
                if let Some(extern_name) = cb_core_facade {
                    edges_json.push(json!({
                        "from": "sysroot-compiler-builtins",
                        "extern_name": extern_name,
                        "to": "sysroot-rustc-std-workspace-core",
                        "kind": "rust",
                        "role": root_role
                    }));
                }
                for (from, extern_name, to) in [
                    (
                        "sysroot-std",
                        "compiler_builtins",
                        "sysroot-compiler-builtins",
                    ),
                    ("sysroot-std", "libc", "sysroot-libc"),
                    ("sysroot-std", "hashbrown", "sysroot-hashbrown"),
                    ("sysroot-std", "cfg_if", "sysroot-cfg-if"),
                    ("sysroot-std", "rustc_demangle", "sysroot-rustc-demangle"),
                    ("sysroot-std", "std_detect", "sysroot-std-detect"),
                    ("sysroot-std", "unwind", "sysroot-unwind"),
                    ("sysroot-std", "panic_abort", "sysroot-panic-abort"),
                    (
                        "sysroot-libc",
                        libc_core.as_str(),
                        "sysroot-rustc-std-workspace-core",
                    ),
                    (
                        "sysroot-hashbrown",
                        "core",
                        "sysroot-rustc-std-workspace-core",
                    ),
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

                let windows = root_triple.split('-').any(|part| part == "windows");
                for (from, enabled) in [
                    ("sysroot-std-detect", !windows),
                    (
                        "sysroot-unwind",
                        !(windows && root_triple.ends_with("msvc")),
                    ),
                ] {
                    if enabled {
                        edges_json.push(json!({
                            "from": from, "extern_name": "libc", "to": "sysroot-libc",
                            "kind": "rust", "role": root_role,
                        }));
                    }
                }
                for u_key in non_sysroot_keys {
                    if !edges_json.iter().any(|e| {
                        e["from"].as_str() == Some(u_key.as_str())
                            && e["extern_name"].as_str() == Some("std")
                    }) {
                        edges_json.push(json!({
                            "from": u_key,
                            "extern_name": "std",
                            "to": "sysroot-std",
                            "kind": "rust",
                            "role": root_role
                        }));
                    }
                }
            } else {
                // `#![no_std]` / bare-metal / UEFI bootstrap: `core` and `alloc` are supplied via
                // `language_roots` (the source-graph compiler forbids edges touching
                // `sysroot-core`/`sysroot-alloc` and injects both automatically). Wire
                // `compiler_builtins` when present so target binaries emit and link intrinsic
                // symbols (`memcpy`, `memset`, `memmove`, `memcmp`).
                let bootstrap_cb_lib = bootstrap_dir.join("compiler_builtins/src/lib.rs");
                let cb_spec = if bootstrap_cb_lib.is_file() {
                    Some((bootstrap_cb_lib, Vec::new()))
                } else if cb_lib.is_file() {
                    Some((
                        cb_lib,
                        vec!["arch", "compiler-builtins", "default", "unmangled-names"],
                    ))
                } else {
                    None
                };
                let existing_cb_key = units_json
                    .iter()
                    .find(|u| {
                        u["identity"]["crate_name"].as_str() == Some("compiler_builtins")
                            && u["identity"]["role"].as_str() == Some(root_role)
                            && u["identity"]["target_triple"].as_str() == Some(root_triple.as_str())
                    })
                    .and_then(|u| u["key"].as_str().map(str::to_owned));
                let cb_unit_key = if let Some(existing) = existing_cb_key {
                    Some(existing)
                } else if let Some((cb_path, cb_features)) = cb_spec {
                    units_json.push(make_sysroot_unit(
                        "sysroot-compiler-builtins",
                        "compiler_builtins",
                        "compiler_builtins",
                        &cb_path,
                        root_role,
                        &root_triple,
                        cb_features,
                        vec![],
                    ));
                    Some("sysroot-compiler-builtins".to_owned())
                } else {
                    None
                };
                if let Some(cb_key) = cb_unit_key {
                    if root_key != cb_key
                        && non_sysroot_keys.iter().any(|k| k == &root_key)
                        && !edges_json.iter().any(|e| {
                            e["from"].as_str() == Some(root_key.as_str())
                                && e["extern_name"].as_str() == Some("compiler_builtins")
                        })
                    {
                        edges_json.push(json!({
                            "from": root_key,
                            "extern_name": "compiler_builtins",
                            "to": cb_key,
                            "kind": "rust",
                            "role": root_role
                        }));
                    }
                }
            }
        }

        let mut source_graph = json!({
            "schema": "eko.source-graph/1",
            "root": root_key,
            "units": units_json,
            "edges": edges_json,
            "language_roots": language_roots,
        });
        if let Some(bootstrap) = codegen.build_script_bootstrap {
            source_graph["build_script_bootstrap"] = match bootstrap {
                Some(value) => json!([value]),
                None => json!([]),
            };
        }
        let safe_name = root_key.replace(['/', ':', '@'], "_");
        let graph_path = out_dir.join(format!("{safe_name}.source-graph.json"));
        let mut body = serde_json::to_vec(&source_graph)?;
        body.push(b'\n');
        fs::write(&graph_path, body)
            .with_context(|| format!("writing source-graph {}", graph_path.display()))?;
        if announce {
            println!("SOURCE-GRAPH root={root_key} path={}", graph_path.display());
        }
        let (_, root_triple) = unit_role_and_triple(root_unit, host);
        let root_kind = target_kind_str(&root_unit.target);
        emitted.push(EmittedGraph {
            root_key,
            graph_path,
            target_name: root_unit.target.name.clone(),
            target_triple: root_triple,
            expects_linked_image: root_kind == "binary",
            is_host_tool: matches!(root_kind, "proc-macro" | "build-script"),
            profile_opt_level: root_unit.profile.opt_level.clone(),
        });
    }
    Ok(emitted)
}

#[derive(Debug, Clone, Default)]
struct ResolvedBuildScript {
    cfgs: Vec<String>,
    envs: Vec<(String, String)>,
    inputs: Vec<String>,
    outputs: Vec<String>,
    link_libs: Vec<String>,
    link_search: Vec<String>,
    link_args: Vec<String>,
    link_arg_bins: Vec<String>,
    link_arg_bin: Vec<(String, String)>,
}

fn host_units_to_keep(
    root_idx: usize,
    closure: &[usize],
    graph: &SerializedUnitGraph,
    host: &str,
    language_units: &HashSet<usize>,
) -> HashSet<usize> {
    let mut keep = HashSet::new();
    let root = &graph.units[root_idx];
    if unit_role_and_triple(root, host).0 == "host" {
        keep.insert(root_idx);
    }
    for &idx in closure {
        let unit = &graph.units[idx];
        if target_kind_str(&unit.target) == "proc-macro" || language_units.contains(&idx) {
            keep.insert(idx);
        }
    }
    let mut order: Vec<usize> = keep.iter().copied().collect();
    let mut cursor = 0;
    while cursor < order.len() {
        let idx = order[cursor];
        cursor += 1;
        for dep in &graph.units[idx].dependencies {
            let unit = &graph.units[dep.index];
            if unit.mode == "run-custom-build" || target_kind_str(&unit.target) == "build-script" {
                continue;
            }
            if unit_role_and_triple(unit, host).0 == "host" && keep.insert(dep.index) {
                order.push(dep.index);
            }
        }
    }
    keep
}

fn push_flag_pair(flags: &mut Vec<Value>, flag: &str, value: &str, dedup: bool) {
    if dedup && flags.iter().any(|entry| entry.as_str() == Some(value)) {
        return;
    }
    flags.push(json!(flag));
    flags.push(json!(value));
}

fn apply_resolved_build_script_outputs(
    projected: &mut Value,
    unit_idx: usize,
    unit: &SerializedUnit,
    graph: &SerializedUnitGraph,
    host: &str,
    resolved: &HashMap<usize, ResolvedBuildScript>,
) -> Result<()> {
    let mut cfgs = Vec::new();
    let mut envs = BTreeMap::new();
    let mut inputs = Vec::new();
    let mut outputs = Vec::new();
    let mut link_search = Vec::new();
    let mut link_libs = Vec::new();
    let mut link_args = Vec::new();
    let mut has_producer = false;
    let is_bin = target_kind_str(&unit.target) == "binary";
    let target_name = unit.target.name.as_str();

    for dep in &unit.dependencies {
        let dep_unit = &graph.units[dep.index];
        if dep_unit.mode != "run-custom-build" {
            continue;
        }
        let Some(output) = resolved.get(&dep.index) else {
            bail!(
                "build script for unit {} was not resolved before source-graph emission",
                unit_key(dep.index)
            );
        };
        has_producer = true;
        cfgs.extend(output.cfgs.iter().cloned());
        for (key, value) in &output.envs {
            envs.insert(key.clone(), value.clone());
        }
        inputs.extend(output.inputs.iter().cloned());
        outputs.extend(output.outputs.iter().cloned());
        link_search.extend(output.link_search.iter().cloned());
        link_libs.extend(output.link_libs.iter().cloned());
        link_args.extend(output.link_args.iter().cloned());
        if is_bin {
            link_args.extend(output.link_arg_bins.iter().cloned());
            for (bin, arg) in &output.link_arg_bin {
                if bin == target_name {
                    link_args.push(arg.clone());
                }
            }
        }
    }

    if is_bin {
        let mut visited = vec![unit_idx];
        let mut cursor = 0;
        while cursor < visited.len() {
            let current = visited[cursor];
            cursor += 1;
            for dep in &graph.units[current].dependencies {
                let dep_unit = &graph.units[dep.index];
                if dep_unit.mode == "run-custom-build" {
                    if current != unit_idx {
                        if let Some(output) = resolved.get(&dep.index) {
                            link_search.extend(output.link_search.iter().cloned());
                            link_libs.extend(output.link_libs.iter().cloned());
                        }
                    }
                    continue;
                }
                if unit_role_and_triple(dep_unit, host).0 == "host"
                    && target_kind_str(&dep_unit.target) != "build-script"
                {
                    continue;
                }
                if !visited.contains(&dep.index) {
                    visited.push(dep.index);
                }
            }
        }
    }

    if !link_search.is_empty() || !link_libs.is_empty() || !link_args.is_empty() {
        let rustflags = projected["semantics"]["rustflags"]
            .as_array_mut()
            .context("source unit rustflags unavailable")?;
        for search in &link_search {
            push_flag_pair(rustflags, "-L", search, true);
        }
        for lib in &link_libs {
            push_flag_pair(rustflags, "-l", lib, true);
        }
        for arg in &link_args {
            push_flag_pair(rustflags, "-C", &format!("link-arg={arg}"), false);
        }
    }

    if !has_producer {
        return Ok(());
    }
    cfgs.sort();
    cfgs.dedup();
    for atom in &cfgs {
        push_unit_cfg(projected, atom);
    }
    inputs.sort();
    inputs.dedup();
    outputs.sort();
    outputs.dedup();
    let generator_cfg: Vec<Value> = cfgs.iter().map(|atom| json!(atom)).collect();
    let generator_env: Vec<Value> = envs
        .into_iter()
        .map(|(key, value)| json!({"key": key, "value": value}))
        .collect();
    projected["generator"] = json!({
        "status": "resolved",
        "name": "cargo-build-script",
        "inputs": inputs,
        "outputs": outputs,
        "cfg": generator_cfg,
        "env": generator_env,
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn resolve_build_scripts(
    graph: &SerializedUnitGraph,
    selected_roots: &[usize],
    host: &str,
    language_roots: &Path,
    graph_dir: &Path,
    out_dir: &Path,
    request: &PlanRequest,
    merged_config: &MergedCargoConfig,
    envs: &[(String, String)],
    codegen: &TargetCodegen<'_>,
    compiler_client: &Path,
    socket: &Path,
) -> Result<HashMap<usize, ResolvedBuildScript>> {
    let mut needed: Vec<usize> = Vec::new();
    for &root_idx in selected_roots {
        let root_unit = &graph.units[root_idx];
        if target_kind_str(&root_unit.target) == "build-script" {
            continue;
        }
        for unit_idx in topo_closure(root_idx, graph) {
            if graph.units[unit_idx].mode == "run-custom-build" && !needed.contains(&unit_idx) {
                needed.push(unit_idx);
            }
        }
    }
    if needed.is_empty() {
        return Ok(HashMap::new());
    }
    needed.sort_unstable_by_key(|&idx| unit_key(idx));

    let scripts_dir = out_dir.join("build-scripts");
    fs::create_dir_all(&scripts_dir)
        .with_context(|| format!("creating build-script directory {}", scripts_dir.display()))?;

    let mut resolved: HashMap<usize, ResolvedBuildScript> = HashMap::new();
    let mut compiled_build_images: BTreeMap<usize, PathBuf> = BTreeMap::new();
    while !needed.is_empty() {
        let mut ready_wave: Vec<(usize, usize)> = Vec::new();
        for &run_idx in &needed {
            let run_unit = &graph.units[run_idx];
            let build_idx = run_unit
                .dependencies
                .iter()
                .find_map(|dep| {
                    let unit = graph.units.get(dep.index)?;
                    (unit.mode == "build" && target_kind_str(&unit.target) == "build-script")
                        .then_some(dep.index)
                })
                .with_context(|| {
                    format!(
                        "run-custom-build unit {} has no build-script dependency",
                        unit_key(run_idx)
                    )
                })?;
            let mut ready = true;
            for unit_idx in topo_closure(build_idx, graph) {
                if graph.units[unit_idx].mode == "run-custom-build"
                    && unit_idx != run_idx
                    && needed.contains(&unit_idx)
                {
                    ready = false;
                    break;
                }
            }
            if ready {
                ready_wave.push((run_idx, build_idx));
            }
        }
        if ready_wave.is_empty() {
            bail!("build-script dependency cycle among Cargo units");
        }
        let wave_run_set: HashSet<usize> = ready_wave.iter().map(|&(run_idx, _)| run_idx).collect();
        needed.retain(|idx| !wave_run_set.contains(idx));

        // Phase 1: Prepare work dirs and compile all distinct missing build scripts in this wave concurrently.
        let mut wave_meta: Vec<(usize, usize, PathBuf, PathBuf, PathBuf)> =
            Vec::with_capacity(ready_wave.len());
        let mut seen_compile_build_idxs: HashSet<usize> = HashSet::new();
        let mut compile_tasks: tokio::task::JoinSet<Result<(usize, PathBuf)>> =
            tokio::task::JoinSet::new();

        for &(run_idx, build_idx) in &ready_wave {
            let build_unit = &graph.units[build_idx];
            let manifest_dir = find_manifest_dir(
                build_unit
                    .target
                    .src_path
                    .as_deref()
                    .context("build-script unit has no source path")?,
            )?;
            let work_dir = scripts_dir.join(format!("run-unit-{run_idx}"));
            if work_dir.exists() {
                fs::remove_dir_all(&work_dir).with_context(|| {
                    format!("resetting build-script work dir {}", work_dir.display())
                })?;
            }
            let out_subdir = work_dir.join("out");
            fs::create_dir_all(&out_subdir)
                .with_context(|| format!("creating OUT_DIR {}", out_subdir.display()))?;
            let out_subdir = fs::canonicalize(&out_subdir)?;

            if !compiled_build_images.contains_key(&build_idx)
                && seen_compile_build_idxs.insert(build_idx)
            {
                let obj_dir = work_dir.join("obj");
                fs::create_dir_all(&obj_dir)?;

                let build_graph_dir = graph_dir
                    .join("build-scripts")
                    .join(format!("run-unit-{run_idx}"));
                fs::create_dir_all(&build_graph_dir)?;
                let emitted = emit_source_graphs(
                    &[build_idx],
                    graph,
                    host,
                    language_roots,
                    &build_graph_dir,
                    codegen,
                    Some(&resolved),
                    false,
                )?;
                let build_graph = emitted
                    .first()
                    .context("build-script source graph was not emitted")?;
                let graph_path = build_graph.graph_path.clone();
                let (command, stdout_path, stderr_path) = prepare_compile_build_script_command(
                    compiler_client,
                    socket,
                    request,
                    &graph_path,
                    &obj_dir,
                    &work_dir,
                    build_unit,
                )?;
                let compiler_client_owned = compiler_client.to_path_buf();
                let work_dir_owned = work_dir.clone();
                compile_tasks.spawn(async move {
                    let built = finish_compile_build_script(
                        command,
                        &compiler_client_owned,
                        &graph_path,
                        &obj_dir,
                        &work_dir_owned,
                        &stdout_path,
                        &stderr_path,
                    )
                    .await?;
                    #[cfg(target_os = "macos")]
                    {
                        let _ = tokio::process::Command::new("codesign")
                            .args(["--force", "--sign", "-"])
                            .arg(&built)
                            .output()
                            .await;
                    }
                    Ok((build_idx, built))
                });
            }
            wave_meta.push((run_idx, build_idx, manifest_dir, work_dir, out_subdir));
        }

        while let Some(joined) = compile_tasks.join_next().await {
            let (build_idx, built) = joined.context("build-script compile task panicked")??;
            compiled_build_images.insert(build_idx, built);
        }

        // Phase 2: Execute all ready build scripts in this wave concurrently.
        let mut exec_tasks: tokio::task::JoinSet<Result<(usize, usize, PathBuf, String)>> =
            tokio::task::JoinSet::new();
        for (run_idx, build_idx, manifest_dir, work_dir, out_subdir) in wave_meta {
            let run_unit = &graph.units[run_idx];
            let build_unit = &graph.units[build_idx];
            let image = compiled_build_images
                .get(&build_idx)
                .with_context(|| format!("missing compiled build script image for unit {build_idx}"))?;

            let consumer = graph
                .units
                .iter()
                .find(|unit| {
                    unit.mode != "run-custom-build"
                        && unit.dependencies.iter().any(|dep| dep.index == run_idx)
                })
                .unwrap_or(run_unit);
            let (_, target_triple) = unit_role_and_triple(consumer, host);
            let package = parse_pkg_id(&run_unit.pkg_id)?;
            let features: Vec<String> = if !run_unit.features.is_empty() {
                run_unit.features.iter().cloned().collect()
            } else if !build_unit.features.is_empty() {
                build_unit.features.iter().cloned().collect()
            } else {
                consumer.features.iter().cloned().collect()
            };

            let command = prepare_build_script_command(
                image,
                &manifest_dir,
                &out_subdir,
                &package,
                &target_triple,
                host,
                build_unit,
                consumer,
                &features,
                merged_config,
                envs,
            );
            let package_name = package.name.clone();
            exec_tasks.spawn(async move {
                let stdout_text =
                    run_prepared_build_script(command, &work_dir, &package_name).await?;
                Ok((run_idx, build_idx, out_subdir, stdout_text))
            });
        }

        while let Some(joined) = exec_tasks.join_next().await {
            let (run_idx, build_idx, out_subdir, stdout_text) =
                joined.context("build-script execution task panicked")??;
            let build_unit = &graph.units[build_idx];
            let mut inputs = Vec::new();
            if let Some(src_path) = build_unit.target.src_path.as_deref() {
                if let Ok(canonical) = fs::canonicalize(src_path) {
                    inputs.push(canonical.display().to_string());
                }
            }
            let output = parse_build_script_outputs(
                stdout_text.as_bytes(),
                &out_subdir,
                inputs,
            )?;
            resolved.insert(run_idx, output);
        }
    }
    Ok(resolved)
}

fn find_manifest_dir(crate_root: &Path) -> Result<PathBuf> {
    let absolute = if crate_root.is_absolute() {
        crate_root.to_path_buf()
    } else {
        std::env::current_dir()?.join(crate_root)
    };
    let mut current = absolute
        .parent()
        .context("build-script source path has no parent directory")?
        .to_path_buf();
    loop {
        if current.join("Cargo.toml").is_file() {
            return fs::canonicalize(&current).with_context(|| {
                format!("resolving package root {}", current.display())
            });
        }
        if !current.pop() {
            bail!(
                "no Cargo.toml found above build-script source {}",
                crate_root.display()
            );
        }
    }
}

fn prepare_compile_build_script_command(
    compiler_client: &Path,
    socket: &Path,
    request: &PlanRequest,
    graph_path: &Path,
    obj_dir: &Path,
    work_dir: &Path,
    build_unit: &SerializedUnit,
) -> Result<(tokio::process::Command, PathBuf, PathBuf)> {
    let mut command = if request.isolated {
        crate::publish_verify::isolated_command(compiler_client)
    } else {
        tokio::process::Command::new(compiler_client)
    };
    command.arg("--socket").arg(socket).arg("compile");
    if build_unit.profile.opt_level == "0" {
        command.arg("-O0");
    } else if let Some(level) = request.opt_level.as_deref() {
        command.arg(format!("-{level}"));
    }
    for rule in &request.filter {
        command.arg("--filter").arg(rule);
    }
    if request.timing {
        command.arg("--timing");
    }
    if let Some(device) = request.enzo_device.as_deref() {
        command.arg(format!("--enzo-device={device}"));
    }
    command
        .arg("--function-objects")
        .arg(format!("--source-graph={}", graph_path.display()))
        .arg("--target")
        .arg(format!("dir={}", obj_dir.display()));
    let stdout_path = work_dir.join("compile.stdout.log");
    let stderr_path = work_dir.join("compile.stderr.log");
    let stdout_file = File::create(&stdout_path)?;
    let stderr_file = File::create(&stderr_path)?;
    command
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    Ok((command, stdout_path, stderr_path))
}

async fn finish_compile_build_script(
    mut command: tokio::process::Command,
    compiler_client: &Path,
    graph_path: &Path,
    obj_dir: &Path,
    work_dir: &Path,
    stdout_path: &Path,
    stderr_path: &Path,
) -> Result<PathBuf> {
    let status = command
        .status()
        .await
        .with_context(|| format!("invoking {} for build script", compiler_client.display()))?;
    if !status.success() {
        let diagnostic = first_diagnostic_from_file(stderr_path)
            .or_else(|| first_diagnostic_from_file(stdout_path))
            .unwrap_or_else(|| "no compiler output".to_owned());
        bail!("compiling build script failed: {diagnostic}");
    }
    let image = find_published_source_image(obj_dir, stdout_path)
        .with_context(|| format!("build-script compile produced no source_graph_image for {}", graph_path.display()))?;
    let dest = work_dir.join("build-script");
    if dest.exists() {
        let _ = fs::remove_file(&dest);
    }
    fs::copy(&image, &dest)
        .with_context(|| format!("copying build-script image {}", image.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o755))?;
    }
    Ok(dest)
}

#[allow(clippy::too_many_arguments)]
fn prepare_build_script_command(
    image: &Path,
    manifest_dir: &Path,
    out_dir: &Path,
    package: &PackageCoords,
    target_triple: &str,
    host: &str,
    build_unit: &SerializedUnit,
    consumer: &SerializedUnit,
    features: &[String],
    merged_config: &MergedCargoConfig,
    envs: &[(String, String)],
) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(image);
    command.current_dir(manifest_dir);
    command.env_clear();
    for (key, value) in std::env::vars_os() {
        if let Some(key_str) = key.to_str() {
            if key_str.starts_with("CARGO_CFG_") || key_str.starts_with("CARGO_FEATURE_") {
                continue;
            }
        }
        command.env(key, value);
    }
    for (key, value) in envs {
        command.env(key, value);
    }
    if let Some(value) = &merged_config.build_script_bootstrap {
        command.env("RUSTC_BOOTSTRAP", value);
    }

    let (version_base, version_pre) = package
        .version
        .split_once('-')
        .unwrap_or((package.version.as_str(), ""));
    let mut version_parts = version_base.split('.');
    let major = version_parts.next().unwrap_or("0");
    let minor = version_parts.next().unwrap_or("0");
    let patch = version_parts
        .next()
        .unwrap_or("0")
        .split('+')
        .next()
        .unwrap_or("0");
    let parts: Vec<&str> = target_triple.split('-').collect();
    let arch = parts.first().copied().unwrap_or("");
    let vendor = parts.get(1).copied().unwrap_or("");
    let os = parts.get(2).copied().unwrap_or("");
    let env_abi = parts.get(3).copied().unwrap_or("");
    let is_windows = os == "windows";
    let is_unix = !matches!(os, "windows" | "uefi");
    let pointer_width = if matches!(
        arch,
        "x86" | "i386" | "i586" | "i686" | "arm" | "wasm32" | "riscv32" | "mips" | "powerpc" | "sparc"
    ) {
        "32"
    } else {
        "64"
    };
    let debug_assertions = build_unit.profile.debug_assertions;
    let profile = if build_unit.profile.opt_level == "0" {
        "debug"
    } else {
        "release"
    };
    let manifest_path = manifest_dir.join("Cargo.toml");
    command
        .env("OUT_DIR", out_dir)
        .env("CARGO_MANIFEST_DIR", manifest_dir)
        .env("CARGO_MANIFEST_PATH", &manifest_path)
        .env("CARGO_PKG_NAME", &package.name)
        .env("CARGO_PKG_VERSION", &package.version)
        .env("CARGO_PKG_VERSION_MAJOR", major)
        .env("CARGO_PKG_VERSION_MINOR", minor)
        .env("CARGO_PKG_VERSION_PATCH", patch)
        .env("CARGO_PKG_VERSION_PRE", version_pre)
        .env("TARGET", target_triple)
        .env("HOST", host)
        .env("PROFILE", profile)
        .env("OPT_LEVEL", &build_unit.profile.opt_level)
        .env("DEBUG", if debug_assertions { "true" } else { "false" })
        .env("NUM_JOBS", "1")
        .env(
            "RUSTC",
            std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()),
        )
        .env("RUSTC_WRAPPER", "")
        .env("RUSTC_WORKSPACE_WRAPPER", "")
        .env("CARGO_ENCODED_RUSTFLAGS", "")
        .env("CARGO_CFG_TARGET_ARCH", arch)
        .env("CARGO_CFG_TARGET_VENDOR", vendor)
        .env("CARGO_CFG_TARGET_OS", os)
        .env("CARGO_CFG_TARGET_ENV", env_abi)
        .env("CARGO_CFG_TARGET_ABI", "")
        .env("CARGO_CFG_TARGET_ENDIAN", "little")
        .env("CARGO_CFG_TARGET_POINTER_WIDTH", pointer_width)
        .env("CARGO_CFG_TARGET_HAS_ATOMIC", "8,16,32,64,128,ptr")
        .env(
            "CARGO_CFG_TARGET_FEATURE",
            if arch == "aarch64" {
                "neon"
            } else if arch.starts_with("x86_64") {
                "fxsr,sse,sse2"
            } else {
                ""
            },
        )
        .env(
            "CARGO_CFG_PANIC",
            effective_panic_strategy(consumer),
        );
    if is_unix {
        command
            .env("CARGO_CFG_UNIX", "")
            .env("CARGO_CFG_TARGET_FAMILY", "unix");
    }
    if is_windows {
        command
            .env("CARGO_CFG_WINDOWS", "")
            .env("CARGO_CFG_TARGET_FAMILY", "windows");
    }
    let mut feature_keys = BTreeSet::new();
    for feature in features {
        let key: String = feature
            .chars()
            .map(|ch| if ch == '-' { '_' } else { ch.to_ascii_uppercase() })
            .collect();
        if feature_keys.insert(key.clone()) {
            command.env(format!("CARGO_FEATURE_{key}"), "1");
        }
    }
    command.stdin(Stdio::null());
    command
}

async fn run_prepared_build_script(
    mut command: tokio::process::Command,
    work_dir: &Path,
    package_name: &str,
) -> Result<String> {
    let output = command
        .output()
        .await
        .with_context(|| format!("spawning build script for {package_name}"))?;
    let stdout_text = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr_text = String::from_utf8_lossy(&output.stderr).into_owned();
    let _ = fs::write(work_dir.join("build-script.stdout.log"), &stdout_text);
    let _ = fs::write(work_dir.join("build-script.stderr.log"), &stderr_text);
    if !output.status.success() {
        let status = output
            .status
            .code()
            .map_or_else(|| "signal".to_owned(), |code| code.to_string());
        let diagnostic = stderr_text
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("no output");
        bail!(
            "build script for {package_name} exited with status {status}: {diagnostic}",
        );
    }
    Ok(stdout_text)
}

fn parse_build_script_outputs(
    stdout: &[u8],
    out_dir: &Path,
    inputs: Vec<String>,
) -> Result<ResolvedBuildScript> {
    let mut output = ResolvedBuildScript {
        inputs,
        ..ResolvedBuildScript::default()
    };
    let mut envs = BTreeMap::new();
    let text = String::from_utf8_lossy(stdout);
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        let payload = if let Some(rest) = line.strip_prefix("cargo::") {
            rest
        } else if let Some(rest) = line.strip_prefix("cargo:") {
            rest
        } else {
            continue;
        };
        let Some((key, value)) = payload.split_once('=') else {
            continue;
        };
        match key {
            "rustc-cfg" => {
                if !value.is_empty() {
                    output.cfgs.push(value.to_owned());
                }
            }
            "rustc-env" => {
                if let Some((env_key, env_value)) = value.split_once('=') {
                    if !env_key.is_empty() {
                        envs.insert(env_key.to_owned(), env_value.to_owned());
                    }
                }
            }
            "rustc-link-lib" => {
                if !value.is_empty() {
                    output.link_libs.push(value.to_owned());
                }
            }
            "rustc-link-search" => {
                if !value.is_empty() {
                    output.link_search.push(value.to_owned());
                }
            }
            "rustc-link-arg" => {
                if !value.is_empty() {
                    output.link_args.push(value.to_owned());
                }
            }
            "rustc-link-arg-bins" => {
                if !value.is_empty() {
                    output.link_arg_bins.push(value.to_owned());
                }
            }
            "rustc-link-arg-bin" => {
                if let Some((bin, arg)) = value.split_once('=') {
                    if !bin.is_empty() && !arg.is_empty() {
                        output.link_arg_bin.push((bin.to_owned(), arg.to_owned()));
                    }
                }
            }
            _ => {}
        }
    }
    output.cfgs.sort();
    output.cfgs.dedup();
    output.link_libs.sort();
    output.link_libs.dedup();
    output.link_search.sort();
    output.link_search.dedup();
    envs.insert(
        "OUT_DIR".to_owned(),
        out_dir.display().to_string(),
    );
    output.envs = envs.into_iter().collect();
    let mut outputs = Vec::new();
    collect_rust_outputs(out_dir, &mut outputs)?;
    outputs.sort();
    outputs.dedup();
    output.outputs = outputs;
    Ok(output)
}

fn collect_rust_outputs(dir: &Path, outputs: &mut Vec<String>) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.path());
    for entry in entries {
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_rust_outputs(&path, outputs)?;
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            if let Ok(canonical) = fs::canonicalize(&path) {
                outputs.push(canonical.display().to_string());
            }
        }
    }
    Ok(())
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

fn reported_function_objects(stdout_path: &Path) -> Result<usize> {
    let file = File::open(stdout_path)
        .with_context(|| format!("opening compile receipt {}", stdout_path.display()))?;
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    loop {
        line.clear();
        let bytes = reader
            .read_line(&mut line)
            .context("compiler stdout is not valid UTF-8")?;
        if bytes == 0 {
            break;
        }
        let Some(header) = line
            .trim_end_matches(['\r', '\n'])
            .strip_prefix("function_objects[")
        else {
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
            .context("malformed function_objects columns")?;
        let mut field_count = 0usize;
        let mut path_col = None;
        for (idx, field) in fields.split(',').enumerate() {
            field_count += 1;
            if field == "path" && path_col.is_none() {
                path_col = Some(idx);
            }
        }
        let path_col = path_col.context("function_objects table has no path column")?;
        for _ in 0..count {
            line.clear();
            let row_bytes = reader
                .read_line(&mut line)
                .context("compiler stdout is not valid UTF-8")?;
            ensure!(row_bytes > 0, "truncated function_objects table");
            let row = line
                .trim_end_matches(['\r', '\n'])
                .strip_prefix("  ")
                .context("invalid function_objects row")?;
            let values = toon_cells(row)?;
            ensure!(
                values.len() == field_count,
                "invalid function_objects row width"
            );
            parse_pack_object_location(&values[path_col])?;
        }
        return Ok(count);
    }
    bail!("missing function_objects table in compiler receipt")
}

fn find_published_source_image(obj_dir: &Path, stdout_path: &Path) -> Option<PathBuf> {
    if let Ok(file) = File::open(stdout_path) {
        let mut reader = BufReader::new(file);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if let Ok(line) = std::str::from_utf8(&buf) {
                        if let Some(raw_path) = line
                            .trim_end_matches(['\r', '\n'])
                            .strip_prefix("source_graph_image: ")
                        {
                            let path = PathBuf::from(raw_path.trim());
                            if path.is_file() {
                                return Some(path);
                            }
                        }
                    }
                }
            }
        }
    }
    let entries = fs::read_dir(obj_dir).ok()?;
    let mut found: Option<PathBuf> = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let Some(hex_suffix) = name_str.strip_prefix("source-image.") else {
            continue;
        };
        if hex_suffix.is_empty() || !hex_suffix.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let path = entry.path();
        if path.is_file() {
            found = Some(path);
            break;
        }
    }
    found
}

fn install_linked_image(src: &Path, dest: &Path, root_key: &str) -> Result<()> {
    if dest.exists() {
        let _ = fs::remove_file(dest);
    }
    fs::copy(src, dest).with_context(|| {
        format!(
            "copying linked image {} to {}",
            src.display(),
            dest.display()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dest, fs::Permissions::from_mode(0o755))
            .with_context(|| format!("setting executable mode on {}", dest.display()))?;
    }
    println!("LINKED-IMAGE root={root_key} path={}", dest.display());
    Ok(())
}

#[allow(clippy::too_many_lines)]
async fn compile_emitted_graphs(
    compiler_client: &Path,
    socket: &Path,
    out_dir: &Path,
    request: &PlanRequest,
    roots_count: usize,
    emitted: &[EmittedGraph],
) -> Result<()> {
    fs::create_dir_all(out_dir)
        .with_context(|| format!("creating compile output directory {}", out_dir.display()))?;
    let mut rows = Vec::with_capacity(emitted.len());
    let mut failures = Vec::new();

    for item in emitted {
        let root_key = &item.root_key;
        let graph_path = &item.graph_path;
        let safe_name = root_key.replace(['/', ':', '@'], "_");
        let obj_dir = out_dir.join(format!("obj-{safe_name}"));
        fs::create_dir(&obj_dir).with_context(|| {
            format!(
                "creating fresh object directory {}; use a fresh --out-dir to avoid counting stale objects",
                obj_dir.display()
            )
        })?;
        let started = Instant::now();
        let mut command = if request.isolated {
            crate::publish_verify::isolated_command(compiler_client)
        } else {
            tokio::process::Command::new(compiler_client)
        };
        command.arg("--socket").arg(socket).arg("compile");
        if item.is_host_tool && item.profile_opt_level == "0" {
            command.arg("-O0");
        } else if let Some(level) = request.opt_level.as_deref() {
            command.arg(format!("-{level}"));
        }
        for rule in &request.filter {
            command.arg("--filter").arg(rule);
        }
        if request.timing {
            command.arg("--timing");
        }
        if let Some(device) = request.enzo_device.as_deref() {
            command.arg(format!("--enzo-device={device}"));
        }
        command
            .arg("--function-objects")
            .arg(format!("--source-graph={}", graph_path.display()))
            .arg("--target")
            .arg(format!("dir={}", obj_dir.display()));
        let stdout_path = out_dir.join(format!("{safe_name}.stdout.log"));
        let stderr_path = out_dir.join(format!("{safe_name}.stderr.log"));
        let stdout_file = File::create(&stdout_path)
            .with_context(|| format!("creating compile receipt {}", stdout_path.display()))?;
        let stderr_file = File::create(&stderr_path)
            .with_context(|| format!("creating compile diagnostics {}", stderr_path.display()))?;
        command
            .stdout(Stdio::from(stdout_file))
            .stderr(Stdio::from(stderr_file));
        let status_val = command
            .status()
            .await
            .with_context(|| format!("invoking {} for {root_key}", compiler_client.display()))?;
        let elapsed = started.elapsed().as_secs();
        let status = match status_val.code() {
            Some(code) => format!("exit-{code}"),
            None => "signal".to_owned(),
        };
        let (objects, receipt_err) = match reported_function_objects(&stdout_path) {
            Ok(count) => (count, None),
            Err(err) => (0, Some(err)),
        };
        rows.push(format!(
            "{root_key}\t{status}\t{elapsed}s\tobjects={objects}\tstdout={}\tstderr={}",
            stdout_path.display(),
            stderr_path.display(),
        ));
        if !status_val.success() {
            // The logs live in out_dir, which a publish verification deletes on exit,
            // so the refusal has to travel in the error itself.
            let diagnostic = first_diagnostic_from_file(&stderr_path)
                .or_else(|| first_diagnostic_from_file(&stdout_path))
                .unwrap_or_else(|| "no compiler output".to_owned());
            failures.push(format!(
                "{root_key} {} ({status}): {diagnostic}",
                item.target_name
            ));
        } else if let Some(err) = receipt_err {
            failures.push(format!("{root_key} ({err})"));
        } else if let Some(image_path) = find_published_source_image(&obj_dir, &stdout_path) {
            if item.target_triple.ends_with("-uefi") {
                let efi_name = if Path::new(&item.target_name)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("efi"))
                {
                    item.target_name.clone()
                } else {
                    format!("{}.efi", item.target_name)
                };
                let efi_dest = out_dir.join(efi_name);
                install_linked_image(&image_path, &efi_dest, root_key)?;
                if roots_count == 1 {
                    let boot_name = match item.target_triple.as_str() {
                        "aarch64-unknown-uefi" => "BOOTAA64.EFI",
                        "x86_64-unknown-uefi" => "BOOTX64.EFI",
                        triple => anyhow::bail!("unknown UEFI boot filename for {triple}"),
                    };
                    let boot_dest = out_dir.join(boot_name);
                    if boot_dest != efi_dest {
                        install_linked_image(&image_path, &boot_dest, root_key)?;
                    }
                }
            } else {
                let bin_dest = out_dir.join(&item.target_name);
                install_linked_image(&image_path, &bin_dest, root_key)?;
            }
        } else if item.expects_linked_image
            && (request.isolated || item.target_triple.ends_with("-uefi"))
        {
            failures.push(format!("{root_key} (missing linked executable image)"));
        }
    }

    let summary_path = out_dir.join("summary.tsv");
    fs::write(&summary_path, rows.join("\n") + "\n")
        .with_context(|| format!("writing {}", summary_path.display()))?;
    println!("COMPILE-SUMMARY path={}", summary_path.display());
    if !failures.is_empty() {
        bail!(
            "source-graph compilation failed for:\n  {}",
            failures.join("\n  ")
        );
    }
    Ok(())
}

/// The first non-empty lines of a compiler's output, bounded so one refusal list
/// cannot flood the error.
fn first_diagnostic(output: &[u8]) -> Option<String> {
    const MAX_LINES: usize = 3;
    const MAX_CHARS: usize = 2000;
    let text = String::from_utf8_lossy(output);
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(MAX_LINES)
        .collect();
    if lines.is_empty() {
        return None;
    }
    let mut joined = lines.join(" | ");
    if joined.len() > MAX_CHARS {
        let cut = (0..=MAX_CHARS)
            .rev()
            .find(|&i| joined.is_char_boundary(i))
            .unwrap_or(0);
        joined.truncate(cut);
        joined.push_str("...");
    }
    Some(joined)
}

fn first_diagnostic_from_file(path: &Path) -> Option<String> {
    const MAX_LINES: usize = 3;
    const MAX_CHARS: usize = 2000;
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut lines: Vec<String> = Vec::with_capacity(MAX_LINES);
    while lines.len() < MAX_LINES {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let text = String::from_utf8_lossy(&buf);
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    lines.push(trimmed.to_owned());
                }
            }
        }
    }
    if lines.is_empty() {
        return None;
    }
    let mut joined = lines.join(" | ");
    if joined.len() > MAX_CHARS {
        let cut = (0..=MAX_CHARS)
            .rev()
            .find(|&i| joined.is_char_boundary(i))
            .unwrap_or(0);
        joined.truncate(cut);
        joined.push_str("...");
    }
    Some(joined)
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
    fn native_binary_selection_retains_selected_roots_and_dependencies() {
        let args = [
            "-p",
            "app",
            "--bin=app",
            "--config",
            "build.jobs=1",
            "--bin",
            "helper",
        ]
        .map(str::to_owned);
        let (selection, forwarded) = BinarySelection::parse(&args).unwrap();
        assert_eq!(forwarded, ["-p", "app", "--config", "build.jobs=1"]);

        let unit = |name, kind, dependencies| {
            json!({
                "pkg_id": "app",
                "target": { "name": name, "kind": [kind], "edition": "2024" },
                "profile": {
                    "name": "release", "opt_level": "3",
                    "debug_assertions": false, "overflow_checks": false
                },
                "mode": "build",
                "dependencies": dependencies
            })
        };
        let fixture = json!({
            "version": 1,
            "roots": [0, 1, 2, 3],
            "units": [
                unit("other", "bin", json!([])),
                unit("app_lib", "lib", json!([])),
                unit("app", "bin", json!([{ "index": 1, "extern_crate_name": "app_lib" }])),
                unit("helper", "bin", json!([]))
            ]
        });
        let mut graph = serde_json::from_value(fixture.clone()).unwrap();
        selection.apply(&mut graph).unwrap();
        assert_eq!(graph.roots, [1, 2]);
        assert_eq!(graph.units.len(), 3);
        assert_eq!(graph.units[1].dependencies[0].index, 0);

        let mut graph = serde_json::from_value(fixture.clone()).unwrap();
        let args = ["--bins".to_owned()];
        let (selection, forwarded) = BinarySelection::parse(&args).unwrap();
        assert_eq!(forwarded, Vec::<String>::new());
        selection.apply(&mut graph).unwrap();
        assert_eq!(graph.roots, [0, 2, 3]);

        let mut graph = serde_json::from_value(fixture).unwrap();
        let args = ["--bin=app".to_owned(), "--bin=missing".to_owned()];
        let (selection, _) = BinarySelection::parse(&args).unwrap();
        assert!(
            selection
                .apply(&mut graph)
                .unwrap_err()
                .to_string()
                .contains("missing")
        );
    }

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
                    "pkg_id": "path+file:///home/user/code/local-derive#example_derive@0.1.0",
                    "target": {
                        "name": "example_derive",
                        "kind": ["proc-macro"],
                        "src_path": "/home/user/code/local-derive/src/lib.rs",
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
                    "pkg_id": "registry+https://github.com/rust-lang/crates.io-index#example_derive@0.1.0",
                    "target": {
                        "name": "example_derive",
                        "kind": ["proc-macro"],
                        "src_path": "/home/user/.cargo/registry/src/index/example_derive-0.1.0/src/lib.rs",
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
        let emitted =
            emit_source_graphs_from_json(&json_bytes, false, "aarch64-apple-darwin", None, &tmp)
                .unwrap();
        assert_eq!(emitted.len(), 1);
        let body: Value = serde_json::from_slice(&fs::read(&emitted[0].1).unwrap()).unwrap();
        let units = body["units"].as_array().unwrap();
        let ns1 =
            units.iter().find(|u| u["key"] == "unit-1").unwrap()["identity"]["package_namespace"]
                .as_str()
                .unwrap();
        let ns2 =
            units.iter().find(|u| u["key"] == "unit-2").unwrap()["identity"]["package_namespace"]
                .as_str()
                .unwrap();
        assert_ne!(ns1, ns2);
        assert_eq!(ns1, "path+file:///home/user/code/local-derive");
        assert_eq!(ns2, "crates.io");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn target_codegen_canonicalizes_cfg_and_split_flags() {
        let mut unit = json!({
            "identity": {
                "role": "target",
                "cfg": ["sha2_backend=\"soft\"", "eko_cpu=\"graviton3\"", "sha2_backend=\"soft\""]
            },
            "cfg": ["sha2_backend=\"soft\"", "sha2_backend=\"soft\""],
            "semantics": { "rustflags": ["-Cpanic=abort"] }
        });
        let rustflags = [
            "-C",
            "link-arg=--image-base=0x400000",
            "-Clink-arg=--gc-sections",
            "-L",
            "native=/some/lib",
            "-C",
            "link-arg=--image-base=0x400000",
        ]
        .map(str::to_owned);
        let codegen = TargetCodegen {
            build_script_bootstrap: None,
            target_cpu: Some("graviton3"),
            cpu_flag: true,
            enzo_device: None,
            config_rustflags: None,
            rustflags: &rustflags,
            unit_cfg: &[],
        };
        apply_target_codegen(&mut unit, &codegen, true);
        let expected_cfg = json!(["eko_cpu=\"graviton3\"", "sha2_backend=\"soft\""]);
        assert_eq!(unit["identity"]["cfg"], expected_cfg);
        assert_eq!(unit["cfg"], expected_cfg);
        assert_eq!(
            unit["semantics"]["rustflags"],
            json!([
                "-Cpanic=abort",
                "-Ctarget-cpu=graviton3",
                "-Clink-arg=--image-base=0x400000",
                "-Clink-arg=--gc-sections",
                "-L",
                "native=/some/lib",
                "-Clink-arg=--image-base=0x400000"
            ])
        );
    }

    #[test]
    fn canonicalization_preserves_host_and_missing_codegen_operand() {
        let mut unit = json!({
            "identity": { "role": "host", "cfg": ["z", "a", "a"] },
            "semantics": { "rustflags": ["-C", "-L", "native=/some/lib", "-C"] }
        });
        let codegen = TargetCodegen {
            build_script_bootstrap: None,
            target_cpu: Some("graviton3"),
            cpu_flag: true,
            enzo_device: None,
            config_rustflags: None,
            rustflags: &["-Copt-level=3".to_owned()],
            unit_cfg: &[],
        };
        apply_target_codegen(&mut unit, &codegen, true);
        assert_eq!(unit["identity"]["cfg"], json!(["a", "z"]));
        assert!(unit.get("cfg").is_none());
        assert_eq!(
            unit["semantics"]["rustflags"],
            json!(["-C", "-L", "native=/some/lib", "-C"])
        );
    }

    #[test]
    fn language_units_keep_empty_cfg_with_target_cpu() {
        let tmp = std::env::temp_dir().join(format!(
            "cargo_vip_plan_lang_cfg_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let bootstrap = tmp.join("bootstrap");
        let core_src = bootstrap.join("core/src/lib.rs");
        let alloc_src = bootstrap.join("alloc/src/lib.rs");
        let app_src = tmp.join("app/src/lib.rs");
        for path in [&core_src, &alloc_src, &app_src] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        let mk_unit = |pkg: &str, name: &str, src: &Path, deps: Value| {
            json!({
                "pkg_id": format!("path+file://{}#{pkg}@0.0.1", src.parent().unwrap().parent().unwrap().display()),
                "target": { "name": name, "kind": ["lib"], "src_path": src, "edition": "2024" },
                "profile": {
                    "name": "release", "opt_level": "3",
                    "debug_assertions": false, "overflow_checks": false, "panic": "abort"
                },
                "platform": "aarch64-unknown-uefi",
                "features": [],
                "mode": "build",
                "dependencies": deps
            })
        };
        let unit_graph = json!({
            "version": 1,
            "roots": [2],
            "units": [
                mk_unit("lang-core", "core", &core_src, json!([])),
                mk_unit("lang-alloc", "alloc", &alloc_src, json!([{ "index": 0, "extern_crate_name": "core" }])),
                mk_unit("app", "app", &app_src, json!([
                    { "index": 0, "extern_crate_name": "core" },
                    { "index": 1, "extern_crate_name": "alloc" }
                ])),
            ]
        });
        let graph: SerializedUnitGraph = serde_json::from_value(unit_graph).unwrap();
        let out_dir = tmp.join("graphs");
        let codegen = TargetCodegen {
            build_script_bootstrap: None,
            target_cpu: Some("graviton4"),
            cpu_flag: true,
            enzo_device: None,
            config_rustflags: None,
            rustflags: &["-C".to_owned(), "link-arg=--image-base=0x400000".to_owned()],
            unit_cfg: &[],
        };
        let emitted = emit_source_graphs(
            &graph.roots,
            &graph,
            "aarch64-apple-darwin",
            &bootstrap,
            &out_dir,
            &codegen,
        )
        .unwrap();
        assert_eq!(emitted.len(), 1);
        let body: Value =
            serde_json::from_slice(&fs::read(&emitted[0].graph_path).unwrap()).unwrap();
        let lang_roots = body["language_roots"].as_array().unwrap();
        assert_eq!(lang_roots.len(), 2);
        for root in lang_roots {
            assert_eq!(root["cfg"], json!([]));
        }
        let units = body["units"].as_array().unwrap();
        for key in ["unit-0", "unit-1"] {
            let unit = units.iter().find(|u| u["key"] == key).unwrap();
            assert_eq!(unit["identity"]["cfg"], json!([]));
            assert!(
                unit["semantics"]["rustflags"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("-Ctarget-cpu=graviton4"))
            );
        }
        let app = units.iter().find(|u| u["key"] == "unit-2").unwrap();
        assert_eq!(app["identity"]["cfg"], json!(["eko_cpu=\"graviton4\""]));
        assert_eq!(
            app["semantics"]["rustflags"],
            json!([
                "-Cpanic=abort",
                "-Ctarget-cpu=graviton4",
                "-Clink-arg=--image-base=0x400000"
            ])
        );
        assert!(
            app["semantics"]["rustflags"]
                .as_array()
                .unwrap()
                .contains(&json!("-Ctarget-cpu=graviton4"))
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn enzo_device_and_unit_cfg_preserved_with_macos_target_rustflags() {
        let merged = json!({
            "build": {
                "rustflags": ["--cfg", "from_build"]
            },
            "target": {
                "cfg(target_os = \"macos\")": {
                    "rustflags": [
                        "--sysroot", "/dev/null",
                        "-Cpanic=abort",
                        "-Clink-arg=-framework",
                        "-Clink-arg=Metal"
                    ]
                },
                "cfg(not(target_os = \"macos\"))": {
                    "rustflags": ["-Cdefault-linker-libraries=yes"]
                }
            }
        });
        let config_rf = CargoConfigRustflags::from_merged_config(&merged);
        let unit_cfg = vec![("app".to_owned(), "custom_flag".to_owned())];
        let codegen = TargetCodegen {
            build_script_bootstrap: None,
            target_cpu: None,
            cpu_flag: true,
            enzo_device: Some("apple-gpu"),
            config_rustflags: Some(&config_rf),
            rustflags: &[],
            unit_cfg: &unit_cfg,
        };

        let mut app = json!({
            "identity": {
                "package_name": "app",
                "role": "target",
                "target_triple": "aarch64-apple-darwin",
                "cfg": []
            },
            "semantics": { "rustflags": ["-Cpanic=abort"] }
        });
        apply_target_codegen(&mut app, &codegen, true);
        assert_eq!(
            app["identity"]["cfg"],
            json!(["custom_flag", "enzo", "from_build"])
        );
        assert_eq!(
            app["semantics"]["rustflags"],
            json!([
                "-Cpanic=abort",
                "-Clink-arg=-framework",
                "-Clink-arg=Metal",
                "--cfg=from_build",
                "--cfg=enzo"
            ])
        );

        let mut core_unit = json!({
            "identity": {
                "package_name": "core",
                "role": "target",
                "target_triple": "aarch64-apple-darwin",
                "cfg": []
            },
            "semantics": { "rustflags": ["-Cpanic=abort"] }
        });
        apply_target_codegen(&mut core_unit, &codegen, false);
        assert_eq!(core_unit["identity"]["cfg"], json!([]));
        assert_eq!(
            core_unit["semantics"]["rustflags"],
            json!([
                "-Cpanic=abort",
                "-Clink-arg=-framework",
                "-Clink-arg=Metal"
            ])
        );
    }

    #[test]
    fn cfg_target_predicate_matches_triples() {
        assert!(target_config_key_matches(
            "cfg(target_os = \"macos\")",
            "aarch64-apple-darwin"
        ));
        assert!(!target_config_key_matches(
            "cfg(target_os = \"macos\")",
            "aarch64-unknown-linux-gnu"
        ));
        assert!(target_config_key_matches(
            "cfg(not(target_os = \"macos\"))",
            "aarch64-unknown-linux-gnu"
        ));
        assert!(target_config_key_matches(
            "cfg(all(target_arch = \"aarch64\", target_os = \"macos\"))",
            "aarch64-apple-darwin"
        ));
        assert!(target_config_key_matches("cfg(unix)", "aarch64-apple-darwin"));
        assert!(!target_config_key_matches("cfg(windows)", "aarch64-apple-darwin"));
        assert!(target_config_key_matches(
            "aarch64-apple-darwin",
            "aarch64-apple-darwin"
        ));
    }
}

const STICKY_FOUNDATION_CRATES: &[&str] = &[
    "core", "alloc", "std", "compiler_builtins", "libm_rs", "eko", "ekostd", "libc",
    "hashbrown", "rustc_demangle", "unwind", "panic_abort", "cfg_if", "std_detect",
];
const STICKY_MIN_FAN_IN: usize = 3;

/// Distinct dependent units per unit across the whole workspace graph.
fn sticky_reverse_fan_in(graph: &SerializedUnitGraph) -> Vec<usize> {
    let mut parents: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); graph.units.len()];
    for (idx, unit) in graph.units.iter().enumerate() {
        for dep in &unit.dependencies {
            if let Some(set) = parents.get_mut(dep.index) {
                set.insert(idx);
            }
        }
    }
    parents.iter().map(BTreeSet::len).collect()
}

fn sticky_crates_from_env() -> BTreeSet<String> {
    std::env::var("VIP_STICKY_CRATES")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Tells `ekod` which upstream library units to keep warm across incremental builds.
/// Emitted as the optional `"sticky": true` unit field of `eko.source-graph/1`.
fn is_sticky_candidate(
    unit: &SerializedUnit,
    package: &str,
    fan_in: usize,
    forced: &BTreeSet<String>,
) -> bool {
    target_kind_str(&unit.target) == "library"
        && (STICKY_FOUNDATION_CRATES.contains(&package)
            || forced.contains(package)
            || fan_in >= STICKY_MIN_FAN_IN)
}
