//! service-manager: one binary, several modes (agent, hub, launch, CLI).

mod util;

mod agent;
mod api;
mod cli;
mod collect;
mod hub;
mod launch;
mod paths;
mod procutil;
mod runtime;
mod store;

fn main() {
    util::init_logging();
    std::process::exit(cli::run());
}
