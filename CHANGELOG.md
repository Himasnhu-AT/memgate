# Changelog

All notable changes to this project are documented here. The format is
based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the
project follows [Semantic Versioning](https://semver.org/).

## [0.3.0] - 2026-12-28

### Heavy and light jobs

- Every job is light or heavy, and each class has its own queue: builds no
  longer wait for a training run to end. Light is the default: killed at
  4 GB, starts when 2 GB and the floor are free. Heavy jobs may use half of
  the RAM and run one at a time (`--heavy-slots`, `heavy_slots`).
- A job is heavy with `--heavy`, `--gpu`, `class = "heavy"` in a profile,
  `MEMGATE_CLASS=heavy`, or a `--max-gb` over the light limit. `--light`
  overrides that.
- Light jobs leave the last free slot to a waiting heavy job, and stop
  starting once it has waited 10 minutes for memory they use.
- When memory runs low, light jobs are killed before heavy ones.
- **Behavior changes:** a plain job over 4 GB is now killed (it was 9 GB on a
  24 GB machine): use `--heavy`, or set `light_max_gb`. `max_gb`,
  `start_gb` and `reserve_gb` at the top of the config file are now for
  heavy jobs. The default for `slots` is 1 per 6 GB of RAM (was 12), at most
  one per two CPUs (or 2, with fewer than 4).
- Jobs started by 0.2 keep running and share the ledger. They follow their
  old rules (one queue, their own `slots`) until they are done.

### Changed

- The limits for build tools are no longer only for cargo: `--jobs` also sets
  `CMAKE_BUILD_PARALLEL_LEVEL` and `GOMAXPROCS`, `--test-threads` also
  `VITEST_MAX_WORKERS` and `PYTEST_XDIST_AUTO_NUM_WORKERS`.
- Messages say what to do next: after a kill, while waiting (again every 5
  minutes) and when a command is not found, which no longer waits in the
  queue first.
- `memgate status` is a table with column titles. It shows a memory bar,
  each job's folder, and what the next job in the queue is waiting for. On a
  terminal it uses color (unless `NO_COLOR` is set) and cuts commands to the
  terminal width; piped output stays plain and complete. The text no longer
  shows job ids; `--json` is unchanged and still has them.
- Shorter help: `memgate` and `-h` show the essentials, with `run` options in
  groups; `--help` has the details and exit codes.
- `memgate config show` lines up its columns and highlights settings that
  are not defaults.

### Added

- `memgate guide` prints the rules and this machine's limits for AI agents.
- `memgate status` updates live in a terminal until you press `q`. Choose a
  job and press enter to follow the file its output goes to. `-i SECS` sets
  the interval; `--once` prints once, as do `--json`, `--wide` and piped
  output.
- `memgate status --wide` (`-w`) shows full commands and folders.

## [0.2.0] - 2026-12-12

### Added

- Hang gate, on by default on macOS (`--no-hang-gate`, `MEMGATE_HANG_GATE`,
  `hang_gate`): kills a job's process tree early, exit 137 with the reason,
  instead of letting a runaway GPU job panic the machine.
  - Kernel GPU-leak watcher: one `log stream` child per memgate follows
    "PID n may be leaking IOGPUResource (count=c)"; a PID in the job's tree
    with `c >= gpu_leak_count` (default 400000) kills the job.
  - Stall detector: a high-QoS thread ticks every 250 ms; a tick later than
    `stall_secs` (default 3) kills a `--gpu` job at once and any other job
    at the second stall within a minute. Near misses over 1 s are logged.
    Ctrl-Z and `fg` do not count.
  - GPU growth guard: a `--gpu` job whose memory grows by more than
    `gpu_growth_gb` (default 2) within `gpu_growth_secs` (default 10) is
    killed.
  - Also `--stall-secs`, `--gpu-leak-count`, `--gpu-growth-gb`,
    `--gpu-growth-secs`; `memgate batch` shows `killed (hang)`.
- GPU lane: `--gpu`, `MEMGATE_GPU=1` or `gpu = true` mark a job as a GPU
  job; at most `gpu_slots` (default 1, `--gpu-slots`) run machine-wide, and
  each also takes a normal slot. Shown in `memgate status` and `--json`.
  The ledger gains a `gpu` field that older versions ignore.
- `--max-secs` / `max_secs`: kill a job after a wall-clock limit (exit 137).

### Changed

- macOS: a job's memory is the larger of resident size and physical
  footprint, so GPU allocations count against `--max-gb` and the ledger.
  Linux is unchanged. The cap message now says "its memory".

## [0.1.0] - 2026-10-19

First release.

### Added

- `memgate run [OPTIONS] -- CMD` (shorthand `memgate -- CMD`): runs a
  command in its own process group, passes its exit code through, and
  exits 137 with the reason on stderr when memgate kills it. Prints the
  peak RSS of the process tree.
- Machine-wide coordination without a daemon: an `flock`-protected JSON
  ledger in a per-user state directory, fair FIFO admission, `--slots`,
  `--start-gb`, and `--reserve-gb` reservations for jobs that are still
  ramping up.
- `--max-gb` per-job cap on the process tree's RSS.
- `--floor-gb` machine floor: kills the most recently started job first,
  one at a time; `--retry N` re-queues a job killed this way.
- `--exclusive` to run a job alone.
- `memgate batch [-j N | --seq] [--keep-going] [FILE|-]`: runs a list of
  commands, each guarded, with a summary.
- `memgate status [--json]`: running and queued jobs, RSS, available
  memory, slots.
- Ctrl-C, SIGTERM and SIGHUP forwarding with SIGKILL escalation after
  `--grace-secs`; no orphans after a kill or a signal; cleanup of entries
  and leftover processes from a memgate that was itself killed.
- Terminal job control for interactive commands.
- Nested memgate calls inside a job run directly instead of taking a
  second slot.
- Cargo defaults: `CARGO_BUILD_JOBS`, `RUST_TEST_THREADS`,
  `NEXTEST_TEST_THREADS`, `CARGO_INCREMENTAL=0` when unset; `--jobs` and
  `--test-threads` given as flags override inherited values; `--no-env`.
- Configuration: flags, then `MEMGATE_*` environment variables, then a
  `[profile.NAME]` chosen with `--profile`, then the TOML config file, then
  defaults scaled to the machine's RAM and CPUs. `memgate config init`,
  `show` (with each value's source), `path` and `check`.
- `memgate completions <bash|zsh|fish>`.
- A warning when a job's `slots` differs from the value other jobs in the
  ledger use.
- Release workflow building macOS (arm64, x86_64) and Linux x86_64 binaries.
- macOS (sysctl, libproc) and Linux (`/proc`) support.

[0.1.0]: https://github.com/himasnhu-at/memgate/releases/tag/v0.1.0
