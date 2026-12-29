<p align="center">
  <img src="docs/icon.png" width="160" alt="Pressure Guard icon: a pixel-art cooling fan">
</p>

# pressure-guard

A background service for macOS (the guard) that keeps the Mac responsive while many coding agents (Claude Code, Codex) work in parallel. It never ends, skips or redirects an agent or anything it runs, and every command runs to its end: it makes their work give way to you, swaps their memory before yours when RAM runs short, has their memory-heavy jobs take turns once they hold more memory than the Mac has, and slows down macOS's own background services when they compete with you.

## Install

```sh
brew trust --tap betterCallHex/tap
brew install betterCallHex/tap/pressure-guard
brew services start pressure-guard
```

Or from a clone, without Homebrew: `./install.sh` builds it, installs it to `~/.cargo/bin` and starts it at login; `./uninstall.sh` removes it.

## Use it

The command is `pressure-guard`, or `pgd` for short. `pgd` alone (or `pgd --help`) lists every command and flag; a mistyped one suggests the closest.

| Command | Answers |
|---|---|
| `pgd status` | Is the guard running, which version and binary, since when? What did the latest scan read? What is slowed or held right now? Where are the logs and config? |
| `pgd agents` | Which processes count as agent work, heaviest first, with nice level, mode (full speed, background or held) and how each was found |
| `pgd summary --since 1d` | How a window went, in seven lines: memory, turns, heat, your wait, the guard's own cost |
| `pgd replay --since 7d` | What this build's rule for turns would have done with the logged readings, beside what was logged |
| `pgd log --since 1h --brief` | What happened, one short line per scan or event; `--event` picks events, `--follow` watches live, without `--brief` it prints JSON |
| `pgd log --since 1d --where 'scan_ms>1000' --fields time,scan_ms` | One question in one command: `--where` filters, `--fields` prints a table, `--sort` and `--limit` take the top, `--stats` and `--group-by` aggregate, `--each` opens an array |
| `pgd --dry-run` | What it would do on this Mac, without doing it |

```console
$ pgd status
pressure-guard 0.9.1 runs as pid 9352 from /opt/homebrew/Cellar/pressure-guard/0.9.1/bin/pressure-guard, since 2026-12-15 12:57:47.
Latest scan 27s ago: memory 78% free (normal), 0 MB swap, thermal normal, 57 GB disk free; 32 agent processes, 0 in the background, 0 waiting their turn.
Logs: /opt/homebrew/var/log/pressure-guard.log and /opt/homebrew/var/log/pressure-guard.jsonl
Config: /Users/apple/.config/pressure-guard/config.toml, absent: defaults in force
1 background service slowed:
  mediaanalysisd (48183), slowed for 2m 4s, at 97% CPU, busy for 3m straight
2 memory-heavy agent jobs wait for a turn while memory is short: tsc (51377), node (51402)
```

**Logs.** `pressure-guard.log` has one sentence per change, written for you; each slow-down carries its reason and each release how long it lasted. Beside it, `pressure-guard.jsonl` holds the same events as JSON plus a sample of every scan: memory, heat, each core cluster's load, what agent work is doing, and how long you waited, measured as pages your apps read back from disk or swap and as how late a high-priority thread inside the guard wakes up. Both live in `/opt/homebrew/var/log/` under Homebrew and in `~/Library/Logs/` from `install.sh`. [docs/agents/logs.md](docs/agents/logs.md) lists every field and the queries to start from.

**Config.** Copy `config.example.toml` (Homebrew puts it in `$(brew --prefix)/share/pressure-guard/`) to `~/.config/pressure-guard/config.toml`; each setting is explained there. Saved changes apply on the next scan, without a restart; `pkill -HUP pressure-guard` applies them at once. An invalid file is logged and the previous settings stay in force.

## How it works

**Coding agents and everything they start** (builds, installs, tests, dev servers, headless browsers) run at lower CPU priority (`nice 10`). They keep every core while the CPU has room. `nice` only orders work within a core cluster, so once the performance cores are saturated agent work moves to the efficiency cores (below) and leaves the performance cores to your apps. Saturated efficiency cores alone move nothing: your apps run on the performance cores first, and agent work confined to the efficiency cores would keep them saturated and hold itself there while the performance cores sat idle. New processes inherit the priority from their agent, including ones that detach.

**When memory gets tight, idle agent work moves to the background.** The moment free memory drops to 30% (`early_memory_free_percent`, before macOS itself reports pressure) or memory pressure leaves normal, every agent process that has sat below 5% CPU and 1 MB/s of disk I/O for 10 s (`agent_idle_cpu_percent`, `agent_idle_seconds`) switches to Darwin background mode: watchers, idle dev servers, language servers. Agents themselves and any process running others stay out, even when idle: a process started from one in background mode is born in it, so every command an agent runs would start on the efficiency cores. macOS keeps background processes' memory on its own page queue and reclaims it first, so when RAM runs short it swaps that idle agent memory instead of the memory behind WindowServer, your browser and your clicks, and it costs the agent nothing because the process isn't running. Busy agent work (builds, tests, installs) keeps every core at full speed; the moment an idle process gets busy again it leaves the background on the next scan.

**When memory spills to swap, all agent work moves to the background.** While memory is tight and 10 MB a second or more is written to swap, busy agent work joins the idle work in background mode, so its memory is swapped before yours and its disk I/O gives way to your swap-ins. Free memory can read normal while the Mac is out of room: macOS packs memory away and unpacks it again the moment something touches it, and every app waits on that. On the Mac this was built on, a slowdown showed 45% free and "normal" pressure while 1,600 MB a second went through the compressor in each direction. So a spill while macOS repacks 600 MB a second (`thrashing_megabytes_per_second`) counts as thrashing, and as tight memory whatever the free percentage. It costs agents the performance cores for as long as the spill reads, and no longer: thrashing comes in bursts of a few seconds, and holding agent work in the background for a minute after each one kept it on the efficiency cores almost without a break while the performance cores sat idle. Repacking alone is not enough: the compressor also churns in bursts with half of memory free, and on 2026-11-26 it passed 1,700 MB a second at 62% free with nothing swapped and no lag for the user, while the guard held agent jobs for 94% of an hour on such bursts.

**When agents hold more memory than the Mac has, their memory-heavy jobs take turns.** Background mode decides whose memory is swapped first; it cannot make memory. On the Mac this was built on, four agent projects once held 22 GB between them on 16 GB: macOS swapped without end, the disk stalled for 5.5 s and the trackpad froze, with the background rule above already in force. So while memory is short (thrashing as above, memory pressure *critical*, or elevated pressure with active swap-out), busy agent processes holding 256 MB or more (`turn_megabytes`) take turns: half of them keep running and the rest are held with `SIGSTOP`; if the shortage lasts, half again, down to one. Once two or more of them hold 512 MB or more (twice `turn_megabytes`), the lighter ones keep running beside the queue, up to 2 GB of them together (8 times `turn_megabytes`, smallest first): a browser tab or a small local server frees little memory while it waits, and whatever is waiting on it may give up, but a dozen type checks at once fill the Mac as surely as one big build. A process with less than half of `turn_megabytes` in RAM, such as a dev server macOS has already compressed or swapped out, keeps running too, since holding it would free almost nothing; it joins the queue if it reads its memory back while memory is short. A turn lasts 10 to 30 s (a third of `turn_seconds` to all of it), shorter the more jobs wait for each one running, so that everyone waiting gets a turn within 20 s until more than two wait for each: a test runner counts its time limit while it is held, and a pause of 30 s fails tests that would have passed. The turn then passes to the ones that waited, a job that finishes hands its place on at once, one that pauses for a second or two lends it to the next in line until it wakes, one that stays quiet for 3 s gives it up, and every 10 s with room to spare (a third of a turn, with the compressor repacking under 600 MB a second and under 10 MB a second written to swap — or every 3 s once memory pressure itself returns to *normal*) lets twice as many run. If memory runs short again within 30 s (`turn_seconds`) of turns ending, the jobs that waited longest go first. A job that grows heavy while memory has room runs and never joins the queue. Held jobs stay in background mode, so their memory is the first to go. A job whose turn it is leaves background mode: macOS compresses background memory down to 4% of RAM even while it is in use, which would starve the one job that is meant to run. Nothing is ended or skipped: every held job gets its turn and runs to its end, and agents get more done this way than by swapping against each other (below). An agent that gives a command a time limit can still end it while it waits, exactly as before. Never held: the agents themselves, a lone heavy job, and anything started by an interactive shell, which would mistake a held job for a finished one. `turn_seconds = 0` turns turns off.

Measured on a 16 GB MacBook Air with about 12 GB free: 8 busy and 6 idle agent jobs of about 1.2 GB each beside a 1 GB stand-in for your app, 60 s, twice per version:

| | 0.6.0 | with turns |
|---|---|---|
| Longest wait to save a file in your app | 5.7 s and 3.7 s | 32 ms and 46 ms |
| Disk stalls the kernel logged | 6 and 2 (longest 3.1 s) | none |
| Longest wait to touch your app's memory | 0.15 s and 6.2 s | 0.68 s and 0.25 s |
| Swap written | 5.1 and 6.2 GB | 1.1 and 0.2 GB |
| Agent work done (rounds a second) | 2.0 and 1.0 | 59 and 74 |

**When heat or busy performance cores get tight, all agent work moves to the background.** Background mode runs agent work on the efficiency cores, so the Mac cools and the performance cores stay free for you. Agents keep running every command. Once the thermal state reaches *serious*, it lasts until a calm minute has passed (`agent_release_after_seconds`): a fanless Air pays for heat minutes later. *Fair* does not count: an Air rests there under light load, so counting it kept agent work on the efficiency cores on a Mac that was barely busy. While the performance cores read 90% busy (`busy_cpu_percent`), it lasts only for that reading: holding it a minute after each busy reading kept agent work on the efficiency cores while the performance cores sat more than half idle, and your apps' lag stayed under 7 ms even on busy readings.

**Never touched otherwise:** every app, including menu-bar apps, and everything an app launched: Terminal builds, dev servers, browser tabs, call audio. macOS's own ownership records ("responsible process") decide this. Also never touched: anything that isn't part of macOS, such as Homebrew services (Postgres, Redis), VPN extensions and other third-party daemons; the `protect` list (AirDrop, Handoff, Universal Control, calls, Siri, accessibility); and anything owned by root.

**Slowed down:** processes that macOS runs by itself with no app behind them, such as photo and media analysis, indexing, iCloud and other sync daemons, and update agents. A process counts as macOS's own only when its code signature marks it as part of macOS, and the same holds for every process that started it.

| Situation | What it does |
|---|---|
| Memory pressure *warning*, thermal *serious*, or a core cluster (efficiency or performance cores) 90% busy | Busy background services (above 30% CPU) get Darwin background priority: efficiency cores, throttled disk and network. They keep running. Released once the Mac is calm. |
| Memory pressure or thermal *critical* | The same, for background services above 10% CPU. |
| A background service pegs the CPU for 3 minutes | Slowed the same way even on a calm Mac, to stop the heat before it builds. Released after 3 quiet minutes. |

When memory pressure turns critical, the log lists the projects using the most memory and the programs in each, so a slowdown can be traced afterwards.

Nothing is ever closed, or announced with a pop-up. Stopping the guard restores every process it slowed and resumes every job it held, except that agents already running keep `nice 10` until they restart, since macOS lets only root raise priority; if it crashes or is killed, its watchdog resumes the held jobs, launchd restarts it, and the new start restores the rest.

## If it freezes

A crash is easy: launchd restarts the guard. A freeze is not: a stuck guard keeps running, so launchd leaves it alone, and the services it slowed would stay slow. So the guard starts a watchdog: a second, tiny process (under 2 MB, no CPU) that sleeps on a pipe and wakes only when the guard sends it a heartbeat every 5 s. If 30 s pass with no heartbeat, the watchdog:

1. restores every process the guard had slowed and resumes every job it held,
2. saves where the guard was stuck to `~/Library/Logs/pressure-guard-freeze-<time>.txt`,
3. kills the guard, so launchd starts a fresh one.

Each step goes to the log. If the watchdog itself dies, the guard starts a new one on its next heartbeat; when the guard stops, its watchdog exits with it. The clock pauses while the Mac sleeps, so waking up never counts as a freeze.

## How it stays light

It is event-driven: macOS wakes it when the heat level changes (`NSProcessInfoThermalStateDidChangeNotification`) and at the kernel's own memory warnings (a GCD memory-pressure source, which fired at none of 82 rises to elevated pressure on the Mac this was built on). Between events it scans every 30 s while calm and every 5 s under stress or while a background service runs hot, so CPU saturation and a stuck background service are still caught. Once a second it looks at the processes that are new, so a coding agent yields before it can start work the guard would never find again, and reads the kernel's memory counters to catch tight memory starting to spill to swap or its pressure rising; no macOS event announces either in time. It scans every second while jobs take turns. A burst of events is folded into at most one scan a second, so a flapping pressure signal can't make it add load. It runs as an interactive launchd job, so launchd's background throttling can't make it lag behind a slowdown. Each scan reads CPU time straight from the kernel (`proc_pid_rusage`) and looks up app ownership only for the few processes busy enough to matter. Measured over a 6-hour run with agents at work on a Mac with 640 processes: 40 s of CPU, 0.2% of one core, and 10 MB of memory. The look at new processes, added since, takes about 0.3 ms of CPU a second.
