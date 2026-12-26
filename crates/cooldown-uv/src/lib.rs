//! The Python/uv tool adapter: it reads the `uv.lock` graph and per-file upload times itself
//! (falling back to `PyPI` / PEP 700), computes verdicts in the core, and drives `uv` only to
//! re-resolve/apply a chosen window. `[tool.uv]` `exclude-newer`/`exclude-newer-package` is read as
//! a native config layer.

pub mod ambient;
mod artifact;
mod build_requires;
mod ceiling;
mod constraints;
pub mod cutoff;
pub mod lock;
mod manifest;
mod moves;
mod native;
pub mod pypi;
pub mod requirement;
pub mod tool;
pub mod uvcmd;
pub mod version;

pub use artifact::published_at_for_artifacts;
pub use pypi::PyPi;
pub use tool::{PREVIEW_PRUNED_DIRS, UV_ID, UvTool};
