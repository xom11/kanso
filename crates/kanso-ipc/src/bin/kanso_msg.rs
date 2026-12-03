#![forbid(unsafe_code)]

use std::process::ExitCode;

fn main() -> ExitCode {
    let args = kanso_ipc::MsgArgs::parse_standalone();
    kanso_ipc::run_msg(args)
}
