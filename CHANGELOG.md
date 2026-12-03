# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0] - 2026-12-03

### Added

- `outage::check` and `Outage`: run a workload once, then run a check on the
  disk states a power cut could leave at every crash point from the first
  acknowledgement on.
- The in-process backend: a simulated disk with a written-down crash model
  (`Model`, `Names`): blocks that keep a prefix of their pending writes,
  lengths chosen apart from blocks, names durable at a directory sync
  (strict) or at any sync in order (ordered).
- `outage::fs`: the part of `std::fs` that storage code uses, recording on a
  simulated disk and passing every other path to the real file system.
- `Budget`: bounded exploration by default, every state of the model on
  request; `Report` says which of the two a run was.
- `Failure`: the earliest failing crash point explored, the losses needed
  for it, the recorded operations up to it, and a `Replay` that checks the
  same state again.
- The kernel backend (`outage::kernel`, Linux): a real file system on a
  `dm-log-writes` device, rebuilt after every logged entry and for subsets of
  the writes cached before each flush. `Log` and `Replayer` read and replay
  such a log on any platform.
- `outage::failpoint`: named points armed per thread or process-wide, with
  count-based triggers; the simulated disk reaches one before every
  operation.
- Examples `quick_start` and `planted_bugs`.

[Unreleased]: https://github.com/jamesgober/outage/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/jamesgober/outage/releases/tag/v0.1.0
