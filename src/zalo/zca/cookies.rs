use anyhow::{anyhow, Result};
use cookie::Cookie;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::sync::Mutex;
use url::Url;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StoredCookie {
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub value: String,
    #[serde(default)]
    pub domain: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Default)]
pub struct CookieJar {
    inner: Mutex<Vec<StoredCookie>>,
}

impl CookieJar {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_json_value(val: &Value) -> Result<Self> {
        let arr = if let Some(a) = val.as_array() {
            a
        } else if let Some(a) = val.get("cookies").and_then(|v| v.as_array()) {
            a
        } else {
            return Err(anyhow!(
                "Expected cookie array or object with cookies array"
            ));
        };

        let mut cookies = Vec::with_capacity(arr.len());
        for item in arr {
            let mut stored: StoredCookie = serde_json::from_value(item.clone())?;
            if stored.key.is_empty() {
                if let Some(name) = stored
                    .extra
                    .remove("name")
                    .and_then(|v| v.as_str().map(String::from))
                {
                    stored.key = name;
                }
            }
            if stored.key.is_empty() {
                continue;
            }
            if let Some(ref mut d) = stored.domain {
                if let Some(stripped) = d.strip_prefix('.') {
                    *d = stripped.to_string();
                }
            } else {
                stored.domain = Some("chat.zalo.me".to_string());
            }
            if stored.path.is_none() {
                stored.path = Some("/".to_string());
            }
            cookies.push(stored);
        }

        Ok(Self {
            inner: Mutex::new(cookies),
        })
    }

    pub fn to_json_value(&self) -> Value {
        let guard = self.inner.lock().expect("cookie jar mutex poisoned");
        serde_json::to_value(&*guard).unwrap_or_else(|_| Value::Array(Vec::new()))
    }

    pub fn set_cookie_from_header(&self, header: &str, origin: &str) -> Result<()> {
        let parsed =
            Cookie::parse(header).map_err(|e| anyhow!("Failed to parse Set-Cookie: {e}"))?;
        let origin_url = Url::parse(origin).ok();
        let origin_host = origin_url
            .as_ref()
            .and_then(|u| u.host_str())
            .unwrap_or("chat.zalo.me");

        // Follow utils.js rule:
        // parsed.domain != "zalo.me" ? `https://${parsed.domain}` : origin
        let (effective_domain, host_only) = match parsed.domain() {
            Some(d) => {
                let cleaned = d.strip_prefix('.').unwrap_or(d).to_ascii_lowercase();
                if cleaned != "zalo.me" {
                    let effective_origin = format!("https://{cleaned}");
                    let eff_host = Url::parse(&effective_origin)
                        .ok()
                        .and_then(|u| u.host_str().map(str::to_string))
                        .unwrap_or(cleaned);
                    (eff_host, false)
                } else {
                    (cleaned, false)
                }
            }
            None => (origin_host.to_ascii_lowercase(), true),
        };

        let path = parsed
            .path()
            .filter(|p| !p.is_empty())
            .unwrap_or("/")
            .to_string();

        // Check expiration / deletion
        let mut is_expired = false;
        if let Some(max_age) = parsed.max_age() {
            if max_age.whole_seconds() <= 0 {
                is_expired = true;
            }
        }
        if let Some(cookie::Expiration::DateTime(dt)) = parsed.expires() {
            let now_ts = chrono::Utc::now().timestamp();
            if dt.unix_timestamp() <= now_ts {
                is_expired = true;
            }
        }

        let mut extra = Map::new();
        if let Some(secure) = parsed.secure() {
            extra.insert("secure".to_string(), Value::Bool(secure));
        }
        if let Some(http_only) = parsed.http_only() {
            extra.insert("httpOnly".to_string(), Value::Bool(http_only));
        }
        extra.insert("hostOnly".to_string(), Value::Bool(host_only));
        if let Some(max_age) = parsed.max_age() {
            extra.insert(
                "maxAge".to_string(),
                Value::Number(serde_json::Number::from(max_age.whole_seconds())),
            );
        }
        if let Some(same_site) = parsed.same_site() {
            let s = match same_site {
                cookie::SameSite::Strict => "strict",
                cookie::SameSite::Lax => "lax",
                cookie::SameSite::None => "none",
            };
            extra.insert("sameSite".to_string(), Value::String(s.to_string()));
        }
        if let Some(cookie::Expiration::DateTime(dt)) = parsed.expires() {
            if let Some(utc) =
                chrono::DateTime::<chrono::Utc>::from_timestamp(dt.unix_timestamp(), 0)
            {
                extra.insert("expires".to_string(), Value::String(utc.to_rfc3339()));
            }
        }

        let key = parsed.name().to_string();
        let value = parsed.value().to_string();

        let mut guard = self.inner.lock().expect("cookie jar mutex poisoned");
        guard.retain(|c| {
            let cd = c.domain.as_deref().unwrap_or("").to_ascii_lowercase();
            let cp = c.path.as_deref().unwrap_or("/");
            !(c.key == key && cd == effective_domain && cp == path)
        });

        if !is_expired {
            guard.push(StoredCookie {
                key,
                value,
                domain: Some(effective_domain),
                path: Some(path),
                extra,
            });
        }

        Ok(())
    }

    pub fn get_cookie_string(&self, origin: &str) -> String {
        let parsed = Url::parse(origin)
            .or_else(|_| Url::parse(&format!("https://{origin}")))
            .ok();
        let Some(url) = parsed else {
            return String::new();
        };
        let req_host = match url.host_str() {
            Some(h) => h.to_ascii_lowercase(),
            None => return String::new(),
        };
        let req_path = if url.path().is_empty() {
            "/"
        } else {
            url.path()
        };
        let is_secure_scheme = matches!(url.scheme(), "https" | "wss");
        let now_ts = chrono::Utc::now().timestamp();

        let guard = self.inner.lock().expect("cookie jar mutex poisoned");
        let mut matched: Vec<(&str, &str, usize)> = Vec::new();

        for c in guard.iter() {
            let Some(raw_dom) = c.domain.as_deref() else {
                continue;
            };
            let cookie_domain = raw_dom
                .strip_prefix('.')
                .unwrap_or(raw_dom)
                .to_ascii_lowercase();
            if cookie_domain.is_empty() {
                continue;
            }

            let host_only = c
                .extra
                .get("hostOnly")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let domain_matches = if host_only {
                req_host == cookie_domain
            } else {
                req_host == cookie_domain || req_host.ends_with(&format!(".{cookie_domain}"))
            };
            if !domain_matches {
                continue;
            }

            let cookie_path = c.path.as_deref().unwrap_or("/");
            let path_matches = if req_path == cookie_path {
                true
            } else if req_path.starts_with(cookie_path) {
                cookie_path.ends_with('/')
                    || req_path.as_bytes().get(cookie_path.len()) == Some(&b'/')
            } else {
                false
            };
            if !path_matches {
                continue;
            }

            let secure = c
                .extra
                .get("secure")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if secure && !is_secure_scheme {
                continue;
            }

            if let Some(exp_str) = c.extra.get("expires").and_then(|v| v.as_str()) {
                if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(exp_str) {
                    if dt.timestamp() <= now_ts {
                        continue;
                    }
                }
            }

            matched.push((&c.key, &c.value, cookie_path.len()));
        }

        // RFC 6265: longer paths first
        matched.sort_by(|a, b| b.2.cmp(&a.2));
        matched
            .into_iter()
            .map(|(k, v, _)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cookie_jar_credentials_roundtrip() {
        let creds_path = std::path::Path::new("/home/opc/zalo-tg/credentials.json");
        if !creds_path.exists() {
            return;
        }
        let raw = std::fs::read_to_string(creds_path).unwrap();
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        let jar = CookieJar::from_json_value(&parsed["cookie"]).unwrap();

        let chat_cookies = jar.get_cookie_string("https://chat.zalo.me");
        assert!(
            !chat_cookies.is_empty(),
            "chat.zalo.me cookie string must not be empty"
        );
        assert!(chat_cookies.contains("zpw_sek="));
        assert!(chat_cookies.contains("zpsid="));

        let wpa_cookies = jar.get_cookie_string("https://wpa.chat.zalo.me/api/login/getLoginInfo");
        assert!(wpa_cookies.contains("zpw_sek="));
        assert!(wpa_cookies.contains("zpsid="));

        let roundtrip = jar.to_json_value();
        let jar2 = CookieJar::from_json_value(&roundtrip).unwrap();
        assert_eq!(jar2.to_json_value(), roundtrip);
    }

    #[test]
    fn test_set_cookie_from_header_rules() {
        let jar = CookieJar::new();
        jar.set_cookie_from_header(
            "zpsid=abc123; Domain=.zalo.me; Path=/; Secure; HttpOnly",
            "https://id.zalo.me",
        )
        .unwrap();
        jar.set_cookie_from_header(
            "zpw_sek=xyz789; Domain=chat.zalo.me; Path=/; Secure",
            "https://id.zalo.me",
        )
        .unwrap();
        jar.set_cookie_from_header(
            "sid_only=local; Path=/account",
            "https://id.zalo.me/account",
        )
        .unwrap();

        let chat_s = jar.get_cookie_string("https://chat.zalo.me/");
        assert!(chat_s.contains("zpsid=abc123"));
        assert!(chat_s.contains("zpw_sek=xyz789"));
        assert!(!chat_s.contains("sid_only=local"));

        let id_s = jar.get_cookie_string("https://id.zalo.me/account/logininfo");
        assert!(id_s.contains("sid_only=local"));
        assert!(id_s.contains("zpsid=abc123"));
        assert!(!id_s.contains("zpw_sek=xyz789"));
    }
}
