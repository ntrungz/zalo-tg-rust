use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;

// ── Shared helpers ────────────────────────────────────────────────────────────

fn norm_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut pending_space = false;
    for ch in name.chars() {
        if is_combining_mark(ch) {
            continue;
        }
        if ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        for lower in ch.to_lowercase() {
            if !is_combining_mark(lower) {
                out.push(fold_latin_char(lower));
            }
        }
    }
    out
}

fn norm_search(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if is_combining_mark(ch) {
            continue;
        }
        for lower in ch.to_lowercase() {
            if !is_combining_mark(lower) {
                out.push(fold_latin_char(lower));
            }
        }
    }
    out
}

fn is_combining_mark(ch: char) -> bool {
    matches!(
        ch as u32,
        0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F
    )
}

fn fold_latin_char(ch: char) -> char {
    match ch {
        'á' | 'à' | 'ả' | 'ã' | 'ạ' | 'ă' | 'ắ' | 'ằ' | 'ẳ' | 'ẵ' | 'ặ' | 'â' | 'ấ' | 'ầ' | 'ẩ'
        | 'ẫ' | 'ậ' | 'ä' | 'å' => 'a',
        'é' | 'è' | 'ẻ' | 'ẽ' | 'ẹ' | 'ê' | 'ế' | 'ề' | 'ể' | 'ễ' | 'ệ' | 'ë' => {
            'e'
        }
        'í' | 'ì' | 'ỉ' | 'ĩ' | 'ị' | 'ï' | 'î' => 'i',
        'ó' | 'ò' | 'ỏ' | 'õ' | 'ọ' | 'ô' | 'ố' | 'ồ' | 'ổ' | 'ỗ' | 'ộ' | 'ơ' | 'ớ' | 'ờ' | 'ở'
        | 'ỡ' | 'ợ' | 'ö' | 'ø' => 'o',
        'ú' | 'ù' | 'ủ' | 'ũ' | 'ụ' | 'ư' | 'ứ' | 'ừ' | 'ử' | 'ữ' | 'ự' | 'ü' | 'û' => {
            'u'
        }
        'ý' | 'ỳ' | 'ỷ' | 'ỹ' | 'ỵ' | 'ÿ' => 'y',
        'đ' | 'ð' | 'ď' => 'd',
        'ç' | 'ć' | 'č' => 'c',
        'ñ' | 'ń' | 'ň' => 'n',
        'š' | 'ś' | 'ş' => 's',
        'ž' | 'ź' | 'ż' => 'z',
        'ř' | 'ŕ' => 'r',
        'ł' | 'ĺ' => 'l',
        'ť' | 'ţ' => 't',
        other => other,
    }
}

fn write_atomic_bytes(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_name = format!(
        "{}.tmp",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("store")
    );
    let tmp_path = path.with_file_name(tmp_name);
    std::fs::write(&tmp_path, bytes)?;
    std::fs::rename(&tmp_path, path)?;
    Ok(())
}

fn gzip_bytes(raw: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::best());
    enc.write_all(raw)?;
    Ok(enc.finish()?)
}

fn persist_gzip_json<T: Serialize>(path: &Path, value: &T) -> anyhow::Result<()> {
    let json = serde_json::to_vec(value)?;
    let gz = gzip_bytes(&json)?;
    write_atomic_bytes(path, &gz)
}

fn maybe_gunzip(raw: &[u8]) -> anyhow::Result<Vec<u8>> {
    if raw.len() >= 2 && raw[0] == 0x1F && raw[1] == 0x8B {
        let mut dec = GzDecoder::new(raw);
        let mut out = Vec::new();
        dec.read_to_end(&mut out)?;
        Ok(out)
    } else {
        Ok(raw.to_vec())
    }
}

// ── 1. Recently recalled (5s expiry) ──────────────────────────────────────────

const RECALLED_TTL: Duration = Duration::from_secs(5);
static RECENTLY_RECALLED: LazyLock<Mutex<HashMap<String, Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn mark_recalled(msg_id: &str) {
    let now = Instant::now();
    let mut map = RECENTLY_RECALLED.lock().unwrap();
    map.retain(|_, ts| now.duration_since(*ts) < RECALLED_TTL);
    map.insert(msg_id.to_string(), now);
}

pub fn is_recently_recalled(msg_id: &str) -> bool {
    let now = Instant::now();
    let mut map = RECENTLY_RECALLED.lock().unwrap();
    if let Some(ts) = map.get(msg_id).copied() {
        if now.duration_since(ts) < RECALLED_TTL {
            return true;
        }
        map.remove(msg_id);
    }
    false
}

// ── 2. Recall notified store (FIFO max 20,000) ────────────────────────────────

const RECALL_NOTIFIED_MAX: usize = 20_000;

#[derive(Default)]
struct RecallNotifiedInner {
    set: HashSet<String>,
    order: VecDeque<String>,
}

pub struct RecallNotifiedStore {
    inner: Mutex<RecallNotifiedInner>,
}

static RECALL_NOTIFIED: LazyLock<RecallNotifiedStore> =
    LazyLock::new(RecallNotifiedStore::new_isolated);

pub fn recall_notified_store() -> &'static RecallNotifiedStore {
    &RECALL_NOTIFIED
}

impl RecallNotifiedStore {
    pub fn new_isolated() -> Self {
        Self {
            inner: Mutex::new(RecallNotifiedInner::default()),
        }
    }

    pub fn mark_if_first(&self, msg_id: &str) -> bool {
        let mut g = self.inner.lock().unwrap();
        if g.set.contains(msg_id) {
            return false;
        }
        while g.set.len() >= RECALL_NOTIFIED_MAX {
            let Some(oldest) = g.order.pop_front() else {
                break;
            };
            if g.set.remove(&oldest) {
                break;
            }
        }
        g.set.insert(msg_id.to_string());
        g.order.push_back(msg_id.to_string());
        true
    }

    pub fn unmark(&self, msg_id: &str) {
        self.inner.lock().unwrap().set.remove(msg_id);
    }

    pub fn stats(&self) -> usize {
        self.inner.lock().unwrap().set.len()
    }
}

// ── 3. Topic store (topics.json) ──────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TopicEntry {
    pub topic_id: i64,
    pub zalo_id: String,
    pub r#type: u8,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct TopicStoreData {
    #[serde(default)]
    topics: BTreeMap<String, TopicEntry>,
    #[serde(default)]
    zalo_index: BTreeMap<String, i64>,
}

struct TopicStoreInner {
    file_path: PathBuf,
    data: TopicStoreData,
}

pub struct TopicStore {
    inner: Mutex<TopicStoreInner>,
}

static TOPIC_STORE: LazyLock<TopicStore> =
    LazyLock::new(|| TopicStore::new_with_path(crate::config::get().data_dir.join("topics.json")));

pub fn topics() -> &'static TopicStore {
    &TOPIC_STORE
}

fn zalo_topic_key(zalo_id: &str, kind: u8) -> String {
    format!("{kind}:{zalo_id}")
}

fn read_topic_file(path: &Path) -> TopicStoreData {
    if !path.exists() {
        return TopicStoreData::default();
    }
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<TopicStoreData>(&raw).ok())
        .unwrap_or_default()
}

fn write_topic_file(path: &Path, data: &TopicStoreData) -> anyhow::Result<()> {
    let json = serde_json::to_string_pretty(data)?;
    write_atomic_bytes(path, json.as_bytes())
}

impl TopicStore {
    pub fn new_with_path(path: PathBuf) -> Self {
        let data = read_topic_file(&path);
        Self {
            inner: Mutex::new(TopicStoreInner {
                file_path: path,
                data,
            }),
        }
    }

    pub fn get_topic_by_zalo(&self, zalo_id: &str, kind: u8) -> Option<i64> {
        let key = zalo_topic_key(zalo_id, kind);
        self.inner
            .lock()
            .unwrap()
            .data
            .zalo_index
            .get(&key)
            .copied()
    }

    pub fn get_entry_by_topic(&self, topic_id: i64) -> Option<TopicEntry> {
        self.inner
            .lock()
            .unwrap()
            .data
            .topics
            .get(&topic_id.to_string())
            .cloned()
    }

    pub fn set(&self, entry: TopicEntry) {
        let mut g = self.inner.lock().unwrap();
        let topic_key = entry.topic_id.to_string();
        let new_zalo_key = zalo_topic_key(&entry.zalo_id, entry.r#type);

        if let Some(prev) = g.data.topics.get(&topic_key).cloned() {
            let prev_key = zalo_topic_key(&prev.zalo_id, prev.r#type);
            if prev_key != new_zalo_key && g.data.zalo_index.get(&prev_key) == Some(&entry.topic_id)
            {
                g.data.zalo_index.remove(&prev_key);
            }
        }
        if let Some(&prev_topic_id) = g.data.zalo_index.get(&new_zalo_key) {
            if prev_topic_id != entry.topic_id {
                g.data.topics.remove(&prev_topic_id.to_string());
            }
        }
        g.data.zalo_index.insert(new_zalo_key, entry.topic_id);
        g.data.topics.insert(topic_key, entry);
        let _ = write_topic_file(&g.file_path, &g.data);
    }

    pub fn update_name(&self, topic_id: i64, name: &str) {
        let mut g = self.inner.lock().unwrap();
        if let Some(entry) = g.data.topics.get_mut(&topic_id.to_string()) {
            if entry.name != name {
                entry.name = name.to_string();
                let _ = write_topic_file(&g.file_path, &g.data);
            }
        }
    }

    pub fn all(&self) -> Vec<TopicEntry> {
        self.inner
            .lock()
            .unwrap()
            .data
            .topics
            .values()
            .cloned()
            .collect()
    }

    pub fn remove(&self, topic_id: i64) -> Option<TopicEntry> {
        let mut g = self.inner.lock().unwrap();
        let entry = g.data.topics.remove(&topic_id.to_string())?;
        let key = zalo_topic_key(&entry.zalo_id, entry.r#type);
        if g.data.zalo_index.get(&key) == Some(&topic_id) {
            g.data.zalo_index.remove(&key);
        }
        let _ = write_topic_file(&g.file_path, &g.data);
        Some(entry)
    }

    pub fn reload(&self) {
        let mut g = self.inner.lock().unwrap();
        g.data = read_topic_file(&g.file_path);
    }

    pub fn stats(&self) -> (usize, usize) {
        let g = self.inner.lock().unwrap();
        let size = serde_json::to_string(&g.data).map(|s| s.len()).unwrap_or(0);
        (g.data.topics.len(), size)
    }

    pub fn load_from(&self, path: &Path) {
        let loaded = read_topic_file(path);
        self.inner.lock().unwrap().data = loaded;
    }

    pub fn save_to(&self, path: &Path) -> anyhow::Result<()> {
        let g = self.inner.lock().unwrap();
        write_topic_file(path, &g.data)
    }
}

// ── 4. Message store (msg-map.json, gzip v2 interned) ─────────────────────────

const MSG_CACHE_MAX: usize = 10_000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ZaloQuoteData {
    pub msg_id: String,
    pub cli_msg_id: String,
    pub uid_from: String,
    pub ts: String,
    pub msg_type: String,
    pub content: Value,
    pub ttl: i64,
    pub zalo_id: String,
    pub thread_type: u8,
}

#[derive(Debug, Deserialize)]
struct MsgMapV1 {
    pairs: Vec<(String, i64)>,
    quotes: Vec<(i64, ZaloQuoteData)>,
}

type MsgMapV2Quote = (
    i64,
    String,
    String,
    usize,
    String,
    usize,
    Value,
    i64,
    usize,
    u8,
);

#[derive(Debug, Serialize, Deserialize)]
struct MsgMapV2 {
    v: u8,
    s: Vec<String>,
    p: Vec<(String, i64)>,
    q: Vec<MsgMapV2Quote>,
}

struct MsgStoreData {
    zalo_to_tg: HashMap<String, i64>,
    tg_to_quote: HashMap<i64, ZaloQuoteData>,
    msg_key_order: VecDeque<String>,
    tg_ref_count: HashMap<i64, usize>,
    dirty: bool,
    timer_pending: bool,
}

impl MsgStoreData {
    fn new() -> Self {
        Self {
            zalo_to_tg: HashMap::new(),
            tg_to_quote: HashMap::new(),
            msg_key_order: VecDeque::new(),
            tg_ref_count: HashMap::new(),
            dirty: false,
            timer_pending: false,
        }
    }

    fn evict_one(&mut self) {
        let Some(old) = self.msg_key_order.pop_front() else {
            return;
        };
        if let Some(old_tg) = self.zalo_to_tg.remove(&old) {
            let remaining = self.tg_ref_count.get(&old_tg).copied().unwrap_or(1) - 1;
            if remaining == 0 {
                self.tg_ref_count.remove(&old_tg);
                self.tg_to_quote.remove(&old_tg);
            } else {
                self.tg_ref_count.insert(old_tg, remaining);
            }
        }
    }

    fn apply_loaded(&mut self, pairs: Vec<(String, i64)>, quotes: Vec<(i64, ZaloQuoteData)>) {
        self.zalo_to_tg.clear();
        self.tg_to_quote.clear();
        self.msg_key_order.clear();
        self.tg_ref_count.clear();
        self.dirty = false;
        for (zalo_id, tg_id) in pairs {
            if zalo_id.is_empty() || zalo_id == "0" {
                continue;
            }
            if !self.zalo_to_tg.contains_key(&zalo_id) {
                self.msg_key_order.push_back(zalo_id.clone());
                *self.tg_ref_count.entry(tg_id).or_insert(0) += 1;
            }
            self.zalo_to_tg.insert(zalo_id, tg_id);
        }
        for (tg_id, quote) in quotes {
            self.tg_to_quote.insert(tg_id, quote);
        }
        while self.msg_key_order.len() > MSG_CACHE_MAX {
            self.evict_one();
        }
    }

    fn to_v2(&self) -> MsgMapV2 {
        let mut intern_map: HashMap<String, usize> = HashMap::new();
        let mut intern: Vec<String> = Vec::new();
        let mut idx = |s: &str| -> usize {
            if let Some(&i) = intern_map.get(s) {
                i
            } else {
                let i = intern.len();
                intern_map.insert(s.to_string(), i);
                intern.push(s.to_string());
                i
            }
        };
        let mut q = Vec::with_capacity(self.tg_to_quote.len());
        for (&tg_id, qt) in &self.tg_to_quote {
            q.push((
                tg_id,
                qt.msg_id.clone(),
                qt.cli_msg_id.clone(),
                idx(&qt.uid_from),
                qt.ts.clone(),
                idx(&qt.msg_type),
                qt.content.clone(),
                qt.ttl,
                idx(&qt.zalo_id),
                qt.thread_type,
            ));
        }
        let p = self
            .msg_key_order
            .iter()
            .filter(|k| !k.is_empty() && k.as_str() != "0")
            .filter_map(|k| self.zalo_to_tg.get(k).map(|&tg_id| (k.clone(), tg_id)))
            .collect();
        MsgMapV2 {
            v: 2,
            s: intern,
            p,
            q,
        }
    }
}

fn load_msg_map_file(path: &Path) -> (Vec<(String, i64)>, Vec<(i64, ZaloQuoteData)>) {
    if !path.exists() {
        return (Vec::new(), Vec::new());
    }
    let Ok(raw_bytes) = std::fs::read(path) else {
        return (Vec::new(), Vec::new());
    };
    let Ok(plain) = maybe_gunzip(&raw_bytes) else {
        return (Vec::new(), Vec::new());
    };
    let Ok(val) = serde_json::from_slice::<Value>(&plain) else {
        return (Vec::new(), Vec::new());
    };

    if val.get("v").and_then(|v| v.as_u64()) == Some(2) {
        let Ok(v2) = serde_json::from_value::<MsgMapV2>(val) else {
            return (Vec::new(), Vec::new());
        };
        let pairs =
            v2.p.into_iter()
                .filter(|(k, _)| !k.is_empty() && k != "0")
                .collect();
        let quotes =
            v2.q.into_iter()
                .map(
                    |(
                        tg_id,
                        msg_id,
                        cli_msg_id,
                        uid_idx,
                        ts,
                        type_idx,
                        content,
                        ttl,
                        zalo_idx,
                        thread_type,
                    )| {
                        (
                            tg_id,
                            ZaloQuoteData {
                                msg_id,
                                cli_msg_id,
                                uid_from: v2.s.get(uid_idx).cloned().unwrap_or_default(),
                                ts,
                                msg_type: v2.s.get(type_idx).cloned().unwrap_or_default(),
                                content,
                                ttl,
                                zalo_id: v2.s.get(zalo_idx).cloned().unwrap_or_default(),
                                thread_type,
                            },
                        )
                    },
                )
                .collect();
        return (pairs, quotes);
    }

    if let Ok(v1) = serde_json::from_value::<MsgMapV1>(val) {
        let pairs = v1
            .pairs
            .into_iter()
            .filter(|(k, _)| !k.is_empty() && k != "0")
            .collect();
        return (pairs, v1.quotes);
    }
    (Vec::new(), Vec::new())
}

pub struct MsgStore {
    file_path: PathBuf,
    data: Mutex<MsgStoreData>,
}

static MSG_STORE: LazyLock<MsgStore> =
    LazyLock::new(|| MsgStore::new_with_path(crate::config::get().data_dir.join("msg-map.json")));

pub fn msg_store() -> &'static MsgStore {
    &MSG_STORE
}

impl MsgStore {
    pub fn new_with_path(path: PathBuf) -> Self {
        let mut data = MsgStoreData::new();
        let (pairs, quotes) = load_msg_map_file(&path);
        data.apply_loaded(pairs, quotes);
        Self {
            file_path: path,
            data: Mutex::new(data),
        }
    }

    fn schedule_persist(&self) {
        let should_spawn = {
            let mut g = self.data.lock().unwrap();
            g.dirty = true;
            if g.timer_pending {
                false
            } else {
                g.timer_pending = true;
                true
            }
        };
        if should_spawn && std::ptr::eq(self, msg_store()) {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async {
                    tokio::time::sleep(Duration::from_millis(1000)).await;
                    msg_store().flush_internal(true);
                });
            }
        }
    }

    fn flush_internal(&self, from_timer: bool) {
        let v2 = {
            let mut g = self.data.lock().unwrap();
            if from_timer {
                g.timer_pending = false;
            }
            if !g.dirty {
                return;
            }
            g.dirty = false;
            g.to_v2()
        };
        if let Err(e) = persist_gzip_json(&self.file_path, &v2) {
            crate::log_warn!("[msgStore] Failed to persist msg-map: {e}");
        }
    }

    pub fn save(&self, tg_msg_id: i64, zalo_msg_ids: &[String], quote: ZaloQuoteData) {
        let mut seen = HashSet::new();
        let valid_ids: Vec<String> = zalo_msg_ids
            .iter()
            .filter(|id| !id.is_empty() && id.as_str() != "0" && seen.insert((*id).clone()))
            .cloned()
            .collect();

        {
            let mut g = self.data.lock().unwrap();
            let new_count = valid_ids
                .iter()
                .filter(|id| !g.zalo_to_tg.contains_key(*id))
                .count();
            while g.msg_key_order.len() + new_count > MSG_CACHE_MAX {
                g.evict_one();
            }
            for id in valid_ids {
                match g.zalo_to_tg.get(&id).copied() {
                    None => {
                        *g.tg_ref_count.entry(tg_msg_id).or_insert(0) += 1;
                        g.msg_key_order.push_back(id.clone());
                    }
                    Some(prev_tg_id) if prev_tg_id != tg_msg_id => {
                        let rem = g.tg_ref_count.get(&prev_tg_id).copied().unwrap_or(1) - 1;
                        if rem == 0 {
                            g.tg_ref_count.remove(&prev_tg_id);
                            g.tg_to_quote.remove(&prev_tg_id);
                        } else {
                            g.tg_ref_count.insert(prev_tg_id, rem);
                        }
                        *g.tg_ref_count.entry(tg_msg_id).or_insert(0) += 1;
                    }
                    Some(_) => {}
                }
                g.zalo_to_tg.insert(id, tg_msg_id);
            }
            g.tg_to_quote.insert(tg_msg_id, quote);
        }
        self.schedule_persist();
    }

    pub fn get_tg_msg_id(&self, zalo_msg_id: &str) -> Option<i64> {
        self.data
            .lock()
            .unwrap()
            .zalo_to_tg
            .get(zalo_msg_id)
            .copied()
    }

    pub fn get_quote(&self, tg_msg_id: i64) -> Option<ZaloQuoteData> {
        self.data
            .lock()
            .unwrap()
            .tg_to_quote
            .get(&tg_msg_id)
            .cloned()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_quote_from_echo(
        &self,
        tg_msg_id: i64,
        msg_id: Option<String>,
        cli_msg_id: Option<String>,
        msg_type: Option<String>,
        content: Option<Value>,
        ts: Option<String>,
        ttl: Option<i64>,
    ) {
        let updated = {
            let mut g = self.data.lock().unwrap();
            if let Some(qt) = g.tg_to_quote.get_mut(&tg_msg_id) {
                if let Some(v) = msg_id {
                    qt.msg_id = v;
                }
                if let Some(v) = cli_msg_id {
                    qt.cli_msg_id = v;
                }
                if let Some(v) = msg_type {
                    qt.msg_type = v;
                }
                if let Some(v) = content {
                    qt.content = v;
                }
                if let Some(v) = ts {
                    qt.ts = v;
                }
                if let Some(v) = ttl {
                    qt.ttl = v;
                }
                true
            } else {
                false
            }
        };
        if updated {
            self.schedule_persist();
        }
    }

    pub fn update_quote_cli_msg_id(&self, tg_msg_id: i64, cli_msg_id: &str) {
        let updated = {
            let mut g = self.data.lock().unwrap();
            if let Some(qt) = g.tg_to_quote.get_mut(&tg_msg_id) {
                qt.cli_msg_id = cli_msg_id.to_string();
                true
            } else {
                false
            }
        };
        if updated {
            self.schedule_persist();
        }
    }

    pub fn stats(&self) -> (usize, usize, usize) {
        let g = self.data.lock().unwrap();
        (
            g.zalo_to_tg.len(),
            g.msg_key_order.len(),
            g.tg_to_quote.len(),
        )
    }

    pub fn flush(&self) {
        self.flush_internal(false);
    }

    pub fn load_from(&self, path: &Path) {
        let (pairs, quotes) = load_msg_map_file(path);
        self.data.lock().unwrap().apply_loaded(pairs, quotes);
    }

    pub fn save_to(&self, path: &Path) -> anyhow::Result<()> {
        let v2 = self.data.lock().unwrap().to_v2();
        persist_gzip_json(path, &v2)
    }
}

// ── 5. User cache (user-cache.json.gz) ────────────────────────────────────────

const USER_CACHE_MAX: usize = 5_000;

#[derive(Debug, Serialize, Deserialize, Default)]
struct UserCacheDisk {
    #[serde(default)]
    u: HashMap<String, String>,
    #[serde(default)]
    g: HashMap<String, HashMap<String, String>>,
    #[serde(default)]
    gn: HashMap<String, HashMap<String, String>>,
}

struct UserCacheInner {
    file_path: PathBuf,
    uid_to_name: HashMap<String, String>,
    uid_order: VecDeque<String>,
    norm_to_uid: HashMap<String, String>,
    group_name_to_uid: HashMap<String, HashMap<String, String>>,
    group_uid_to_name: HashMap<String, HashMap<String, String>>,
    dirty: bool,
    timer_pending: bool,
}

impl UserCacheInner {
    fn new(file_path: PathBuf) -> Self {
        Self {
            file_path,
            uid_to_name: HashMap::new(),
            uid_order: VecDeque::new(),
            norm_to_uid: HashMap::new(),
            group_name_to_uid: HashMap::new(),
            group_uid_to_name: HashMap::new(),
            dirty: false,
            timer_pending: false,
        }
    }

    fn apply_disk(&mut self, disk: UserCacheDisk) {
        self.uid_to_name.clear();
        self.uid_order.clear();
        self.norm_to_uid.clear();
        self.group_name_to_uid.clear();
        self.group_uid_to_name.clear();
        self.dirty = false;
        for (uid, name) in disk.u {
            self.norm_to_uid.insert(norm_name(&name), uid.clone());
            self.uid_to_name.insert(uid.clone(), name);
            self.uid_order.push_back(uid);
        }
        self.group_name_to_uid = disk.g;
        self.group_uid_to_name = disk.gn;
    }

    fn to_disk(&self) -> UserCacheDisk {
        UserCacheDisk {
            u: self.uid_to_name.clone(),
            g: self.group_name_to_uid.clone(),
            gn: self.group_uid_to_name.clone(),
        }
    }

    fn save_global(&mut self, uid: &str, display_name: &str) {
        if !self.uid_to_name.contains_key(uid) && self.uid_to_name.len() >= USER_CACHE_MAX {
            while let Some(first_uid) = self.uid_order.pop_front() {
                if let Some(old_name) = self.uid_to_name.remove(&first_uid) {
                    self.norm_to_uid.remove(&norm_name(&old_name));
                    for m in self.group_name_to_uid.values_mut() {
                        m.retain(|_, u| u != &first_uid);
                    }
                    for m in self.group_uid_to_name.values_mut() {
                        m.remove(&first_uid);
                    }
                    break;
                }
            }
        }
        if let Some(prev_name) = self.uid_to_name.get(uid) {
            if prev_name != display_name {
                let prev_norm = norm_name(prev_name);
                if self.norm_to_uid.get(&prev_norm).map(String::as_str) == Some(uid) {
                    self.norm_to_uid.remove(&prev_norm);
                }
            }
        } else {
            self.uid_order.push_back(uid.to_string());
        }
        self.uid_to_name
            .insert(uid.to_string(), display_name.to_string());
        self.norm_to_uid
            .insert(norm_name(display_name), uid.to_string());
    }
}

fn load_user_cache_file(path: &Path) -> UserCacheDisk {
    if !path.exists() {
        return UserCacheDisk::default();
    }
    std::fs::read(path)
        .ok()
        .and_then(|raw| maybe_gunzip(&raw).ok())
        .and_then(|plain| serde_json::from_slice::<UserCacheDisk>(&plain).ok())
        .unwrap_or_default()
}

pub struct UserCache {
    inner: Mutex<UserCacheInner>,
}

static USER_CACHE: LazyLock<UserCache> = LazyLock::new(|| {
    UserCache::new_with_path(crate::config::get().data_dir.join("user-cache.json.gz"))
});

pub fn user_cache() -> &'static UserCache {
    &USER_CACHE
}

impl UserCache {
    pub fn new_with_path(path: PathBuf) -> Self {
        let disk = load_user_cache_file(&path);
        let mut inner = UserCacheInner::new(path);
        inner.apply_disk(disk);
        Self {
            inner: Mutex::new(inner),
        }
    }

    fn schedule_persist(&self) {
        let should_spawn = {
            let mut g = self.inner.lock().unwrap();
            g.dirty = true;
            if g.timer_pending {
                false
            } else {
                g.timer_pending = true;
                true
            }
        };
        if should_spawn && std::ptr::eq(self, user_cache()) {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async {
                    tokio::time::sleep(Duration::from_millis(2000)).await;
                    user_cache().flush_internal(true);
                });
            }
        }
    }

    fn flush_internal(&self, from_timer: bool) {
        let (path, disk) = {
            let mut g = self.inner.lock().unwrap();
            if from_timer {
                g.timer_pending = false;
            }
            if !g.dirty {
                return;
            }
            g.dirty = false;
            (g.file_path.clone(), g.to_disk())
        };
        if let Err(e) = persist_gzip_json(&path, &disk) {
            crate::log_warn!("[userCache] Failed to persist: {e}");
        }
    }

    pub fn save(&self, uid: &str, display_name: &str) {
        self.inner.lock().unwrap().save_global(uid, display_name);
        self.schedule_persist();
    }

    pub fn resolve_by_name(&self, raw_name: &str) -> Option<String> {
        self.inner
            .lock()
            .unwrap()
            .norm_to_uid
            .get(&norm_name(raw_name))
            .cloned()
    }

    pub fn save_for_group(&self, uid: &str, display_name: &str, zalo_id: &str) {
        {
            let mut g = self.inner.lock().unwrap();
            if !g.uid_to_name.contains_key(uid) {
                g.save_global(uid, display_name);
            }
            let prev_group_name = g
                .group_uid_to_name
                .get(zalo_id)
                .and_then(|m| m.get(uid))
                .cloned();
            let name_map = g.group_name_to_uid.entry(zalo_id.to_string()).or_default();
            if let Some(prev) = prev_group_name {
                if prev != display_name {
                    let prev_norm = norm_name(&prev);
                    if name_map.get(&prev_norm).map(String::as_str) == Some(uid) {
                        name_map.remove(&prev_norm);
                    }
                }
            }
            name_map.insert(norm_name(display_name), uid.to_string());
            g.group_uid_to_name
                .entry(zalo_id.to_string())
                .or_default()
                .insert(uid.to_string(), display_name.to_string());
        }
        self.schedule_persist();
    }

    pub fn resolve_by_name_in_group(&self, raw_name: &str, zalo_id: &str) -> Option<String> {
        let norm = norm_name(raw_name);
        let g = self.inner.lock().unwrap();
        g.group_name_to_uid
            .get(zalo_id)
            .and_then(|m| m.get(&norm))
            .cloned()
            .or_else(|| g.norm_to_uid.get(&norm).cloned())
    }

    pub fn get_name(&self, uid: &str) -> Option<String> {
        self.inner.lock().unwrap().uid_to_name.get(uid).cloned()
    }

    pub fn get_name_in_group(&self, uid: &str, zalo_id: &str) -> Option<String> {
        self.inner
            .lock()
            .unwrap()
            .group_uid_to_name
            .get(zalo_id)
            .and_then(|m| m.get(uid))
            .cloned()
    }

    pub fn stats(&self) -> (usize, usize) {
        let g = self.inner.lock().unwrap();
        (g.uid_to_name.len(), g.group_name_to_uid.len())
    }

    pub fn flush(&self) {
        self.flush_internal(false);
    }

    pub fn load_from(&self, path: &Path) {
        let disk = load_user_cache_file(path);
        self.inner.lock().unwrap().apply_disk(disk);
    }

    pub fn save_to(&self, path: &Path) -> anyhow::Result<()> {
        let disk = self.inner.lock().unwrap().to_disk();
        persist_gzip_json(path, &disk)
    }
}

// ── 6. Alias cache ────────────────────────────────────────────────────────────

#[derive(Default)]
struct AliasCacheInner {
    alias_map: HashMap<String, String>,
    alias_norm_to_uid: HashMap<String, String>,
}

pub struct AliasCache {
    inner: Mutex<AliasCacheInner>,
}

static ALIAS_CACHE: LazyLock<AliasCache> = LazyLock::new(AliasCache::new_isolated);

pub fn alias_cache() -> &'static AliasCache {
    &ALIAS_CACHE
}

impl AliasCache {
    pub fn new_isolated() -> Self {
        Self {
            inner: Mutex::new(AliasCacheInner::default()),
        }
    }

    pub fn set_all(&self, items: &[(String, String)]) {
        {
            let mut g = self.inner.lock().unwrap();
            g.alias_map.clear();
            g.alias_norm_to_uid.clear();
        }
        let converted: Vec<(String, Option<String>, Option<String>)> = items
            .iter()
            .map(|(u, a)| (u.clone(), Some(a.clone()), None))
            .collect();
        self.merge(&converted);
    }

    pub fn merge(&self, items: &[(String, Option<String>, Option<String>)]) {
        let mut g = self.inner.lock().unwrap();
        for (user_id, alias, display_name) in items {
            let chosen = alias
                .as_deref()
                .or(display_name.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(name) = chosen {
                if let Some(prev) = g.alias_map.get(user_id).cloned() {
                    if prev != name {
                        let prev_norm = norm_name(&prev);
                        if g.alias_norm_to_uid.get(&prev_norm).map(String::as_str)
                            == Some(user_id.as_str())
                        {
                            g.alias_norm_to_uid.remove(&prev_norm);
                        }
                    }
                }
                g.alias_map.insert(user_id.clone(), name.to_string());
                g.alias_norm_to_uid.insert(norm_name(name), user_id.clone());
            }
        }
    }

    pub fn size(&self) -> usize {
        self.inner.lock().unwrap().alias_map.len()
    }

    pub fn resolve_by_alias(&self, raw_name: &str) -> Option<String> {
        self.inner
            .lock()
            .unwrap()
            .alias_norm_to_uid
            .get(&norm_name(raw_name))
            .cloned()
    }

    pub fn get(&self, user_id: &str) -> Option<String> {
        self.inner.lock().unwrap().alias_map.get(user_id).cloned()
    }

    pub fn label(&self, user_id: &str, real_name: &str) -> String {
        match self.inner.lock().unwrap().alias_map.get(user_id) {
            Some(alias) if alias != real_name => format!("{alias} ({real_name})"),
            _ => real_name.to_string(),
        }
    }
}

// ── 7. Friends cache (5 min TTL) ──────────────────────────────────────────────

const FRIENDS_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ZaloFriend {
    pub user_id: String,
    pub display_name: String,
    pub alias: Option<String>,
}

#[derive(Default)]
struct FriendsCacheInner {
    list: Vec<ZaloFriend>,
    ts: Option<Instant>,
}

pub struct FriendsCache {
    inner: Mutex<FriendsCacheInner>,
}

static FRIENDS_CACHE: LazyLock<FriendsCache> = LazyLock::new(|| FriendsCache {
    inner: Mutex::new(FriendsCacheInner::default()),
});

pub fn friends_cache() -> &'static FriendsCache {
    &FRIENDS_CACHE
}

impl FriendsCache {
    pub fn set(&self, list: Vec<ZaloFriend>) {
        let alias_items: Vec<_> = list
            .iter()
            .filter_map(|f| {
                f.alias
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|a| (f.user_id.clone(), Some(a.to_string()), None))
            })
            .collect();
        {
            let mut g = self.inner.lock().unwrap();
            g.list = list;
            g.ts = Some(Instant::now());
        }
        if !alias_items.is_empty() {
            alias_cache().merge(&alias_items);
        }
    }

    pub fn search(&self, query: &str, limit: usize) -> Vec<ZaloFriend> {
        let q = norm_search(query);
        self.inner
            .lock()
            .unwrap()
            .list
            .iter()
            .filter(|f| {
                let primary = f
                    .alias
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&f.display_name);
                norm_search(primary).contains(&q) || norm_search(&f.display_name).contains(&q)
            })
            .take(limit)
            .cloned()
            .collect()
    }

    pub fn is_fresh(&self) -> bool {
        let g = self.inner.lock().unwrap();
        !g.list.is_empty() && g.ts.map(|t| t.elapsed() < FRIENDS_TTL).unwrap_or(false)
    }

    pub fn get(&self, user_id: &str) -> Option<ZaloFriend> {
        self.inner
            .lock()
            .unwrap()
            .list
            .iter()
            .find(|f| f.user_id == user_id)
            .cloned()
    }

    pub fn stats(&self) -> usize {
        self.inner.lock().unwrap().list.len()
    }
}

// ── 8. Groups cache (5 min TTL) ───────────────────────────────────────────────

const GROUPS_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ZaloGroup {
    pub group_id: String,
    pub name: String,
    pub total_member: usize,
}

#[derive(Default)]
struct GroupsCacheInner {
    list: Vec<ZaloGroup>,
    ts: Option<Instant>,
}

pub struct GroupsCache {
    inner: Mutex<GroupsCacheInner>,
}

static GROUPS_CACHE: LazyLock<GroupsCache> = LazyLock::new(|| GroupsCache {
    inner: Mutex::new(GroupsCacheInner::default()),
});

pub fn groups_cache() -> &'static GroupsCache {
    &GROUPS_CACHE
}

impl GroupsCache {
    pub fn set(&self, list: Vec<ZaloGroup>) {
        let mut g = self.inner.lock().unwrap();
        g.list = list;
        g.ts = Some(Instant::now());
    }

    pub fn search(&self, query: &str, limit: usize) -> Vec<ZaloGroup> {
        let q = norm_search(query);
        self.inner
            .lock()
            .unwrap()
            .list
            .iter()
            .filter(|grp| norm_search(&grp.name).contains(&q))
            .take(limit)
            .cloned()
            .collect()
    }

    pub fn is_fresh(&self) -> bool {
        let g = self.inner.lock().unwrap();
        !g.list.is_empty() && g.ts.map(|t| t.elapsed() < GROUPS_TTL).unwrap_or(false)
    }

    pub fn stats(&self) -> usize {
        self.inner.lock().unwrap().list.len()
    }
}

// ── 9. Sent message store (max 5,000, refcounted sending + 10m expiry) ─────────

const SENT_MAP_MAX: usize = 5_000;
const SENDING_SAFETY_EXPIRY: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone)]
pub struct SentMsgInfo {
    pub msg_ids: Vec<String>,
    pub zalo_id: String,
    pub thread_type: u8,
}

#[derive(Default)]
struct SentMsgStoreInner {
    sent_map: HashMap<i64, SentMsgInfo>,
    sent_by_zalo_id: HashMap<String, i64>,
    sent_key_order: VecDeque<i64>,
    pending_send_convos: HashMap<String, (usize, Instant)>,
}

pub struct SentMsgStore {
    inner: Mutex<SentMsgStoreInner>,
}

static SENT_MSG_STORE: LazyLock<SentMsgStore> = LazyLock::new(SentMsgStore::new_isolated);

pub fn sent_msg_store() -> &'static SentMsgStore {
    &SENT_MSG_STORE
}

impl SentMsgStore {
    pub fn new_isolated() -> Self {
        Self {
            inner: Mutex::new(SentMsgStoreInner::default()),
        }
    }

    pub fn save(&self, tg_msg_id: i64, info: SentMsgInfo) {
        let mut g = self.inner.lock().unwrap();
        if !g.sent_map.contains_key(&tg_msg_id) {
            g.sent_key_order.push_back(tg_msg_id);
            while g.sent_key_order.len() > SENT_MAP_MAX {
                if let Some(oldest) = g.sent_key_order.pop_front() {
                    if let Some(old_info) = g.sent_map.remove(&oldest) {
                        for mid in &old_info.msg_ids {
                            if g.sent_by_zalo_id.get(mid) == Some(&oldest) {
                                g.sent_by_zalo_id.remove(mid);
                            }
                        }
                    }
                }
            }
        }
        if let Some(previous) = g.sent_map.get(&tg_msg_id).cloned() {
            for mid in &previous.msg_ids {
                if g.sent_by_zalo_id.get(mid) == Some(&tg_msg_id) {
                    g.sent_by_zalo_id.remove(mid);
                }
            }
        }
        for mid in &info.msg_ids {
            g.sent_by_zalo_id.insert(mid.clone(), tg_msg_id);
        }
        g.sent_map.insert(tg_msg_id, info);
    }

    pub fn get(&self, tg_msg_id: i64) -> Option<SentMsgInfo> {
        self.inner.lock().unwrap().sent_map.get(&tg_msg_id).cloned()
    }

    pub fn get_by_zalo_msg_id(&self, zalo_msg_id: &str) -> Option<i64> {
        self.inner
            .lock()
            .unwrap()
            .sent_by_zalo_id
            .get(zalo_msg_id)
            .copied()
    }

    pub fn mark_sending(&self, zalo_id: &str) {
        let mut g = self.inner.lock().unwrap();
        let next = g
            .pending_send_convos
            .get(zalo_id)
            .map(|(c, _)| *c + 1)
            .unwrap_or(1);
        g.pending_send_convos
            .insert(zalo_id.to_string(), (next, Instant::now()));
    }

    pub fn unmark_sending(&self, zalo_id: &str) {
        let mut g = self.inner.lock().unwrap();
        match g.pending_send_convos.get(zalo_id).copied() {
            Some((count, ts)) if count > 1 => {
                g.pending_send_convos
                    .insert(zalo_id.to_string(), (count - 1, ts));
            }
            _ => {
                g.pending_send_convos.remove(zalo_id);
            }
        }
    }

    pub fn is_sending_to(&self, zalo_id: &str) -> bool {
        let mut g = self.inner.lock().unwrap();
        let Some(&(count, marked_at)) = g.pending_send_convos.get(zalo_id) else {
            return false;
        };
        if marked_at.elapsed() >= SENDING_SAFETY_EXPIRY {
            g.pending_send_convos.remove(zalo_id);
            return false;
        }
        count > 0
    }

    pub fn stats(&self) -> usize {
        self.inner.lock().unwrap().sent_map.len()
    }
}

// ── 10. Reaction summary store ────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct ReactionSummaryEntry {
    pub summary_tg_msg_id: Option<i64>,
    pub last_sent_text: String,
    pub reactions: HashMap<String, HashMap<String, usize>>,
}

#[derive(Default)]
struct ReactionSummaryInner {
    entries: HashMap<i64, ReactionSummaryEntry>,
    timers: HashMap<i64, JoinHandle<()>>,
}

pub struct ReactionSummaryStore {
    inner: Mutex<ReactionSummaryInner>,
}

static REACTION_SUMMARY_STORE: LazyLock<ReactionSummaryStore> =
    LazyLock::new(ReactionSummaryStore::new_isolated);

pub fn reaction_summary_store() -> &'static ReactionSummaryStore {
    &REACTION_SUMMARY_STORE
}

impl ReactionSummaryStore {
    pub fn new_isolated() -> Self {
        Self {
            inner: Mutex::new(ReactionSummaryInner::default()),
        }
    }

    pub fn upsert(&self, tg_msg_id: i64, emoji: &str, actor_name: &str) -> ReactionSummaryEntry {
        let mut g = self.inner.lock().unwrap();
        if g.entries.len() >= 500 {
            let to_delete: Vec<i64> = g
                .entries
                .iter()
                .filter(|(id, e)| !g.timers.contains_key(*id) && e.summary_tg_msg_id.is_some())
                .map(|(&id, _)| id)
                .take(250)
                .collect();
            for id in to_delete {
                g.entries.remove(&id);
            }
        }
        let entry = g
            .entries
            .entry(tg_msg_id)
            .or_insert_with(|| ReactionSummaryEntry {
                summary_tg_msg_id: None,
                last_sent_text: String::new(),
                reactions: HashMap::new(),
            });
        *entry
            .reactions
            .entry(emoji.to_string())
            .or_default()
            .entry(actor_name.to_string())
            .or_insert(0) += 1;
        entry.clone()
    }

    pub fn get(&self, tg_msg_id: i64) -> Option<ReactionSummaryEntry> {
        self.inner.lock().unwrap().entries.get(&tg_msg_id).cloned()
    }

    pub fn set_summary_msg_id(&self, tg_msg_id: i64, summary_msg_id: i64) {
        if let Some(entry) = self.inner.lock().unwrap().entries.get_mut(&tg_msg_id) {
            entry.summary_tg_msg_id = Some(summary_msg_id);
        }
    }

    pub fn set_last_sent_text(&self, tg_msg_id: i64, text: String) {
        if let Some(entry) = self.inner.lock().unwrap().entries.get_mut(&tg_msg_id) {
            entry.last_sent_text = text;
        }
    }

    pub fn replace_timer(&self, tg_msg_id: i64, handle: Option<JoinHandle<()>>) {
        let mut g = self.inner.lock().unwrap();
        if let Some(old) = g.timers.remove(&tg_msg_id) {
            old.abort();
        }
        if let Some(h) = handle {
            g.timers.insert(tg_msg_id, h);
        }
    }

    pub fn stats(&self) -> usize {
        self.inner.lock().unwrap().entries.len()
    }

    pub fn build_text(&self, entry: &ReactionSummaryEntry) -> String {
        let mut parts = Vec::new();
        for (emoji, actors) in &entry.reactions {
            for (name, &count) in actors {
                parts.push(if count > 1 {
                    format!("{emoji} ×{count} {name}")
                } else {
                    format!("{emoji} {name}")
                });
            }
        }
        parts.join("  ")
    }
}

// ── 11. Reaction echo store (8s TTL) ──────────────────────────────────────────

const REACTION_ECHO_TTL: Duration = Duration::from_secs(8);

pub struct ReactionEchoStore {
    pending: Mutex<HashMap<String, (usize, Instant)>>,
}

static REACTION_ECHO_STORE: LazyLock<ReactionEchoStore> =
    LazyLock::new(ReactionEchoStore::new_isolated);

pub fn reaction_echo_store() -> &'static ReactionEchoStore {
    &REACTION_ECHO_STORE
}

fn reaction_echo_key(zalo_id: &str, target_msg_id: &str, icon: &str) -> String {
    format!("{zalo_id}::{target_msg_id}::{icon}")
}

impl ReactionEchoStore {
    pub fn new_isolated() -> Self {
        Self {
            pending: Mutex::new(HashMap::new()),
        }
    }

    fn prune(map: &mut HashMap<String, (usize, Instant)>, now: Instant) {
        map.retain(|_, (_, ts)| now.duration_since(*ts) <= REACTION_ECHO_TTL);
    }

    fn decrement(map: &mut HashMap<String, (usize, Instant)>, key: &str) {
        if let Some((count, ts)) = map.get(key).copied() {
            if count <= 1 {
                map.remove(key);
            } else {
                map.insert(key.to_string(), (count - 1, ts));
            }
        }
    }

    pub fn mark(&self, zalo_id: &str, target_msg_id: &str, icon: &str) {
        let now = Instant::now();
        let mut g = self.pending.lock().unwrap();
        Self::prune(&mut g, now);
        let key = reaction_echo_key(zalo_id, target_msg_id, icon);
        let next = g.get(&key).map(|(c, _)| *c + 1).unwrap_or(1);
        g.insert(key, (next, now));
    }

    pub fn consume(&self, zalo_id: &str, target_msg_id: &str, icon: &str) -> bool {
        let now = Instant::now();
        let mut g = self.pending.lock().unwrap();
        Self::prune(&mut g, now);
        let key = reaction_echo_key(zalo_id, target_msg_id, icon);
        if !g.contains_key(&key) {
            return false;
        }
        Self::decrement(&mut g, &key);
        true
    }

    pub fn cancel(&self, zalo_id: &str, target_msg_id: &str, icon: &str) {
        let now = Instant::now();
        let mut g = self.pending.lock().unwrap();
        Self::prune(&mut g, now);
        Self::decrement(&mut g, &reaction_echo_key(zalo_id, target_msg_id, icon));
    }
}

// ── 12. Reaction event dedupe store ───────────────────────────────────────────

const REACTION_EVENT_DEDUPE_TTL: Duration = Duration::from_secs(15);
const REACTION_EVENT_DEDUPE_MAX: usize = 20_000;
const REACTION_ACTION_MAX: usize = 50_000;

#[derive(Default)]
struct ReactionEventDedupeInner {
    recent_events: HashMap<String, Instant>,
    recent_order: VecDeque<(String, Instant)>,
    seen_actions: HashSet<String>,
    seen_action_order: VecDeque<String>,
}

pub struct ReactionEventDedupeStore {
    inner: Mutex<ReactionEventDedupeInner>,
}

static REACTION_EVENT_DEDUPE_STORE: LazyLock<ReactionEventDedupeStore> =
    LazyLock::new(ReactionEventDedupeStore::new_isolated);

pub fn reaction_event_dedupe_store() -> &'static ReactionEventDedupeStore {
    &REACTION_EVENT_DEDUPE_STORE
}

fn normalize_reaction_name(input: &str) -> String {
    input
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn normalize_reaction_msg_ids(ids: &[String]) -> Vec<String> {
    let mut set = HashSet::new();
    let mut out: Vec<String> = ids
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && set.insert((*s).to_string()))
        .map(str::to_string)
        .collect();
    out.sort();
    out
}

impl ReactionEventDedupeStore {
    pub fn new_isolated() -> Self {
        Self {
            inner: Mutex::new(ReactionEventDedupeInner::default()),
        }
    }

    fn prune_recent(g: &mut ReactionEventDedupeInner, now: Instant) {
        g.recent_events
            .retain(|_, ts| now.duration_since(*ts) <= REACTION_EVENT_DEDUPE_TTL);
        while g.recent_events.len() > REACTION_EVENT_DEDUPE_MAX {
            let Some((k, ts)) = g.recent_order.pop_front() else {
                break;
            };
            if g.recent_events.get(&k) == Some(&ts) {
                g.recent_events.remove(&k);
            }
        }
    }

    fn mark_recent(&self, key: String) -> bool {
        let now = Instant::now();
        let mut g = self.inner.lock().unwrap();
        Self::prune_recent(&mut g, now);
        if let Some(&seen_at) = g.recent_events.get(&key) {
            if now.duration_since(seen_at) <= REACTION_EVENT_DEDUPE_TTL {
                return true;
            }
        }
        g.recent_events.insert(key.clone(), now);
        g.recent_order.push_back((key, now));
        false
    }

    fn mark_action(&self, action_id: &str) -> bool {
        let mut g = self.inner.lock().unwrap();
        if g.seen_actions.contains(action_id) {
            return true;
        }
        if g.seen_actions.len() >= REACTION_ACTION_MAX {
            while let Some(oldest) = g.seen_action_order.pop_front() {
                if g.seen_actions.remove(&oldest) {
                    break;
                }
            }
        }
        g.seen_actions.insert(action_id.to_string());
        g.seen_action_order.push_back(action_id.to_string());
        false
    }

    pub fn is_duplicate_zalo_inbound(
        &self,
        zalo_id: &str,
        target_msg_ids: &[String],
        icon: &str,
        actor_uid: Option<&str>,
        actor_name: Option<&str>,
        action_id: Option<&str>,
    ) -> bool {
        if let Some(aid) = action_id.map(str::trim).filter(|s| !s.is_empty()) {
            return self.mark_action(aid);
        }
        let target_key = normalize_reaction_msg_ids(target_msg_ids).join("|");
        if target_key.is_empty() {
            return false;
        }
        let actor_key = actor_uid
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                actor_name
                    .map(normalize_reaction_name)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| "unknown".to_string());
        self.mark_recent(format!(
            "zalo-in::{}::{target_key}::{}::{actor_key}",
            zalo_id.trim(),
            icon.trim()
        ))
    }

    pub fn is_duplicate_tg_outbound(
        &self,
        chat_id: i64,
        message_id: i64,
        actor_id: &str,
        emoji: &str,
    ) -> bool {
        self.mark_recent(format!(
            "tg-out::{chat_id}::{message_id}::{}::{}",
            actor_id.trim(),
            emoji.trim()
        ))
    }

    pub fn stats(&self) -> usize {
        let now = Instant::now();
        let mut g = self.inner.lock().unwrap();
        Self::prune_recent(&mut g, now);
        g.recent_events.len()
    }
}

// ── 13a. TG media group buffer (1s debounce) ──────────────────────────────────

#[derive(Debug, Clone)]
pub struct CaptionMention {
    pub pos: usize,
    pub uid: String,
    pub len: usize,
}

#[derive(Debug, Clone)]
pub struct MediaGroupItem {
    pub file_id: String,
    pub fname: String,
    pub file_size: Option<u64>,
    pub caption: Option<String>,
    pub caption_mentions: Vec<CaptionMention>,
    pub tg_msg_id: Option<i64>,
    pub is_video: bool,
    pub video_width: Option<u32>,
    pub video_height: Option<u32>,
    pub video_duration: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct MediaGroupMeta {
    pub topic_id: i64,
    pub zalo_id: String,
    pub thread_type: u8,
    pub reply_to_msg_id: Option<i64>,
}

struct MediaGroupBuffer {
    timer: JoinHandle<()>,
    items: Vec<MediaGroupItem>,
    meta: MediaGroupMeta,
}

pub struct MediaGroupStore {
    buffers: Arc<Mutex<HashMap<String, MediaGroupBuffer>>>,
}

static MEDIA_GROUP_STORE: LazyLock<MediaGroupStore> = LazyLock::new(|| MediaGroupStore {
    buffers: Arc::new(Mutex::new(HashMap::new())),
});

pub fn media_group_store() -> &'static MediaGroupStore {
    &MEDIA_GROUP_STORE
}

impl MediaGroupStore {
    pub fn add<F, Fut>(
        &self,
        group_id: String,
        item: MediaGroupItem,
        meta: MediaGroupMeta,
        on_flush: F,
    ) where
        F: FnOnce(Vec<MediaGroupItem>, MediaGroupMeta) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let mut g = self.buffers.lock().unwrap();
        let (items, chosen_meta) = if let Some(prev) = g.remove(&group_id) {
            prev.timer.abort();
            let mut items = prev.items;
            items.push(item);
            (items, prev.meta)
        } else {
            (vec![item], meta)
        };
        let buffers = Arc::clone(&self.buffers);
        let gid = group_id.clone();
        let timer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1_000)).await;
            let buf = buffers.lock().unwrap().remove(&gid);
            if let Some(buf) = buf {
                on_flush(buf.items, buf.meta).await;
            }
        });
        g.insert(
            group_id,
            MediaGroupBuffer {
                timer,
                items,
                meta: chosen_meta,
            },
        );
    }
}

// ── 13b. Zalo album buffer (600ms debounce + URL/fallback dedupe) ─────────────

#[derive(Debug, Clone)]
pub struct ZaloAlbumItem {
    pub url: String,
    pub fallback_urls: Vec<String>,
    pub msg_ids: Vec<String>,
    pub zalo_quote: Option<ZaloQuoteData>,
}

#[derive(Debug, Clone)]
pub struct ZaloAlbumMeta {
    pub sender_name: String,
    pub topic_id: i64,
    pub tg_base: Value,
    pub zalo_quote: Option<ZaloQuoteData>,
}

#[derive(Debug, Clone)]
pub struct ZaloAlbumBatch {
    pub items: Vec<ZaloAlbumItem>,
    pub sender_name: String,
    pub topic_id: i64,
    pub tg_base: Value,
    pub caption: Option<String>,
}

struct ZaloAlbumBuffer {
    timer: JoinHandle<()>,
    items: Vec<ZaloAlbumItem>,
    sender_name: String,
    topic_id: i64,
    tg_base: Value,
    caption: Option<String>,
}

pub struct ZaloAlbumStore {
    buffers: Arc<Mutex<HashMap<String, ZaloAlbumBuffer>>>,
}

static ZALO_ALBUM_STORE: LazyLock<ZaloAlbumStore> = LazyLock::new(|| ZaloAlbumStore {
    buffers: Arc::new(Mutex::new(HashMap::new())),
});

pub fn zalo_album_store() -> &'static ZaloAlbumStore {
    &ZALO_ALBUM_STORE
}

fn dedup_fallbacks(fallback_urls: &[String], exclude: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    fallback_urls
        .iter()
        .map(|c| c.trim())
        .filter(|c| !c.is_empty() && *c != exclude && seen.insert((*c).to_string()))
        .map(str::to_string)
        .collect()
}

impl ZaloAlbumStore {
    #[allow(clippy::too_many_arguments)]
    pub fn add<F, Fut>(
        &self,
        key: String,
        url: String,
        msg_ids: Vec<String>,
        caption: Option<String>,
        meta: ZaloAlbumMeta,
        fallback_urls: Vec<String>,
        on_flush: F,
    ) where
        F: FnOnce(ZaloAlbumBatch) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let unique_fallbacks = dedup_fallbacks(&fallback_urls, &url);
        let mut g = self.buffers.lock().unwrap();
        let (items, sender_name, topic_id, tg_base, chosen_caption) =
            if let Some(mut existing) = g.remove(&key) {
                existing.timer.abort();
                let mut incoming: HashSet<&str> = HashSet::new();
                incoming.insert(url.as_str());
                for fb in &unique_fallbacks {
                    incoming.insert(fb.as_str());
                }
                if let Some(dup) = existing.items.iter_mut().find(|item| {
                    incoming.contains(item.url.as_str())
                        || item
                            .fallback_urls
                            .iter()
                            .any(|c| incoming.contains(c.as_str()))
                }) {
                    dup.msg_ids.extend(msg_ids);
                    let mut seen = HashSet::new();
                    dup.fallback_urls = dup
                        .fallback_urls
                        .iter()
                        .chain(std::iter::once(&url))
                        .chain(unique_fallbacks.iter())
                        .filter(|c| *c != &dup.url && seen.insert((*c).clone()))
                        .cloned()
                        .collect();
                } else {
                    existing.items.push(ZaloAlbumItem {
                        url,
                        fallback_urls: unique_fallbacks,
                        msg_ids,
                        zalo_quote: meta.zalo_quote,
                    });
                }
                if existing.caption.is_none() {
                    existing.caption = caption.filter(|c| !c.is_empty());
                }
                (
                    existing.items,
                    existing.sender_name,
                    existing.topic_id,
                    existing.tg_base,
                    existing.caption,
                )
            } else {
                let item = ZaloAlbumItem {
                    url,
                    fallback_urls: unique_fallbacks,
                    msg_ids,
                    zalo_quote: meta.zalo_quote,
                };
                (
                    vec![item],
                    meta.sender_name,
                    meta.topic_id,
                    meta.tg_base,
                    caption,
                )
            };

        let buffers = Arc::clone(&self.buffers);
        let k = key.clone();
        let timer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(600)).await;
            let buf = buffers.lock().unwrap().remove(&k);
            if let Some(buf) = buf {
                on_flush(ZaloAlbumBatch {
                    items: buf.items,
                    sender_name: buf.sender_name,
                    topic_id: buf.topic_id,
                    tg_base: buf.tg_base,
                    caption: buf.caption,
                })
                .await;
            }
        });
        g.insert(
            key,
            ZaloAlbumBuffer {
                timer,
                items,
                sender_name,
                topic_id,
                tg_base,
                caption: chosen_caption,
            },
        );
    }
}

// ── 13c. Poll store (polls.json.gz) ───────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PollOptionEntry {
    pub option_id: i64,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PollEntry {
    pub poll_id: i64,
    pub zalo_group_id: String,
    pub tg_poll_msg_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tg_orig_poll_msg_id: Option<i64>,
    #[serde(rename = "tgPollUUID")]
    pub tg_poll_uuid: String,
    pub tg_score_msg_id: i64,
    pub tg_thread_id: i64,
    pub options: Vec<PollOptionEntry>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct PollStoreDisk {
    #[serde(default)]
    entries: Vec<PollEntry>,
}

struct PollStoreInner {
    file_path: PathBuf,
    by_zalo_id: HashMap<i64, PollEntry>,
    by_tg_id: HashMap<i64, i64>,
    by_uuid: HashMap<String, i64>,
    dirty: bool,
    timer_pending: bool,
}

impl PollStoreInner {
    fn new(file_path: PathBuf) -> Self {
        Self {
            file_path,
            by_zalo_id: HashMap::new(),
            by_tg_id: HashMap::new(),
            by_uuid: HashMap::new(),
            dirty: false,
            timer_pending: false,
        }
    }

    fn apply_disk(&mut self, disk: PollStoreDisk) {
        self.by_zalo_id.clear();
        self.by_tg_id.clear();
        self.by_uuid.clear();
        self.dirty = false;
        for entry in disk.entries {
            self.by_tg_id.insert(entry.tg_poll_msg_id, entry.poll_id);
            self.by_uuid
                .insert(entry.tg_poll_uuid.clone(), entry.poll_id);
            self.by_zalo_id.insert(entry.poll_id, entry);
        }
    }

    fn to_disk(&self) -> PollStoreDisk {
        PollStoreDisk {
            entries: self.by_zalo_id.values().cloned().collect(),
        }
    }
}

fn load_poll_file(path: &Path) -> PollStoreDisk {
    if !path.exists() {
        return PollStoreDisk::default();
    }
    std::fs::read(path)
        .ok()
        .and_then(|raw| maybe_gunzip(&raw).ok())
        .and_then(|plain| serde_json::from_slice::<PollStoreDisk>(&plain).ok())
        .unwrap_or_default()
}

pub struct PollStore {
    inner: Mutex<PollStoreInner>,
}

static POLL_STORE: LazyLock<PollStore> =
    LazyLock::new(|| PollStore::new_with_path(crate::config::get().data_dir.join("polls.json.gz")));

pub fn poll_store() -> &'static PollStore {
    &POLL_STORE
}

impl PollStore {
    pub fn new_with_path(path: PathBuf) -> Self {
        let disk = load_poll_file(&path);
        let mut inner = PollStoreInner::new(path);
        inner.apply_disk(disk);
        Self {
            inner: Mutex::new(inner),
        }
    }

    fn schedule_persist(&self) {
        let should_spawn = {
            let mut g = self.inner.lock().unwrap();
            g.dirty = true;
            if g.timer_pending {
                false
            } else {
                g.timer_pending = true;
                true
            }
        };
        if should_spawn && std::ptr::eq(self, poll_store()) {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async {
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                    poll_store().flush_internal(true);
                });
            }
        }
    }

    fn flush_internal(&self, from_timer: bool) {
        let (path, disk) = {
            let mut g = self.inner.lock().unwrap();
            if from_timer {
                g.timer_pending = false;
            }
            if !g.dirty {
                return;
            }
            g.dirty = false;
            (g.file_path.clone(), g.to_disk())
        };
        if let Err(e) = persist_gzip_json(&path, &disk) {
            crate::log_warn!("[pollStore] Failed to persist: {e}");
        }
    }

    pub fn save(&self, entry: PollEntry) {
        {
            let mut g = self.inner.lock().unwrap();
            if let Some(prev) = g.by_zalo_id.get(&entry.poll_id).cloned() {
                if g.by_tg_id.get(&prev.tg_poll_msg_id) == Some(&prev.poll_id) {
                    g.by_tg_id.remove(&prev.tg_poll_msg_id);
                }
                if g.by_uuid.get(&prev.tg_poll_uuid) == Some(&prev.poll_id) {
                    g.by_uuid.remove(&prev.tg_poll_uuid);
                }
            }
            g.by_tg_id.insert(entry.tg_poll_msg_id, entry.poll_id);
            g.by_uuid.insert(entry.tg_poll_uuid.clone(), entry.poll_id);
            g.by_zalo_id.insert(entry.poll_id, entry);
        }
        self.schedule_persist();
    }

    pub fn get_by_poll_id(&self, poll_id: i64) -> Option<PollEntry> {
        self.inner.lock().unwrap().by_zalo_id.get(&poll_id).cloned()
    }

    pub fn get_by_tg_msg_id(&self, tg_msg_id: i64) -> Option<PollEntry> {
        let g = self.inner.lock().unwrap();
        g.by_zalo_id.get(g.by_tg_id.get(&tg_msg_id)?).cloned()
    }

    pub fn get_by_tg_poll_uuid(&self, uuid: &str) -> Option<PollEntry> {
        let g = self.inner.lock().unwrap();
        g.by_zalo_id.get(g.by_uuid.get(uuid)?).cloned()
    }

    pub fn update_score_msg(&self, poll_id: i64, new_msg_id: i64) {
        let updated = {
            let mut g = self.inner.lock().unwrap();
            if let Some(e) = g.by_zalo_id.get_mut(&poll_id) {
                e.tg_score_msg_id = new_msg_id;
                true
            } else {
                false
            }
        };
        if updated {
            self.schedule_persist();
        }
    }

    pub fn flush(&self) {
        self.flush_internal(false);
    }

    pub fn load_from(&self, path: &Path) {
        let disk = load_poll_file(path);
        self.inner.lock().unwrap().apply_disk(disk);
    }

    pub fn save_to(&self, path: &Path) -> anyhow::Result<()> {
        let disk = self.inner.lock().unwrap().to_disk();
        persist_gzip_json(path, &disk)
    }
}

pub fn flush_all() {
    msg_store().flush();
    user_cache().flush();
    poll_store().flush();
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(tag: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let s = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let d =
            std::env::temp_dir().join(format!("zalo-tg-store-{tag}-{}-{s}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        d
    }

    fn sample_quote(id: &str, zalo_id: &str, thread_type: u8) -> ZaloQuoteData {
        ZaloQuoteData {
            msg_id: id.into(),
            cli_msg_id: format!("{id}-cli"),
            uid_from: "user-a".into(),
            ts: "1".into(),
            msg_type: "webchat".into(),
            content: Value::String("hello".into()),
            ttl: 0,
            zalo_id: zalo_id.into(),
            thread_type,
        }
    }

    #[test]
    fn topic_store_keeps_one_to_one_and_recovers_from_malformed_json() {
        let dir = temp_dir("topics");
        let path = dir.join("topics.json");
        let st = TopicStore::new_with_path(path.clone());

        st.set(TopicEntry {
            topic_id: 9101,
            zalo_id: "za".into(),
            r#type: 0,
            name: "A".into(),
        });
        st.set(TopicEntry {
            topic_id: 9101,
            zalo_id: "zb".into(),
            r#type: 0,
            name: "B".into(),
        });
        assert_eq!(st.get_topic_by_zalo("za", 0), None);
        assert_eq!(st.get_topic_by_zalo("zb", 0), Some(9101));

        st.set(TopicEntry {
            topic_id: 9102,
            zalo_id: "zb".into(),
            r#type: 0,
            name: "B2".into(),
        });
        assert_eq!(st.get_entry_by_topic(9101), None);
        assert_eq!(st.get_entry_by_topic(9102).unwrap().name, "B2");

        st.set(TopicEntry {
            topic_id: 9103,
            zalo_id: "group-x".into(),
            r#type: 1,
            name: "Old".into(),
        });
        st.update_name(9103, "New");
        assert_eq!(st.get_entry_by_topic(9103).unwrap().name, "New");
        assert_eq!(st.remove(9103).unwrap().zalo_id, "group-x");
        assert_eq!(st.get_entry_by_topic(9103), None);
        assert_eq!(st.get_topic_by_zalo("group-x", 1), None);

        std::fs::write(&path, "{broken").unwrap();
        st.reload();
        assert!(st.all().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn msg_store_sentinel_remap_echo_and_gzip_roundtrip() {
        let dir = temp_dir("msg");
        let path = dir.join("msg-map.json");
        let ms = MsgStore::new_with_path(path.clone());

        let before = ms.stats();
        ms.save(
            9201,
            &["0".into(), "".into(), "m-9201".into(), "m-9201".into()],
            sample_quote("m-9201", "thread-a", 0),
        );
        let after = ms.stats();
        assert_eq!(ms.get_tg_msg_id("0"), None);
        assert_eq!(ms.get_tg_msg_id("m-9201"), Some(9201));
        assert_eq!(after.0, before.0 + 1);
        assert_eq!(after.1, before.1 + 1);

        ms.save(
            9202,
            &["shared-remap".into()],
            sample_quote("old", "thread-a", 0),
        );
        ms.save(
            9203,
            &["shared-remap".into()],
            sample_quote("new", "thread-a", 0),
        );
        assert_eq!(ms.get_tg_msg_id("shared-remap"), Some(9203));
        assert_eq!(ms.get_quote(9202), None);
        assert_eq!(ms.get_quote(9203).unwrap().msg_id, "new");

        ms.save(
            9204,
            &["echo-id".into()],
            sample_quote("placeholder", "group-echo", 1),
        );
        ms.update_quote_from_echo(
            9204,
            Some("real-id".into()),
            Some("real-cli".into()),
            Some("chat.photo".into()),
            Some(json!({ "href": "https://x" })),
            None,
            None,
        );
        let patched = ms.get_quote(9204).unwrap();
        assert_eq!(patched.msg_id, "real-id");
        assert_eq!(patched.cli_msg_id, "real-cli");
        assert_eq!(patched.msg_type, "chat.photo");
        assert_eq!(patched.zalo_id, "group-echo");

        ms.flush();
        assert_eq!(&std::fs::read(&path).unwrap()[..2], &[0x1F, 0x8B]);

        let ms2 = MsgStore::new_with_path(path);
        assert_eq!(ms2.get_tg_msg_id("m-9201"), Some(9201));
        assert_eq!(ms2.get_quote(9204).unwrap().msg_id, "real-id");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_cache_vietnamese_normalization_and_group_isolation() {
        let dir = temp_dir("uc");
        let uc = UserCache::new_with_path(dir.join("user-cache.json.gz"));

        uc.save("u-store-1", "Đặng Mỹ Linh");
        assert_eq!(
            uc.resolve_by_name("dang my linh").as_deref(),
            Some("u-store-1")
        );
        assert_eq!(
            uc.resolve_by_name("ĐẶNG   MỸ LINH").as_deref(),
            Some("u-store-1")
        );

        uc.save("u-store-2", "Tên Cũ");
        uc.save("u-store-2", "Tên Mới");
        assert_eq!(uc.resolve_by_name("Tên Cũ"), None);
        assert_eq!(uc.resolve_by_name("Tên Mới").as_deref(), Some("u-store-2"));

        uc.save("u-store-3", "Tên toàn cục");
        uc.save_for_group("u-store-3", "Biệt danh cũ", "g-store");
        uc.save_for_group("u-store-3", "Biệt danh mới", "g-store");
        assert_eq!(uc.resolve_by_name_in_group("Biệt danh cũ", "g-store"), None);
        assert_eq!(
            uc.resolve_by_name_in_group("Biệt danh mới", "g-store")
                .as_deref(),
            Some("u-store-3")
        );
        assert_eq!(
            uc.get_name_in_group("u-store-3", "g-store").as_deref(),
            Some("Biệt danh mới")
        );

        uc.save("u-store-4", "Tên danh bạ");
        uc.save_for_group("u-store-4", "Tên trong nhóm", "g-store-2");
        assert_eq!(uc.get_name("u-store-4").as_deref(), Some("Tên danh bạ"));
        assert_eq!(
            uc.get_name_in_group("u-store-4", "g-store-2").as_deref(),
            Some("Tên trong nhóm")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn alias_friends_and_groups_caches() {
        let ac = AliasCache::new_isolated();
        ac.merge(&[("alias-u".into(), Some("Alias Cũ".into()), None)]);
        ac.merge(&[("alias-u".into(), Some("Alias Mới".into()), None)]);
        assert_eq!(ac.resolve_by_alias("Alias Cũ"), None);
        assert_eq!(ac.resolve_by_alias("alias moi").as_deref(), Some("alias-u"));
        assert_eq!(ac.label("alias-u", "Tên thật"), "Alias Mới (Tên thật)");

        friends_cache().set(vec![
            ZaloFriend {
                user_id: "f1".into(),
                display_name: "Nguyễn Văn A".into(),
                alias: Some("Anh Cả".into()),
            },
            ZaloFriend {
                user_id: "f2".into(),
                display_name: "Trần Thị B".into(),
                alias: None,
            },
        ]);
        assert_eq!(friends_cache().search("anh ca", 10)[0].user_id, "f1");
        assert_eq!(friends_cache().search("tran thi", 10)[0].user_id, "f2");
        assert_eq!(
            friends_cache().get("f2").unwrap().display_name,
            "Trần Thị B"
        );
        assert!(friends_cache().is_fresh());

        groups_cache().set(vec![
            ZaloGroup {
                group_id: "g1".into(),
                name: "Nhóm Một".into(),
                total_member: 2,
            },
            ZaloGroup {
                group_id: "g2".into(),
                name: "Nhóm Hai".into(),
                total_member: 3,
            },
        ]);
        let found: Vec<String> = groups_cache()
            .search("nhom", 1)
            .into_iter()
            .map(|g| g.group_id)
            .collect();
        assert_eq!(found, vec!["g1"]);
        assert!(groups_cache().is_fresh());
    }

    #[test]
    fn sent_msg_reactions_and_recall_stores() {
        let sm = SentMsgStore::new_isolated();
        sm.save(
            9301,
            SentMsgInfo {
                msg_ids: vec!["z-old".into()],
                zalo_id: "peer".into(),
                thread_type: 0,
            },
        );
        sm.save(
            9301,
            SentMsgInfo {
                msg_ids: vec!["z-new".into()],
                zalo_id: "peer".into(),
                thread_type: 0,
            },
        );
        assert_eq!(sm.get_by_zalo_msg_id("z-old"), None);
        assert_eq!(sm.get_by_zalo_msg_id("z-new"), Some(9301));

        sm.mark_sending("peer-concurrent");
        sm.mark_sending("peer-concurrent");
        sm.unmark_sending("peer-concurrent");
        assert!(sm.is_sending_to("peer-concurrent"));
        sm.unmark_sending("peer-concurrent");
        assert!(!sm.is_sending_to("peer-concurrent"));

        let re = ReactionEchoStore::new_isolated();
        re.mark("g", "m", "/-heart");
        re.mark("g", "m", "/-heart");
        assert!(re.consume("g", "m", "/-heart"));
        assert!(re.consume("g", "m", "/-heart"));
        assert!(!re.consume("g", "m", "/-heart"));

        let dedupe = ReactionEventDedupeStore::new_isolated();
        assert!(!dedupe.is_duplicate_zalo_inbound(
            "g-dedupe",
            &["b".into(), "a".into(), "a".into()],
            "/-heart",
            None,
            Some("  Nguyễn   A "),
            None
        ));
        assert!(dedupe.is_duplicate_zalo_inbound(
            "g-dedupe",
            &["a".into(), "b".into()],
            "/-heart",
            None,
            Some("nguyễn a"),
            None
        ));
        assert!(!dedupe.is_duplicate_zalo_inbound(
            "g",
            &["m".into()],
            "/-heart",
            None,
            None,
            Some("act-1")
        ));
        assert!(!dedupe.is_duplicate_zalo_inbound(
            "g",
            &["m".into()],
            "/-heart",
            None,
            None,
            Some("act-2")
        ));
        assert!(dedupe.is_duplicate_zalo_inbound(
            "g",
            &["m".into()],
            "/-heart",
            None,
            None,
            Some("act-1")
        ));

        let rs = ReactionSummaryStore::new_isolated();
        rs.upsert(9402, "❤️", "Alice");
        rs.upsert(9402, "❤️", "Alice");
        rs.upsert(9402, "❤️", "Alice");
        let entry = rs.upsert(9402, "👍", "Alice");
        let text = rs.build_text(&entry);
        assert!(text.contains("❤️ ×3 Alice") && text.contains("👍 Alice"));

        let rn = RecallNotifiedStore::new_isolated();
        assert!(rn.mark_if_first("recall-1"));
        assert!(!rn.mark_if_first("recall-1"));
        assert!(rn.mark_if_first("recall-2"));
        rn.unmark("recall-1");
        assert!(rn.mark_if_first("recall-1"));
        assert!(!rn.mark_if_first("recall-1"));
    }

    #[test]
    fn poll_store_replaces_stale_indexes() {
        let dir = temp_dir("polls");
        let ps = PollStore::new_with_path(dir.join("polls.json.gz"));
        ps.save(PollEntry {
            poll_id: 9501,
            zalo_group_id: "g".into(),
            tg_poll_msg_id: 9511,
            tg_orig_poll_msg_id: None,
            tg_poll_uuid: "uuid-old".into(),
            tg_score_msg_id: 9521,
            tg_thread_id: 9531,
            options: vec![PollOptionEntry {
                option_id: 1,
                content: "A".into(),
            }],
        });
        ps.save(PollEntry {
            poll_id: 9501,
            zalo_group_id: "g".into(),
            tg_poll_msg_id: 9512,
            tg_orig_poll_msg_id: None,
            tg_poll_uuid: "uuid-new".into(),
            tg_score_msg_id: 9522,
            tg_thread_id: 9531,
            options: vec![PollOptionEntry {
                option_id: 1,
                content: "A".into(),
            }],
        });
        assert_eq!(ps.get_by_tg_msg_id(9511), None);
        assert_eq!(ps.get_by_tg_poll_uuid("uuid-old"), None);
        assert_eq!(ps.get_by_tg_msg_id(9512).unwrap().poll_id, 9501);
        assert_eq!(ps.get_by_tg_poll_uuid("uuid-new").unwrap().poll_id, 9501);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn zalo_album_and_media_group_debounce_and_dedupe() {
        let flushed: Arc<Mutex<Vec<ZaloAlbumBatch>>> = Arc::new(Mutex::new(Vec::new()));
        let meta = ZaloAlbumMeta {
            sender_name: "Tester".into(),
            topic_id: 47,
            tg_base: json!({ "message_thread_id": 47 }),
            zalo_quote: None,
        };
        for (url, id) in [("url-1", "m1"), ("url-2", "m2"), ("url-3", "m3")] {
            let f = Arc::clone(&flushed);
            zalo_album_store().add(
                "g:u:rust".into(),
                url.into(),
                vec![id.into()],
                None,
                meta.clone(),
                vec![],
                move |b| async move {
                    f.lock().unwrap().push(b);
                },
            );
        }

        let renewed: Arc<Mutex<Option<ZaloAlbumBatch>>> = Arc::new(Mutex::new(None));
        let (r1, r2) = (Arc::clone(&renewed), Arc::clone(&renewed));
        zalo_album_store().add(
            "g:u:renewed:rust".into(),
            "hd-old".into(),
            vec!["m1".into()],
            None,
            meta.clone(),
            vec!["normal".into()],
            move |b| async move {
                *r1.lock().unwrap() = Some(b);
            },
        );
        zalo_album_store().add(
            "g:u:renewed:rust".into(),
            "hd-new".into(),
            vec!["m2".into()],
            None,
            meta,
            vec!["normal".into()],
            move |b| async move {
                *r2.lock().unwrap() = Some(b);
            },
        );

        tokio::time::sleep(Duration::from_millis(750)).await;
        {
            let f = flushed.lock().unwrap();
            assert_eq!(f.len(), 1);
            assert_eq!(
                f[0].items
                    .iter()
                    .map(|i| i.url.as_str())
                    .collect::<Vec<_>>(),
                vec!["url-1", "url-2", "url-3"]
            );
        }
        let ren = renewed.lock().unwrap().clone().unwrap();
        assert_eq!(ren.items.len(), 1);
        assert_eq!(ren.items[0].msg_ids, vec!["m1", "m2"]);
        assert_eq!(ren.items[0].fallback_urls, vec!["normal", "hd-new"]);

        let batches: Arc<Mutex<Vec<Vec<MediaGroupItem>>>> = Arc::new(Mutex::new(Vec::new()));
        let mg_meta = MediaGroupMeta {
            topic_id: 49,
            zalo_id: "z49".into(),
            thread_type: 1,
            reply_to_msg_id: None,
        };
        let (b1, b2) = (Arc::clone(&batches), Arc::clone(&batches));
        media_group_store().add(
            "tg-album-rust".into(),
            MediaGroupItem {
                file_id: "photo".into(),
                fname: "p.jpg".into(),
                file_size: None,
                caption: None,
                caption_mentions: vec![],
                tg_msg_id: None,
                is_video: false,
                video_width: None,
                video_height: None,
                video_duration: None,
            },
            mg_meta.clone(),
            move |items, _| async move {
                b1.lock().unwrap().push(items);
            },
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        media_group_store().add(
            "tg-album-rust".into(),
            MediaGroupItem {
                file_id: "video".into(),
                fname: "v.mp4".into(),
                file_size: None,
                caption: None,
                caption_mentions: vec![],
                tg_msg_id: None,
                is_video: true,
                video_width: None,
                video_height: None,
                video_duration: None,
            },
            mg_meta,
            move |items, _| async move {
                b2.lock().unwrap().push(items);
            },
        );
        tokio::time::sleep(Duration::from_millis(1_150)).await;
        let b = batches.lock().unwrap();
        assert_eq!(b.len(), 1);
        assert_eq!(
            b[0].iter().map(|i| i.file_id.as_str()).collect::<Vec<_>>(),
            vec!["photo", "video"]
        );
    }

    #[test]
    fn real_data_round_trip_compatibility() {
        let src_dir = Path::new("/home/opc/zalo-tg/data");
        if !src_dir.exists() {
            return;
        }
        let work_dir = temp_dir("real-rt");
        let copy_dir = work_dir.join("copy");
        let saved_dir = work_dir.join("saved");
        std::fs::create_dir_all(&copy_dir).unwrap();
        std::fs::create_dir_all(&saved_dir).unwrap();

        for name in [
            "topics.json",
            "msg-map.json",
            "user-cache.json.gz",
            "polls.json.gz",
        ] {
            let src = src_dir.join(name);
            if src.exists() {
                std::fs::copy(&src, copy_dir.join(name)).unwrap();
            }
        }

        if copy_dir.join("topics.json").exists() {
            let t1 = TopicStore::new_with_path(work_dir.join("empty-topics.json"));
            t1.load_from(&copy_dir.join("topics.json"));
            let out = saved_dir.join("topics.json");
            t1.save_to(&out).unwrap();
            let t2 = TopicStore::new_with_path(work_dir.join("empty-topics2.json"));
            t2.load_from(&out);
            assert_eq!(t1.stats().0, t2.stats().0);
            assert_eq!(t1.all(), t2.all());
        }
        if copy_dir.join("msg-map.json").exists() {
            let m1 = MsgStore::new_with_path(work_dir.join("empty-msg.json"));
            m1.load_from(&copy_dir.join("msg-map.json"));
            let out = saved_dir.join("msg-map.json");
            m1.save_to(&out).unwrap();
            let m2 = MsgStore::new_with_path(work_dir.join("empty-msg2.json"));
            m2.load_from(&out);
            assert_eq!(m1.stats(), m2.stats());
            assert!(m1.stats().0 > 0);
        }
        if copy_dir.join("user-cache.json.gz").exists() {
            let u1 = UserCache::new_with_path(work_dir.join("empty-uc.json.gz"));
            u1.load_from(&copy_dir.join("user-cache.json.gz"));
            let out = saved_dir.join("user-cache.json.gz");
            u1.save_to(&out).unwrap();
            let u2 = UserCache::new_with_path(work_dir.join("empty-uc2.json.gz"));
            u2.load_from(&out);
            assert_eq!(u1.stats(), u2.stats());
            assert!(u1.stats().0 > 0);
        }
        if copy_dir.join("polls.json.gz").exists() {
            let p1 = PollStore::new_with_path(work_dir.join("empty-polls.json.gz"));
            p1.load_from(&copy_dir.join("polls.json.gz"));
            let out = saved_dir.join("polls.json.gz");
            p1.save_to(&out).unwrap();
            let p2 = PollStore::new_with_path(work_dir.join("empty-polls2.json.gz"));
            p2.load_from(&out);
            assert_eq!(
                p1.inner.lock().unwrap().by_zalo_id,
                p2.inner.lock().unwrap().by_zalo_id
            );
        }

        let _ = std::fs::remove_dir_all(&work_dir);
    }
}
