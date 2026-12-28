//! Thin wrappers around the project's own `uv` binary (resolution/apply engine only).

use crate::cutoff;
use crate::lock::UvLock;
use camino::Utf8Path;
use cooldown_adapter_util::{confidential_output, resolve_program};
use cooldown_core::{CoreError, Plan, Project, ToolTermination, VerifyReport};
use std::collections::{BTreeMap, HashSet};
use tokio::process::Command;

/// A handle to the project's own `uv` binary, used only as the resolution/apply engine.
///
/// The binary defaults to `uv` on `PATH` and is overridable via the `COOLDOWN_UV`
/// environment variable. Every method shells out in a given project directory;
/// the cooldown verdict itself is computed in [`cooldown_core`], not here.
#[derive(Clone)]
pub struct Uv {
    pub(crate) bin: String,
    offline: bool,
}

fn failure_detail(out: &std::process::Output) -> String {
    cooldown_core::redact::url_secrets(&cooldown_core::failure_detail(out))
}

impl Uv {
    pub(crate) fn new(offline: bool) -> Self {
        Self {
            bin: std::env::var("COOLDOWN_UV").unwrap_or_else(|_| "uv".to_string()),
            offline,
        }
    }

    async fn output(
        &self,
        dir: &Utf8Path,
        args: &[&str],
    ) -> Result<std::process::Output, CoreError> {
        let mut command = Command::new(resolve_program(&self.bin));
        let offline = self.offline.then_some("--offline");
        command
            .args(offline)
            .args(args)
            .current_dir(dir)
            // uv breaks a long message in the middle of the sentences matched below.
            .env("UV_NO_WRAP", "1");
        let out = confidential_output(&mut command, &self.bin, || {
            std::iter::once(self.bin.as_str())
                .chain(offline)
                .chain(args.iter().copied())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .await?;
        if !out.status.success() {
            // uv also reports a missing index entry as an unsatisfiable graph.
            // Its hint distinguishes that miss from an actual version conflict.
            // A missing Git checkout names the disabled network in the middle of a sentence.
            let stderr = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
            if stderr.contains("packages were unavailable because the network was disabled")
                || stderr.contains("network connectivity is disabled")
            {
                return Err(CoreError::OfflineMiss(format!(
                    "uv: {}",
                    failure_detail(&out)
                )));
            }
        }
        Ok(out)
    }

    async fn run(&self, dir: &Utf8Path, args: &[String]) -> Result<(), CoreError> {
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let out = self.output(dir, &args).await?;
        if out.status.success() {
            Ok(())
        } else {
            Err(CoreError::Tool {
                tool: self.bin.clone(),
                termination: ToolTermination::from_exit_status(out.status),
                stderr: failure_detail(&out),
            })
        }
    }

    /// Reports whether `uv.lock` is current under the project's own uv settings.
    ///
    /// Runs `uv lock --check`: exit 0 means clean (`true`), and the known
    /// "stale lock" exit means `false`.
    ///
    /// # Errors
    ///
    /// A cache miss or any failure other than a stale lock is an error.
    pub async fn verify_check(&self, dir: &Utf8Path) -> Result<bool, CoreError> {
        let out = self.output(dir, &["lock", "--check"]).await?;
        if out.status.success() {
            return Ok(true);
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.contains("needs to be updated") {
            Ok(false)
        } else {
            Err(CoreError::Tool {
                tool: self.bin.clone(),
                termination: ToolTermination::from_exit_status(out.status),
                stderr: failure_detail(&out),
            })
        }
    }

    /// Upper bounds leave room for a requirement that still needs widening.
    pub(crate) async fn lock_resolve(
        &self,
        project: &Project,
        bounds: &BTreeMap<&str, &str>,
        plan: &Plan,
        retained: &HashSet<&str>,
    ) -> Result<(), CoreError> {
        let mut args = vec!["lock".to_string()];
        for (name, bound) in bounds {
            // PEP 440 ordered comparisons take the public version and admit its local builds.
            let public = bound.split_once('+').map_or(*bound, |(public, _)| public);
            args.extend(["-P".into(), format!("{name}<={public}")]);
        }
        args.extend(cutoff::args(project, plan, retained));
        self.run(&project.root, &args).await
    }

    /// Ask uv to keep the selected versions under its own settings.
    ///
    /// uv 0.9 can discard every preference when the cutoff changes.
    /// For multiple versions, scope each pin to the forks uv recorded.
    /// Conflicting extras can leave no marker to pin by, so the caller also compares
    /// the complete result before accepting it.
    pub(crate) async fn lock_selected(
        &self,
        dir: &Utf8Path,
        selected: &UvLock,
        before: &UvLock,
    ) -> Result<(), CoreError> {
        let mut packages = BTreeMap::new();
        for package in &selected.packages {
            packages
                .entry(&package.name)
                .or_insert_with(Vec::new)
                .push(package);
        }
        // With -P, the Windows command line fits well over a thousand typical package pins.
        let mut args = vec!["lock".to_string()];
        for (name, copies) in packages {
            if copies.len() > 1 {
                // Each fork in the lock can identify at most one copy.
                let mut forks: HashSet<_> = selected.resolution.forks.iter().collect();
                if copies.iter().any(|package| {
                    let markers = &package.resolution_markers;
                    markers.is_empty() || markers.iter().any(|marker| !forks.remove(marker))
                }) {
                    continue;
                }
            }
            for package in &copies {
                let Some(version) = package.registry_version() else {
                    continue;
                };
                // -P forces a registry refresh. Let uv reuse its cache for an unchanged
                // alternate source and verify the full selection after settlement.
                if package.alternate_index().is_some() && before.contains_release(package) {
                    continue;
                }
                if copies.len() == 1 {
                    args.extend(["-P".into(), format!("{name}=={version}")]);
                } else {
                    for marker in &package.resolution_markers {
                        args.extend(["-P".into(), format!("{name}=={version}; {marker}")]);
                    }
                }
            }
        }
        self.run(dir, &args).await
    }

    /// Runs `uv sync --locked`, the opt-in install/build verification step.
    ///
    /// # Errors
    ///
    /// Returns an error if uv cannot start or needs uncached data while offline.
    /// Other build failures reach the user through the verification report.
    pub async fn sync(&self, dir: &Utf8Path) -> Result<VerifyReport, CoreError> {
        let out = self.output(dir, &["sync", "--locked"]).await?;
        Ok(VerifyReport {
            ok: out.status.success(),
            detail: if out.status.success() {
                "uv sync succeeded".into()
            } else {
                failure_detail(&out)
            },
        })
    }
}
