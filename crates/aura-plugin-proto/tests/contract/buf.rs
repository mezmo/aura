//! Runs `buf lint` over the contract with the rules `buf.yaml` selects.

use std::path::Path;
use std::process::Command;

use crate::tree;

#[test]
fn buf_lint_passes() {
    let output = Command::new(buf_tools::buf_bin_path())
        .arg("lint")
        .current_dir(tree::ROOT)
        .env(
            "BUF_CACHE_DIR",
            Path::new(env!("CARGO_TARGET_TMPDIR")).join("buf"),
        )
        .output()
        .expect("buf runs");
    let report = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.status.success() && report.trim().is_empty(),
        "the contract breaks buf's STANDARD lint:\n{report}"
    );
}
