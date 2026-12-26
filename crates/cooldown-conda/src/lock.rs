//! Reading `conda-lock.yml` (the conda-lock tool's output) and the `environment.yml` it is made from.
//! The conda match-spec, archive-name and package-name helpers are shared with the pixi adapter.

use crate::registry::{CHANNEL, CONDA};
use cooldown_core::{ArtifactId, CoreError, Result};
use cooldown_uv::pypi::PYPI;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Where PyPI serves every file from, which tells a locked PyPI file from one of another index.
pub(crate) const PYPI_FILES: &str = "https://files.pythonhosted.org/";

/// The name and version an archive's file name spells.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) struct CondaDep {
    /// The package name.
    pub name: String,
    /// The pinned version.
    pub version: String,
    /// Whether the package is a conda-channel package (vs a PyPI one).
    pub conda: bool,
}

/// One package version a `conda-lock.yml` holds, on whichever platforms.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct LockedPackage {
    pub name: String,
    pub version: String,
    /// The registry that serves the package, or `None` for another channel or index, whose
    /// packages cooldown cannot date.
    pub registry: Option<&'static str>,
    /// The locked file of each platform, a conda build by its MD5 digest.
    pub files: Vec<ArtifactId>,
    /// Whether another conda package in the lock requires exactly this version.
    pub capped: bool,
}

#[derive(serde::Deserialize)]
struct RawLock {
    package: Vec<RawPackage>,
}

#[derive(serde::Deserialize)]
struct RawPackage {
    name: String,
    version: String,
    manager: Manager,
    /// What the package requires, by name, each with the version and build a conda spec allows.
    #[serde(default)]
    dependencies: BTreeMap<String, String>,
    url: String,
    #[serde(default)]
    hash: RawHash,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum Manager {
    Conda,
    Pip,
}

#[derive(Default, serde::Deserialize)]
struct RawHash {
    md5: Option<String>,
}

impl RawPackage {
    /// The registry the locked file comes from, if cooldown reads it.
    ///
    /// A conda file sits at `<channel>/<subdir>/<file>`, on a mirror too.
    fn registry(&self) -> Option<&'static str> {
        match self.manager {
            Manager::Conda => {
                let channel = self.url.rsplit('/').nth(2)?;
                (channel == CHANNEL).then_some(CONDA)
            }
            Manager::Pip => self.url.starts_with(PYPI_FILES).then_some(PYPI),
        }
    }
}

/// Reads the `conda-lock.yml` `content`, one entry per package, version and registry.
///
/// # Errors
///
/// Returns [`CoreError::LockUnreadable`] when `content` is not a lock conda-lock wrote.
pub(crate) fn read(content: &str) -> Result<Vec<LockedPackage>> {
    let raw: RawLock = serde_saphyr::from_str(content)
        .map_err(|err| CoreError::LockUnreadable(format!("conda-lock.yml: {err}")))?;
    let mut pins: HashMap<&str, HashSet<&str>> = HashMap::new();
    let mut files: BTreeMap<_, BTreeSet<&str>> = BTreeMap::new();
    for package in &raw.package {
        if package.manager == Manager::Conda {
            for (name, spec) in &package.dependencies {
                // The build after the version says nothing about the version.
                let version = spec.split_whitespace().next().and_then(exact_version);
                pins.entry(name.as_str()).or_default().extend(version);
            }
        }
        let RawPackage {
            name,
            version,
            manager,
            ..
        } = package;
        files
            .entry((name, version, *manager, package.registry()))
            .or_default()
            .insert(package.hash.md5.as_ref().unwrap_or(&package.url));
    }
    Ok(files
        .into_iter()
        .map(
            |((name, version, manager, registry), files)| LockedPackage {
                name: name.clone(),
                version: version.clone(),
                registry,
                files: files.into_iter().map(|id| ArtifactId(id.into())).collect(),
                capped: manager == Manager::Conda
                    && pins
                        .get(name.as_str())
                        .is_some_and(|versions| versions.contains(version.as_str())),
            },
        )
        .collect())
}

/// A conda match-spec that pins a package to one exact version, borrowing from the spec.
#[derive(Debug, PartialEq)]
pub(crate) struct ExactMatchSpec<'a> {
    /// The package name (the spec's first token, not normalized).
    pub name: &'a str,
    /// The exactly pinned version (any trailing build string dropped).
    pub version: &'a str,
}

/// The name and pinned version of an exact conda match-spec — `libprotobuf 6.31.1` or
/// `ld_impl_linux-64 2.44 h1423503_1` (the trailing build is ignored). `None` for an unconstrained
/// name or a relational/fuzzy spec (`python >=3.9`, `numpy 1.21.*`).
pub(crate) fn exact_match_spec(spec: &str) -> Option<ExactMatchSpec<'_>> {
    let mut tokens = spec.split_whitespace();
    let name = tokens.next()?;
    let version = exact_version(tokens.next()?)?;
    Some(ExactMatchSpec { name, version })
}

/// The version from an exact conda version spec — a bare version (`6.31.1`) or `==X`. `None` for a
/// relational/fuzzy spec (`>=3.9`, `1.21.*`, `>=2.44,<2.45`) or an empty spec.
fn exact_version(spec: &str) -> Option<&str> {
    let version = spec.strip_prefix("==").unwrap_or(spec).trim();
    // Reject relational/fuzzy operators, plus PEP 508 marker (`;`) and extra (`[`) punctuation that a
    // pypi-style requirement in a pixi list could carry, so only a bare version is treated as exact.
    // `!` is *not* rejected: it is the conda/PEP 440 epoch separator (`1!2.0.3`); the relational `!=`
    // is still caught by the `=` it contains.
    if version.is_empty() || version.contains(['<', '>', '=', '~', '*', ',', '|', ' ', ';', '[']) {
        return None;
    }
    Some(version)
}

/// Extracts `(name, version)` from a conda artifact URL: the filename is
/// `{name}-{version}-{build}.{conda,tar.bz2}`, where neither version nor build contains a `-`.
pub(crate) fn conda_from_url(url: &str) -> Option<CondaDep> {
    let file = url.rsplit('/').next()?;
    let stem = file
        .strip_suffix(".conda")
        .or_else(|| file.strip_suffix(".tar.bz2"))?;
    let mut parts = stem.rsplitn(3, '-');
    let _build = parts.next()?;
    let version = parts.next()?;
    let name = parts.next()?;
    Some(CondaDep {
        name: name.to_string(),
        version: version.to_string(),
        conda: true,
    })
}

/// Extracts `(name, version)` from a PyPI artifact URL: a wheel (`{name}-{version}-…​.whl`) or an
/// sdist (`{name}-{version}.tar.gz`).
pub(crate) fn pypi_from_url(url: &str) -> Option<CondaDep> {
    let file = url.rsplit('/').next()?;
    if let Some(stem) = file.strip_suffix(".whl") {
        let mut parts = stem.split('-');
        let name = parts.next()?;
        let version = parts.next()?;
        return Some(CondaDep {
            name: name.to_string(),
            version: version.to_string(),
            conda: false,
        });
    }
    let stem = file.strip_suffix(".tar.gz")?;
    let (name, version) = stem.rsplit_once('-')?;
    Some(CondaDep {
        name: name.to_string(),
        version: version.to_string(),
        conda: false,
    })
}

/// Normalize a package name so the manifest's spelling matches the lock's. PyPI names are
/// case-insensitive and fold runs of `-`, `_`, `.` to a single `-` (PEP 503); conda names lower-case
/// the same way. So `scikit-learn`/`scikit_learn`, `Flask`/`flask`, and `ruamel.yaml`/`ruamel-yaml`
/// all compare equal — the manifest and the URL-derived lock name need not be spelled identically.
#[must_use]
pub fn normalize_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut prev_sep = false;
    for c in name.trim().chars() {
        if matches!(c, '-' | '_' | '.') {
            if !prev_sep {
                out.push('-');
            }
            prev_sep = true;
        } else {
            out.extend(c.to_lowercase());
            prev_sep = false;
        }
    }
    out
}

/// The conda/PyPI package name of a manifest dependency entry, stripped of a channel prefix
/// (`conda-forge::numpy`), version constraint (`numpy>=1.20`), or extras (`requests[security]`).
fn spec_name(spec: &str) -> &str {
    let bare = spec.rsplit("::").next().unwrap_or(spec);
    let end = bare
        .find(['=', '<', '>', '!', '~', ' ', '[', ';'])
        .unwrap_or(bare.len());
    bare[..end].trim()
}

#[derive(serde::Deserialize)]
struct Environment {
    #[serde(default)]
    dependencies: Vec<Requirement>,
}

/// One entry of an `environment.yml`: a conda spec, or the list under `pip:`.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum Requirement {
    Conda(String),
    Nested(HashMap<String, Vec<String>>),
}

/// The packages the `environment.yml` `content` declares, those under `pip:` too, by their
/// [normalized](normalize_name) names.
///
/// They split the lock into direct and transitive packages, which the lock itself does not.
///
/// # Errors
///
/// Returns [`CoreError::Parse`] when `content` is not an environment file.
pub(crate) fn declared_names(content: &str) -> Result<HashSet<String>> {
    let environment: Environment = serde_saphyr::from_str(content)
        .map_err(|err| CoreError::Parse(format!("environment.yml: {err}")))?;
    Ok(environment
        .dependencies
        .into_iter()
        .flat_map(|requirement| match requirement {
            Requirement::Conda(spec) => vec![spec],
            Requirement::Nested(lists) => lists.into_values().flatten().collect(),
        })
        .map(|spec| normalize_name(spec_name(&spec)))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use indoc::indoc;

    /// The lock as conda-lock writes it, its entries at the start of the line.
    ///
    /// Each platform's build of one version is a file of one package, a version another conda
    /// package requires exactly is capped, and only conda-forge and PyPI files have a registry.
    #[test]
    fn a_lock_conda_lock_wrote_is_read() -> Result<()> {
        let lock = indoc! {"
            version: 1
            metadata:
              channels:
              - url: conda-forge
                used_env_vars: []
              platforms:
              - linux-64
              - osx-64
            package:
            - name: libcurl
              version: 8.9.1
              manager: conda
              platform: linux-64
              dependencies:
                libzlib: '>=1.3.1,<2.0a0'
              url: https://conda.anaconda.org/conda-forge/linux-64/libcurl-8.9.1-hdb1bdb2_0.conda
              hash:
                md5: 7da1d242ca3591e174a3c7d82230d3c0
              category: main
              optional: false
            - name: curl
              version: 8.9.1
              manager: conda
              platform: linux-64
              dependencies:
                libcurl: 8.9.1 hdb1bdb2_0
              url: https://mirror.example/conda-forge/linux-64/curl-8.9.1-h18eb788_0.conda
              hash:
                md5: 2e7dedf73dfbfcee662e2a0f6175e4bb
            - name: libcurl
              version: 8.9.1
              manager: conda
              platform: osx-64
              dependencies: {}
              url: https://conda.anaconda.org/conda-forge/osx-64/libcurl-8.9.1-hfcf2730_0.conda
              hash:
                md5: 6ea09f173c46d135ee6d6845fe50a9c0
            - name: tool
              version: '1.10'
              manager: conda
              platform: linux-64
              dependencies: {}
              url: https://conda.anaconda.org/bioconda/noarch/tool-1.10-0.tar.bz2
              hash:
                md5: 0123456789abcdef0123456789abcdef
            - name: requests
              version: 2.32.3
              manager: pip
              platform: linux-64
              dependencies:
                libcurl: ==1.0
              url: https://files.pythonhosted.org/packages/f9/9b/requests-2.32.3-py3-none-any.whl
              hash:
                sha256: 70761cfe03c773ceb22aa2f671b4757976145175cdfca038c02654d061d6dcc6
            - name: internal
              version: 1.0.0
              manager: pip
              platform: linux-64
              dependencies: {}
              url: https://pypi.example/internal-1.0.0-py3-none-any.whl
              hash:
                sha256: 60761cfe03c773ceb22aa2f671b4757976145175cdfca038c02654d061d6dcc6
        "};
        let packages = read(lock)?;
        let package = |name: &str| {
            packages
                .iter()
                .find(|package| package.name == name)
                .expect("locked package")
        };
        assert_eq!(packages.len(), 5);
        assert_eq!(
            *package("libcurl"),
            LockedPackage {
                name: "libcurl".into(),
                version: "8.9.1".into(),
                registry: Some(CONDA),
                files: vec![
                    ArtifactId("6ea09f173c46d135ee6d6845fe50a9c0".into()),
                    ArtifactId("7da1d242ca3591e174a3c7d82230d3c0".into()),
                ],
                capped: true,
            }
        );
        assert_eq!(package("curl").registry, Some(CONDA));
        assert!(!package("curl").capped);
        assert_eq!(package("tool").version, "1.10");
        assert_eq!(package("tool").registry, None);
        assert_eq!(package("requests").registry, Some(PYPI));
        assert_eq!(package("internal").registry, None);
        Ok(())
    }

    /// A file that is no lock is an error rather than a lock without packages.
    #[test]
    fn a_file_without_packages_is_unreadable() {
        for content in ["version: 1\n", "package: 3\n", "- name: numpy\n"] {
            std::assert_matches!(read(content), Err(CoreError::LockUnreadable(_)));
        }
    }

    #[test]
    fn normalize_name_folds_case_and_separators() {
        assert_eq!(normalize_name("Flask"), "flask");
        assert_eq!(normalize_name("scikit_learn"), "scikit-learn");
        assert_eq!(normalize_name("ruamel.yaml"), "ruamel-yaml");
        assert_eq!(normalize_name("PyYAML"), "pyyaml");
        // Runs of separators collapse to a single dash (PEP 503).
        assert_eq!(normalize_name("foo__bar"), "foo-bar");
    }

    /// The declared names are normalized as the lock's are, whatever the indentation, and neither
    /// the `pip:` marker nor a channel is a package.
    #[test]
    fn declared_names_are_collected_and_normalized() -> Result<()> {
        let names = declared_names(indoc! {"
            name: myenv
            channels:
            - conda-forge
            dependencies:
            - python=3.9
            - conda-forge::numpy>=1.20
            - 'pandas'
            - pip
            - pip:
              - Flask==2.0
              - scikit_learn>=1.0
        "})?;
        let expected = ["python", "numpy", "pandas", "pip", "flask", "scikit-learn"];
        assert_eq!(names, expected.map(String::from).into());
        Ok(())
    }

    #[test]
    fn exact_match_spec_and_version_recognise_only_exact_pins() {
        assert_eq!(
            exact_match_spec("libprotobuf 6.31.1"),
            Some(ExactMatchSpec {
                name: "libprotobuf",
                version: "6.31.1"
            })
        );
        assert_eq!(
            exact_match_spec("ld_impl 2.44 h1423503_1"),
            Some(ExactMatchSpec {
                name: "ld_impl",
                version: "2.44"
            })
        );
        assert_eq!(exact_match_spec("python >=3.9"), None);
        assert_eq!(exact_match_spec("numpy 1.21.*"), None);
        assert_eq!(exact_match_spec("solo-name"), None); // unconstrained
        assert_eq!(exact_version("==6.31.1"), Some("6.31.1"));
        assert_eq!(exact_version("6.31.1"), Some("6.31.1"));
        assert_eq!(exact_version(">=2.44,<2.45"), None);
        assert_eq!(exact_version("3.12.*"), None);
        assert_eq!(exact_version("!=2.0"), None); // relational not-equal, caught by the `=`
        // A conda/PEP 440 epoch version is exact — the `!` separator must be accepted.
        assert_eq!(exact_version("1!2.0.3"), Some("1!2.0.3"));
        assert_eq!(
            exact_match_spec("openssl 1!1.1.1"),
            Some(ExactMatchSpec {
                name: "openssl",
                version: "1!1.1.1"
            })
        );
        // A PEP 508 marker token must not be mistaken for a version (a pypi-style list entry).
        assert_eq!(
            exact_match_spec(r#"tomli ; python_full_version < "3.11""#),
            None
        );
    }
}
