---
title: Run traces
weight: 6
description: "Inspect dependency decisions and resolver timings from their original evidence."
---

# Run traces

`cooldown` records a diagnostic trace for `upgrade`, `fix`, and `outdated` by default. Console
verbosity does not affect recording. The trace includes:

- the invocation and host
- the evaluation clock and effective policy
- native tool versions
- input files and native graph documents
- registry responses
- candidate decisions
- native commands and output
- resolver trials and rollbacks
- final project observations
- command results

Traces are compressed with zstd, and by default they leave out repetition that does not help
debugging (see [Compact and full traces](#compact-and-full-traces)), so a typical run stays well
under 100 MB. Pass `--full-trace`, or set `COOLDOWN_FULL_TRACE=true`, to record everything as it
happens instead.

The trace location is printed to stderr on success and failure, keeping `--json` stdout readable by
other programs. Recording errors produce a warning and preserve the command's normal result.
`--help`, `--version`, and argument-parser failures do not execute a command or create a trace.

Disable recording for a command with `--no-trace`, or set `COOLDOWN_NO_TRACE=true`. Other commands
do not record traces.

## Storage

`--trace-dir <PATH>` overrides the trace directory, as does `COOLDOWN_TRACE_DIR`. Relative overrides
resolve against the invocation working directory. `--no-trace` takes precedence over either override.
The same override selects the trace directory for `prune`; the HTTP cache location is unchanged.
Choose a directory outside inputs consumed by native package managers: writing inside a local
`file:` package changes its contents. Diagnostic trace artifacts are explicitly excluded from input
capture, including aliases, so the recorder cannot recursively capture its own output.

Without an override, an absolute `XDG_CONFIG_HOME` takes precedence. Otherwise traces live in:

| Platform | Directory |
| --- | --- |
| Linux | `~/.config/cooldown/traces/` |
| macOS | `~/Library/Application Support/cooldown/traces/` |
| Windows | `%APPDATA%\cooldown\traces\` |

Names take the form `upgrade-<time>-<directory>-<suffix>.jsonl.zst` (or `fix-` / `outdated-`):

- **`<time>`:** the actual UTC start time.
- **`<directory>`:** the name of the selected directory (the working directory, or the one `-C`
  names), cut to 64 characters, with every character other than ASCII letters, digits, `-` and
  `_` turned into `_`.
- **`<suffix>`:** an atomically allocated random suffix. Concurrent commands use separate files.

Nothing uploads automatically. Inspect a trace before sharing it: native configuration, registry
URLs, environment settings, local paths, and command output can contain credentials or private data.

Five kinds of evidence are recorded without the secrets they can carry:

- **Adapter environment variables:** an evidence snapshot lists the environment variables an
  adapter reads as native configuration, such as `UV_INDEX_URL` or any `YARN_*` variable, by name
  and a `summary` of the value's length and SHA-256 (`null` when unset), never by value, since a
  value can hold a registry token or a password.
- **`COOLDOWN_*` variables:** the `invocation` event records every one the same way, as
  `settings`.
- **Registry URLs:** a registry request records its URL and cache key without user information,
  so a `GOPROXY` of `https://user:token@proxy.corp/` is recorded as `https://proxy.corp/`, as is
  the URL each HTTP cache entry records.
- **Files:** the project's manifests and locks are recorded whole, `pnpm-workspace.yaml` included,
  except that the URLs in them lose their user information. A login that the file spells with escapes,
  such as `\u0040` for the `@`, stays. Any other file, such as a `pip.conf`, a
  `.npmrc` or a file in the copy that an `upgrade` resolves in, is recorded by length and digest.
- **Configuration queries:** the output of the configuration queries of Yarn, npm, pnpm and pip,
  which print registry URLs and tokens, is recorded by length and digest.

## Reading a trace

A trace is a zstd-compressed stream of JSON Lines. Decompress it with the `zstd` command line tool,
which needs no extra options:

```sh
zstd -dc upgrade-<time>-<directory>-<suffix>.jsonl.zst |
  jq -c 'select(.event.kind == "evaluation" or .event.kind == "evaluation_definition" or .event.kind == "evaluation_ref")'
```

Traces written by `cooldown` versions before compression are plain `.jsonl` files and read as they
are.

Each line is an independent JSON record with these fields:

- `producer: "cooldown"`
- `schemaVersion`
- `runId`
- `sequence`
- `timestamp`, the actual UTC time
- `elapsedUs`, monotonic
- `event`
- `spans`, the event's enclosing spans

The event types are tagged by `kind` and defined in `crates/cooldown-core/src/trace.rs`.
Diagnostic log fields supplement these events. Operation records and span references carry stable
IDs and parent IDs; command start/end pairs also have their own operation ID and duration.
Since schema version 11, a command's `durationUs` ends when `cooldown` observes its process exit; the
end record's own `elapsedUs` says when its output was collected as well.

Three events describe the run itself:

- **`run_started`:** the first event. Its record contains the actual UTC start `timestamp`, the
  command, the original working directory, the `cooldown` version, and whether the trace is
  `compact` or `full` (`detail`).
- **`invocation`:** the following event. It contains the arguments, environment overrides,
  `cooldown`'s own settings and selected directory, keeping the header small even for large
  invocations.
- **`run_finished`:** ends a completed recording, including the exit code, interruption status,
  and any dispatch error. A missing terminal record means the recording is incomplete.

Read dates and identity from these fields rather than parsing filenames, whose format is only a
browsing convenience.

Compression runs on a background thread and is faster than the recording, so it does not hold up the
run or its end. The trace reaches the file within about a second. After an abrupt termination the
file ends inside a compressed block: everything flushed before it still decompresses, and only the
last moments of the run are lost. `zstd -dc` prints the records up to the cut and then reports the
truncated input; ignore a partial final line.

Actual wall-clock timestamps describe execution. The project's `evaluationAt` separately identifies
the frozen clock used for release-age decisions, which can differ because of a configured horizon.
Operation and command durations measure elapsed time, including waiting for tools, locks, or I/O.

Snapshots declare exact adapter-owned inputs and native graph sources. Each file or process stream
has three kinds of record:

- `artifact_started`
- bounded `artifact_chunk` records with byte offsets
- `artifact_finished`

Chunks use UTF-8 text where lossless and byte arrays otherwise. Concatenate decoded chunks by
artifact ID and offset to recover the bytes of a process stream, or the text of a file without the
user information of its URLs. A file that is no UTF-8 text has no chunks and the outcome `failed`.
Only a `complete` file artifact establishes
available graph evidence; `missing`, `failed`, and `changed` outcomes never do.

An artifact whose complete content is known up front carries its `sha256`. When a run captures the
same content again, such as an unchanged manifest at every mutation checkpoint, its
`artifact_started` record names the earlier artifact in `duplicate_of` and its chunks are omitted:
recover its bytes from that artifact, which always precedes the reference. Schema version 2
introduced these references; version 1 traces repeat every chunk.

Native lock documents retain distinct copies, sources, workspace packages, and dependency bindings.
Formats containing only pins explicitly declare inventory coverage. Missing locks, unreadable
inputs, and additional inputs that an adapter cannot establish are recorded as limitations. `cooldown`
does not run an extra dependency resolve to fill those gaps. Dynamic build scripts and arbitrary
native plugins can read additional files, so a trace is diagnostic evidence, not a guaranteed
hermetic replay bundle.

Initial snapshots precede project changes. Before-mutation and final snapshots run under the same
project lease as their associated operation. A final snapshot describes that observation's input
closure; subsequent operations have their own snapshots. Native command output and validated
mutation inputs also preserve evidence read while resolving staged projects.

## Compact and full traces

A long run judges the same packages many times, so most of a complete record is repetition. By
default, `cooldown` records a compact trace with the same decisions and evidence:

- Since schema version 9, each distinct evaluation has an `evaluation_definition` with its
  `sha256` and an `evaluation` payload. At every occurrence an `evaluation_ref` names that
  preceding definition by `sha256` and carries the occurrence's sequence, timestamp and spans.
  Earlier compact traces carry the payload inline in each `evaluation` event.
- Each distinct release list is recorded once as a `release_set` event, with its `sha256` and
  `releases`. An evaluation payload names its list in `releaseSet`.
- Each distinct member list is recorded once as a `member_set` event, with its `sha256` and
  `members`. An evaluation's `dependency` names its list in `memberSet`. Traces before schema
  version 5 carry `members` inline.
- An identical `policy_resolved` event, the same query resolved to the same result at the same
  evaluation time, is recorded once, with the timestamp and spans of its first occurrence.
- Every evaluation payload lists the releases its candidate filters rejected, with the reason, in
  `filtered`. A compact trace has no separate `release_filtered` event per release.
- Native stdout and stderr are recorded when the stream ends, including when the command is
  interrupted, times out, or fails, so identical output, such as repeated `cargo metadata` graphs,
  is a `duplicate_of` reference. Output of a command that is still running at an abrupt termination
  is not in a compact trace.
- Since schema version 10, a file `cooldown` reads again and again to validate it, such as a
  staged manifest its mutation journal checks, is recorded when its content changes: a later read
  of the same path with the same content has no records, unless another capture of the path came
  between, and a read that returns to earlier content is a `duplicate_of` reference. A file the
  journal finds missing has no record. A compact trace keeps no TRACE diagnostic, such as a
  per-lookup cache message; the run's totals stay.
- An npm package document that `cooldown` decoded is an `artifact_summary` with its `http` `source`,
  length (`bytes`) and `sha256`, not its body; its releases are in the `release_set`. A 404, error
  or malformed body is recorded in full. Use `--full-trace` to see the document itself, such as the
  literal `latest` tag.

`--full-trace` records the trace as it happens:

- release and member lists inline in every `evaluation`
- every `policy_resolved` event
- one `release_filtered` event per rejected release, with the full dependency
- native output chunks as they arrive
- every read of a validated file, and TRACE diagnostics

Use it to reproduce a problem whose cause the compact trace does not show; it is larger.

## Pruning

Run `cooldown prune` to remove inactive traces and disposable cache artifacts older than 30 days.
Three flags adjust it:

- **`--older-than 7d`:** changes the threshold.
- **`--dry-run`:** inspects the selection.
- **`--json`:** prints a structured summary.

Pruning uses the last modification time for age and validates trace ownership from JSON headers,
without parsing dates or command names from filenames. It covers:

- compressed traces
- the uncompressed `.jsonl` traces of earlier versions
- owned HTTP cache entries in `cooldown`'s cache
- abandoned Yarn verification copies in `cooldown`'s cache

It leaves these alone:

- active trace files
- caches held by a running registry-backed adapter
- unrelated files

Cargo's resolver-rejection memo is in memory and has no persisted files to prune.

Four architecture decision records explain the design:

- **[The original decision](https://github.com/romnn/cooldown/blob/main/adr/0001-default-run-traces.md):**
  ownership, graph fidelity, and incremental recording.
- **[Its amendment](https://github.com/romnn/cooldown/blob/main/adr/0002-compressed-compact-traces.md):**
  compression and compact traces.
- **[Compact file states](https://github.com/romnn/cooldown/blob/main/adr/0008-compact-traces-record-file-states.md):**
  validated files recorded by state, without TRACE diagnostics.
- **[Compression level](https://github.com/romnn/cooldown/blob/main/adr/0010-traces-compress-faster-than-a-run-records.md):**
  why a trace compresses faster than a run records.
