use crate::app_code::AppCodeWatch;
use crate::config::Config;
use crate::enforcer::Enforcer;
use crate::housekeeping::Housekeeper;
use crate::disk;
use crate::journal::{log, record};
use crate::newcomers::Newcomers;
use crate::policy;
use crate::system::{self, Probe, Snapshot, Stress, Swapping};
use crate::turns::{Activity, Turns};
use crate::user_wait::{LatenessProbe, UserWait};
use dispatch2::{DispatchRetained, DispatchSource, DispatchTime};
use serde_json::json;
use std::time::{Duration, Instant, SystemTime};

pub const WATCH_INTERVAL: Duration = Duration::from_secs(1);
const MIN_SCAN_GAP: Duration = Duration::from_secs(1);
const LAST_WRITES_DONE_WITHIN:Duration = Duration::from_secs(5);

pub struct Agent {
    config: Config,
    config_modified: Option<SystemTime>,
    probe: Probe,
    lateness: LatenessProbe,
    app_code: AppCodeWatch,
    enforcer: Enforcer,
    housekeeper: Housekeeper,
    turns: Turns,
    newcomers: Newcomers,
    memory: MemoryReading,
    thermal: Stress,
    condition: String,
    timer: Option<DispatchRetained<DispatchSource>>,
    scan_interval: Option<Duration>,
    timer_off_beat: bool,
    last_scan: Option<Instant>,
    woken_by: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct MemoryReading {
    pressure: Stress,
    spilling: bool,
}

impl Agent {
    pub fn new(
        config: Config,
        probe: Probe,
        lateness: LatenessProbe,
        app_code: AppCodeWatch,
        enforcer: Enforcer,
        housekeeper: Housekeeper,
        turns: Turns,
    ) -> Agent {
        Agent {
            config,
            config_modified: Config::modified(),
            probe,
            lateness,
            app_code,
            enforcer,
            housekeeper,
            turns,
            newcomers: Newcomers::default(),
            memory: MemoryReading { pressure: Stress::Calm, spilling: false },
            thermal: Stress::Calm,
            condition: String::new(),
            timer: None,
            scan_interval: None,
            timer_off_beat: false,
            last_scan: None,
            woken_by: None,
        }
    }

    pub fn attach_timer(&mut self, timer: DispatchRetained<DispatchSource>) {
        self.timer = Some(timer);
        self.scan_interval = None;
    }

    pub fn start(&mut self) {
        self.enforcer.recover_from_previous_run();
        self.turns.recover_from_previous_run(&self.config);
        self.scan();
        self.scan_after(MIN_SCAN_GAP);
    }

    pub fn wake(&mut self, reason: &str) {
        log("woken", &format!("woken by {reason}"), json!({ "reason": reason }));
        self.woken_by = Some(reason.to_string());
        let delay = delay_before_scan(self.last_scan.map(|at| at.elapsed()));
        if delay.is_zero() {
            self.scan();
            return;
        }
        self.scan_after(delay);
    }

    pub fn wake_on_thermal_change(&mut self) {
        if system::thermal_state() != self.thermal {
            self.wake("a thermal state change");
        }
    }

    pub fn watch(&mut self) {
        self.watch_for_new_agents();
        self.watch_memory();
    }

    fn watch_for_new_agents(&mut self) {
        if self.config.agent_nice > 0 && self.newcomers.include_an_agent_to_nice(&self.config) {
            self.housekeeper.yield_to_user(&system::agent_work(&self.config), &self.config);
        }
    }

    fn watch_memory(&mut self) {
        let repacked_megabytes_per_second = self.probe.repacked_megabytes_per_second();
        let swapping = self.probe.swapping();
        let thrashing = self.config.is_thrashing(repacked_megabytes_per_second, swapping);
        let pressure = system::memory_pressure(self.config.early_memory_free_percent, thrashing);
        let memory = MemoryReading::new(pressure, swapping, &self.config);
        let reason = memory.wake_reason_since(self.memory);
        self.memory = memory;
        let Some(reason) = reason else {
            return;
        };
        if self.scan_interval.is_none_or(|interval| interval > WATCH_INTERVAL) || pressure == Stress::Critical {
            self.wake(reason);
        }
    }

    pub fn scan(&mut self) {
        let started = Instant::now();
        let since_last_scan = self.last_scan.replace(started).map_or(Duration::ZERO, |last| started - last);
        let trigger = self.woken_by.take().unwrap_or_else(|| "timer".to_string());
        let stage = Instant::now();
        if Config::modified() != self.config_modified {
            self.reload_config();
        }
        let throttled = self.enforcer.throttled();
        let preflight_ms = elapsed_ms(stage);
        let stage = Instant::now();
        let (snapshot, probe_timings) = self.probe.sample(&self.config, &throttled);
        let probe_ms = elapsed_ms(stage);
        self.memory = MemoryReading::new(snapshot.memory, snapshot.swapping, &self.config);
        self.thermal = snapshot.thermal;
        let stage = Instant::now();
        self.log_condition(&snapshot);
        let condition_logging_ms = elapsed_ms(stage);
        let stage = Instant::now();
        let plan = policy::decide(&snapshot, &self.config, &throttled);
        let policy_ms = elapsed_ms(stage);
        let stage = Instant::now();
        let idle = self.probe.idle_pids(&self.config);
        let work = self.probe.agent_work(&self.config);
        let activity = Activity {
            active: self.probe.active_pids(),
            idle_for: self.probe.idle_times(),
        };
        let idle_agent_work = work.everything.iter().filter(|pid| idle.contains(pid)).count();
        let inventory_ms = elapsed_ms(stage);
        let stage = Instant::now();
        self.turns.tend(&work, &snapshot, activity, &self.probe, &self.config);
        let turns_ms = elapsed_ms(stage);
        let stage = Instant::now();
        self.housekeeper.tend(
            &work,
            &snapshot,
            &idle,
            &self.turns.taking_their_turn(),
            &self.turns.waiting_their_turn(),
            &self.config,
        );
        let housekeeping_ms = elapsed_ms(stage);
        let stage = Instant::now();
        self.enforcer.apply(&plan);
        let enforcement_ms = elapsed_ms(stage);
        let stage = Instant::now();
        let interval = policy::scan_interval(&snapshot, &self.config, &self.enforcer.throttled());
        let interval = self.turns.scan_interval().map_or(interval, |while_taking_turns| while_taking_turns.min(interval));
        self.reschedule(interval);
        let reschedule_ms = elapsed_ms(stage);
        let stage = Instant::now();
        let user_wait = self.user_wait(&work);
        let app_page_ins = user_wait.app_page_ins_per_second * since_last_scan.as_secs_f64();
        self.app_code.tend(app_page_ins, || self.probe.app_executables(&work.everything));
        let user_wait_ms = elapsed_ms(stage);
        let agent_memory = self.probe.memory_held_by(&work.everything);
        record(
            "sample",
            json!({
                "trigger": trigger,
                "scan_ms": (started.elapsed().as_secs_f64() * 10_000.0).round() / 10.0,
                "scan_stages_ms": {
                    "preflight": preflight_ms,
                    "probe": probe_ms,
                    "condition_logging": condition_logging_ms,
                    "policy": policy_ms,
                    "enforcement": enforcement_ms,
                    "agent_inventory": inventory_ms,
                    "turns": turns_ms,
                    "housekeeping": housekeeping_ms,
                    "reschedule": reschedule_ms,
                    "user_wait": user_wait_ms,
                },
                "probe_stages_ms": probe_timings,
                "next_scan_seconds": interval.as_secs(),
                "memory": {
                    "pressure": snapshot.memory.label(),
                    "free_percent": system::free_memory_percent(),
                    "repacked_mb_per_second": snapshot.repacked_megabytes_per_second.round(),
                    "thrashing": snapshot.is_thrashing(&self.config),
                    "swapped": snapshot.swapping,
                    "swapped_since_last_scan": self.probe.swapping_since_last_scan(),
                    "swap_used_mb": system::swap_used_megabytes(),
                },
                "disk_free_gb": system::disk_free_gigabytes(),
                "thermal": snapshot.thermal.label(),
                "cpu_busy_percent": self.probe.cluster_busy_percent(),
                "saturated_clusters": snapshot.saturated_clusters,
                "busiest_processes": self.probe.busiest(&work.everything),
                "user_wait": user_wait,
                "agent_work": {
                    "agents": work.agents.len(),
                    "processes": work.everything.len(),
                    "idle": idle_agent_work,
                    "footprint_mb": agent_memory.footprint_bytes >> 20,
                    "resident_mb": agent_memory.resident_bytes >> 20,
                    "in_background": self.housekeeper.in_background(),
                    "taking_their_turn": self.turns.taking_their_turn(),
                    "waiting_their_turn": self.turns.waiting_their_turn(),
                    "left_running_mb": self.turns.left_running_bytes() >> 20,
                },
                "services_slowed": self.enforcer.throttled(),
            }),
        );
    }

    fn user_wait(&self, work: &system::AgentWork) -> UserWait {
        let (app_page_ins_per_second, paging_apps) = self.probe.app_page_ins(&work.everything);
        UserWait {
            seconds_since_input: system::seconds_since_user_input(),
            app_page_ins_per_second,
            paging_apps,
            wake_up_lateness: self.lateness.take(),
        }
    }

    pub fn reload_config(&mut self) {
        self.config_modified = Config::modified();
        match Config::load() {
            Ok(config) => {
                self.config = config;
                self.scan_interval = None;
                log(
                    "config_reloaded",
                    &format!("config reloaded from {}", Config::path().display()),
                    json!({ "config": self.config }),
                );
            }
            Err(error) => log(
                "config_invalid",
                &format!("kept the previous config, invalid config {error}"),
                json!({ "error": error }),
            ),
        }
    }

    pub fn shut_down(&mut self, cause: &str) {
        self.enforcer.release_all();
        self.turns.stop();
        self.housekeeper.restore_full_speed(&system::agent_work(&self.config));
        log(
            "stopped",
            &format!(
                "stopped, every process restored ({cause}); agents already running keep nice {} until they restart, \
                 since macOS lets only root raise priority",
                self.config.agent_nice
            ),
            json!({ "cause": cause }),
        );
        disk::finish(LAST_WRITES_DONE_WITHIN);
    }

    fn log_condition(&mut self, snapshot: &Snapshot) {
        let cpu = match snapshot.saturated_clusters.as_slice() {
            [] => "CPU normal".to_string(),
            clusters => system::describe_saturation(clusters),
        };
        let thrashing = if snapshot.is_thrashing(&self.config) { " and thrashing" } else { "" };
        let condition = format!(
            "memory pressure {}{thrashing}, thermal {}, {cpu}",
            snapshot.memory.label(),
            snapshot.thermal.label()
        );
        if condition == self.condition {
            return;
        }
        let repacked = format!("{:.0} MB of memory repacked a second", snapshot.repacked_megabytes_per_second);
        let free = system::free_memory_percent();
        let message = match free {
            Some(free) => format!("{condition}, {free}% memory free, {repacked}"),
            None => format!("{condition}, {repacked}"),
        };
        log(
            "condition",
            &message,
            json!({
                "memory_pressure": snapshot.memory.label(),
                "thrashing": !thrashing.is_empty(),
                "free_percent": free,
                "repacked_mb_per_second": snapshot.repacked_megabytes_per_second.round(),
                "swapped": snapshot.swapping,
                "thermal": snapshot.thermal.label(),
                "saturated_clusters": snapshot.saturated_clusters,
            }),
        );
        self.condition = condition;
        if snapshot.memory == Stress::Critical {
            std::thread::spawn(log_biggest_memory_users);
        }
    }

    fn reschedule(&mut self, interval: Duration) {
        let changed = self.scan_interval != Some(interval);
        if !changed && !self.timer_off_beat {
            return;
        }
        self.arm_timer(interval, interval);
        self.scan_interval = Some(interval);
        self.timer_off_beat = false;
        if changed {
            log(
                "scan_interval",
                &format!("next scans every {}s", interval.as_secs()),
                json!({ "seconds": interval.as_secs() }),
            );
        }
    }

    fn scan_after(&mut self, delay: Duration) {
        self.arm_timer(delay, self.scan_interval.unwrap_or(MIN_SCAN_GAP));
        self.timer_off_beat = true;
    }

    fn arm_timer(&self, delay: Duration, interval: Duration) {
        let Some(timer) = &self.timer else {
            return;
        };
        let nanoseconds = u64::try_from(interval.as_nanos()).unwrap_or(u64::MAX);
        let leeway = u64::try_from(delay.min(interval).as_nanos() / 10).unwrap_or(u64::MAX);
        let start = DispatchTime::try_from(delay).unwrap_or(DispatchTime::NOW);
        timer.set_timer(start, nanoseconds, leeway);
    }
}

fn log_biggest_memory_users() {
    const PROJECTS_LOGGED: usize = 5;
    for project in system::memory_by_project().iter().take(PROJECTS_LOGGED) {
        log(
            "memory_user",
            &format!("  using memory: {project}"),
            json!({ "directory": project.directory, "bytes": project.bytes, "programs": project.programs }),
        );
    }
}

impl MemoryReading {
    fn new(pressure: Stress, swapping: Swapping, config: &Config) -> MemoryReading {
        MemoryReading { pressure, spilling: pressure != Stress::Calm && config.is_spilling(swapping) }
    }

    fn wake_reason_since(self, earlier: MemoryReading) -> Option<&'static str> {
        if self.spilling && !earlier.spilling {
            Some("memory starting to spill to swap")
        } else if self.pressure > earlier.pressure {
            Some("a memory pressure change")
        } else {
            None
        }
    }
}

fn delay_before_scan(since_last_scan: Option<Duration>) -> Duration {
    since_last_scan.map_or(Duration::ZERO, |elapsed| MIN_SCAN_GAP.saturating_sub(elapsed))
}

fn elapsed_ms(start: Instant) -> f64 {
    (start.elapsed().as_secs_f64() * 10_000.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::process::{Child, Command};

    #[test]
    fn a_new_agent_and_the_child_it_already_started_get_the_nice_level_without_a_scan() {
        let name = format!("pg-agent-{}", std::process::id());
        let folder = std::env::temp_dir().join(&name);
        let mut agent = start_agent_with_a_child(&folder, &name);
        let started = Instant::now();
        while child_of(agent.id()).is_none() && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let child = child_of(agent.id()).expect("the agent's child");
        let own_nice = system::niceness(std::process::id()).unwrap();
        let agent_nice = own_nice.max(0) + 3;
        let mut guard = Agent::new(
            Config { agent_programs: vec![name], agent_nice, ..Config::default() },
            Probe::new(),
            LatenessProbe::start(),
            AppCodeWatch::start(),
            Enforcer::new(true),
            Housekeeper::new(false),
            Turns::new(true),
        );
        let nice_levels = || [agent.id(), child].map(|pid| system::niceness(pid).unwrap());
        let before = nice_levels();
        guard.watch_for_new_agents();
        let after = nice_levels();
        let _ = Command::new("/bin/kill").arg(child.to_string()).status();
        agent.kill().unwrap();
        agent.wait().unwrap();
        std::fs::remove_dir_all(&folder).unwrap();
        assert_eq!((before, after), ([own_nice; 2], [agent_nice; 2]), "(agent, its child)");
    }

    fn start_agent_with_a_child(folder: &Path, name: &str) -> Child {
        const SOURCE: &str = r#"#include <unistd.h>
            int main(void) {
                if (fork() == 0) execl("/bin/sleep", "sleep", "30", (char *)0);
                sleep(30);
            }"#;
        let source = folder.join("agent.c");
        let program = folder.join(name);
        std::fs::create_dir_all(folder).unwrap();
        std::fs::write(&source, SOURCE).unwrap();
        assert!(Command::new("cc").arg("-o").args([&program, &source]).status().unwrap().success());
        Command::new(&program).spawn().unwrap()
    }

    fn child_of(pid: u32) -> Option<u32> {
        let found = Command::new("/usr/bin/pgrep").args(["-x", "-P", &pid.to_string(), "sleep"]).output().unwrap();
        String::from_utf8_lossy(&found.stdout).trim().parse().ok()
    }

    #[test]
    fn a_burst_of_wake_ups_is_folded_into_one_scan_a_second() {
        assert_eq!(delay_before_scan(None), Duration::ZERO);
        assert_eq!(delay_before_scan(Some(Duration::from_millis(200))), Duration::from_millis(800));
        assert_eq!(delay_before_scan(Some(Duration::from_secs(5))), Duration::ZERO);
    }

    fn reading(pressure: Stress, out_mb_per_second: f64) -> MemoryReading {
        MemoryReading::new(pressure, Swapping { in_mb_per_second: 0.0, out_mb_per_second }, &Config::default())
    }

    #[test]
    fn memory_watcher_wakes_when_a_spill_to_swap_starts_under_pressure() {
        let tight = reading(Stress::Elevated, 0.0);
        let spilling = reading(Stress::Elevated, 112.0);
        assert_eq!(spilling.wake_reason_since(tight), Some("memory starting to spill to swap"));
        assert_eq!(spilling.wake_reason_since(spilling), None);
        assert_eq!(tight.wake_reason_since(spilling), None);
    }

    #[test]
    fn memory_watcher_wakes_when_pressure_rises_but_not_for_swap_written_while_memory_is_calm() {
        let calm = reading(Stress::Calm, 0.0);
        let tight = reading(Stress::Elevated, 0.0);
        assert_eq!(tight.wake_reason_since(calm), Some("a memory pressure change"));
        assert_eq!(reading(Stress::Critical, 0.0).wake_reason_since(tight), Some("a memory pressure change"));
        assert_eq!(calm.wake_reason_since(tight), None);
        assert_eq!(reading(Stress::Calm, 112.0).wake_reason_since(calm), None);
    }
}
