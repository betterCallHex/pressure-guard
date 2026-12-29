use super::{Jobs, Rota, memory_reading, next_rota};
use crate::config::Config;
use crate::friendly_duration;
use crate::system::{Snapshot, Stress, Swapping};
use jiff::Timestamp;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

const LONG_PAUSE: Duration = Duration::from_secs(30);
const LONGEST_GAP_BETWEEN_READINGS: Duration = Duration::from_secs(60);

pub struct Replay<'a> {
    config: &'a Config,
    clock: Clock,
    readings: Option<(String, String)>,
    rotas_logged: usize,
    line_order: Vec<u32>,
    rota: Option<Rota>,
    logged: Pauses,
    replayed: Pauses,
}

impl<'a> Replay<'a> {
    pub fn new(config: &'a Config) -> Replay<'a> {
        Replay {
            config,
            clock: Clock::default(),
            readings: None,
            rotas_logged: 0,
            line_order: Vec::new(),
            rota: None,
            logged: Pauses::default(),
            replayed: Pauses::default(),
        }
    }

    pub fn add(&mut self, line: &str) {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let Some(time) = entry["time"].as_str() else {
            return;
        };
        let Some(now) = time.parse().ok().and_then(|time| self.clock.instant_at(time)) else {
            return;
        };
        match entry["event"].as_str().unwrap_or_default() {
            "turns_started" => {
                self.rotas_logged += 1;
                self.line_order = job_pids(&entry["running"]).chain(job_pids(&entry["waiting"])).collect();
            }
            "started" | "stopped" => self.resume_everyone(),
            "sample" => {
                self.readings.get_or_insert_with(|| (time.to_string(), String::new())).1 = time.to_string();
                self.add_reading(&entry, now);
            }
            _ => {}
        }
    }

    fn add_reading(&mut self, sample: &Value, now: Instant) {
        if self.logged.seen_at.is_some_and(|seen_at| now - seen_at > LONGEST_GAP_BETWEEN_READINGS) {
            self.resume_everyone();
        }
        let running = pids(&sample["agent_work"]["taking_their_turn"]);
        let waiting = pids(&sample["agent_work"]["waiting_their_turn"]);
        self.logged.observe(&waiting, now);
        let jobs = self.jobs(running.union(&waiting).copied().collect());
        let memory = memory_reading(&snapshot(sample), self.config);
        self.rota = self.config.turn().and_then(|turn| next_rota(self.rota.take(), &jobs, memory, turn, now));
        let held = self.rota.iter().flat_map(|rota| rota.waiting().iter().copied()).collect();
        self.replayed.observe(&held, now);
    }

    fn jobs(&self, alive: BTreeSet<u32>) -> Jobs {
        let mut heavy: Vec<u32> = alive.iter().copied().collect();
        heavy.sort_by_key(|pid| self.line_order.iter().position(|queued| queued == pid).unwrap_or(usize::MAX));
        Jobs { alive, heavy, held: self.replayed.since.keys().copied().collect(), ..Jobs::default() }
    }

    fn resume_everyone(&mut self) {
        self.rota = None;
        self.logged.end();
        self.replayed.end();
    }

    pub fn report(mut self) -> String {
        self.resume_everyone();
        let Some((first, last)) = &self.readings else {
            return "No readings in that window.".to_string();
        };
        let local = |time: &str| time.get(..19).unwrap_or(time).replacen('T', " ", 1);
        let turns = self.config.turn().map_or_else(|| "turns off".to_string(), |turn| format!("turns of up to {}", friendly_duration(turn)));
        [
            format!("{} to {}: {} rotas logged, replayed under this build's rule with {turns}.", local(first), local(last), self.rotas_logged),
            format!("{:<15} {:>7} {:>9} {:>8} {:>16}", "", "pauses", "over 30s", "longest", "held job-seconds"),
            self.logged.row("as logged"),
            self.replayed.row("this rule"),
        ]
        .join("\n")
    }
}

#[derive(Default)]
struct Clock {
    start: Option<(Timestamp, Instant)>,
}

impl Clock {
    fn instant_at(&mut self, time: Timestamp) -> Option<Instant> {
        let (first, start) = *self.start.get_or_insert_with(|| (time, Instant::now()));
        Some(start + Duration::try_from(time - first).ok()?)
    }
}

fn job_pids(jobs: &Value) -> impl Iterator<Item = u32> {
    jobs.as_array().into_iter().flatten().filter_map(|job| pid(&job["pid"]))
}

fn pids(list: &Value) -> BTreeSet<u32> {
    list.as_array().into_iter().flatten().filter_map(pid).collect()
}

fn pid(value: &Value) -> Option<u32> {
    value.as_u64()?.try_into().ok()
}

fn snapshot(sample: &Value) -> Snapshot {
    let memory = &sample["memory"];
    let number = |value: &Value| value.as_f64().unwrap_or_default();
    Snapshot {
        memory: Stress::from_label(memory["pressure"].as_str().unwrap_or_default()),
        repacked_megabytes_per_second: number(&memory["repacked_mb_per_second"]),
        swapping: Swapping {
            in_mb_per_second: number(&memory["swapped"]["in_mb_per_second"]),
            out_mb_per_second: number(&memory["swapped"]["out_mb_per_second"]),
        },
        thermal: Stress::Calm,
        saturated_clusters: Vec::new(),
        processes: Vec::new(),
    }
}

#[derive(Default)]
struct Pauses {
    since: BTreeMap<u32, Instant>,
    seen_at: Option<Instant>,
    lengths: Vec<Duration>,
}

impl Pauses {
    fn observe(&mut self, held: &BTreeSet<u32>, now: Instant) {
        self.seen_at = Some(now);
        let resumed = self.since.extract_if(.., |pid, _| !held.contains(pid));
        self.lengths.extend(resumed.map(|(_, since)| now - since));
        for pid in held {
            self.since.entry(*pid).or_insert(now);
        }
    }

    fn end(&mut self) {
        if let Some(seen_at) = self.seen_at.take() {
            self.observe(&BTreeSet::new(), seen_at);
            self.seen_at = None;
        }
    }

    fn row(&self, name: &str) -> String {
        let long = self.lengths.iter().filter(|length| **length > LONG_PAUSE).count();
        let longest = self.lengths.iter().max().copied().unwrap_or_default().as_secs();
        let held = self.lengths.iter().sum::<Duration>().as_secs();
        format!("{name:<15} {:>7} {long:>9} {:>8} {held:>16}", self.lengths.len(), format!("{longest}s"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(second: u32, running: &[u32], waiting: &[u32]) -> String {
        serde_json::json!({
            "time": format!("2026-12-22T09:{:02}:{:02}.000+01:00", second / 60, second % 60),
            "event": "sample",
            "memory": {
                "pressure": "critical", "repacked_mb_per_second": 900.0,
                "swapped": {"in_mb_per_second": 1.0, "out_mb_per_second": 40.0},
            },
            "agent_work": {"taking_their_turn": running, "waiting_their_turn": waiting},
        })
        .to_string()
    }

    fn rows_of(lines: impl IntoIterator<Item = String>) -> [Vec<String>; 2] {
        let config = Config::default();
        let mut replay = Replay::new(&config);
        lines.into_iter().for_each(|line| replay.add(&line));
        let report = replay.report();
        let row = |name: &str| {
            let numbers = report.lines().find_map(|line| line.strip_prefix(name)).unwrap();
            numbers.split_whitespace().map(String::from).collect()
        };
        [row("as logged"), row("this rule")]
    }

    #[test]
    fn a_job_the_log_shows_paused_for_a_minute_waits_20_seconds_at_most_under_this_rule() {
        let [logged, replayed] = rows_of((0..=60).map(|second| reading(second, &[10], &[11, 12])));
        assert_eq!(logged, ["2", "2", "60s", "120"]);
        assert_eq!((replayed[1].as_str(), replayed[2].as_str(), replayed[3].as_str()), ("0", "20s", "120"));
    }

    #[test]
    fn a_restart_of_the_guard_ends_every_pause() {
        let restarted = r#"{"time":"2026-12-22T09:00:25.000+01:00","event":"started"}"#.to_string();
        let before = (0..=20).map(|second| reading(second, &[10], &[11]));
        let after = (30..=50).map(|second| reading(second, &[10], &[11]));
        let [logged, _] = rows_of(before.chain([restarted]).chain(after));
        assert_eq!(logged, ["2", "0", "20s", "40"]);
    }

    #[test]
    fn a_job_held_when_the_mac_sleeps_does_not_count_the_sleep_as_a_pause() {
        let [logged, replayed] = rows_of([reading(0, &[10], &[11]), reading(5, &[10], &[11]), reading(600, &[10], &[])]);
        assert_eq!((logged, &replayed[2]), (["1", "0", "5s", "5"].map(String::from).to_vec(), &"5s".to_string()));
    }

    #[test]
    fn the_job_first_in_the_logged_line_runs_first() {
        let config = Config::default();
        let mut replay = Replay::new(&config);
        replay.add(r#"{"time":"2026-12-22T09:00:00.000+01:00","event":"turns_started","running":[{"pid":12}],"waiting":[{"pid":10},{"pid":11}]}"#);
        replay.add(&reading(0, &[12], &[10, 11]));
        assert_eq!(replay.rota.unwrap().running(), [12]);
    }
}
