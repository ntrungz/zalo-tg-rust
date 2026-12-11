use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

static DIR_CACHE: LazyLock<Mutex<HashMap<String, PathBuf>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static SEQ: AtomicU64 = AtomicU64::new(0);

fn sanitize_path_segment(value: &str, fallback: &str) -> String {
    let mut cleaned = String::with_capacity(value.len().min(80));
    let mut prev_dash = false;
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-' {
            cleaned.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            cleaned.push('-');
            prev_dash = true;
        }
    }
    let trimmed = cleaned.trim_matches('-');
    let bounded: String = trimmed.chars().take(80).collect();
    if bounded.is_empty() {
        fallback.to_string()
    } else {
        bounded
    }
}

fn current_user_token() -> String {
    #[cfg(unix)]
    {
        unsafe { libc::geteuid() }.to_string()
    }
    #[cfg(not(unix))]
    {
        std::env::var("USERNAME")
            .ok()
            .map(|u| sanitize_path_segment(&u, "user"))
            .unwrap_or_else(|| "user".to_string())
    }
}

fn is_local_bot_api() -> bool {
    crate::config::get().telegram.local_server.is_some()
}

fn shared_dir_mode() -> u32 {
    if is_local_bot_api() {
        0o755
    } else {
        0o700
    }
}

fn shared_file_mode() -> u32 {
    if is_local_bot_api() {
        0o644
    } else {
        0o600
    }
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn verify_writable_directory(dir: &Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(shared_dir_mode()));
    }

    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(
        ".zalo-tg-write-test-{}-{}-{seq}",
        std::process::id(),
        now_ms()
    ));

    #[cfg(unix)]
    let write_res = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(shared_file_mode())
            .open(&probe)
    };
    #[cfg(not(unix))]
    let write_res = std::fs::File::create(&probe);

    match write_res {
        Ok(f) => {
            drop(f);
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

pub fn get_shared_temp_root() -> PathBuf {
    if let Ok(raw) = std::env::var("ZALO_TG_SHARED_TMP_ROOT") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let p = Path::new(trimmed);
            if p.is_absolute() {
                return p.to_path_buf();
            }
            return std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(p);
        }
    }

    if is_local_bot_api() && cfg!(not(windows)) {
        return PathBuf::from("/tmp");
    }

    std::env::temp_dir()
}

pub fn get_shared_temp_dir(namespace: &str) -> PathBuf {
    let root = get_shared_temp_root();
    let ns = if namespace.is_empty() {
        "zalo-tg"
    } else {
        namespace
    };
    let safe_namespace = sanitize_path_segment(ns, "zalo-tg");
    let mode_tag = if is_local_bot_api() {
        "local"
    } else {
        "remote"
    };
    let cache_key = format!("{}\0{safe_namespace}\0{mode_tag}", root.display());

    if let Some(cached) = DIR_CACHE.lock().unwrap().get(&cache_key).cloned() {
        if verify_writable_directory(&cached) {
            return cached;
        }
    }

    let user_tok = current_user_token();
    let candidates = [
        root.join(&safe_namespace),
        root.join(format!("{safe_namespace}-{user_tok}")),
    ];

    for candidate in candidates {
        if verify_writable_directory(&candidate) {
            DIR_CACHE
                .lock()
                .unwrap()
                .insert(cache_key, candidate.clone());
            return candidate;
        }
    }

    let unique = root.join(format!(
        "{safe_namespace}-{user_tok}-{}-{}",
        now_ms(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    if verify_writable_directory(&unique) {
        DIR_CACHE.lock().unwrap().insert(cache_key, unique.clone());
        return unique;
    }

    panic!(
        "Cannot create a writable shared temp directory under {}. \
         Check Docker volume permissions or set ZALO_TG_SHARED_TMP_ROOT to a writable path mounted into both containers.",
        root.display()
    );
}

pub fn create_shared_temp_path(namespace: &str, prefix: &str, extension: &str) -> PathBuf {
    let safe_prefix = sanitize_path_segment(prefix, "file");
    let ext_clean: String = extension
        .trim_start_matches('.')
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(16)
        .collect();
    let safe_ext = if ext_clean.is_empty() {
        String::new()
    } else {
        format!(".{ext_clean}")
    };
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    get_shared_temp_dir(namespace).join(format!(
        "{safe_prefix}-{}-{}-{seq}{safe_ext}",
        now_ms(),
        std::process::id()
    ))
}

pub fn prepare_shared_temp_file(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(shared_file_mode()));
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_unique_shared_temp_paths_and_sets_mode() {
        let p1 = create_shared_temp_path("zalo-tg-test", "voice", ".m4a");
        let p2 = create_shared_temp_path("zalo-tg-test", "voice", "m4a");
        assert_ne!(p1, p2);
        assert!(p1.to_string_lossy().ends_with(".m4a"));
        assert!(p2.to_string_lossy().ends_with(".m4a"));

        std::fs::write(&p1, b"abc").unwrap();
        prepare_shared_temp_file(&p1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p1).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_file(&p1);
    }
}
