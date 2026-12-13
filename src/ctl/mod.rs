//! CLI commands that talk to the hub (status, services, events --follow, logs, apply, secret, ...).
//! Every command has `--json`.

pub fn main(cmd: &str, _p: &mut lexopt::Parser) -> Result<i32, lexopt::Error> {
    Err(format!("unknown command {cmd:?}; try `service-manager help`").into())
}
