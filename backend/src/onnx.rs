//! Shared ONNX Runtime environment + session construction.

use std::path::Path;
use std::sync::OnceLock;

use anyhow::{anyhow, Context, Result};
use ort::environment::Environment;
use ort::session::Session;

fn environment() -> Result<&'static Environment> {
    static ENV: OnceLock<std::result::Result<Environment, String>> = OnceLock::new();
    ENV.get_or_init(|| ort::init().with_name("memo").build().map_err(|e| e.to_string()))
        .as_ref()
        .map_err(|e| anyhow!("ONNX Runtime init failed: {e}"))
}

/// Single-threaded CPU session (inference runs on small inputs; keeps CPU usage low while recording).
pub fn load_session(path: &Path) -> Result<Session> {
    if !path.exists() {
        anyhow::bail!("model file not found: {}", path.display());
    }
    let builder = Session::builder(environment()?)?;
    let mut builder = builder.with_intra_threads(1).map_err(ort::Error::<()>::from)?;
    builder.commit_from_file(path).with_context(|| format!("load {}", path.display()))
}
