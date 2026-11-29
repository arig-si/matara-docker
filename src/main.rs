//! matara-docker: runs a Matara Floor's Stations as Docker containers on one machine.

mod config;
mod decide;
mod docker;
mod matara;
mod model;
mod ports;
#[cfg(test)]
mod scenarios;
mod setup;
mod spec;
mod store;
mod supervisor;

use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(
            EnvFilter::try_from_env("MATARA_DOCKER_LOG").unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    let config = match config::Config::from_env() {
        Ok(c) => c,
        Err(errors) => {
            for e in errors {
                eprintln!("{e}");
            }
            std::process::exit(2);
        }
    };
    let fail = |what: &str, e: String| -> ! {
        tracing::error!(error = %e, "{what}");
        std::process::exit(1)
    };
    let matara = matara::Http::new(&config.matara_url).unwrap_or_else(|e| fail("http client", e));
    let docker = docker::Engine::connect(&config.instance, config.compose_project.clone())
        .unwrap_or_else(|e| fail("cannot reach Docker", e));
    let store = store::Files::open(&config.state_dir).unwrap_or_else(|e| fail("state dir", e));
    tracing::info!(
        matara = %config.matara_url,
        instance = %config.instance,
        network = %config.network,
        runner_image = %config.runner_image,
        floor_services_image = %config.floor_services_image,
        "matara-docker starting"
    );
    let poll = config.poll;
    let mut s = supervisor::Supervisor::new(config, matara, docker, ports::SystemClock, store);
    let mut tick = tokio::time::interval(poll);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => s.pass().await,
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    tracing::info!("stopping; the containers keep running and are adopted on the next start");
}
