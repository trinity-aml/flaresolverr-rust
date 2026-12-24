//! Child processes and their end.

use std::time::Duration;

use tokio::process::{Child, Command};

/// Has the kernel stop the child when this program dies, even by SIGKILL.
///
/// Linux ties this to the *thread* that starts the child. Here that is a worker
/// of the runtime, which lives as long as the program does, unless somebody
/// uses `block_in_place`.
pub fn end_with_us(command: &mut Command) -> &mut Command {
    #[cfg(target_os = "linux")]
    // SAFETY: prctl() is a plain system call and safe between fork and exec.
    unsafe {
        command.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    command
}

/// Asks the process to stop, and kills it if it has not within `grace`.
/// Always reaps it.
pub async fn terminate(child: &mut Child, grace: Duration) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // SAFETY: kill() takes plain integers. The child is not reaped yet
        // (id() would be None), so the pid still names it.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        if tokio::time::timeout(grace, child.wait()).await.is_ok() {
            return;
        }
    }
    #[cfg(not(unix))]
    let _ = grace;
    let _ = child.kill().await;
}
