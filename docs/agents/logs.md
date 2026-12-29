# Reading the logs

pressure-guard writes two logs side by side:

- `pressure-guard.log`: one sentence per change, written for the user.
- `pressure-guard.jsonl`: the same events as JSON, plus a `sample` on every scan. Written for agents: query it, don't read it top to bottom.

Under Homebrew both live in `/opt/homebrew/var/log/`. From `./install.sh` they live in `~/Library/Logs/`. The JSON log sits beside whatever file launchd sends stdout to. When stdout is a terminal (a `--dry-run` by hand) there is no JSON log; redirect stdout to a file to get one. The JSON log rolls over to `pressure-guard.jsonl.1` at 64 MB. `pgd log` finds the installed log, reads both files oldest first, and keeps the lines in a window (`--since`, `--until`: `10m`, `2h`, `1d` ago, or a local time such as `2026-12-15T14:05`) and of the events named (`--event sample,turns_started`); `--file` reads a copied or dry-run log instead. `--follow` keeps printing lines as they are written, across rollovers: run it under a monitor to watch a change take effect. `pgd summary --since 1d` reviews a window in seven lines (time shares weigh each reading by the gap to the next, capped at a minute, so sleep and restarts do not count; the user's wait counts only readings with input in their last 30 s, since an idle Mac wakes threads late to save power); start a review there and drill into the moments it names.

A whole day is about 5 MB of JSON, too much to read. Ask `pgd log` the question instead, so only the answer comes back:

- `--where 'FIELD OP VALUE'` keeps the lines that match. `OP` is `=`, `!=`, `>`, `>=`, `<`, `<=`, or `~` for contains (any case, matching against the value's text, arrays and objects included). Join conditions with ` or ` inside one `--where`, and repeat `--where` when every condition must hold. A number is compared only with numbers, and text with text, so `time>=2026-12-15T14:05` works. A missing field reads as `null` (`memory.thrashing!=true` keeps lines that lack it). An array compares as its length (`agent_work.waiting_their_turn>0`), or as its JSON with `=` (`!=[]`).
- `--fields a,b.c` prints one tab-separated row per line, with a header. `time` shrinks to `2026-12-15 14:05:10`, which `--since` accepts back, and nested values print as compact JSON. `--brief` prints one short line per entry instead: a sample's signals, or another event's message.
- `--sort F` puts the smallest first; `--sort -F` puts the biggest first. Lines without `F` come last. `--limit N` keeps the first `N`, sorted or in time order.
- `--stats a,b` prints `n`, min, mean, p50, p95 and max per field, one reading per line, not weighted by time. `--group-by F` counts lines per value of `F`, most first. `F:W` puts numbers into buckets `W` wide, listed in bucket order. With `--stats`, it gives the stats per group.
- `--each jobs` turns every element of an array into its own row, so `jobs.name` names a field of the element. Lines without the array drop out. Use it for `turns_ended.jobs`, `turns_*.running` and `waiting`, `busiest_processes`, `user_wait.paging_apps` and `memory_user.programs`.

A field or event that no line in the window has gets named on stderr, with the closest one that does exist. To see an event's fields, print one: `pgd log --event turns_ended --limit 1`.

Each line is one object with `time` (RFC 3339, local offset, milliseconds) and `event`. Every event that also reaches the readable log carries its sentence as `message`. `sample`, `turn_taken` and `app_code` have no `message`.

Every line from a dry run (`--dry-run`) carries `"dry_run": true`: nothing it describes was done to any process, even where the `message` reads as if it was. A dry run beside the installed guard reads the system the installed guard shapes, so processes it finds in background mode or held were put there by the installed guard, not by the dry run. To try a build or a config without touching the user's, give it a scratch home and a log file: `mkdir -p $S/home/.config/pressure-guard && cp my.toml $S/home/.config/pressure-guard/config.toml && HOME=$S/home ./target/release/pressure-guard --dry-run > $S/dry.log &`, then read it with `pgd summary --file $S/dry.jsonl` or `log --file $S/dry.jsonl --brief`, and stop it with `kill %1`.

## `sample`: what the Mac looked like at each scan

Written once per scan: every 30 s while calm, every 5 s under stress, every second while jobs take turns. Read the gaps between samples as the scan interval, not as missing data.

| Field | Meaning |
|---|---|
| `trigger` | `timer`, or what woke the scan (`a memory pressure change`, `a thermal state change`, `memory starting to spill to swap`; up to 0.9.9 `memory starting to thrash`, which left slower spills to the timer) |
| `scan_ms` | wall time the scan took; the "stays light" budget |
| `scan_stages_ms` | wall time in preflight, the probe, condition logging, policy, agent inventory, turns, housekeeping, enforcement, reschedule and user-wait stages, in the order they run. The log and the state file are written on their own thread and are in no stage |
| `probe_stages_ms` | probe time split into process table, app discovery, resource usage, process descriptions and system counters |
| `next_scan_seconds` | interval chosen after this scan |
| `memory.pressure` | `normal`, `elevated` or `critical`, as pressure-guard sees it (kernel level, early free %, or thrashing) |
| `memory.free_percent` | `kern.memorystatus_level` |
| `memory.repacked_mb_per_second` | memory the compressor packed and unpacked again, a second; the thrashing signal |
| `memory.thrashing` | at or above `thrashing_megabytes_per_second` while `memory.swapped.out_mb_per_second` is 10 or more. Swap-ins alone never count: they are memory read back, which a Mac with room does too |
| `memory.swapped.in_mb_per_second`, `memory.swapped.out_mb_per_second` | the whole Mac's swap traffic since the previous reading (at most a second old), which the thrashing and spilling decisions use |
| `memory.swapped_since_last_scan.in_mb_per_second`, `.out_mb_per_second` | the same over the whole time since the previous scan, as `user_wait.app_page_ins_per_second` is. Swap-ins here beside the user's page-ins mean the user waited on swapped memory; page-ins with no swap-ins here are file reads. Logged from 0.9.9: before it, a 5 or 30 s scan logged only its last second of swap, so those samples cannot tell the two apart |
| `memory.swap_used_mb` | swap in use on the boot volume (`vm.swapusage`) |
| `disk_free_gb` | free space on the boot volume, which swap and agents' builds share |
| `thermal` | `normal`, `elevated` (serious) or `critical` |
| `cpu_busy_percent` | busy % of each core cluster since the previous scan (`efficiency`, `performance`) |
| `saturated_clusters` | clusters at or above `busy_cpu_percent` |
| `busiest_processes` | the three processes using the most CPU since the previous scan (at least 1%): `pid`, `name`, `cpu_percent` (100 = one core), `agent_work`. Only the user's own processes: root's, such as WindowServer and `kernel_task`, are not readable |
| `user_wait.seconds_since_input` | seconds since the last keyboard, mouse or trackpad input: near 0 while the user is at the Mac, so a wait counts only when it is low |
| `user_wait.app_page_ins_per_second` | pages the user's apps (and their helpers) read from disk or swap, a second; a page is 16 KB on Apple silicon (`sysctl hw.pagesize`). Agent work is left out, even when an app launched it. Includes file-backed page-ins, such as an app opening a file, so a high value alone does not establish that the user waited; compare `memory.swapped_since_last_scan` and `wake_up_lateness` in the same sample |
| `user_wait.paging_apps` | the three apps paging in the most: `pid`, `name`, `page_ins_per_second` |
| `user_wait.wake_up_lateness` | a user-interactive QoS thread inside pressure-guard sleeps 50 ms over and over; how late it woke since the previous scan: `wake_ups`, `max_ms`, `mean_ms`, `over_a_frame` (later than 16 ms), `over_100_ms` (a lag the user feels). macOS runs user-interactive work on the performance cores first, as it does the main threads of the user's apps, so saturated efficiency cores alone barely move it. Inside an agent session the guard's background mode stretches its timers to about 90 ms: read it only from the launchd daemon. It sees CPU lag, not memory stalls: its resting `max_ms` of about 5 ms is timer slack, and it stayed there through scans that stalled 7.5 s while the user's apps swapped in 160 MB a second (2026-12-15), so read memory waits from page-ins and swap-ins |
| `agent_work.agents` | agent programs found (`agent_programs`) |
| `agent_work.processes` | every process counted as agent work |
| `agent_work.idle` | of those, idle for `agent_idle_seconds` |
| `agent_work.footprint_mb`, `agent_work.resident_mb` | memory all agent work holds: with what is compressed and swapped out, and only what is in RAM (shared file pages counted once per process) |
| `agent_work.in_background` | agent processes held in Darwin background mode |
| `agent_work.taking_their_turn`, `agent_work.waiting_their_turn` | pids running and held (`SIGSTOP`) while jobs take turns. While a runner pauses, the job borrowing its turn counts as running too |
| `agent_work.left_running_mb` | footprint of the busy jobs of `turn_megabytes` or more that run beside the rota, outside its queue: the lighter ones, those with little in RAM, and those that grew heavy while memory had room. 0 with no rota |
| `services_slowed` | pids of macOS's own services in background priority |

`user_wait` is the measure the rest exists to keep flat. Pressure levels, free memory and the repack rate only predict it. For now it is only recorded: no decision reads it, so a high `user_wait` never triggers an action by itself.

## Events

| `event` | When | Fields |
|---|---|---|
| `started` | daemon start | `version`, `pid`, `dry_run`, `config_path`, `config` (every setting in force) |
| `config_reloaded` | config file changed or `SIGHUP` | `config` |
| `config_invalid` | the new config failed to parse; the old one stays | `error` |
| `stopped` | clean exit; everything restored | `cause` (`SIGTERM`, `SIGINT`, `the event loop ended`); a start with no `stopped` before it means a crash or a kill |
| `woken` | an event woke a scan | `reason` |
| `condition` | the memory, heat or CPU condition changed | `memory_pressure`, `thrashing`, `free_percent`, `repacked_mb_per_second`, `swapped`, `thermal`, `saturated_clusters` |
| `memory_user` | memory pressure turned critical; one per project, biggest first. Gathered beside the scan, so it can follow that scan's `sample` | `directory`, `bytes`, `programs[{name, bytes, largest_pid, largest_bytes}]`; `largest_pid` matches the program to the pids in samples and turn events |
| `app_code` | after a scan, at most every 5 s; JSON log only, from its own thread. Which code of the user's open apps left memory and came back: each app's executable and framework binaries of 20 MB and up. macOS's shared system libraries (WebKit, AppKit) are left out: a look at them would cost some 150 ms of CPU against 31 | `seconds` (since the previous look), `app_page_ins_mb` (what the user's apps read from disk or swap in that time), `resident_mb`, `dropped_mb`, `reloaded_mb` (in memory at an earlier look, gone at the last one, back now), `files[{name, resident_mb, dropped_mb, reloaded_mb}]` (those that changed). A page that leaves and returns between two looks shows in neither, and reading ahead brings back pages nobody asked for, so `reloaded_mb` can pass `app_page_ins_mb` |
| `scan_interval` | the interval changed | `seconds` |
| `agent_yields` | a new agent got `nice` | `pid`, `name`, `nice`, `niced_after_ms` (how long after its process started; whatever it detached before then escaped the guard). `null` when it already had the level: born with it from the agent that started it, or niced by a previous run. A wrapper that turns into the agent later (`exec`) counts from the wrapper's start |
| `agent_work_to_background` | the first agent processes entered background mode after none were there; `changed` distinguishes a priority change from work that was already backgrounded | `pressure` (memory and heat only), `scope` (`idle`: only idle work; `all`: heat in the last `agent_release_after_seconds`, or saturated performance cores or memory spilling to swap in this reading), `requested`, `moved`, `changed`, `restored` |
| `agent_work_to_full_speed` | the last agent processes left background mode: a calm `agent_release_after_seconds` passed, the performance cores stopped reading saturated, or the mode stays in the background (under pressure, or less than a calm `agent_release_after_seconds` since) with no agent process idle | `restored`, `background_seconds` |
| `turns_started` | memory short: memory-heavy jobs take turns. This includes critical pressure, thrashing, or elevated pressure with swap-out. `running` then `waiting` is the line in order: heaviest first, but within `turn_seconds` of a `turns_ended`, that event's highest `held_seconds` first | `memory_pressure`, `repacked_mb_per_second`, `turn_seconds` (the longest a turn may last), `running[]`, `waiting[]`, `left_running[]` (each `{pid, name, footprint_mb, resident_mb}`). `footprint_mb` counts compressed and swapped memory, `resident_mb` only what is in RAM (shared file pages included). `left_running` holds the busy jobs of `turn_megabytes` or more outside the queue: under half of that resident, or lighter than two far heavier ones and within the 2 GB such jobs may hold together, or grown heavy while memory had room. Up to 0.9.8 it listed only the first kind. A hold shrinks `resident_mb`: a job new to `waiting` shows what it had before its hold, one held for longer what the hold left |
| `turns_resized` | the number running at once changed | `memory_pressure`, `repacked_mb_per_second`, `swapped`, `running[]`, `waiting[]`, `left_running[]` |
| `turns_ended` | memory has room again | `after_seconds`, `jobs[]` (every job the rota saw, longest held first: `{pid, name, held_seconds, peak_footprint_mb, peak_resident_mb, ended_while_held}`). A resident floor above a job's `peak_resident_mb` would never have held it |
| `turn_job_ended` | a held job exited before its turn came. A stopped process cannot run, so something else ended it (a `SIGKILL`, often a timeout in whatever started it): the job did not run to its end | `pid`, `name`, `held_seconds` (in all, this rota), `peak_footprint_mb`, `peak_resident_mb` |
| `turn_taken` | one job's turn ended; one line per turn, JSON log only | `pid`, `name`, `waited_seconds` (held since its previous turn; 0 for a job that ran from the start), `ran_seconds` (a `quiet` turn includes its 3 idle seconds), `resident_mb_at_start` (after a wait, what the hold left in RAM), `resident_mb_at_end` (as last seen), `lent` (it began on a pausing runner's turn), `ended`: `exited`, `quiet` (idle 3 s, left the rota), `turn_over` (held for the next), `narrowed` (held because the shortage lasts), `lender_woke` (a borrower held again), `cold` (runs on: too little in RAM to be worth holding), `memory_has_room` (the rota ended) |
| | | `turns_started`, `turns_resized` and `turns_ended` fire only when turns start, end, or change how many run at once. Jobs that join the queue in between (only while memory is short) show only in each sample's `agent_work.waiting_their_turn`, so a sample can list more jobs waiting than the last of them did |
| `turns_recovered` | start-up resumed jobs a previous run left held | `resumed` |
| `service_slowed` | a macOS service went to background priority | `pid`, `name`, `cpu_percent`, `reason` (`runaway`, `stress`, `still_cooling`), `because` |
| `service_restored` | it was released | `pid`, `name`, `slowed_seconds` |
| `service_exited` | it exited while slowed | `pid`, `name`, `slowed_seconds` |
| `services_recovered` | start-up restored services a previous run left slowed | `restored` |
| `action_failed` | a priority change failed for a reason other than the process being gone | `action`, `error`, plus the action's fields |
| `watchdog_*` | the watchdog restarted, found a freeze, restored, saved stacks or killed the daemon | `pid`, `path`, `restored`, `resumed`, `exit`, `error` |

In a dry run, slowing a macOS service also says so in its `message` (`[dry run] would`); every other event relies on `dry_run`.

## Recipes

Did the user wait today, and when:

```sh
pgd log --since 1d --event sample --where 'user_wait.wake_up_lateness.over_100_ms>0 or user_wait.app_page_ins_per_second>500' \
  --fields time,user_wait.seconds_since_input,user_wait.app_page_ins_per_second,memory.swapped_since_last_scan.in_mb_per_second,user_wait.wake_up_lateness.max_ms,user_wait.paging_apps \
  --sort -user_wait.app_page_ins_per_second --limit 20
```

Page-ins can also be file reads. The swap-ins and wake-up lateness in the same row tell which they were.

How much of what the user's apps read back was their own code? Compare the two means, then name the files:

```sh
pgd log --since 7d --event app_code --where 'app_page_ins_mb>40' --stats app_page_ins_mb,reloaded_mb,dropped_mb
pgd log --since 7d --event app_code --each files --where 'files.reloaded_mb>0' --group-by files.name --stats files.reloaded_mb
```

Which jobs waited longest for a turn, and how big they grew:

```sh
pgd log --since 1d --event turns_ended --each jobs --where 'jobs.held_seconds>0' --sort -jobs.held_seconds --limit 10 \
  --fields time,jobs.name,jobs.held_seconds,jobs.peak_footprint_mb,jobs.peak_resident_mb,jobs.ended_while_held
```

How would another rule for turns have done? `pgd replay` runs the rule of the build you call over the logged readings, second by second, with the config in force, and prints its pauses beside the logged ones. Call the installed build and `./target/release/pressure-guard` over the same window to compare two rules:

```sh
pgd replay --since 7d
```

First check that the installed build comes close to its own log. The replay does not lend a pausing runner's turn (the log does not say which runner paused), so since 0.9.8 it counts more pauses over 30 s than were logged (32 against 23 for 0.9.11's rule, 2026-12-22 to 29; 886 against 892 before that). It keeps every reading and every job's arrival and end as logged, so it cannot show whether a rule brings memory more or less room.

Which programs are held most often:

```sh
pgd log --since 1d --event turns_ended --each jobs --group-by jobs.name --limit 10
```

Why turns end, and how long jobs waited and ran for each reason:

```sh
pgd log --since 1d --event turn_taken --group-by ended --stats waited_seconds,ran_seconds,resident_mb_at_end
```

Which new agents went longest without their nice level:

```sh
pgd log --since 1d --event agent_yields --where 'niced_after_ms>0' --sort -niced_after_ms --limit 10 --fields time,pid,name,niced_after_ms
```

What the guard was doing around a moment the user reports a freeze (here 14:07):

```sh
pgd log --since 2026-11-26T14:05 --until 2026-11-26T14:10
```

Is `thrashing_megabytes_per_second` set right? Bucket user page-ins by repack rate; the threshold belongs where page-ins start to climb:

```sh
pgd log --event sample --group-by memory.repacked_mb_per_second:200 --stats user_wait.app_page_ins_per_second
```

What did thrashing readings look like:

```sh
pgd log --since 1d --event sample --where 'memory.thrashing=true' --stats memory.repacked_mb_per_second,memory.swapped.out_mb_per_second,memory.free_percent
```

Does taking turns help the user, not just the repack rate? User wait by the number of jobs held (`:1` lists the counts in order):

```sh
pgd log --since 1d --event sample --group-by agent_work.waiting_their_turn:1 --stats user_wait.wake_up_lateness.max_ms,user_wait.app_page_ins_per_second
```

Then compare the minute before a `turns_started` with the minutes after, giving `--since` the minute before its time and `--until` three minutes after: `--event sample,turns_started,turns_ended --fields time,event,agent_work.waiting_their_turn,user_wait.app_page_ins_per_second`.

Which events fired, and how often:

```sh
pgd log --since 1d --group-by event
```

Is pressure-guard itself light? `scan_ms` over the day:

```sh
pgd log --since 1d --event sample --stats scan_ms
```

When a scan is slow, compare its wall time with the stage timings:

```sh
pgd log --event sample --where 'scan_ms>100' --sort -scan_ms --limit 10 --fields time,scan_ms,scan_stages_ms,probe_stages_ms,agent_work.processes
```

Which projects hold memory when it runs out:

```sh
pgd log --event memory_user --fields time,directory,bytes,programs
```

Does the guard miss any agent work? Builds and test runners in this list ran at the user's own priority, which is right only when the user started them:

```sh
pgd log --since 1d --event sample --each busiest_processes --where 'busiest_processes.agent_work=false' --where 'busiest_processes.cpu_percent>50' --group-by busiest_processes.name
```

Which processes count as agent work now, and in which mode: `pgd agents`. Whether the daemon runs, which version, and its latest reading: `pgd status`. `pgd` is `pressure-guard`'s short name; either works.

## Using the logs to improve pressure-guard

A change to a threshold or a rule starts from the samples, not from a guess: find the samples where `user_wait` rose, read which signal moved first (`repacked_mb_per_second`, `free_percent`, `cpu_busy_percent`, `thermal`) and what the guard did (`in_background`, `taking_their_turn`, `services_slowed`). A signal that rises before the user waits is worth acting on earlier; one that rises without the user waiting can be relaxed. Every sample is logged with the `config` from the latest `started` or `config_reloaded`, so compare across config changes, not within one.
