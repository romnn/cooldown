//! Reading `conda-lock.yml` (the conda-lock tool's output) and the `environment.yml` it is made from.
//! The conda match-spec, archive-name and package-name helpers are shared with the pixi adapter.

use crate::registry::{CHANNEL, CONDA};
use cooldown_adapter_util::{lock_yaml_options, pep503_normalize};
use cooldown_core::{ArtifactId, CoreError, Result};
use cooldown_uv::pypi::PYPI;
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// Where PyPI serves every file from, which tells a locked PyPI file from one of another index.
pub(crate) const PYPI_FILES: &str = "https://files.pythonhosted.org/";

/// The ecosystem a locked package comes from, as conda-lock names its installer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Deserialize)]
pub(crate) enum Kind {
    /// A conda package from a channel.
    #[serde(rename = "conda")]
    Conda,
    /// A PyPI distribution.
    #[serde(rename = "pip")]
    Pypi,
}

/// `name` as its ecosystem compares it: a conda name by case alone, since `foo-bar` and `foo_bar`
/// are two conda packages, and a PyPI name with its separators folded too.
pub(crate) fn normal(kind: Kind, name: &str) -> String {
    match kind {
        Kind::Conda => name.to_lowercase(),
        Kind::Pypi => pep503_normalize(name),
    }
}

/// The name and version an archive's file name spells.
pub(crate) struct CondaDep {
    /// The package name.
    pub name: String,
    /// The pinned version.
    pub version: String,
}

/// One package version a `conda-lock.yml` holds, on whichever platforms.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct LockedPackage {
    pub kind: Kind,
    /// The [`normal`] name.
    pub name: String,
    pub version: String,
    /// The registry that serves the package, or `None` for another channel or index, whose
    /// packages cooldown cannot date.
    pub registry: Option<&'static str>,
    /// The MD5 digest of each locked build, or none when the lock lacks one of them, as it does
    /// for every PyPI file.
    pub builds: Vec<ArtifactId>,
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
    manager: Kind,
    /// What the package requires, by name, each with the version and build a conda spec allows.
    #[serde(default)]
    dependencies: BTreeMap<String, String>,
    url: String,
    #[serde(default)]
    hash: RawHash,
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
            Kind::Conda => {
                let channel = self.url.rsplit('/').nth(2)?;
                (channel == CHANNEL).then_some(CONDA)
            }
            Kind::Pypi => self.url.starts_with(PYPI_FILES).then_some(PYPI),
        }
    }
}

/// Reads the `conda-lock.yml` `content`, one entry per package, version and registry.
///
/// # Errors
///
/// Returns [`CoreError::LockUnreadable`] when `content` is not a lock conda-lock wrote.
pub(crate) fn read(content: &str) -> Result<Vec<LockedPackage>> {
    let raw: RawLock = serde_saphyr::from_str_with_options(content, lock_yaml_options())
        .map_err(|err| CoreError::LockUnreadable(format!("conda-lock.yml: {err}")))?;
    let mut pins: HashSet<(String, &str)> = HashSet::new();
    let mut builds: BTreeMap<_, BTreeSet<Option<&str>>> = BTreeMap::new();
    for package in &raw.package {
        if package.manager == Kind::Conda {
            for (name, spec) in &package.dependencies {
                // The build after the version says nothing about the version.
                if let Some(version) = spec.split_whitespace().next().and_then(exact_version) {
                    pins.insert((normal(Kind::Conda, name), version));
                }
            }
        }
        let kind = package.manager;
        let name = normal(kind, &package.name);
        builds
            .entry((name, package.version.as_str(), kind, package.registry()))
            .or_default()
            .insert(package.hash.md5.as_deref());
    }
    Ok(builds
        .into_iter()
        .map(|((name, version, kind, registry), builds)| {
            let digest = |md5: Option<&str>| md5.map(|md5| ArtifactId(md5.to_owned()));
            let builds: Option<Vec<ArtifactId>> = builds.into_iter().map(digest).collect();
            let pin = (name, version);
            let capped = kind == Kind::Conda && pins.contains(&pin);
            let (name, version) = pin;
            LockedPackage {
                kind,
                name,
                version: version.to_owned(),
                registry,
                builds: builds.unwrap_or_default(),
                capped,
            }
        })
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
        });
    }
    let stem = file.strip_suffix(".tar.gz")?;
    let (name, version) = stem.rsplit_once('-')?;
    Some(CondaDep {
        name: name.to_string(),
        version: version.to_string(),
    })
}

/// The conda/PyPI package name of a manifest dependency entry, stripped of a channel prefix
/// (`conda-forge::numpy`), version constraint (`numpy>=1.20`), extras (`requests[security]`) or
/// address (`demo @ https://…`).
fn spec_name(spec: &str) -> &str {
    let bare = spec.rsplit("::").next().unwrap_or(spec).trim();
    let end = bare
        .find(|c: char| c.is_whitespace() || "=<>!~[;@".contains(c))
        .unwrap_or(bare.len());
    &bare[..end]
}

#[derive(serde::Deserialize)]
struct Environment {
    dependencies: Option<Vec<Requirement>>,
}

/// One entry of an `environment.yml`: a conda spec, or the list under `pip:`.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum Requirement {
    Conda(String),
    Pip { pip: Option<Vec<String>> },
}

/// The packages the environment file `content` declares, by kind and [`normal`] name.
///
/// They split the lock into direct and transitive packages, which the lock itself does not.
///
/// # Errors
///
/// Returns why `content` is not an environment file.
pub(crate) fn declared_names(
    content: &str,
) -> std::result::Result<HashSet<(Kind, String)>, serde_saphyr::Error> {
    let environment: Option<Environment> = serde_saphyr::from_str(content)?;
    let mut names = HashSet::new();
    for requirement in environment
        .and_then(|it| it.dependencies)
        .into_iter()
        .flatten()
    {
        let (kind, specs) = match requirement {
            Requirement::Conda(spec) => (Kind::Conda, vec![spec]),
            Requirement::Pip { pip } => (Kind::Pypi, pip.unwrap_or_default()),
        };
        // An entry under `pip:` can be an option such as `-r requirements.txt`.
        let packages = specs.iter().filter(|spec| !spec.starts_with('-'));
        names.extend(packages.map(|spec| (kind, normal(kind, spec_name(spec)))));
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use indoc::indoc;

    /// The lock as conda-lock writes it, its entries at the start of the line.
    ///
    /// Each platform's build of one version belongs to one package, a version another conda
    /// package requires exactly is capped, only conda-forge and PyPI files have a registry, and a
    /// package with a build the lock gives no digest for has none.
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
            - name: Typing_Extensions
              version: 4.12.2
              manager: pip
              platform: linux-64
              dependencies:
                libcurl: ==1.0
              url: https://files.pythonhosted.org/packages/f9/9b/typing_extensions-4.12.2-py3-none-any.whl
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
                kind: Kind::Conda,
                name: "libcurl".into(),
                version: "8.9.1".into(),
                registry: Some(CONDA),
                builds: vec![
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
        assert_eq!(package("typing-extensions").registry, Some(PYPI));
        assert_eq!(package("typing-extensions").builds, []);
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

    /// Names are normalized as their ecosystem compares them, so two conda packages that differ
    /// in a separator stay apart, and neither the `pip:` marker nor an option of pip is a package.
    #[test]
    fn declared_names_are_collected_and_normalized() -> std::result::Result<(), serde_saphyr::Error>
    {
        let names = declared_names(indoc! {"
            name: myenv
            channels:
            - conda-forge
            dependencies:
            - python=3.9
            - conda-forge::typing_extensions >=4
            - 'pandas'
            - pip:
              - Flask==2.0
              - scikit_learn>=1.0
              - demo @ https://example.com/demo.whl
              - -r requirements.txt
        "})?;
        let expected = [
            (Kind::Conda, "python"),
            (Kind::Conda, "typing_extensions"),
            (Kind::Conda, "pandas"),
            (Kind::Pypi, "flask"),
            (Kind::Pypi, "scikit-learn"),
            (Kind::Pypi, "demo"),
        ];
        let expected = expected.map(|(kind, name)| (kind, name.to_owned()));
        assert_eq!(names, expected.into());

        // A section whose entries are all commented out declares nothing.
        for content in [
            "",
            "name: demo\n",
            "dependencies:\n",
            "dependencies:\n- pip:\n",
        ] {
            assert_eq!(declared_names(content)?, HashSet::new());
        }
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
