# Changelog

All notable changes to this project are documented here. The format is
based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the
project follows [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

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
