use anyhow::Result;
use serde::Serialize;
use std::path::Path;

/// Write authentication/session material with owner-only (`0o600`) permissions on POSIX.
pub fn write_private_text_file(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(content.as_bytes())?;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }

    #[cfg(not(unix))]
    {
        std::fs::write(path, content)?;
    }

    Ok(())
}

pub fn write_private_json_file<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let json = serde_json::to_string_pretty(value)?;
    write_private_text_file(path, &json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn writes_private_text_file_with_0600_mode() {
        let root = std::env::temp_dir().join(format!("zalo-private-file-{}", std::process::id()));
        let target = root.join("nested").join("secret.txt");
        write_private_text_file(&target, "secret").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "secret");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn writes_readable_pretty_json() {
        let root = std::env::temp_dir().join(format!("zalo-private-json-{}", std::process::id()));
        let target = root.join("session.json");
        write_private_json_file(&target, &json!({ "token": "x", "nested": { "ok": true } }))
            .unwrap();
        let raw = std::fs::read_to_string(&target).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed, json!({ "token": "x", "nested": { "ok": true } }));
        let _ = std::fs::remove_dir_all(&root);
    }
}
