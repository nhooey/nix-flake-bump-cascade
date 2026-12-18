use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use nix_flake_bump_cascade::cli::{self, CliOutput};

pub fn run_cli(
    args: &[&str],
    cwd: &Path,
    home: &Path,
    env: &BTreeMap<String, String>,
) -> CliOutput {
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push("nix-flake-bump-cascade".to_owned());
    argv.extend(args.iter().map(|arg| (*arg).to_owned()));
    cli::run_with_context(&argv, &cwd.to_string_lossy(), &home.to_string_lossy(), env)
}

pub fn write_text(path: &Path, content: &str) {
    assert!(
        fs::write(path, content).is_ok(),
        "failed to write {}",
        path.display()
    );
}
