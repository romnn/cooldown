use super::{Digester, Record, changed, create_parent, filesystem, read_optional, symlink};
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_core::{CoreError, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;

/// Files the resolver copy omits that may participate in Yarn's workspace discovery.
#[derive(Debug, Default)]
pub(in crate::yarn) struct WorkspaceProbe {
    manifests: BTreeMap<Utf8PathBuf, Manifest>,
    links: BTreeMap<Utf8PathBuf, Link>,
    resolver_links: BTreeMap<Utf8PathBuf, Utf8PathBuf>,
}

#[derive(Debug)]
struct Manifest {
    source: Utf8PathBuf,
    bytes: Option<Vec<u8>>,
}

#[derive(Debug)]
struct Link {
    source: Utf8PathBuf,
    canonical: Utf8PathBuf,
    in_copy: Utf8PathBuf,
}

impl WorkspaceProbe {
    pub(super) fn manifest(
        &mut self,
        location: Utf8PathBuf,
        source: Utf8PathBuf,
        bytes: Option<Vec<u8>>,
    ) {
        self.manifests.insert(location, Manifest { source, bytes });
    }

    pub(super) fn link(
        &mut self,
        location: Utf8PathBuf,
        source: Utf8PathBuf,
        canonical: Utf8PathBuf,
        in_copy: Utf8PathBuf,
    ) {
        self.links.insert(
            location,
            Link {
                source,
                canonical,
                in_copy,
            },
        );
    }

    pub(in crate::yarn::verify) fn is_empty(&self) -> bool {
        self.manifests.is_empty() && self.links.is_empty()
    }

    pub(super) fn manifest_sources(&self) -> impl Iterator<Item = Utf8PathBuf> + '_ {
        self.manifests
            .values()
            .map(|manifest| manifest.source.clone())
    }

    pub(super) fn require_directory_link(&mut self, location: Utf8PathBuf, target: Utf8PathBuf) {
        self.resolver_links.insert(location, target);
    }

    pub(super) fn requires_directory_links(&self) -> bool {
        !self.links.is_empty() || !self.resolver_links.is_empty()
    }

    /// A link's target can be a directory the manifest-only walk would leave empty.
    pub(super) fn resolver_link_targets(&self) -> impl Iterator<Item = &Utf8Path> {
        self.resolver_links.values().map(Utf8PathBuf::as_path)
    }

    /// A link can resolve lexically in the plan even when a directory along its path is absent.
    pub(super) fn broken_resolver_link(&self, root: &Utf8Path) -> Option<&Utf8Path> {
        self.resolver_links.iter().find_map(|(location, target)| {
            let actual = dunce::canonicalize(root.join(location));
            (actual.ok().as_deref() != Some(root.join(target).as_std_path()))
                .then_some(location.as_path())
        })
    }

    /// Records changes that would alter the discovery probe, even to files the resolver omits.
    pub(super) fn record(&self, root: &Utf8Path, digest: &mut Digester) -> Result<Option<String>> {
        for (location, target) in &self.resolver_links {
            let source = root.join(location);
            if dunce::canonicalize(&source).ok().as_deref() != Some(root.join(target).as_std_path())
            {
                return Ok(Some(changed(root, &source)));
            }
            digest.record(Record::Link, &source, target.as_str().as_bytes());
        }
        for manifest in self.manifests.values() {
            let unchanged = match &manifest.bytes {
                Some(bytes) => read_optional(&manifest.source)?.as_ref() == Some(bytes),
                None => manifest.source.is_file(),
            };
            if !unchanged {
                return Ok(Some(changed(root, &manifest.source)));
            }
            digest.record(
                Record::InPlace,
                &manifest.source,
                manifest.bytes.as_deref().unwrap_or(b"{}"),
            );
        }
        for link in self.links.values() {
            if dunce::canonicalize(&link.source).ok().as_deref()
                != Some(link.canonical.as_std_path())
            {
                return Ok(Some(changed(root, &link.source)));
            }
            digest.record(Record::Link, &link.source, link.in_copy.as_str().as_bytes());
        }
        Ok(None)
    }

    /// Adds probe inputs to a scratch copy. A collision makes the copy unprovable.
    pub(in crate::yarn::verify) fn add_to(&self, root: &Utf8Path) -> Result<()> {
        for (location, manifest) in &self.manifests {
            let destination = root.join(location);
            create_parent(&destination)?;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&destination)
                .map_err(|error| filesystem(&destination, &error))?;
            file.write_all(manifest.bytes.as_deref().unwrap_or(b"{}"))
                .map_err(|error| filesystem(&destination, &error))?;
        }
        for (location, link) in &self.links {
            let destination = root.join(location);
            create_parent(&destination)?;
            symlink(&link.in_copy, &destination, true)?;
        }
        Ok(())
    }

    /// A supplemental package.json can take precedence over a staged yarn.json at the same path.
    pub(in crate::yarn::verify) fn adds_manifest_to(
        &self,
        root: &Utf8Path,
        members: &BTreeSet<Utf8PathBuf>,
    ) -> Result<bool> {
        let members = members
            .iter()
            .map(|location| dunce::canonicalize(root.join(location)))
            .collect::<std::io::Result<BTreeSet<_>>>()?;
        for directory in self.manifests.keys().filter_map(|path| path.parent()) {
            if members.contains(&dunce::canonicalize(root.join(directory))?) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Removes inputs after Yarn showed that the original copy has the same members.
    pub(in crate::yarn::verify) fn remove_from(&self, root: &Utf8Path) -> Result<()> {
        for location in self.manifests.keys() {
            std::fs::remove_file(root.join(location))?;
        }
        for location in self.links.keys() {
            let destination = root.join(location);
            remove_directory_link(&destination)?;
        }
        Ok(())
    }
}

#[cfg(unix)]
fn remove_directory_link(path: &Utf8Path) -> Result<()> {
    std::fs::remove_file(path).map_err(CoreError::from)
}

#[cfg(windows)]
fn remove_directory_link(path: &Utf8Path) -> Result<()> {
    std::fs::remove_dir(path).map_err(CoreError::from)
}
