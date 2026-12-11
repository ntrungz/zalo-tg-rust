use crate::config;
use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use anyhow::{anyhow, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use percent_encoding::{percent_decode_str, utf8_percent_encode, NON_ALPHANUMERIC};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;
use url::Url;

type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;
type Aes192CbcEnc = cbc::Encryptor<aes::Aes192>;
type Aes256CbcEnc = cbc::Encryptor<aes::Aes256>;
type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;
type Aes192CbcDec = cbc::Decryptor<aes::Aes192>;
type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;

const GROUP_DOMAIN: &str = "https://group-wpa.zaloapp.com";
const PROFILE_DOMAIN: &str = "https://profile-wpa.zaloapp.com";
const FRIEND_DOMAIN: &str = "https://friend-wpa.zaloapp.com";
const API_TYPE: u32 = 30;
const API_VERSION: u32 = 671;
pub(crate) const PC_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) ZaloPC/23.12.1 Chrome/102.0.5005.167 Electron/19.1.9 Safari/537.36";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppCookie {
    pub name: String,
    pub value: String,
    pub domain: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSession {
    pub zpw_enk: String,
    #[serde(default)]
    pub dkey: Option<String>,
    pub imei: String,
    pub cookies: Vec<AppCookie>,
}

#[derive(Debug, Clone)]
pub struct AppGroupData {
    pub name: Option<String>,
    pub member_ids: Vec<String>,
    pub admin_ids: Vec<String>,
    pub creator_id: Option<String>,
    pub total_member: Option<usize>,
}

/// Extended group payload used internally by `zalo::handler` (retains `currentMems`
/// and `avt` without changing the public `AppGroupData` fields).
#[derive(Debug, Clone)]
pub(crate) struct AppGroupInfoFull {
    pub name: Option<String>,
    pub avt: Option<String>,
    pub mem_ver_list: Vec<String>,
    pub current_mems: Vec<(String, String)>,
    pub total_member: Option<usize>,
}

static SESSION_CACHE: Mutex<Option<Option<AppSession>>> = Mutex::new(None);
static HTTP_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
});

fn app_session_path() -> PathBuf {
    let creds = &config::get().zalo.credentials_path;
    creds
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("app-session.json")
}

fn reload_from_disk() -> Option<AppSession> {
    let path = app_session_path();
    let loaded = if !path.exists() {
        None
    } else {
        fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<AppSession>(&raw).ok())
    };
    *SESSION_CACHE.lock().unwrap() = Some(loaded.clone());
    loaded
}

pub fn load_app_session() -> Option<AppSession> {
    if let Some(cached) = SESSION_CACHE.lock().unwrap().as_ref() {
        return cached.clone();
    }
    reload_from_disk()
}

pub fn invalidate_app_session() {
    *SESSION_CACHE.lock().unwrap() = None;
}

pub fn reload_app_session() -> Option<AppSession> {
    invalidate_app_session();
    reload_from_disk()
}

pub(crate) fn encode_aes(plaintext: &str, zpw_enk: &str) -> Result<String> {
    let key = B64
        .decode(zpw_enk.trim())
        .map_err(|e| anyhow!("invalid zpw_enk base64: {e}"))?;
    let iv = [0u8; 16];
    let pt = plaintext.as_bytes();
    let mut buf = vec![0u8; pt.len() + 16];
    buf[..pt.len()].copy_from_slice(pt);

    let encrypted = match key.len() {
        16 => Aes128CbcEnc::new_from_slices(&key, &iv)
            .map_err(|e| anyhow!("aes128 init: {e}"))?
            .encrypt_padded_mut::<Pkcs7>(&mut buf, pt.len())
            .map_err(|e| anyhow!("aes128 encrypt: {e}"))?,
        24 => Aes192CbcEnc::new_from_slices(&key, &iv)
            .map_err(|e| anyhow!("aes192 init: {e}"))?
            .encrypt_padded_mut::<Pkcs7>(&mut buf, pt.len())
            .map_err(|e| anyhow!("aes192 encrypt: {e}"))?,
        32 => Aes256CbcEnc::new_from_slices(&key, &iv)
            .map_err(|e| anyhow!("aes256 init: {e}"))?
            .encrypt_padded_mut::<Pkcs7>(&mut buf, pt.len())
            .map_err(|e| anyhow!("aes256 encrypt: {e}"))?,
        n => return Err(anyhow!("unsupported AES key length: {n}")),
    };
    Ok(B64.encode(encrypted))
}

pub(crate) fn decode_aes(ciphertext: &str, zpw_enk: &str) -> Result<String> {
    let key = B64
        .decode(zpw_enk.trim())
        .map_err(|e| anyhow!("invalid zpw_enk base64: {e}"))?;
    let iv = [0u8; 16];
    let unescaped = percent_decode_str(ciphertext)
        .decode_utf8()
        .map(|cow| cow.into_owned())
        .unwrap_or_else(|_| ciphertext.to_string());
    let mut buf = B64
        .decode(unescaped.trim())
        .map_err(|e| anyhow!("invalid ciphertext base64: {e}"))?;

    let decrypted = match key.len() {
        16 => Aes128CbcDec::new_from_slices(&key, &iv)
            .map_err(|e| anyhow!("aes128 dec init: {e}"))?
            .decrypt_padded_mut::<Pkcs7>(&mut buf)
            .map_err(|e| anyhow!("aes128 decrypt: {e}"))?,
        24 => Aes192CbcDec::new_from_slices(&key, &iv)
            .map_err(|e| anyhow!("aes192 dec init: {e}"))?
            .decrypt_padded_mut::<Pkcs7>(&mut buf)
            .map_err(|e| anyhow!("aes192 decrypt: {e}"))?,
        32 => Aes256CbcDec::new_from_slices(&key, &iv)
            .map_err(|e| anyhow!("aes256 dec init: {e}"))?
            .decrypt_padded_mut::<Pkcs7>(&mut buf)
            .map_err(|e| anyhow!("aes256 decrypt: {e}"))?,
        n => return Err(anyhow!("unsupported AES key length: {n}")),
    };
    Ok(String::from_utf8(decrypted.to_vec())?)
}

fn build_cookie_header(cookies: &[AppCookie], url_str: &str) -> String {
    let host = Url::parse(url_str)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_string()))
        .unwrap_or_default();
    cookies
        .iter()
        .filter(|c| host == c.domain || host.ends_with(&c.domain))
        .map(|c| format!("{}={}", c.name, c.value))
        .collect::<Vec<_>>()
        .join("; ")
}

#[derive(Deserialize)]
struct AppApiEnvelope {
    error_code: i64,
    #[serde(default)]
    data: Option<String>,
    #[serde(default)]
    error_message: Option<String>,
}

async fn fetch_group_grid_entry(sess: &AppSession, group_id: &str) -> Option<Value> {
    let url = format!("{GROUP_DOMAIN}/api/group/getmg-v2");
    let grid_ver_map = serde_json::to_string(&json!({ group_id: 0 })).ok()?;
    let body_json = serde_json::to_string(&json!({ "gridVerMap": grid_ver_map })).ok()?;
    let enc_body = encode_aes(&body_json, &sess.zpw_enk).ok()?;
    let encoded_param: String = utf8_percent_encode(&enc_body, NON_ALPHANUMERIC).collect();

    let resp = match HTTP_CLIENT
        .post(&url)
        .query(&[
            ("zpw_type", API_TYPE.to_string()),
            ("zpw_ver", API_VERSION.to_string()),
            ("imei", sess.imei.clone()),
        ])
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("User-Agent", PC_UA)
        .header("Cookie", build_cookie_header(&sess.cookies, &url))
        .body(format!("params={encoded_param}"))
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) => {
            eprintln!("[AppApi] getGroupInfo failed: {err}");
            return None;
        }
    };

    let envelope: AppApiEnvelope = match resp.json().await {
        Ok(v) => v,
        Err(err) => {
            eprintln!("[AppApi] getGroupInfo parse failed: {err}");
            return None;
        }
    };

    if envelope.error_code != 0 || envelope.data.is_none() {
        eprintln!(
            "[AppApi] getGroupInfo [{}] {}",
            envelope.error_code,
            envelope.error_message.as_deref().unwrap_or("")
        );
        return None;
    }

    let decrypted = match decode_aes(envelope.data.as_deref()?, &sess.zpw_enk) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("[AppApi] getGroupInfo decrypt failed: {err}");
            return None;
        }
    };

    let parsed: Value = serde_json::from_str(&decrypted).ok()?;
    parsed
        .get("data")
        .and_then(|d| d.get("gridInfoMap"))
        .and_then(|m| m.get(group_id))
        .cloned()
}

pub(crate) async fn app_get_group_info_full(group_id: &str) -> Option<AppGroupInfoFull> {
    let sess = load_app_session()?;
    let g = fetch_group_grid_entry(&sess, group_id).await?;

    let name = g
        .get("name")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let avt = g.get("avt").and_then(|v| v.as_str()).map(|s| s.to_string());
    let total_member = g
        .get("totalMember")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize);

    let mem_ver_list = g
        .get("memVerList")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let current_mems = g
        .get("currentMems")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    let id = m.get("id").and_then(|v| v.as_str())?.trim().to_string();
                    let dname = m
                        .get("dName")
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty());
                    let zname = m
                        .get("zaloName")
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty());
                    let best = dname.or(zname)?.to_string();
                    if id.is_empty() {
                        None
                    } else {
                        Some((id, best))
                    }
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    Some(AppGroupInfoFull {
        name,
        avt,
        mem_ver_list,
        current_mems,
        total_member,
    })
}

pub async fn app_get_group_info(group_id: &str) -> Option<AppGroupData> {
    let sess = load_app_session()?;
    let g = fetch_group_grid_entry(&sess, group_id).await?;

    let name = g
        .get("name")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let total_member = g
        .get("totalMember")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize);
    let creator_id = g
        .get("creatorId")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let admin_ids = g
        .get("adminIds")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    let mut seen = HashSet::new();
    let mut member_ids = Vec::new();
    if let Some(arr) = g.get("memVerList").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(raw) = item.as_str() {
                let uid = raw.split('_').next().unwrap_or("").trim();
                if !uid.is_empty() && seen.insert(uid.to_string()) {
                    member_ids.push(uid.to_string());
                }
            }
        }
    }
    if let Some(arr) = g.get("currentMems").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(uid) = item.get("id").and_then(|v| v.as_str()) {
                let uid = uid.trim();
                if !uid.is_empty() && seen.insert(uid.to_string()) {
                    member_ids.push(uid.to_string());
                }
            }
        }
    }

    Some(AppGroupData {
        name,
        member_ids,
        admin_ids,
        creator_id,
        total_member,
    })
}

pub async fn app_get_group_members_info(uids: &[String]) -> Option<HashMap<String, String>> {
    let sess = load_app_session()?;
    let mut result = HashMap::new();
    let url = format!("{PROFILE_DOMAIN}/api/social/group/members");

    for batch in uids.chunks(50) {
        let friend_pversion_map: Vec<String> = batch
            .iter()
            .map(|u| {
                if u.ends_with("_0") {
                    u.clone()
                } else {
                    format!("{u}_0")
                }
            })
            .collect();
        let body_json = match serde_json::to_string(&json!({
            "friend_pversion_map": friend_pversion_map
        })) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let enc_body = match encode_aes(&body_json, &sess.zpw_enk) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let encoded_param: String = utf8_percent_encode(&enc_body, NON_ALPHANUMERIC).collect();

        let resp = match HTTP_CLIENT
            .post(&url)
            .query(&[
                ("zpw_type", API_TYPE.to_string()),
                ("zpw_ver", API_VERSION.to_string()),
                ("imei", sess.imei.clone()),
            ])
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("User-Agent", PC_UA)
            .header("Cookie", build_cookie_header(&sess.cookies, &url))
            .body(format!("params={encoded_param}"))
            .send()
            .await
        {
            Ok(r) => r,
            Err(err) => {
                eprintln!("[AppApi] /api/social/group/members request failed: {err}");
                break;
            }
        };

        let envelope: AppApiEnvelope = match resp.json().await {
            Ok(v) => v,
            Err(err) => {
                eprintln!("[AppApi] /api/social/group/members parse failed: {err}");
                break;
            }
        };

        if envelope.error_code != 0 {
            eprintln!(
                "[AppApi] /api/social/group/members error [{}]: {}",
                envelope.error_code,
                envelope.error_message.as_deref().unwrap_or("")
            );
            continue;
        }
        let Some(raw) = envelope.data else {
            continue;
        };
        let Ok(decrypted) = decode_aes(&raw, &sess.zpw_enk) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(&decrypted) else {
            continue;
        };
        let Some(profiles) = parsed
            .get("data")
            .and_then(|d| d.get("profiles"))
            .and_then(|p| p.as_object())
        else {
            continue;
        };

        for uid in batch {
            let key = if uid.ends_with("_0") {
                uid.clone()
            } else {
                format!("{uid}_0")
            };
            let profile = profiles.get(&key).or_else(|| profiles.get(uid));
            if let Some(p) = profile {
                let dname = p
                    .get("displayName")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty());
                let zname = p
                    .get("zaloName")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty());
                if let Some(name) = dname.or(zname) {
                    result.insert(uid.clone(), name.to_string());
                }
            }
        }
    }

    Some(result)
}

pub async fn app_get_received_friend_requests(count: u32, offset: u32) -> Vec<Value> {
    let Some(sess) = load_app_session() else {
        return Vec::new();
    };
    let url = format!("{FRIEND_DOMAIN}/api/friend/recommendsv2/list");
    let Ok(body_json) = serde_json::to_string(&json!({ "count": count, "offset": offset })) else {
        return Vec::new();
    };
    let Ok(enc_body) = encode_aes(&body_json, &sess.zpw_enk) else {
        return Vec::new();
    };

    let resp = match HTTP_CLIENT
        .get(&url)
        .query(&[
            ("zpw_type", API_TYPE.to_string()),
            ("zpw_ver", API_VERSION.to_string()),
            ("imei", sess.imei.clone()),
            ("params", enc_body),
        ])
        .header("User-Agent", PC_UA)
        .header("Cookie", build_cookie_header(&sess.cookies, &url))
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) => {
            eprintln!("[AppApi] getReceivedFriendRequests failed: {err}");
            return Vec::new();
        }
    };

    let Ok(envelope) = resp.json::<AppApiEnvelope>().await else {
        return Vec::new();
    };
    if envelope.error_code != 0 || envelope.data.is_none() {
        eprintln!(
            "[AppApi] getReceivedFriendRequests error [{}]",
            envelope.error_code
        );
        return Vec::new();
    }
    let Ok(decrypted) = decode_aes(envelope.data.as_deref().unwrap_or(""), &sess.zpw_enk) else {
        return Vec::new();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&decrypted) else {
        return Vec::new();
    };
    parsed
        .get("data")
        .and_then(|d| d.get("recommItems"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
}

pub async fn app_get_sent_friend_requests(count: u32, offset: u32) -> HashMap<String, Value> {
    let Some(sess) = load_app_session() else {
        return HashMap::new();
    };
    let url = format!("{FRIEND_DOMAIN}/api/friend/requested/list");
    let Ok(body_json) = serde_json::to_string(&json!({ "count": count, "offset": offset })) else {
        return HashMap::new();
    };
    let Ok(enc_body) = encode_aes(&body_json, &sess.zpw_enk) else {
        return HashMap::new();
    };

    let resp = match HTTP_CLIENT
        .get(&url)
        .query(&[
            ("zpw_type", API_TYPE.to_string()),
            ("zpw_ver", API_VERSION.to_string()),
            ("imei", sess.imei.clone()),
            ("params", enc_body),
        ])
        .header("User-Agent", PC_UA)
        .header("Cookie", build_cookie_header(&sess.cookies, &url))
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) => {
            eprintln!("[AppApi] getSentFriendRequests failed: {err}");
            return HashMap::new();
        }
    };

    let Ok(envelope) = resp.json::<AppApiEnvelope>().await else {
        return HashMap::new();
    };
    if envelope.error_code != 0 || envelope.data.is_none() {
        eprintln!(
            "[AppApi] getSentFriendRequests error [{}]",
            envelope.error_code
        );
        return HashMap::new();
    }
    let Ok(decrypted) = decode_aes(envelope.data.as_deref().unwrap_or(""), &sess.zpw_enk) else {
        return HashMap::new();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&decrypted) else {
        return HashMap::new();
    };
    parsed
        .get("data")
        .and_then(|d| d.as_object())
        .map(|obj| obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aes_cbc_round_trip_16_24_32_byte_keys() {
        for key_bytes in [vec![0x11u8; 16], vec![0x22u8; 24], vec![0x33u8; 32]] {
            let key_b64 = B64.encode(&key_bytes);
            let msg = r#"{"gridVerMap":"{\"123\":0}"}"#;
            let ct = encode_aes(msg, &key_b64).unwrap();
            let pt = decode_aes(&ct, &key_b64).unwrap();
            assert_eq!(pt, msg);
        }
    }

    #[test]
    fn cookie_header_matches_domain_suffix() {
        let cookies = vec![
            AppCookie {
                name: "zpw_sek".into(),
                value: "abc".into(),
                domain: "zaloapp.com".into(),
            },
            AppCookie {
                name: "other".into(),
                value: "xyz".into(),
                domain: "example.com".into(),
            },
        ];
        assert_eq!(
            build_cookie_header(&cookies, "https://profile-wpa.zaloapp.com/api/test"),
            "zpw_sek=abc"
        );
    }
}
