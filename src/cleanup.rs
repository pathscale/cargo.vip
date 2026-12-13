use crate::cli::Args;
use anyhow::{Context, Result, bail, ensure};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

pub(super) fn run(args: &Args) -> Result<bool> {
    let Some(command) = args.cargo_args.first() else {
        return Ok(false);
    };
    if !matches!(command.as_str(), "clean" | "purge") {
        return Ok(false);
    }
    ensure!(
        !args.serve && args.build_driver.is_none(),
        "cleanup takes no server or build driver"
    );
    let rest = &args.cargo_args[1..];
    if command == "clean" {
        clean(rest)?;
    } else {
        let [age] = rest else {
            bail!("usage: cargo vip purge <days|all>")
        };
        let cutoff = if age == "all" {
            None
        } else {
            ensure!(
                !age.is_empty() && age.bytes().all(|b| b.is_ascii_digit()),
                "expected days or all"
            );
            let seconds = age
                .parse::<u64>()?
                .checked_mul(86_400)
                .context("day count overflow")?;
            Some(
                SystemTime::now()
                    .checked_sub(Duration::from_secs(seconds))
                    .context("day count too large")?,
            )
        };
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .context("home directory unavailable")?;
        let home = PathBuf::from(home);
        ensure!(home.is_absolute(), "home directory must be absolute");
        let count = purge(&home.join(".cargo.vip"), cutoff)?;
        println!("Purged {count} shared store files");
    }
    Ok(true)
}

fn clean(args: &[String]) -> Result<()> {
    #[derive(serde::Deserialize)]
    struct Workspace {
        workspace_root: PathBuf,
        target_directory: PathBuf,
    }
    let mut cmd = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    cmd.args([
        "metadata",
        "--offline",
        "--no-deps",
        "--format-version",
        "1",
    ]);
    match args {
        [] => {}
        [flag, value] if flag == "--manifest-path" => {
            cmd.args([flag, value]);
        }
        [arg] if arg.starts_with("--manifest-path=") => {
            cmd.arg(arg);
        }
        _ => bail!("usage: cargo vip clean [--manifest-path PATH]"),
    }
    let result = cmd
        .output()
        .context("locating workspace target via cargo metadata")?;
    ensure!(
        result.status.success(),
        "workspace lookup failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let info: Workspace = serde_json::from_slice(&result.stdout)?;
    let root = info.workspace_root.canonicalize()?;
    let target = info.target_directory;
    ensure!(target.is_absolute(), "expected absolute target directory");
    let Some(meta) = metadata(&target)? else {
        return Ok(());
    };
    ensure!(
        meta.is_dir() && target.canonicalize()? == target,
        "target must be a real directory"
    );
    ensure!(
        !root.starts_with(&target),
        "refusing to clean a workspace or its ancestor"
    );
    ensure!(
        target.starts_with(&root),
        "configured target is outside this workspace: {}",
        target.display()
    );
    if target != root.join("target") {
        let tag =
            fs::read(target.join("CACHEDIR.TAG")).context("custom target lacks Cargo cache tag")?;
        ensure!(
            tag.starts_with(b"Signature: 8a477f597d28d172789f06886806bc55"),
            "invalid Cargo cache tag"
        );
    }
    ensure!(
        !target.join("Cargo.toml").exists() && !target.join(".git").exists(),
        "target contains a project"
    );
    fs::remove_dir_all(&target).with_context(|| format!("cleaning {}", target.display()))?;
    println!("Cleaned {}", target.display());
    Ok(())
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(unix)]
fn exclusive(root: &Path) -> Result<File> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join(".eko-lifecycle"))?;
    let m = lock.metadata()?;
    #[allow(clippy::verbose_bit_mask)]
    let has_valid_mode = m.mode() & 0o077 == 0;
    ensure!(
        m.is_file() && m.nlink() == 1 && has_valid_mode && m.uid() == unsafe { libc::geteuid() },
        "invalid shared store lock"
    );
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(std::io::Error::last_os_error())
            .context("cannot acquire exclusive shared store lock");
    }
    Ok(lock)
}

#[cfg(not(unix))]
fn exclusive(_: &Path) -> Result<File> {
    bail!("shared store locking requires Unix")
}

fn purge(root: &Path, cutoff: Option<SystemTime>) -> Result<u64> {
    let Some(meta) = metadata(root)? else {
        return Ok(0);
    };
    ensure!(
        meta.is_dir() && !meta.is_symlink(),
        "shared store must be a real directory"
    );
    let _lock = exclusive(root)?;
    prune(root, root, cutoff)
}

fn prune(root: &Path, dir: &Path, cutoff: Option<SystemTime>) -> Result<u64> {
    let mut count = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if dir == root && entry.file_name() == OsStr::new(".eko-lifecycle") {
            continue;
        }
        let path = entry.path();
        let Some(m) = metadata(&path)? else { continue };
        if m.is_dir() {
            count += prune(root, &path, cutoff)?;
            match fs::remove_dir(&path) {
                Ok(()) => {}
                Err(e)
                    if matches!(e.kind(), ErrorKind::DirectoryNotEmpty | ErrorKind::NotFound) => {}
                Err(e) => return Err(e.into()),
            }
        } else if cutoff.is_none() || m.accessed()? <= cutoff.unwrap() {
            fs::remove_file(&path).with_context(|| format!("purging {}", path.display()))?;
            count += 1;
        }
    }
    Ok(count)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs::FileTimes;
    use std::os::unix::fs::symlink;

    #[test]
    fn purge_respects_access_time_and_never_follows_links() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = dir.path().join("store");
        let packs = store.join("packs");
        fs::create_dir_all(&packs)?;
        let old = packs.join("old");
        let fresh = packs.join("fresh");
        let cutoff = SystemTime::now() - Duration::from_secs(86_400);
        File::create(&old)?.set_times(FileTimes::new().set_accessed(SystemTime::UNIX_EPOCH))?;
        File::create(&fresh)?.set_times(FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))?;
        let external = dir.path().join("other-project");
        fs::create_dir(&external)?;
        File::create(external.join("keep"))?;
        symlink(&external, store.join("link"))?;
        assert_eq!(purge(&store, Some(cutoff))?, 1);
        assert!(!old.exists() && fresh.exists());
        let held = exclusive(&store)?;
        assert!(purge(&store, None).is_err());
        drop(held);
        assert_eq!(purge(&store, None)?, 2);
        assert!(external.join("keep").exists());
        assert!(store.join(".eko-lifecycle").is_file());
        assert_eq!(purge(&store, None)?, 0);
        Ok(())
    }
}
