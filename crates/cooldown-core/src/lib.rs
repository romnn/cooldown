//! Shared dependency policy, adapter contracts, and portable mutation lifecycle.
//!
//! The crate owns the domain model, policy resolution, decision functions, and filesystem state
//! used to validate or restore accepted project mutations.
//! Concrete package-manager commands, network clients, clocks, and ecosystem-specific version
//! parsing remain outside the core.

pub mod advisory;
pub mod config;
pub mod duration;
pub mod error;
pub mod evaluate;
pub mod fs;
pub mod interrupt;
pub mod model;
pub mod mutation;
pub mod policy;
pub mod ports;
pub mod redact;
pub mod trace;

pub use advisory::{
    Advisory, AdvisoryContext, AdvisoryFetch, AdvisoryId, AdvisoryMode, AdvisoryPolicy,
    AdvisorySeverity, AdvisorySource, AdvisorySourceId, AdvisorySourceKind, AffectedRange,
    PackageAdvisories, RawAdvisory, RawAffectedRange, RawRangeEvent, ResolvedAdvisoryPolicy,
    SecurityRelevance, apply_security_window, classify_advisory, resolve_advisory_policy,
};
pub use error::{CoreError, Diagnostic, DiagnosticKind, Result, ToolTermination, failure_detail};
pub use evaluate::{
    CeilingHold, CeilingReason, FixHold, FixVerdict, PinWindows, ResolveContext,
    advisories_reintroduced_by, better_downgrade, check_pin, check_pin_advised, check_step_advised,
    downgrade_candidates, evaluate, evaluate_advised, evaluate_ceiling_hold,
    evaluate_ceiling_hold_advised, evaluate_fix, evaluate_fix_advised, exceeds_max_major,
    newest_eligible,
};
pub use model::*;
pub use mutation::{
    AcceptedProjectState, BaselineFile, MutationBaseline, ProjectInputSnapshot,
    ProjectMutationFile, ProjectMutationJournal, ProjectMutationState, canonical_shared_file,
};
pub use policy::{
    ByKind, GatingField, MaxMajorPick, NativeEncoding, NativeExemptions, OmissionReason,
    OmittedField, Origin, PatternGlob, PolicyContext, PolicyLayer, PolicyStack, Resolution,
    ResolveKind, ResolveQuery, ResolvedWindow, Rule, Selector, TraceStep, WindowField, WindowSpec,
    native_default_resolution, native_exemptions, omitted_native_fields, package_windows, resolve,
    resolve_max_major, window_exclude_newer,
};
pub use ports::{
    AcceptedPublication, AdmittedVersion, ApplyAttempt, ApplyAttemptOutcome, ApplyObserver,
    Capabilities, Clock, IsolatedMutation, IsolatedMutationProject, IsolatedMutationStrategy,
    JudgedPin, LockedVersion, MutationExecution, MutationRecovery, NativeAdmissionQuery,
    NativeAssessment, NativeEdit, NativeGateQuery, NativeGateRefusal, NativePolicyLayer,
    NativeRule, ObservedLock, PackageRegistry, PreparedMutation, RawArtifact, RawRelease,
    RawWindow, RecoveryDisposition, ReleaseFetcher, ReleaseFilter, ResolveInputs, ResolvedPolicy,
    StartingLock, SyncAdmissionScope, SyncReport, SyncScope, TargetFallback, Tool, ToolRead,
    ToolWrite, debug_assert_sorted, normalize_native,
};
