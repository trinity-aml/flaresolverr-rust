use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use tokio::{
    process::{Child, Command},
    time::Instant,
};

use super::session::Session;

const READY_TIMEOUT: Duration = Duration::from_secs(15);
const PROBE_TIMEOUT: Duration = Duration::from_secs(1);
const POLL_FIRST: Duration = Duration::from_millis(50);
const POLL_MAX: Duration = Duration::from_millis(500);

/// How long a driver that has not confirmed the end of its session may keep
/// working on it. Stopping it earlier would orphan the browser.
const SESSION_GRACE: Duration = Duration::from_secs(3);
const STOP_GRACE: Duration = Duration::from_secs(2);

const LOG_TAIL_BYTES: u64 = 64 * 1024;
const LOG_TAIL_LINES: usize = 12;

pub struct DriverSpec {
    /// `chromedriver` or `geckodriver`, for messages.
    pub name: &'static str,
    pub path: PathBuf,
    pub args: Vec<String>,
    pub envs: Vec<(String, String)>,
    /// Where the driver's log ends up. chromedriver writes it itself (pass the
    /// path in `args`); geckodriver needs `redirect_output`.
    pub log_path: Option<PathBuf>,
    pub redirect_output: bool,
}

/// A driver process.
pub struct Driver {
    name: &'static str,
    log_path: Option<PathBuf>,
    child: Child,
}

impl Driver {
    /// Starts the process. Follow with [`Driver::wait_ready`]; keeping the two
    /// apart lets the caller own the process before the first `await`.
    pub fn spawn(spec: &DriverSpec) -> Result<Driver> {
        let mut command = Command::new(&spec.path);
        command
            .args(&spec.args)
            .envs(spec.envs.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // Only for a panic: `stop` is the regular way.
            .kill_on_drop(true);
        if let (Some(path), true) = (&spec.log_path, spec.redirect_output) {
            let log = File::create(path).with_context(|| format!("create {} log", spec.name))?;
            command.stdout(log.try_clone()?).stderr(log);
        }
        let child = crate::process::end_with_us(&mut command)
            .spawn()
            .with_context(|| format!("start {} {}", spec.name, spec.path.display()))?;
        Ok(Driver {
            name: spec.name,
            log_path: spec.log_path.clone(),
            child,
        })
    }

    /// Waits until the driver answers `/status`.
    pub async fn wait_ready(&mut self, session: &Session) -> Result<()> {
        let deadline = Instant::now() + READY_TIMEOUT;
        let mut poll = POLL_FIRST;
        loop {
            if let Some(status) = self.child.try_wait()? {
                bail!("{} exited at startup: {status}", self.name);
            }
            let probe = tokio::time::timeout(PROBE_TIMEOUT, session.status()).await;
            if matches!(probe, Ok(Ok(()))) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!("{} did not become ready in {READY_TIMEOUT:?}", self.name);
            }
            tokio::time::sleep(poll).await;
            poll = (poll * 2).min(POLL_MAX);
        }
    }

    /// Stops the process and reaps it.
    ///
    /// `session_ended` says that the driver confirmed the end of its session,
    /// so its browser is gone. A driver does not exit by itself then, and
    /// waiting for it would add three seconds to every request.
    pub async fn stop(mut self, session_ended: bool) {
        if !session_ended
            && tokio::time::timeout(SESSION_GRACE, self.child.wait())
                .await
                .is_ok()
        {
            return;
        }
        crate::process::terminate(&mut self.child, STOP_GRACE).await;
    }

    /// The last lines of the driver's log, for an error message. Empty unless
    /// debug logging is on.
    pub fn log_tail(&self) -> String {
        self.log_path.as_deref().map(log_tail).unwrap_or_default()
    }
}

fn log_tail(path: &Path) -> String {
    let read = || -> std::io::Result<Vec<u8>> {
        let mut file = fs::File::open(path)?;
        let start = file.metadata()?.len().saturating_sub(LOG_TAIL_BYTES);
        file.seek(SeekFrom::Start(start))?;
        let mut data = Vec::new();
        file.read_to_end(&mut data)?;
        if start > 0
            && let Some(end) = data.iter().position(|b| *b == b'\n')
        {
            // The first line is cut in the middle.
            data.drain(..=end);
        }
        Ok(data)
    };
    let data = read().unwrap_or_default();
    let text = String::from_utf8_lossy(&data);
    let lines: Vec<&str> = text.trim().lines().collect();
    lines[lines.len().saturating_sub(LOG_TAIL_LINES)..].join(" | ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_tail_is_the_last_whole_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("driver.log");
        assert_eq!(log_tail(&path), "");

        fs::write(&path, "one\ntwo\n").unwrap();
        assert_eq!(log_tail(&path), "one | two");

        let long: String = (0..20_000).map(|i| format!("line {i}\n")).collect();
        fs::write(&path, long).unwrap();
        let tail = log_tail(&path);
        assert_eq!(tail.split(" | ").count(), 12);
        assert!(tail.starts_with("line 19988 | ") && tail.ends_with("line 19999"));

        fs::write(&path, "x".repeat(70_000) + "\nlast").unwrap();
        assert_eq!(log_tail(&path), "last");
    }

    #[cfg(unix)]
    fn shell(script: &str) -> DriverSpec {
        DriverSpec {
            name: "testdriver",
            path: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            envs: Vec::new(),
            log_path: None,
            redirect_output: false,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_driver_that_dies_at_startup_is_reported_at_once() {
        let mut driver = Driver::spawn(&shell("exit 3")).unwrap();
        let session = Session::new("testdriver", 1).unwrap();
        let started = Instant::now();
        let err = driver.wait_ready(&session).await.unwrap_err();
        assert!(err.to_string().contains("exit status: 3"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stopping_waits_only_for_an_unfinished_session() {
        let started = Instant::now();
        Driver::spawn(&shell("exec sleep 60"))
            .unwrap()
            .stop(true)
            .await;
        assert!(started.elapsed() < Duration::from_secs(1));

        // A driver that is still busy gets its chance to finish.
        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("done");
        let script = format!("sleep 0.3; touch {}", mark.display());
        Driver::spawn(&shell(&script)).unwrap().stop(false).await;
        assert!(mark.exists());
    }
}
