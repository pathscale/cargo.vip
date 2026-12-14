use crate::publish::Request;
use anyhow::{Context, Result, bail, ensure};
use flate2::read::GzDecoder;
use std::fs;
use std::path::{Component, Path, PathBuf};
use tar::{Archive, EntryType};
use tempfile::TempDir;
use tokio::process::Command;

/// Verify the exact package bytes before any registry write.
pub(super) async fn verify(
    request: &Request,
    bytes: &[u8],
    package_root: &str,
    config: &[String],
) -> Result<()> {
    // Publishing behaves like `cargo publish`: package and upload. The ekod
    // compile check is opt-in, run only when a resident ekod is named.
    let Some(socket) = std::env::var_os("EKOD_SOCKET").map(PathBuf::from) else {
        tracing::debug!("EKOD_SOCKET unset: skipping ekod publish verification");
        return Ok(());
    };
    let compiler =
        std::env::var_os("EKORS_BIN").map_or_else(|| PathBuf::from("ekors"), PathBuf::from);
    let temp = TempDir::new().context("creating private publish verification directory")?;
    let root = unpack(bytes, temp.path(), package_root)?;
    let graph_dir = temp.path().join("source-graphs");
    let out_dir = temp.path().join("ekors-output");
    fs::create_dir_all(&graph_dir)?;
    fs::create_dir_all(&out_dir)?;

    let mut cargo_build_args = vec![
        "--release".to_owned(),
        "--manifest-path".to_owned(),
        root.join("Cargo.toml").display().to_string(),
    ];
    if root.join("Cargo.lock").is_file() {
        cargo_build_args.push("--locked".to_owned());
    }
    if let Some(target) = &request.target {
        cargo_build_args.extend(["--target".to_owned(), target.clone()]);
    }
    if request.all_features {
        cargo_build_args.push("--all-features".to_owned());
    }
    if request.no_default_features {
        cargo_build_args.push("--no-default-features".to_owned());
    }
    for feature in &request.features {
        cargo_build_args.extend(["--features".to_owned(), feature.clone()]);
    }

    let planner = std::env::var_os("CARGO_VIP_EKO_CARGO")
        .or_else(|| std::env::var_os("CARGO"))
        .unwrap_or_else(|| "cargo".into());
    let planner = planner
        .into_string()
        .map_err(|_| anyhow::anyhow!("Cargo planner path is not UTF-8"))?;
    let config = &bootstrap_config(&planner, request, config).await?;
    let graph = crate::plan::run_eko_unit_graph(
        &planner,
        temp.path(),
        config,
        &[],
        &cargo_build_args,
        true,
    )
    .await?;
    let host = crate::plan::discover_host_triple(&planner).await?;
    let plan = crate::plan::PlanRequest {
        isolated: true,
        emit_source_graph: Some(graph_dir),
        language_roots: request.language_roots.clone(),
        compile_with: Some(compiler),
        socket: Some(socket),
        opt_level: Some("O3".into()),
        out_dir: Some(out_dir),
        cargo_build_args,
        ..Default::default()
    };
    crate::plan::execute_configured_plan(&planner, &root, &plan, config, &[], graph, &host).await
}

/// `cargo publish` verifies inside the workspace, so build scripts see the workspace's
/// `env.RUSTC_BOOTSTRAP` crate list. The unpacked copy sits outside it; carry the list over.
async fn bootstrap_config(
    planner: &str,
    request: &Request,
    config: &[String],
) -> Result<Vec<String>> {
    let mut config = config.to_vec();
    let manifest_dir = request
        .manifest_path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let bootstrap =
        crate::plan::build_script_bootstrap(planner, manifest_dir, &config, &[], &[], true).await?;
    if let Some(value) = bootstrap {
        ensure!(
            !crate::stage0::widened(&value),
            "the workspace sets RUSTC_BOOTSTRAP to 1; only a list of crate names is allowed"
        );
        config.extend([
            "--config".to_owned(),
            format!("env.RUSTC_BOOTSTRAP={}", serde_json::to_string(&value)?),
        ]);
    }
    Ok(config)
}

pub(super) fn isolated_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    command.env_clear();
    // The parent process holds registry credentials. Children use the loopback index.
    for name in [
        "PATH",
        "HOME",
        "CARGO_HOME",
        "TMPDIR",
        "TEMP",
        "TMP",
        "SYSTEMROOT",
    ] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
}

fn unpack(bytes: &[u8], destination: &Path, package_root: &str) -> Result<PathBuf> {
    let decoder = GzDecoder::new(bytes);
    let mut archive = Archive::new(decoder);
    for item in archive.entries().context("reading packaged crate")? {
        let mut entry = item.context("reading packaged crate entry")?;
        let path = entry
            .path()
            .context("reading packaged crate path")?
            .into_owned();
        let mut components = path.components();
        let first = match components.next() {
            Some(Component::Normal(name)) => name.to_owned(),
            _ => bail!("packaged crate contains an unsafe path {}", path.display()),
        };
        ensure!(
            components
                .clone()
                .all(|part| matches!(part, Component::Normal(_))),
            "packaged crate contains an unsafe path {}",
            path.display()
        );
        ensure!(
            first == std::ffi::OsStr::new(package_root),
            "unexpected packaged crate root"
        );
        ensure!(
            matches!(
                entry.header().entry_type(),
                EntryType::Regular | EntryType::Directory
            ),
            "packaged crate contains a link or special file: {}",
            path.display()
        );
        ensure!(
            !path.ends_with(".cargo/config") && !path.ends_with(".cargo/config.toml"),
            "packaged crate contains a Cargo configuration directory"
        );
        ensure!(
            !destination.join(&path).is_file(),
            "duplicate packaged file {}",
            path.display()
        );
        let inside = entry
            .unpack_in(destination)
            .with_context(|| format!("unpacking {}", path.display()))?;
        ensure!(inside, "packaged crate entry escaped its root");
    }
    let root = destination.join(package_root);
    ensure!(
        root.join("Cargo.toml").is_file(),
        "packaged crate has no Cargo.toml"
    );
    Ok(root)
}
