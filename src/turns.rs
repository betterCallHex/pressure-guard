pub mod replay;

use crate::config::Config;
use crate::system::{self, AgentWork, MemoryUse, Probe, Snapshot, Stress};
use crate::friendly_duration;
use crate::journal::{log, record};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

const QUIET_RUNNER_LENDS_ITS_TURN_AFTER: Duration = Duration::from_millis(900);
const QUIET_RUNNER_LOSES_ITS_TURN_AFTER: Duration = Duration::from_secs(3);
const SCAN_INTERVAL: Duration = Duration::from_secs(1);
const EVERYONE_WAITING_GETS_A_TURN_WITHIN: Duration = Duration::from_secs(20);
const SETTLES_AFTER_HOLDING: Duration = Duration::from_secs(3);
const TURNS_TO_SETTLE_AFTER_RESUMING: u32 = 3;
const FAR_HEAVIER_THAN_THE_LIGHTEST: u64 = 2;

pub struct Turns {
    dry_run: bool,
    rota: Option<Rota>,
    held: BTreeSet<u32>,
    resumed_at: BTreeMap<u32, Instant>,
    short: bool,
    left_running_bytes: u64,
    ledger: Ledger,
    last_waits: Option<Waits>,
}

struct Waits {
    ended: Instant,
    held: BTreeMap<u32, Duration>,
}

#[derive(Debug, Default)]
struct Ledger {
    jobs: BTreeMap<u32, JobRecord>,
    recorded_at: Option<Instant>,
}

#[derive(Debug, Clone, PartialEq)]
struct JobRecord {
    name: String,
    held: Duration,
    waited_for_this_turn: Duration,
    turn: Option<TurnRecord>,
    resident_bytes: u64,
    peak_footprint_bytes: u64,
    peak_resident_bytes: u64,
    ended_while_held: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct TurnRecord {
    started: Instant,
    resident_bytes: u64,
    lent: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct Rota {
    queue: Vec<u32>,
    running_at_once: usize,
    lent: usize,
    since: Instant,
    turn_started: Instant,
    settled_from: Instant,
    roomy_since: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Memory {
    Short,
    Churning,
    Roomy,
    Calm,
}

#[derive(Debug, Default)]
struct Jobs {
    alive: BTreeSet<u32>,
    heavy: Vec<u32>,
    held: BTreeSet<u32>,
    pausing: BTreeSet<u32>,
    gone_quiet: BTreeSet<u32>,
    cold: BTreeSet<u32>,
    just_waited: BTreeMap<u32, Duration>,
}

#[derive(Debug, Clone, Copy)]
struct BusyJob {
    pid: u32,
    memory: MemoryUse,
}

pub struct Activity {
    pub active: HashSet<u32>,
    pub idle_for: HashMap<u32, Duration>,
}

impl Turns {
    pub fn new(dry_run: bool) -> Turns {
        Turns {
            dry_run,
            rota: None,
            held: BTreeSet::new(),
            resumed_at: BTreeMap::new(),
            short: false,
            left_running_bytes: 0,
            ledger: Ledger::default(),
            last_waits: None,
        }
    }

    pub fn recover_from_previous_run(&self, config: &Config) {
        if self.dry_run {
            return;
        }
        let resumed = resume_work_left_held(config);
        if resumed > 0 {
            log(
                "turns_recovered",
                &format!("resumed {resumed} agent jobs left waiting their turn by a previous run"),
                json!({ "resumed": resumed }),
            );
        }
    }

    pub fn tend(&mut self, work: &AgentWork, snapshot: &Snapshot, activity: Activity, probe: &Probe, config: &Config) {
        let memory = memory_reading(snapshot, config);
        self.short = config.turn().is_some() && memory == Memory::Short;
        let Some(turn) = config.turn().filter(|_| self.short || self.rota.is_some()) else {
            self.stop();
            return;
        };
        let now = Instant::now();
        let ended = self.ended_while_held();
        let before = self.rota.take();
        let in_rota: BTreeSet<u32> = before.iter().flat_map(|rota| rota.queue.iter().copied()).collect();
        let busy = busy_jobs(work, &activity.active, &self.held, probe, config);
        let jobs = Jobs {
            alive: work.everything.iter().copied().collect(),
            heavy: heavy_jobs(&busy, &in_rota, config),
            held: self.held.clone(),
            pausing: self.quiet_runners(&activity.idle_for, QUIET_RUNNER_LENDS_ITS_TURN_AFTER, now),
            gone_quiet: self.quiet_runners(&activity.idle_for, QUIET_RUNNER_LOSES_ITS_TURN_AFTER, now),
            cold: self.cold_runners(&in_rota, |pid| probe.memory_use(pid), settling_time(turn), now, config),
            just_waited: self.waits_ended_within(turn, now),
        };
        let after = next_rota(before.clone(), &jobs, memory, turn, now);
        let queue = after.as_ref().map_or(&[][..], |rota| &rota.queue);
        self.ledger.record(queue, &self.held, now, system::process_name, |pid| probe.memory_use(pid));
        for pid in ended {
            announce_ended(pid, self.ledger.mark_ended(pid));
        }
        for turn in before.iter().flat_map(|before| self.ledger.end_turns(before, after.as_ref(), &jobs, now)) {
            record("turn_taken", turn);
        }
        if let Some(rota) = &after {
            self.ledger.start_turns(rota, now);
        }
        let left_running: Vec<BusyJob> = busy.into_iter().filter(|job| !queue.contains(&job.pid)).collect();
        self.left_running_bytes = left_running.iter().map(|job| job.memory.footprint_bytes).sum();
        announce(before.as_ref(), after.as_ref(), &left_running, snapshot, probe, turn, &self.ledger);
        self.hold_only(after.as_ref().map(|rota| rota.waiting().iter().copied().collect()).unwrap_or_default());
        self.rota = after;
        if self.rota.is_none() {
            self.stop();
        }
    }

    pub fn stop(&mut self) {
        self.hold_only(BTreeSet::new());
        self.resumed_at.clear();
        self.rota = None;
        self.left_running_bytes = 0;
        let ledger = std::mem::take(&mut self.ledger);
        if !ledger.jobs.is_empty() {
            let held = ledger.jobs.into_iter().map(|(pid, job)| (pid, job.held)).filter(|(_, held)| !held.is_zero());
            self.last_waits = Some(Waits { ended: Instant::now(), held: held.collect() });
        }
    }

    pub fn left_running_bytes(&self) -> u64 {
        self.left_running_bytes
    }

    pub fn taking_their_turn(&self) -> BTreeSet<u32> {
        self.rota.as_ref().map(|rota| rota.running().iter().copied().collect()).unwrap_or_default()
    }

    pub fn waiting_their_turn(&self) -> BTreeSet<u32> {
        self.held.clone()
    }

    pub fn scan_interval(&self) -> Option<Duration> {
        (self.short || self.rota.is_some()).then_some(SCAN_INTERVAL)
    }

    fn waits_ended_within(&self, window: Duration, now: Instant) -> BTreeMap<u32, Duration> {
        self.last_waits
            .iter()
            .filter(|waits| now.saturating_duration_since(waits.ended) < window)
            .flat_map(|waits| waits.held.clone())
            .collect()
    }

    fn ended_while_held(&self) -> Vec<u32> {
        self.held.iter().copied().filter(|pid| !system::is_alive(*pid)).collect()
    }

    fn quiet_runners(&self, idle_for: &HashMap<u32, Duration>, at_least: Duration, now: Instant) -> BTreeSet<u32> {
        let resumed_long_enough_ago =
            |pid: &u32| self.resumed_at.get(pid).is_none_or(|resumed_at| now - *resumed_at >= SCAN_INTERVAL + at_least);
        idle_for
            .iter()
            .filter(|(pid, idle)| **idle >= at_least && !self.held.contains(pid) && resumed_long_enough_ago(pid))
            .map(|(pid, _)| *pid)
            .collect()
    }

    fn cold_runners(
        &self,
        in_rota: &BTreeSet<u32>,
        memory_use: impl Fn(u32) -> Option<MemoryUse>,
        settle: Duration,
        now: Instant,
        config: &Config,
    ) -> BTreeSet<u32> {
        in_rota
            .difference(&self.held)
            .copied()
            .filter(|pid| self.resumed_at.get(pid).is_none_or(|resumed_at| now - *resumed_at >= settle))
            .filter(|pid| memory_use(*pid).is_some_and(|memory| config.is_cold(memory)))
            .collect()
    }

    fn hold_only(&mut self, waiting: BTreeSet<u32>) {
        let now = Instant::now();
        self.resumed_at.extend(self.held.difference(&waiting).map(|pid| (*pid, now)));
        if self.dry_run {
            self.held = waiting;
            return;
        }
        for pid in self.held.difference(&waiting) {
            let _ = system::resume(*pid);
        }
        self.held = waiting.into_iter().filter(|pid| system::is_held(*pid) || system::hold(*pid).is_ok()).collect();
    }
}

impl Ledger {
    fn record(
        &mut self,
        queue: &[u32],
        held: &BTreeSet<u32>,
        now: Instant,
        name: impl Fn(u32) -> String,
        memory_use: impl Fn(u32) -> Option<MemoryUse>,
    ) {
        let since_last = self.recorded_at.map_or(Duration::ZERO, |at| now - at);
        self.recorded_at = Some(now);
        let jobs: BTreeSet<u32> = queue.iter().chain(held).copied().collect();
        for pid in jobs {
            let job = self.jobs.entry(pid).or_insert_with(|| JobRecord {
                name: name(pid),
                held: Duration::ZERO,
                waited_for_this_turn: Duration::ZERO,
                turn: None,
                resident_bytes: 0,
                peak_footprint_bytes: 0,
                peak_resident_bytes: 0,
                ended_while_held: false,
            });
            let memory = memory_use(pid).unwrap_or_default();
            job.resident_bytes = memory.resident_bytes;
            job.peak_footprint_bytes = job.peak_footprint_bytes.max(memory.footprint_bytes);
            job.peak_resident_bytes = job.peak_resident_bytes.max(memory.resident_bytes);
            if held.contains(&pid) {
                job.held += since_last;
                job.waited_for_this_turn += since_last;
            }
        }
    }

    fn end_turns(&mut self, before: &Rota, after: Option<&Rota>, jobs: &Jobs, now: Instant) -> Vec<Value> {
        let running = after.map_or(&[][..], Rota::running);
        self.jobs
            .iter_mut()
            .filter(|(pid, _)| !running.contains(pid))
            .filter_map(|(pid, job)| {
                let turn = job.turn.take()?;
                let waited = std::mem::take(&mut job.waited_for_this_turn);
                Some(json!({
                    "pid": pid,
                    "name": job.name,
                    "waited_seconds": whole_seconds(waited),
                    "ran_seconds": whole_seconds(now - turn.started),
                    "resident_mb_at_start": turn.resident_bytes >> 20,
                    "resident_mb_at_end": job.resident_bytes >> 20,
                    "lent": turn.lent,
                    "ended": why_the_turn_ended(*pid, before, after, jobs),
                }))
            })
            .collect()
    }

    fn start_turns(&mut self, rota: &Rota, now: Instant) {
        for (place, pid) in rota.running().iter().enumerate() {
            let Some(job) = self.jobs.get_mut(pid) else {
                continue;
            };
            let resident_bytes = job.resident_bytes;
            job.turn.get_or_insert(TurnRecord { started: now, resident_bytes, lent: place >= rota.running_at_once });
        }
    }

    fn mark_ended(&mut self, pid: u32) -> Option<&JobRecord> {
        let job = self.jobs.get_mut(&pid)?;
        job.ended_while_held = true;
        Some(job)
    }

    fn longest_held_first(&self) -> Vec<(u32, &JobRecord)> {
        let mut jobs: Vec<(u32, &JobRecord)> = self.jobs.iter().map(|(pid, job)| (*pid, job)).collect();
        jobs.sort_by_key(|(pid, job)| (std::cmp::Reverse(job.held), *pid));
        jobs
    }
}

fn why_the_turn_ended(pid: u32, before: &Rota, after: Option<&Rota>, jobs: &Jobs) -> &'static str {
    if !jobs.alive.contains(&pid) {
        return "exited";
    }
    if jobs.gone_quiet.contains(&pid) {
        return "quiet";
    }
    let Some(after) = after else {
        return "memory_has_room";
    };
    if !after.queue.contains(&pid) {
        return "cold";
    }
    if after.running_at_once < before.running_at_once {
        return "narrowed";
    }
    if after.turn_started != before.turn_started { "turn_over" } else { "lender_woke" }
}

fn whole_seconds(duration: Duration) -> u64 {
    (duration + Duration::from_millis(500)).as_secs()
}

pub fn resume_work_left_held(config: &Config) -> usize {
    let held = system::held_agent_work(config);
    for pid in &held {
        let _ = system::resume(*pid);
    }
    held.len()
}

pub fn status_report(config: &Config) -> Option<String> {
    let held = system::held_agent_work(config);
    let noun = if held.len() == 1 { "job waits" } else { "jobs wait" };
    let names: Vec<String> = held.iter().map(|pid| format!("{} ({pid})", system::process_name(*pid))).collect();
    (!held.is_empty()).then(|| {
        format!("{} memory-heavy agent {noun} for a turn while memory is short: {}", held.len(), names.join(", "))
    })
}

fn is_short(snapshot: &Snapshot, config: &Config) -> bool {
    snapshot.memory == Stress::Critical
        || snapshot.is_thrashing(config)
        || (snapshot.memory == Stress::Elevated && config.is_spilling(snapshot.swapping))
}

fn busy_jobs(
    work: &AgentWork,
    active: &HashSet<u32>,
    held: &BTreeSet<u32>,
    probe: &Probe,
    config: &Config,
) -> Vec<BusyJob> {
    let agents: BTreeSet<u32> = work.agents.iter().map(|(pid, _)| *pid).collect();
    work
        .everything
        .iter()
        .filter(|pid| !agents.contains(pid) && (active.contains(pid) || held.contains(pid)))
        .filter_map(|pid| Some(BusyJob { pid: *pid, memory: probe.memory_use(*pid)? }))
        .filter(|job| config.takes_turns_from(job.memory.footprint_bytes) && !system::started_by_an_interactive_shell(job.pid))
        .collect()
}

fn heavy_jobs(busy: &[BusyJob], in_rota: &BTreeSet<u32>, config: &Config) -> Vec<u32> {
    let mut jobs: Vec<(u64, u32)> = busy
        .iter()
        .filter(|job| in_rota.contains(&job.pid) || !config.is_cold(job.memory))
        .map(|job| (job.memory.footprint_bytes, job.pid))
        .collect();
    jobs.sort_by(|left, right| right.cmp(left));
    heaviest_that_suffice(&jobs, in_rota, config).iter().map(|(_, pid)| *pid).collect()
}

fn heaviest_that_suffice<'a>(
    heaviest_first: &'a [(u64, u32)],
    in_rota: &BTreeSet<u32>,
    config: &Config,
) -> &'a [(u64, u32)] {
    let far_heavier =
        heaviest_first.partition_point(|(footprint, _)| config.takes_turns_from(footprint / FAR_HEAVIER_THAN_THE_LIGHTEST));
    if far_heavier < 2 {
        return heaviest_first;
    }
    let mut beside_the_rota = 0;
    let left_running = heaviest_first[far_heavier..]
        .iter()
        .rev()
        .take_while(|(footprint, pid)| {
            beside_the_rota += if in_rota.contains(pid) { 0 } else { *footprint };
            config.may_run_beside_the_rota(beside_the_rota)
        })
        .count();
    &heaviest_first[..heaviest_first.len() - left_running]
}

fn memory_reading(snapshot: &Snapshot, config: &Config) -> Memory {
    if is_short(snapshot, config) {
        return Memory::Short;
    }
    if config.is_repacking(snapshot.repacked_megabytes_per_second) || config.is_spilling(snapshot.swapping) {
        return Memory::Churning;
    }
    if snapshot.memory == Stress::Calm { Memory::Calm } else { Memory::Roomy }
}

fn next_rota(rota: Option<Rota>, jobs: &Jobs, memory: Memory, turn: Duration, now: Instant) -> Option<Rota> {
    let short = memory == Memory::Short;
    let Some(mut rota) = rota else {
        return (short && jobs.heavy.len() > 1).then(|| Rota::starting(&longest_waiters_first(jobs), now));
    };
    rota.queue = rota.queue_with(jobs, short);
    rota.lent = 0;
    match (memory, now >= rota.settled_from) {
        (Memory::Short, true) => rota.narrow(now),
        (Memory::Roomy, _) => rota.widen(settling_time(turn), now),
        (Memory::Calm, _) => rota.widen(settling_time(turn).min(SETTLES_AFTER_HOLDING), now),
        _ => rota.roomy_since = None,
    }
    if !short && rota.waiting().is_empty() {
        return None;
    }
    rota.pass_the_turn(jobs, turn, now);
    rota.let_cold_jobs_run(jobs);
    rota.lend_a_pausing_runners_turn(jobs);
    Some(rota)
}

fn longest_waiters_first(jobs: &Jobs) -> Vec<u32> {
    let mut queue = jobs.heavy.clone();
    queue.sort_by_key(|pid| std::cmp::Reverse(jobs.just_waited.get(pid).copied().unwrap_or_default()));
    queue
}

impl Rota {
    fn starting(queue: &[u32], now: Instant) -> Rota {
        Rota {
            queue: queue.to_vec(),
            running_at_once: half(queue.len()),
            lent: 0,
            since: now,
            turn_started: now,
            settled_from: now + SETTLES_AFTER_HOLDING,
            roomy_since: None,
        }
    }

    fn running(&self) -> &[u32] {
        &self.queue[..(self.running_at_once + self.lent).min(self.queue.len())]
    }

    fn waiting(&self) -> &[u32] {
        &self.queue[self.running().len()..]
    }

    fn queue_with(&self, jobs: &Jobs, short: bool) -> Vec<u32> {
        let staying = self
            .queue
            .iter()
            .enumerate()
            .filter(|(place, pid)| {
                let keeps_its_turn = *place < self.running().len() && !jobs.gone_quiet.contains(pid);
                jobs.alive.contains(pid) && (keeps_its_turn || jobs.held.contains(pid) || jobs.heavy.contains(pid))
            })
            .map(|(_, pid)| pid);
        let arriving = jobs.heavy.iter().filter(|pid| short && !self.queue.contains(pid));
        staying.chain(arriving).copied().collect()
    }

    fn narrow(&mut self, now: Instant) {
        self.roomy_since = None;
        self.running_at_once = half(self.running().len());
        self.settled_from = now + SETTLES_AFTER_HOLDING;
    }

    fn widen(&mut self, settle: Duration, now: Instant) {
        let roomy_since = *self.roomy_since.get_or_insert(now);
        if now - roomy_since < settle {
            return;
        }
        self.running_at_once *= 2;
        self.roomy_since = Some(now);
        self.settled_from = now + settle;
    }

    fn pass_the_turn(&mut self, jobs: &Jobs, turn: Duration, now: Instant) {
        if self.waiting().is_empty() {
            self.turn_started = now;
            return;
        }
        if now - self.turn_started < self.turn_length(turn) {
            return;
        }
        let had_their_turn: Vec<u32> = self.queue.drain(..self.running_at_once).collect();
        self.queue.extend(had_their_turn.into_iter().filter(|pid| !jobs.gone_quiet.contains(pid)));
        self.turn_started = now;
        self.settled_from = now + settling_time(turn);
    }

    fn turn_length(&self, longest: Duration) -> Duration {
        let turns_until_the_last_in_line = self.waiting().len().div_ceil(self.running_at_once) as u32;
        (EVERYONE_WAITING_GETS_A_TURN_WITHIN / turns_until_the_last_in_line).clamp(settling_time(longest), longest)
    }

    fn let_cold_jobs_run(&mut self, jobs: &Jobs) {
        let waiting = self.queue.split_off(self.running().len());
        self.queue.extend(waiting.into_iter().filter(|pid| !jobs.cold.contains(pid)));
    }

    fn lend_a_pausing_runners_turn(&mut self, jobs: &Jobs) {
        self.lent = usize::from(self.running().iter().any(|pid| jobs.pausing.contains(pid)));
    }
}

fn settling_time(turn: Duration) -> Duration {
    turn / TURNS_TO_SETTLE_AFTER_RESUMING
}

fn half(jobs: usize) -> usize {
    (jobs / 2).max(1)
}

fn announce(
    before: Option<&Rota>,
    after: Option<&Rota>,
    left_running: &[BusyJob],
    snapshot: &Snapshot,
    probe: &Probe,
    turn: Duration,
    ledger: &Ledger,
) {
    match (before, after) {
        (None, Some(rota)) => log(
            "turns_started",
            &format!(
                "memory is short ({}): memory-heavy agent jobs take turns, {} of {} at a time for up to {} each, so the \
                 Mac stops swapping; every job still runs to the end",
                shortage(snapshot),
                rota.running_at_once.min(rota.queue.len()),
                rota.queue.len(),
                friendly_duration(turn),
            ),
            json!({
                "memory_pressure": snapshot.memory.label(),
                "repacked_mb_per_second": snapshot.repacked_megabytes_per_second.round(),
                "turn_seconds": turn.as_secs(),
                "running": describe_jobs(rota.running(), probe),
                "waiting": describe_jobs(rota.waiting(), probe),
                "left_running": describe_left_running(left_running),
            }),
        ),
        (Some(earlier), Some(rota)) if earlier.running_at_once != rota.running_at_once => log(
            "turns_resized",
            &format!(
                "memory-heavy agent jobs running at a time: {}, waiting their turn: {}",
                rota.running().len(),
                rota.waiting().len(),
            ),
            json!({
                "memory_pressure": snapshot.memory.label(),
                "repacked_mb_per_second": snapshot.repacked_megabytes_per_second.round(),
                "swapped": snapshot.swapping,
                "running": describe_jobs(rota.running(), probe),
                "waiting": describe_jobs(rota.waiting(), probe),
                "left_running": describe_left_running(left_running),
            }),
        ),
        (Some(earlier), None) => log(
            "turns_ended",
            &format!(
                "memory has room again: agent jobs stopped taking turns after {}{}",
                friendly_duration(earlier.since.elapsed()),
                longest_wait(ledger),
            ),
            json!({ "after_seconds": earlier.since.elapsed().as_secs(), "jobs": describe_ledger(ledger) }),
        ),
        _ => {}
    }
}

fn announce_ended(pid: u32, job: Option<&JobRecord>) {
    let name = job.map_or_else(|| "an agent job".to_string(), |job| job.name.clone());
    let held = job.map_or(Duration::ZERO, |job| job.held);
    log(
        "turn_job_ended",
        &format!(
            "{name} ({pid}) ended while it waited its turn, after {} held: a held job cannot run, so something else \
             ended it, such as a timeout in whatever started it",
            friendly_duration(held),
        ),
        json!({
            "pid": pid,
            "name": name,
            "held_seconds": held.as_secs(),
            "peak_footprint_mb": job.map(|job| job.peak_footprint_bytes >> 20),
            "peak_resident_mb": job.map(|job| job.peak_resident_bytes >> 20),
        }),
    );
}

fn describe_jobs(pids: &[u32], probe: &Probe) -> Vec<Value> {
    pids.iter().map(|pid| describe_job(*pid, probe.memory_use(*pid))).collect()
}

fn describe_left_running(jobs: &[BusyJob]) -> Vec<Value> {
    jobs.iter().map(|job| describe_job(job.pid, Some(job.memory))).collect()
}

fn describe_job(pid: u32, memory: Option<MemoryUse>) -> Value {
    json!({
        "pid": pid,
        "name": system::process_name(pid),
        "footprint_mb": memory.map(|memory| memory.footprint_bytes >> 20),
        "resident_mb": memory.map(|memory| memory.resident_bytes >> 20),
    })
}

fn shortage(snapshot: &Snapshot) -> String {
    if snapshot.memory == Stress::Critical {
        return "memory pressure critical".to_string();
    }
    format!("{:.0} MB repacked a second", snapshot.repacked_megabytes_per_second)
}

fn longest_wait(ledger: &Ledger) -> String {
    match ledger.longest_held_first().first() {
        Some((pid, job)) if !job.held.is_zero() => {
            format!("; the longest wait was {} ({pid}), {}", job.name, friendly_duration(job.held))
        }
        _ => String::new(),
    }
}

fn describe_ledger(ledger: &Ledger) -> Vec<Value> {
    ledger
        .longest_held_first()
        .into_iter()
        .map(|(pid, job)| {
            json!({
                "pid": pid,
                "name": job.name,
                "held_seconds": job.held.as_secs(),
                "peak_footprint_mb": job.peak_footprint_bytes >> 20,
                "peak_resident_mb": job.peak_resident_bytes >> 20,
                "ended_while_held": job.ended_while_held,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::Swapping;

    const TURN: Duration = Duration::from_secs(10);

    fn jobs(heavy: &[u32], held: &[u32]) -> Jobs {
        Jobs {
            alive: heavy.iter().chain(held).copied().collect(),
            heavy: heavy.to_vec(),
            held: held.iter().copied().collect(),
            pausing: BTreeSet::new(),
            gone_quiet: BTreeSet::new(),
            cold: BTreeSet::new(),
            just_waited: BTreeMap::new(),
        }
    }

    fn using(footprint_megabytes: u64, resident_megabytes: u64) -> MemoryUse {
        MemoryUse { footprint_bytes: footprint_megabytes << 20, resident_bytes: resident_megabytes << 20 }
    }

    fn held_by(rota: &Rota) -> Vec<u32> {
        rota.waiting().to_vec()
    }

    #[test]
    fn nothing_takes_turns_while_memory_has_room() {
        assert_eq!(next_rota(None, &jobs(&[10, 11, 12, 13], &[]), Memory::Roomy, TURN, Instant::now()), None);
    }

    #[test]
    fn a_shortage_lets_half_the_heavy_jobs_run_and_holds_the_lighter_half() {
        let rota = next_rota(None, &jobs(&[10, 11, 12, 13], &[]), Memory::Short, TURN, Instant::now()).unwrap();
        assert_eq!((rota.running_at_once, held_by(&rota)), (2, vec![12, 13]));
    }

    #[test]
    fn when_turns_start_again_soon_those_that_waited_longest_run_first() {
        let waited = [(12, 5), (13, 9)].map(|(pid, seconds)| (pid, Duration::from_secs(seconds)));
        let restarted = Jobs { just_waited: BTreeMap::from(waited), ..jobs(&[10, 11, 12, 13], &[]) };
        let rota = next_rota(None, &restarted, Memory::Short, TURN, Instant::now()).unwrap();
        assert_eq!((rota.running(), rota.waiting()), (&[13, 12][..], &[10, 11][..]));
    }

    #[test]
    fn waits_are_remembered_for_one_turn_after_turns_end_through_the_calm_scans_between() {
        let start = Instant::now();
        let mut turns = Turns::new(true);
        let name = |pid: u32| format!("job {pid}");
        turns.ledger.record(&[10, 11], &BTreeSet::from([11]), start, name, |_| None);
        turns.ledger.record(&[10, 11], &BTreeSet::from([11]), start + Duration::from_secs(8), name, |_| None);
        turns.stop();
        turns.stop();
        let ended = Instant::now();
        let after = |seconds| turns.waits_ended_within(TURN, ended + Duration::from_secs(seconds));
        assert_eq!(after(5), BTreeMap::from([(11, Duration::from_secs(8))]));
        assert_eq!(after(11), BTreeMap::new());
    }

    #[test]
    fn lighter_jobs_take_turns_only_while_fewer_than_two_far_heavier_ones_can() {
        let config = Config::default();
        let taking_turns = |megabytes: &[u64]| {
            let jobs: Vec<(u64, u32)> = megabytes.iter().zip(10..).map(|(size, pid)| (size << 20, pid)).collect();
            heaviest_that_suffice(&jobs, &BTreeSet::new(), &config).len()
        };
        assert_eq!(taking_turns(&[1900, 512, 511, 300, 270]), 2);
        assert_eq!(taking_turns(&[1900, 511, 300, 270]), 4);
        assert_eq!(taking_turns(&[400, 300, 270]), 3);
        assert_eq!(taking_turns(&[]), 0);
    }

    fn two_dev_servers_beside_fourteen_type_checks() -> Vec<BusyJob> {
        let dev_servers = [(10, using(1400, 900)), (11, using(1200, 900))];
        let type_checks = (20..34).map(|pid| (pid, using(490, 490)));
        dev_servers.into_iter().chain(type_checks).map(|(pid, memory)| BusyJob { pid, memory }).collect()
    }

    #[test]
    fn lighter_jobs_run_beside_the_rota_only_while_they_hold_2_gigabytes_or_less_together() {
        let busy = two_dev_servers_beside_fourteen_type_checks();
        let queued = heavy_jobs(&busy, &BTreeSet::new(), &Config::default());
        let left_running: Vec<u32> = busy.iter().map(|job| job.pid).filter(|pid| !queued.contains(pid)).collect();
        assert_eq!(left_running, [20, 21, 22, 23]);
    }

    #[test]
    fn lighter_jobs_already_in_the_rota_do_not_count_among_those_running_beside_it() {
        let busy = two_dev_servers_beside_fourteen_type_checks();
        let in_rota: BTreeSet<u32> = [10, 11].into_iter().chain(20..30).collect();
        let queued = heavy_jobs(&busy, &in_rota, &Config::default());
        assert!((30..34).all(|pid| !queued.contains(&pid)), "{queued:?}");
    }

    #[test]
    fn a_dev_server_with_its_memory_swapped_out_neither_queues_nor_counts_among_the_far_heavier() {
        let idle_dev_servers = [(10, using(1428, 19)), (11, using(1170, 127))];
        let builds = [(12, using(900, 850)), (13, using(300, 128))];
        let busy: Vec<BusyJob> =
            idle_dev_servers.into_iter().chain(builds).map(|(pid, memory)| BusyJob { pid, memory }).collect();
        assert_eq!(heavy_jobs(&busy, &BTreeSet::new(), &Config::default()), [12, 13]);
    }

    #[test]
    fn a_job_already_in_the_rota_ranks_by_its_footprint_however_little_the_hold_left_resident() {
        let shrunk_while_held = [(10, using(1400, 20)), (11, using(900, 30))];
        let lighter = (12, using(300, 300));
        let busy: Vec<BusyJob> =
            shrunk_while_held.into_iter().chain([lighter]).map(|(pid, memory)| BusyJob { pid, memory }).collect();
        assert_eq!(heavy_jobs(&busy, &BTreeSet::from([10, 11]), &Config::default()), [10, 11]);
    }

    #[test]
    fn a_cold_job_finishes_its_turn_and_then_runs_on_instead_of_queueing_again() {
        let start = Instant::now();
        let rota = Rota { running_at_once: 1, settled_from: start + TURN * 2, ..Rota::starting(&[10, 11, 12], start) };
        let runner_is_cold = Jobs { cold: BTreeSet::from([10]), ..jobs(&[10], &[11, 12]) };
        let mid_turn = next_rota(Some(rota.clone()), &runner_is_cold, Memory::Short, TURN, start + Duration::from_secs(1)).unwrap();
        let after_the_turn = next_rota(Some(rota), &runner_is_cold, Memory::Short, TURN, start + TURN).unwrap();
        assert_eq!((mid_turn.queue, after_the_turn.queue), (vec![10, 11, 12], vec![11, 12]));
    }

    #[test]
    fn narrowing_holds_the_runners_that_use_memory_and_lets_cold_ones_run_on() {
        let start = Instant::now();
        let rota = Rota { running_at_once: 4, ..Rota::starting(&[10, 11, 12, 13, 14], start) };
        let one_is_cold = Jobs { cold: BTreeSet::from([12]), ..jobs(&[10, 11, 12, 13], &[14]) };
        let narrowed = next_rota(Some(rota), &one_is_cold, Memory::Short, TURN, start + SETTLES_AFTER_HOLDING).unwrap();
        assert_eq!((narrowed.running().to_vec(), held_by(&narrowed)), (vec![10, 11], vec![13, 14]));
    }

    #[test]
    fn a_lone_heavy_job_is_never_held() {
        let start = Instant::now();
        assert_eq!(next_rota(None, &jobs(&[10], &[]), Memory::Short, TURN, start), None);
        let last_one_left = Rota { running_at_once: 1, ..Rota::starting(&[10], start) };
        let later = next_rota(Some(last_one_left), &jobs(&[10], &[]), Memory::Short, TURN, start + Duration::from_secs(60)).unwrap();
        assert_eq!((later.running_at_once, held_by(&later)), (1, vec![]));
    }

    #[test]
    fn while_the_shortage_lasts_fewer_jobs_run_at_once_down_to_one() {
        let start = Instant::now();
        let all = [10, 11, 12, 13, 14, 15, 16, 17];
        let mut rota = next_rota(None, &jobs(&all, &[]), Memory::Short, TURN, start).unwrap();
        let mut running = vec![rota.running_at_once];
        for second in 1..=9 {
            let held = held_by(&rota);
            let busy: Vec<u32> = all.iter().copied().filter(|pid| !held.contains(pid)).collect();
            rota = next_rota(Some(rota), &jobs(&busy, &held), Memory::Short, TURN, start + Duration::from_secs(second)).unwrap();
            running.push(rota.running_at_once);
        }
        assert_eq!(running, [4, 4, 4, 2, 2, 2, 1, 1, 1, 1]);
    }

    #[test]
    fn every_job_gets_a_turn_and_none_waits_longer_than_the_others_run() {
        let start = Instant::now();
        let all = [10, 11, 12];
        let mut rota = Rota { running_at_once: 1, ..Rota::starting(&all, start) };
        let mut ran = Vec::new();
        for second in 0..30 {
            let held = held_by(&rota);
            let busy: Vec<u32> = all.iter().copied().filter(|pid| !held.contains(pid)).collect();
            rota = next_rota(Some(rota), &jobs(&busy, &held), Memory::Short, TURN, start + Duration::from_secs(second)).unwrap();
            ran.push(rota.queue[0]);
        }
        assert_eq!(ran[..10], [10; 10]);
        assert_eq!(ran[10..20], [11; 10]);
        assert_eq!(ran[20..], [12; 10]);
    }

    fn longest_pause(queued: &[u32], running_at_once: usize) -> u64 {
        let start = Instant::now();
        let turn = Duration::from_secs(30);
        let mut rota = Rota { running_at_once, ..Rota::starting(queued, start) };
        let mut paused_for: BTreeMap<u32, Duration> = BTreeMap::new();
        let mut longest = Duration::ZERO;
        for second in 0..300 {
            let held = held_by(&rota);
            paused_for = held.iter().map(|pid| (*pid, paused_for.get(pid).map_or(Duration::ZERO, |paused| *paused + SCAN_INTERVAL))).collect();
            longest = longest.max(paused_for.values().max().copied().unwrap_or_default());
            let busy: Vec<u32> = queued.iter().copied().filter(|pid| !held.contains(pid)).collect();
            rota = next_rota(Some(rota), &jobs(&busy, &held), Memory::Churning, turn, start + Duration::from_secs(second)).unwrap();
        }
        longest.as_secs()
    }

    #[test]
    fn no_job_stays_paused_long_enough_to_miss_a_30_second_test_timeout_while_twice_as_many_wait_as_run() {
        assert_eq!([longest_pause(&[10, 11], 1), longest_pause(&[10, 11, 12], 1), longest_pause(&[10, 11, 12, 13, 14, 15], 2)], [20, 20, 20]);
    }

    #[test]
    fn the_swapping_right_after_a_handover_is_not_taken_for_a_new_shortage() {
        let start = Instant::now();
        let all = [10, 11, 12, 13];
        let still_settling_until_the_handover = start + TURN + Duration::from_secs(1);
        let mut rota = Rota { running_at_once: 2, settled_from: still_settling_until_the_handover, ..Rota::starting(&all, start) };
        let mut running = Vec::new();
        for second in 1..=14 {
            let held = held_by(&rota);
            let busy: Vec<u32> = all.iter().copied().filter(|pid| !held.contains(pid)).collect();
            rota = next_rota(Some(rota), &jobs(&busy, &held), Memory::Short, TURN, start + Duration::from_secs(second)).unwrap();
            running.push((rota.queue[0], rota.running_at_once));
        }
        assert_eq!(running[8..], [(10, 2), (12, 2), (12, 2), (12, 2), (12, 2), (12, 1)]);
    }

    #[test]
    fn a_job_that_finishes_hands_its_place_to_the_next_in_line_at_once() {
        let start = Instant::now();
        let rota = Rota { running_at_once: 1, ..Rota::starting(&[10, 11, 12], start) };
        let next = next_rota(Some(rota), &jobs(&[], &[11, 12]), Memory::Short, TURN, start + Duration::from_secs(1)).unwrap();
        assert_eq!((next.queue[0], held_by(&next)), (11, vec![12]));
    }

    #[test]
    fn a_job_that_grows_heavy_during_a_shortage_joins_the_end_of_the_line() {
        let start = Instant::now();
        let rota = Rota { running_at_once: 1, ..Rota::starting(&[10, 11], start) };
        let next = next_rota(Some(rota), &jobs(&[10, 20], &[11]), Memory::Short, TURN, start + Duration::from_secs(1)).unwrap();
        assert_eq!(next.queue, [10, 11, 20]);
    }

    #[test]
    fn a_job_that_grows_heavy_while_memory_has_room_keeps_running() {
        let start = Instant::now();
        let rota = Rota { running_at_once: 1, ..Rota::starting(&[10, 11], start) };
        let next = next_rota(Some(rota), &jobs(&[10, 20], &[11]), Memory::Roomy, TURN, start + Duration::from_secs(1)).unwrap();
        assert_eq!((held_by(&next), next.queue), (vec![11], vec![10, 11]));
    }

    #[test]
    fn a_shortage_or_a_churning_compressor_starts_the_wait_for_room_over() {
        use Memory::{Churning, Roomy, Short};
        let start = Instant::now();
        let all = [10, 11, 12, 13];
        let mut rota = Rota { running_at_once: 1, settled_from: start + TURN, ..Rota::starting(&all, start) };
        let mut running = Vec::new();
        let readings = [(1, Roomy), (2, Roomy), (3, Short), (4, Roomy), (5, Roomy), (6, Churning), (8, Roomy), (12, Roomy)];
        for (second, memory) in readings {
            let held = held_by(&rota);
            let busy: Vec<u32> = all.iter().copied().filter(|pid| !held.contains(pid)).collect();
            rota = next_rota(Some(rota), &jobs(&busy, &held), memory, TURN, start + Duration::from_secs(second)).unwrap();
            running.push(rota.running_at_once);
        }
        assert_eq!(running, [1, 1, 1, 1, 1, 1, 1, 2]);
    }

    #[test]
    fn memory_has_room_only_once_the_compressor_and_swap_spill_calm_down() {
        let config = Config::default();
        let paused_spill = reading(Stress::Elevated, 6500.0, Swapping::default());
        let spilling = reading(Stress::Calm, 300.0, Swapping { in_mb_per_second: 0.0, out_mb_per_second: 40.0 });
        let calm_elevated = reading(Stress::Elevated, 250.0, Swapping::default());
        let calm_normal = reading(Stress::Calm, 250.0, Swapping::default());
        assert_eq!(memory_reading(&paused_spill, &config), Memory::Churning);
        assert_eq!(memory_reading(&spilling, &config), Memory::Churning);
        assert_eq!(memory_reading(&calm_elevated, &config), Memory::Roomy);
        assert_eq!(memory_reading(&calm_normal, &config), Memory::Calm);
    }

    #[test]
    fn normal_memory_pressure_widens_turns_faster_than_elevated_pressure() {
        let start = Instant::now();
        let turn = Duration::from_secs(30);
        let all = [10, 11, 12, 13];
        let rota = Rota { running_at_once: 1, ..Rota::starting(&all, start) };
        let after_one_sec = |memory| {
            let r = next_rota(Some(rota.clone()), &jobs(&[10], &[11, 12, 13]), memory, turn, start + Duration::from_secs(1)).unwrap();
            next_rota(Some(r), &jobs(&[10], &[11, 12, 13]), memory, turn, start + Duration::from_secs(4)).unwrap().running_at_once
        };
        assert_eq!((after_one_sec(Memory::Roomy), after_one_sec(Memory::Calm)), (1, 2));
    }

    #[test]
    fn a_runner_that_goes_quiet_gives_its_turn_to_the_next_in_line_and_a_brief_pause_does_not() {
        let start = Instant::now();
        let later = start + Duration::from_secs(5);
        let rota = Rota { running_at_once: 1, ..Rota::starting(&[10, 11], start) };
        let pausing = Jobs { alive: BTreeSet::from([10, 11]), ..jobs(&[], &[11]) };
        let quiet = Jobs { alive: BTreeSet::from([10, 11]), gone_quiet: BTreeSet::from([10]), ..jobs(&[], &[11]) };
        assert_eq!(next_rota(Some(rota.clone()), &pausing, Memory::Short, TURN, later).unwrap().queue, [10, 11]);
        assert_eq!(next_rota(Some(rota), &quiet, Memory::Short, TURN, later).unwrap().queue, [11]);
    }

    fn pausing(runners: &[u32], active: &[u32], held: &[u32]) -> Jobs {
        Jobs {
            alive: runners.iter().chain(active).chain(held).copied().collect(),
            pausing: runners.iter().copied().collect(),
            ..jobs(active, held)
        }
    }

    #[test]
    fn a_pausing_runner_lends_its_turn_to_the_next_in_line_until_it_wakes_or_leaves() {
        let start = Instant::now();
        let at = |second| start + Duration::from_secs(second);
        let rota = Rota { running_at_once: 1, ..Rota::starting(&[10, 11, 12], start) };
        let lent = next_rota(Some(rota), &pausing(&[10], &[], &[11, 12]), Memory::Short, TURN, at(4)).unwrap();
        assert_eq!((lent.running(), lent.waiting()), (&[10, 11][..], &[12][..]));
        let woken = next_rota(Some(lent.clone()), &jobs(&[10, 11], &[12]), Memory::Short, TURN, at(5)).unwrap();
        assert_eq!((woken.running(), woken.waiting()), (&[10][..], &[11, 12][..]));
        let left = Jobs { gone_quiet: BTreeSet::from([10]), ..pausing(&[10], &[11], &[12]) };
        let handed_over = next_rota(Some(lent), &left, Memory::Short, TURN, at(6)).unwrap();
        assert_eq!((handed_over.running(), handed_over.waiting()), (&[11][..], &[12][..]));
    }

    #[test]
    fn however_many_runners_pause_only_one_turn_is_lent() {
        let start = Instant::now();
        let at = |second| start + Duration::from_secs(second);
        let rota = Rota { running_at_once: 2, ..Rota::starting(&[10, 11, 12, 13, 14], start) };
        let both_pause = pausing(&[10, 11], &[], &[12, 13, 14]);
        let lent = next_rota(Some(rota), &both_pause, Memory::Roomy, TURN, at(1)).unwrap();
        assert_eq!(lent.running(), [10, 11, 12]);
        let borrower_pauses_too = pausing(&[10, 11, 12], &[], &[13, 14]);
        assert_eq!(next_rota(Some(lent), &borrower_pauses_too, Memory::Roomy, TURN, at(2)).unwrap().running(), [10, 11, 12]);
    }

    #[test]
    fn a_lent_turn_neither_ends_the_rota_nor_counts_when_a_shortage_narrows_it() {
        let start = Instant::now();
        let at = |second| start + Duration::from_secs(second);
        let one_waits = Rota { running_at_once: 1, ..Rota::starting(&[10, 11], start) };
        let lent = next_rota(Some(one_waits), &pausing(&[10], &[], &[11]), Memory::Roomy, TURN, at(1)).unwrap();
        let still_lent = next_rota(Some(lent), &pausing(&[10], &[11], &[]), Memory::Roomy, TURN, at(2)).unwrap();
        assert_eq!((still_lent.running_at_once, still_lent.running()), (1, &[10, 11][..]));
        let three_run = Rota { running_at_once: 2, lent: 1, ..Rota::starting(&[10, 11, 12, 13], start) };
        let narrowed = next_rota(Some(three_run), &jobs(&[10, 11, 12], &[13]), Memory::Short, TURN, at(4)).unwrap();
        assert_eq!((narrowed.running(), narrowed.waiting()), (&[10][..], &[11, 12, 13][..]));
    }

    #[test]
    fn a_job_just_resumed_is_not_taken_for_quiet_from_the_time_it_was_held() {
        let (never_held, resumed, held) = (10, 11, 12);
        let mut turns = Turns::new(true);
        turns.hold_only(BTreeSet::from([resumed, held]));
        turns.hold_only(BTreeSet::from([held]));
        let idle_for = HashMap::from([never_held, resumed, held].map(|pid| (pid, Duration::from_secs(60))));
        let quiet_after = |seconds, at_least| {
            turns.quiet_runners(&idle_for, at_least, Instant::now() + Duration::from_secs(seconds))
        };
        let (only_never_held, both_runners) = (BTreeSet::from([never_held]), BTreeSet::from([never_held, resumed]));
        assert_eq!(quiet_after(1, QUIET_RUNNER_LENDS_ITS_TURN_AFTER), only_never_held);
        assert_eq!(quiet_after(2, QUIET_RUNNER_LENDS_ITS_TURN_AFTER), both_runners);
        assert_eq!(quiet_after(3, QUIET_RUNNER_LOSES_ITS_TURN_AFTER), only_never_held);
        assert_eq!(quiet_after(4, QUIET_RUNNER_LOSES_ITS_TURN_AFTER), both_runners);
    }

    #[test]
    fn each_turn_is_logged_once_as_it_ends_with_its_wait_its_run_and_why_it_ended() {
        let start = Instant::now();
        let at = |second| start + Duration::from_secs(second);
        let name = |pid: u32| format!("job {pid}");
        let mut ledger = Ledger::default();
        let mut advance = |before: &Rota, jobs: &Jobs, memory, second, resident| {
            let after = next_rota(Some(before.clone()), jobs, memory, TURN, at(second));
            let queue = after.as_ref().map_or(&[][..], |rota| &rota.queue);
            ledger.record(queue, &before.waiting().iter().copied().collect(), at(second), name, |_| Some(using(900, resident)));
            let ended = ledger.end_turns(before, after.as_ref(), jobs, at(second));
            after.iter().for_each(|rota| ledger.start_turns(rota, at(second)));
            (after, ended)
        };
        let ends = |turns: &[Value]| -> Vec<(u64, String)> {
            turns.iter().map(|turn| (turn["pid"].as_u64().unwrap(), turn["ended"].as_str().unwrap().to_string())).collect()
        };
        let rota = Rota { running_at_once: 1, ..Rota::starting(&[10, 11, 12, 13], start) };
        let (rota, none) = advance(&rota, &jobs(&[10], &[11, 12, 13]), Memory::Churning, 0, 800);
        assert_eq!(none, Vec::<Value>::new());
        let (lent, none) = advance(&rota.unwrap(), &pausing(&[10], &[], &[11, 12, 13]), Memory::Churning, 5, 100);
        assert_eq!(none, Vec::<Value>::new());
        let (woken, called_back) = advance(&lent.unwrap(), &jobs(&[10, 11], &[12, 13]), Memory::Churning, 6, 300);
        assert_eq!(
            called_back,
            [json!({
                "pid": 11, "name": "job 11", "waited_seconds": 5, "ran_seconds": 1, "resident_mb_at_start": 100,
                "resident_mb_at_end": 300, "lent": true, "ended": "lender_woke",
            })]
        );
        let (passed, turn_over) = advance(&woken.unwrap(), &jobs(&[10], &[11, 12, 13]), Memory::Churning, 10, 400);
        assert_eq!(ends(&turn_over), [(10, "turn_over".to_string())]);
        let finished = jobs(&[], &[12, 13, 10]);
        let (next, exited) = advance(&passed.unwrap(), &finished, Memory::Churning, 12, 400);
        assert_eq!(ends(&exited), [(11, "exited".to_string())]);
        assert_eq!((&exited[0]["waited_seconds"], &exited[0]["ran_seconds"]), (&json!(4), &json!(2)));
        let went_quiet = Jobs { gone_quiet: BTreeSet::from([12]), ..pausing(&[12], &[], &[13, 10]) };
        let (_, quiet) = advance(&next.unwrap(), &went_quiet, Memory::Churning, 15, 400);
        assert_eq!(ends(&quiet), [(12, "quiet".to_string())]);
    }

    #[test]
    fn a_turn_cut_short_by_a_shortage_differs_in_the_log_from_a_cold_job_running_on_and_from_memory_having_room() {
        let start = Instant::now();
        let two_run = Rota { running_at_once: 2, ..Rota::starting(&[10, 11, 12], start) };
        let ends = |rota: &Rota, jobs: &Jobs, memory, now| -> Vec<(u32, &'static str)> {
            let after = next_rota(Some(rota.clone()), jobs, memory, TURN, now);
            let still_running = after.as_ref().map_or(&[][..], Rota::running);
            let ended = rota.running().iter().filter(|pid| !still_running.contains(pid));
            ended.map(|pid| (*pid, why_the_turn_ended(*pid, rota, after.as_ref(), jobs))).collect()
        };
        let settled = start + SETTLES_AFTER_HOLDING;
        let all_busy = jobs(&[10, 11], &[12]);
        assert_eq!(ends(&two_run, &all_busy, Memory::Short, settled), [(11, "narrowed")]);
        let one_is_cold = Jobs { cold: BTreeSet::from([11]), ..jobs(&[10, 11], &[12]) };
        assert_eq!(ends(&two_run, &one_is_cold, Memory::Short, settled), [(11, "cold")]);
        let nobody_waits = Rota { running_at_once: 2, ..Rota::starting(&[10, 11], start) };
        let both_run = jobs(&[10, 11], &[]);
        assert_eq!(
            ends(&nobody_waits, &both_run, Memory::Roomy, settled),
            [(10, "memory_has_room"), (11, "memory_has_room")]
        );
    }

    #[test]
    fn once_memory_has_room_twice_as_many_jobs_run_every_third_of_a_turn() {
        let start = Instant::now();
        let all = [10, 11, 12, 13, 14, 15, 16, 17];
        let mut rota = Rota { running_at_once: 1, ..Rota::starting(&all, start) };
        let mut running = Vec::new();
        for second in [1, 3, 5, 7, 9, 13] {
            let held = held_by(&rota);
            let busy: Vec<u32> = all.iter().copied().filter(|pid| !held.contains(pid)).collect();
            let Some(next) = next_rota(Some(rota.clone()), &jobs(&busy, &held), Memory::Roomy, TURN, start + Duration::from_secs(second)) else {
                running.push(usize::MAX);
                break;
            };
            rota = next;
            running.push(rota.running_at_once);
        }
        assert_eq!(running, [1, 1, 2, 2, 4, usize::MAX]);
    }

    #[test]
    fn a_compressor_burst_with_most_memory_free_and_nothing_swapping_is_no_shortage() {
        let burst = reading(Stress::Elevated, 1725.0, Swapping::default());
        assert!(!is_short(&burst, &Config::default()));
    }

    fn reading(memory: Stress, repacked_megabytes_per_second: f64, swapping: Swapping) -> Snapshot {
        Snapshot {
            memory,
            repacked_megabytes_per_second,
            swapping,
            thermal: Stress::Calm,
            saturated_clusters: Vec::new(),
            processes: Vec::new(),
        }
    }

    #[test]
    fn turns_end_as_soon_as_nobody_waits_and_memory_has_room() {
        let start = Instant::now();
        let rota = Rota { running_at_once: 2, ..Rota::starting(&[10, 11, 12], start) };
        let one_finished = jobs(&[10], &[12]);
        assert_eq!(next_rota(Some(rota.clone()), &one_finished, Memory::Roomy, TURN, start + Duration::from_secs(1)), None);
        assert!(next_rota(Some(rota), &one_finished, Memory::Short, TURN, start + Duration::from_secs(1)).is_some());
    }

    #[test]
    fn a_shortage_is_critical_pressure_or_thrashing_and_tight_memory_alone_is_not() {
        let spilling = Swapping { in_mb_per_second: 30.0, out_mb_per_second: 240.0 };
        let not_spilling = Swapping::default();
        let config = Config::default();
        assert!(is_short(&reading(Stress::Critical, 0.0, Swapping::default()), &config));
        assert!(is_short(&reading(Stress::Elevated, 930.0, spilling), &config));
        assert!(!is_short(&reading(Stress::Elevated, 124.0, not_spilling), &config));
        assert!(!is_short(&reading(Stress::Calm, 124.0, spilling), &config));
    }

    #[test]
    fn elevated_pressure_with_swap_out_is_short_before_repacking_reaches_the_thrashing_threshold() {
        let spill = reading(
            Stress::Elevated,
            124.0,
            Swapping { out_mb_per_second: 10.0, ..Swapping::default() },
        );
        assert!(is_short(&spill, &Config::default()));
    }

    #[test]
    fn a_job_just_resumed_is_not_judged_cold_until_it_had_time_to_read_its_memory_back() {
        let (never_held, resumed) = (10, 11);
        let mut turns = Turns::new(true);
        turns.hold_only(BTreeSet::from([resumed]));
        turns.hold_only(BTreeSet::new());
        let in_rota = BTreeSet::from([never_held, resumed]);
        let cold_after = |seconds| {
            let now = Instant::now() + Duration::from_secs(seconds);
            turns.cold_runners(&in_rota, |_| Some(using(1400, 20)), settling_time(TURN * 3), now, &Config::default())
        };
        assert_eq!(cold_after(1), BTreeSet::from([never_held]));
        assert_eq!(cold_after(10), in_rota);
    }

    #[test]
    fn a_dry_run_tracks_who_would_wait_without_holding_anyone() {
        let mut child = std::process::Command::new("/bin/sleep").arg("10").spawn().unwrap();
        let mut turns = Turns::new(true);
        turns.hold_only(BTreeSet::from([child.id()]));
        let verdict = (turns.held.contains(&child.id()), system::is_held(child.id()));
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(verdict, (true, false));
    }

    #[test]
    fn held_jobs_stop_running_and_resume_where_they_left_off() {
        let mut child = std::process::Command::new("/bin/sleep").arg("10").spawn().unwrap();
        let pid = child.id();
        let mut turns = Turns::new(false);
        turns.hold_only(BTreeSet::from([pid]));
        std::thread::sleep(Duration::from_millis(100));
        let while_waiting = system::is_held(pid);
        turns.stop();
        std::thread::sleep(Duration::from_millis(100));
        let after = (system::is_held(pid), child.try_wait().unwrap().is_none());
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!((while_waiting, after), (true, (false, true)));
    }

    #[test]
    fn a_held_job_something_else_ends_is_told_apart_from_one_still_waiting() {
        let mut ended = std::process::Command::new("/bin/sleep").arg("10").spawn().unwrap();
        let mut waiting = std::process::Command::new("/bin/sleep").arg("10").spawn().unwrap();
        let mut turns = Turns::new(false);
        turns.hold_only(BTreeSet::from([ended.id(), waiting.id()]));
        ended.kill().unwrap();
        ended.wait().unwrap();
        let verdict = turns.ended_while_held();
        turns.stop();
        waiting.kill().unwrap();
        waiting.wait().unwrap();
        assert_eq!(verdict, vec![ended.id()]);
    }

    #[test]
    fn the_ledger_marks_a_job_that_ended_while_it_waited() {
        let start = Instant::now();
        let mut ledger = Ledger::default();
        let name = |pid: u32| format!("job {pid}");
        ledger.record(&[1, 2], &BTreeSet::from([2]), start, name, |_| Some(using(300, 200)));
        ledger.record(&[1], &BTreeSet::from([2]), start + Duration::from_secs(28), name, |_| None);
        let job = ledger.mark_ended(2).cloned();
        assert_eq!(job.map(|job| (job.held.as_secs(), job.ended_while_held)), Some((28, true)));
        let summary: Vec<bool> = describe_ledger(&ledger).iter().map(|job| job["ended_while_held"] == true).collect();
        assert_eq!(summary, [true, false]);
    }

    #[test]
    fn the_ledger_counts_each_jobs_time_held_and_its_peak_memory_across_the_rota() {
        let start = Instant::now();
        let mut ledger = Ledger::default();
        let name = |pid: u32| format!("job {pid}");
        let sizes = [(1, using(300, 200)), (2, using(5500, 3000)), (3, using(400, 150))];
        let memory_use = |pid: u32| sizes.iter().find(|(job, _)| *job == pid).map(|(_, memory)| *memory);
        ledger.record(&[1, 2, 3], &BTreeSet::new(), start, name, memory_use);
        ledger.record(&[1, 2, 3], &BTreeSet::from([2, 3]), start + Duration::from_secs(10), name, memory_use);
        ledger.record(&[2, 1], &BTreeSet::from([2, 3]), start + Duration::from_secs(25), name, |_| Some(using(100, 20)));
        let summary: Vec<(u32, u64, MemoryUse)> = ledger
            .longest_held_first()
            .into_iter()
            .map(|(pid, job)| {
                let (footprint_bytes, resident_bytes) = (job.peak_footprint_bytes, job.peak_resident_bytes);
                (pid, job.held.as_secs(), MemoryUse { footprint_bytes, resident_bytes })
            })
            .collect();
        assert_eq!(summary, vec![(2, 25, using(5500, 3000)), (3, 25, using(400, 150)), (1, 0, using(300, 200))]);
        assert_eq!(longest_wait(&ledger), "; the longest wait was job 2 (2), 25s");
    }
}
