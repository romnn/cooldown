use super::{EffectiveRegistryQuery, NodeLock, NpmTool};
use crate::admissions::{EffectiveGate, Listed};
use crate::nodecmd::{EnvOverride, NodeCmd};
use crate::npmrc::RegistryOverrides;
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_core::{CoreError, Result};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use tokio::sync::Mutex;

type SettingsKey = (Utf8PathBuf, [u8; 32]);

pub(super) type SettingsCache = Mutex<HashMap<SettingsKey, Arc<Settings>>>;

pub(super) struct Settings {
    pub routing: Option<RegistryOverrides>,
    pub gate: EffectiveGate,
    pub hooks: bool,
    pub named_default_catalog: bool,
    pub cache_dir: Result<Option<Utf8PathBuf>>,
    pub resolution: Resolution,
    pub overrides_file: &'static str,
    pub patches_file: &'static str,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Resolution {
    pub overrides: Option<BTreeMap<String, String>>,
    #[serde(alias = "patched-dependencies")]
    pub patched_dependencies: Option<BTreeMap<String, String>>,
    #[serde(
        alias = "allow-unused-patches",
        alias = "allowNonAppliedPatches",
        alias = "allow-non-applied-patches"
    )]
    pub allow_unused_patches: Option<bool>,
    #[serde(alias = "trust-lockfile")]
    pub trust_lockfile: Option<bool>,
    pub pnpmfile: Option<serde_json::Value>,
}

impl Settings {
    // The listing can include registry credentials. Keep it out of traces, errors and the cache.
    pub(super) async fn query(
        cmd: &NodeCmd,
        root: &Utf8Path,
        env: &[EnvOverride],
        query: EffectiveRegistryQuery,
    ) -> Result<Self> {
        let args = ["config", "list", "--json"].map(str::to_owned);
        let listing = cmd
            .confidential_stdout(root, &args, env)
            .await
            .map_err(|err| {
                CoreError::System(format!(
                    "could not read pnpm's effective configuration: {err}"
                ))
            })?;
        Self::parse(&listing, query)
    }

    pub(super) fn parse(listing: &str, query: EffectiveRegistryQuery) -> Result<Self> {
        let unreadable = || CoreError::System("unreadable package manager configuration".into());
        let listing = serde_json::from_str(listing).map_err(|_| unreadable())?;
        Ok(Self {
            cache_dir: super::pnpm_copy::configured_cache(&listing),
            routing: crate::npmrc::overrides_from_effective_config(&listing, query),
            hooks: crate::admissions::configures_pnpmfile(&listing),
            named_default_catalog: listing.pointer("/catalogs/default").is_some(),
            resolution: if query == crate::lock::Pnpm::EFFECTIVE_REGISTRY {
                Resolution::deserialize(&listing).map_err(|_| unreadable())?
            } else {
                Resolution::default()
            },
            gate: EffectiveGate::from_listing(listing).ok_or_else(unreadable)?,
            overrides_file: "pnpm-workspace.yaml",
            patches_file: "pnpm-workspace.yaml",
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
        let mut manifest = None;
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
            if file == "package.json" && L::ID == crate::lock::Pnpm::ID {
                manifest = Some(bytes);
            }
        }
        let key = (root.to_owned(), digest.finalize().into());
        let mut cache = self.settings.lock().await;
        if let Some(settings) = cache.get(&key) {
            return Ok(Arc::clone(settings));
        }
        // Keep npm's cache and logs out of the project even under a project .npmrc.
        let mut settings = if L::ID == crate::lock::Npm::ID {
            let scratch = self.verify_scratch("npm-verify")?;
            let npm =
                crate::npm_ci::Isolated::new(&self.cmd, root, &scratch, self.registry.offline());
            let listing = npm
                .confidential_stdout(&["config", "list", "--json"])
                .await?;
            Settings::parse(&listing, L::EFFECTIVE_REGISTRY)?
        } else {
            Settings::query(&self.cmd, root, &[], L::EFFECTIVE_REGISTRY).await?
        };
        // pnpm 9 and 10 apply the manifest beneath workspace settings but omit it
        // from config list. pnpm 11 ignores the manifest's pnpm field entirely.
        if let Some(mut manifest) =
            manifest.and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            && let Some(legacy) = manifest.get_mut("pnpm")
            && crate::version::parse(self.manager_version(root).await?.trim())
                .is_some_and(|v| v.major < 11)
        {
            let legacy: Resolution = serde_json::from_value(legacy.take()).map_err(|_| {
                CoreError::Config("unreadable pnpm settings in package.json".into())
            })?;
            let resolution = &mut settings.resolution;
            if resolution.overrides.is_none() {
                resolution.overrides = legacy.overrides;
                settings.overrides_file = "package.json";
            }
            if resolution.patched_dependencies.is_none() {
                resolution.patched_dependencies = legacy.patched_dependencies;
                settings.patches_file = "package.json";
            }
            resolution.allow_unused_patches = resolution
                .allow_unused_patches
                .or(legacy.allow_unused_patches);
        }
        let settings = Arc::new(settings);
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
