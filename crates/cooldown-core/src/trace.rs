//! Typed diagnostic observations emitted independently of console logging.
//!
//! The application subscribes to [`TARGET`] and owns persistence and run timestamps.
//! Without a subscriber these observations do no serialization or filesystem work.
//!
//! A subscriber that enables [`TARGET`] at [`tracing::Level::DEBUG`] records a compact trace,
//! and one that enables it at [`tracing::Level::TRACE`] a full one; see [`Detail`].

use crate::fs::hex_sha256;
use crate::{Dependency, FixVerdict, PinVerdict, Release, ResolveContext, Verdict};
use serde::Serialize;
use std::borrow::Cow;
use std::sync::atomic::{AtomicU64, Ordering};

/// The dedicated tracing target for structured run evidence.
pub const TARGET: &str = "cooldown_run_trace";

/// Whether a recorder is listening in the current execution context.
#[must_use]
pub fn enabled() -> bool {
    tracing::enabled!(target: TARGET, tracing::Level::DEBUG)
}

/// How much a recorder keeps of what a run observes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Detail {
    /// Every observation in the shape it was made, for reproducing a run in full.
    Full,
    /// The default: the same decisions and evidence with repetition removed.
    ///
    /// A release list is recorded once as a [`Event::ReleaseSet`] and evaluations refer to it,
    /// as is a dependency's member list as a [`Event::MemberSet`].
    /// Each distinct evaluation has one [`Event::EvaluationDefinition`] with an
    /// [`Event::EvaluationRef`] at every occurrence.
    /// An identical [`Event::PolicyResolved`] is recorded once.
    /// Rejected releases are summarized in their evaluation instead of one
    /// [`Event::ReleaseFiltered`] each, and a native output stream is recorded once complete, so
    /// identical output refers to an earlier copy.
    ///
    /// A registry document whose decoded content the evaluations carry, such as an npm package
    /// document, is recorded as an [`Event::ArtifactSummary`] instead of its bytes.
    Compact,
}

impl Detail {
    /// The detail the recorder in the current execution context keeps, or `None` without one.
    #[must_use]
    pub fn current() -> Option<Self> {
        if tracing::enabled!(target: TARGET, tracing::Level::TRACE) {
            Some(Self::Full)
        } else if enabled() {
            Some(Self::Compact)
        } else {
            None
        }
    }
}

/// Emits one typed observation when a recorder is present.
pub fn emit(event: &Event<'_>) {
    emit_with(event, false);
}

/// Emits `event`, marking an artifact start as a repeated state read ([`state_artifact`]) when
/// `state_read` holds.
fn emit_with(event: &Event<'_>, state_read: bool) {
    if !enabled() {
        return;
    }
    match serde_json::to_string(event) {
        Ok(payload) => {
            if matches!(event, Event::Evaluation { .. })
                && Detail::current() == Some(Detail::Compact)
            {
                let sha256 = hex_sha256(payload.as_bytes());
                tracing::debug!(target: TARGET, trace_event = payload.as_str(), trace_evaluation_sha256 = sha256.as_str());
                return;
            }
            let artifact = match event {
                Event::ArtifactStarted { artifact, .. }
                | Event::ArtifactChunk { artifact, .. }
                | Event::ArtifactFinished { artifact, .. } => Some(*artifact),
                _ => None,
            };
            let input_path = match event {
                Event::ArtifactStarted {
                    source: ArtifactSource::File { path, .. },
                    ..
                } => Some(*path),
                _ => None,
            };
            let sha256 = match event {
                Event::ArtifactStarted { sha256, .. } => *sha256,
                _ => None,
            };
            let complete = matches!(
                event,
                Event::ArtifactFinished {
                    outcome: ArtifactOutcome::Complete,
                    ..
                }
            );
            let once = once_key(event, &payload);
            tracing::debug!(target: TARGET, trace_event = payload.as_str(), trace_artifact = artifact, trace_input_path = input_path, trace_artifact_sha256 = sha256, trace_state_read = state_read, trace_artifact_finished = matches!(event, Event::ArtifactFinished { .. }), trace_artifact_complete = complete, trace_once = once.as_deref());
        }
        Err(err) => {
            tracing::error!(target: TARGET, error = %err, "trace event serialization failed");
        }
    }
}

/// The key under which the recorder writes `event` only once per run, or `None` to write every
/// occurrence.
///
/// Release and member sets are keyed by their kind and hash, so an empty release list and an
/// empty member list are two records.
/// In a compact trace a policy resolution is keyed by its whole payload: the same query at the
/// same clock repeats the same record, while one resolved against other layers is kept.
fn once_key(event: &Event<'_>, payload: &str) -> Option<String> {
    match event {
        Event::ReleaseSet { sha256, .. } => Some(format!("release_set:{sha256}")),
        Event::MemberSet { sha256, .. } => Some(format!("member_set:{sha256}")),
        Event::PolicyResolved { .. } if Detail::current() == Some(Detail::Compact) => Some(
            format!("policy_resolved:{}", hex_sha256(payload.as_bytes())),
        ),
        _ => None,
    }
}

/// A process-local operation identity used to pair starts and finishes across concurrent work.
#[must_use]
pub fn operation_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The role of a file in a trace, which decides whether the trace holds its contents.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputRole {
    /// Application or workspace dependency declarations.
    Manifest,
    /// A resolved lock or native graph document.
    Graph,
    /// A manifest or lock that a mutation may edit.
    WriteSet,
    /// Native resolver or cooldown configuration, which may hold registry credentials.
    Configuration,
    /// A local reference, patch, executable or other resolver input, such as any file in the copy
    /// of a project.
    ResolverInput,
}

impl InputRole {
    /// Whether a trace records a file whole, rather than by its length and digest.
    #[must_use]
    pub fn is_recorded_whole(self) -> bool {
        match self {
            Self::Manifest | Self::Graph | Self::WriteSet => true,
            Self::Configuration | Self::ResolverInput => false,
        }
    }
}

/// One exact native input, declared by the adapter that reads it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EvidenceInput {
    /// The absolute native path, including external workspace references.
    pub path: camino::Utf8PathBuf,
    /// Why this input participates in resolution.
    pub role: InputRole,
}

/// What a native graph document can establish if its capture succeeds.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GraphCoverage {
    /// The document records resolved identities and their dependency bindings.
    Resolved,
    /// The document records pins but omits some or all dependency bindings.
    Inventory {
        /// The limitation of this native format.
        reason: String,
    },
}

/// A native graph source bound to an exact declared artifact, not a filename pattern.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphSource {
    /// The exact input path whose successful capture establishes this evidence.
    pub path: camino::Utf8PathBuf,
    /// The adapter's native format identifier.
    pub format: String,
    /// The fidelity of the original document, without a second graph parser.
    pub coverage: GraphCoverage,
}

/// Files and native graph evidence a read-side adapter can identify without resolving again.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Evidence {
    /// Exact inputs, including paths expected to be absent.
    pub inputs: Vec<EvidenceInput>,
    /// Native graph references, available only when their artifacts capture successfully.
    pub graphs: Vec<GraphSource>,
    /// Missing or declined input coverage, never silently represented as complete.
    pub limitations: Vec<String>,
    /// Ambient native configuration variables present during this snapshot.
    pub environment: Vec<AmbientVariable>,
}

/// A version-only invocation for the adapter's configured native executable.
#[derive(Debug, Clone)]
pub struct ToolVersionCommand {
    /// The executable selected by the adapter, including explicit overrides.
    pub program: String,
    /// Arguments that report the version without resolving a project.
    pub arguments: Vec<String>,
}

/// Which state of a project a leased snapshot describes.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotPhase {
    /// The initial observed state before the run changes any project.
    Initial,
    /// The state protected by the same lease as the associated mutation or refresh.
    BeforeMutation,
    /// Inputs read by an intermediate or staged operation.
    Observed,
    /// The final state while the operation still owns the project.
    Final,
}

/// The origin of one incrementally recorded artifact.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ArtifactSource<'a> {
    /// One exact adapter-declared input.
    File {
        /// The absolute native path.
        path: &'a str,
        /// The adapter's input classification.
        role: InputRole,
    },
    /// A registry POST request body, before it is sent or served from cache.
    HttpRequest {
        /// The endpoint receiving this body.
        url: &'a str,
    },
    /// The command's exact rendered standard output, including workspace-free results.
    Output,
    /// The exact body returned by the registry client, including cache results.
    Http {
        /// The requested URL or POST cache key.
        key: &'a str,
        /// HTTP status of the delivered document.
        status: u16,
        /// Whether the body came from the persistent HTTP cache.
        from_cache: bool,
        /// Whether the delivered cached body was stale.
        stale: bool,
        /// The status the server answered, when this request reached it.
        ///
        /// It is `304` when the server revalidated the cached copy, whose own status is
        /// `status`.
        /// It is absent for a cache hit and for a stale copy served after a network failure.
        #[serde(skip_serializing_if = "Option::is_none")]
        network_status: Option<u16>,
    },
    /// A native process's complete standard output.
    Stdout {
        /// The matching command operation.
        operation: u64,
    },
    /// A native process's complete standard error.
    Stderr {
        /// The matching command operation.
        operation: u64,
    },
}

/// A bounded borrowed artifact chunk, retained without lossy text conversion.
#[derive(Serialize)]
#[serde(tag = "encoding", content = "data", rename_all = "snake_case")]
pub enum Content<'a> {
    /// A complete UTF-8 chunk.
    Utf8(&'a str),
    /// Original bytes when the chunk is not valid UTF-8.
    Bytes(&'a [u8]),
}

impl<'a> Content<'a> {
    /// Borrows the original bytes, using text only when it is lossless.
    #[must_use]
    pub fn from_bytes(bytes: &'a [u8]) -> Self {
        match std::str::from_utf8(bytes) {
            Ok(text) => Self::Utf8(text),
            Err(_) => Self::Bytes(bytes),
        }
    }
}

/// The terminal outcome of an artifact capture.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ArtifactOutcome<'a> {
    /// All bytes were captured.
    Complete,
    /// The declared file did not exist.
    Missing,
    /// The file could not be opened or read.
    Failed {
        /// The actual I/O or inventory error.
        reason: &'a str,
    },
    /// The file changed while it was read, so it cannot establish a coherent input.
    Changed,
}

/// One environment override explicitly supplied to a native command.
#[derive(Debug, Clone, Serialize)]
pub struct EnvironmentOverride {
    /// The variable name.
    pub name: String,
    /// The supplied value, or `None` when the command removes the variable.
    pub value: Option<String>,
}

/// One ambient native configuration variable an adapter reads, recorded by length and digest.
///
/// Any of these values may hold a credential, such as Yarn's `YARN_NPM_AUTH_TOKEN` or an index
/// URL with a password in it, so a trace never records the value itself.
#[derive(Debug, Clone, Serialize)]
pub struct AmbientVariable {
    /// The variable name.
    pub name: String,
    /// The value's length and digest, or `None` when the variable is unset.
    summary: Option<ValueSummary>,
}

impl AmbientVariable {
    /// Summarizes `value`, the variable's value in the environment, if it is set.
    #[must_use]
    pub fn new(name: impl Into<String>, value: Option<&std::ffi::OsStr>) -> Self {
        Self {
            name: name.into(),
            summary: value.map(|value| {
                let bytes = value.as_encoded_bytes();
                ValueSummary {
                    bytes: bytes.len() as u64,
                    sha256: hex_sha256(bytes),
                }
            }),
        }
    }
}

/// The length and digest of a value a trace must not record.
#[derive(Debug, Clone, Serialize)]
struct ValueSummary {
    /// The number of bytes in the value.
    bytes: u64,
    /// The lowercase hex SHA-256 of the value.
    sha256: String,
}

/// The actual candidate ceilings enabled for an evaluation or probe.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateFilters {
    /// Whether the declared upper bound applies.
    pub declared_bound: bool,
    /// Whether the configured maximum major applies.
    pub max_major: bool,
    /// Whether the latest registry tag applies.
    pub latest_tag: bool,
    /// Whether the project's Rust version applies.
    pub rust_version: bool,
}

/// A reason an available release was excluded before cooldown evaluation.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseFilter {
    /// The release is not newer than the locked version.
    CurrentOrOlder,
    /// The release's quality is incompatible with the current dependency.
    Quality,
    /// A cross-major move is outside this dependency's scope.
    Major,
    /// The release was yanked or withdrawn.
    Yanked,
    /// The release had not been published at the evaluation instant.
    NotPublished,
    /// An active third-party exact requirement caps the graph.
    GraphCeiling,
    /// A configured maximum major excludes the release.
    MaxMajor,
    /// The application's explicit declared bound excludes the release.
    DeclaredBound,
    /// The registry's latest tag excludes the release.
    DistTag,
    /// The release needs a newer Rust than the project builds with.
    RustVersion,
    /// The adapter cannot classify the movement.
    Unclassified,
}

/// A release a candidate filter rejected, as an evaluation summarizes it.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct FilteredRelease<'a> {
    /// The rejected release's version.
    pub version: &'a crate::Version,
    /// The filter that rejected it.
    pub reason: ReleaseFilter,
}

/// An observation at the boundary where a decision or external effect occurs.
#[derive(Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum Event<'a> {
    /// The actual process invocation and host, before workspace preparation.
    RunStarted {
        /// The invoked subcommand.
        command: &'a str,
        /// The cooldown version producing the trace.
        version: &'a str,
        /// The host operating system.
        os: &'a str,
        /// The host architecture.
        arch: &'a str,
        /// The process's original working directory.
        directory: &'a str,
        /// How much of the run the trace keeps.
        detail: Detail,
    },
    /// Invocation details follow the compact run header so metadata remains cheap to inspect.
    Invocation {
        /// The original argument vector.
        arguments: &'a [String],
        /// Process-boundary configuration such as `PATH` and `HOME`.
        environment: &'a [EnvironmentOverride],
        /// Every `COOLDOWN_*` variable set, by length and digest, since a variable under the
        /// prefix can hold a secret of its own, such as a CI's `COOLDOWN_DEPLOY_TOKEN`.
        settings: &'a [AmbientVariable],
        /// The absolute project selection, including an explicit directory option.
        selected_directory: &'a str,
    },
    /// The repository boundary chosen by workspace discovery.
    Workspace {
        /// The discovered repository root.
        repository: &'a str,
    },
    /// A configuration file actually loaded while preparing the run.
    Configuration {
        /// The absolute file path.
        path: &'a str,
        /// The exact source before parsing or any sync operation.
        content: &'a str,
    },
    /// The discovered project and its actual effective policy/evaluation clock.
    Project {
        /// The absolute project directory.
        project: &'a str,
        /// The selected ecosystem adapter.
        tool: &'a str,
        /// The immutable policy evaluation instant, independent of wall-clock event times.
        evaluation_at: jiff::Timestamp,
        /// The effective policy as a typed configuration report.
        policy: &'a crate::PolicyStack,
    },
    /// A leased snapshot declares its exact input closure before acquisition starts.
    SnapshotStarted {
        /// The identity shared by its artifacts and terminal record.
        snapshot: u64,
        /// The original or staged project directory.
        project: &'a str,
        /// The owning ecosystem adapter.
        tool: &'a str,
        /// Which protected project state is represented.
        phase: SnapshotPhase,
        /// The adapter-owned native evidence declaration.
        evidence: &'a Evidence,
    },
    /// The snapshot's input enumeration and acquisition has finished.
    SnapshotFinished {
        /// The matching snapshot identity.
        snapshot: u64,
    },
    /// An artifact starts before any bytes are read or copied.
    ArtifactStarted {
        /// Its unique identity within the run.
        artifact: u64,
        /// Its snapshot, or none for process streams.
        snapshot: Option<u64>,
        /// The input or process stream this artifact represents.
        source: ArtifactSource<'a>,
        /// Expected byte length when known.
        size: Option<u64>,
        /// The lowercase hex SHA-256 of the complete content, when it is known before the first
        /// chunk.
        ///
        /// A recorder that has already written identical content in the same run may record this
        /// artifact as a reference to that copy instead of repeating its chunks.
        #[serde(skip_serializing_if = "Option::is_none")]
        sha256: Option<&'a str>,
    },
    /// One bounded artifact chunk, available even if later capture fails.
    ArtifactChunk {
        /// The matching artifact identity.
        artifact: u64,
        /// The byte offset in the recorded content.
        offset: u64,
        /// Original text or bytes. A file is recorded as text without the user information of its
        /// URLs.
        content: Content<'a>,
    },
    /// A complete artifact recorded by its identity alone, without its bytes, in a compact trace.
    ArtifactSummary {
        /// The input or response the bytes came from.
        source: ArtifactSource<'a>,
        /// The number of original bytes.
        bytes: u64,
        /// The lowercase hex SHA-256 of the original bytes.
        sha256: &'a str,
    },
    /// An artifact's terminal state; only complete captures establish available graph evidence.
    ArtifactFinished {
        /// The matching artifact identity.
        artifact: u64,
        /// The number of bytes recorded.
        bytes: u64,
        /// Whether all source bytes were captured coherently.
        outcome: ArtifactOutcome<'a>,
    },
    /// The unscoped dependencies the adapter actually returned to the orchestrator.
    Dependencies {
        /// The original or staged project root.
        project: &'a str,
        /// The ecosystem adapter.
        tool: &'a str,
        /// The full adapter view before package/member filtering.
        dependencies: &'a [Dependency],
    },
    /// The result of a native version-only query.
    ToolVersion {
        /// The project directory used to resolve toolchain/config overrides.
        project: &'a str,
        /// The configured executable path.
        program: &'a str,
        /// The query's output, or an explanation of why no version was obtained.
        result: &'a serde_json::Value,
    },
    /// A native command starts, before spawn can fail or the child can hang.
    CommandStarted {
        /// The identity shared with its terminal event.
        operation: u64,
        /// The configured tool name.
        tool: &'a str,
        /// The executable actually passed to the operating system.
        program: &'a str,
        /// The exact argument vector.
        arguments: &'a [String],
        /// The command's working directory.
        directory: Option<&'a str>,
        /// Explicit command environment overrides, excluding inherited ambient variables.
        environment: &'a [EnvironmentOverride],
    },
    /// A native command ends, fails to spawn, or is interrupted.
    CommandFinished {
        /// The matching start identity.
        operation: u64,
        /// Monotonic microseconds from the start until the process was observed to exit, or until
        /// the command failed or was cancelled when no exit was observed.
        ///
        /// The record's own time says when its output was collected as well.
        duration_us: u64,
        /// The process exit code, absent on a signal or spawn failure.
        exit_code: Option<i32>,
        /// The process's actual code or signal, absent on a spawn/wait failure.
        termination: Option<crate::ToolTermination>,
        /// A spawn/wait/interruption failure, when present.
        error: Option<&'a str>,
    },
    /// A release list an evaluation judged, recorded once per run in a compact trace.
    ReleaseSet {
        /// The lowercase hex SHA-256 of `releases`' JSON, which evaluations refer to.
        sha256: &'a str,
        /// The classified releases.
        releases: &'a serde_json::value::RawValue,
    },
    /// A member list a judged dependency carries, recorded once per run in a compact trace.
    MemberSet {
        /// The lowercase hex SHA-256 of `members`' JSON, which evaluations refer to.
        sha256: &'a str,
        /// The workspace members the dependency is attributed to, in its order.
        members: &'a serde_json::value::RawValue,
    },
    /// An actual core policy evaluation and its full decision inputs/output.
    Evaluation {
        /// The project identity used by policy selectors.
        project: &'a str,
        /// The dependency being judged, including graph and declared constraints.
        ///
        /// In a compact trace its `members` are replaced by a `memberSet` naming the
        /// [`Event::MemberSet`] that holds them.
        dependency: &'a serde_json::value::RawValue,
        /// All available classified release evidence, in a full trace.
        #[serde(skip_serializing_if = "Option::is_none")]
        releases: Option<&'a [Release]>,
        /// The [`Event::ReleaseSet`] holding the release evidence, in a compact trace.
        #[serde(skip_serializing_if = "Option::is_none")]
        release_set: Option<&'a str>,
        /// Every release a candidate filter rejected, in the order the filters judged them;
        /// empty for pin and fix evaluations, which filter none.
        filtered: &'a [FilteredRelease<'a>],
        /// The actual major/bound/tag context used to evaluate the release set.
        context: &'a ResolveContext<'a>,
        /// The fixed evaluation clock used by policy.
        evaluation_at: jiff::Timestamp,
        /// The actual typed core verdict.
        decision: Decision<'a>,
        /// Actual candidate ceiling mask; absent for locked-pin and fix evaluations.
        filters: Option<CandidateFilters>,
    },
    /// The inputs and verdict shared by identical evaluations in a compact trace.
    EvaluationDefinition {
        /// The lowercase hex SHA-256 of the evaluation's JSON.
        sha256: &'a str,
        /// The compact [`Event::Evaluation`] payload, including any release and member references.
        evaluation: &'a serde_json::value::RawValue,
    },
    /// One occurrence of an evaluation recorded in a compact trace.
    EvaluationRef {
        /// The hash of the preceding [`Event::EvaluationDefinition`] this occurrence used.
        sha256: &'a str,
    },
    /// The field-by-field derivation of a policy window.
    PolicyResolved {
        /// The exact selector query.
        query: &'a crate::ResolveQuery<'a>,
        /// The fixed policy evaluation clock.
        evaluation_at: jiff::Timestamp,
        /// The selected window and every contributing or discarded rule.
        resolution: &'a crate::Resolution,
    },
    /// A release was rejected by an actual candidate filter, recorded in a full trace.
    ReleaseFiltered {
        /// The project identity used by the decision.
        project: &'a str,
        /// The package being evaluated.
        dependency: &'a Dependency,
        /// The rejected release.
        release: &'a Release,
        /// The filter that rejected it.
        reason: ReleaseFilter,
    },
    /// A typed state transition in a resolver attempt.
    Mutation {
        /// The original or staged project directory.
        project: &'a str,
        /// The closed transition and its actual decision data.
        transition: Mutation<'a>,
    },
    /// The same structured result printed by the command, including all diagnostics.
    Report {
        /// The complete report envelope.
        report: &'a serde_json::Value,
    },
    /// A terminal run record; its absence identifies an incomplete recording.
    RunFinished {
        /// The process's actual exit status.
        exit_code: u8,
        /// Whether cooperative interruption was requested.
        interrupted: bool,
        /// A preparation or dispatch error, absent for ordinary report outcomes.
        error: Option<&'a str>,
    },
}

impl Event<'_> {
    /// Emits this observation to the current run's recorder, when present.
    pub fn emit(&self) {
        emit(self);
    }
}

/// The inputs and outcome of one policy evaluation, for [`evaluation`].
pub(crate) struct EvaluationRecord<'a> {
    pub(crate) project: &'a str,
    pub(crate) dependency: &'a Dependency,
    pub(crate) releases: &'a [Release],
    pub(crate) filtered: &'a [FilteredRelease<'a>],
    pub(crate) context: &'a ResolveContext<'a>,
    pub(crate) evaluation_at: jiff::Timestamp,
    pub(crate) decision: Decision<'a>,
    pub(crate) filters: Option<CandidateFilters>,
}

/// Emits an [`Event::Evaluation`] in the current recorder's [`Detail`].
///
/// A compact trace records the release list as an [`Event::ReleaseSet`] and the dependency's
/// member list as an [`Event::MemberSet`] first, which the recorder writes once per run however
/// many evaluations refer to them.
pub(crate) fn evaluation(record: &EvaluationRecord<'_>) {
    let Some(detail) = Detail::current() else {
        return;
    };
    let serialized = match detail {
        Detail::Full => {
            serde_json::value::to_raw_value(record.dependency).map(|dependency| (dependency, None))
        }
        Detail::Compact => compact_evaluation_parts(record)
            .map(|(dependency, release_set)| (dependency, Some(release_set))),
    };
    let (dependency, release_set) = match serialized {
        Ok(parts) => parts,
        Err(err) => {
            tracing::error!(target: TARGET, error = %err, "trace event serialization failed");
            return;
        }
    };
    Event::Evaluation {
        project: record.project,
        dependency: &dependency,
        releases: release_set.is_none().then_some(record.releases),
        release_set: release_set.as_deref(),
        filtered: record.filtered,
        context: record.context,
        evaluation_at: record.evaluation_at,
        decision: record.decision,
        filters: record.filters,
    }
    .emit();
}

/// Emits the release and member sets of a compact evaluation, and returns its dependency with
/// `members` replaced by `memberSet` beside the release set's hash.
fn compact_evaluation_parts(
    record: &EvaluationRecord<'_>,
) -> Result<(Box<serde_json::value::RawValue>, String), serde_json::Error> {
    let releases = serde_json::value::to_raw_value(record.releases)?;
    let release_set = hex_sha256(releases.get().as_bytes());
    Event::ReleaseSet {
        sha256: &release_set,
        releases: &releases,
    }
    .emit();
    let members = serde_json::value::to_raw_value(&record.dependency.members)?;
    let member_set = hex_sha256(members.get().as_bytes());
    Event::MemberSet {
        sha256: &member_set,
        members: &members,
    }
    .emit();
    // The array is swapped for its name in the serialized text, so the recording path builds no
    // JSON tree of a member list that can hold thousands of entries.
    // `"members":` occurs once: it is the dependency's only key of that name, and a quote inside
    // a string value is escaped.
    let dependency = serde_json::to_string(record.dependency)?.replacen(
        &format!(r#""members":{}"#, members.get()),
        &format!(r#""memberSet":"{member_set}""#),
        1,
    );
    Ok((
        serde_json::value::RawValue::from_string(dependency)?,
        release_set,
    ))
}

/// Converts an operation duration to a portable JSON integer without truncating it.
#[must_use]
pub fn duration_us(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

/// The actual result of one kind of policy evaluation.
#[derive(Clone, Copy, Serialize)]
#[serde(tag = "kind", content = "verdict", rename_all = "snake_case")]
pub enum Decision<'a> {
    /// A forward candidate-set evaluation.
    Upgrade(&'a Verdict),
    /// A locked-release age gate.
    Pin(&'a PinVerdict),
    /// A downgrade/remediation evaluation.
    Fix(&'a FixVerdict),
}

/// Closed resolver/mutation transitions, correlated through their enclosing operation scope.
#[derive(Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum Mutation<'a> {
    /// A logical trial starts with its actual planned moves.
    TrialStarted {
        /// The moves tried together.
        changes: &'a [crate::Change],
    },
    /// The native resolver returned success; outer graph verification may still roll this trial back.
    Accepted {
        /// The moves the native resolver reports as applied.
        changes: &'a [crate::Change],
    },
    /// A trial failed acceptance or native resolution.
    Rejected {
        /// The trial's exact rejection reason.
        reason: &'a str,
    },
    /// An older or alternative target is selected for a retry.
    Fallback {
        /// The actual alternative movement.
        change: &'a crate::Change,
    },
    /// Restoration of a protected baseline starts.
    RollbackStarted,
    /// Restoration completed successfully.
    RolledBack,
    /// Source drift or another failure prevented restoration.
    RollbackFailed {
        /// The actual restoration failure.
        reason: &'a str,
    },
}

/// Emits already-owned bytes as bounded artifact records without cloning the stream, or as a
/// summary for a file whose [`InputRole`] says so.
pub fn artifact(source: ArtifactSource<'_>, bytes: &[u8]) {
    captured_artifact(source, bytes, ArtifactOutcome::Complete);
}

/// Emits the length and hash of `bytes` as an [`Event::ArtifactSummary`], without the bytes.
pub fn summarized_artifact(source: ArtifactSource<'_>, bytes: &[u8]) {
    if !enabled() {
        return;
    }
    Event::ArtifactSummary {
        source,
        bytes: bytes.len() as u64,
        sha256: &hex_sha256(bytes),
    }
    .emit();
}

/// Emits the bytes of a file a run reads again and again to validate its state, such as a
/// mutation journal's capture, as bounded artifact records.
///
/// A compact recorder records such a read only when the path's content changed since its last
/// recording, so the trace grows with the file's states rather than with its reads.
pub fn state_artifact(source: ArtifactSource<'_>, bytes: &[u8]) {
    artifact_records(None, source, bytes, ArtifactOutcome::Complete, true);
}

/// Emits bytes captured before `outcome` as bounded artifact records.
///
/// The records state the content's hash up front, so a recorder can refer identical content to
/// an earlier copy.
pub fn captured_artifact(source: ArtifactSource<'_>, bytes: &[u8], outcome: ArtifactOutcome<'_>) {
    artifact_records(None, source, bytes, outcome, false);
}

/// Emits an input of the evidence `snapshot` as [`captured_artifact`] does.
pub fn snapshot_artifact(
    snapshot: u64,
    source: ArtifactSource<'_>,
    bytes: &[u8],
    outcome: ArtifactOutcome<'_>,
) {
    artifact_records(Some(snapshot), source, bytes, outcome, false);
}

/// The only place that records the contents of a file: its text without the logins of URLs.
fn artifact_records(
    snapshot: Option<u64>,
    source: ArtifactSource<'_>,
    bytes: &[u8],
    outcome: ArtifactOutcome<'_>,
    state_read: bool,
) {
    if !enabled() {
        return;
    }
    let content = match source {
        ArtifactSource::File { role, .. } if !role.is_recorded_whole() => {
            return summarized_artifact(source, bytes);
        }
        // UTF-16 can pass for UTF-8 with NUL characters.
        ArtifactSource::File { .. } => std::str::from_utf8(bytes)
            .ok()
            .filter(|text| !text.contains('\0'))
            .map(|text| Cow::Owned(crate::redact::url_logins(text).into_bytes())),
        _ => Some(Cow::Borrowed(bytes)),
    };
    let outcome = match (&content, outcome) {
        (None, ArtifactOutcome::Complete) => ArtifactOutcome::Failed {
            reason: "the file is no UTF-8 text, so a login in it could go unnoticed",
        },
        (_, outcome) => outcome,
    };
    let artifact = operation_id();
    let sha256 = content.as_deref().map(hex_sha256);
    emit_with(
        &Event::ArtifactStarted {
            artifact,
            snapshot,
            source,
            size: content.as_ref().map(|content| content.len() as u64),
            sha256: sha256.as_deref(),
        },
        state_read,
    );
    let mut offset = 0;
    for chunk in content.iter().flat_map(|content| content.chunks(64 * 1024)) {
        Event::ArtifactChunk {
            artifact,
            offset,
            content: Content::from_bytes(chunk),
        }
        .emit();
        offset += chunk.len() as u64;
    }
    Event::ArtifactFinished {
        artifact,
        bytes: offset,
        outcome,
    }
    .emit();
}
