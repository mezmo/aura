//! Runs `buf lint` over the contract with the rules `buf.yaml` selects.

use std::io::ErrorKind;
use std::path::Path;
use std::process::Command;

use crate::tree;

/// Runs `$BUF`, or `buf` from `PATH`. The test is skipped only when `BUF` is
/// unset and no `buf` is on `PATH`.
#[test]
fn buf_lint_passes() {
    let (program, required) = match std::env::var_os("BUF") {
        Some(program) => (program, true),
        None => ("buf".into(), false),
    };
    let output = Command::new(&program)
        .arg("lint")
        .current_dir(tree::ROOT)
        .env(
            "BUF_CACHE_DIR",
            Path::new(env!("CARGO_TARGET_TMPDIR")).join("buf"),
        )
        .output();
    let output = match output {
        Err(error) if error.kind() == ErrorKind::NotFound && !required => {
            eprintln!("skipping buf lint: no `buf` on PATH and BUF is unset");
            return;
        }
        output => {
            output.unwrap_or_else(|error| panic!("{} runs: {error}", Path::new(&program).display()))
        }
    };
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
