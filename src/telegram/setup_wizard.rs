//! Interactive `/setup` wizard — configure bridge env vars straight from Telegram.
//!
//! Bool flags are answered with inline buttons; free-form values (URLs, thread
//! lists) are typed as a normal message in the bridge group. Changes are written
//! back to `.env` and take effect after `/restart`.

use crate::config;
use crate::telegram::bot::Ctx;
use crate::util::format::escape_html;
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepKind {
    Bool,
    Text,
}

pub struct SetupStep {
    pub key: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub kind: StepKind,
    pub current: fn(&HashMap<String, String>) -> String,
    pub condition: Option<fn(&HashMap<String, String>, &HashMap<String, String>) -> bool>,
}

#[derive(Clone)]
struct SetupSession {
    user_id: i64,
    thread_id: Option<i64>,
    steps: &'static [SetupStep],
    idx: usize,
    answers: HashMap<String, String>,
    awaiting_text: bool,
    expires_at: Instant,
}

const SESSION_TTL: Duration = Duration::from_secs(10 * 60);

static SESSIONS: LazyLock<Mutex<HashMap<i64, SetupSession>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn current_bool(env: &HashMap<String, String>, key: &str, fallback: &str) -> String {
    env.get(key)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
        .to_string()
}

fn cur_local_bot_api(env: &HashMap<String, String>) -> String {
    current_bool(env, "LOCAL_BOT_API", "0")
}

fn cur_tg_local_server(env: &HashMap<String, String>) -> String {
    env.get("TG_LOCAL_SERVER")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("(trống)")
        .to_string()
}

fn cond_tg_local_server(answers: &HashMap<String, String>, env: &HashMap<String, String>) -> bool {
    let val = answers
        .get("LOCAL_BOT_API")
        .map(|s| s.as_str())
        .or_else(|| {
            env.get("LOCAL_BOT_API")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("0");
    val == "1"
}

fn cur_skip_muted_groups(env: &HashMap<String, String>) -> String {
    current_bool(env, "ZALO_SKIP_MUTED_GROUPS", "0")
}

fn cur_mute_silent(env: &HashMap<String, String>) -> String {
    current_bool(env, "ZALO_MUTE_SILENT", "1")
}

fn cur_dm_native_reaction(env: &HashMap<String, String>) -> String {
    current_bool(env, "ZALO_DM_NATIVE_REACTION", "1")
}

fn cur_exclude_threads(env: &HashMap<String, String>) -> String {
    env.get("ZALO_EXCLUDE_THREADS")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("(trống)")
        .to_string()
}

static SETUP_STEPS_DATA: [SetupStep; 6] = [
    SetupStep {
        key: "LOCAL_BOT_API",
        title: "LOCAL_BOT_API",
        description: "Dùng Telegram Local Bot API để gửi file lớn (tối đa 2 GB thay vì 20 MB)?",
        kind: StepKind::Bool,
        current: cur_local_bot_api,
        condition: None,
    },
    SetupStep {
        key: "TG_LOCAL_SERVER",
        title: "TG_LOCAL_SERVER",
        description: "URL của server Local Bot API (ví dụ http://127.0.0.1:8081 hoặc https://...).",
        kind: StepKind::Text,
        current: cur_tg_local_server,
        condition: Some(cond_tg_local_server),
    },
    SetupStep {
        key: "ZALO_SKIP_MUTED_GROUPS",
        title: "ZALO_SKIP_MUTED_GROUPS",
        description: "Bỏ qua hoàn toàn các nhóm Zalo đang mute (không mirror lên Telegram)?",
        kind: StepKind::Bool,
        current: cur_skip_muted_groups,
        condition: None,
    },
    SetupStep {
        key: "ZALO_MUTE_SILENT",
        title: "ZALO_MUTE_SILENT",
        description: "Mirror thread Zalo đang mute thành tin Telegram silent (không ping)?",
        kind: StepKind::Bool,
        current: cur_mute_silent,
        condition: None,
    },
    SetupStep {
        key: "ZALO_DM_NATIVE_REACTION",
        title: "ZALO_DM_NATIVE_REACTION",
        description: "Hiển thị cảm xúc Zalo ở DM dạng native reaction trên tin nhắn?\nChọn Không nếu muốn dùng reply tổng hợp kèm số lượng (❤️ ×3 Tên).",
        kind: StepKind::Bool,
        current: cur_dm_native_reaction,
        condition: None,
    },
    SetupStep {
        key: "ZALO_EXCLUDE_THREADS",
        title: "ZALO_EXCLUDE_THREADS",
        description: "Các thread Zalo KHÔNG mirror (ngăn cách bằng dấu phẩy): \"type:id\", type 0=DM, 1=nhóm.\nVí dụ: 0:123456789,1:987654321 — để trống nếu không cần.",
        kind: StepKind::Text,
        current: cur_exclude_threads,
        condition: None,
    },
];

pub fn setup_steps() -> &'static [SetupStep] {
    &SETUP_STEPS_DATA
}

fn env_snapshot() -> HashMap<String, String> {
    std::env::vars().collect()
}

fn get_active_session_locked(
    sessions: &mut HashMap<i64, SetupSession>,
    user_id: i64,
) -> Option<&mut SetupSession> {
    if let Some(session) = sessions.get(&user_id) {
        if Instant::now() > session.expires_at {
            sessions.remove(&user_id);
            return None;
        }
    }
    sessions.get_mut(&user_id)
}

fn format_env_line(key: &str, value: &str) -> String {
    let needs_quote = value
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '#' | '"' | '\''));
    if needs_quote {
        let quoted = serde_json::to_string(value).unwrap_or_else(|_| format!("\"{value}\""));
        format!("{key}={quoted}")
    } else {
        format!("{key}={value}")
    }
}

fn parse_env_key(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let eq_idx = trimmed.find('=')?;
    let key = trimmed[..eq_idx].trim_end();
    let mut chars = key.chars();
    let first = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    Some(key)
}

/// Upsert keys into `.env` preserving comments, order and unrelated lines.
pub fn write_env_updates(
    updates: &HashMap<String, String>,
    env_path: Option<&Path>,
) -> Result<Vec<String>> {
    let resolved = env_path
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| config::get().project_root.join(".env"));

    let existing = if resolved.exists() {
        fs::read_to_string(&resolved)?
    } else {
        String::new()
    };

    let mut pending: HashMap<&str, &str> = updates
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let mut out: Vec<String> = Vec::new();
    let mut updated_keys: Vec<String> = Vec::new();

    if !existing.is_empty() {
        for line in existing.split('\n') {
            if let Some(key) = parse_env_key(line) {
                if let Some(val) = pending.remove(key) {
                    out.push(format_env_line(key, val));
                    updated_keys.push(key.to_string());
                    continue;
                }
            }
            out.push(line.to_string());
        }
    }

    // Append remaining keys deterministically: SETUP_STEPS order first, then sorted.
    let mut remaining: Vec<(&str, &str)> = pending.into_iter().collect();
    remaining.sort_by_key(|(k, _)| {
        let step_pos = SETUP_STEPS_DATA
            .iter()
            .position(|s| s.key == *k)
            .unwrap_or(usize::MAX);
        (step_pos, *k)
    });
    for (key, value) in remaining {
        out.push(format_env_line(key, value));
        updated_keys.push(key.to_string());
    }

    let joined = out.join("\n");
    let final_text = format!("{}\n", joined.trim_end_matches('\n'));
    fs::write(&resolved, final_text)?;
    Ok(updated_keys)
}

fn step_text(session: &SetupSession, step: &SetupStep, env: &HashMap<String, String>) -> String {
    let total = session.steps.len();
    let step_num = (session.idx + 1).min(total);
    let suffix = session
        .answers
        .get(step.key)
        .map(|v| format!("\nGiá trị mới: <b>{}</b>", escape_html(v)))
        .unwrap_or_default();
    let current = (step.current)(env);
    [
        format!("⚙️ <b>Cấu hình bridge</b> — bước {step_num}/{total}"),
        String::new(),
        format!("<b>{}</b> — {}", step.title, step.description),
        format!(
            "Giá trị hiện tại: <code>{}</code>{suffix}",
            escape_html(&current)
        ),
    ]
    .join("\n")
}

fn step_keyboard(awaiting_text: bool) -> Value {
    let extra = vec![
        json!({ "text": "⏭ Bỏ qua", "callback_data": "setup:skip" }),
        json!({ "text": "❌ Huỷ", "callback_data": "setup:cancel" }),
    ];
    if awaiting_text {
        json!({ "inline_keyboard": [extra] })
    } else {
        let mut row = vec![
            json!({ "text": "✅ Có", "callback_data": "setup:bool:1" }),
            json!({ "text": "❌ Không", "callback_data": "setup:bool:0" }),
        ];
        row.extend(extra);
        json!({ "inline_keyboard": [row] })
    }
}

fn render_payload(session: &SetupSession, env: &HashMap<String, String>) -> (String, Value) {
    let step = &session.steps[session.idx];
    let mut text = step_text(session, step, env);
    if step.kind == StepKind::Text {
        text.push_str(
            "\n\n✍️ Gửi giá trị vào khung chat bên dưới (tin nhắn này sẽ không được chuyển sang Zalo).",
        );
    }
    let extra = json!({
        "parse_mode": "HTML",
        "reply_markup": step_keyboard(session.awaiting_text),
    });
    (text, extra)
}

enum AdvanceOutcome {
    Render(String, Value),
    Finish(HashMap<String, String>),
}

fn advance_locked(
    session: &mut SetupSession,
    env: &HashMap<String, String>,
) -> Option<HashMap<String, String>> {
    session.idx += 1;
    while session.idx < session.steps.len() {
        let step = &session.steps[session.idx];
        let keep = match step.condition {
            Some(cond) => cond(&session.answers, env),
            None => true,
        };
        if keep {
            break;
        }
        session.idx += 1;
    }
    if session.idx >= session.steps.len() {
        Some(session.answers.clone())
    } else {
        session.awaiting_text = session.steps[session.idx].kind == StepKind::Text;
        None
    }
}

fn advance_session(user_id: i64) -> Option<AdvanceOutcome> {
    let env = env_snapshot();
    let mut guard = SESSIONS.lock().unwrap();
    let finished_answers = {
        let session = get_active_session_locked(&mut guard, user_id)?;
        advance_locked(session, &env)
    };
    if let Some(answers) = finished_answers {
        guard.remove(&user_id);
        Some(AdvanceOutcome::Finish(answers))
    } else {
        let session = guard.get(&user_id)?;
        let (text, extra) = render_payload(session, &env);
        Some(AdvanceOutcome::Render(text, extra))
    }
}

async fn run_outcome<F, Fut>(outcome: AdvanceOutcome, send: F)
where
    F: Fn(String, Value) -> Fut,
    Fut: Future<Output = ()>,
{
    match outcome {
        AdvanceOutcome::Render(text, extra) => {
            send(text, extra).await;
        }
        AdvanceOutcome::Finish(answers) => {
            let updated = match write_env_updates(&answers, None) {
                Ok(keys) => keys,
                Err(err) => {
                    send(
                        format!(
                            "❌ Lỗi lưu cấu hình: <code>{}</code>",
                            escape_html(&err.to_string())
                        ),
                        json!({ "parse_mode": "HTML" }),
                    )
                    .await;
                    return;
                }
            };
            let summary = if updated.is_empty() {
                "Không có biến nào thay đổi.".to_string()
            } else {
                let lines: Vec<String> = updated
                    .iter()
                    .map(|k| {
                        let v = answers.get(k).map(|s| s.as_str()).unwrap_or("");
                        format!("• <code>{k} = {}</code>", escape_html(v))
                    })
                    .collect();
                format!("Các biến đã cập nhật:\n{}", lines.join("\n"))
            };
            send(
                format!(
                    "✅ <b>Đã lưu cấu hình mới!</b>\n\n{summary}\n\n⚠️ Cần khởi động lại để áp dụng — gửi <b>/restart</b>.\nDùng Docker? Nhớ cập nhật thêm biến tương ứng trong docker-compose nếu cần."
                ),
                json!({ "parse_mode": "HTML" }),
            )
            .await;
        }
    }
}

pub fn start_setup_wizard<F, Fut>(user_id: i64, thread_id: Option<i64>, send: F)
where
    F: Fn(String, Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let env = env_snapshot();
    let session = SetupSession {
        user_id,
        thread_id,
        steps: &SETUP_STEPS_DATA,
        idx: 0,
        answers: HashMap::new(),
        awaiting_text: SETUP_STEPS_DATA[0].kind == StepKind::Text,
        expires_at: Instant::now() + SESSION_TTL,
    };
    let (text, extra) = render_payload(&session, &env);
    {
        let mut guard = SESSIONS.lock().unwrap();
        guard.insert(user_id, session);
    }
    tokio::spawn(async move {
        send(text, extra).await;
    });
}

pub async fn handle_setup_callback<F, Fut, A, AFut>(
    ctx: &Ctx,
    data: &str,
    admin_check: A,
    send: F,
) -> bool
where
    A: FnOnce(i64) -> AFut + Send + 'static,
    AFut: Future<Output = bool> + Send + 'static,
    F: Fn(String, Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let Some(from) = ctx.from() else {
        return false;
    };
    let user_id = from.id;

    {
        let mut guard = SESSIONS.lock().unwrap();
        if get_active_session_locked(&mut guard, user_id).is_none() {
            return false;
        }
    }

    if data == "setup:cancel" {
        {
            let mut guard = SESSIONS.lock().unwrap();
            guard.remove(&user_id);
        }
        let _ = ctx.answer_cb_query(Some("Đã huỷ."), false).await;
        send("❌ Đã huỷ cấu hình.".to_string(), json!({})).await;
        return true;
    }

    if !admin_check(user_id).await {
        let _ = ctx
            .answer_cb_query(Some("⛔ Chỉ admin mới có thể cấu hình."), true)
            .await;
        return true;
    }

    if data == "setup:skip" {
        let outcome = {
            let mut guard = SESSIONS.lock().unwrap();
            if let Some(session) = get_active_session_locked(&mut guard, user_id) {
                session.awaiting_text = false;
            }
            drop(guard);
            advance_session(user_id)
        };
        let _ = ctx.answer_cb_query(Some("Bỏ qua"), false).await;
        if let Some(outcome) = outcome {
            run_outcome(outcome, send).await;
        }
        return true;
    }

    if let Some(val) = data.strip_prefix("setup:bool:") {
        if val == "0" || val == "1" {
            let outcome = {
                let mut guard = SESSIONS.lock().unwrap();
                if let Some(session) = get_active_session_locked(&mut guard, user_id) {
                    let key = session.steps[session.idx].key.to_string();
                    session.answers.insert(key, val.to_string());
                    session.awaiting_text = false;
                }
                drop(guard);
                advance_session(user_id)
            };
            let _ = ctx.answer_cb_query(Some("Đã chọn"), false).await;
            if let Some(outcome) = outcome {
                run_outcome(outcome, send).await;
            }
            return true;
        }
    }

    let _ = ctx.answer_cb_query(None, false).await;
    true
}

/// Consume a free-form text answer for the wizard. Returns true if consumed.
pub fn consume_setup_text_and_advance<F, Fut>(user_id: i64, text: &str, send: F) -> bool
where
    F: Fn(String, Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let outcome = {
        let mut guard = SESSIONS.lock().unwrap();
        let Some(session) = get_active_session_locked(&mut guard, user_id) else {
            return false;
        };
        if !session.awaiting_text {
            return false;
        }
        let key = session.steps[session.idx].key.to_string();
        session.answers.insert(key, text.trim().to_string());
        session.awaiting_text = false;
        drop(guard);
        advance_session(user_id)
    };

    if let Some(outcome) = outcome {
        tokio::spawn(async move {
            run_outcome(outcome, send).await;
        });
    }
    true
}

pub fn has_active_setup(user_id: i64) -> bool {
    let mut guard = SESSIONS.lock().unwrap();
    get_active_session_locked(&mut guard, user_id).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

    struct TempEnvDir {
        dir: PathBuf,
        env_path: PathBuf,
    }

    impl TempEnvDir {
        fn new(initial: &str) -> Self {
            let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("setupwiz-{}-{}", std::process::id(), n));
            fs::create_dir_all(&dir).unwrap();
            let env_path = dir.join(".env");
            if !initial.is_empty() {
                fs::write(&env_path, initial).unwrap();
            }
            Self { dir, env_path }
        }
    }

    impl Drop for TempEnvDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn write_env_updates_creates_env_with_quoted_values_when_needed() {
        let tmp = TempEnvDir::new("");
        let mut updates = HashMap::new();
        updates.insert("ZALO_MUTE_SILENT".into(), "0".into());
        updates.insert("TG_LOCAL_SERVER".into(), "http://127.0.0.1:8081".into());
        updates.insert("DATA_DIR".into(), "my dir".into());

        let updated = write_env_updates(&updates, Some(&tmp.env_path)).unwrap();
        assert_eq!(
            updated,
            vec!["TG_LOCAL_SERVER", "ZALO_MUTE_SILENT", "DATA_DIR"]
        );
        assert_eq!(
            fs::read_to_string(&tmp.env_path).unwrap(),
            "TG_LOCAL_SERVER=http://127.0.0.1:8081\nZALO_MUTE_SILENT=0\nDATA_DIR=\"my dir\"\n"
        );
    }

    #[test]
    fn write_env_updates_preserves_comments_order_and_unrelated_lines() {
        let initial = [
            "# Bridge config",
            "TG_TOKEN=123",
            "",
            "ZALO_MUTE_SILENT=1",
            "ZALO_EXCLUDE_THREADS=1:5",
        ]
        .join("\n");
        let tmp = TempEnvDir::new(&initial);

        let mut updates = HashMap::new();
        updates.insert("ZALO_MUTE_SILENT".into(), "0".into());
        updates.insert("NEW_FLAG".into(), "1".into());

        write_env_updates(&updates, Some(&tmp.env_path)).unwrap();
        let expected = [
            "# Bridge config",
            "TG_TOKEN=123",
            "",
            "ZALO_MUTE_SILENT=0",
            "ZALO_EXCLUDE_THREADS=1:5",
            "NEW_FLAG=1",
        ]
        .join("\n")
            + "\n";
        assert_eq!(fs::read_to_string(&tmp.env_path).unwrap(), expected);
    }

    #[test]
    fn write_env_updates_replaces_existing_value_with_same_key() {
        let tmp = TempEnvDir::new("LOCAL_BOT_API=0\n");
        let mut updates = HashMap::new();
        updates.insert("LOCAL_BOT_API".into(), "1".into());

        write_env_updates(&updates, Some(&tmp.env_path)).unwrap();
        assert_eq!(
            fs::read_to_string(&tmp.env_path).unwrap(),
            "LOCAL_BOT_API=1\n"
        );
    }

    #[test]
    fn tg_local_server_step_only_included_when_local_bot_api_enabled() {
        let step = setup_steps()
            .iter()
            .find(|s| s.key == "TG_LOCAL_SERVER")
            .expect("TG_LOCAL_SERVER step should exist");
        let cond = step.condition.expect("condition should exist");

        let mut ans1 = HashMap::new();
        ans1.insert("LOCAL_BOT_API".into(), "1".into());
        assert!(cond(&ans1, &HashMap::new()));

        let mut ans0 = HashMap::new();
        ans0.insert("LOCAL_BOT_API".into(), "0".into());
        assert!(!cond(&ans0, &HashMap::new()));

        let mut env1 = HashMap::new();
        env1.insert("LOCAL_BOT_API".into(), "1".into());
        assert!(cond(&HashMap::new(), &env1));

        assert!(!cond(&HashMap::new(), &HashMap::new()));
    }

    #[test]
    fn wizard_steps_cover_interactive_env_variables() {
        let keys: Vec<&str> = setup_steps().iter().map(|s| s.key).collect();
        assert_eq!(
            keys,
            vec![
                "LOCAL_BOT_API",
                "TG_LOCAL_SERVER",
                "ZALO_SKIP_MUTED_GROUPS",
                "ZALO_MUTE_SILENT",
                "ZALO_DM_NATIVE_REACTION",
                "ZALO_EXCLUDE_THREADS",
            ]
        );
    }

    #[test]
    fn session_ttl_expiry_clears_session() {
        let uid = 999_888_777;
        {
            let mut guard = SESSIONS.lock().unwrap();
            guard.insert(
                uid,
                SetupSession {
                    user_id: uid,
                    thread_id: None,
                    steps: &SETUP_STEPS_DATA,
                    idx: 0,
                    answers: HashMap::new(),
                    awaiting_text: false,
                    expires_at: Instant::now() - Duration::from_secs(1),
                },
            );
        }
        assert!(!has_active_setup(uid));
    }
}
