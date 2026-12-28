# memgate

[![crates.io](https://img.shields.io/crates/v/memgate.svg)](https://crates.io/crates/memgate)
[![CI](https://github.com/Himasnhu-AT/memgate/actions/workflows/ci.yml/badge.svg)](https://github.com/Himasnhu-AT/memgate/actions/workflows/ci.yml)
[![license: MIT](https://img.shields.io/crates/l/memgate.svg)](https://github.com/Himasnhu-AT/memgate/blob/main/LICENSE)

Run builds and other heavy commands without letting them exhaust the
machine's memory, even when many of them start at once from different
terminals.

```sh
memgate -- cargo build --release
```

## The problem

Several terminals, scripts or AI coding agents on one laptop each decide to
run `cargo build`, `cargo test` or a linker-heavy release build. Each one
alone fits in memory; four at once don't. The machine starts swapping hard,
everything freezes, and on macOS the kernel may kill something you cared
about, or the whole session locks up.

memgate is a small wrapper that every caller puts in front of a heavy
command. All memgate processes on the machine coordinate through a shared
ledger file, with no daemon:

- **Slots.** At most `--slots` guarded jobs run at once, machine-wide.
  The others wait in a fair first-in, first-out queue.
- **Light and heavy jobs.** Builds and tests are light: a small memory cap,
  several at once. Training runs and huge links are heavy: a large cap, one
  at a time. Each class has its own queue, so builds don't wait for hours
  behind a training run.
- **Admission by memory.** A job starts only when enough memory is
  available, after subtracting what jobs that just started are about to use.
- **Per-job cap.** A job whose process tree passes `--max-gb` is killed
  (exit code 137, reason on stderr). Only that job is killed.
- **Machine floor.** When available memory falls under `--floor-gb`, the
  most recently started light job is killed first, one at a time, and heavy
  jobs last, so the most expensive work survives. `--retry N` puts a job killed this way back in the queue.
- **Nothing left behind.** The command runs in its own process group;
  memgate stops the whole tree, forwards Ctrl-C and SIGTERM, and the next
  memgate cleans up after one that was itself killed.
- **Fewer processes per job.** Cargo, CMake, Go, cargo test, nextest, vitest
  and `pytest -n auto` are told to use a few processes, scaled to the
  machine, unless you already set their variables.

## Install

macOS and Linux are supported.

From crates.io (needs Rust 1.85 or later):

```sh
cargo install memgate
```

Prebuilt binaries for macOS (Apple silicon and Intel) and Linux x86_64 are
attached to each [GitHub release](https://github.com/Himasnhu-AT/memgate/releases):

```sh
tar -xzf memgate-v0.3.0-aarch64-apple-darwin.tar.gz
install -m 755 memgate-v0.3.0-aarch64-apple-darwin/memgate ~/.local/bin/
```

From source:

```sh
git clone https://github.com/Himasnhu-AT/memgate
cd memgate
cargo install --path .        # or: cargo build --release && cp target/release/memgate ~/.local/bin/
```

Shell completions:

```sh
memgate completions bash > ~/.local/share/bash-completion/completions/memgate
memgate completions zsh  > "${fpath[1]}/_memgate"
memgate completions fish > ~/.config/fish/completions/memgate.fish
```

## Quick start

```sh
# Instead of `cargo build --release`:
memgate -- cargo build --release

# Options go before the command (or before `--`):
memgate run --max-gb 12 --jobs 2 -- cargo build --release

# Watch what is running and waiting, with logs (q quits):
memgate status
```

When memgate has to wait, it says why:

```text
memgate: waiting: 4 of 4 slots busy
memgate: this is normal and it will start by itself: don't cancel it, rerun it or go around memgate
memgate: see the queue: memgate status --once; rules and limits: memgate guide
memgate: starting after 41.2s in the queue
...
memgate: peak 3.42 GB, exit 0, 2m10s
```

and when it kills something:

```text
memgate: killing `cargo build --release`: its memory 4.11 GB is over the cap of 4.00 GB
memgate: exit 137 means memgate stopped this light job; the command itself did not fail
memgate: light jobs get 4.00 GB. If it needs more, run it as a heavy job (up to 12.00 GB, 1 at a time):
memgate:   memgate run --heavy -- cargo build --release
memgate: or make it smaller: fewer workers (--jobs 2, --test-threads 2), or one package at a time
memgate: all rules and limits: memgate guide
memgate: peak 4.11 GB, killed at its cap, exit 137, 1m02s
```

### For AI agents

`memgate guide` prints the rules (what to run through memgate, light or
heavy, why waiting is normal, what each exit code asks for) with the limits of
this machine. One line in the agents' instructions file is enough:

```text
Run every build, test or other heavy command through memgate, for example
`memgate -- pnpm build`. Read `memgate guide` before the first one.
```

## Light and heavy jobs

| | Light (default) | Heavy |
| --- | --- | --- |
| For | builds, tests, linters, bundlers | training, fat-LTO links, anything over the light cap |
| Killed at | `light_max_gb`, 4 GB | `max_gb`, half of the RAM |
| Starts when free | `floor_gb` + `light_reserve_gb` (2 GB) | `start_gb`, a quarter of the RAM |
| At once | the rest of `slots` | `heavy_slots`, 1 |

A job is heavy if it has `--heavy`, `--gpu`, a `--max-gb` over the light cap
(also from `MEMGATE_MAX_GB` or a profile), `MEMGATE_CLASS=heavy`, or
`class = "heavy"` in its profile. `--light` overrides all of these.

```sh
memgate -- pnpm build                               # light
memgate run --heavy -- python train.py              # heavy, killed at half of the RAM
memgate run --max-gb 16 -- python train.py          # heavy, killed at 16 GB
```

## Examples

### Cargo

```sh
memgate -- cargo test --workspace
memgate -- cargo nextest run          # NEXTEST_TEST_THREADS is set too
memgate -- cargo clippy --all-targets

# Fat-LTO release builds for two targets at once need fewer jobs and a higher cap:
memgate run --heavy --jobs 2 -- \
    cargo build --release --target aarch64-apple-darwin --target x86_64-apple-darwin
```

`--jobs` and `--test-threads` on the command line override values you
already exported. Values from the config file, a profile, `MEMGATE_JOBS`
or the defaults only fill in variables that are unset, so with
`CARGO_BUILD_JOBS=2` exported, `memgate -- cargo build` builds with 2 jobs
and `memgate --jobs 6 -- cargo build` with 6. `--no-env` sets nothing.

### Other tools

```sh
memgate -- pnpm build
memgate -- npm test
memgate -- make -j4
memgate -- sh -c 'cd app && go build ./...'
```

The queue and the memory cap work the same for every command. `--jobs` also
limits CMake (`CMAKE_BUILD_PARALLEL_LEVEL`) and Go (`GOMAXPROCS`), and
`--test-threads` vitest (`VITEST_MAX_WORKERS`) and `pytest -n auto`
(`PYTEST_XDIST_AUTO_NUM_WORKERS`). Others, such as npm scripts, pnpm and
make, have no variable that is safe to set for everyone: pass their own
option, and avoid a bare `make -j`, which has no limit.

### Sequential or parallel

```sh
# Wait until nothing else is running, and keep others waiting until done:
memgate run --exclusive -- cargo build --release

# Run a list of commands, two at a time (each still needs a free slot):
memgate batch -j 2 jobs.txt

# One after another, stopping at the first failure:
memgate batch --seq jobs.txt

# Run them all, even after a failure:
memgate batch --seq --keep-going jobs.txt
```

A batch file has one command per line, run with `sh -c`; blank lines and
lines starting with `#` are skipped. `memgate batch -` (or no file) reads
the list from stdin:

```text
# jobs.txt
cargo build -p server
cargo build -p client
cd tools && cargo test
```

At the end, batch prints a summary and exits with 1 if any command failed
or was not run:

```text
memgate: batch: 2 ok, 1 failed, 0 not run (1m31s)
  ok              52.0s   2.10 GB  cargo build -p server
  exit 101        12.3s   1.40 GB  cargo build -p client
  ok              27.4s    900 MB  cd tools && cargo test
```

### Status

```text
$ memgate status
Memory  █████████░░░░░░░░░░░  12.8 GB free of 24 GB, 11.2 GB used
Slots   2 of 4 in use, heavy 0 of 1, 1 job waiting
Light   starts at 4.4 GB free, killed at 4 GB
Heavy   starts at 6 GB free, killed at 12 GB
Floor   under 2.4 GB free, the newest job is killed, light ones first

Running
    PID   TIME   MEMORY     PEAK  FOLDER          COMMAND
  81234  2m10s  3.10 GB  3.52 GB  code/server     cargo build --release
  81302  12.0s  1.02 GB  1.02 GB  client (login)  cargo test

Waiting: the next job runs alone; it starts when all 2 running jobs have ended
  #    PID  WAITED  FOLDER       COMMAND
  1  81377    8.1s  code/server  [exclusive] cargo bench
```

In a terminal this updates every second until you press `q` (`-i SECS`
changes the interval). Choose a job with the up and down arrows and press
enter to follow its log next to its live memory use; the arrows then scroll,
tab switches files if the job writes to several, and esc goes back. With
`--once`, `--wide` or `--json`, or when the output is piped, `status` prints
once and exits.

memgate does not capture output, so the log is the file a job's output
already goes to, as in `memgate -- cargo build > build.log 2>&1`. This works
for jobs that are already running. A job that prints to a terminal or into a
pipe (`| tail`) has no log to show, and the view says so.

The memory line is green when a light job can start, yellow when jobs have to
wait for memory, and red under the floor. `FOLDER` is the end of the job's
working directory, or `repo (name)` in a `.claude/worktrees/name` checkout.
Commands are cut to the width of the terminal; `--wide` shows them, and the
folders, in full. So does output to a pipe or file, which also has no colors
or bar. `NO_COLOR` turns colors off.

`memgate status --json` prints the same as JSON:

```json
{
  "version": "0.3.0",
  "state_dir": "...",
  "total_bytes": 25769803776,
  "available_bytes": 12025908428,
  "settings": { "slots": 4, "heavy_slots": 1, "gpu_slots": 1, "gpu_running": 0,
                "floor_bytes": 2576980378, "max_bytes": 12884901888,
                "start_bytes": 6442450944, "reserve_bytes": 6442450944,
                "light_max_bytes": 4294967296, "light_start_bytes": 4724464026,
                "light_reserve_bytes": 2147483648 },
  "running": [ { "id": 41, "pid": 81233, "child_pid": 81234, "state": "running",
                 "command": "cargo build --release", "cwd": "...", "exclusive": false,
                 "class": "light", "gpu": false, "slots": 4,
                 "queued_ms": 1760000000000, "started_ms": 1760000000500,
                 "rss_bytes": 3328599654, "peak_bytes": 3779571220,
                 "reserve_bytes": 2147483648 } ],
  "queued": [ { "id": 44, "position": 1, "pid": 81377, "command": "cargo bench",
                "cwd": "...", "exclusive": true, "class": "light",
                "gpu": false, "queued_ms": 1760000123000,
                "reserve_bytes": 2147483648 } ]
}
```

`pid` is the memgate process; `child_pid` leads the job's process group.
`max_bytes`, `start_bytes` and `reserve_bytes` in `settings` are those of
heavy jobs.

## Options and configuration

| Option | Environment | Config key | Default |
| --- | --- | --- | --- |
| `--heavy`, `--light` | `MEMGATE_CLASS` | `class` | auto (see above) |
| `--max-gb SIZE` | `MEMGATE_MAX_GB` | `max_gb` (heavy) | 1/2 of RAM |
| | `MEMGATE_LIGHT_MAX_GB` | `light_max_gb` | 4 GB, at most `max_gb` |
| | `MEMGATE_LIGHT_RESERVE_GB` | `light_reserve_gb` | 2 GB, at most 1/12 of RAM |
| `--floor-gb SIZE` | `MEMGATE_FLOOR_GB` | `floor_gb` | 1/10 of RAM, at least 1 GB |
| `--start-gb SIZE` | `MEMGATE_START_GB` | `start_gb` (heavy) | 1/4 of RAM |
| `--reserve-gb SIZE` | `MEMGATE_RESERVE_GB` | `reserve_gb` (heavy) | same as start |
| `--slots N` | `MEMGATE_SLOTS` | `slots` | 1 per 6 GB of RAM, at most 1 per 2 CPUs (2 on small ones) |
| `--heavy-slots N` | `MEMGATE_HEAVY_SLOTS` | `heavy_slots` | 1 |
| `--retry N` | `MEMGATE_RETRY` | `retry` | 0 |
| `--jobs N` | `MEMGATE_JOBS` | `jobs` | 1 per 6 GB of RAM (heavy: 4 GB), at most the CPU count |
| `--test-threads N` | `MEMGATE_TEST_THREADS` | `test_threads` | 1 per 6 GB of RAM, at most the CPU count |
| `--gpu` | `MEMGATE_GPU=1` | `gpu = true` | off |
| `--gpu-slots N` | `MEMGATE_GPU_SLOTS` | `gpu_slots` | 1 |
| `--max-secs SECS` | `MEMGATE_MAX_SECS` | `max_secs` | 0 (no limit) |
| `--no-hang-gate` | `MEMGATE_HANG_GATE=false` | `hang_gate = false` | on for macOS |
| `--stall-secs SECS` | `MEMGATE_STALL_SECS` | `stall_secs` | 3 (0 = detector off) |
| `--gpu-leak-count N` | `MEMGATE_GPU_LEAK_COUNT` | `gpu_leak_count` | 400000 |
| `--gpu-growth-gb SIZE` | `MEMGATE_GPU_GROWTH_GB` | `gpu_growth_gb` | 2 (0 = guard off) |
| `--gpu-growth-secs SECS` | `MEMGATE_GPU_GROWTH_SECS` | `gpu_growth_secs` | 10 |
| `--no-env` | `MEMGATE_ENV=false` | `env = false` | cargo defaults on |
| `--ramp-secs SECS` | `MEMGATE_RAMP_SECS` | `ramp_secs` | 60 |
| `--grace-secs SECS` | `MEMGATE_GRACE_SECS` | `grace_secs` | 5 |
| `--profile NAME` | `MEMGATE_PROFILE` | `[profile.NAME]` | none |

Sizes are in GB unless they have a unit: `9`, `2.5`, `512M`, `12G`
(binary units: 1G = 1024M). `max_gb`, `start_gb` and `reserve_gb` at the top
of the config file are for heavy jobs; as a flag, a variable or in a profile
they are for the job at hand, whatever its class.

Run-only flags: `--exclusive` and `-q/--quiet` (only errors and kill
reasons are printed).

### Precedence

flags > `MEMGATE_*` environment variables > the selected profile > the
config file's top level > defaults derived from the machine's RAM and CPUs.

### The config file

A TOML file, looked for in this order:

1. `$MEMGATE_CONFIG`, if set
2. `$XDG_CONFIG_HOME/memgate/config.toml`, if that variable is set
3. macOS: `~/Library/Application Support/memgate/config.toml`
4. `~/.config/memgate/config.toml` (accepted on macOS too)

The first file that exists is used. `memgate config init` writes a
commented file with this machine's defaults to the first location.

```toml
slots = 4                 # all jobs
heavy_slots = 1           # of those, heavy ones
light_max_gb = 4
max_gb = 12               # heavy jobs
floor_gb = 2.5
start_gb = "6G"           # numbers are GB; strings may carry a unit
env = true                # set the cargo defaults for jobs

# memgate run --profile release -- cargo build --release
[profile.release]
class = "heavy"
jobs = 2

[profile.tests]
test_threads = 2
retry = 1
```

Unknown keys, unknown profiles and bad values are errors that name the key
and stop the job before it starts, so a typo doesn't silently drop a limit.

```sh
memgate config init               # write a commented default file (--force to replace)
memgate config path               # which file is in use
memgate config check [FILE]       # validate syntax, keys, values and every profile
memgate config show               # effective settings and where each came from
memgate config show --profile release --json
```

```text
$ MEMGATE_SLOTS=1 memgate config show --profile release
Config file ~/Library/Application Support/memgate/config.toml
Profile     release

A job run like this is heavy: it starts when 6 GB is free and is killed at 12 GB

SETTING           VALUE     FROM
class             heavy     profile release
max_gb            12.00 GB  default
floor_gb          2.40 GB   default
start_gb          6.00 GB   default
reserve_gb        6.00 GB   default
slots             1         env MEMGATE_SLOTS
...
```

Since every job compares against its own settings, give all callers the
same `slots` (the config file is the easy way); memgate warns when a job's
`slots` differs from what the other jobs in the ledger use.

## Exit codes

| Code | Meaning |
| --- | --- |
| the command's | the command ran and exited on its own |
| 137 | memgate killed the command: over `--max-gb`, or the machine fell under `--floor-gb` |
| 128+N | stopped by signal N (130 for Ctrl-C), while queued or running |
| 127 | the command was not found |
| 126 | the command could not be run |
| 2 | usage or configuration error (including `config check` finding a problem) |
| 1 | memgate itself failed (for example the state directory is unusable); `batch`: a command failed or was not run; `config init`: the file exists |

## How the coordination works

There is no server. The state directory holds `ledger.json` and a lock file:

- macOS: `~/Library/Caches/memgate`
- Linux: `$XDG_RUNTIME_DIR/memgate`, else `~/.cache/memgate`
- anywhere: `$MEMGATE_STATE_DIR`

Every memgate takes an exclusive `flock` on the lock file, reads the ledger,
makes a small change and writes it back atomically (write, then rename).
The lock is held for microseconds at a time.

1. **Queue.** A new job takes the next ticket number and joins the queue.
   Every poll interval (1 s) it checks whether it may start. Light and
   heavy jobs queue separately, and in each queue only the job with the
   lowest ticket may start. Nothing overtakes a waiting exclusive job.
   Light jobs leave the last free slot to a waiting heavy job, and once it
   has waited 10 minutes for memory they use, no more of them start before
   it. If `slots` is not above `heavy_slots`, there is one queue.
2. **Admission.** The first job of a queue starts when all of these hold:
   no exclusive job is running; if it is exclusive itself, nothing is
   running; fewer than `slots` jobs are running, and for a heavy job fewer
   than `heavy_slots` heavy ones; and the available memory, minus what
   recently started jobs have reserved but not yet used, is at least the
   larger of the start size, `--floor-gb` and the reservation of its class.
3. **Reservations.** Without them, two jobs queued behind a third would
   both see 6 GB free the moment it finishes and both start, though only
   one fits. So a job that just started counts as using
   `reserve - current RSS` for its first `--ramp-secs`, or until it has
   grown into its reservation.
4. **Monitoring.** Each memgate measures its job's process tree (the
   leader, its process group, and all descendants) every second, records
   RSS and peak in the ledger, and kills the job past `--max-gb`.
5. **Machine pressure.** Any memgate that sees available memory under
   `--floor-gb` picks the most recently started light job, or heavy job if
   no light one runs, and marks it in the ledger; that job's memgate kills it. No other job is chosen while a kill
   is in progress, or for a few seconds after it, so the freed memory is
   seen before deciding again. If memory stays low, the next one goes.
6. **Stopping.** memgate sends SIGTERM to the process group and to every
   descendant it saw, waits `--grace-secs`, then sends SIGKILL. After a
   kill or a signal, anything left of the tree is killed too. Ctrl-C and
   SIGTERM are forwarded the same way; a second Ctrl-C kills at once.
7. **Cleanup.** Entries whose memgate is gone (checked by pid and process
   start time, so a reused pid isn't mistaken for the owner) are removed by
   the next memgate that opens the ledger, including `memgate status`, and
   whatever that job left running is killed. On Linux the job's direct
   child also gets `PR_SET_PDEATHSIG`.
8. **Nesting.** memgate sets `MEMGATE_JOB_ID` for its command. A memgate
   started inside a job (a build script, a `make` target, a batch line)
   sees that its parent job already holds a slot and runs the command
   directly, still applying its own `--max-gb`, instead of deadlocking on a
   second slot.

When stdin is a terminal and memgate runs in the foreground, the job gets
the terminal like any shell job: keyboard input and Ctrl-C go to it
directly, and Ctrl-Z suspends memgate together with it.

## GPU jobs and time limits

Metal and other GPU work can saturate the GPU and stall the window server
even when memory is fine. Mark such jobs with `--gpu` (or `MEMGATE_GPU=1`,
or `gpu = true` in a profile): at most `gpu_slots` (default 1) GPU jobs run
machine-wide, and a GPU job also takes a normal slot. A GPU job is heavy
unless it has `--light`; `gpu_slots` above `heavy_slots` raises that too. `memgate status` and `status --json` show GPU jobs (`gpu`,
`settings.gpu_slots`, `settings.gpu_running`).

Ledger compatibility: older memgate versions don't know the `gpu` and `class`
fields and drop them when they rewrite the ledger; the owning memgate writes it again on
every poll, so the lane is only fully reliable once every caller is
upgraded.

`--max-secs SECS` kills a job (exit 137, with the reason on stderr) after it
has run that many wall-clock seconds, not counting time in the queue.

## Hang gate

A guarded job can take the whole machine down without ever using much
memory. On macOS a runaway Metal job can leak GPU resources until the window
server and `watchdogd` stall and the kernel panics ("watchdog timeout"), with
the memory pressure gauge still green. The hang gate watches for that while
a job runs and kills the job's process tree early (SIGTERM, then SIGKILL
after at most 2 seconds; exit 137, reason on stderr). It is on by default on
macOS and acts only on the job's own processes. It has three parts:

1. **Kernel GPU-leak watcher.** One `/usr/bin/log stream` child per memgate
   process (event driven, no polling) follows the kernel's
   `PID n may be leaking IOGPUResource (count=c)` reports. If the PID is in
   the job's process tree (the job, its process group, or any descendant)
   and `c >= gpu_leak_count` (default 400000, the first report), the job is
   killed: `killed: GPU resource leak reported by the kernel, count=c`.
2. **Stall detector.** A thread at the highest quality of service ticks every
   250 ms. A tick that arrives more than `stall_secs` (default 3) late means
   the machine is hanging. A `--gpu` job is killed at the first stall; any
   other job at the second stall within a minute. Ticks more than 1 s late
   are logged to stderr as near misses. Ctrl-Z and `fg` are not stalls.
3. **GPU growth guard.** For `--gpu` jobs: if the job tree's memory (physical
   footprint, which includes GPU allocations) grows by more than
   `gpu_growth_gb` (default 2) within `gpu_growth_secs` (default 10), the job
   is killed as runaway. A job that legitimately loads several GB at start
   needs a higher value; `gpu_growth_gb = 0` turns the guard off.

Tune it with the options in the table above, in a profile, or turn it off
with `--no-hang-gate` / `MEMGATE_HANG_GATE=false`.

Limits: the gate runs in user space. It cannot save a machine whose kernel
is already wedged, and a stall detector can only fire once its thread runs
again; it aims to kill the culprit early, at the first sign (the leak report
came about 4 seconds into the runs that panicked), not to be a guarantee.
If memgate itself is killed with SIGKILL its `log stream` child lingers for
at most 30 minutes (it is started with `--timeout 30m` and restarted by
memgate when it ends). If `log stream` cannot be started, memgate says so
once and the other two checks keep working. Nested memgate calls inside a
job are covered by the outer memgate's gate.

## Platform notes

- **Available memory.** On macOS, `kern.memorystatus_level` (the kernel's
  percentage of free memory, counting reclaimable caches, the number
  `memory_pressure` prints) times `hw.memsize`. On Linux, `MemAvailable`
  from `/proc/meminfo`.
- **Process trees and RSS.** On macOS, `proc_listallpids` and
  `proc_pidinfo` (libproc). On Linux, `/proc/<pid>/stat`.
- **Memory per process.** On macOS this is the larger of the resident size
  and the physical footprint (`proc_pid_rusage`, `ri_phys_footprint`), which
  also counts compressed pages and GPU (IOAccelerator) allocations that
  never show in the resident size. On Linux it is the resident size. The
  figure is called RSS below and in the ledger.
- **RSS** is summed over the tree. Pages shared between processes are
  counted once per process, so the sum can exceed what the job really
  uses; set the cap with that in mind.
- The state directory is per user. Two users don't see each other's jobs
  unless they point `MEMGATE_STATE_DIR` at a directory both can write.

## Limits and non-goals

- **Cooperative.** Only jobs started through memgate take slots and can be
  killed. The memory checks see everything on the machine, though: a
  browser using 10 GB delays admission and can trigger the floor, which
  then kills guarded jobs, never anything else.
- **The hang gate is best effort.** See its limits above.
- **Polling, not a hard limit.** Memory is sampled once a second. A process
  that allocates several GB within a second can overshoot the cap before it
  is stopped. memgate doesn't use cgroups or kernel memory limits.
- **One machine.** Coordination is through a local file; it is not meant
  for NFS or for containers that don't share the state directory.
- **Settings are per caller.** Each job applies its own cap and floor, and
  checks slots against its own `slots` value. Each ledger entry records the
  `slots` its caller used, and a new job whose value differs from the
  others prints a warning, so a stray setting is visible.
- **A stuck queue head blocks its queue.** If the first waiting memgate is
  stopped (for example with Ctrl-Z in a terminal you forgot about), jobs
  behind it wait. `memgate status` shows who is first.
- **Commands left running on purpose survive.** After a normal exit,
  memgate leaves background processes the command started (a compiler
  cache server, say). The tree is swept only after a kill or a signal.
- macOS and Linux only.

## Testing hooks

These environment variables exist for memgate's own tests and may change:

- `MEMGATE_FAKE_KLOG=FILE`: the hang gate reads kernel-log lines appended to
  FILE instead of running `log stream`.
- `MEMGATE_TEST_STALL_MS=N`: the stall monitor sleeps N ms once, as a
  starved thread would.

`MEMGATE_TEST_TOTAL_MB` and `MEMGATE_TEST_AVAILABLE_MB` fake the machine's
memory, `MEMGATE_TEST_AVAILABLE_FILE` names a file whose number (MB) is
read as available memory on every check, `MEMGATE_POLL_MS` sets the poll
interval and `MEMGATE_SETTLE_MS` the pause between pressure kills.

## License

[MIT](https://github.com/Himasnhu-AT/memgate/blob/main/LICENSE), by
[Himanshu](https://github.com/Himasnhu-AT)
