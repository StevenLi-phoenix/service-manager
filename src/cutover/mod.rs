//! `service-manager import-ams` and `service-manager cutover-from-ams` (macOS, mini).

pub fn main(cmd: &str, _p: &mut lexopt::Parser) -> Result<i32, lexopt::Error> {
    Err(format!("{cmd}: not implemented yet").into())
}
