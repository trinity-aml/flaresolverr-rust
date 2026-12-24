//! Scratch directories: browser profiles and driver logs.
//!
//! They go to a memory-backed directory when there is one, so a directory that
//! outlives its process holds RAM. Backends remove their own on close, but
//! nothing survives SIGKILL. That is why a process starts with a sweep of the
//! directories whose owner is gone, and of the browsers that still use them.
//!
//! The names and the owner file are those of flaresolverr-go, so the two
//! programs clean up after each other.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Once,
};

/// Marks a directory as ours. Only such directories are ever deleted, and only
/// they pick processes to kill (see [`super::orphan`]).
pub const PREFIX: &str = "flaresolverr-go-";

const OWNER_FILE: &str = ".flaresolverr-owner";

/// Creates `<root>/flaresolverr-go-<kind>-<random>`, private to this user.
pub fn create(kind: &str) -> io::Result<PathBuf> {
    sweep_once();
    create_in(&roots(), kind)
}

/// Blocks for a moment if there is something to clean up.
pub fn sweep_once() {
    static SWEEP: Once = Once::new();
    SWEEP.call_once(|| {
        let swept = sweep(&roots());
        if swept.dirs > 0 {
            tracing::info!(
                removed = swept.dirs,
                freed_mb = swept.bytes / (1 << 20),
                killed = swept.processes,
                "removed scratch directories of processes that are gone"
            );
        }
    });
}

fn create_in(roots: &[PathBuf], kind: &str) -> io::Result<PathBuf> {
    let prefix = format!("{PREFIX}{kind}-");
    let mut builder = tempfile::Builder::new();
    builder.prefix(&prefix);
    #[cfg(unix)]
    builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
    let dir = roots
        .iter()
        .find_map(|root| {
            create_private(root).ok()?;
            builder.tempdir_in(root).ok()
        })
        .map_or_else(|| builder.tempdir(), Ok)?
        .keep();
    // Best effort: without the file the directory is simply never swept.
    let _ = fs::write(dir.join(OWNER_FILE), owner());
    Ok(dir)
}

/// Deletes a directory, giving processes that still write to it a moment.
pub async fn remove(dir: PathBuf) {
    for _ in 0..10 {
        match tokio::fs::remove_dir_all(&dir).await {
            Err(err) if err.kind() != io::ErrorKind::NotFound => {
                tracing::debug!(%err, dir = %dir.display(), "remove scratch directory");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            _ => return,
        }
    }
    tracing::warn!(dir = %dir.display(), "could not remove a scratch directory");
}

fn create_private(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

fn roots() -> Vec<PathBuf> {
    let env = |name| {
        std::env::var_os(name)
            .filter(|value| !value.to_string_lossy().trim().is_empty())
            .map(PathBuf::from)
    };
    let mut roots = Vec::new();
    roots.extend(env("FLARESOLVERR_TMPDIR"));
    roots.extend(env("XDG_RUNTIME_DIR").map(|dir| dir.join("flaresolverr-go")));
    if cfg!(target_os = "linux") {
        roots.push("/dev/shm/flaresolverr-go".into());
    }
    roots
}

/// `pid start-time`. A pid alone would make a dead directory look alive as soon
/// as the number is reused.
fn owner() -> String {
    let pid = std::process::id();
    match process_start_time(pid) {
        Some(start) => format!("{pid} {start}"),
        None => pid.to_string(),
    }
}

#[derive(Debug, Default, PartialEq)]
struct Swept {
    dirs: usize,
    bytes: u64,
    processes: usize,
}

/// Removes directories whose owner is gone, and the browsers in them.
///
/// A directory without an owner file is left alone: deleting what we cannot
/// account for is worse than leaking it. Liveness is read from `/proc`, so
/// elsewhere nothing is swept.
fn sweep(roots: &[PathBuf]) -> Swept {
    let mut swept = Swept::default();
    if !cfg!(target_os = "linux") {
        return swept;
    }
    for entry in roots
        .iter()
        .filter_map(|root| fs::read_dir(root).ok())
        .flatten()
        .flatten()
    {
        let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
        if !is_dir || !entry.file_name().to_string_lossy().starts_with(PREFIX) {
            continue;
        }
        let dir = entry.path();
        if is_live(&dir) {
            continue;
        }
        swept.processes += super::orphan::kill_now(&dir);
        let size = dir_size(&dir);
        if fs::remove_dir_all(&dir).is_ok() {
            swept.dirs += 1;
            swept.bytes += size;
        }
    }
    swept
}

/// An absent or unreadable owner file counts as live.
fn is_live(dir: &Path) -> bool {
    let Ok(owner) = fs::read_to_string(dir.join(OWNER_FILE)) else {
        return true;
    };
    let mut fields = owner.split_whitespace();
    let Some(pid) = fields.next().and_then(|pid| pid.parse::<u32>().ok()) else {
        return true;
    };
    // Never our own, whatever the start time says.
    if pid == 0 || pid == std::process::id() {
        return true;
    }
    match (process_start_time(pid), fields.next()) {
        (None, _) => false,
        (Some(now), Some(recorded)) => now == recorded,
        (Some(_), None) => true,
    }
}

/// Field 22 of `/proc/<pid>/stat`. The second field is the program name, which
/// may itself contain spaces and parentheses, so counting starts after the last
/// closing one.
fn process_start_time(pid: u32) -> Option<String> {
    let stat = fs::read(format!("/proc/{pid}/stat")).ok()?;
    let stat = String::from_utf8_lossy(&stat);
    let (_, fields) = stat.rsplit_once(')')?;
    fields.split_whitespace().nth(19).map(str::to_string)
}

fn dir_size(dir: &Path) -> u64 {
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    entries
        .map(|entry| match entry.metadata() {
            Ok(meta) if meta.is_dir() => dir_size(&entry.path()),
            Ok(meta) => meta.len(),
            Err(_) => 0,
        })
        .sum()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn only_directories_whose_owner_is_gone_are_swept() {
        let root = tempfile::tempdir().unwrap();
        let make = |name: &str, owner: Option<&str>| {
            let dir = root.path().join(name);
            fs::create_dir_all(dir.join("sub")).unwrap();
            fs::write(dir.join("sub/payload"), [0; 4096]).unwrap();
            if let Some(owner) = owner {
                fs::write(dir.join(OWNER_FILE), owner).unwrap();
            }
            dir
        };
        // Above the largest pid Linux hands out.
        let gone = make("flaresolverr-go-profile-gone", Some("4194305"));
        // Pid 1 is running, but it did not start at tick 1.
        let reused = make("flaresolverr-go-profile-reused", Some("1 1"));
        let kept = [
            make("flaresolverr-go-profile-mine", Some(&owner())),
            make("flaresolverr-go-profile-unknown", None),
            make("flaresolverr-go-profile-garbage", Some("what")),
            make("something-else", Some("4194305")),
        ];

        // The browser of the first one is still running.
        let mut browser = std::process::Command::new("sh")
            .args(["-c", "read line", "x"])
            .arg(format!("--user-data-dir={}", gone.display()))
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // Until exec, it is still this test program.
        while !super::super::orphan::is_used(&gone) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let swept = sweep(&[root.path().into(), root.path().join("missing")]);

        assert_eq!((swept.dirs, swept.processes), (2, 1));
        assert!(swept.bytes >= 8192, "{swept:?}");
        assert!(!browser.wait().unwrap().success());
        assert!(!gone.exists() && !reused.exists());
        for dir in kept {
            assert!(dir.exists(), "{} was deleted", dir.display());
        }
    }

    #[test]
    fn a_new_directory_is_private_and_names_its_owner() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("a/b");
        // A root that cannot be created is skipped.
        let dir = create_in(&["/proc/nope".into(), nested.clone()], "profile").unwrap();
        assert_eq!(dir.parent(), Some(nested.as_path()));
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("flaresolverr-go-profile-"), "{name}");
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let owner = fs::read_to_string(dir.join(OWNER_FILE)).unwrap();
        let pid = std::process::id().to_string();
        assert_eq!(owner.split(' ').next(), Some(pid.as_str()));
        assert_eq!(owner.split(' ').count(), 2);
        assert!(is_live(&dir));
    }
}
