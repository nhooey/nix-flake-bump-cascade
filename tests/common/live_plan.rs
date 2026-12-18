use std::fs;
use std::path::{Path, PathBuf};

pub fn setup_live_cli_plan(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let leaf_checkout = root.join("checkouts/leaf");
    let consumer_checkout = root.join("checkouts/consumer");
    assert!(fs::create_dir_all(&leaf_checkout).is_ok());
    assert!(fs::create_dir_all(&consumer_checkout).is_ok());

    let plan_path = root.join("plan.yaml");
    let plan_yaml = include_str!("../fixtures/forge/live-cli-plan.yaml")
        .replace("__LEAF_CHECKOUT__", &leaf_checkout.to_string_lossy())
        .replace(
            "__CONSUMER_CHECKOUT__",
            &consumer_checkout.to_string_lossy(),
        );
    assert!(fs::write(&plan_path, plan_yaml).is_ok());
    (plan_path, leaf_checkout, consumer_checkout)
}
