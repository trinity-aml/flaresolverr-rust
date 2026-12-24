//! Browsers their driver left behind.
//!
//! A driver kills its browser only when it deletes the session. If that fails,
//! stopping the driver leaves the browser running for ever, with its profile.
//! Every browser has a profile directory of its own, which identifies its
//! processes exactly.

use std::path::Path;

/// Kills the processes that use the profile `dir` and returns how many there
/// were. Until its driver has stopped or proved unresponsive, a browser is the
/// driver's to close.
///
/// Acts only on directories this program created; one that came from
/// `CHROME_ARGS` belongs to the operator. Processes are found through `/proc`,
/// so outside Linux this does nothing. Matching by program name instead would
/// be a licence to kill any Chrome on the machine.
pub async fn kill_by_profile(dir: &Path) -> usize {
    if is_ours(dir) {
        imp::kill(dir).await
    } else {
        0
    }
}

/// The same for a browser whose owner is dead: without asking it first, and
/// without a runtime.
pub fn kill_now(dir: &Path) -> usize {
    if is_ours(dir) { imp::kill_now(dir) } else { 0 }
}

#[cfg(all(test, target_os = "linux"))]
pub fn is_used(dir: &Path) -> bool {
    !imp::pids(dir).is_empty()
}

fn is_ours(dir: &Path) -> bool {
    dir.file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with(super::transient::PREFIX))
}

#[cfg(target_os = "linux")]
mod imp {
    use std::{fs, os::unix::ffi::OsStrExt, path::Path, time::Duration};

    pub async fn kill(dir: &Path) -> usize {
        let found = pids(dir);
        if found.is_empty() {
            return 0;
        }
        signal(&found, libc::SIGTERM);
        // Chrome stops its children on SIGTERM; give it a moment.
        for _ in 0..30 {
            if pids(dir).is_empty() {
                return found.len();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        signal(&pids(dir), libc::SIGKILL);
        found.len()
    }

    pub fn kill_now(dir: &Path) -> usize {
        let found = pids(dir);
        signal(&found, libc::SIGKILL);
        // Until they are gone, they could still write to the directory.
        for _ in 0..50 {
            if pids(dir).is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        found.len()
    }

    fn signal(pids: &[i32], signal: i32) {
        for pid in pids {
            // SAFETY: kill() takes plain integers and touches no memory of ours.
            unsafe { libc::kill(*pid, signal) };
        }
    }

    /// Processes with `--user-data-dir=<dir>` (Chrome) or `-profile <dir>`
    /// (Firefox) as whole arguments, so that a path which is a prefix of
    /// another does not match it.
    pub fn pids(dir: &Path) -> Vec<i32> {
        let dir = dir.as_os_str().as_bytes();
        let chrome = [b"--user-data-dir=", dir].concat();
        let own = std::process::id() as i32;
        let entries = fs::read_dir("/proc").into_iter().flatten().flatten();
        entries
            .filter_map(|entry| entry.file_name().to_str()?.parse::<i32>().ok())
            .filter(|pid| *pid != own)
            .filter(|pid| {
                // Chrome rewrites a renderer's command line as one string with
                // spaces inside, so split on both.
                let line = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
                let args: Vec<&[u8]> = line.split(|b| matches!(b, 0 | b' ')).collect();
                args.contains(&chrome.as_slice())
                    || args.windows(2).any(|pair| pair == [b"-profile", dir])
            })
            .collect()
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    pub async fn kill(_: &std::path::Path) -> usize {
        0
    }
    pub fn kill_now(_: &std::path::Path) -> usize {
        0
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::{path::PathBuf, time::Duration};

    use tokio::process::{Child, Command};

    use super::*;

    /// A process whose command line carries the directory the way Chrome's does.
    async fn holder(dir: &Path) -> Child {
        holder_with(dir, &[format!("--user-data-dir={}", dir.display())]).await
    }

    async fn holder_with(dir: &Path, args: &[String]) -> Child {
        // `read` waits inside the shell, so no grandchild outlives the test.
        let child = Command::new("sh")
            .args(["-c", "read line"])
            .args(args)
            .stdin(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        for _ in 0..250 {
            if !imp::pids(dir).is_empty() {
                return child;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the holder never appeared in /proc");
    }

    fn profile(root: &tempfile::TempDir, name: &str) -> PathBuf {
        root.path().join(name)
    }

    #[tokio::test]
    async fn a_browser_left_behind_is_killed() {
        let root = tempfile::tempdir().unwrap();
        let dir = profile(&root, "flaresolverr-go-profile-test");
        let mut child = holder(&dir).await;
        assert_eq!(kill_by_profile(&dir).await, 1);
        let status = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
        assert!(!status.unwrap().unwrap().success());
        assert!(imp::pids(&dir).is_empty());

        let firefox = ["x".into(), "-profile".into(), dir.display().to_string()];
        let _child = holder_with(&dir, &firefox).await;
        assert_eq!(kill_by_profile(&dir).await, 1);
    }

    #[tokio::test]
    async fn a_profile_that_is_not_ours_picks_no_targets() {
        let root = tempfile::tempdir().unwrap();
        let dir = profile(&root, "my-own-chrome-profile");
        let mut child = holder(&dir).await;
        assert_eq!(kill_by_profile(&dir).await, 0);
        assert_eq!(kill_by_profile(Path::new("")).await, 0);
        assert!(child.try_wait().unwrap().is_none());
    }

    #[tokio::test]
    async fn a_longer_path_is_not_a_match() {
        let root = tempfile::tempdir().unwrap();
        let short = profile(&root, "flaresolverr-go-profile-1");
        let long = profile(&root, "flaresolverr-go-profile-12345");
        let mut child = holder(&long).await;
        assert_eq!(kill_by_profile(&short).await, 0);
        assert!(child.try_wait().unwrap().is_none());
        assert_eq!(imp::pids(&long).len(), 1);
    }
}
