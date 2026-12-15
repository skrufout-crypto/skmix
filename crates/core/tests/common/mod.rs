use std::path::{Path, PathBuf};

pub fn artifact_path(name: &str) -> PathBuf {
    let mut dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../artifacts");
    if cfg!(debug_assertions) {
        dir.push("debug");
    }
    std::fs::create_dir_all(&dir).expect("create test artifacts directory");
    dir.join(name)
}

/// Nearest-rank quantiles, with no interpolation or outlier filtering.
pub fn quantiles_ns(samples: &[u64]) -> [u64; 5] {
    assert_ne!(samples, [], "no measured clock deadlines");
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let rank = |percent: usize| sorted[(sorted.len() * percent).div_ceil(100) - 1];
    [sorted[0], rank(50), rank(95), rank(99), rank(100)]
}
