use std::fs;
use std::path::Path;

use serde_json::Value;

pub fn write_json(path: &Path, value: &Value) {
    assert!(
        fs::write(
            path,
            serde_json::to_string_pretty(value).unwrap_or_default()
        )
        .is_ok(),
        "failed to write JSON {}",
        path.display()
    );
}
