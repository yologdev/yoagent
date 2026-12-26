//! Run the conformance suite against a plugin:
//!
//! ```bash
//! cargo run --example conformance -- node conformance/plugins/conformance.mjs
//! cargo run --example conformance -- --lacks concurrent python3 my_plugin.py
//! ```

use std::process::ExitCode;

use yoagent_plugins::conformance;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut lacks = Vec::new();
    while args.first().map(String::as_str) == Some("--lacks") && args.len() >= 2 {
        lacks.push(args.remove(1));
        args.remove(0);
    }
    let Some((program, rest)) = args.split_first() else {
        eprintln!("usage: conformance [--lacks <requirement>]... <program> [args...]");
        return ExitCode::from(2);
    };
    let lacks: Vec<&str> = lacks.iter().map(String::as_str).collect();
    let report = conformance::run(conformance::CASES, &lacks, || {
        let mut command = tokio::process::Command::new(program);
        command.args(rest);
        command
    })
    .await;
    match report {
        Ok(report) => {
            println!("{report}");
            if report.passed() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::from(2)
        }
    }
}
