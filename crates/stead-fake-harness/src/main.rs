//! A scriptable fake harness for Steady's tests. It is never shipped.

use std::collections::BTreeMap;
use std::io;
use std::process::ExitCode;

use stead_fake_harness::{CliOptions, ConfigError, Scenario, WireProtocol, run};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cli = match CliOptions::parse(&args) {
        Ok(cli) => cli,
        Err(err) => {
            eprintln!("stead-fake-harness: {err}");
            return ExitCode::from(2);
        }
    };

    let env: BTreeMap<String, String> = std::env::vars().collect();
    if cli.show_version {
        let scenario = cli.load_scenario(&env).ok();
        if let Some(path) = cli.resolve_launch_log(scenario.as_ref(), &env) {
            let _ = stead_fake_harness::record_launch(&path, &cli);
        }
        if let Some(scenario) = scenario {
            match scenario.wire {
                WireProtocol::Claude => println!("{} (Claude Code)", scenario.claude_code_version),
                WireProtocol::Pi => println!("{}", scenario.pi.version),
                WireProtocol::AcpV1 | WireProtocol::AcpV2 => {
                    println!("{} {}", scenario.acp.name, scenario.acp.version);
                }
                _ => println!("stead-fake-harness {}", env!("CARGO_PKG_VERSION")),
            }
        } else {
            println!("stead-fake-harness {}", env!("CARGO_PKG_VERSION"));
        }
        return ExitCode::SUCCESS;
    }

    let scenario = match cli.load_scenario(&env) {
        Ok(scenario) => scenario,
        Err(ConfigError::MissingScenario) if cli.sign_in => Scenario::sign_in(),
        Err(err) => {
            eprintln!("stead-fake-harness: {err}");
            return ExitCode::from(2);
        }
    };

    match run(
        &cli,
        &scenario,
        &env,
        io::stdin(),
        io::stdout(),
        io::stderr(),
    ) {
        Ok(code) => exit_code_from_i32(code),
        Err(err) => {
            eprintln!("stead-fake-harness: {err}");
            ExitCode::from(1)
        }
    }
}

fn exit_code_from_i32(code: i32) -> ExitCode {
    if code == 0 {
        ExitCode::SUCCESS
    } else if let Ok(byte) = u8::try_from(code) {
        ExitCode::from(byte)
    } else {
        std::process::exit(code);
    }
}
