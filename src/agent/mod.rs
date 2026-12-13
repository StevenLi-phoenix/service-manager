//! `service-manager agent`: per-node collector, runtime adapter and source runner.
//! Owner: agent-core (launchd runtime, spool, push loop, commands) and agent-sources (sources/).

pub mod dev;
pub mod sources;

pub fn main(_p: &mut lexopt::Parser) -> Result<i32, lexopt::Error> {
    Err("agent: not implemented yet".into())
}
