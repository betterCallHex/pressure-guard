use crate::config::Config;
use crate::system::{self, AgentWork, Snapshot, Stress};
use crate::friendly_duration;
use crate::journal::log;
use serde_json::json;
use std::collections::{BTreeSet, HashSet};
use std::time::{Duration, Instant};

pub struct Housekeeper {
    dry_run: bool,
    yielding_agents: BTreeSet<u32>,
    mode: Mode,
    calm_since: Option<Instant>,
    last_heated: Option<Instant>,
    background_since: Option<Instant>,
    in_background: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    FullSpeed,
    Background { since: Instant },
}

impl Housekeeper {
    pub fn new(dry_run: bool) -> Housekeeper {
        Housekeeper {
            dry_run,
            yielding_agents: BTreeSet::new(),
            mode: Mode::FullSpeed,
            calm_since: None,
            last_heated: None,
            background_since: None,
            in_background: 0,
        }
    }

    pub fn tend(
        &mut self,
        work: &AgentWork,
        snapshot: &Snapshot,
        idle: &HashSet<u32>,
        taking_their_turn: &BTreeSet<u32>,
        waiting_their_turn: &BTreeSet<u32>,
        config: &Config,
    ) {
        self.yield_to_user(work, config);
        let pressure = snapshot.memory.max(snapshot.thermal);
        let now = Instant::now();
        self.calm_since = if pressure == Stress::Calm { Some(self.calm_since.unwrap_or(now)) } else { None };
        if snapshot.thermal != Stress::Calm {
            self.last_heated = Some(now);
        }
        let still_cooling = self.last_heated.is_some_and(|at| now - at < config.agent_release_after());
        let user_cores_busy = snapshot.user_cores_saturated();
        let all_work_yields = still_cooling || user_cores_busy || config.is_spilling(snapshot.swapping);
        let next = next_mode(self.mode, pressure, self.calm_since.map(|since| now - since), config.agent_release_after(), now);
        let background = match (next, user_cores_busy) {
            (Mode::FullSpeed, false) => Vec::new(),
            _ => to_background(work, all_work_yields, idle, taking_their_turn, waiting_their_turn),
        };
        let full_speed: Vec<u32> = work.everything.iter().filter(|pid| !background.contains(pid)).copied().collect();
        let moved = self.set_background(&background, true);
        let restored = self.set_background(&full_speed, false);
        let was_in_background = self.in_background;
        self.in_background = background.len();
        if was_in_background == 0 && !background.is_empty() {
            self.background_since = Some(now);
            log(
                "agent_work_to_background",
                &background_message(
                    pressure,
                    all_work_yields,
                    user_cores_busy,
                    moved,
                    background.len(),
                    config.agent_idle(),
                ),
                json!({
                    "pressure": pressure.label(),
                    "scope": if all_work_yields { "all" } else { "idle" },
                    "requested": background.len(),
                    "moved": moved,
                    "changed": moved > 0,
                    "restored": restored,
                }),
            );
        } else if was_in_background > 0 && background.is_empty() {
            let since = self.background_since.take().unwrap_or(now);
            let reason = full_speed_reason(self.mode, next, config.agent_release_after(), config.agent_idle());
            log(
                "agent_work_to_full_speed",
                &format!(
                    "{reason}: {restored} agent processes back to full speed after {} in the background",
                    friendly_duration(now - since),
                ),
                json!({ "restored": restored, "background_seconds": (now - since).as_secs() }),
            );
        }
        self.mode = next;
    }

    pub fn in_background(&self) -> usize {
        self.in_background
    }

    pub fn restore_full_speed(&mut self, work: &AgentWork) {
        self.set_background(&work.everything, false);
        self.mode = Mode::FullSpeed;
    }

    pub fn yield_to_user(&mut self, work: &AgentWork, config: &Config) {
        if config.agent_nice <= 0 {
            return;
        }
        for (pid, name) in work.agents.iter().filter(|(pid, _)| !self.yielding_agents.contains(pid)) {
            let ran_without_nice = (!system::is_marked_as_agent_work(*pid, config)).then(|| system::age(*pid)).flatten();
            log(
                "agent_yields",
                &format!("{name} agent ({pid}) and everything it starts now yield the CPU to you (nice {})", config.agent_nice),
                json!({
                    "pid": pid,
                    "name": name,
                    "nice": config.agent_nice,
                    "niced_after_ms": ran_without_nice.map(|age| age.as_millis() as u64),
                }),
            );
        }
        self.yielding_agents = work.agents.iter().map(|(pid, _)| *pid).collect();
        if self.dry_run {
            return;
        }
        for pid in &work.members {
            if system::niceness(*pid).is_some_and(|nice| nice < config.agent_nice) {
                let _ = system::set_niceness(*pid, config.agent_nice);
            }
        }
    }

    fn set_background(&self, pids: &[u32], background: bool) -> usize {
        let changing: Vec<u32> = pids.iter().copied().filter(|pid| system::is_background(*pid) != background).collect();
        if !self.dry_run {
            for pid in &changing {
                let _ = system::set_background(*pid, background);
            }
        }
        changing.len()
    }
}

fn to_background(
    work: &AgentWork,
    all_work_yields: bool,
    idle: &HashSet<u32>,
    taking_their_turn: &BTreeSet<u32>,
    waiting_their_turn: &BTreeSet<u32>,
) -> Vec<u32> {
    if all_work_yields {
        return work.everything.iter().filter(|pid| !taking_their_turn.contains(pid)).copied().collect();
    }
    let idle_and_starting_nothing = |pid: &u32| idle.contains(pid) && !work.starters.contains(pid);
    work.everything.iter().filter(|pid| waiting_their_turn.contains(pid) || idle_and_starting_nothing(pid)).copied().collect()
}

fn background_message(
    pressure: Stress,
    all_work_yields: bool,
    user_cores_busy: bool,
    moved: usize,
    requested: usize,
    idle_for: Duration,
) -> String {
    if !all_work_yields {
        if moved == 0 {
            return format!(
                "pressure {}: {requested} idle agent processes were already in the background; no priority changed",
                pressure.label(),
            );
        }
        return format!(
            "pressure {}: agent processes idle for {} now run in the background, so their memory is reclaimed \
             before yours; busy agent work keeps every core",
            pressure.label(),
            friendly_duration(idle_for),
        );
    }
    if pressure != Stress::Calm {
        if moved == 0 {
            return format!(
                "pressure {}: {requested} agent processes were already in the background; no priority changed",
                pressure.label(),
            );
        }
        return format!(
            "pressure {}: {moved} agent processes now run in the background on the efficiency cores, and their \
             memory is reclaimed before yours",
            pressure.label(),
        );
    }
    let cause = if user_cores_busy { "performance cores saturated" } else { "still cooling down" };
    if moved == 0 {
        return format!("{cause}: {requested} agent processes were already in the background; no priority changed");
    }
    format!("{cause}: {moved} agent processes now run in the background on the efficiency cores")
}

fn full_speed_reason(current: Mode, next: Mode, release_after: Duration, idle_for: Duration) -> String {
    match (current, next) {
        (Mode::Background { .. }, Mode::FullSpeed) => format!("calm for {}", friendly_duration(release_after)),
        (Mode::Background { .. }, _) => format!("no agent process idle for {}", friendly_duration(idle_for)),
        _ => "performance cores calm".to_string(),
    }
}

fn next_mode(current: Mode, pressure: Stress, calm_for: Option<Duration>, release_after: Duration, now: Instant) -> Mode {
    match current {
        Mode::FullSpeed if pressure != Stress::Calm => Mode::Background { since: now },
        Mode::Background { .. } if calm_for.is_some_and(|calm| calm >= release_after) => Mode::FullSpeed,
        unchanged => unchanged,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::Swapping;

    const RELEASE: Duration = Duration::from_secs(60);

    #[test]
    fn plenty_of_memory_keeps_agents_at_full_speed() {
        let now = Instant::now();
        assert_eq!(next_mode(Mode::FullSpeed, Stress::Calm, Some(Duration::ZERO), RELEASE, now), Mode::FullSpeed);
    }

    #[test]
    fn the_first_sign_of_pressure_moves_agent_work_to_the_background() {
        let now = Instant::now();
        assert_eq!(next_mode(Mode::FullSpeed, Stress::Elevated, None, RELEASE, now), Mode::Background { since: now });
        assert_eq!(next_mode(Mode::FullSpeed, Stress::Critical, None, RELEASE, now), Mode::Background { since: now });
    }

    fn work(pids: &[u32]) -> AgentWork {
        AgentWork { everything: pids.to_vec(), ..AgentWork::default() }
    }

    #[test]
    fn under_memory_pressure_only_idle_agent_work_goes_to_the_background() {
        let idle = HashSet::from([11, 13]);
        assert_eq!(to_background(&work(&[10, 11, 12, 13]), false, &idle, &BTreeSet::new(), &BTreeSet::new()), vec![11, 13]);
    }

    #[test]
    fn processes_that_start_work_stay_out_so_what_they_start_is_not_born_in_the_background() {
        let work = AgentWork { starters: BTreeSet::from([10, 11]), everything: vec![10, 11, 12], ..AgentWork::default() };
        assert_eq!(to_background(&work, false, &HashSet::from([10, 11, 12]), &BTreeSet::new(), &BTreeSet::new()), vec![12]);
    }

    #[test]
    fn while_heat_or_a_saturated_cluster_strains_the_cores_busy_agent_work_also_goes_to_the_efficiency_cores() {
        let idle = HashSet::from([11]);
        assert_eq!(to_background(&work(&[10, 11, 12]), true, &idle, &BTreeSet::new(), &BTreeSet::new()), vec![10, 11, 12]);
    }

    #[test]
    fn a_job_whose_turn_it_is_stays_out_of_the_background_so_macos_leaves_the_memory_it_is_using_alone() {
        let taking_their_turn = BTreeSet::from([12]);
        assert_eq!(to_background(&work(&[10, 11, 12]), true, &HashSet::new(), &taking_their_turn, &BTreeSet::new()), vec![10, 11]);
    }

    #[test]
    fn agents_return_to_full_speed_only_after_a_calm_minute() {
        let since = Instant::now();
        let background = Mode::Background { since };
        let later = since + Duration::from_secs(300);
        assert_eq!(next_mode(background, Stress::Calm, Some(Duration::from_secs(20)), RELEASE, later), background);
        assert_eq!(next_mode(background, Stress::Elevated, None, RELEASE, later), background);
        assert_eq!(next_mode(background, Stress::Calm, Some(RELEASE), RELEASE, later), Mode::FullSpeed);
    }

    #[test]
    fn saturated_performance_cores_alone_move_busy_agent_work_to_the_efficiency_cores() {
        let mut housekeeper = Housekeeper::new(true);
        housekeeper.tend(&work(&[10, 11]), &saturated("performance"), &HashSet::new(), &BTreeSet::new(), &BTreeSet::new(), &Config::default());
        assert_eq!(housekeeper.in_background(), 2);
    }

    #[test]
    fn a_mac_with_one_cluster_saturated_moves_busy_agent_work_to_the_background() {
        let mut housekeeper = Housekeeper::new(true);
        housekeeper.tend(&work(&[10, 11]), &saturated("all"), &HashSet::new(), &BTreeSet::new(), &BTreeSet::new(), &Config::default());
        assert_eq!(housekeeper.in_background(), 2);
    }

    #[test]
    fn saturated_performance_cores_move_agent_work_only_while_they_read_saturated_and_leave_idle_work_out_afterward() {
        let mut housekeeper = Housekeeper::new(true);
        let idle = HashSet::from([11]);
        let config = Config::default();
        housekeeper.tend(&work(&[10, 11]), &saturated("performance"), &idle, &BTreeSet::new(), &BTreeSet::new(), &config);
        let while_saturated = housekeeper.in_background();
        housekeeper.tend(&work(&[10, 11]), &calm(), &idle, &BTreeSet::new(), &BTreeSet::new(), &config);
        assert_eq!((while_saturated, housekeeper.in_background()), (2, 0));
        assert_eq!(housekeeper.mode, Mode::FullSpeed);
    }

    #[test]
    fn saturated_efficiency_cores_leave_all_agent_work_alone_when_memory_and_heat_are_calm() {
        let mut housekeeper = Housekeeper::new(true);
        let idle = HashSet::from([11]);
        housekeeper.tend(&work(&[10, 11]), &saturated("efficiency"), &idle, &BTreeSet::new(), &BTreeSet::new(), &Config::default());
        assert_eq!(housekeeper.in_background(), 0);
        assert_eq!(housekeeper.mode, Mode::FullSpeed);
    }

    #[test]
    fn saturated_performance_cores_move_busy_agent_work_to_the_background_only_while_they_read_saturated() {
        let mut housekeeper = Housekeeper::new(true);
        let busy = work(&[10, 11]);
        let config = Config::default();
        housekeeper.tend(&busy, &saturated("performance"), &HashSet::new(), &BTreeSet::new(), &BTreeSet::new(), &config);
        let while_saturated = housekeeper.in_background();
        housekeeper.tend(&busy, &saturated("efficiency"), &HashSet::new(), &BTreeSet::new(), &BTreeSet::new(), &config);
        assert_eq!((while_saturated, housekeeper.in_background()), (2, 0));
    }

    #[test]
    fn heat_keeps_busy_agent_work_in_the_background_until_a_calm_minute_passes() {
        let mut housekeeper = Housekeeper::new(true);
        let busy = work(&[10, 11]);
        let config = Config::default();
        let hot = Snapshot { thermal: Stress::Elevated, ..calm() };
        housekeeper.tend(&busy, &hot, &HashSet::new(), &BTreeSet::new(), &BTreeSet::new(), &config);
        housekeeper.tend(&busy, &calm(), &HashSet::new(), &BTreeSet::new(), &BTreeSet::new(), &config);
        assert_eq!(housekeeper.in_background(), 2);
    }

    #[test]
    fn work_moved_while_heat_cools_down_is_logged_as_cooling_and_not_as_saturated_cores() {
        let cooling = background_message(Stress::Calm, true, false, 2, 2, RELEASE);
        let saturated = background_message(Stress::Calm, true, true, 2, 2, RELEASE);
        assert!(cooling.starts_with("still cooling down: 2 agent processes"), "{cooling}");
        assert!(saturated.starts_with("performance cores saturated: 2 agent processes"), "{saturated}");
    }

    #[test]
    fn a_background_transition_with_no_priority_change_says_the_work_was_already_backgrounded() {
        let message = background_message(Stress::Elevated, true, false, 0, 94, RELEASE);
        assert_eq!(message, "pressure elevated: 94 agent processes were already in the background; no priority changed");
    }

    #[test]
    fn work_released_while_memory_is_still_tight_is_not_blamed_on_calm_performance_cores() {
        let background = Mode::Background { since: Instant::now() };
        let still_tight = full_speed_reason(background, background, RELEASE, RELEASE);
        let cores_calm = full_speed_reason(Mode::FullSpeed, Mode::FullSpeed, RELEASE, RELEASE);
        assert!(still_tight.starts_with("no agent process idle for"), "{still_tight}");
        assert_eq!(cores_calm, "performance cores calm");
    }

    fn saturated(cluster: &str) -> Snapshot {
        Snapshot { saturated_clusters: vec![cluster.to_string()], ..calm() }
    }

    #[test]
    fn thrashing_memory_moves_busy_agent_work_to_the_background_only_while_it_lasts() {
        let mut housekeeper = Housekeeper::new(true);
        let busy = work(&[10, 11]);
        let config = Config::default();
        housekeeper.tend(&busy, &thrashing(), &HashSet::new(), &BTreeSet::new(), &BTreeSet::new(), &config);
        let while_thrashing = housekeeper.in_background();
        housekeeper.tend(&busy, &tight(), &HashSet::new(), &BTreeSet::new(), &BTreeSet::new(), &config);
        assert_eq!((while_thrashing, housekeeper.in_background()), (2, 0));
    }

    #[test]
    fn memory_spilling_to_swap_below_the_thrashing_rate_moves_busy_agent_work_only_while_it_spills() {
        let mut housekeeper = Housekeeper::new(true);
        let busy = work(&[10, 11]);
        let config = Config::default();
        let spilling = Snapshot { swapping: Swapping { in_mb_per_second: 0.0, out_mb_per_second: 145.0 }, ..tight() };
        housekeeper.tend(&busy, &spilling, &HashSet::new(), &BTreeSet::new(), &BTreeSet::new(), &config);
        let while_spilling = housekeeper.in_background();
        housekeeper.tend(&busy, &tight(), &HashSet::new(), &BTreeSet::new(), &BTreeSet::new(), &config);
        assert_eq!((while_spilling, housekeeper.in_background()), (2, 0));
    }

    #[test]
    fn jobs_waiting_their_turn_stay_in_the_background_between_thrashing_readings() {
        let mut housekeeper = Housekeeper::new(true);
        let waiting_their_turn = BTreeSet::from([12]);
        let config = Config::default();
        housekeeper.tend(&work(&[10, 11, 12]), &tight(), &HashSet::new(), &BTreeSet::new(), &waiting_their_turn, &config);
        assert_eq!(housekeeper.in_background(), 1);
    }

    fn thrashing() -> Snapshot {
        Snapshot {
            memory: Stress::Elevated,
            repacked_megabytes_per_second: 1609.0,
            swapping: Swapping { in_mb_per_second: 30.0, out_mb_per_second: 240.0 },
            ..calm()
        }
    }

    fn tight() -> Snapshot {
        Snapshot { memory: Stress::Elevated, repacked_megabytes_per_second: 40.0, ..calm() }
    }

    #[test]
    fn a_compressor_burst_that_spills_nothing_to_swap_leaves_busy_agent_work_at_full_speed() {
        let mut housekeeper = Housekeeper::new(true);
        let burst = Snapshot { memory: Stress::Elevated, repacked_megabytes_per_second: 1725.0, ..calm() };
        housekeeper.tend(&work(&[10, 11]), &burst, &HashSet::new(), &BTreeSet::new(), &BTreeSet::new(), &Config::default());
        assert_eq!(housekeeper.in_background(), 0);
    }

    #[test]
    fn tight_memory_that_is_not_thrashing_leaves_busy_agent_work_at_full_speed() {
        let mut housekeeper = Housekeeper::new(true);
        let tight = Snapshot { memory: Stress::Elevated, repacked_megabytes_per_second: 40.0, ..calm() };
        housekeeper.tend(&work(&[10, 11]), &tight, &HashSet::new(), &BTreeSet::new(), &BTreeSet::new(), &Config::default());
        assert!(matches!(housekeeper.mode, Mode::Background { .. }));
        assert_eq!(housekeeper.in_background(), 0);
    }

    fn calm() -> Snapshot {
        Snapshot {
            memory: Stress::Calm,
            repacked_megabytes_per_second: 0.0,
            swapping: Swapping::default(),
            thermal: Stress::Calm,
            saturated_clusters: Vec::new(),
            processes: Vec::new(),
        }
    }
}
