use super::{EffectiveRegistryQuery, NodeLock, NpmTool};
use crate::admissions::{EffectiveGate, Listed};
use crate::nodecmd::{EnvOverride, NodeCmd};
use crate::npmrc::RegistryOverrides;
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_core::{CoreError, Result};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

type SettingsKey = (Utf8PathBuf, [u8; 32]);

pub(super) type SettingsCache = Mutex<HashMap<SettingsKey, Arc<Settings>>>;

pub(super) struct Settings {
    pub routing: Option<RegistryOverrides>,
    pub gate: EffectiveGate,
    pub hooks: bool,
    pub allow_unused_patches: bool,
}

// The listing can include registry credentials. Keep it out of traces, errors and the cache.
pub(super) async fn listing(cmd: &NodeCmd, root: &Utf8Path, env: &[EnvOverride]) -> Result<Value> {
    let args = ["config", "list", "--json"].map(str::to_owned);
    let listing = cmd
        .confidential_stdout(root, &args, env)
        .await
        .map_err(|err| {
            CoreError::System(format!(
                "could not read pnpm's effective configuration: {err}"
            ))
        })?;
    parse(&listing)
}

fn parse(listing: &str) -> Result<Value> {
    serde_json::from_str(listing)
        .map_err(|_| CoreError::System("unreadable package manager configuration".into()))
}

impl Settings {
    fn from_listing(listing: Value, query: EffectiveRegistryQuery) -> Result<Self> {
        Ok(Self {
            routing: crate::npmrc::overrides_from_effective_config(&listing, query),
            hooks: crate::admissions::configures_pnpmfile(&listing),
            allow_unused_patches: [
                "allowUnusedPatches",
                "allow-unused-patches",
                "allowNonAppliedPatches",
                "allow-non-applied-patches",
            ]
            .iter()
            .filter_map(|key| listing.get(key))
            .any(|value| !matches!(value, Value::Bool(false) | Value::Null)),
            gate: EffectiveGate::from_listing(listing).ok_or_else(|| {
                CoreError::System("unreadable package manager configuration".into())
            })?,
        })
    }

    pub(super) fn exclusions(&self) -> Result<Vec<String>> {
        match &self.gate.rules {
            Listed::Set(rules) => Ok(rules.clone()),
            Listed::Unset => Ok(Vec::new()),
            Listed::Unreadable => Err(CoreError::System(
                "unreadable pnpm minimumReleaseAgeExclude".into(),
            )),
        }
    }
}

impl<L: NodeLock> NpmTool<L> {
    /// A trial can restore a previous settings file or widen the root manifest.
    /// The same bytes in a different project can select a different binary or registry.
    pub(super) async fn settings(&self, root: &Utf8Path) -> Result<Arc<Settings>> {
        let mut digest = Sha256::new();
        for file in super::pnpm_copy::settings_files() {
            if L::ID == crate::lock::Npm::ID && !matches!(file, "package.json" | ".npmrc") {
                continue;
            }
            let path = root.join(file);
            let bytes = match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(CoreError::Filesystem(format!("{path}: {error}"))),
            };
            digest.update(file);
            digest.update(bytes.len().to_le_bytes());
            digest.update(&bytes);
        }
        let key = (root.to_owned(), digest.finalize().into());
        let mut cache = self.settings.lock().await;
        if let Some(settings) = cache.get(&key) {
            return Ok(Arc::clone(settings));
        }
        // Keep npm's cache and logs out of the project even under a project .npmrc.
        let config = if L::ID == crate::lock::Npm::ID {
            let scratch = self.verify_scratch("npm-verify")?;
            let npm =
                crate::npm_ci::Isolated::new(&self.cmd, root, &scratch, self.registry.offline());
            let listing = npm
                .confidential_stdout(&["config", "list", "--json"])
                .await?;
            parse(&listing)?
        } else {
            listing(&self.cmd, root, &[]).await?
        };
        let settings = Arc::new(Settings::from_listing(config, L::EFFECTIVE_REGISTRY)?);
        cache.insert(key, Arc::clone(&settings));
        Ok(settings)
    }

    /// Failed queries cannot confirm a package's registry.
    pub(super) async fn effective_overrides(&self, root: &Utf8Path) -> Option<RegistryOverrides> {
        if L::EFFECTIVE_REGISTRY == EffectiveRegistryQuery::Unavailable {
            return None;
        }
        self.settings(root).await.ok()?.routing.clone()
    }
}
