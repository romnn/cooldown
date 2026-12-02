use camino::Utf8Path;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt as _;

/// APFS firmlinks can expose a directory under two spellings after canonicalization.
pub(super) fn same_or_beneath(root: &Utf8Path, path: &Utf8Path) -> bool {
    let root = match std::fs::metadata(root) {
        Ok(metadata) => (metadata.dev(), metadata.ino()),
        Err(error) => return error.kind() != ErrorKind::NotFound,
    };
    for ancestor in path.ancestors() {
        match std::fs::metadata(ancestor) {
            Ok(metadata) if (metadata.dev(), metadata.ino()) == root => return true,
            Err(error) if error.kind() != ErrorKind::NotFound => return true,
            _ => {}
        }
    }
    false
}

#[test]
fn a_firmlink_spelling_still_lies_under_the_same_directory() -> std::io::Result<()> {
    let directory = tempfile::tempdir()?;
    let root = dunce::canonicalize(directory.path())?;
    let alias = std::path::Path::new("/System/Volumes/Data")
        .join(root.strip_prefix("/").map_err(std::io::Error::other)?);
    let (Some(root), Some(alias)) = (Utf8Path::from_path(&root), Utf8Path::from_path(&alias))
    else {
        return Err(std::io::Error::other("temporary path is not UTF-8"));
    };
    if alias.is_dir() {
        assert!(super::contains(root, &alias.join("scratch")));
        assert!(super::contains(alias, &root.join("scratch")));
    }
    Ok(())
}
