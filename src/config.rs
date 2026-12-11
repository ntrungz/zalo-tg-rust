use anyhow::{bail, Result};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use url::Url;

const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

#[derive(Debug, Clone)]
pub struct TelegramConfig {
    pub token: String,
    pub group_id: i64,
    pub local_server: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ZaloConfig {
    pub credentials_path: PathBuf,
    pub skip_muted_groups: bool,
    pub mute_silent_mirror: bool,
    pub dm_native_reaction: bool,
    pub exclude_threads: HashSet<String>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub telegram: TelegramConfig,
    pub zalo: ZaloConfig,
    pub data_dir: PathBuf,
    pub project_root: PathBuf,
}

static CONFIG: OnceLock<Config> = OnceLock::new();

#[cfg(not(test))]
pub fn get() -> &'static Config {
    CONFIG.get_or_init(|| {
        dotenvy::dotenv().ok();
        let env_map: HashMap<String, String> = std::env::vars().collect();
        let project_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        match load_from_map(&env_map, &project_root) {
            Ok(cfg) => cfg,
            Err(err) => {
                eprintln!("{err}");
                std::process::exit(1);
            }
        }
    })
}

#[cfg(test)]
pub fn get() -> &'static Config {
    CONFIG.get_or_init(|| {
        let base = std::env::temp_dir().join(format!("zalo-tg-rust-test-{}", std::process::id()));
        Config {
            telegram: TelegramConfig {
                token: "test-token".to_string(),
                group_id: -1001,
                local_server: None,
            },
            zalo: ZaloConfig {
                credentials_path: base.join("credentials.json"),
                skip_muted_groups: false,
                mute_silent_mirror: true,
                dm_native_reaction: true,
                exclude_threads: HashSet::new(),
            },
            data_dir: base.clone(),
            project_root: base,
        }
    })
}

fn require_env(env: &HashMap<String, String>, key: &str) -> Result<String> {
    match env.get(key) {
        Some(val) if !val.is_empty() => Ok(val.clone()),
        _ => bail!("Missing required environment variable: {key}"),
    }
}

fn require_telegram_group_id(env: &HashMap<String, String>) -> Result<i64> {
    let raw = require_env(env, "TG_GROUP_ID")?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("TG_GROUP_ID must be a negative safe integer (Telegram supergroup ID)");
    }
    let value: i64 = trimmed.parse().map_err(|_| {
        anyhow::anyhow!("TG_GROUP_ID must be a negative safe integer (Telegram supergroup ID)")
    })?;
    if value >= 0 || value < -MAX_SAFE_INTEGER {
        bail!("TG_GROUP_ID must be a negative safe integer (Telegram supergroup ID)");
    }
    Ok(value)
}

fn local_bot_api_server(env: &HashMap<String, String>) -> Result<Option<String>> {
    if !env_flag(env, "LOCAL_BOT_API", false) {
        return Ok(None);
    }
    let raw = require_env(env, "TG_LOCAL_SERVER")?;
    let trimmed = raw.trim_end_matches('/');
    let parsed = Url::parse(trimmed).map_err(|_| {
        anyhow::anyhow!("TG_LOCAL_SERVER must be a valid http(s) URL when LOCAL_BOT_API is enabled")
    })?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        bail!("TG_LOCAL_SERVER must use http or https");
    }
    Ok(Some(trimmed.to_string()))
}

pub fn load_from_map(env: &HashMap<String, String>, project_root: &Path) -> Result<Config> {
    let token = require_env(env, "TG_TOKEN")?;
    let group_id = require_telegram_group_id(env)?;
    let local_server = local_bot_api_server(env)?;

    let cred_env = env
        .get("ZALO_CREDENTIALS_PATH")
        .filter(|s| !s.trim().is_empty())
        .map(String::as_str);
    let data_env = env
        .get("DATA_DIR")
        .filter(|s| !s.trim().is_empty())
        .map(String::as_str);

    let credentials_path = resolve_path(project_root, cred_env, "credentials.json");
    let data_dir = resolve_path(project_root, data_env, "data");

    let skip_muted_groups = env_flag(env, "ZALO_SKIP_MUTED_GROUPS", false);
    let mute_silent_mirror = env_flag(env, "ZALO_MUTE_SILENT", true);
    let dm_native_reaction = env_flag(env, "ZALO_DM_NATIVE_REACTION", true);
    let exclude_threads =
        parse_exclude_threads(env.get("ZALO_EXCLUDE_THREADS").map(String::as_str));

    Ok(Config {
        telegram: TelegramConfig {
            token,
            group_id,
            local_server,
        },
        zalo: ZaloConfig {
            credentials_path,
            skip_muted_groups,
            mute_silent_mirror,
            dm_native_reaction,
            exclude_threads,
        },
        data_dir,
        project_root: project_root.to_path_buf(),
    })
}

pub fn resolve_path(base: &Path, env_val: Option<&str>, default_relative: &str) -> PathBuf {
    let raw = env_val.unwrap_or(default_relative);
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    }
}

pub fn env_flag(env: &HashMap<String, String>, key: &str, default_value: bool) -> bool {
    match env.get(key) {
        Some(raw) if !raw.trim().is_empty() => {
            matches!(
                raw.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        }
        _ => default_value,
    }
}

pub fn parse_exclude_threads(raw: Option<&str>) -> HashSet<String> {
    let mut out = HashSet::new();
    let Some(raw) = raw else {
        return out;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return out;
    }
    for part in trimmed.split(',') {
        let item = part.trim();
        if item.is_empty() {
            continue;
        }
        if let Some((prefix, rest)) = item.split_once(':') {
            if (prefix == "0" || prefix == "1") && !rest.is_empty() {
                out.insert(format!("{prefix}:{rest}"));
                continue;
            }
        }
        out.insert(format!("1:{item}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_env() -> HashMap<String, String> {
        HashMap::from([
            ("TG_TOKEN".to_string(), "token".to_string()),
            ("TG_GROUP_ID".to_string(), "-1001234567890".to_string()),
        ])
    }

    #[test]
    fn test_get_is_isolated_in_tests() {
        let cfg = get();
        assert_eq!(cfg.telegram.token, "test-token");
        assert_eq!(cfg.telegram.group_id, -1001);
        assert!(cfg
            .data_dir
            .to_string_lossy()
            .contains("zalo-tg-rust-test-"));
        assert!(!cfg.data_dir.starts_with("/home/opc/zalo-tg"));
    }

    #[test]
    fn rejects_missing_required_telegram_vars() {
        let root = Path::new("/tmp/proj");
        let mut env = HashMap::new();
        env.insert("TG_GROUP_ID".to_string(), "-1001234567890".to_string());
        let err = load_from_map(&env, root).unwrap_err().to_string();
        assert_eq!(err, "Missing required environment variable: TG_TOKEN");

        let mut env2 = HashMap::new();
        env2.insert("TG_TOKEN".to_string(), "token".to_string());
        let err2 = load_from_map(&env2, root).unwrap_err().to_string();
        assert_eq!(err2, "Missing required environment variable: TG_GROUP_ID");
    }

    #[test]
    fn rejects_malformed_or_non_supergroup_ids() {
        let root = Path::new("/tmp/proj");
        for bad in [
            "abc",
            "0",
            "123",
            "1.5",
            "9007199254740992",
            "-9007199254740992",
            "  ",
        ] {
            let mut env = valid_env();
            env.insert("TG_GROUP_ID".to_string(), bad.to_string());
            let err = load_from_map(&env, root).unwrap_err().to_string();
            assert_eq!(
                err, "TG_GROUP_ID must be a negative safe integer (Telegram supergroup ID)",
                "bad input: {bad}"
            );
        }
    }

    #[test]
    fn resolves_relative_and_absolute_paths() {
        let root = Path::new("/opt/zalo-tg");
        let mut env = valid_env();
        env.insert("DATA_DIR".to_string(), "state".to_string());
        env.insert(
            "ZALO_CREDENTIALS_PATH".to_string(),
            "secrets/zalo.json".to_string(),
        );
        let cfg = load_from_map(&env, root).unwrap();
        assert_eq!(cfg.data_dir, PathBuf::from("/opt/zalo-tg/state"));
        assert_eq!(
            cfg.zalo.credentials_path,
            PathBuf::from("/opt/zalo-tg/secrets/zalo.json")
        );

        env.insert("DATA_DIR".to_string(), "/tmp/zalo-test-data".to_string());
        let cfg2 = load_from_map(&env, root).unwrap();
        assert_eq!(cfg2.data_dir, PathBuf::from("/tmp/zalo-test-data"));
    }

    #[test]
    fn parses_boolean_flags_and_defaults() {
        let root = Path::new("/tmp/proj");
        let mut env = valid_env();
        env.insert("ZALO_SKIP_MUTED_GROUPS".to_string(), "YeS".to_string());
        env.insert("ZALO_MUTE_SILENT".to_string(), "off".to_string());
        let cfg = load_from_map(&env, root).unwrap();
        assert!(cfg.zalo.skip_muted_groups);
        assert!(!cfg.zalo.mute_silent_mirror);
        assert!(cfg.zalo.dm_native_reaction);

        let defaults = load_from_map(&valid_env(), root).unwrap();
        assert!(!defaults.zalo.skip_muted_groups);
        assert!(defaults.zalo.mute_silent_mirror);
        assert!(defaults.zalo.dm_native_reaction);
    }

    #[test]
    fn parses_exclude_threads() {
        let set = parse_exclude_threads(Some("0:123456789, 987654321, 1:555000111"));
        assert!(set.contains("0:123456789"));
        assert!(set.contains("1:987654321"));
        assert!(set.contains("1:555000111"));
        assert!(!set.contains("0:987654321"));

        assert!(parse_exclude_threads(None).is_empty());
        assert!(parse_exclude_threads(Some("  ")).is_empty());
    }

    #[test]
    fn validates_local_bot_api_server() {
        let root = Path::new("/tmp/proj");

        let mut missing = valid_env();
        missing.insert("LOCAL_BOT_API".to_string(), "1".to_string());
        let err = load_from_map(&missing, root).unwrap_err().to_string();
        assert_eq!(
            err,
            "Missing required environment variable: TG_LOCAL_SERVER"
        );

        let mut bad_url = valid_env();
        bad_url.insert("LOCAL_BOT_API".to_string(), "1".to_string());
        bad_url.insert("TG_LOCAL_SERVER".to_string(), "not a URL".to_string());
        let err2 = load_from_map(&bad_url, root).unwrap_err().to_string();
        assert_eq!(
            err2,
            "TG_LOCAL_SERVER must be a valid http(s) URL when LOCAL_BOT_API is enabled"
        );

        let mut bad_scheme = valid_env();
        bad_scheme.insert("LOCAL_BOT_API".to_string(), "1".to_string());
        bad_scheme.insert("TG_LOCAL_SERVER".to_string(), "file:///tmp/bot".to_string());
        let err3 = load_from_map(&bad_scheme, root).unwrap_err().to_string();
        assert_eq!(err3, "TG_LOCAL_SERVER must use http or https");

        let mut enabled = valid_env();
        enabled.insert("LOCAL_BOT_API".to_string(), "true".to_string());
        enabled.insert(
            "TG_LOCAL_SERVER".to_string(),
            "http://localhost:8081///".to_string(),
        );
        let cfg = load_from_map(&enabled, root).unwrap();
        assert_eq!(
            cfg.telegram.local_server.as_deref(),
            Some("http://localhost:8081")
        );

        let mut disabled = valid_env();
        disabled.insert("LOCAL_BOT_API".to_string(), "0".to_string());
        disabled.insert("TG_LOCAL_SERVER".to_string(), "not a URL".to_string());
        let cfg2 = load_from_map(&disabled, root).unwrap();
        assert_eq!(cfg2.telegram.local_server, None);
    }
}
