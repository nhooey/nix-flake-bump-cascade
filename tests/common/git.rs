use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;

pub const CONSUMER_FLAKE_LOCK: &str = include_str!("../fixtures/auth/consumer-flake.lock");
pub const AUTH_SNAPSHOT_JSON: &str = include_str!("../fixtures/auth/snapshot.json");

pub fn run_git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .status();
    assert!(
        status.is_ok_and(|s| s.success()),
        "git {args:?} failed in {}",
        dir.display()
    );
}

pub fn init_origin_and_checkout(bare: &Path, checkout: &Path, lock_json: &str) {
    assert!(fs::create_dir_all(bare).is_ok());
    assert!(fs::create_dir_all(checkout).is_ok());
    run_git(bare, &["init", "--bare", "-b", "main"]);
    run_git(checkout, &["init", "-b", "main"]);
    run_git(checkout, &["config", "user.name", "Test"]);
    run_git(checkout, &["config", "user.email", "test@example.com"]);
    run_git(
        checkout,
        &["remote", "add", "origin", &bare.to_string_lossy()],
    );
    assert!(fs::write(checkout.join("flake.lock"), lock_json).is_ok());
    run_git(checkout, &["add", "flake.lock"]);
    run_git(checkout, &["commit", "-m", "Initial flake.lock"]);
    run_git(checkout, &["push", "-u", "origin", "main"]);
}

pub fn insert_git_identity(env: &mut BTreeMap<String, String>) {
    env.insert("GIT_AUTHOR_NAME".to_owned(), "Test".to_owned());
    env.insert("GIT_AUTHOR_EMAIL".to_owned(), "test@example.com".to_owned());
    env.insert("GIT_COMMITTER_NAME".to_owned(), "Test".to_owned());
    env.insert(
        "GIT_COMMITTER_EMAIL".to_owned(),
        "test@example.com".to_owned(),
    );
}
