# 10. Traces compress faster than a run records

**Status:** accepted · **Date:** 2026-12-25 · supersedes part of [0002](0002-compressed-compact-traces.md)

## Context

[0002](0002-compressed-compact-traces.md) compresses at zstd level 19 on worker threads, because
compression off the recording path never slows a run. That holds while the run is busy. A short run
records faster than level 19 compresses, so its report is printed after a second or two and the
command then waits for the compressor: an `outdated` over 338 packages took ten seconds instead of
two.

## Decision

A trace is compressed at zstd level 3 on the writer thread alone, with the long-distance matching,
the 128 MiB window and the checksum of 0002. Everything else in 0002 stands.

The same traces through the `zstd` command, by CPU time:

| Trace | Expanded | Level 19, two workers | Level 9, one thread | Level 3, one thread |
|---|---:|---:|---:|---:|
| compact, `outdated` | 63 MB | 19.5 s, 1.69 MB | 0.6 s, 2.12 MB | 0.4 s, 2.25 MB |
| full, `upgrade --major` | 164 MB | 55.9 s, 2.43 MB | 1.7 s, 3.27 MB | 1.0 s, 3.47 MB |

## Consequences

- A trace is about 1.4 times the size it was at level 19.
- One thread compresses about 160 MB of records a second, more than a run produces, so worker
  threads and their job settings are gone, and the peak memory of compression fell from about
  400 MB to 150 MB for the full trace above.
- The table has no multi-gigabyte trace. The largest one measured before, 13.8 GB expanded
  ([0008](0008-compact-traces-record-file-states.md)), would take about 90 seconds of one thread
  during a run of two hours.

## References

- [Issue #413](https://github.com/romnn/cooldown/issues/413)
- `crates/cooldown/src/trace/writer.rs`
