use std::sync::Arc;

use anyhow::Result;
use flaresolverr::{
    browser::factory::Browsers,
    buildinfo::VERSION,
    cli::{self, Action},
    config::Config,
    logging, server,
};
use tokio_util::sync::CancellationToken;

fn main() -> Result<()> {
    let (mut config, warnings) = Config::load();
    for warning in warnings {
        eprintln!("config warning: {warning}");
    }
    match cli::apply(&mut config, std::env::args().skip(1)) {
        Ok(Action::Run) => {}
        Ok(Action::Help) => {
            print!("{}", cli::USAGE);
            return Ok(());
        }
        Ok(Action::Version) => {
            println!("flaresolverr {VERSION}");
            return Ok(());
        }
        Err(err) => {
            eprint!("{err:#}\n{}", cli::USAGE);
            std::process::exit(2);
        }
    }
    logging::install(config.log_level);
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run(config))
}

async fn run(config: Config) -> Result<()> {
    let listener = server::bind(&config.host, config.port).await?;
    eprintln!(
        "flaresolverr {VERSION} listening on {}",
        listener.local_addr()?
    );

    // The first signal asks for an orderly stop, the second one for a quick one.
    let (stop, hurry) = (CancellationToken::new(), CancellationToken::new());
    let mut signals = Signals::new()?;
    tokio::spawn({
        let (stop, hurry) = (stop.clone(), hurry.clone());
        async move {
            signals.next().await;
            stop.cancel();
            signals.next().await;
            hurry.cancel();
        }
    });
    // After a crash, what is left of the last run.
    tokio::task::spawn_blocking(flaresolverr::browser::transient::sweep_once);
    let server = server::Server::new(config, Arc::new(Browsers::default()));
    server.run(listener, stop, hurry).await;
    Ok(())
}

/// SIGINT and SIGTERM, or Ctrl-C where there are none.
struct Signals {
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
}

impl Signals {
    #[cfg(unix)]
    fn new() -> Result<Signals> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Signals {
            terminate: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
        })
    }

    #[cfg(unix)]
    async fn next(&mut self) {
        tokio::select! {
            _ = self.terminate.recv() => {}
            _ = self.interrupt.recv() => {}
        }
    }

    #[cfg(not(unix))]
    fn new() -> Result<Signals> {
        Ok(Signals {})
    }

    #[cfg(not(unix))]
    async fn next(&mut self) {
        let _ = tokio::signal::ctrl_c().await;
    }
}
