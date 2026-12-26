//! Stage 0: `cargo vip build --language-roots <DIR>` and `cargo vip check --language-roots <DIR>`.
//!
//! rustc builds a package against an empty sysroot. `core`, `alloc` and `compiler_builtins` come
//! from `<DIR>/core`, `<DIR>/alloc` and `<DIR>/compiler_builtins` and from nowhere else,
//! `-Cpanic=abort` holds for every unit, nothing in the graph is a build script, a proc macro or a
//! test harness, and unstable features are allowed inside the three language crates only.
//!
//! The driver asks cargo for the unit graph, builds the three language crates inside this
//! package's own graph, learns their rlib paths from cargo's artifact messages, and then builds
//! the package with this executable as the rustc wrapper. Cargo-vip started with [`WRAPPER_ENV`]
//! set and a rustc path as its first argument is that wrapper: it refuses any rustc call that
//! breaks a rule (`cargo vip stage0: refused: <reason>`, exit 101) and gives every other unit
//! exactly the pinned language rlibs. Nothing here names a target: cargo resolves the graph for
//! the host (or `--target`), and the host-specific flags live in the cargo configuration.

use crate::plan;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Instant, SystemTime};

/// Set only by the driver, for the cargo it starts; carries a [`WrapperSpec`] as JSON.
pub(super) const WRAPPER_ENV: &str = "CARGO_VIP_STAGE0";

/// The crates no Rust program exists without; `<language roots>/<name>` holds each.
const LANGUAGE_CRATES: [&str; 3] = ["core", "alloc", "compiler_builtins"];

/// The one sysroot a stage 0 unit may name: it holds nothing.
const EMPTY_SYSROOT: &str = "/dev/null";

const PREFIX: &str = "cargo vip stage0";

/// Environment variables that would replace the configured stage 0 flags or put another wrapper
/// in front of rustc.
const OVERRIDES: [&str; 7] = [
    "RUSTFLAGS",
    "CARGO_ENCODED_RUSTFLAGS",
    "CARGO_BUILD_RUSTFLAGS",
    "RUSTC_WRAPPER",
    "CARGO_BUILD_RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Build,
    Check,
}

/// `cargo vip build|check --language-roots <DIR> [--summary <PATH>] [cargo args]`.
#[derive(Debug)]
pub(super) struct Request {
    mode: Mode,
    /// The explicitly selected compiler executable.
    compiler: PathBuf,
    /// Canonical.
    language_roots: PathBuf,
    keep_going: bool,
    summary: Option<PathBuf>,
    n3_plan: Option<PathBuf>,
    /// The cargo arguments after the subcommand, with `--offline` ensured and
    /// `--manifest-path` and `--target-dir` made absolute.
    cargo_args: Vec<String>,
}

/// One language crate as the wrapper sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct LanguageCrate {
    /// `core`, `alloc` or `compiler_builtins`.
    #[serde(rename = "crate")]
    name: String,
    /// The package name its manifest declares.
    package: String,
    /// Canonical manifest directory.
    dir: PathBuf,
    /// The rlib cargo reported for this graph; absent while the language crates themselves build.
    rlib: Option<PathBuf>,
}

/// What the driver hands the wrapper through [`WRAPPER_ENV`].
#[derive(Debug, Serialize, Deserialize)]
struct WrapperSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    observation_log: Option<PathBuf>,
    roots: PathBuf,
    language: Vec<LanguageCrate>,
    /// What this compiler accepts of what the language crates can declare.
    features: Vec<LanguageFeature>,
}

/// One capability of the compiler front end that a language crate depends on: a lang item, an
/// attribute, a declaration form. `name` is the file stem of `<roots>/probes/<name>.rs` and the
/// `cfg` the language crates test; `accepted` is whether this rustc compiles that file.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LanguageFeature {
    name: String,
    accepted: bool,
}

impl WrapperSpec {
    fn packages(&self) -> String {
        listed(self.language.iter().map(|crate_| crate_.package.as_str()))
    }
}

/// What the wrapper does to the environment of one rustc call.
#[derive(Debug, PartialEq, Eq)]
enum Unit {
    /// A query or a target-info probe: passed through as it came.
    Unchanged,
    /// One of the three language crates: `RUSTC_BOOTSTRAP=1`.
    Language,
    /// Everything else: no `RUSTC_BOOTSTRAP`, the pinned language rlibs.
    Ordinary,
}

/// `a, b and c`.
fn listed<'a>(items: impl Iterator<Item = &'a str>) -> String {
    let items: Vec<&str> = items.collect();
    match items.split_last() {
        None => String::new(),
        Some((last, [])) => (*last).to_owned(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
    }
}

// ---------------------------------------------------------------------------------------------
// The wrapper.

/// When this process is the stage 0 rustc wrapper, run that one rustc call and return its exit
/// code; otherwise `None`. Called before anything else in `main`.
pub(super) fn wrapper_main() -> Option<i32> {
    let spec = std::env::var_os(WRAPPER_ENV)?;
    let mut argv = std::env::args_os().skip(1);
    let rustc = argv.next();
    // `cargo vip ...` reaches this binary as `cargo-vip vip ...`: that is the command line, not a
    // rustc call, and the driver refuses to start with this variable inherited.
    if rustc.as_deref().is_some_and(|first| first == "vip") {
        return None;
    }
    Some(wrapper(&spec, rustc, argv.collect()))
}

fn refuse(why: &str) -> i32 {
    eprintln!("{PREFIX}: refused: {why}");
    101
}

fn wrapper(spec: &OsStr, rustc: Option<OsString>, rest: Vec<OsString>) -> i32 {
    let Some(rustc) = rustc else {
        return refuse(&format!(
            "{WRAPPER_ENV} is set and there is no rustc to run; it is set only by `cargo vip build|check --language-roots` for its own rustc wrapper"
        ));
    };
    let spec = match spec.to_str().map(serde_json::from_str::<WrapperSpec>) {
        Some(Ok(spec)) => spec,
        Some(Err(error)) => {
            return refuse(&format!(
                "{WRAPPER_ENV} is not a stage 0 specification: {error}"
            ));
        }
        None => return refuse(&format!("{WRAPPER_ENV} is not UTF-8")),
    };
    let mut args = Vec::with_capacity(rest.len());
    for arg in rest {
        match arg.into_string() {
            Ok(arg) => args.push(arg),
            Err(raw) => {
                return refuse(&format!(
                    "rustc argument {} is not UTF-8",
                    raw.to_string_lossy()
                ));
            }
        }
    }
    let package = std::env::var("CARGO_PKG_NAME").unwrap_or_default();
    let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .map(|dir| dir.canonicalize().unwrap_or(dir));
    let unit = match rules(&spec, &mut args, &package, manifest_dir.as_deref()) {
        Ok(unit) => unit,
        Err(why) => return refuse(&why),
    };
    let mut command = std::process::Command::new(&rustc);
    command.args(&args).env_remove(WRAPPER_ENV);
    match unit {
        Unit::Unchanged => {}
        Unit::Language => {
            command.env("RUSTC_BOOTSTRAP", "1");
            // The language crates define the hooks the compiler front end expects. Which of them
            // this compiler accepts was probed once by the driver (`<roots>/probes/<name>.rs`).
            for feature in &spec.features {
                command
                    .arg("--check-cfg")
                    .arg(format!("cfg({})", feature.name));
                if feature.accepted {
                    command.arg("--cfg").arg(&feature.name);
                }
            }
        }
        Unit::Ordinary => {
            command.env_remove("RUSTC_BOOTSTRAP");
        }
    }
    match (command.status(), spec.observation_log.as_deref()) {
        (Ok(status), Some(log)) if status.success() && unit != Unit::Unchanged => {
            match observe_compile(&command, manifest_dir.as_deref(), log) {
                Ok(()) => 0,
                Err(error) => refuse(&format!("recording successful compile: {error:#}")),
            }
        }
        (Ok(status), _) => status.code().unwrap_or(1),
        (Err(error), _) => {
            eprintln!("{PREFIX}: running {}: {error}", Path::new(&rustc).display());
            1
        }
    }
}

fn observe_compile(
    command: &std::process::Command,
    manifest_dir: Option<&Path>,
    log: &Path,
) -> Result<()> {
    use std::io::Write;
    let compiler = Path::new(command.get_program());
    ensure!(
        compiler.is_absolute(),
        "N3 requires a pinned compiler executable"
    );
    let args = command
        .get_args()
        .map(|arg| arg.to_str().context("non-UTF-8 compiler argument"))
        .collect::<Result<Vec<_>>>()?;
    let event = serde_json::json!({
        "compiler": compiler.canonicalize()?,
        "args": args,
        "manifest_dir": manifest_dir,
        "cwd": std::env::current_dir()?,
    });
    writeln!(fs::OpenOptions::new().append(true).open(log)?, "{event}")?;
    Ok(())
}

/// Every stage 0 rule for one rustc call. `Err` is the refusal reason; on `Ok(Unit::Ordinary)`
/// `args` carries the pinned language rlibs.
#[allow(clippy::too_many_lines)]
fn rules(
    spec: &WrapperSpec,
    args: &mut Vec<String>,
    package: &str,
    manifest_dir: Option<&Path>,
) -> Result<Unit, String> {
    let query = args.is_empty()
        || args
            .iter()
            .all(|arg| matches!(arg.as_str(), "-vV" | "-V" | "--version"));
    if query {
        return Ok(Unit::Unchanged);
    }
    let named: Vec<&str> = spec
        .language
        .iter()
        .map(|crate_| crate_.name.as_str())
        .collect();
    if named != LANGUAGE_CRATES {
        return Err(format!(
            "{WRAPPER_ENV} names the language crates {}, not core, alloc and compiler_builtins",
            listed(named.into_iter())
        ));
    }

    let mut sysroots = Vec::new();
    let mut panics = Vec::new();
    for (index, arg) in args.iter().enumerate() {
        let next = args.get(index + 1);
        if arg == "--sysroot" {
            sysroots.push(next.cloned().unwrap_or_default());
        } else if let Some(value) = arg.strip_prefix("--sysroot=") {
            sysroots.push(value.to_owned());
        }
        if arg == "-C" {
            if let Some(value) = next.and_then(|next| next.strip_prefix("panic=")) {
                panics.push(value.to_owned());
            }
        } else if let Some(value) = arg.strip_prefix("-Cpanic=") {
            panics.push(value.to_owned());
        }
    }
    let crate_name = args
        .iter()
        .position(|arg| arg == "--crate-name")
        .and_then(|index| args.get(index + 1))
        .cloned()
        .unwrap_or_default();
    // cargo's target-info probe (`rustc - --crate-name ___ --print=...`) compiles nothing.
    let prints = args.iter().any(|arg| arg.starts_with("--print"));

    // With `--target`, cargo hands the host target-info probe no target rustflags at all, so it
    // arrives with no --sysroot. Exactly that probe is passed through; anything that compiles
    // still needs the empty sysroot.
    let host_probe = sysroots.is_empty()
        && args.first().is_some_and(|arg| arg == "-")
        && prints
        && crate_name == "___"
        && !args.iter().any(|arg| {
            arg.starts_with("--emit")
                || arg == "--extern"
                || Path::new(arg)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
        });
    if host_probe {
        return Ok(Unit::Unchanged);
    }
    if sysroots.len() != 1 {
        return Err(format!(
            "expected exactly one --sysroot, got {} (are the stage 0 rustflags overridden by RUSTFLAGS, or set at a second config level?)",
            sysroots.len()
        ));
    }
    if sysroots[0] != EMPTY_SYSROOT {
        return Err(format!(
            "--sysroot must be {EMPTY_SYSROOT}, got {}",
            sysroots[0]
        ));
    }
    let probe_or_package = if package.is_empty() { "probe" } else { package };
    match panics.last().map(String::as_str) {
        Some("abort") => {}
        last => {
            return Err(format!(
                "panic=abort is required for every unit, got {} ({probe_or_package})",
                last.map_or_else(
                    || "no -C panic".to_owned(),
                    |panic| format!("panic={panic}")
                )
            ));
        }
    }
    let unit_name = if package.is_empty() {
        crate_name.as_str()
    } else {
        package
    };
    if !prints && crate_name.starts_with("build_script_") {
        return Err(format!("build script in the graph ({unit_name})"));
    }
    let proc_macro = args.iter().enumerate().any(|(index, arg)| {
        (arg == "--crate-type" && args.get(index + 1).is_some_and(|kind| kind == "proc-macro"))
            || arg == "--crate-type=proc-macro"
    });
    if !prints && proc_macro {
        return Err(format!("proc macro in the graph ({unit_name})"));
    }
    if args.iter().any(|arg| arg == "--test") {
        return Err(format!("test harness links std ({unit_name})"));
    }
    if prints {
        return Ok(Unit::Unchanged);
    }

    // The three language crates are recognised by package name AND by where their manifest lives.
    let by_dir = manifest_dir.and_then(|dir| spec.language.iter().find(|crate_| crate_.dir == dir));
    let by_package = spec
        .language
        .iter()
        .find(|crate_| crate_.package == package);
    match (by_dir, by_package) {
        (Some(at), Some(named)) if at.name == named.name => return Ok(Unit::Language),
        (None, None) => {}
        _ => {
            return Err(format!(
                "package {package} at {}: the language crates are exactly {} under {}",
                manifest_dir.map_or_else(String::new, |dir| dir.display().to_string()),
                spec.packages(),
                spec.roots.display()
            ));
        }
    }

    // One core, alloc and compiler_builtins for every other unit: the rlibs the driver built
    // first. Third-party crates do not declare them, and a crate's own copy is replaced, so no
    // unit can see a second core.
    let mut pins = Vec::with_capacity(spec.language.len());
    for crate_ in &spec.language {
        let Some(rlib) = &crate_.rlib else {
            return Err(format!(
                "no {} rlib is pinned for {unit_name}; only {} build before the pins exist, through `cargo vip build --language-roots`",
                crate_.name,
                spec.packages()
            ));
        };
        pins.push((crate_.name.as_str(), rlib));
    }
    let mut index = 0;
    while index < args.len() {
        let pinned = args[index] == "--extern"
            && args.get(index + 1).is_some_and(|value| {
                let name = value.split('=').next().unwrap_or_default();
                pins.iter().any(|(pin, _)| *pin == name)
            });
        if pinned {
            args.drain(index..index + 2);
        } else {
            index += 1;
        }
    }
    let mut dirs: Vec<&Path> = Vec::new();
    for (name, rlib) in &pins {
        args.push("--extern".to_owned());
        args.push(format!("{name}={}", rlib.display()));
        if let Some(dir) = rlib.parent() {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    // alloc's own dependency (compiler_builtins) is found by directory: units of another
    // workspace need the pins' directory too.
    for dir in dirs {
        args.push("-L".to_owned());
        args.push(format!("dependency={}", dir.display()));
    }
    Ok(Unit::Ordinary)
}

// ---------------------------------------------------------------------------------------------
// The driver.

/// The stage 0 request, or `None` when this is not `build`/`check` with `--language-roots`
/// (then nothing here touches the arguments).
pub(super) fn parse_request(cargo_args: &[String], compiler: &Path) -> Result<Option<Request>> {
    let mode = match cargo_args.first().map(String::as_str) {
        Some("build") => Mode::Build,
        Some("check") => Mode::Check,
        _ => return Ok(None),
    };
    let selected = cargo_args
        .iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| arg == "--language-roots" || arg.starts_with("--language-roots="));
    if !selected {
        return Ok(None);
    }
    let cwd = std::env::current_dir().context("getting the current directory")?;
    let compiler = if compiler.is_absolute() {
        compiler.to_path_buf()
    } else {
        cwd.join(compiler)
    };
    let mut language_roots = None;
    let mut summary = None;
    let mut n3_plan = None;
    let mut rest = Vec::new();
    let mut iter = cargo_args[1..].iter();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            rest.push(arg.clone());
            rest.extend(iter.by_ref().cloned());
            break;
        }
        if let Some(roots) = plan::language_roots_arg(arg, &mut iter)? {
            language_roots = Some(roots);
            continue;
        }
        if arg == "--n3-plan" || arg.starts_with("--n3-plan=") {
            let path = match arg.strip_prefix("--n3-plan=") {
                Some(value) => value,
                None => iter.next().context("--n3-plan needs a directory")?,
            };
            ensure!(
                !path.is_empty() && n3_plan.is_none(),
                "expected one --n3-plan directory"
            );
            ensure!(mode == Mode::Build, "--n3-plan requires cargo vip build");
            n3_plan = Some(
                cwd.join(path)
                    .canonicalize()
                    .context("resolving --n3-plan")?,
            );
            continue;
        }
        if arg == "--summary" {
            let value = iter.next().context("missing argument to --summary")?;
            ensure!(!value.is_empty(), "--summary needs a path");
            summary = Some(cwd.join(value));
            continue;
        }
        if let Some(value) = arg.strip_prefix("--summary=") {
            ensure!(!value.is_empty(), "--summary needs a path");
            summary = Some(cwd.join(value));
            continue;
        }
        if let Some((flag, value)) = path_flag(arg, &mut iter)? {
            // cargo resolves these against its working directory, and the driver runs cargo in
            // the manifest's directory.
            rest.push(flag.to_owned());
            rest.push(cwd.join(value).display().to_string());
            continue;
        }
        rest.push(arg.clone());
    }
    let roots = language_roots.context("--language-roots needs a path")?;
    let language_roots = cwd
        .join(&roots)
        .canonicalize()
        .with_context(|| format!("--language-roots {}", roots.display()))?;
    let keep_going = rest
        .iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| arg == "--keep-going");
    ensure!(
        !keep_going || mode == Mode::Check,
        "--keep-going is the survey mode: use it with `cargo vip check`"
    );
    ensure!(
        summary.is_none() || mode == Mode::Check,
        "--summary is written by the survey: use it with `cargo vip check`"
    );
    // Stage 0 builds from the lockfile and the local cache only.
    if !rest
        .iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| arg == "--offline" || arg == "--frozen")
    {
        rest.insert(0, "--offline".to_owned());
    }
    Ok(Some(Request {
        mode,
        compiler,
        language_roots,
        keep_going,
        summary,
        n3_plan,
        cargo_args: rest,
    }))
}

/// `--manifest-path` and `--target-dir`, in either spelling.
fn path_flag<'a>(
    arg: &str,
    iter: &mut impl Iterator<Item = &'a String>,
) -> Result<Option<(&'static str, String)>> {
    for flag in ["--manifest-path", "--target-dir"] {
        if arg == flag {
            let value = iter
                .next()
                .with_context(|| format!("missing argument to {flag}"))?;
            ensure!(!value.is_empty(), "{flag} needs a path");
            return Ok(Some((flag, value.clone())));
        }
        if let Some(value) = arg
            .strip_prefix(flag)
            .and_then(|rest| rest.strip_prefix('='))
        {
            ensure!(!value.is_empty(), "{flag} needs a path");
            return Ok(Some((flag, value.to_owned())));
        }
    }
    Ok(None)
}

/// The value of `flag` in `args` (`flag VALUE` or `flag=VALUE`), before any `--`.
fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let mut iter = args.iter().take_while(|arg| arg.as_str() != "--");
    while let Some(arg) = iter.next() {
        if arg == flag {
            return iter.next().map(String::as_str);
        }
        if let Some(value) = arg
            .strip_prefix(flag)
            .and_then(|rest| rest.strip_prefix('='))
        {
            return Some(value);
        }
    }
    None
}

impl Request {
    /// The arguments for cargo's unit-graph query: everything but the message format.
    fn graph_args(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.cargo_args.len());
        let mut iter = self.cargo_args.iter();
        while let Some(arg) = iter.next() {
            if arg == "--message-format" {
                iter.next();
                continue;
            }
            if arg.starts_with("--message-format=") {
                continue;
            }
            out.push(arg.clone());
        }
        out
    }

    /// The arguments that decide where and how the language crates build, so that their rlibs are
    /// the ones the package's units are built against: profile, target, target directory,
    /// manifest, config overrides and the offline/lockfile switches.
    fn shared_args(&self) -> Vec<String> {
        const SWITCHES: [&str; 5] = ["--offline", "--frozen", "--locked", "--release", "-r"];
        const VALUED: [&str; 5] = [
            "--profile",
            "--target",
            "--target-dir",
            "--manifest-path",
            "--config",
        ];
        let mut out = Vec::new();
        let mut iter = self.cargo_args.iter();
        while let Some(arg) = iter.next() {
            if arg == "--" {
                break;
            }
            if SWITCHES.contains(&arg.as_str()) {
                out.push(arg.clone());
            } else if VALUED.contains(&arg.as_str()) {
                out.push(arg.clone());
                if let Some(value) = iter.next() {
                    out.push(value.clone());
                }
            } else if VALUED.iter().any(|flag| {
                arg.strip_prefix(flag)
                    .is_some_and(|rest| rest.starts_with('='))
            }) {
                out.push(arg.clone());
            }
        }
        out
    }

    fn subcommand(&self) -> &'static str {
        match self.mode {
            Mode::Build => "build",
            Mode::Check => "check",
        }
    }
}

/// Print a driver refusal and return its exit code.
pub(super) fn refused(error: &anyhow::Error) -> i32 {
    eprintln!("{PREFIX}: {error:#}");
    2
}

/// Run the stage 0 build or survey. Returns the process exit code: 0 built, 2 refused or failed,
/// and for the survey 0 when cargo succeeded and 1 when it did not.
pub(super) async fn execute(
    request: &Request,
    config: &[String],
    envs: &[(String, String)],
) -> i32 {
    match drive(request, config, envs).await {
        Ok(code) => code,
        Err(error) => refused(&error),
    }
}

/// How the driver starts cargo.
struct Cargo<'a> {
    bin: String,
    compiler: &'a Path,
    manifest_dir: &'a Path,
    config: &'a [String],
    envs: &'a [(String, String)],
    wrapper: PathBuf,
}

impl Cargo<'_> {
    /// Run cargo with this executable as the rustc wrapper and `spec` in [`WRAPPER_ENV`].
    async fn run(
        &self,
        args: &[String],
        spec: &WrapperSpec,
        stdout: fs::File,
        stderr: fs::File,
    ) -> Result<std::process::ExitStatus> {
        let spec = serde_json::to_string(spec).context("serializing the stage 0 specification")?;
        tokio::process::Command::new(&self.bin)
            .current_dir(self.manifest_dir)
            .envs(self.envs.iter().cloned())
            .env("RUSTC", self.compiler)
            .env("RUSTC_WRAPPER", &self.wrapper)
            .env(WRAPPER_ENV, spec)
            .args(self.config)
            .args(args)
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .status()
            .await
            .with_context(|| format!("running `{} {}`", self.bin, args.join(" ")))
    }

    /// `<target-dir>`: the `--target-dir` the request names, else what cargo reports.
    async fn target_dir(&self, cargo_args: &[String]) -> Result<PathBuf> {
        #[derive(Deserialize)]
        struct Metadata {
            target_directory: PathBuf,
        }
        if let Some(dir) = flag_value(cargo_args, "--target-dir") {
            return Ok(PathBuf::from(dir));
        }
        let mut command = tokio::process::Command::new(&self.bin);
        command
            .current_dir(self.manifest_dir)
            .envs(self.envs.iter().cloned())
            .args(self.config)
            .args([
                "metadata",
                "--format-version",
                "1",
                "--no-deps",
                "--offline",
            ]);
        if let Some(manifest) = flag_value(cargo_args, "--manifest-path") {
            command.arg("--manifest-path").arg(manifest);
        }
        let output = command.output().await.context("running `cargo metadata`")?;
        ensure!(
            output.status.success(),
            "cargo metadata exit {}: {}",
            exit_text(output.status),
            String::from_utf8_lossy(&output.stderr).trim()
        );
        let metadata: Metadata =
            serde_json::from_slice(&output.stdout).context("parsing `cargo metadata` JSON")?;
        Ok(metadata.target_directory)
    }
}

fn exit_text(status: std::process::ExitStatus) -> String {
    status
        .code()
        .map_or_else(|| "signal".to_owned(), |code| code.to_string())
}

fn create(path: &Path) -> Result<fs::File> {
    fs::File::create(path).with_context(|| format!("creating {}", path.display()))
}

/// Asks the compiler what it accepts. Every `<roots>/probes/<name>.rs` is a complete
/// `no_core` crate that uses one compiler hook the language crates depend on; it is compiled
/// alone, with the stage 0 flags, and `<name>` is accepted exactly when it compiles. The
/// language crates then see `cfg(<name>)`. No release number is consulted: a compiler is
/// asked about a feature, not about its age.
async fn language_features(
    roots: &Path,
    logs: &Path,
    compiler: &Path,
) -> Result<Vec<LanguageFeature>> {
    let probes = roots.join("probes");
    let mut files = Vec::new();
    match fs::read_dir(&probes) {
        Ok(entries) => {
            for entry in entries {
                let path = entry
                    .with_context(|| format!("reading {}", probes.display()))?
                    .path();
                if path.extension().is_some_and(|extension| extension == "rs") {
                    files.push(path);
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("reading {}", probes.display())),
    }
    files.sort();
    let mut features = Vec::with_capacity(files.len());
    let mut report = String::new();
    for file in files {
        let name = file
            .file_stem()
            .and_then(OsStr::to_str)
            .with_context(|| format!("{} has no UTF-8 name", file.display()))?
            .to_owned();
        let output = tokio::process::Command::new(compiler)
            .args([
                "--crate-name",
                "probe",
                "--crate-type",
                "lib",
                "--edition",
                "2024",
            ])
            .args([
                "--emit",
                "metadata",
                "--sysroot",
                "/dev/null",
                "-Cpanic=abort",
                "-o",
            ])
            .arg(logs.join(format!("probe-{name}.rmeta")))
            .arg(&file)
            .env("RUSTC_BOOTSTRAP", "1")
            .env_remove(WRAPPER_ENV)
            .output()
            .await
            .with_context(|| format!("running `{}` on {}", compiler.display(), file.display()))?;
        let accepted = output.status.success();
        let _ = writeln!(
            report,
            "{name}: {}",
            if accepted { "accepted" } else { "not accepted" }
        );
        if !accepted {
            report.push_str(&String::from_utf8_lossy(&output.stderr));
        }
        features.push(LanguageFeature { name, accepted });
    }
    fs::write(logs.join("language-features.txt"), report)
        .with_context(|| format!("writing {}", logs.join("language-features.txt").display()))?;
    Ok(features)
}

/// The host triple, from the `host:` line of `rustc -vV`.
async fn host_triple(compiler: &Path) -> Result<String> {
    let output = tokio::process::Command::new(compiler)
        .arg("-vV")
        .output()
        .await
        .with_context(|| format!("running `{} -vV`", compiler.display()))?;
    ensure!(
        output.status.success(),
        "`{} -vV` exit {}",
        compiler.display(),
        exit_text(output.status)
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .map(|host| host.trim().to_owned())
        .with_context(|| format!("`{} -vV` printed no `host:` line", compiler.display()))
}

#[allow(clippy::too_many_lines)]
async fn drive(request: &Request, config: &[String], envs: &[(String, String)]) -> Result<i32> {
    refuse_environment_overrides()?;
    let manifest_dir = plan::manifest_working_dir(&request.cargo_args)?;
    refuse_config_overrides(&manifest_dir)?;
    let mut language = language_crates(&request.language_roots)?;
    if let Some(plan) = &request.n3_plan {
        let job = serde_json::json!({
            "plan": plan, "args": request.cargo_args, "language_roots": request.language_roots,
            "language": language, "driver": std::env::current_exe()?,
            "configs": cargo_config_files(&manifest_dir).into_iter().filter(|p| p.is_file()).collect::<Vec<_>>(),
            "cargo_config": config,
        });
        let status = tokio::process::Command::new("bun")
            .arg("--no-env-file")
            .arg("--eval")
            .arg(include_str!("n3.mjs"))
            .current_dir(&manifest_dir)
            .envs(envs.iter().cloned())
            .env("CARGO_VIP_N3_JOB", serde_json::to_string(&job)?)
            .status()
            .await
            .context("starting the N3 collector with Bun")?;
        return Ok(status.code().unwrap_or(1));
    }
    let host = host_triple(&request.compiler).await?;
    let mut graph_envs = envs.to_vec();
    graph_envs.retain(|(name, _)| name != "RUSTC");
    graph_envs.push((
        "RUSTC".to_owned(),
        request.compiler.to_string_lossy().into_owned(),
    ));
    let cargo = Cargo {
        bin: std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()),
        compiler: &request.compiler,
        manifest_dir: &manifest_dir,
        config,
        envs,
        wrapper: std::env::current_exe().context("locating this executable for RUSTC_WRAPPER")?,
    };

    // The graph cargo would build, with every platform-specific and dev-only edge already
    // resolved by cargo itself for this host.
    let graph = plan::run_cargo_unit_graph(
        &cargo.bin,
        &manifest_dir,
        config,
        &graph_envs,
        &request.graph_args(),
        None,
    )
    .await?;
    match plan::configured_language_roots(&graph) {
        Some(found) => {
            let found = found.canonicalize().unwrap_or(found);
            ensure!(
                found == request.language_roots,
                "the package graph takes `core` from {}, not from --language-roots {}",
                found.display(),
                request.language_roots.display()
            );
        }
        None => bail!(
            "no unit of the package graph is the `core` library at {}; the package does not take its language crates from --language-roots",
            request.language_roots.join("core/src/lib.rs").display()
        ),
    }
    let host_tools = plan::host_tool_units(&graph)?;
    if !host_tools.is_empty() && !request.keep_going {
        bail!(
            "graph has build scripts or proc macros (refused):\n  {}",
            host_tools.join("\n  ")
        );
    }
    let label = plan::root_package_names(&graph)?.join("+");
    let logs = cargo
        .target_dir(&request.cargo_args)
        .await?
        .join("stage0-logs");
    fs::create_dir_all(&logs).with_context(|| format!("creating {}", logs.display()))?;

    // 1. The language crates, inside this package's graph and profile.
    let mut lang_args = vec!["build".to_owned(), "--message-format=json".to_owned()];
    lang_args.extend(request.shared_args());
    for crate_ in &language {
        lang_args.push("-p".to_owned());
        lang_args.push(crate_.package.clone());
    }
    let lang_stdout = logs.join(format!("{label}-lang.stdout"));
    let lang_log = logs.join(format!("{label}-lang.log"));
    let features =
        language_features(&request.language_roots, &logs, &request.compiler).await?;
    let unpinned = WrapperSpec {
        observation_log: None,
        roots: request.language_roots.clone(),
        language: language.clone(),
        features: features.clone(),
    };
    let status = cargo
        .run(
            &lang_args,
            &unpinned,
            create(&lang_stdout)?,
            create(&lang_log)?,
        )
        .await?;
    ensure!(
        status.success(),
        "cargo {} exit {}; see {}",
        lang_args.join(" "),
        exit_text(status),
        lang_log.display()
    );
    let messages = fs::read_to_string(&lang_stdout)
        .with_context(|| format!("reading {}", lang_stdout.display()))?;
    pin_language_rlibs(&messages, &mut language)?;
    mark_stale_units(&language, &logs, &label, &host)?;
    let spec = WrapperSpec {
        observation_log: None,
        roots: request.language_roots.clone(),
        language,
        features,
    };

    // 2. The package.
    let mut args = vec![request.subcommand().to_owned()];
    if request.mode == Mode::Build {
        args.extend(request.cargo_args.iter().cloned());
        let stdout = logs.join(format!("{label}-build.stdout"));
        let log = logs.join(format!("{label}-build.log"));
        let status = cargo
            .run(&args, &spec, create(&stdout)?, create(&log)?)
            .await?;
        ensure!(
            status.success(),
            "cargo {} exit {}; see {}",
            args.join(" "),
            exit_text(status),
            log.display()
        );
        let target = flag_value(&request.cargo_args, "--target").unwrap_or(host.as_str());
        println!(
            "{PREFIX}: {label} built for {target} against the empty sysroot; logs in {}",
            logs.display()
        );
        return Ok(0);
    }

    // Survey mode.
    let explicit_format = request
        .cargo_args
        .iter()
        .any(|arg| arg == "--message-format" || arg.starts_with("--message-format="));
    if !explicit_format {
        args.push("--message-format".to_owned());
        args.push("short".to_owned());
    }
    args.extend(request.cargo_args.iter().cloned());
    let log = logs.join(format!("{label}-check.log"));
    let out = create(&log)?;
    let err = out
        .try_clone()
        .with_context(|| format!("sharing {}", log.display()))?;
    let started = Instant::now();
    let status = cargo.run(&args, &spec, out, err).await?;
    let seconds = (started.elapsed().as_millis() + 500) / 1000;
    let text = String::from_utf8_lossy(
        &fs::read(&log).with_context(|| format!("reading {}", log.display()))?,
    )
    .into_owned();
    let pins = spec
        .language
        .iter()
        .map(|crate_| crate_.name.as_str())
        .collect::<Vec<_>>()
        .join(",");
    let header = format!(
        "language packages ({}) build: exit 0 (pins: {pins})\n{label} check{} on {host}: exit {} in {seconds}s\n",
        spec.packages(),
        if request.keep_going {
            " --keep-going"
        } else {
            ""
        },
        exit_text(status)
    );
    let summary = header + &survey_summary(&text, &host_tools);
    let dest = request
        .summary
        .clone()
        .unwrap_or_else(|| logs.join(format!("{label}-summary.txt")));
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    fs::write(&dest, summary).with_context(|| format!("writing {}", dest.display()))?;
    println!(
        "{PREFIX}: {label} survey exit {}; summary {}; log {}",
        exit_text(status),
        dest.display(),
        log.display()
    );
    Ok(i32::from(!status.success()))
}

pub(crate) fn widened(value: &str) -> bool {
    value.split(',').any(|entry| entry.trim() == "1")
}

fn refuse_environment_overrides() -> Result<()> {
    for name in OVERRIDES {
        ensure!(
            std::env::var_os(name).is_none(),
            "{name} is set; it would override the empty sysroot or the refusal wrapper"
        );
    }
    for (name, _) in std::env::vars_os() {
        let name = name.to_string_lossy();
        ensure!(
            !(name.starts_with("CARGO_TARGET_") && name.ends_with("_RUSTFLAGS")),
            "{name} is set; it would add to or replace the stage 0 rustflags"
        );
    }
    ensure!(
        std::env::var_os(WRAPPER_ENV).is_none(),
        "{WRAPPER_ENV} is set; only this driver sets it, for the cargo it starts"
    );
    ensure!(
        !std::env::var("RUSTC_BOOTSTRAP").is_ok_and(|value| widened(&value)),
        "RUSTC_BOOTSTRAP=1 is set in the environment; unstable features are allowed only inside core, alloc and compiler_builtins"
    );
    Ok(())
}

/// Every cargo configuration file cargo reads for a build started in `dir`.
fn cargo_config_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for directory in dir.ancestors() {
        for name in ["config.toml", "config"] {
            files.push(directory.join(".cargo").join(name));
        }
    }
    let home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cargo")));
    if let Some(home) = home {
        for name in ["config.toml", "config"] {
            files.push(home.join(name));
        }
    }
    files
}

/// `RUSTC_BOOTSTRAP` is allowed in a cargo config only as a list of crate names; "1" is refused.
/// A configured workspace wrapper would run between the stage 0 wrapper and rustc.
fn refuse_config_overrides(manifest_dir: &Path) -> Result<()> {
    for path in cargo_config_files(manifest_dir) {
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", path.display()));
            }
        };
        let config: toml::Value =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        let bootstrap = config
            .get("env")
            .and_then(|env| env.get("RUSTC_BOOTSTRAP"))
            .and_then(|value| {
                value
                    .as_str()
                    .or_else(|| value.get("value").and_then(toml::Value::as_str))
            });
        ensure!(
            !bootstrap.is_some_and(widened),
            "{} sets RUSTC_BOOTSTRAP to 1; unstable features are allowed only inside core, alloc and compiler_builtins",
            path.display()
        );
        ensure!(
            config
                .get("build")
                .and_then(|build| build.get("rustc-workspace-wrapper"))
                .is_none(),
            "{} sets build.rustc-workspace-wrapper; it would run between the stage 0 wrapper and rustc",
            path.display()
        );
    }
    Ok(())
}

/// `<roots>/core`, `<roots>/alloc` and `<roots>/compiler_builtins`, with the package name each
/// manifest declares.
fn language_crates(roots: &Path) -> Result<Vec<LanguageCrate>> {
    LANGUAGE_CRATES
        .iter()
        .map(|name| {
            let dir = roots.join(name).canonicalize().with_context(|| {
                format!(
                    "--language-roots {}: no `{name}` directory",
                    roots.display()
                )
            })?;
            let manifest = dir.join("Cargo.toml");
            let text = fs::read_to_string(&manifest)
                .with_context(|| format!("reading {}", manifest.display()))?;
            let value: toml::Value =
                toml::from_str(&text).with_context(|| format!("parsing {}", manifest.display()))?;
            let package = value
                .get("package")
                .and_then(|package| package.get("name"))
                .and_then(toml::Value::as_str)
                .with_context(|| format!("{} declares no [package] name", manifest.display()))?
                .to_owned();
            Ok(LanguageCrate {
                name: (*name).to_owned(),
                package,
                dir,
                rlib: None,
            })
        })
        .collect()
}

/// Read the language rlibs from cargo's `compiler-artifact` messages, matched by manifest
/// directory. A pin is `<profile>/deps/lib<name>-<hash>.rlib`, or the uplifted copy when cargo
/// reports no other.
fn pin_language_rlibs(messages: &str, language: &mut [LanguageCrate]) -> Result<()> {
    for line in messages.lines().filter(|line| line.starts_with('{')) {
        let message: serde_json::Value =
            serde_json::from_str(line).context("parsing a cargo JSON message")?;
        if message["reason"] != "compiler-artifact" {
            continue;
        }
        let Some(manifest) = message["manifest_path"].as_str().map(Path::new) else {
            continue;
        };
        let Some(dir) = manifest
            .parent()
            .map(|dir| dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf()))
        else {
            continue;
        };
        let Some(crate_) = language.iter_mut().find(|crate_| crate_.dir == dir) else {
            continue;
        };
        let target = message["target"]["name"]
            .as_str()
            .unwrap_or_default()
            .replace('-', "_");
        ensure!(
            target == crate_.name,
            "{} builds a library named `{target}`, not `{}`",
            manifest.display(),
            crate_.name
        );
        let files: Vec<&str> = message["filenames"]
            .as_array()
            .map(|files| files.iter().filter_map(serde_json::Value::as_str).collect())
            .unwrap_or_default();
        let in_deps = |file: &str| {
            Path::new(file)
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|name| name == "deps")
        };
        let rlib = files
            .iter()
            .filter(|file| {
                Path::new(file)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("rlib"))
            })
            .find(|file| in_deps(file))
            .or_else(|| {
                files.iter().find(|file| {
                    Path::new(file)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("rlib"))
                })
            });
        if let Some(rlib) = rlib {
            crate_.rlib = Some(PathBuf::from(*rlib));
        }
    }
    let got: Vec<&str> = language
        .iter()
        .filter(|crate_| crate_.rlib.is_some())
        .map(|crate_| crate_.name.as_str())
        .collect();
    ensure!(
        got.len() == language.len(),
        "expected rlibs for core, alloc, compiler_builtins; got {}",
        got.join(",")
    );
    Ok(())
}

/// `<package>-<16 lowercase hex>`: cargo's fingerprint directory name for a unit of `package`.
fn is_unit_of(unit: &str, package: &str) -> bool {
    unit.strip_prefix(package)
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|hash| {
            hash.len() == 16
                && hash
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
}

/// Cargo cannot see that every other unit depends on the language rlibs: the wrapper injects them
/// (`--extern`), so a unit that does not declare core or alloc (every registry crate) stays
/// "fresh" after core or alloc is rebuilt, and the first unit that links it together with the new
/// alloc fails with E0463 (its rlib names the old alloc's SVH). Every unit is built against the
/// language rlibs, so a unit whose fingerprint files are all older than the newest of them was
/// built against a previous build of them: its fingerprint directory is removed, which is how
/// cargo itself marks a unit as never built, and cargo rebuilds exactly those.
fn mark_stale_units(
    language: &[LanguageCrate],
    logs: &Path,
    label: &str,
    host: &str,
) -> Result<()> {
    let mut newest = SystemTime::UNIX_EPOCH;
    for crate_ in language {
        let rlib = crate_
            .rlib
            .as_deref()
            .context("a language rlib is not pinned")?;
        let modified = fs::metadata(rlib)
            .and_then(|metadata| metadata.modified())
            .with_context(|| format!("reading the time of {}", rlib.display()))?;
        newest = newest.max(modified);
    }
    let core = language
        .iter()
        .find(|crate_| crate_.name == "core")
        .and_then(|crate_| crate_.rlib.as_deref())
        .context("no core rlib is pinned")?;
    let parent = core
        .parent()
        .with_context(|| format!("{} has no directory", core.display()))?;
    let profile_dir = if parent.file_name().is_some_and(|name| name == "deps") {
        parent
            .parent()
            .with_context(|| format!("{} has no profile directory", parent.display()))?
    } else {
        parent
    };
    let fingerprints = profile_dir.join(".fingerprint");
    ensure!(
        fingerprints.is_dir(),
        "the language crates were built but there is no cargo fingerprint directory at {}",
        fingerprints.display()
    );
    let mut stale = Vec::new();
    for entry in fs::read_dir(&fingerprints)
        .with_context(|| format!("reading {}", fingerprints.display()))?
    {
        let entry = entry.with_context(|| format!("reading {}", fingerprints.display()))?;
        let unit = entry.file_name().to_string_lossy().into_owned();
        if language
            .iter()
            .any(|crate_| is_unit_of(&unit, &crate_.package))
        {
            continue;
        }
        let dir = entry.path();
        let mut built = fs::metadata(&dir)
            .and_then(|metadata| metadata.modified())
            .with_context(|| format!("reading the time of {}", dir.display()))?;
        for file in fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
            let path = file
                .with_context(|| format!("reading {}", dir.display()))?
                .path();
            let modified = fs::metadata(&path)
                .and_then(|metadata| metadata.modified())
                .with_context(|| format!("reading the time of {}", path.display()))?;
            built = built.max(modified);
        }
        if built < newest {
            fs::remove_dir_all(&dir).with_context(|| format!("removing {}", dir.display()))?;
            stale.push(unit);
        }
    }
    stale.sort();
    let path = logs.join(format!("{label}-stale-units.txt"));
    fs::write(
        &path,
        format!(
            "language rlibs newest {} on {host}; units built against an older build, marked for rebuild: {}\n{}\n",
            iso8601(newest),
            stale.len(),
            stale.join("\n")
        ),
    )
    .with_context(|| format!("writing {}", path.display()))
}

/// `YYYY-MM-DDTHH:MM:SS.mmmZ`.
fn iso8601(time: SystemTime) -> String {
    let since = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = since.as_secs();
    let days = i64::try_from(seconds / 86_400).unwrap_or(i64::MAX);
    let of_day = seconds % 86_400;
    // Days since 1970-01-01 to a civil date (proleptic Gregorian).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        of_day / 3600,
        of_day % 3600 / 60,
        of_day % 60,
        since.subsec_millis()
    )
}

// ---------------------------------------------------------------------------------------------
// The survey summary, read from cargo's `--message-format short` output.

/// Counts in first-seen order; `top` sorts by count, ties keeping that order.
#[derive(Default)]
struct Tally {
    rows: Vec<(String, usize)>,
    index: HashMap<String, usize>,
}

impl Tally {
    fn add(&mut self, key: String) {
        if let Some(&at) = self.index.get(&key) {
            self.rows[at].1 += 1;
        } else {
            self.index.insert(key.clone(), self.rows.len());
            self.rows.push((key, 1));
        }
    }

    fn top(&self, count: usize) -> String {
        let mut rows: Vec<&(String, usize)> = self.rows.iter().collect();
        rows.sort_by_key(|a| std::cmp::Reverse(a.1));
        rows.iter()
            .take(count)
            .map(|(key, value)| format!("{value}\t{key}"))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Names of the units cargo started (`Checking <name>` / `Compiling <name>`, indented).
fn units_started(text: &str) -> usize {
    let mut names = BTreeSet::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.len() == line.len() {
            continue;
        }
        for verb in ["Checking ", "Compiling "] {
            if let Some(name) = trimmed
                .strip_prefix(verb)
                .and_then(|rest| rest.split(char::is_whitespace).next())
                .filter(|name| !name.is_empty())
            {
                names.insert(name.to_owned());
            }
        }
    }
    names.len()
}

/// `could not compile `<name>` (<kind>) [due to <n> previous error[s]]`.
fn failed_units(text: &str) -> Vec<(String, String, u64)> {
    const MARK: &str = "could not compile `";
    let mut failed = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(MARK) {
        rest = &rest[at + MARK.len()..];
        let Some(end) = rest.find('`') else { break };
        let name = &rest[..end];
        let Some(inner) = rest[end + 1..].strip_prefix(" (") else {
            continue;
        };
        let Some(close) = inner.find(')') else {
            continue;
        };
        let kind = &inner[..close];
        if name.is_empty() || kind.is_empty() {
            continue;
        }
        let errors = inner[close + 1..]
            .strip_prefix(" due to ")
            .and_then(|tail| {
                let digits = tail.bytes().take_while(u8::is_ascii_digit).count();
                (digits > 0 && tail[digits..].starts_with(" previous error"))
                    .then(|| tail[..digits].parse().unwrap_or(0))
            })
            .unwrap_or(0);
        failed.push((name.to_owned(), kind.to_owned(), errors));
    }
    failed
}

/// A wrapper refusal without its trailing ` (<unit>)`, so refusals group by reason.
fn refusal_reason(reason: &str) -> &str {
    if let Some(body) = reason.strip_suffix(')') {
        let start = body.rfind(')').map_or(0, |at| at + 1);
        if let Some(open) = body[start..].find(" (") {
            return &reason[..start + open];
        }
    }
    reason
}

/// Every `error[E<digits>]` code.
fn error_codes(text: &str, tally: &mut Tally) {
    let mut rest = text;
    while let Some(at) = rest.find("error[E") {
        rest = &rest[at + "error[E".len()..];
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 && rest[digits..].starts_with(']') {
            tally.add(format!("E{}", &rest[..digits]));
        }
    }
}

/// The message of the first `error: ` or `error[E<digits>]: ` on a line.
fn error_message(line: &str) -> Option<&str> {
    let mut from = 0;
    while let Some(at) = line[from..].find("error") {
        let mut rest = &line[from + at + "error".len()..];
        if let Some(code) = rest.strip_prefix("[E") {
            let digits = code.bytes().take_while(u8::is_ascii_digit).count();
            if digits > 0 && code[digits..].starts_with(']') {
                rest = &code[digits + 1..];
            }
        }
        if let Some(message) = rest
            .strip_prefix(": ")
            .filter(|message| !message.is_empty())
        {
            return Some(message);
        }
        from += at + "error".len();
    }
    None
}

/// Every backtick span replaced by `` `_` ``, cut to 90 characters.
fn masked(message: &str) -> String {
    let mut out = String::new();
    let mut rest = message;
    while let Some(open) = rest.find('`') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('`') else { break };
        out.push_str(&rest[..open]);
        out.push_str("`_`");
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    out.chars().take(90).collect()
}

fn survey_summary(text: &str, host_tools: &[String]) -> String {
    let refusal = format!("{PREFIX}: refused: ");
    let mut refusals = Tally::default();
    let mut codes = Tally::default();
    let mut messages = Tally::default();
    for line in text.lines() {
        if let Some(at) = line.find(&refusal) {
            let reason = &line[at + refusal.len()..];
            if !reason.is_empty() {
                refusals.add(refusal_reason(reason).to_owned());
            }
        }
        if let Some(message) = error_message(line) {
            messages.add(masked(message));
        }
    }
    error_codes(text, &mut codes);
    let mut failed = failed_units(text);
    failed.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    let total: u64 = failed.iter().map(|unit| unit.2).sum();
    format!(
        "units started: {}\nunits failed: {}\ntotal errors in failed units: {total}\n\n== failed units (errors)\n{}\n\n== wrapper refusals\n{}\n\n== error codes\n{}\n\n== messages (names masked)\n{}\n\n== build scripts and proc macros in the graph (cargo unit graph)\n{}\n{}\n",
        units_started(text),
        failed.len(),
        failed
            .iter()
            .map(|(name, kind, errors)| format!("{errors}\t{name} ({kind})"))
            .collect::<Vec<_>>()
            .join("\n"),
        refusals.top(20),
        codes.top(25),
        messages.top(40),
        host_tools.len(),
        host_tools.join("\n"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(pinned: bool) -> WrapperSpec {
        let roots = PathBuf::from("/roots");
        WrapperSpec {
            observation_log: None,
            roots: roots.clone(),
            language: LANGUAGE_CRATES
                .iter()
                .map(|name| LanguageCrate {
                    name: (*name).to_owned(),
                    package: format!("lang-{}", name.replace('_', "-")),
                    dir: roots.join(name),
                    rlib: pinned
                        .then(|| PathBuf::from(format!("/t/release/deps/lib{name}-0.rlib"))),
                })
                .collect(),
            features: Vec::new(),
        }
    }

    fn unit_args(extra: &[&str]) -> Vec<String> {
        let mut args: Vec<String> = [
            "--crate-name",
            "dep",
            "src/lib.rs",
            "--sysroot",
            "/dev/null",
            "-C",
            "panic=abort",
        ]
        .iter()
        .map(|arg| (*arg).to_owned())
        .collect();
        args.extend(extra.iter().map(|arg| (*arg).to_owned()));
        args
    }

    #[test]
    fn an_ordinary_unit_gets_exactly_the_pinned_rlibs() {
        let mut args = unit_args(&[
            "--extern",
            "core=/elsewhere/libcore.rlib",
            "--extern",
            "dep2=/x",
        ]);
        let unit = rules(&spec(true), &mut args, "dep", Some(Path::new("/src/dep"))).unwrap();
        assert_eq!(unit, Unit::Ordinary);
        assert!(!args.iter().any(|arg| arg.contains("/elsewhere/")));
        assert!(args.iter().any(|arg| arg == "dep2=/x"));
        assert!(
            args.iter()
                .any(|arg| arg == "core=/t/release/deps/libcore-0.rlib")
        );
        assert_eq!(
            args.iter()
                .filter(|arg| *arg == "dependency=/t/release/deps")
                .count(),
            1
        );
    }

    #[test]
    fn every_rule_refuses_by_name() {
        let refusal = |args: &mut Vec<String>, package: &str, dir: &str| {
            rules(&spec(true), args, package, Some(Path::new(dir))).unwrap_err()
        };
        let mut two = unit_args(&["--sysroot=/dev/null"]);
        assert!(
            refusal(&mut two, "dep", "/src/dep")
                .starts_with("expected exactly one --sysroot, got 2")
        );
        let mut unwinding = unit_args(&["-Cpanic=unwind"]);
        assert!(refusal(&mut unwinding, "dep", "/src/dep").starts_with("panic=abort is required"));
        let mut proc_macro = unit_args(&["--crate-type", "proc-macro"]);
        assert_eq!(
            refusal(&mut proc_macro, "dep", "/src/dep"),
            "proc macro in the graph (dep)"
        );
        let mut test = unit_args(&["--test"]);
        assert_eq!(
            refusal(&mut test, "dep", "/src/dep"),
            "test harness links std (dep)"
        );
        let mut impostor = unit_args(&[]);
        assert!(
            refusal(&mut impostor, "lang-core", "/src/dep")
                .contains("the language crates are exactly")
        );
        let mut unpinned = unit_args(&[]);
        assert!(
            rules(
                &spec(false),
                &mut unpinned,
                "dep",
                Some(Path::new("/src/dep"))
            )
            .unwrap_err()
            .starts_with("no core rlib is pinned for dep")
        );
    }

    #[test]
    fn a_language_crate_is_recognised_by_package_and_directory() {
        let mut args = unit_args(&[]);
        let unit = rules(
            &spec(false),
            &mut args,
            "lang-alloc",
            Some(Path::new("/roots/alloc")),
        )
        .unwrap();
        assert_eq!(unit, Unit::Language);
        assert!(!args.iter().any(|arg| arg == "--extern"));
    }

    #[test]
    fn the_survey_reads_failures_refusals_and_codes() {
        let log = "    Checking dep v0.1.0\n   Compiling other v1.0.0\nsrc/a.rs:1:1: error[E0463]: can't find crate for `alloc`\ncargo vip stage0: refused: build script in the graph (zstd-sys)\nerror: could not compile `dep` (lib) due to 2 previous errors\nerror: could not compile `zstd-sys` (build script)\n";
        let summary = survey_summary(log, &[]);
        assert!(
            summary.starts_with(
                "units started: 2\nunits failed: 2\ntotal errors in failed units: 2\n"
            )
        );
        assert!(summary.contains("\n2\tdep (lib)\n0\tzstd-sys (build script)\n"));
        assert!(summary.contains("== wrapper refusals\n1\tbuild script in the graph\n"));
        assert!(summary.contains("== error codes\n1\tE0463\n"));
        assert!(summary.contains("1\tcan't find crate for `_`\n"));
    }
}
