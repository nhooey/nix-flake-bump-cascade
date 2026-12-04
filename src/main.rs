#![forbid(unsafe_code)]

fn main() {
    std::process::exit(nix_flake_bump_cascade::cli::run());
}
