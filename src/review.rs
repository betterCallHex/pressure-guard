use jiff::Timestamp;
use serde_json::Value;

const LONGEST_GAP_SECONDS: f64 = 60.0;
const LONGEST_SCAN_INTERVAL_SECONDS: u64 = 30;

pub fn brief(line: &str) -> Option<String> {
    let mut entry: Value = serde_json::from_str(line).ok()?;
    let time = entry["time"].as_str()?.get(11..19)?.to_string();
    if entry["event"] == "sample" {
        return Some(format!("{time} {}", brief_sample(&entry)));
    }
    let event = entry["event"].as_str()?.to_string();
    if let Some(message) = entry["message"].as_str() {
        return Some(format!("{time} {event}: {message}"));
    }
    let fields = entry.as_object_mut()?;
    fields.remove("time");
    fields.remove("event");
    Some(format!("{time} {event} {entry}"))
}

fn brief_sample(sample: &Value) -> String {
    let memory = &sample["memory"];
    let work = &sample["agent_work"];
    let wait = &sample["user_wait"];
    let count = |value: &Value| value.as_array().map_or(0, Vec::len);
    let number = |value: &Value| value.as_f64().map_or_else(|| "?".to_string(), |number| format!("{number:.0}"));
    let precise = |value: &Value| value.as_f64().map_or_else(|| "?".to_string(), |number| format!("{number:.1}"));
    let thrashing = if memory["thrashing"] == true { " THRASHING" } else { "" };
    format!(
        "free {}% {}{thrashing}, repack {} MB/s, swap {}/{} MB/s, thermal {}, cpu P{}% E{}%; agents {} procs, {} bg, {} running/{} held; lag {} ms ({} over 100), page-ins {}/s, input {}s ago; scan {} ms",
        number(&memory["free_percent"]),
        memory["pressure"].as_str().unwrap_or("?"),
        number(&memory["repacked_mb_per_second"]),
        number(&memory["swapped"]["in_mb_per_second"]),
        number(&memory["swapped"]["out_mb_per_second"]),
        sample["thermal"].as_str().unwrap_or("?"),
        number(&sample["cpu_busy_percent"]["performance"]),
        number(&sample["cpu_busy_percent"]["efficiency"]),
        number(&work["processes"]),
        number(&work["in_background"]),
        count(&work["taking_their_turn"]),
        count(&work["waiting_their_turn"]),
        precise(&wait["wake_up_lateness"]["max_ms"]),
        number(&wait["wake_up_lateness"]["over_100_ms"]),
        number(&wait["app_page_ins_per_second"]),
        number(&wait["seconds_since_input"]),
        number(&sample["scan_ms"]),
    )
}

#[derive(Default)]
struct Peak {
    value: f64,
    time: String,
    logged: bool,
}

impl Peak {
    fn offer(&mut self, value: Option<f64>, time: &str) {
        self.logged |= value.is_some();
        if let Some(value) = value.filter(|value| *value > self.value) {
            self.value = value;
            self.time = time.get(..19).unwrap_or(time).replacen('T', " ", 1);
        }
    }

    fn show(&self, unit: &str) -> String {
        match (self.logged, self.time.is_empty()) {
            (false, _) => "not logged".to_string(),
            (true, true) => format!("0{unit}"),
            (true, false) => format!("{:.0}{unit} at {}", self.value, self.time),
        }
    }
}

#[derive(Default)]
pub struct Summary {
    first: Option<String>,
    last: Option<String>,
    scans: usize,
    previous: Option<(Timestamp, Value)>,
    minutes: f64,
    thrashing: f64,
    pressure: f64,
    hot: f64,
    background: f64,
    held: f64,
    lag_felt: f64,
    lowest_free: Option<i64>,
    lag: Peak,
    page_ins: Peak,
    swap: Peak,
    scan: Peak,
    scan_total: f64,
    starts: usize,
    stops: usize,
    turns: usize,
    longest_turn_wait: Peak,
    longest_waiter: String,
    ended_while_held: usize,
    services_slowed: usize,
    failures: usize,
}

impl Summary {
    pub fn add(&mut self, line: &str) {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let Some(time) = entry["time"].as_str().map(String::from) else {
            return;
        };
        self.first.get_or_insert_with(|| time.clone());
        self.last = Some(time.clone());
        match entry["event"].as_str().unwrap_or_default() {
            "sample" => self.add_sample(entry, &time),
            "started" => self.starts += 1,
            "stopped" => self.stops += 1,
            "turns_started" => self.turns += 1,
            "turns_ended" => {
                for job in entry["jobs"].as_array().into_iter().flatten() {
                    let before = self.longest_turn_wait.value;
                    self.longest_turn_wait.offer(job["held_seconds"].as_f64(), &time);
                    if self.longest_turn_wait.value > before {
                        self.longest_waiter = job["name"].as_str().unwrap_or("?").to_string();
                    }
                }
            }
            "turn_job_ended" => self.ended_while_held += 1,
            "service_slowed" => self.services_slowed += 1,
            "action_failed" => self.failures += 1,
            _ => {}
        }
    }

    fn add_sample(&mut self, sample: Value, time: &str) {
        self.scans += 1;
        let memory = &sample["memory"];
        let wait = &sample["user_wait"];
        self.lowest_free = memory["free_percent"].as_i64().map(|free| self.lowest_free.map_or(free, |low| low.min(free)));
        if user_is_at_the_mac(wait) {
            self.lag.offer(wait["wake_up_lateness"]["max_ms"].as_f64(), time);
            self.page_ins.offer(wait["app_page_ins_per_second"].as_f64(), time);
        }
        self.swap.offer(memory["swap_used_mb"].as_f64(), time);
        let scan = sample["scan_ms"].as_f64();
        self.scan.offer(scan, time);
        self.scan_total += scan.unwrap_or_default();
        let Ok(now) = time.parse::<Timestamp>() else {
            return;
        };
        if let Some((then, previous)) = self.previous.take() {
            self.weigh(&previous, (now - then).as_secs_f64().clamp(0.0, LONGEST_GAP_SECONDS) / 60.0);
        }
        self.previous = Some((now, sample));
    }

    fn weigh(&mut self, sample: &Value, minutes: f64) {
        let memory = &sample["memory"];
        let work = &sample["agent_work"];
        let wait = &sample["user_wait"];
        let lagged = wait["wake_up_lateness"]["over_100_ms"].as_u64().unwrap_or_default() > 0;
        let share = |condition: bool| if condition { minutes } else { 0.0 };
        self.minutes += minutes;
        self.thrashing += share(memory["thrashing"] == true);
        self.pressure += share(memory["pressure"] != "normal");
        self.hot += share(sample["thermal"] != "normal");
        self.background += share(work["in_background"].as_u64().unwrap_or_default() > 0);
        self.held += share(work["waiting_their_turn"].as_array().is_some_and(|held| !held.is_empty()));
        self.lag_felt += share(lagged && user_is_at_the_mac(wait));
    }

    pub fn report(&self) -> String {
        let (Some(first), Some(last)) = (&self.first, &self.last) else {
            return "No log lines in that window.".to_string();
        };
        let span = |time: &str| time.get(..19).unwrap_or(time).replacen('T', " ", 1);
        let part = |minutes: f64| format!("{minutes:.1} min ({:.0}%)", 100.0 * minutes / self.minutes.max(f64::EPSILON));
        let crashes = self.starts.saturating_sub(self.stops + 1);
        let lines = [
            format!("{} to {}: {} scans over {:.0} min of samples.", span(first), span(last), self.scans, self.minutes),
            format!(
                "Daemon: {} starts, {} clean stops{}.",
                self.starts,
                self.stops,
                if crashes > 0 { format!(", so at least {crashes} ended without one (crash or kill)") } else { String::new() }
            ),
            format!(
                "Memory: lowest {}% free; pressure above normal {}; thrashing {}; peak swap {}.",
                self.lowest_free.map_or("?".to_string(), |free| free.to_string()),
                part(self.pressure),
                part(self.thrashing),
                self.swap.show(" MB")
            ),
            format!(
                "Agent work: in the background {}; jobs held for a turn {}; {} rotas started{}; {} held jobs ended before their turn.",
                part(self.background),
                part(self.held),
                self.turns,
                if self.longest_waiter.is_empty() {
                    String::new()
                } else {
                    format!(", longest wait {} by {}", self.longest_turn_wait.show(" s"), self.longest_waiter)
                },
                self.ended_while_held
            ),
            format!("Heat: thermal above normal {}.", part(self.hot)),
            format!(
                "User wait, while at the Mac: lag over 100 ms {}; worst lag {}; worst app page-ins {}.",
                part(self.lag_felt),
                self.lag.show(" ms"),
                self.page_ins.show("/s")
            ),
            format!(
                "Guard: scans took {:.1} ms on average, worst {}; {} services slowed; {} actions failed.",
                self.scan_total / self.scans.max(1) as f64,
                self.scan.show(" ms"),
                self.services_slowed,
                self.failures
            ),
        ];
        lines.join("\n")
    }
}

fn user_is_at_the_mac(wait: &Value) -> bool {
    wait["seconds_since_input"].as_u64().is_none_or(|seconds| seconds <= LONGEST_SCAN_INTERVAL_SECONDS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(time: &str, thrashing: bool, held: &[u32], lag: f64) -> String {
        serde_json::json!({
            "time": time, "event": "sample", "scan_ms": 10.0, "thermal": "normal",
            "memory": {"free_percent": 40, "pressure": if thrashing {"elevated"} else {"normal"}, "thrashing": thrashing, "repacked_mb_per_second": 700.0, "swap_used_mb": 900, "swapped": {"in_mb_per_second": 1.0, "out_mb_per_second": 12.0}},
            "cpu_busy_percent": {"performance": 50.0, "efficiency": 90.0},
            "agent_work": {"processes": 9, "in_background": 2, "taking_their_turn": [1], "waiting_their_turn": held},
            "user_wait": {"seconds_since_input": 3, "app_page_ins_per_second": 120.0, "wake_up_lateness": {"max_ms": lag, "over_100_ms": u32::from(lag > 100.0)}}
        })
        .to_string()
    }

    #[test]
    fn a_brief_sample_fits_the_signals_on_one_line() {
        let line = brief(&sample("2026-12-15T14:05:10.000+01:00", true, &[7], 140.0)).unwrap();
        assert_eq!(
            line,
            "14:05:10 free 40% elevated THRASHING, repack 700 MB/s, swap 1/12 MB/s, thermal normal, cpu P50% E90%; agents 9 procs, 2 bg, 1 running/1 held; lag 140.0 ms (1 over 100), page-ins 120/s, input 3s ago; scan 10 ms"
        );
    }

    #[test]
    fn a_brief_event_is_its_message() {
        let line = brief(r#"{"time":"2026-12-15T09:40:16.655+01:00","event":"turns_ended","message":"memory has room again","after_seconds":19}"#);
        assert_eq!(line.unwrap(), "09:40:16 turns_ended: memory has room again");
    }

    #[test]
    fn a_summary_counts_a_wait_only_while_the_user_is_at_the_mac() {
        let present = "\"seconds_since_input\":3";
        let away = "\"seconds_since_input\":143";
        let mut summary = Summary::default();
        summary.add(&sample("2026-12-15T14:00:00.000+01:00", false, &[], 150.0).replace(present, away));
        summary.add(&sample("2026-12-15T14:00:30.000+01:00", false, &[], 5.0));
        let report = summary.report();
        assert!(report.contains("lag over 100 ms 0.0 min (0%); worst lag 5 ms"), "{report}");
    }

    #[test]
    fn a_summary_weighs_each_reading_by_the_time_until_the_next() {
        let mut summary = Summary::default();
        summary.add(&sample("2026-12-15T14:00:00.000+01:00", false, &[], 5.0));
        summary.add(&sample("2026-12-15T14:01:00.000+01:00", true, &[7], 150.0));
        summary.add(&sample("2026-12-15T14:01:30.000+01:00", false, &[], 5.0));
        summary.add(r#"{"time":"2026-12-15T14:01:50.000+01:00","event":"turn_job_ended","name":"node","held_seconds":4}"#);
        summary.add(r#"{"time":"2026-12-15T14:02:00.000+01:00","event":"turns_ended","jobs":[{"name":"tsc","held_seconds":25},{"name":"node","held_seconds":4}]}"#);
        let report = summary.report();
        assert!(report.contains("; 1 held jobs ended before their turn."), "{report}");
        assert!(report.contains("3 scans over 2 min of samples"), "{report}");
        assert!(report.contains("thrashing 0.5 min (33%)"), "{report}");
        assert!(report.contains("longest wait 25 s at 2026-12-15 14:02:00 by tsc"), "{report}");
        assert!(report.contains("worst lag 150 ms at 2026-12-15 14:01:00"), "{report}");
    }
}
