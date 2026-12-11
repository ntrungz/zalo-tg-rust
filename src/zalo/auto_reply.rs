use crate::config;
use crate::store::{sent_msg_store, SentMsgInfo};
use crate::util::zalo_retry::with_zalo_retry;
use crate::zalo::zca::models::{val_str, ThreadType};
use crate::zalo::zca::ZaloApi;
use anyhow::Result;
use chrono::Utc;
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

/// Bridge-level auto-reply ("offline mode").
///
/// NOTE: zca-js's createAutoReply targets zBusiness/OA accounts and fails on
/// normal personal accounts, so we implement auto-reply here instead: when
/// enabled, the bridge replies to incoming Zalo DMs via `api.send_message`.
/// Only 1-1 (User) threads are answered — groups are never auto-replied to.

const COOLDOWN_MS: i64 = 30 * 60 * 1000;
const GLOBAL_WINDOW_MS: i64 = 60 * 60 * 1000;
const MIN_DELAY_MS: u64 = 3000;
const MAX_DELAY_MS: u64 = 8000;

pub const AUTO_REPLY_COOLDOWN_MIN: u64 = (COOLDOWN_MS as u64) / 60_000;
pub const AUTO_REPLY_MAX_PER_HOUR: usize = 12;

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct AutoReplyState {
    pub enabled: bool,
    pub message: String,
}

#[derive(Debug, Clone)]
struct Reservation {
    id: u64,
    ts: i64,
}

#[derive(Debug)]
struct AutoReplyInner {
    file_path: PathBuf,
    state: AutoReplyState,
    last_replied_at: HashMap<String, i64>,
    recent_replies: Vec<Reservation>,
    res_seq: u64,
    synthetic_tg_seq: i64,
}

impl AutoReplyInner {
    fn new(file_path: PathBuf) -> Self {
        let mut inner = Self {
            file_path,
            state: AutoReplyState::default(),
            last_replied_at: HashMap::new(),
            recent_replies: Vec::new(),
            res_seq: 0,
            synthetic_tg_seq: -1,
        };
        inner.load();
        inner
    }

    fn load(&mut self) {
        if !self.file_path.exists() {
            return;
        }
        match fs::read_to_string(&self.file_path) {
            Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                Ok(val) => {
                    let enabled = val
                        .get("enabled")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let message = val
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    self.state = AutoReplyState { enabled, message };
                }
                Err(err) => eprintln!("[AutoReply] Failed to parse state: {err}"),
            },
            Err(err) => eprintln!("[AutoReply] Failed to load state: {err}"),
        }
    }

    fn save(&self) {
        if let Some(parent) = self.file_path.parent() {
            if let Err(err) = fs::create_dir_all(parent) {
                eprintln!("[AutoReply] Failed to create dir: {err}");
                return;
            }
        }
        match serde_json::to_string_pretty(&self.state) {
            Ok(json) => {
                if let Err(err) = fs::write(&self.file_path, json) {
                    eprintln!("[AutoReply] Failed to save state: {err}");
                }
            }
            Err(err) => eprintln!("[AutoReply] Failed to serialize state: {err}"),
        }
    }

    fn get_state(&self) -> AutoReplyState {
        self.state.clone()
    }

    fn set_enabled(&mut self, enabled: bool, message: Option<&str>) -> AutoReplyState {
        self.state = AutoReplyState {
            enabled,
            message: message
                .map(|m| m.to_string())
                .unwrap_or_else(|| self.state.message.clone()),
        };
        self.save();
        self.state.clone()
    }

    fn try_reserve(&mut self, thread_id: &str, thread_type: u8, now: i64) -> Option<(u64, String)> {
        if !self.state.enabled || self.state.message.trim().is_empty() {
            return None;
        }
        if thread_type != ThreadType::User.as_u8() {
            return None;
        }

        if let Some(&prev) = self.last_replied_at.get(thread_id) {
            if now - prev < COOLDOWN_MS {
                return None;
            }
        }

        self.recent_replies
            .retain(|r| now - r.ts < GLOBAL_WINDOW_MS);
        if self.recent_replies.len() >= AUTO_REPLY_MAX_PER_HOUR {
            eprintln!("[AutoReply] Global hourly cap reached — skipping (anti-ban)");
            return None;
        }

        self.last_replied_at.insert(thread_id.to_string(), now);
        self.res_seq += 1;
        let res_id = self.res_seq;
        self.recent_replies.push(Reservation {
            id: res_id,
            ts: now,
        });
        Some((res_id, self.state.message.clone()))
    }

    fn release_reservation(&mut self, res_id: u64) {
        self.recent_replies.retain(|r| r.id != res_id);
    }

    fn next_synthetic_tg_id(&mut self) -> i64 {
        let id = self.synthetic_tg_seq;
        self.synthetic_tg_seq -= 1;
        id
    }
}

/// Injectable auto-reply manager (allows testing without touching global `data/`).
pub struct AutoReplyManager {
    inner: Mutex<AutoReplyInner>,
}

impl AutoReplyManager {
    pub fn new(file_path: impl AsRef<Path>) -> Self {
        Self {
            inner: Mutex::new(AutoReplyInner::new(file_path.as_ref().to_path_buf())),
        }
    }

    pub fn get_state(&self) -> AutoReplyState {
        self.inner.lock().unwrap().get_state()
    }

    pub fn set_enabled(&self, enabled: bool, message: Option<&str>) -> AutoReplyState {
        self.inner.lock().unwrap().set_enabled(enabled, message)
    }

    pub async fn maybe_auto_reply_with<F, Fut, M, U, S>(
        &self,
        thread_id: &str,
        thread_type: u8,
        now_ms: i64,
        jitter_ms: u64,
        mark_sending: M,
        unmark_sending: U,
        save_sent: S,
        send_fn: F,
    ) -> bool
    where
        F: FnOnce(String) -> Fut,
        Fut: Future<Output = Result<Value>>,
        M: FnOnce(&str),
        U: FnOnce(&str),
        S: FnOnce(i64, SentMsgInfo),
    {
        let reserved = self
            .inner
            .lock()
            .unwrap()
            .try_reserve(thread_id, thread_type, now_ms);
        let Some((res_id, message)) = reserved else {
            return false;
        };

        if jitter_ms > 0 {
            tokio::time::sleep(Duration::from_millis(jitter_ms)).await;
        }

        struct SendingGuard<UF: FnOnce(&str)> {
            thread_id: String,
            unmark: Option<UF>,
        }
        impl<UF: FnOnce(&str)> Drop for SendingGuard<UF> {
            fn drop(&mut self) {
                if let Some(f) = self.unmark.take() {
                    f(&self.thread_id);
                }
            }
        }

        mark_sending(thread_id);
        let _guard = SendingGuard {
            thread_id: thread_id.to_string(),
            unmark: Some(unmark_sending),
        };

        match send_fn(message).await {
            Ok(res) => {
                let z_msg_id = extract_sent_msg_id(&res);
                if let Some(id) = z_msg_id {
                    let tg_id = self.inner.lock().unwrap().next_synthetic_tg_id();
                    save_sent(
                        tg_id,
                        SentMsgInfo {
                            msg_ids: vec![id],
                            zalo_id: thread_id.to_string(),
                            thread_type: 0,
                        },
                    );
                }
                println!("[AutoReply] Sent auto-reply to {thread_id} (after {jitter_ms}ms)");
                true
            }
            Err(err) => {
                eprintln!("[AutoReply] Failed to send: {err}");
                self.inner.lock().unwrap().release_reservation(res_id);
                false
            }
        }
    }
}

fn extract_sent_msg_id(res: &Value) -> Option<String> {
    let raw = res
        .get("message")
        .and_then(|m| m.get("msgId"))
        .or_else(|| res.get("msgId"))?;
    if raw.is_null() {
        return None;
    }
    let s = val_str(raw);
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

static GLOBAL_AUTO_REPLY: LazyLock<AutoReplyManager> = LazyLock::new(|| {
    let file_path = config::get().data_dir.join("autoreply.json");
    AutoReplyManager::new(file_path)
});

pub fn get_auto_reply_state() -> AutoReplyState {
    GLOBAL_AUTO_REPLY.get_state()
}

pub fn set_auto_reply_enabled(enabled: bool, message: Option<&str>) -> AutoReplyState {
    GLOBAL_AUTO_REPLY.set_enabled(enabled, message)
}

/// Fire an auto-reply to an incoming Zalo DM if enabled and not on cooldown.
/// Returns `true` if a reply was actually sent.
pub async fn maybe_auto_reply(api: &ZaloApi, thread_id: &str, thread_type: u8) -> bool {
    let now_ms = Utc::now().timestamp_millis();
    let jitter_ms = rand::thread_rng().gen_range(MIN_DELAY_MS..MAX_DELAY_MS);
    GLOBAL_AUTO_REPLY
        .maybe_auto_reply_with(
            thread_id,
            thread_type,
            now_ms,
            jitter_ms,
            |tid| sent_msg_store().mark_sending(tid),
            |tid| sent_msg_store().unmark_sending(tid),
            |tg_id, info| sent_msg_store().save(tg_id, info),
            |message| async move {
                with_zalo_retry("autoReply.sendMessage", || {
                    let msg = message.clone();
                    async move { api.send_message(msg, thread_id, ThreadType::User).await }
                })
                .await
            },
        )
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;
    use serde_json::json;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[derive(Default)]
    struct MockSentStore {
        sending: Mutex<HashSet<String>>,
        by_zalo: Mutex<HashMap<String, i64>>,
    }

    impl MockSentStore {
        fn mark_sending(&self, tid: &str) {
            self.sending.lock().unwrap().insert(tid.to_string());
        }
        fn unmark_sending(&self, tid: &str) {
            self.sending.lock().unwrap().remove(tid);
        }
        fn is_sending_to(&self, tid: &str) -> bool {
            self.sending.lock().unwrap().contains(tid)
        }
        fn save(&self, tg_id: i64, info: SentMsgInfo) {
            let mut map = self.by_zalo.lock().unwrap();
            for mid in info.msg_ids {
                map.insert(mid, tg_id);
            }
        }
        fn get_by_zalo_msg_id(&self, mid: &str) -> Option<i64> {
            self.by_zalo.lock().unwrap().get(mid).copied()
        }
    }

    fn temp_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "zalo-tg-autoreply-test-{}-{}",
            std::process::id(),
            name
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("autoreply.json")
    }

    #[tokio::test]
    async fn persists_configuration_and_only_answers_eligible_dms() {
        let file = temp_file("eligible");
        let mgr = AutoReplyManager::new(&file);
        let store = Arc::new(MockSentStore::default());

        let state = mgr.set_enabled(true, Some("Tôi đang bận"));
        assert_eq!(
            state,
            AutoReplyState {
                enabled: true,
                message: "Tôi đang bận".to_string()
            }
        );
        assert_eq!(mgr.get_state(), state);

        let persisted: AutoReplyState =
            serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(persisted, state);

        let sends = Arc::new(AtomicUsize::new(0));
        let base_ts = 1_700_000_000_000_i64;

        // Group thread -> skipped
        let s1 = sends.clone();
        assert!(
            !mgr.maybe_auto_reply_with(
                "group-thread",
                ThreadType::Group.as_u8(),
                base_ts,
                0,
                |t| store.mark_sending(t),
                |t| store.unmark_sending(t),
                |id, info| store.save(id, info),
                move |_| {
                    s1.fetch_add(1, Ordering::SeqCst);
                    async { Ok(json!({ "message": { "msgId": "ignored" } })) }
                },
            )
            .await
        );

        // First DM -> sent
        let s2 = sends.clone();
        assert!(
            mgr.maybe_auto_reply_with(
                "dm-thread",
                ThreadType::User.as_u8(),
                base_ts,
                0,
                |t| store.mark_sending(t),
                |t| store.unmark_sending(t),
                |id, info| store.save(id, info),
                move |msg| {
                    s2.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(msg, "Tôi đang bận");
                    async { Ok(json!({ "message": { "msgId": "auto-reply-zalo-id" } })) }
                },
            )
            .await
        );

        // Immediate second DM to same peer -> cooldown
        let s3 = sends.clone();
        assert!(
            !mgr.maybe_auto_reply_with(
                "dm-thread",
                ThreadType::User.as_u8(),
                base_ts + 1_000,
                0,
                |t| store.mark_sending(t),
                |t| store.unmark_sending(t),
                |id, info| store.save(id, info),
                move |_| {
                    s3.fetch_add(1, Ordering::SeqCst);
                    async { Ok(json!({ "message": { "msgId": "should-not-send" } })) }
                },
            )
            .await
        );

        assert_eq!(sends.load(Ordering::SeqCst), 1);
        let synthetic_tg_id = store.get_by_zalo_msg_id("auto-reply-zalo-id").unwrap();
        assert!(synthetic_tg_id < 0);
        assert!(!store.is_sending_to("dm-thread"));

        let _ = fs::remove_dir_all(file.parent().unwrap());
    }

    #[tokio::test]
    async fn releases_in_flight_marker_and_global_slot_after_failed_send() {
        let file = temp_file("failure");
        let mgr = AutoReplyManager::new(&file);
        let store = Arc::new(MockSentStore::default());
        mgr.set_enabled(true, Some("busy"));

        let base_ts = 1_700_000_000_000_i64;
        let failed = mgr
            .maybe_auto_reply_with(
                "dm-failure",
                ThreadType::User.as_u8(),
                base_ts,
                0,
                |t| store.mark_sending(t),
                |t| store.unmark_sending(t),
                |id, info| store.save(id, info),
                |_| async { Err(anyhow!("network down")) },
            )
            .await;

        assert!(!failed);
        assert!(!store.is_sending_to("dm-failure"));
        assert!(mgr.inner.lock().unwrap().recent_replies.is_empty());

        let _ = fs::remove_dir_all(file.parent().unwrap());
    }

    #[tokio::test]
    async fn enforces_global_hourly_cap_and_30min_cooldown() {
        let file = temp_file("cap");
        let mgr = AutoReplyManager::new(&file);
        let store = Arc::new(MockSentStore::default());
        mgr.set_enabled(true, Some("away"));

        let base_ts = 1_700_000_000_000_i64;
        for i in 0..AUTO_REPLY_MAX_PER_HOUR {
            let peer = format!("peer-{i}");
            let ok = mgr
                .maybe_auto_reply_with(
                    &peer,
                    0,
                    base_ts + (i as i64) * 1000,
                    0,
                    |t| store.mark_sending(t),
                    |t| store.unmark_sending(t),
                    |id, info| store.save(id, info),
                    move |_| async move { Ok(json!({ "message": { "msgId": format!("m-{i}") } })) },
                )
                .await;
            assert!(ok);
        }

        // 13th distinct peer within the hour is blocked
        let blocked = mgr
            .maybe_auto_reply_with(
                "peer-extra",
                0,
                base_ts + 20_000,
                0,
                |t| store.mark_sending(t),
                |t| store.unmark_sending(t),
                |id, info| store.save(id, info),
                |_| async { Ok(json!({})) },
            )
            .await;
        assert!(!blocked);

        // After 1 hour, window resets and peer-0 cooldown (30m) has also passed
        let after_hour = mgr
            .maybe_auto_reply_with(
                "peer-0",
                0,
                base_ts + GLOBAL_WINDOW_MS + 1,
                0,
                |t| store.mark_sending(t),
                |t| store.unmark_sending(t),
                |id, info| store.save(id, info),
                |_| async { Ok(json!({ "message": { "msgId": "m-next" } })) },
            )
            .await;
        assert!(after_hour);

        let _ = fs::remove_dir_all(file.parent().unwrap());
    }
}
