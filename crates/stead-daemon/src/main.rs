//! `steady`, Stead's headless daemon. It owns Threads, Terminals, Projects, workflows and settings.

use std::io::{self, Write};
use std::process::ExitCode;

use stead_daemon::mcp;
use stead_daemon::paths::Paths;
use stead_daemon::start::Started;
use stead_daemon::stop::StopOutcome;
use stead_daemon::upgrade::descriptors::Inherited;
use stead_daemon::{build, diagnostics, hold, serve, service, settings, start, stop};

const USAGE: &str = "usage: steady <serve | start | stop [--all] | service <install | uninstall | status> | doctor | hold | mcp | config schema | --build | --version>

  serve        run Steady in the foreground
  start        start a detached Steady, and wait until its socket accepts
  stop [--all] stop Steady cleanly (leaving holders running; with --all, stop all holders too)
  service install | uninstall | status
               manage Steady's systemd user unit (Linux) or launchd user agent (macOS)
  doctor       report what is wrong with the running Steady, and what it runs on
  hold         start a detached holder process for one child
  mcp          run the stdio MCP shim over this process's holder link relay
  config schema
               print the JSON Schema of steady.toml
  --build      print this build's identity as JSON
  --version    print the version

`steady serve` exits with 75 when another Steady is already running.";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("hold") {
        return run_hold(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("mcp") {
        return run_mcp(&args[1..]);
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["--version"] => {
            println!("steady {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        ["--build"] => {
            println!("{}", build::line());
            ExitCode::SUCCESS
        }
        ["config", "schema"] => run_config_schema(),
        ["serve"] => run_serve(),
        ["start"] => run_start(),
        ["stop"] => run_stop(false),
        ["stop", "--all"] => run_stop(true),
        ["service", "install"] => run_service_install(),
        ["service", "uninstall"] => run_service_uninstall(),
        ["service", "status"] => run_service_status(),
        ["doctor"] => run_doctor(),
        ["--help" | "-h"] => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn run_hold(args: &[String]) -> ExitCode {
    if matches!(args, [flag] if flag == "--help" || flag == "-h") {
        println!("{}", hold::USAGE);
        return ExitCode::SUCCESS;
    }
    // SAFETY: `main` has not spawned any threads before dispatching `steady hold`.
    match unsafe { hold::run(args) } {
        Ok(started) => {
            if let Some(warning) = &started.warning {
                let _ = writeln!(io::stderr(), "steady hold: warning: {warning}");
            }
            match serde_json::to_string(&started) {
                Ok(line) => {
                    println!("{line}");
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("steady hold: cannot format startup metadata: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        Err(error) => {
            eprintln!("steady hold: {error}");
            ExitCode::from(error.exit_code())
        }
    }
}

fn run_mcp(args: &[String]) -> ExitCode {
    if matches!(args, [flag] if flag == "--help" || flag == "-h") {
        println!("{}", mcp::shim::USAGE);
        return ExitCode::SUCCESS;
    }
    if !args.is_empty() {
        eprintln!("{}", mcp::shim::USAGE);
        return ExitCode::from(2);
    }
    match mcp::shim::run_from_env() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("steady mcp: {error}");
            ExitCode::FAILURE
        }
    }
}

fn paths() -> Result<Paths, ExitCode> {
    Paths::from_env().map_err(|error| {
        eprintln!("steady: cannot find Steady's directories: {error}");
        ExitCode::FAILURE
    })
}

fn run_config_schema() -> ExitCode {
    // It is long enough that a reader such as `head` may close the pipe first.
    match writeln!(io::stdout(), "{:#}", settings::registry().schema()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("steady: cannot print the schema: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run_serve() -> ExitCode {
    // SAFETY: `main` has neither started a thread nor opened anything before this.
    let inherited = unsafe { Inherited::take() };
    let paths = match paths() {
        Ok(paths) => paths,
        Err(code) => return code,
    };
    match serve::serve(&paths, inherited) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("steady: {error}");
            ExitCode::from(error.exit_code())
        }
    }
}

fn run_doctor() -> ExitCode {
    let paths = match paths() {
        Ok(paths) => paths,
        Err(code) => return code,
    };
    let report = match diagnostics::cli::report(&paths) {
        Ok(report) => report,
        Err(error) => {
            eprintln!("steady: {error}");
            return ExitCode::FAILURE;
        }
    };
    match write!(io::stdout(), "{}", diagnostics::cli::render(&report)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("steady: cannot print the report: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run_start() -> ExitCode {
    let paths = match paths() {
        Ok(paths) => paths,
        Err(code) => return code,
    };
    let steady = match service::resolve_invoked_binary() {
        Ok(steady) => steady,
        Err(error) => {
            eprintln!("steady: cannot find this binary: {error}");
            return ExitCode::FAILURE;
        }
    };
    match start::start(&paths, &steady) {
        Ok(Started::Started) => ExitCode::SUCCESS,
        Ok(Started::AlreadyRunning) => {
            eprintln!("steady: already running");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("steady: cannot start Steady: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run_service_install() -> ExitCode {
    let paths = match paths() {
        Ok(paths) => paths,
        Err(code) => return code,
    };
    let steady = match service::resolve_invoked_binary() {
        Ok(steady) => steady,
        Err(error) => {
            eprintln!("steady: cannot find this binary: {error}");
            return ExitCode::FAILURE;
        }
    };
    match service::install(&paths, &steady) {
        Ok(report) => {
            println!("installed {}", report.unit_path.display());
            for warning in &report.warnings {
                eprintln!("WARNING: {warning}");
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("steady: cannot install service: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run_service_uninstall() -> ExitCode {
    let paths = match paths() {
        Ok(paths) => paths,
        Err(code) => return code,
    };
    match service::uninstall(&paths) {
        Ok(report) => {
            if report.removed {
                println!("removed {}", report.unit_path.display());
            } else {
                println!("service was not installed ({})", report.unit_path.display());
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("steady: cannot uninstall service: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run_service_status() -> ExitCode {
    let paths = match paths() {
        Ok(paths) => paths,
        Err(code) => return code,
    };
    match service::status(&paths) {
        Ok(status) => {
            let _ = write!(io::stdout(), "{}", status.render());
            if status.has_missing_binary() {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(error) => {
            eprintln!("steady: cannot check service status: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run_stop(all: bool) -> ExitCode {
    let paths = match paths() {
        Ok(paths) => paths,
        Err(code) => return code,
    };
    match stop::stop(&paths, all) {
        Ok(StopOutcome::Stopped) => ExitCode::SUCCESS,
        Ok(StopOutcome::NotRunning) => {
            eprintln!("steady: Steady isn't running");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("steady: cannot stop Steady: {error}");
            ExitCode::FAILURE
        }
    }
}
