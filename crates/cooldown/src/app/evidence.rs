use camino::Utf8Path;
use cooldown_core::trace::{
    ArtifactOutcome, ArtifactSource, Event, Evidence, InputRole, SnapshotPhase,
};
use cooldown_core::{Project, ToolRead};
use std::fs::{File, Metadata};
use std::io::Read as _;

#[derive(Debug)]
pub(crate) struct Session {
    project: String,
    tool: String,
    evidence: Evidence,
}

impl Session {
    pub(crate) fn start(
        reader: &dyn ToolRead,
        project: &Project,
        phase: SnapshotPhase,
    ) -> Option<Self> {
        if !cooldown_core::trace::enabled() {
            return None;
        }
        let evidence = reader.evidence(project).unwrap_or_else(|err| Evidence {
            inputs: vec![cooldown_core::trace::EvidenceInput {
                path: project.manifest.clone(),
                role: cooldown_core::trace::InputRole::Manifest,
            }],
            limitations: vec![err.to_string()],
            ..Evidence::default()
        });
        let session = Self {
            project: project.root.to_string(),
            tool: reader.id().to_string(),
            evidence,
        };
        session.capture(phase);
        Some(session)
    }

    fn capture(&self, phase: SnapshotPhase) {
        let snapshot = cooldown_core::trace::operation_id();
        Event::SnapshotStarted {
            snapshot,
            project: &self.project,
            tool: &self.tool,
            phase,
            evidence: &self.evidence,
        }
        .emit();
        for input in &self.evidence.inputs {
            capture_file(snapshot, &input.path, input.role);
        }
        Event::SnapshotFinished { snapshot }.emit();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.capture(SnapshotPhase::Final);
    }
}

fn capture_file(snapshot: u64, path: &Utf8Path, role: InputRole) {
    let source = ArtifactSource::File {
        path: path.as_str(),
        role,
    };
    let mut bytes = Vec::new();
    let captured =
        open_input(path).and_then(|(file, initial)| read_input(path, file, &initial, &mut bytes));
    if captured.is_err() && !role.is_recorded_whole() {
        return;
    }
    let reason = captured.as_ref().err().map(ToString::to_string);
    let outcome = match &captured {
        Ok(true) => ArtifactOutcome::Complete,
        Ok(false) => ArtifactOutcome::Changed,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound && bytes.is_empty() => {
            ArtifactOutcome::Missing
        }
        Err(_) => ArtifactOutcome::Failed {
            reason: reason.as_deref().unwrap_or("input capture failed"),
        },
    };
    cooldown_core::trace::snapshot_artifact(snapshot, source, &bytes, outcome);
}

fn open_input(path: &Utf8Path) -> std::io::Result<(File, Metadata)> {
    let irregular = || std::io::Error::other("input is not a regular file");
    // Opening a pipe could block.
    if !std::fs::metadata(path)?.is_file() {
        return Err(irregular());
    }
    let file = File::open(path)?;
    let initial = file.metadata()?;
    if !initial.is_file() {
        return Err(irregular());
    }
    Ok((file, initial))
}

/// Reads as much of `file` as `initial` says it has into `bytes`, and returns whether the file at
/// `path` is still the same.
fn read_input(
    path: &Utf8Path,
    mut file: File,
    initial: &Metadata,
    bytes: &mut Vec<u8>,
) -> std::io::Result<bool> {
    (&mut file).take(initial.len().max(1)).read_to_end(bytes)?;
    let read = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let final_state = file.metadata()?;
    Ok(initial.len() == read
        && final_state.len() == read
        && initial.modified()? == final_state.modified()?
        && same_file::Handle::from_file(file)? == same_file::Handle::from_path(path)?)
}

impl super::Workspace {
    pub(crate) async fn trace_initial(&self) {
        if !cooldown_core::trace::enabled() {
            return;
        }
        for project in self.projects() {
            Event::Project {
                project: project.project.root.as_str(),
                tool: project.tool.as_str(),
                evaluation_at: self.now(),
                policy: &project.policy,
            }
            .emit();

            match self
                .project_read_guard_phase(project, SnapshotPhase::Initial)
                .await
            {
                Ok(_guard) => {
                    if let Some(reader) = self.adapter(project.tool)
                        && let Some(version) = reader.version_command()
                    {
                        let driver = cooldown_adapter_util::Driver::from_program(&version.program);
                        let result = tokio::time::timeout(
                            std::time::Duration::from_secs(5),
                            driver.version_stdout(&project.project.root, &version.arguments),
                        )
                        .await;
                        let result = match result {
                            Ok(Ok(version)) => serde_json::json!({"version": version}),
                            Ok(Err(err)) => serde_json::json!({"error": err.to_string()}),
                            Err(_) => {
                                serde_json::json!({"error": "version query timed out after 5s"})
                            }
                        };
                        Event::ToolVersion {
                            project: project.project.root.as_str(),
                            program: &version.program,
                            result: &result,
                        }
                        .emit();
                    }
                }
                Err(err) => {
                    tracing::warn!(project = %project.rel_path, error = %err, "cannot capture initial project evidence");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use color_eyre::eyre;
    use std::io::Write as _;

    #[test]
    fn a_growing_input_is_read_up_to_its_initial_length_and_reported_as_changed() -> eyre::Result<()>
    {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("growing-input");
        std::fs::write(&path, "original")?;
        let path =
            Utf8Path::from_path(&path).ok_or_else(|| eyre::eyre!("UTF-8 fixture path expected"))?;

        let (file, initial) = open_input(path)?;
        std::fs::OpenOptions::new()
            .append(true)
            .open(path)?
            .write_all(b"x")?;
        let mut bytes = Vec::new();
        assert!(!read_input(path, file, &initial, &mut bytes)?);
        assert_eq!(bytes, b"original");
        Ok(())
    }
}
