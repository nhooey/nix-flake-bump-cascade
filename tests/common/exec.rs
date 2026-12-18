use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

pub fn write_executable(path: &Path, content: &str) {
    assert!(
        fs::write(path, content).is_ok(),
        "failed to write executable {}",
        path.display()
    );
    let perms = fs::Permissions::from_mode(0o755);
    assert!(
        fs::set_permissions(path, perms).is_ok(),
        "failed to chmod executable {}",
        path.display()
    );
}

pub fn prepend_path(bin_dir: &Path) -> String {
    format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned())
    )
}
