use camino::Utf8Path;

std::cfg_select! {
    target_os = "macos" => {
        mod macos;
        use macos::same_or_beneath;
    }
    _ => {
        fn same_or_beneath(_root: &Utf8Path, _path: &Utf8Path) -> bool {
            false
        }
    }
}

/// Whether `path` lies in `root`, or its placement cannot be established.
/// Both paths have had their existing ancestors resolved through symlinks.
pub(super) fn contains(root: &Utf8Path, path: &Utf8Path) -> bool {
    path.starts_with(root) || same_or_beneath(root, path)
}
