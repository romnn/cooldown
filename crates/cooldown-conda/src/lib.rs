//! The conda and pixi tool adapters. Both lockfiles pin a mix of conda-channel and PyPI packages.
//! Each adapter asks anaconda.org about the first kind and compares it by conda's version order.
//! For the second it uses the PyPI client and the PEP 440 version model of `cooldown_uv`.

mod lock;
mod pixi;
pub mod registry;
mod tool;
mod version;

pub use pixi::PixiTool;
pub use registry::{CONDA, Conda};
pub use tool::CondaTool;
