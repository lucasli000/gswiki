#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use thiserror::Error;

#[derive(Debug, Error)]
pub enum SceneError {
    #[error("invalid scene data: {0}")]
    InvalidData(String),
    #[error("scene JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

pub mod asset;
pub mod model;
pub mod reference;

pub use asset::*;
pub use model::*;
pub use reference::*;
