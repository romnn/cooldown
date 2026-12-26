//! Ambient pip configuration that can route installation away from PyPI — the surfaces a bare
//! requirements parse cannot see: `-r`/`-c` include chains, `PIP_*` routing environment
//! variables, and pip configuration files in every location pip consults.
//!
//! A requirements pin's PyPI origin is only provable when all of these are visibly clean, since
//! pip defines index options as install-wide: one `--index-url` in an included file reroutes
//! every pin. A surface that cannot be read counts as routing, never as clean — and none of
//! this can *grant* an identity, only withhold one the requirements file would otherwise claim.

use crate::requirements;
use camino::{Utf8Path, Utf8PathBuf};
use cooldown_core::trace::{EvidenceInput, InputRole};
use cooldown_uv::pypi::is_pypi_index;
use std::ffi::OsString;
use std::path::PathBuf;

/// Environment variables that reroute pip's installation.
/// Any of them being set is a veto, except for a `PIP_INDEX_URL` that names PyPI itself.
/// `PIP_REQUIREMENT` and `PIP_CONSTRAINT` are the environment spellings of `-r`/`-c`: they
/// splice another requirements file into every pip invocation (including cooldown's own install
/// verification), and that file can carry install-wide index options — so their mere presence
/// is routing, without following the file they name.
pub(crate) const ENV_ROUTING_VARS: [&str; 6] = [
    "PIP_INDEX_URL",
    "PIP_EXTRA_INDEX_URL",
    "PIP_NO_INDEX",
    "PIP_FIND_LINKS",
    "PIP_REQUIREMENT",
    "PIP_CONSTRAINT",
];

/// Whether anything ambient routes this requirements project away from PyPI: a directive in the
/// requirements tree (includes followed), a `PIP_*` routing variable, an index option in any
/// pip configuration file, or uv's own index settings, since `uv pip` installs the file as well.
pub(crate) fn reroutes(lockfile: &Utf8Path) -> bool {
    requirements_tree_routes_custom(lockfile)
        || env_routes(&|key| std::env::var_os(key))
        || config_files(&|key| std::env::var_os(key))
            .iter()
            .any(|path| config_file_routes(path))
        || cooldown_uv::ambient::reroutes(lockfile.parent().unwrap_or(Utf8Path::new(".")))
}

/// pip's configuration files, and every requirements file it reads for `lockfile`.
pub(crate) fn evidence_inputs(lockfile: &Utf8Path) -> Vec<EvidenceInput> {
    let mut starts = vec![lockfile.to_owned()];
    let mut inputs = config_files(&|key| std::env::var_os(key))
        .into_iter()
        .filter_map(|path| Utf8PathBuf::from_path_buf(path).ok())
        .map(|path| EvidenceInput {
            path,
            role: InputRole::Configuration,
        })
        .collect::<Vec<_>>();
    for name in ["PIP_REQUIREMENT", "PIP_CONSTRAINT"] {
        if let Some(value) = std::env::var_os(name) {
            starts.extend(
                value
                    .to_string_lossy()
                    .split_whitespace()
                    .map(|value| lockfile.parent().unwrap_or(Utf8Path::new(".")).join(value)),
            );
        }
    }
    inputs.extend(
        requirements::tree(starts)
            .into_iter()
            .map(|file| EvidenceInput {
                path: file.path,
                role: InputRole::Manifest,
            }),
    );
    inputs
}

fn env_routes(get: &dyn Fn(&str) -> Option<OsString>) -> bool {
    ENV_ROUTING_VARS.iter().any(|&key| {
        get(key).is_some_and(|value| {
            key != "PIP_INDEX_URL" || !value.to_str().is_some_and(is_pypi_index)
        })
    })
}

/// Whether the requirements file at `path` — or any file it includes via `-r`/`-c`,
/// transitively — declares a custom index/location directive. An unreadable file (including a
/// missing include) counts as declaring one.
pub(crate) fn requirements_tree_routes_custom(path: &Utf8Path) -> bool {
    requirements::tree([path.to_owned()])
        .iter()
        .any(|file| match &file.content {
            Ok(content) => content.lines().any(|line| {
                crate::lock::line_routes_custom(line.split('#').next().unwrap_or("").trim())
            }),
            Err(_) => true,
        })
}

/// Whether the poetry manifest declares any `[[tool.poetry.source]]`: poetry then resolves
/// (some of) the graph from explicit sources, and whether the lock's per-package source records
/// cover a replaced *default* source is poetry-version-dependent — so every pin's origin claim
/// is withdrawn. An unreadable or unparsable manifest withdraws them too.
pub(crate) fn poetry_declares_sources(manifest: &Utf8Path) -> bool {
    let content = match std::fs::read_to_string(manifest) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    toml::from_str::<toml::Table>(&content).map_or(true, |manifest| declares_sources(&manifest))
}

/// [`poetry_declares_sources`] for a parsed `manifest`.
pub(crate) fn declares_sources(manifest: &toml::Table) -> bool {
    manifest
        .get("tool")
        .and_then(|tool| tool.get("poetry"))
        .is_some_and(|poetry| poetry.get("source").is_some())
}

fn config_file_routes(path: &std::path::Path) -> bool {
    match std::fs::read_to_string(path) {
        Ok(content) => config_declares_index(&content),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

/// Whether one pip ini document sets an index option. Keys are matched in dash and underscore
/// spelling under any section: pip scopes them per command (`[global]`, `[install]`), and a
/// per-section parse would only re-derive "it routes somewhere". Both `key = value` and
/// `key: value` assignments count — pip reads its files with `RawConfigParser`, which accepts
/// either delimiter.
fn config_declares_index(content: &str) -> bool {
    content.lines().any(|raw| {
        let line = raw.trim();
        if line.starts_with(['#', ';', '[']) {
            return false;
        }
        let Some((key, value)) = line.split_once(['=', ':']) else {
            return false;
        };
        match key.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "index_url" => !is_pypi_index(value.trim()),
            "extra_index_url" | "no_index" | "find_links" => true,
            _ => false,
        }
    })
}

/// Whether one `pip config list` output — the merged *effective* configuration of the selected
/// pip executable, environment included (its `:env:` entries) — is visibly free of routing
/// options. This is the confirmation authority the static file walk below cannot be: pip's
/// site configuration lives at the interpreter's `sys.prefix`, which shims (mise, pyenv) place
/// beyond any enumerable location, so only pip itself can say what its future invocation
/// reads. Each line is `section.key=<value repr>`; a routing key anywhere — an index option,
/// or a spliced `requirement`/`constraint` file — or a line that does not parse makes the
/// output unclean, since unseen or unrecognized routing must not pass as none.
pub(crate) fn effective_config_is_clean(output: &str) -> bool {
    output.lines().all(|raw| {
        let line = raw.trim();
        if line.is_empty() {
            return true;
        }
        let Some((qualified, value)) = line.split_once('=') else {
            return false;
        };
        let Some((_, key)) = qualified.rsplit_once('.') else {
            return false;
        };
        match key.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "index_url" => is_pypi_index(value.trim().trim_matches(['\'', '"'])),
            "extra_index_url" | "no_index" | "find_links" | "requirement" | "constraint" => false,
            _ => true,
        }
    })
}

/// The locations pip's precedence documentation names for configuration files:
/// `PIP_CONFIG_FILE`, the virtualenv's site file, the user files, and the global files. This
/// walk is an early, spawn-free veto only, never the proof: it cannot locate the site config
/// of an arbitrary interpreter prefix behind a shim (mise, pyenv), which is why a
/// claim is confirmed against pip's own `config list` ([`effective_config_is_clean`]).
/// Checking a location the running platform would skip only risks an extra decline.
fn config_files(get: &dyn Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    let ini = if cfg!(windows) { "pip.ini" } else { "pip.conf" };
    let mut files = Vec::new();
    if let Some(explicit) = get("PIP_CONFIG_FILE") {
        files.push(PathBuf::from(explicit));
    }
    if let Some(venv) = get("VIRTUAL_ENV") {
        files.push(PathBuf::from(venv).join(ini));
    }
    // pip's "site" config lives at `sys.prefix`; in a conda environment that is the env prefix
    // even though `VIRTUAL_ENV` is unset.
    if let Some(conda) = get("CONDA_PREFIX") {
        files.push(PathBuf::from(conda).join(ini));
    }
    if let Some(xdg) = get("XDG_CONFIG_HOME") {
        files.push(PathBuf::from(xdg).join("pip").join(ini));
    }
    if cfg!(windows)
        && let Some(appdata) = get("APPDATA")
    {
        files.push(PathBuf::from(appdata).join("pip").join(ini));
    }
    if let Some(home) = get("HOME").or_else(|| get("USERPROFILE")) {
        let home = PathBuf::from(home);
        files.push(home.join(".config").join("pip").join(ini));
        files.push(home.join(".pip").join(ini)); // legacy location
        if cfg!(target_os = "macos") {
            files.push(
                home.join("Library")
                    .join("Application Support")
                    .join("pip")
                    .join(ini),
            );
        }
        if cfg!(windows) {
            files.push(home.join("pip").join(ini)); // legacy location
        }
    }
    if cfg!(unix) {
        files.push(PathBuf::from("/etc/pip.conf"));
        let dirs = get("XDG_CONFIG_DIRS")
            .and_then(|value| value.into_string().ok())
            .unwrap_or_else(|| "/etc/xdg".to_string());
        files.extend(
            dirs.split(':')
                .filter(|dir| !dir.is_empty())
                .map(|dir| PathBuf::from(dir).join("pip").join("pip.conf")),
        );
    }
    if cfg!(target_os = "macos") {
        files.push(PathBuf::from("/Library/Application Support/pip/pip.conf"));
    }
    if cfg!(windows)
        && let Some(programdata) = get("PROGRAMDATA")
    {
        files.push(PathBuf::from(programdata).join("pip").join(ini));
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lock::Include;
    use indoc::indoc;

    fn tmp_root() -> (tempfile::TempDir, Utf8PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8");
        (dir, root)
    }

    #[test]
    fn a_clean_include_chain_stays_provable() {
        let (_guard, root) = tmp_root();
        std::fs::write(
            root.join("requirements.txt"),
            indoc! {"
                Django==5.0.0
                -r extra.txt
            "},
        )
        .expect("write");
        std::fs::write(root.join("extra.txt"), "ms==1.0.0  # comment\n").expect("write");
        assert!(!requirements_tree_routes_custom(
            &root.join("requirements.txt")
        ));
    }

    /// pip defines index options as install-wide, so a directive buried in an included file
    /// reroutes every pin of the tree — and an include that cannot be read must count the same.
    #[test]
    fn an_included_directive_or_missing_include_routes_the_whole_tree() {
        let (_guard, root) = tmp_root();
        std::fs::write(
            root.join("requirements.txt"),
            indoc! {"
                Django==5.0.0
                -r extra.txt
            "},
        )
        .expect("write");
        std::fs::write(
            root.join("extra.txt"),
            "--index-url https://pypi.corp.example/simple\n",
        )
        .expect("write");
        assert!(requirements_tree_routes_custom(
            &root.join("requirements.txt")
        ));

        std::fs::write(
            root.join("requirements.txt"),
            indoc! {"
                Django==5.0.0
                --requirement=absent.txt
            "},
        )
        .expect("write");
        assert!(
            requirements_tree_routes_custom(&root.join("requirements.txt")),
            "unseen content must not pass as clean"
        );
    }

    /// Naming the default index routes nothing elsewhere, in any of the places pip reads it from.
    #[test]
    fn an_index_option_that_names_pypi_is_no_rerouting() {
        let pypi = "https://pypi.org/simple";
        let corp = "https://pypi.corp.example/simple";
        for (url, routes) in [(pypi, false), (corp, true)] {
            for line in [format!("-i {url}"), format!("--index-url={url}/")] {
                assert_eq!(crate::lock::line_routes_custom(&line), routes, "{line}");
            }
            assert_eq!(
                env_routes(&|key| (key == "PIP_INDEX_URL").then(|| url.into())),
                routes
            );
            assert_eq!(config_declares_index(&format!("index-url = {url}")), routes);
            assert_eq!(
                effective_config_is_clean(&format!("global.index-url='{url}'")),
                !routes
            );
        }
        // pip takes several options on one line, a value attached to a short one, and a long one
        // cut short
        for line in [
            format!("-i {pypi} --extra-index-url {corp}"),
            format!("--trusted-host pypi.corp.example --index-url {corp}"),
            format!("--pre -i{corp}"),
            format!("--index {corp}"),
        ] {
            assert!(crate::lock::line_routes_custom(&line), "{line}");
        }
        assert!(!crate::lock::line_routes_custom(&format!("--pre -i{pypi}")));
        assert!(!crate::lock::line_routes_custom(
            "idna==3.7 --hash=sha256:0"
        ));
        assert_eq!(
            crate::lock::line_includes("--pre -r base.txt -climits.txt --constraint=all.txt"),
            [
                Include::Requirements("base.txt"),
                Include::Constraints("limits.txt"),
                Include::Constraints("all.txt"),
            ]
        );
        assert!(env_routes(
            &|key| (key == "PIP_EXTRA_INDEX_URL").then(|| pypi.into())
        ));
    }

    #[test]
    fn an_include_cycle_terminates_clean() {
        let (_guard, root) = tmp_root();
        std::fs::write(
            root.join("a.txt"),
            indoc! {"
            -r b.txt
            Django==5.0.0
        "},
        )
        .expect("write");
        std::fs::write(root.join("b.txt"), "-r ./a.txt\n").expect("write");
        assert!(!requirements_tree_routes_custom(&root.join("a.txt")));
    }

    #[test]
    fn no_index_alone_routes_custom() {
        let (_guard, root) = tmp_root();
        std::fs::write(
            root.join("requirements.txt"),
            indoc! {"
            --no-index
            Django==5.0.0
        "},
        )
        .expect("write");
        assert!(requirements_tree_routes_custom(
            &root.join("requirements.txt")
        ));
    }

    /// The confirmation authority: pip's own `config list` merges every file the selected
    /// interpreter reads plus the environment; a routing key anywhere — or a line the parser
    /// cannot read — is unclean, while non-routing settings pass.
    #[test]
    fn effective_config_output_is_the_confirmation_authority() {
        assert!(effective_config_is_clean(""));
        assert!(effective_config_is_clean(indoc! {"
                global.timeout='60'
                install.progress-bar='off'
            "}));
        assert!(!effective_config_is_clean(
            "global.index-url='https://pypi.corp.example/simple'\n"
        ));
        assert!(!effective_config_is_clean(
            ":env:.index-url='https://pypi.corp.example/simple'\n"
        ));
        assert!(!effective_config_is_clean("install.no-index='true'\n"));
        assert!(!effective_config_is_clean(
            ":env:.requirement='/tmp/corporate-routing.txt'\n"
        ));
        assert!(
            !effective_config_is_clean("garbage output\n"),
            "unparsable output must not pass as clean"
        );
    }

    /// `PIP_REQUIREMENT`/`PIP_CONSTRAINT` splice an unseen file into every install, so they
    /// veto exactly like the index variables — presence alone, contents never inspected.
    #[test]
    fn requirement_and_constraint_env_vars_route() {
        let only = |name: &'static str| {
            move |key: &str| (key == name).then(|| OsString::from("/tmp/corporate-routing.txt"))
        };
        assert!(env_routes(&only("PIP_REQUIREMENT")));
        assert!(env_routes(&only("PIP_CONSTRAINT")));
        assert!(env_routes(&only("PIP_INDEX_URL")));
        assert!(!env_routes(&|_| None));
        assert!(!env_routes(&only("PIP_TIMEOUT")));
    }

    #[test]
    fn config_index_keys_route_in_both_spellings() {
        assert!(config_declares_index(indoc! {"
                [global]
                index-url = https://pypi.corp.example/simple
            "}));
        assert!(config_declares_index(indoc! {"
            [install]
            no_index = true
        "}));
        assert!(config_declares_index("find-links = /wheels\n"));
        assert!(
            config_declares_index(indoc! {"
                [global]
                index-url: https://pypi.corp.example/simple
            "}),
            "RawConfigParser accepts colon assignments too"
        );
        assert!(!config_declares_index(indoc! {"
                [global]
                timeout = 60
                ; index-url comment
                # find-links comment
            "}));
    }

    #[test]
    fn a_poetry_manifest_with_sources_withdraws_origin_claims() {
        let (_guard, root) = tmp_root();
        let manifest = root.join("pyproject.toml");
        std::fs::write(
            &manifest,
            indoc! {r#"
                [tool.poetry]
                name = "demo"

                [[tool.poetry.source]]
                name = "corp"
                url = "https://pypi.corp.example/simple"
                priority = "primary"
            "#},
        )
        .expect("write");
        assert!(poetry_declares_sources(&manifest));

        std::fs::write(
            &manifest,
            indoc! {r#"
            [tool.poetry]
            name = "demo"
        "#},
        )
        .expect("write");
        assert!(!poetry_declares_sources(&manifest));

        assert!(
            !poetry_declares_sources(&root.join("absent.toml")),
            "no manifest, no declared sources"
        );
    }
}
