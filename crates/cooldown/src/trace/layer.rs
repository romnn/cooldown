use super::Recorder;
use cooldown_core::trace::Detail;
use parking_lot::{Mutex, MutexGuard};
use serde_json::{Map, Value, value::RawValue};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;

pub(crate) struct TraceLayer {
    recorder: Arc<Recorder>,
    excluded_artifacts: Mutex<HashSet<u64>>,
    contents: Mutex<Contents>,
    /// The keys of the records this recorder writes once per run, such as release and member sets
    /// by kind and hash.
    ///
    /// Its lock is held through recording, so a definition always precedes its references.
    written_once: Mutex<HashSet<String>>,
    /// Whether a state read whose content its path already had is left out ([`Self::recording`]).
    coalesce_inputs: bool,
    /// The recorded state of each path, locked from classifying an artifact event through queuing
    /// its record, so the states follow the trace's own order.
    paths: Mutex<PathStates>,
}

/// Which artifact content this recorder wrote.
///
/// Repeated captures of unchanged content, such as every manifest a mutation checkpoint snapshots
/// or the same native output, are then written once per run.
#[derive(Default)]
struct Contents {
    /// The first artifact recorded completely for each content hash.
    ///
    /// An artifact becomes a reference target only after its terminal record, so a reference
    /// never precedes the bytes it names, even when the trace is cut short.
    written: HashMap<String, u64>,
    /// Artifacts whose content is still being recorded, with their hashes.
    pending: HashMap<u64, String>,
    /// Artifacts recorded as references to an earlier identical artifact, whose chunks are omitted.
    duplicates: HashSet<u64>,
}

/// What a compact trace last recorded of each file path, in the order its records were queued
/// ([`TraceLayer::unchanged_input`]).
#[derive(Default)]
struct PathStates {
    /// The content hash of each path's last complete state read, while no other capture of the
    /// path has been recorded since.
    observed: HashMap<String, String>,
    /// The latest state read of each path still being recorded; only its finish settles the path.
    latest: HashMap<String, u64>,
    /// State reads still being recorded, with their paths and hashes.
    observing: HashMap<u64, (String, String)>,
}

impl TraceLayer {
    /// The run's recording layer: every span and event of cooldown's own crates up to `detail`.
    ///
    /// Typed observations are emitted at DEBUG, and enabling TRACE as well is what makes them
    /// record in full (see [`Detail`]). A compact trace keeps no TRACE event, so a per-lookup
    /// diagnostic stays in the full trace while the spans that correlate the rest are kept.
    /// A compact trace also records a state read of a file only when the path's content changed
    /// since, so it grows with the states a run observes rather than with how often it reads
    /// them.
    pub(crate) fn recording<S>(recorder: Arc<Recorder>, detail: Detail) -> impl Layer<S>
    where
        S: Subscriber + for<'lookup> LookupSpan<'lookup>,
    {
        let level = match detail {
            Detail::Full => tracing::Level::TRACE,
            Detail::Compact => tracing::Level::DEBUG,
        };
        let layer = Self {
            coalesce_inputs: detail == Detail::Compact,
            ..Self::new(recorder)
        };
        layer.with_filter(tracing_subscriber::filter::filter_fn(move |metadata| {
            metadata.target().starts_with("cooldown")
                && (*metadata.level() <= level
                    || (metadata.is_span() && metadata.target() != cooldown_core::trace::TARGET))
        }))
    }

    pub(crate) fn new(recorder: Arc<Recorder>) -> Self {
        Self {
            recorder,
            excluded_artifacts: Mutex::new(HashSet::new()),
            contents: Mutex::new(Contents::default()),
            written_once: Mutex::new(HashSet::new()),
            coalesce_inputs: false,
            paths: Mutex::new(PathStates::default()),
        }
    }

    /// Whether the start of `artifact`, a capture of the file at `path`, is left out: a compact
    /// trace leaves out a state read ([`cooldown_core::trace::state_artifact`]) of the content the
    /// path's last complete state read recorded, while no other capture of the path came between.
    ///
    /// Any other capture of the path forgets its state, so the read after it is recorded.
    fn unchanged_input(
        &self,
        paths: &mut PathStates,
        artifact: u64,
        path: &str,
        sha256: Option<&str>,
        state_read: bool,
    ) -> bool {
        let Some(sha256) = sha256.filter(|_| state_read) else {
            paths.observed.remove(path);
            paths.latest.remove(path);
            return false;
        };
        if !paths.latest.contains_key(path)
            && paths.observed.get(path).is_some_and(|last| last == sha256)
        {
            self.excluded_artifacts.lock().insert(artifact);
            return true;
        }
        paths.latest.insert(path.to_owned(), artifact);
        paths
            .observing
            .insert(artifact, (path.to_owned(), sha256.to_owned()));
        false
    }

    /// Settles `paths` after the terminal record of `artifact`: the latest state read of a path
    /// makes a complete content its last observed one and an incomplete one unknown, so its next
    /// read is recorded.
    fn settle_path(paths: &mut PathStates, artifact: u64, complete: bool) {
        if let Some((path, sha256)) = paths.observing.remove(&artifact)
            && paths.latest.get(&path) == Some(&artifact)
        {
            paths.latest.remove(&path);
            if complete {
                paths.observed.insert(path, sha256);
            } else {
                paths.observed.remove(&path);
            }
        }
    }

    /// Whether `artifact` is a recorded duplicate whose chunk this event carries.
    ///
    /// The terminal record of a duplicate still passes, so its outcome and byte count stay in the
    /// trace.
    fn skips_duplicate_chunk(&self, artifact: u64, finished: bool) -> bool {
        let mut contents = self.contents.lock();
        if !contents.duplicates.contains(&artifact) {
            return false;
        }
        if finished {
            contents.duplicates.remove(&artifact);
        }
        !finished
    }

    /// Returns the earlier artifact that already holds content `sha256` completely, or marks
    /// `artifact` as pending to become that artifact once it is complete.
    fn earlier_copy(&self, artifact: u64, sha256: String) -> Option<u64> {
        let mut contents = self.contents.lock();
        if let Some(&first) = contents.written.get(&sha256) {
            contents.duplicates.insert(artifact);
            return Some(first);
        }
        contents.pending.insert(artifact, sha256);
        None
    }

    /// Makes a pending artifact a reference target after its terminal record, when it captured
    /// its whole content.
    fn finished_copy(&self, artifact: u64, complete: bool) {
        let mut contents = self.contents.lock();
        if let Some(sha256) = contents.pending.remove(&artifact)
            && complete
        {
            contents.written.entry(sha256).or_insert(artifact);
        }
    }

    /// The lock on the keys written once when `key` is not among them yet, held until the new
    /// record is recorded.
    fn unwritten_once(&self, key: &str) -> Option<MutexGuard<'_, HashSet<String>>> {
        let written = self.written_once.lock();
        (!written.contains(key)).then_some(written)
    }

    /// The JSON an event records: the payload of a typed observation, or a diagnostic of any other
    /// event.
    ///
    /// A payload that cannot be recorded fails the recording and yields `None`.
    fn payload(
        &self,
        metadata: &tracing::Metadata<'_>,
        mut fields: Fields,
    ) -> Option<Box<RawValue>> {
        if metadata.target() == cooldown_core::trace::TARGET {
            let Some(Value::String(payload)) = fields.values.remove("trace_event") else {
                self.recorder.fail(format!(
                    "typed event could not be serialized: {:?}",
                    fields.values
                ));
                return None;
            };
            RawValue::from_string(payload)
                .inspect_err(|err| self.recorder.fail(format!("invalid typed event: {err}")))
                .ok()
        } else {
            let event = serde_json::json!({
                "kind": "diagnostic",
                "level": metadata.level().as_str(),
                "target": metadata.target(),
                "fields": fields.values,
            });
            serde_json::value::to_raw_value(&event)
                .inspect_err(|err| self.recorder.fail(err.to_string()))
                .ok()
        }
    }

    fn record_evaluation(
        &self,
        sha256: &str,
        metadata: &tracing::Metadata<'_>,
        fields: Fields,
        spans: &[Value],
    ) {
        use cooldown_core::trace::Event;

        let key = format!("evaluation:{sha256}");
        if let Some(mut written) = self.unwritten_once(&key) {
            let Some(evaluation) = self.payload(metadata, fields) else {
                return;
            };
            let definition = Event::EvaluationDefinition {
                sha256,
                evaluation: &evaluation,
            };
            match serde_json::value::to_raw_value(&definition) {
                Ok(payload) => self.recorder.record(&payload, &[]),
                Err(err) => {
                    self.recorder.fail(err.to_string());
                    return;
                }
            }
            written.insert(key);
        }
        match serde_json::value::to_raw_value(&Event::EvaluationRef { sha256 }) {
            Ok(payload) => self.recorder.record(&payload, spans),
            Err(err) => self.recorder.fail(err.to_string()),
        }
    }

    /// Whether an event of `artifact` is dropped: it belongs to an excluded artifact, or it is a
    /// chunk of a duplicate.
    fn skips_artifact_event(&self, artifact: u64, finished: bool) -> bool {
        let excluded = {
            let mut excluded = self.excluded_artifacts.lock();
            let contains = excluded.contains(&artifact);
            if contains && finished {
                excluded.remove(&artifact);
            }
            contains
        };
        excluded || self.skips_duplicate_chunk(artifact, finished)
    }

    /// `payload` as the trace records it: the start of a repeated artifact refers to the first
    /// copy instead of carrying its own.
    fn deduplicated(
        &self,
        payload: Box<RawValue>,
        artifact: Option<u64>,
        sha256: Option<String>,
        trace_input: bool,
    ) -> Result<Box<RawValue>, serde_json::Error> {
        // The trace's own bytes are excluded from the trace, so they never become the copy a
        // later artifact refers to.
        match (artifact, sha256) {
            (Some(artifact), Some(sha256)) if !trace_input => {
                match self.earlier_copy(artifact, sha256) {
                    Some(first) => duplicate_payload(&payload, first),
                    None => Ok(payload),
                }
            }
            _ => Ok(payload),
        }
    }
}

impl TraceLayer {
    /// Ends the capture `artifact` of the trace's own file at its start, so its bytes never enter
    /// the trace.
    fn exclude_trace_input(&self, artifact: u64, spans: &[Value]) {
        self.excluded_artifacts.lock().insert(artifact);
        let event = cooldown_core::trace::Event::ArtifactFinished {
            artifact,
            bytes: 0,
            outcome: cooldown_core::trace::ArtifactOutcome::Failed {
                reason: "diagnostic trace output is excluded from resolver input capture",
            },
        };
        match serde_json::value::to_raw_value(&event) {
            Ok(event) => self.recorder.record(&event, spans),
            Err(err) => self.recorder.fail(err.to_string()),
        }
    }
}

/// Marks an `artifact_started` payload as a reference to the earlier artifact `first`.
fn duplicate_payload(payload: &RawValue, first: u64) -> Result<Box<RawValue>, serde_json::Error> {
    let mut event: Value = serde_json::from_str(payload.get())?;
    if let Value::Object(fields) = &mut event {
        fields.insert("duplicate_of".to_string(), first.into());
    }
    serde_json::value::to_raw_value(&event)
}

#[derive(Default)]
struct Fields {
    values: Map<String, Value>,
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.values.insert(field.name().to_string(), value.into());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.values.insert(field.name().to_string(), value.into());
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.values.insert(field.name().to_string(), value.into());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.values.insert(field.name().to_string(), value.into());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.values
            .insert(field.name().to_string(), format!("{value:?}").into());
    }
}

#[derive(Clone)]
struct SpanFields {
    operation: u64,
    parent: Option<u64>,
    name: &'static str,
    values: Map<String, Value>,
    started: std::time::Instant,
}

impl<S> Layer<S> for TraceLayer
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    fn on_new_span(
        &self,
        attributes: &tracing::span::Attributes<'_>,
        id: &tracing::span::Id,
        ctx: Context<'_, S>,
    ) {
        let mut fields = Fields::default();
        attributes.record(&mut fields);
        let parent_span = attributes.parent().and_then(|id| ctx.span(id)).or_else(|| {
            attributes
                .is_contextual()
                .then(|| ctx.lookup_current())
                .flatten()
        });
        let parent = parent_span.as_ref().and_then(|span| {
            span.extensions()
                .get::<SpanFields>()
                .map(|fields| fields.operation)
        });
        let operation = cooldown_core::trace::operation_id();
        if let Ok(event) = serde_json::value::to_raw_value(&serde_json::json!({
            "kind": "operation_started", "operation": operation, "parent": parent,
            "name": attributes.metadata().name(), "fields": fields.values,
        })) {
            self.recorder.record(&event, &[]);
        }
        if let Some(span) = ctx.span(id) {
            span.extensions_mut().insert(SpanFields {
                operation,
                parent,
                name: attributes.metadata().name(),
                values: fields.values,
                started: std::time::Instant::now(),
            });
        }
    }

    fn on_record(
        &self,
        id: &tracing::span::Id,
        values: &tracing::span::Record<'_>,
        ctx: Context<'_, S>,
    ) {
        if let Some(span) = ctx.span(id)
            && let Some(fields) = span.extensions_mut().get_mut::<SpanFields>()
        {
            let mut updated = Fields::default();
            values.record(&mut updated);
            fields.values.extend(updated.values);
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        if event.metadata().target() == cooldown_core::trace::TARGET
            && let Some(Value::String(sha256)) = fields.values.remove("trace_evaluation_sha256")
        {
            self.record_evaluation(&sha256, event.metadata(), fields, &scope(event, &ctx));
            return;
        }
        let artifact = if event.metadata().target() == cooldown_core::trace::TARGET {
            fields.values.get("trace_artifact").and_then(Value::as_u64)
        } else {
            None
        };
        // Held until the event's record is queued, so the path states follow the trace's order.
        let mut paths = artifact
            .filter(|_| self.coalesce_inputs)
            .map(|_| self.paths.lock());
        let finished = fields
            .values
            .get("trace_artifact_finished")
            .and_then(Value::as_bool)
            == Some(true);
        if artifact.is_some_and(|artifact| self.skips_artifact_event(artifact, finished)) {
            return;
        }
        let complete = fields
            .values
            .get("trace_artifact_complete")
            .and_then(Value::as_bool)
            == Some(true);
        let once = match fields.values.remove("trace_once") {
            Some(Value::String(key))
                if event.metadata().target() == cooldown_core::trace::TARGET =>
            {
                Some(key)
            }
            _ => None,
        };
        let mut written_once = match &once {
            Some(key) => match self.unwritten_once(key) {
                Some(written) => Some(written),
                None => return,
            },
            None => None,
        };
        let input_path = if event.metadata().target() == cooldown_core::trace::TARGET {
            match fields.values.remove("trace_input_path") {
                Some(Value::String(path)) => Some(path),
                _ => None,
            }
        } else {
            None
        };
        let trace_input = input_path
            .as_deref()
            .is_some_and(|path| self.recorder.is_trace_input(std::path::Path::new(path)));
        let sha256 = match fields.values.remove("trace_artifact_sha256") {
            Some(Value::String(sha256)) => Some(sha256),
            _ => None,
        };
        let state_read = fields.values.remove("trace_state_read") == Some(Value::Bool(true));
        if let (Some(paths), Some(artifact), Some(path)) = (paths.as_mut(), artifact, &input_path)
            && !trace_input
            && self.unchanged_input(paths, artifact, path, sha256.as_deref(), state_read)
        {
            return;
        }
        let Some(payload) = self.payload(event.metadata(), fields) else {
            return;
        };
        let payload = match self.deduplicated(payload, artifact, sha256, trace_input) {
            Ok(payload) => payload,
            Err(err) => {
                self.recorder.fail(format!("invalid typed event: {err}"));
                return;
            }
        };
        let spans = scope(event, &ctx);
        self.recorder.record(&payload, &spans);
        if let (Some(written), Some(key)) = (&mut written_once, once) {
            written.insert(key);
        }
        // The once-set lock guards only the record above; the work below runs without it.
        // ast-grep-ignore: no-explicit-drop
        drop(written_once);
        if let Some(artifact) = artifact.filter(|_| finished) {
            self.finished_copy(artifact, complete);
            if let Some(paths) = paths.as_mut() {
                Self::settle_path(paths, artifact, complete);
            }
        }
        if let Some(artifact) = artifact.filter(|_| trace_input) {
            self.exclude_trace_input(artifact, &spans);
        }
    }

    fn on_close(&self, id: tracing::span::Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(&id) else {
            return;
        };
        let extensions = span.extensions();
        let Some(fields) = extensions.get::<SpanFields>() else {
            return;
        };
        match serde_json::value::to_raw_value(&serde_json::json!({
            "kind": "operation_finished", "operation": fields.operation, "parent": fields.parent,
            "name": fields.name, "fields": fields.values,
            "durationUs": cooldown_core::trace::duration_us(fields.started.elapsed()),
        })) {
            Ok(event) => self.recorder.record(&event, &[]),
            Err(err) => self.recorder.fail(err.to_string()),
        }
    }
}

fn scope<S>(event: &Event<'_>, context: &Context<'_, S>) -> Vec<Value>
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    context
        .event_scope(event)
        .into_iter()
        .flat_map(tracing_subscriber::registry::Scope::from_root)
        .filter_map(|span| span.extensions().get::<SpanFields>().cloned())
        .map(|span| {
            serde_json::json!({
                "operation": span.operation,
                "parent": span.parent,
                "name": span.name,
                "fields": span.values,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::{Recorder, TraceCommand};
    use color_eyre::eyre;
    use cooldown_core::trace::{ArtifactOutcome, ArtifactSource, Content, Event, InputRole};
    use tracing_subscriber::prelude::*;

    /// The events a recorder at `detail` writes for what `emit` observes.
    fn recorded(detail: Detail, emit: impl FnOnce()) -> eyre::Result<Vec<Value>> {
        Ok(recorded_records(detail, emit)?
            .into_iter()
            .filter_map(|mut record| record.as_object_mut()?.remove("event"))
            .collect())
    }

    fn recorded_records(detail: Detail, emit: impl FnOnce()) -> eyre::Result<Vec<Value>> {
        let directory = tempfile::tempdir()?;
        let recorder = Recorder::in_directory(
            directory.path(),
            std::path::Path::new("project"),
            TraceCommand::Upgrade,
        )?;
        let dispatch = tracing::Dispatch::new(
            tracing_subscriber::registry()
                .with(TraceLayer::recording(Arc::clone(&recorder), detail)),
        );
        tracing::dispatcher::with_default(&dispatch, emit);
        recorder.finish();
        let mut records = crate::trace::records(&recorder.path)?;
        let read = records.by_ref().collect::<Result<Vec<_>, _>>()?;
        assert!(!records.truncated(), "the finished trace is complete");
        Ok(read)
    }

    fn artifact_events<'e>(events: &'e [Value], kind: &str, artifact: u64) -> Vec<&'e Value> {
        events
            .iter()
            .filter(|event| event["kind"] == kind && event["artifact"] == artifact)
            .collect()
    }

    /// A capture that starts while an identical one is still being written must not refer to it:
    /// a trace cut off before the first capture's chunks would leave the reference without bytes.
    #[test]
    fn an_artifact_becomes_a_reference_target_only_once_complete() -> eyre::Result<()> {
        let content = "[package]";
        let sha256 = "a".repeat(64);
        let other = "b".repeat(64);
        let events = recorded(Detail::Compact, || {
            let started = |artifact, path, sha256| {
                Event::ArtifactStarted {
                    artifact,
                    snapshot: None,
                    source: ArtifactSource::File {
                        path,
                        role: InputRole::Manifest,
                    },
                    size: Some(9),
                    sha256: Some(sha256),
                }
                .emit();
            };
            let chunk = |artifact| {
                Event::ArtifactChunk {
                    artifact,
                    offset: 0,
                    content: Content::from_bytes(content.as_bytes()),
                }
                .emit();
            };
            let finished = |artifact, outcome| {
                Event::ArtifactFinished {
                    artifact,
                    bytes: 9,
                    outcome,
                }
                .emit();
            };
            // The second capture of the same content runs to completion while the first is
            // still pending.
            started(1, "/a/Cargo.toml", &sha256);
            started(2, "/b/Cargo.toml", &sha256);
            chunk(2);
            finished(2, ArtifactOutcome::Complete);
            chunk(1);
            finished(1, ArtifactOutcome::Complete);
            // A capture after both completed refers to the one that completed first.
            started(3, "/c/Cargo.toml", &sha256);
            chunk(3);
            finished(3, ArtifactOutcome::Complete);
            // An incomplete capture never becomes a reference target.
            started(4, "/d/Cargo.toml", &other);
            chunk(4);
            finished(4, ArtifactOutcome::Changed);
            started(5, "/e/Cargo.toml", &other);
            chunk(5);
            finished(5, ArtifactOutcome::Complete);
        })?;

        // The capture that finished first was pending against nothing complete, so it carries
        // its own bytes.
        let [second] = artifact_events(&events, "artifact_started", 2)[..] else {
            eyre::bail!("one start of the second capture expected");
        };
        assert!(second.get("duplicate_of").is_none(), "{second}");
        assert_eq!(artifact_events(&events, "artifact_chunk", 2).len(), 1);

        // A later capture refers to the first copy that was complete, without chunks.
        let [third] = artifact_events(&events, "artifact_started", 3)[..] else {
            eyre::bail!("one start of the third capture expected");
        };
        assert_eq!(third["duplicate_of"], 2);
        assert_eq!(
            artifact_events(&events, "artifact_chunk", 3),
            Vec::<&Value>::new()
        );
        assert_eq!(artifact_events(&events, "artifact_finished", 3).len(), 1);

        // Content captured only partially is written again by the next capture.
        let [fifth] = artifact_events(&events, "artifact_started", 5)[..] else {
            eyre::bail!("one start of the fifth capture expected");
        };
        assert!(fifth.get("duplicate_of").is_none(), "{fifth}");
        assert_eq!(artifact_events(&events, "artifact_chunk", 5).len(), 1);
        Ok(())
    }

    /// A state read of `content` from the file at `path`, as a mutation journal captures it.
    fn read_state(path: &str, content: &str) {
        cooldown_core::trace::state_artifact(
            ArtifactSource::File {
                path,
                role: InputRole::WriteSet,
            },
            content.as_bytes(),
        );
    }

    /// The `artifact_started` records of `events`, each with the content hash it names and the
    /// artifact it refers to.
    fn starts(events: &[Value]) -> Vec<(String, Option<u64>)> {
        events
            .iter()
            .filter(|event| event["kind"] == "artifact_started")
            .map(|event| {
                (
                    event["source"]["path"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    event["duplicate_of"].as_u64(),
                )
            })
            .collect()
    }

    /// A compact trace records a state read when its path's content changes, not on every read:
    /// repeated reads of one state leave no records, a return to an earlier state refers to its
    /// bytes, and a second path with the same content is its own observation. A full trace keeps
    /// every read.
    #[test]
    fn a_compact_trace_records_a_state_read_when_the_state_changes() -> eyre::Result<()> {
        let reads = || {
            for content in ["a", "a", "b", "b", "a"] {
                read_state("/stage/Cargo.toml", content);
            }
            read_state("/other/Cargo.toml", "a");
        };

        let compact = recorded(Detail::Compact, reads)?;
        let hashes: Vec<Option<&str>> = compact
            .iter()
            .filter(|event| event["kind"] == "artifact_started")
            .map(|event| event["sha256"].as_str())
            .collect();
        let [first, second, third, fourth] = hashes[..] else {
            eyre::bail!("four recorded states expected: {compact:?}");
        };
        assert_eq!((first, third, fourth), (first, first, first));
        assert_ne!(first, second);
        assert_eq!(starts(&compact)[2].1, starts(&compact)[3].1);
        assert!(starts(&compact)[2].1.is_some(), "{compact:?}");

        let full = recorded(Detail::Full, reads)?;
        assert_eq!(starts(&full).len(), 6);
        Ok(())
    }

    /// Another capture of a path, such as an evidence snapshot that found it missing, comes
    /// between two state reads, and a capture still being written when the next read starts:
    /// the next read is recorded either way. A read that is no state read, such as a staged copy's
    /// source, is never left out.
    #[test]
    fn a_state_read_after_another_capture_of_its_path_is_recorded() -> eyre::Result<()> {
        let path = "/stage/Cargo.toml";
        let events = recorded(Detail::Compact, || {
            read_state(path, "a");
            Event::ArtifactStarted {
                artifact: 900,
                snapshot: Some(1),
                source: ArtifactSource::File {
                    path,
                    role: InputRole::WriteSet,
                },
                size: None,
                sha256: None,
            }
            .emit();
            Event::ArtifactFinished {
                artifact: 900,
                bytes: 0,
                outcome: ArtifactOutcome::Missing,
            }
            .emit();
            read_state(path, "a");

            // A read of `b` still being written when a read of `a` starts, as two threads'
            // captures interleave.
            let sha256 = cooldown_core::fs::hex_sha256(b"b");
            let started = Event::ArtifactStarted {
                artifact: 901,
                snapshot: None,
                source: ArtifactSource::File {
                    path,
                    role: InputRole::WriteSet,
                },
                size: Some(1),
                sha256: Some(&sha256),
            };
            let payload = serde_json::to_string(&started).unwrap_or_default();
            tracing::debug!(
                target: cooldown_core::trace::TARGET,
                trace_event = payload.as_str(),
                trace_artifact = 901_u64,
                trace_input_path = path,
                trace_artifact_sha256 = sha256.as_str(),
                trace_state_read = true,
                trace_artifact_finished = false,
                trace_artifact_complete = false,
            );
            read_state(path, "a");
            Event::ArtifactChunk {
                artifact: 901,
                offset: 0,
                content: Content::from_bytes(b"b"),
            }
            .emit();
            Event::ArtifactFinished {
                artifact: 901,
                bytes: 1,
                outcome: ArtifactOutcome::Complete,
            }
            .emit();
            // The late finish of the older read of `b` settles nothing, so `a` stays the state.
            read_state(path, "a");

            for _ in 0..2 {
                cooldown_core::trace::artifact(
                    ArtifactSource::File {
                        path: "/source/package.json",
                        role: InputRole::Manifest,
                    },
                    b"{}",
                );
            }
        })?;
        assert_eq!(
            starts(&events)
                .iter()
                .map(|(path, _)| path.as_str())
                .collect::<Vec<_>>(),
            [
                path,
                path,
                path,
                path,
                path,
                "/source/package.json",
                "/source/package.json"
            ]
        );
        Ok(())
    }

    /// A compact trace keeps cooldown's DEBUG diagnostics and typed events but no TRACE
    /// diagnostic, which a full trace keeps.
    #[test]
    fn a_compact_trace_keeps_no_trace_diagnostic() -> eyre::Result<()> {
        let emit = || {
            tracing::trace!(target: "cooldown::cache", "lookup");
            tracing::debug!(target: "cooldown::cache", "summary");
        };
        let messages = |events: &[Value]| -> Vec<String> {
            events
                .iter()
                .filter(|event| event["kind"] == "diagnostic")
                .filter_map(|event| event["fields"]["message"].as_str().map(str::to_owned))
                .collect()
        };
        assert_eq!(messages(&recorded(Detail::Compact, emit)?), ["summary"]);
        assert_eq!(
            messages(&recorded(Detail::Full, emit)?),
            ["lookup", "summary"]
        );
        Ok(())
    }

    /// A compact trace writes each release list once, however many evaluations judge it.
    #[test]
    fn a_release_set_is_written_once_per_run() -> eyre::Result<()> {
        let first = serde_json::value::to_raw_value(&serde_json::json!([{"version": "1.0.0"}]))?;
        let second = serde_json::value::to_raw_value(&serde_json::json!([{"version": "2.0.0"}]))?;
        let events = recorded(Detail::Compact, || {
            for (sha256, releases) in [("1", &first), ("1", &first), ("2", &second), ("1", &first)]
            {
                Event::ReleaseSet { sha256, releases }.emit();
            }
        })?;
        let sets: Vec<&Value> = events
            .iter()
            .filter(|event| event["kind"] == "release_set")
            .collect();
        let hashes: Vec<&Value> = sets.iter().map(|set| &set["sha256"]).collect();
        let versions: Vec<&Value> = sets
            .iter()
            .map(|set| &set["releases"][0]["version"])
            .collect();
        assert_eq!(hashes, ["1", "2"]);
        assert_eq!(versions, ["1.0.0", "2.0.0"]);
        Ok(())
    }

    /// A member list and a release list with the same bytes are distinct records, each written
    /// once.
    #[test]
    fn member_and_release_sets_are_written_once_per_kind() -> eyre::Result<()> {
        // An empty release list and an empty member list both serialize to `[]`.
        let empty = serde_json::value::to_raw_value(&serde_json::json!([]))?;
        let events = recorded(Detail::Compact, || {
            for _ in 0..2 {
                Event::ReleaseSet {
                    sha256: "empty",
                    releases: &empty,
                }
                .emit();
                Event::MemberSet {
                    sha256: "empty",
                    members: &empty,
                }
                .emit();
            }
        })?;
        let kinds: Vec<&Value> = events.iter().map(|event| &event["kind"]).collect();
        assert_eq!(kinds, ["release_set", "member_set"]);
        Ok(())
    }

    #[test]
    fn compact_evaluations_share_definitions_across_trial_spans() -> eyre::Result<()> {
        use cooldown_core::{
            Dependency, PackageId, ReleaseQuality, ResolveContext, ToolId, Version,
        };

        let tool = ToolId("cargo");
        let dependency = Dependency {
            package: PackageId::new(tool, "itoa", None),
            advisory_identity: None,
            current: Version::new("1.0.0"),
            current_quality: ReleaseQuality::Stable,
            direct: true,
            artifacts: Vec::new(),
            graph_floor: None,
            graph_ceiling: None,
            declared_bound: None,
            members: Vec::new(),
            pinned: false,
            hold_edges: Vec::new(),
        };
        let context = ResolveContext {
            tool,
            project: camino::Utf8Path::new("."),
            allow_major: false,
            honor_declared_bounds: true,
            honor_latest_tag: true,
        };
        let now = jiff::Timestamp::UNIX_EPOCH;
        let later: jiff::Timestamp = "2026-01-02T00:00:00Z".parse()?;
        let evaluate_in_trials = || {
            tracing::debug_span!(target: "cooldown", "resolver_trial", trial = 1).in_scope(|| {
                let _verdict = cooldown_core::evaluate(&dependency, &[], &[], &context, now);
            });
            tracing::debug_span!(target: "cooldown", "resolver_trial", trial = 2).in_scope(|| {
                let _repeated = cooldown_core::evaluate(&dependency, &[], &[], &context, now);
                let _changed = cooldown_core::evaluate(&dependency, &[], &[], &context, later);
            });
        };

        let compact = recorded_records(Detail::Compact, evaluate_in_trials)?;
        let select = |kind: &str| {
            compact
                .iter()
                .filter(|record| record["event"]["kind"] == kind)
                .collect::<Vec<_>>()
        };
        let definitions = select("evaluation_definition");
        let [first, changed] = definitions.as_slice() else {
            eyre::bail!("expected two evaluation definitions, got {definitions:?}");
        };
        let occurrences = select("evaluation_ref");
        let [first_use, repeated_use, changed_use] = occurrences.as_slice() else {
            eyre::bail!("expected three evaluation references, got {occurrences:?}");
        };
        assert_eq!(first_use["event"]["sha256"], first["event"]["sha256"]);
        assert_eq!(repeated_use["event"]["sha256"], first["event"]["sha256"]);
        assert_eq!(changed_use["event"]["sha256"], changed["event"]["sha256"]);
        assert_ne!(first["event"]["sha256"], changed["event"]["sha256"]);
        assert!(first["sequence"].as_u64() < first_use["sequence"].as_u64());
        assert!(first_use["sequence"].as_u64() < repeated_use["sequence"].as_u64());
        assert!(changed["sequence"].as_u64() < changed_use["sequence"].as_u64());
        assert_eq!(first_use["spans"][0]["fields"]["trial"], 1);
        assert_eq!(repeated_use["spans"][0]["fields"]["trial"], 2);
        assert_eq!(repeated_use["spans"], changed_use["spans"]);
        assert_eq!(
            first["event"]["evaluation"]["evaluationAt"],
            now.to_string()
        );
        assert_eq!(
            changed["event"]["evaluation"]["evaluationAt"],
            later.to_string()
        );
        assert_eq!(select("evaluation"), Vec::<&Value>::new());

        let full = recorded(Detail::Full, evaluate_in_trials)?;
        let evaluations: Vec<&Value> = full
            .iter()
            .filter(|event| event["kind"] == "evaluation")
            .collect();
        let [first, repeated, changed] = evaluations.as_slice() else {
            eyre::bail!("expected three inline evaluations, got {evaluations:?}");
        };
        assert_eq!(first, repeated);
        assert_ne!(first, changed);
        assert!(
            full.iter()
                .all(|event| event["kind"] != "evaluation_definition"
                    && event["kind"] != "evaluation_ref")
        );
        Ok(())
    }

    /// A compact trace writes an identical policy resolution once, a full trace every time.
    ///
    /// The same query at the same clock resolved against other layers is another resolution, as
    /// when a project's own stack and the repository's cascade both resolve it.
    #[test]
    fn a_compact_trace_writes_an_identical_policy_resolution_once() -> eyre::Result<()> {
        let builtin = [cooldown_core::config::builtin_default_layer()];
        let repo = [
            cooldown_core::config::builtin_default_layer(),
            cooldown_core::config::parse_config(
                r#"min-age = "30d""#,
                cooldown_core::Origin::Repo("cooldown.toml".into()),
            )?,
        ];
        let query = cooldown_core::ResolveQuery {
            tool: cooldown_core::ToolId("cargo"),
            package: "itoa",
            registry: None,
            project: camino::Utf8Path::new("."),
            kind: cooldown_core::ResolveKind::CurrentPin,
        };
        let resolve_repeatedly = || {
            for layers in [&builtin[..], &builtin[..], &repo[..]] {
                let _resolution =
                    cooldown_core::resolve(layers, &query, jiff::Timestamp::UNIX_EPOCH);
            }
        };
        let deciding_layers = |events: &[Value]| {
            events
                .iter()
                .filter(|event| event["kind"] == "policy_resolved")
                .map(|event| event["resolution"]["window"]["decided_by"].clone())
                .collect::<Vec<_>>()
        };
        let compact = recorded(Detail::Compact, resolve_repeatedly)?;
        assert_eq!(deciding_layers(&compact).len(), 2, "{compact:?}");
        assert_ne!(deciding_layers(&compact)[0], deciding_layers(&compact)[1]);
        let full = recorded(Detail::Full, resolve_repeatedly)?;
        assert_eq!(deciding_layers(&full).len(), 3, "{full:?}");
        Ok(())
    }

    /// A trace holds the contents of a manifest or a lock, and of any other file the length and
    /// digest alone, in full detail too.
    #[test]
    fn only_manifests_and_locks_are_recorded_whole() -> eyre::Result<()> {
        for detail in [Detail::Compact, Detail::Full] {
            for (role, whole) in [
                (InputRole::Manifest, true),
                (InputRole::Graph, true),
                (InputRole::WriteSet, true),
                (InputRole::Configuration, false),
                (InputRole::ResolverInput, false),
            ] {
                let path = "/project/file";
                let events = recorded(detail, || {
                    let source = ArtifactSource::File { path, role };
                    cooldown_core::trace::artifact(source, b"password");
                })?;
                let held = serde_json::to_string(&events)?.contains("password");
                assert_eq!(held, whole, "{role:?}");
            }
        }
        Ok(())
    }

    /// The scan for logins reads UTF-8 text, so the contents of any other file stay out.
    #[test]
    fn a_manifest_that_is_no_utf8_text_is_recorded_without_its_contents() -> eyre::Result<()> {
        let utf16 = "password".encode_utf16().flat_map(u16::to_le_bytes);
        for bytes in [utf16.collect::<Vec<_>>(), b"password\xff".to_vec()] {
            let events = recorded(Detail::Compact, || {
                let source = ArtifactSource::File {
                    path: "/project/file",
                    role: InputRole::Manifest,
                };
                cooldown_core::trace::artifact(source, &bytes);
            })?;
            let kinds: Vec<_> = events.iter().map(|event| &event["kind"]).collect();
            assert_eq!(kinds, ["artifact_started", "artifact_finished"]);
            // Without a digest, no other read can pass for this one.
            assert!(events[0].get("sha256").is_none());
            assert_eq!(events[1]["outcome"]["kind"], "failed");
        }
        Ok(())
    }

    /// The recording layer enables the typed target at TRACE, which selects full detail, only for
    /// a full trace.
    #[test]
    fn the_recording_layer_selects_the_detail() -> eyre::Result<()> {
        for detail in [Detail::Compact, Detail::Full] {
            let mut observed = None;
            recorded(detail, || observed = Detail::current())?;
            assert_eq!(observed, Some(detail));
        }
        Ok(())
    }
}
