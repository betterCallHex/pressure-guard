mod agent;
mod app_code;
mod cli;
mod config;
mod disk;
mod enforcer;
mod events;
mod housekeeping;
mod journal;
mod newcomers;
mod policy;
mod query;
mod review;
mod system;
mod turns;
mod user_wait;
mod watchdog;

use agent::Agent;
use app_code::AppCodeWatch;
use config::Config;
use enforcer::Enforcer;
use housekeeping::Housekeeper;
use journal::log;
use serde_json::json;
use objc2_foundation::NSRunLoop;
use std::cell::RefCell;
use std::process::ExitCode;
use std::rc::Rc;
use std::time::Duration;
use system::Probe;
use turns::Turns;
use user_wait::LatenessProbe;
use watchdog::Watchdog;

fn main() -> ExitCode {
    let mut arguments = std::env::args();
    let invoked_as = arguments
        .next()
        .and_then(|program| Some(std::path::Path::new(&program).file_name()?.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "pressure-guard".to_string());
    let named = |text: &str| text.replace("pressure-guard", &invoked_as);
    let arguments: Vec<String> = arguments.collect();
    match arguments.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] if started_by_launchd() => run(false),
        [] => {
            println!("{}", named(cli::HELP));
            ExitCode::SUCCESS
        }
        ["run"] => run(false),
        ["--dry-run"] => run(true),
        ["--version" | "-V"] => {
            println!("pressure-guard {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        ["--help" | "-h" | "help"] => {
            println!("{}", named(cli::HELP));
            ExitCode::SUCCESS
        }
        ["status"] => {
            println!("{}", cli::status(&Config::load().unwrap_or_default()));
            ExitCode::SUCCESS
        }
        ["agents"] => {
            println!("{}", cli::agents(&Config::load().unwrap_or_default()));
            ExitCode::SUCCESS
        }
        ["log", query @ ..] => match cli::LogQuery::parse(query, jiff::Timestamp::now()).and_then(|query| cli::log(&query)) {
            Ok(absences) => {
                for absence in absences {
                    eprintln!("{}", named(&absence));
                }
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("{}", named(&error));
                ExitCode::FAILURE
            }
        },
        ["summary", query @ ..] => {
            let query = cli::LogQuery::parse_window("summary", query, jiff::Timestamp::now());
            print_report(query.and_then(|query| cli::summary(&query)), named)
        }
        ["replay", query @ ..] => {
            let query = cli::LogQuery::parse_window("replay", query, jiff::Timestamp::now());
            let replayed = Config::load().and_then(|config| cli::replay(&query?, &config));
            print_report(replayed, named)
        }
        ["watchdog"] => watchdog::run(),
        unknown => {
            eprintln!("{}", named(&cli::unknown_command(unknown)));
            ExitCode::FAILURE
        }
    }
}

fn print_report(report: Result<String, String>, named: impl Fn(&str) -> String) -> ExitCode {
    match report {
        Ok(report) => {
            println!("{report}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{}", named(&error));
            ExitCode::FAILURE
        }
    }
}

fn started_by_launchd() -> bool {
    unsafe { libc::getppid() == 1 }
}

fn run(dry_run: bool) -> ExitCode {
    let config = match Config::load() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("invalid config {error}");
            return ExitCode::FAILURE;
        }
    };
    log(
        "started",
        &format!("started{}, config {}", if dry_run { " in dry run" } else { "" }, Config::path().display()),
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "pid": std::process::id(),
            "dry_run": dry_run,
            "config_path": Config::path(),
            "config": config,
        }),
    );
    if dry_run {
        journal::mark_dry_run();
    }
    disk::write_on_its_own_thread();
    let _heartbeat = (!dry_run).then(|| {
        let watchdog = RefCell::new(Watchdog::spawn());
        events::every(watchdog::BEAT_INTERVAL, move || watchdog.borrow_mut().beat())
    });
    let agent = Agent::new(
        config,
        Probe::new(),
        LatenessProbe::start(),
        AppCodeWatch::start(),
        Enforcer::new(dry_run),
        Housekeeper::new(dry_run),
        Turns::new(dry_run),
    );
    let agent = Rc::new(RefCell::new(agent));
    let _subscriptions = events::subscribe(&agent);
    let _watch = events::every(agent::WATCH_INTERVAL, {
        let agent = Rc::clone(&agent);
        move || agent.borrow_mut().watch()
    });
    agent.borrow_mut().start();
    NSRunLoop::mainRunLoop().run();
    eprintln!("event loop ended unexpectedly");
    agent.borrow_mut().shut_down("the event loop ended");
    ExitCode::FAILURE
}

pub fn friendly_duration(duration: Duration) -> String {
    let whole_seconds = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
    format!("{:#}", jiff::SignedDuration::from_secs(whole_seconds))
}
