use crate::config::Config;
use crate::journal::{self, head};
use crate::system;
use jiff::{SignedDuration, Timestamp};
use serde_json::Value;
use std::path::PathBuf;

pub const HELP: &str = "\
usage: pressure-guard <command>

  run            run the guard; launchd runs it with no command, a shell gets this help
  --dry-run      run the guard, logging what it would do without doing it
  status         whether the daemon runs, its latest reading, and what it slows or holds now
  agents         the processes counted as agent work right now, heaviest first
  log            lines of the JSON log, oldest first, from both files of a rollover
      --since T    from T on: 30s, 10m, 2h, 1d ago, or a local time such as 2026-12-15T14:05
      --until T    before T, in the same forms
      --event E    only these events, comma-separated, such as sample or turns_started,turns_ended
      --file F     read F instead of the installed guard's log
      --brief      one short line per entry: a sample's signals, another event's message
      --follow     keep printing new lines as the guard writes them, across rollovers
  summary        a window's review in seven lines: memory, turns, heat, user wait, the guard's own cost
                 takes --since, --until and --file as log does; the whole log without them
  --version, -V  print the version
  --help, help   print this help

Installed under two names: pgd is the short one.
Fields and recipes for the JSON log: docs/agents/logs.md";

const COMMANDS: [&str; 9] = ["run", "--dry-run", "status", "agents", "log", "summary", "--version", "--help", "help"];
const LOG_FLAGS: [&str; 6] = ["--since", "--until", "--event", "--file", "--brief", "--follow"];

pub fn unknown_command(arguments: &[&str]) -> String {
    let first = arguments.first().copied().unwrap_or_default();
    if COMMANDS.contains(&first) {
        return format!("pressure-guard {first} takes no arguments here, so {:?} is not understood.\n{SEE_HELP}", arguments[1..].join(" "));
    }
    let rest: String = arguments[1..].iter().map(|word| format!(" {word}")).collect();
    let candidates: Vec<(&str, String)> = COMMANDS.iter().map(|command| (*command, format!("{command}{rest}"))).collect();
    unknown(first, first, &candidates)
}

const SEE_HELP: &str = "Run `pressure-guard --help` for every command and flag.";

fn unknown(shown: &str, word: &str, candidates: &[(&str, String)]) -> String {
    let bare = |text: &str| text.trim_start_matches('-').to_lowercase();
    let closest = candidates
        .iter()
        .map(|(name, suggestion)| (distance(&bare(word), &bare(name)), suggestion))
        .min_by_key(|(distance, _)| *distance)
        .filter(|(distance, _)| *distance <= 2);
    let suggestion = closest.map_or_else(String::new, |(_, candidate)| format!(" Did you mean `pressure-guard {candidate}`?"));
    format!("pressure-guard: `{shown}` is not a command or flag.{suggestion}\n{SEE_HELP}")
}

fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, a) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, b) in b.iter().enumerate() {
            let substituted = diagonal + usize::from(a != *b);
            diagonal = row[j + 1];
            row[j + 1] = substituted.min(row[j] + 1).min(diagonal + 1);
        }
    }
    row[b.len()]
}

#[derive(Debug, Default, PartialEq)]
pub struct LogQuery {
    since: Option<String>,
    until: Option<String>,
    events: Vec<String>,
    file: Option<PathBuf>,
    brief: bool,
    follow: bool,
}

impl LogQuery {
    pub fn parse_summary(arguments: &[&str], now: Timestamp) -> Result<LogQuery, String> {
        let query = LogQuery::parse(arguments, now)?;
        if query.brief || query.follow || !query.events.is_empty() {
            return Err(format!("summary takes --since, --until and --file only.\n{SEE_HELP}"));
        }
        Ok(query)
    }

    pub fn parse(arguments: &[&str], now: Timestamp) -> Result<LogQuery, String> {
        let mut query = LogQuery::default();
        let mut arguments = arguments.iter();
        while let Some(flag) = arguments.next() {
            let mut value = || arguments.next().copied().ok_or(format!("{flag} needs a value"));
            match *flag {
                "--since" => query.since = Some(bound(value()?, now)?),
                "--until" => query.until = Some(bound(value()?, now)?),
                "--event" => query.events.extend(value()?.split(',').map(String::from)),
                "--file" => query.file = Some(PathBuf::from(value()?)),
                "--brief" => query.brief = true,
                "--follow" => query.follow = true,
                other => {
                    let candidates: Vec<(&str, String)> = LOG_FLAGS.iter().map(|flag| (*flag, format!("log {flag}"))).collect();
                    return Err(unknown(&format!("log {other}"), other, &candidates));
                }
            }
        }
        Ok(query)
    }

    fn journal(&self) -> Result<PathBuf, String> {
        let journal = self.file.clone().or_else(journal::installed_journal).ok_or(NO_JOURNAL)?;
        if journal.exists() { Ok(journal) } else { Err(format!("{} does not exist", journal.display())) }
    }

    fn keeps(&self, line: &str) -> bool {
        let Some(entry) = head(line) else {
            return false;
        };
        self.since.as_deref().is_none_or(|since| entry.time >= since)
            && self.until.as_deref().is_none_or(|until| entry.time < until)
            && (self.events.is_empty() || self.events.iter().any(|event| event == entry.event))
    }
}

fn bound(text: &str, now: Timestamp) -> Result<String, String> {
    if let Some(ago) = relative(text) {
        let then = now - ago;
        return Ok(then.to_zoned_datetime(jiff::tz::TimeZone::system()).strftime("%Y-%m-%dT%H:%M:%S").to_string());
    }
    let local = text.replacen(' ', "T", 1);
    let shape = local.bytes().take(10).map(|byte| if byte.is_ascii_digit() { b'0' } else { byte });
    if shape.eq(*b"0000-00-00") {
        Ok(local)
    } else {
        Err(format!("{text} is neither a span like 10m nor a local time like 2026-12-15T14:05"))
    }
}

fn relative(text: &str) -> Option<SignedDuration> {
    let unit = match text.chars().last()? {
        's' => 1,
        'm' => 60,
        'h' => 3600,
        'd' => 86400,
        _ => return None,
    };
    let count: i64 = text[..text.len() - 1].parse().ok()?;
    Some(SignedDuration::from_secs(count.checked_mul(unit)?))
}

pub fn log(query: &LogQuery) -> Result<(), String> {
    use std::io::Write;
    let journal = query.journal()?;
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let emit = |line: &str| {
        if !query.keeps(line) {
            return true;
        }
        let shown = if query.brief { crate::review::brief(line) } else { Some(line.to_string()) };
        let written = shown.is_none_or(|shown| writeln!(out, "{shown}").is_ok());
        written && (!query.follow || out.flush().is_ok())
    };
    journal::stream(&journal, query.follow, emit).map_err(|error| format!("{}: {error}", journal.display()))
}

pub fn summary(query: &LogQuery) -> Result<String, String> {
    let journal = query.journal()?;
    let mut summary = crate::review::Summary::default();
    for line in journal::lines(&journal).filter(|line| query.keeps(line)) {
        summary.add(&line);
    }
    Ok(summary.report())
}

const NO_JOURNAL: &str =
    "no JSON log in /opt/homebrew/var/log or ~/Library/Logs; is pressure-guard installed? Pass --file to read another";

#[derive(Debug, Default)]
struct Latest {
    started: Option<Value>,
    stopped: Option<Value>,
    sample: Option<String>,
}

fn latest(lines: impl Iterator<Item = String>) -> Latest {
    let mut found = Latest::default();
    for line in lines {
        let Some(entry) = head(&line) else {
            continue;
        };
        if entry.dry_run {
            continue;
        }
        match entry.event {
            "started" => {
                found.started = serde_json::from_str(&line).ok();
                found.stopped = None;
            }
            "stopped" => found.stopped = serde_json::from_str(&line).ok(),
            "sample" => found.sample = Some(line),
            _ => {}
        }
    }
    found
}

fn describe_daemon(latest: &Latest, running_from: impl Fn(u32) -> Option<String>, now: Timestamp) -> String {
    let field = |event: &Value, name: &str| event[name].as_str().map(String::from).unwrap_or_default();
    match (&latest.started, &latest.stopped) {
        (None, _) => "No start of the daemon in its log: it is not running, or its start rolled out of the log.".to_string(),
        (Some(started), Some(stopped)) => format!(
            "pressure-guard {} stopped at {} ({}).",
            field(started, "version"),
            local_time(&field(stopped, "time")),
            field(stopped, "cause")
        ),
        (Some(started), None) => {
            let pid = started["pid"].as_u64().unwrap_or_default() as u32;
            let version = field(started, "version");
            let since = local_time(&field(started, "time"));
            let Some(binary) = running_from(pid) else {
                return format!(
                    "pressure-guard {version} started at {since} as pid {pid} and is gone with no clean stop: it crashed or was killed."
                );
            };
            let mut line = format!("pressure-guard {version} runs as pid {pid} from {binary}, since {since}.");
            let own = env!("CARGO_PKG_VERSION");
            if version != own {
                line.push_str(&format!(" This binary is {own}: restart the daemon to run it."));
            }
            if let Some(reading) = latest.sample.as_deref().and_then(|line| describe_sample(line, now)) {
                line.push('\n');
                line.push_str(&reading);
            }
            line
        }
    }
}

fn describe_sample(line: &str, now: Timestamp) -> Option<String> {
    let sample: Value = serde_json::from_str(line).ok()?;
    let taken: Timestamp = sample["time"].as_str()?.parse().ok()?;
    let ago = crate::friendly_duration((now - taken).unsigned_abs());
    let memory = &sample["memory"];
    let work = &sample["agent_work"];
    let count = |value: &Value| value.as_array().map_or(0, Vec::len);
    Some(format!(
        "Latest scan {ago} ago: memory {}% free ({}), {} MB swap, thermal {}, {} GB disk free; {} agent processes, {} in the background, {} waiting their turn.",
        memory["free_percent"],
        memory["pressure"].as_str().unwrap_or("unknown"),
        memory["swap_used_mb"],
        sample["thermal"].as_str().unwrap_or("unknown"),
        sample["disk_free_gb"],
        work["processes"],
        work["in_background"],
        count(&work["waiting_their_turn"]),
    ))
}

fn local_time(rfc3339: &str) -> String {
    rfc3339.get(..19).map_or_else(|| rfc3339.to_string(), |time| time.replacen('T', " ", 1))
}

pub fn status(config: &Config) -> String {
    let mut report = Vec::new();
    match journal::installed_journal() {
        Some(journal) => {
            let running_from = |pid: u32| {
                let binary = system::process_path(pid);
                let ours = system::is_alive(pid) && binary.file_name().is_some_and(|name| name == "pressure-guard");
                ours.then(|| binary.display().to_string())
            };
            report.push(describe_daemon(&latest(journal::lines(&journal)), running_from, Timestamp::now()));
            report.push(format!("Logs: {} and {}", journal.with_extension("log").display(), journal.display()));
        }
        None => report.push(NO_JOURNAL.to_string()),
    }
    let config_path = Config::path();
    let config_state = if config_path.exists() { "" } else { ", absent: defaults in force" };
    report.push(format!("Config: {}{config_state}", config_path.display()));
    report.push(crate::enforcer::status_report());
    report.extend(crate::turns::status_report(config));
    report.join("\n")
}

pub fn agents(config: &Config) -> String {
    let work = system::agent_work(config);
    if work.everything.is_empty() {
        return format!("No agent work running: no {} process, and none at nice {} or more.", config.agent_programs.join(" or "), config.agent_nice);
    }
    let mut rows: Vec<(u64, u32)> =
        work.everything.iter().map(|pid| (system::memory_footprint(*pid).unwrap_or(0), *pid)).collect();
    rows.sort_by(|a, b| b.cmp(a));
    let mut table = vec![format!("{:>7} {:>4} {:<11} {:<8} {:>9}  name", "pid", "nice", "mode", "found", "memory")];
    for (bytes, pid) in rows {
        let mode = if system::is_held(pid) {
            "held"
        } else if system::is_background(pid) {
            "background"
        } else {
            "full speed"
        };
        let agent = work.agents.iter().find(|(agent, _)| *agent == pid).map(|(_, program)| program.clone());
        let found = match (&agent, work.members.contains(&pid)) {
            (Some(_), _) => "agent",
            (None, true) => "child",
            (None, false) => "by nice",
        };
        let name = agent.unwrap_or_else(|| system::process_name(pid));
        let nice = system::niceness(pid).map_or_else(|| "?".to_string(), |nice| nice.to_string());
        table.push(format!("{pid:>7} {nice:>4} {mode:<11} {found:<8} {:>6} MB  {name}", bytes >> 20));
    }
    table.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> Timestamp {
        "2026-12-15T14:30:00Z".parse().unwrap()
    }

    fn query(arguments: &[&str]) -> LogQuery {
        LogQuery::parse(arguments, now()).unwrap()
    }

    const SAMPLE: &str = r#"{"time":"2026-12-15T14:05:10.000+01:00","event":"sample","memory":{"free_percent":64,"pressure":"normal","swap_used_mb":3200},"thermal":"normal","disk_free_gb":23,"agent_work":{"processes":41,"in_background":3,"waiting_their_turn":[7,8]}}"#;

    #[test]
    fn a_time_bound_keeps_lines_from_since_and_before_until_in_the_logs_local_time() {
        let window = query(&["--since", "2026-12-15T14:05", "--until", "2026-12-15 14:06"]);
        assert!(window.keeps(SAMPLE));
        assert!(!query(&["--since", "2026-12-15T14:06"]).keeps(SAMPLE));
        assert!(!query(&["--until", "2026-12-15T14:05:10"]).keeps(SAMPLE));
    }

    #[test]
    fn an_event_filter_keeps_any_of_the_named_events() {
        assert!(query(&["--event", "turns_started,sample"]).keeps(SAMPLE));
        assert!(!query(&["--event", "turns_started"]).keeps(SAMPLE));
    }

    #[test]
    fn a_span_reaches_back_from_now() {
        let since = query(&["--since", "90m"]).since.unwrap();
        let expected = (now() - SignedDuration::from_mins(90)).to_zoned_datetime(jiff::tz::TimeZone::system()).strftime("%Y-%m-%dT%H:%M").to_string();
        assert!(since.starts_with(&expected), "{since} vs {expected}");
    }

    #[test]
    fn a_typo_suggests_the_closest_command_and_keeps_the_rest_of_the_line() {
        let message = unknown_command(&["stauts"]);
        assert!(message.contains("Did you mean `pressure-guard status`?"), "{message}");
        assert!(unknown_command(&["version"]).contains("`pressure-guard --version`"));
        assert!(unknown_command(&["lgo", "--since", "1h"]).contains("`pressure-guard log --since 1h`"));
        assert!(!unknown_command(&["frobnicate"]).contains("Did you mean"));
        assert!(unknown_command(&["status", "--json"]).contains("takes no arguments"));
    }

    #[test]
    fn a_mistyped_log_flag_suggests_the_real_one() {
        let error = LogQuery::parse(&["--sinse", "1h"], now()).unwrap_err();
        assert!(error.contains("Did you mean `pressure-guard log --since`?"), "{error}");
    }

    #[test]
    fn a_bound_that_is_neither_a_span_nor_a_date_is_refused() {
        assert!(LogQuery::parse(&["--since", "yesterday"], now()).is_err());
        assert!(LogQuery::parse(&["--since"], now()).is_err());
        assert!(LogQuery::parse(&["--tail"], now()).is_err());
    }

    fn lines(text: &[&str]) -> impl Iterator<Item = String> {
        text.iter().map(|line| line.to_string()).collect::<Vec<_>>().into_iter()
    }

    const STARTED: &str = r#"{"time":"2026-12-15T09:14:02.000+01:00","event":"started","version":"0.0.1","pid":1138}"#;

    #[test]
    fn a_running_daemon_reports_its_version_pid_start_and_latest_reading() {
        let binary = |pid| (pid == 1138).then(|| "/opt/homebrew/Cellar/pressure-guard/0.0.1/bin/pressure-guard".to_string());
        let report = describe_daemon(&latest(lines(&[STARTED, SAMPLE])), binary, now());
        assert!(
            report.starts_with("pressure-guard 0.0.1 runs as pid 1138 from /opt/homebrew/Cellar/pressure-guard/0.0.1/bin/pressure-guard, since 2026-12-15 09:14:02."),
            "{report}"
        );
        assert!(report.contains("restart the daemon"), "{report}");
        assert!(report.contains("memory 64% free (normal)") && report.contains("2 waiting their turn"), "{report}");
    }

    #[test]
    fn a_start_with_no_stop_and_no_process_reads_as_a_crash() {
        let report = describe_daemon(&latest(lines(&[STARTED])), |_| None, now());
        assert!(report.contains("crashed or was killed"), "{report}");
    }

    #[test]
    fn a_clean_stop_after_the_latest_start_reads_as_stopped_and_dry_runs_are_ignored() {
        let stopped = r#"{"time":"2026-12-15T10:00:00.000+01:00","event":"stopped","cause":"SIGTERM"}"#;
        let dry = r#"{"time":"2026-12-15T11:00:00.000+01:00","event":"started","dry_run":true,"version":"9","pid":5}"#;
        let report = describe_daemon(&latest(lines(&[STARTED, stopped, dry])), |_| Some("/bin/x".to_string()), now());
        assert_eq!(report, "pressure-guard 0.0.1 stopped at 2026-12-15 10:00:00 (SIGTERM).");
    }
}
