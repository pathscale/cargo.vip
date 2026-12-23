//! cargo.vip: use a private S3-compatible bucket as a Cargo registry.
//!
//! Cargo authenticates with `Authorization: <token>`. Every S3-compatible store
//! wants an AWS `SigV4` signature and accepts nothing else. So a private bucket is
//! unreachable to cargo on its own, and the usual workarounds are to make the
//! bucket public or to run a registry server.
//!
//! This does neither. It serves the sparse index on loopback, signs each read
//! with the caller's own key, and answers tarball fetches with a presigned
//! redirect so the bytes travel straight from the bucket. Nothing is deployed,
//! and access is exactly what the caller's key is scoped to; revoking a key
//! revokes a person.
//!
//! ```text
//! cargo vip build
//! ```
//!
//! wraps the cargo invocation with `CARGO_REGISTRIES_<NAME>_INDEX` pointed at
//! the listener, so no temporary `.cargo/config.toml` entry is needed and
//! nothing is left behind when it exits.

mod broker;
mod cleanup;
mod cli;
mod config;
mod plan;
mod proxy;
mod publish;
mod publish_verify;
mod registry;
mod stage0;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result, bail};

fn main() -> Result<()> {
    // Started by cargo as the stage 0 rustc wrapper: apply the rules to this one rustc call and
    // exit with its status, before any runtime, logging or registry work.
    if let Some(code) = stage0::wrapper_main() {
        std::process::exit(code);
    }
    run()
}

#[tokio::main]
#[allow(clippy::too_many_lines)]
async fn run() -> Result<()> {
    tracing_subscriber::fmt()
        .with_target(false)
        .without_time()
        .init();

    let mut args = cli::parse_args();
    if args.build_driver.is_none() && args.compiler.as_deref().is_some_and(cli::is_ekors) {
        args.build_driver = args.compiler.clone();
    }
    cli::validate_build_driver_request(&args)?;
    cli::validate_compiler_request(&args)?;
    if cleanup::run(&args)? {
        return Ok(());
    }
    cli::require_explicit_compiler(&args)?;
    let plan_request =
        if args.build_driver.is_none() && args.cargo_args.first().is_some_and(|a| a == "plan") {
            if args.serve {
                bail!("`cargo vip plan` cannot be combined with --serve");
            }
            Some(plan::parse_plan_request(&args.cargo_args[1..])?)
        } else {
            None
        };
    // `cargo vip --compiler <PATH> build|check --language-roots <DIR>` is the empty-sysroot
    // build (src/stage0.rs). It runs only when a compiler was named explicitly.
    let stage0_compiler = args
        .compiler
        .as_deref()
        .filter(|compiler| !cli::is_ekors(compiler));
    let stage0_request = if args.build_driver.is_none() {
        match stage0_compiler {
            Some(compiler) => stage0::parse_request(&args.cargo_args, compiler)
                .unwrap_or_else(|error| std::process::exit(stage0::refused(&error))),
            None => None,
        }
    } else {
        None
    };
    if stage0_request.is_some() {
        if args.serve {
            bail!("`cargo vip build|check --language-roots` cannot be combined with --serve");
        }
        // Stage 0 builds offline; that also keeps the registry resolution below from asking the
        // broker for a key.
        if !cli::is_offline_cargo_invocation(&args) {
            args.cargo_args.insert(1, "--offline".to_owned());
        }
    }
    let file = config::load_file_config()?;

    if args.cargo_args.first().is_some_and(|a| a == "login") {
        return config::login(&args.broker, file).await;
    }

    let (resolved, publish_target) = registry::resolve_active_registries(&args, &file).await?;
    let (proxies, serving) = proxy::start_proxies(resolved).await?;
    let triples: Vec<(String, String, String)> = proxies
        .iter()
        .map(|proxy| {
            (
                proxy.name.clone(),
                proxy.stable.clone(),
                proxy.loopback.clone(),
            )
        })
        .collect();
    let config = cli::cargo_config_all(&triples);
    let envs = cli::cargo_env_all(&triples);

    if args.cargo_args.first().is_some_and(|arg| arg == "env") {
        print!("{}", cli::env_exports(&triples));
        if args.serve {
            tokio::signal::ctrl_c().await?;
        }
        for task in serving {
            task.abort();
        }
        return Ok(());
    }
    if args.serve {
        cli::print_serve_config(&triples);
        tokio::signal::ctrl_c().await?;
        for task in serving {
            task.abort();
        }
        return Ok(());
    }
    if args.cargo_args.is_empty() {
        bail!("nothing to run: try `cargo vip build`, or --serve to stay in the foreground");
    }
    if let Some(request) = &stage0_request {
        let code = stage0::execute(request, &config, &envs).await;
        for task in serving {
            task.abort();
        }
        std::process::exit(code);
    }
    if let Some(request) = &plan_request {
        let outcome = plan::execute_plan(&args, request, &config, envs).await;
        for task in serving {
            task.abort();
        }
        return outcome;
    }
    if args.cargo_args.first().is_some_and(|a| a == "publish") {
        let target_name = publish_target.as_deref().unwrap_or("vip");
        let proxy = proxies
            .iter()
            .find(|proxy| proxy.name == target_name)
            .context("publish registry proxy was not resolved")?;
        let loopbacks: Vec<(String, String)> = proxies
            .iter()
            .map(|proxy| (proxy.loopback.clone(), proxy.stable.clone()))
            .collect();
        let request =
            cli::publish_request(&args.cargo_args[1..], &proxy.name, &proxy.stable, loopbacks)?;
        let target = publish::Target {
            client: &proxy.registry.client,
            bucket: &proxy.registry.bucket,
            credentials: &proxy.registry.credentials,
        };
        let outcome = publish::publish(&target, &request, &config).await;
        for task in serving {
            task.abort();
        }
        return outcome;
    }

    let status = cli::run_child(&args, &config, envs).await?;
    for task in serving {
        task.abort();
    }
    std::process::exit(status.code().unwrap_or(1));
}
