//! A virtual display for browsers that need a window on a machine without one.

use std::{process::Stdio, time::Duration};

use anyhow::{Context, Result, bail};
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
};

const START_TIMEOUT: Duration = Duration::from_secs(10);
const STOP_GRACE: Duration = Duration::from_secs(2);

pub struct Xvfb {
    child: Child,
    /// For the browser's `DISPLAY`, like `:99`.
    pub display: String,
}

impl Xvfb {
    /// Starts Xvfb on a display it picks itself. It reports the number on its
    /// standard output and closes it.
    pub async fn start() -> Result<Xvfb> {
        let mut command = Command::new("Xvfb");
        command
            .args(["-displayfd", "1", "-screen", "0", "1920x1080x24"])
            .args(["-nolisten", "tcp"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = crate::process::end_with_us(&mut command)
            .spawn()
            .context("start Xvfb")?;

        let mut stdout = child.stdout.take().expect("stdout is piped");
        let mut number = String::new();
        let read = tokio::time::timeout(START_TIMEOUT, stdout.read_to_string(&mut number)).await;
        let number = number.trim();
        if matches!(read, Ok(Ok(_))) && number.parse::<u32>().is_ok() {
            // Xvfb keeps warning about key symbols; nobody reads that, and a
            // full pipe would block it.
            if let Some(mut stderr) = child.stderr.take() {
                tokio::spawn(async move {
                    let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
                });
            }
            return Ok(Xvfb {
                display: format!(":{number}"),
                child,
            });
        }

        let _ = child.start_kill();
        let mut stderr = String::new();
        if let Some(pipe) = child.stderr.as_mut() {
            let _ = pipe.read_to_string(&mut stderr).await;
        }
        let _ = child.wait().await;
        let reason = match read {
            Err(_) => "timed out waiting for the display number",
            Ok(_) => "it did not report a display number",
        };
        bail!("start Xvfb: {reason} | xvfb stderr: {}", stderr.trim())
    }

    /// Lets Xvfb remove its lock file and socket.
    pub async fn stop(mut self) {
        crate::process::terminate(&mut self.child, STOP_GRACE).await;
    }
}
