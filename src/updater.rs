//! Self-updater: periodic git check, Telegram notification, and one-click rebuild/restart.

use crate::config;
use crate::lifecycle;
use crate::telegram::api::tg;
use crate::telegram::bot::Ctx;
use crate::util::format::escape_html;
use anyhow::{bail, Result};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;
use tokio::process::Command;

static NOTIFIED_COMMIT: LazyLock<Mutex<Option<String>>> = LazyLock::new(|| Mutex::new(None));
static IS_UPDATING: AtomicBool = AtomicBool::new(false);

async fn run_cmd(
    program: &Path,
    args: &[&str],
    cwd: &Path,
    timeout_dur: Duration,
) -> Result<String> {
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(cwd);
    let output = tokio::time::timeout(timeout_dur, cmd.output())
        .await
        .map_err(|_| anyhow::anyhow!("Command `{}` timed out", program.display()))??;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        bail!(
            "{} exited with {}: {}",
            program.display(),
            output.status,
            detail
        );
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

async fn git_exec(cwd: &Path, args: &[&str]) -> Result<String> {
    run_cmd(Path::new("git"), args, cwd, Duration::from_secs(60)).await
}

async fn get_new_commit_in(project_root: &Path) -> Option<String> {
    if !project_root.join(".git").exists() {
        return None;
    }
    if git_exec(project_root, &["remote", "get-url", "origin"])
        .await
        .is_err()
    {
        return None;
    }
    git_exec(project_root, &["fetch", "origin", "main", "--quiet"])
        .await
        .ok()?;
    let behind = git_exec(project_root, &["log", "HEAD..origin/main", "--oneline"])
        .await
        .ok()?;
    if behind.is_empty() {
        return None;
    }
    let sha = git_exec(project_root, &["rev-parse", "--short", "origin/main"])
        .await
        .ok()?;
    if sha.is_empty() {
        None
    } else {
        Some(sha)
    }
}

async fn get_changelog_in(project_root: &Path) -> String {
    git_exec(
        project_root,
        &["log", "HEAD..origin/main", "--oneline", "--no-merges"],
    )
    .await
    .unwrap_or_default()
}

fn find_cargo_binary() -> PathBuf {
    if let Some(path_os) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_os) {
            let candidate = dir.join("cargo");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let candidate = PathBuf::from(home).join(".cargo").join("bin").join("cargo");
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("cargo")
}

async fn is_admin_callback(ctx: &Ctx) -> bool {
    let Some(cb) = ctx.callback_query.as_ref() else {
        return false;
    };
    let Some(msg) = cb.message.as_ref() else {
        return false;
    };
    let group_id = config::get().telegram.group_id;
    if msg.chat.id != group_id {
        return false;
    }
    match tg().get_chat_member(group_id, cb.from.id).await {
        Ok(member) => matches!(member.status.as_str(), "creator" | "administrator"),
        Err(_) => false,
    }
}

async fn send_update_notification(commit: &str) {
    {
        let mut guard = NOTIFIED_COMMIT.lock().unwrap();
        *guard = Some(commit.to_string());
    }
    let project_root = &config::get().project_root;
    let changelog = get_changelog_in(project_root).await;
    let bullets = if changelog.is_empty() {
        String::new()
    } else {
        changelog
            .lines()
            .take(10)
            .map(|l| format!("• {}", escape_html(l)))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let text = format!(
        "🔔 <b>Có bản cập nhật mới!</b> (<code>{}</code>)\n\n{}",
        escape_html(commit),
        bullets
    );
    let extra = json!({
        "parse_mode": "HTML",
        "reply_markup": {
            "inline_keyboard": [[
                { "text": "🔄 Cập nhật ngay", "callback_data": "upd:confirm" },
                { "text": "⏰ Để sau", "callback_data": "upd:skip" }
            ]]
        }
    });

    if let Err(err) = tg()
        .send_message(config::get().telegram.group_id, &text, extra)
        .await
    {
        crate::log_error!("[Updater] Failed to send notification: {err}");
        let mut guard = NOTIFIED_COMMIT.lock().unwrap();
        *guard = None;
    }
}

pub fn start_update_checker() {
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(60)).await;
        let mut interval = tokio::time::interval(Duration::from_secs(10 * 60));
        loop {
            interval.tick().await;
            let project_root = &config::get().project_root;
            if let Some(commit) = get_new_commit_in(project_root).await {
                let already_notified = {
                    let guard = NOTIFIED_COMMIT.lock().unwrap();
                    guard.as_deref() == Some(commit.as_str())
                };
                if !already_notified {
                    send_update_notification(&commit).await;
                }
            }
        }
    });
}

struct UpdatingGuard;
impl Drop for UpdatingGuard {
    fn drop(&mut self) {
        IS_UPDATING.store(false, Ordering::SeqCst);
    }
}

pub async fn handle_update_callback(ctx: &Ctx, data: &str) -> bool {
    if data != "upd:skip" && data != "upd:confirm" {
        return false;
    }

    if data == "upd:skip" {
        if !is_admin_callback(ctx).await {
            let _ = ctx
                .answer_cb_query(Some("⛔ Chỉ admin Telegram mới có thể thao tác."), true)
                .await;
            return true;
        }
        let _ = ctx.answer_cb_query(Some("⏰ Đã huỷ"), false).await;
        let _ = ctx.delete_message().await;
        return true;
    }

    // data == "upd:confirm"
    if !is_admin_callback(ctx).await {
        let _ = ctx
            .answer_cb_query(Some("⛔ Chỉ admin Telegram mới có thể cập nhật."), true)
            .await;
        return true;
    }

    if IS_UPDATING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        let _ = ctx
            .answer_cb_query(Some("⏳ Đang cập nhật..."), false)
            .await;
        return true;
    }
    let guard = UpdatingGuard;

    let _ = ctx
        .answer_cb_query(Some("⏳ Đang cập nhật..."), false)
        .await;

    let _ = ctx
        .edit_message_text(
            "⏳ <b>Đang cập nhật...</b>\n\ngit pull...",
            json!({ "parse_mode": "HTML" }),
        )
        .await;

    let project_root = &config::get().project_root;
    if let Err(err) = run_cmd(
        Path::new("git"),
        &["pull", "--autostash", "origin", "main"],
        project_root,
        Duration::from_secs(120),
    )
    .await
    {
        let msg = err.to_string();
        crate::log_error!("[Updater] Update failed (git pull): {msg}");
        let _ = ctx
            .edit_message_text(
                &format!(
                    "❌ <b>Cập nhật thất bại</b>\n<code>{}</code>",
                    escape_html(&msg)
                ),
                json!({ "parse_mode": "HTML" }),
            )
            .await;
        return true;
    }

    let _ = ctx
        .edit_message_text(
            "⏳ <b>Đang cập nhật...</b>\n\n✅ git pull\ncargo build --release...",
            json!({ "parse_mode": "HTML" }),
        )
        .await;

    let cargo_bin = find_cargo_binary();
    if let Err(err) = run_cmd(
        &cargo_bin,
        &["build", "--release"],
        project_root,
        Duration::from_secs(300),
    )
    .await
    {
        let msg = err.to_string();
        crate::log_error!("[Updater] Update failed (cargo build): {msg}");
        let _ = ctx
            .edit_message_text(
                &format!(
                    "❌ <b>Cập nhật thất bại</b>\n<code>{}</code>",
                    escape_html(&msg)
                ),
                json!({ "parse_mode": "HTML" }),
            )
            .await;
        return true;
    }

    let is_runner = std::env::var("ZALO_TG_RUNNER")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false);

    if is_runner {
        let _ = ctx
            .edit_message_text(
                "✅ <b>Cập nhật thành công!</b>\nĐang khởi động lại...",
                json!({ "parse_mode": "HTML" }),
            )
            .await;
        crate::log_info!("[Updater] Update complete — restarting via exit code 42");
        // Keep IS_UPDATING = true while shutting down
        std::mem::forget(guard);
        tokio::spawn(async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            lifecycle::request_shutdown("Update installed", 42).await;
        });
    } else {
        let _ = ctx
            .edit_message_text(
                "✅ <b>Cập nhật thành công!</b>\nChạy <code>./run.sh</code> để tự động restart.\nHoặc khởi động lại thủ công.",
                json!({ "parse_mode": "HTML" }),
            )
            .await;
        crate::log_info!("[Updater] Update complete — restart manually (run.sh not detected)");
        drop(guard);
    }

    true
}

/// Manual trigger — call from `/update` command.
/// Returns `true` if a new update was found and notified.
pub async fn trigger_update_check() -> bool {
    let project_root = &config::get().project_root;
    let Some(commit) = get_new_commit_in(project_root).await else {
        return false;
    };
    send_update_notification(&commit).await;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn non_git_dir_returns_none_gracefully() {
        let dir = std::env::temp_dir().join(format!("updater-nongit-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let res = get_new_commit_in(&dir).await;
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_none());
    }

    #[test]
    fn cargo_binary_is_located() {
        let path = find_cargo_binary();
        assert!(!path.as_os_str().is_empty());
    }
}
