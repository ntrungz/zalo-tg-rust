use crate::zalo::zca::context::ZaloContext;
use crate::zalo::zca::crypto::decode_event_data;
use crate::zalo::zca::http::make_url;
use crate::zalo::zca::models::{
    val_str, CloseReason, ThreadType, ZaloDeliveredMessage, ZaloEvent, ZaloFriendEvent,
    ZaloGroupEvent, ZaloMessage, ZaloMessageData, ZaloReaction, ZaloSeenMessage, ZaloTyping,
    ZaloUndo,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_util::sync::CancellationToken;

enum OutboundCmd {
    Binary(Vec<u8>),
    Close(u16, String),
}

struct ListenerRuntime {
    outbound_tx: mpsc::UnboundedSender<OutboundCmd>,
    cancel: CancellationToken,
}

pub struct Listener {
    ctx: Arc<ZaloContext>,
    tx: broadcast::Sender<ZaloEvent>,
    req_id: AtomicU64,
    runtime: Mutex<Option<ListenerRuntime>>,
}

impl Listener {
    pub fn new(ctx: Arc<ZaloContext>) -> Self {
        let (tx, _) = broadcast::channel(4096);
        Self {
            ctx,
            tx,
            req_id: AtomicU64::new(0),
            runtime: Mutex::new(None),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ZaloEvent> {
        self.tx.subscribe()
    }

    pub fn start(&self) {
        let mut guard = self.runtime.lock().expect("listener mutex poisoned");
        if guard.is_some() {
            return;
        }
        let Some(base_ws) = self.ctx.zpw_ws.first().cloned() else {
            let _ = self
                .tx
                .send(ZaloEvent::Error("No zpw_ws URL available".to_string()));
            return;
        };

        let now_ms = chrono::Utc::now().timestamp_millis();
        let ws_url = match make_url(&self.ctx, &base_ws, &[("t", now_ms.to_string())], true) {
            Ok(u) => u,
            Err(e) => {
                let _ = self
                    .tx
                    .send(ZaloEvent::Error(format!("Invalid ws URL: {e}")));
                return;
            }
        };

        let (outbound_tx, outbound_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        *guard = Some(ListenerRuntime {
            outbound_tx: outbound_tx.clone(),
            cancel: cancel.clone(),
        });
        drop(guard);

        let ctx = self.ctx.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            run_ws_loop(ctx, tx, ws_url, outbound_tx, outbound_rx, cancel).await;
        });
    }

    pub fn stop(&self) {
        let rt = self.runtime.lock().expect("listener mutex poisoned").take();
        if let Some(rt) = rt {
            let _ = rt.outbound_tx.send(OutboundCmd::Close(
                CloseReason::ManualClosure.code(),
                String::new(),
            ));
            rt.cancel.cancel();
        }
    }

    pub fn request_old_messages(&self, thread_type: ThreadType, last_msg_id: Option<&str>) {
        let cmd = match thread_type {
            ThreadType::User => 510,
            ThreadType::Group => 511,
        };
        let mut data = json!({
            "first": true,
            "lastId": last_msg_id,
            "preIds": []
        });
        self.send_ws_frame(1, cmd, 1, &mut data, true);
    }

    pub fn request_old_reactions(&self, thread_type: ThreadType, last_msg_id: Option<&str>) {
        let cmd = match thread_type {
            ThreadType::User => 610,
            ThreadType::Group => 611,
        };
        let mut data = json!({
            "first": true,
            "lastId": last_msg_id,
            "preIds": []
        });
        self.send_ws_frame(1, cmd, 1, &mut data, true);
    }

    fn send_ws_frame(
        &self,
        version: u8,
        cmd: u16,
        sub_cmd: u8,
        data: &mut Value,
        require_id: bool,
    ) {
        if require_id {
            let id = self.req_id.fetch_add(1, Ordering::Relaxed);
            if let Some(obj) = data.as_object_mut() {
                obj.insert("req_id".to_string(), Value::String(format!("req_{id}")));
            }
        }
        let frame = encode_ws_frame(version, cmd, sub_cmd, data);
        let guard = self.runtime.lock().expect("listener mutex poisoned");
        if let Some(ref rt) = *guard {
            let _ = rt.outbound_tx.send(OutboundCmd::Binary(frame));
        }
    }
}

pub fn encode_ws_frame(version: u8, cmd: u16, sub_cmd: u8, data: &Value) -> Vec<u8> {
    let json_bytes = serde_json::to_vec(data).unwrap_or_default();
    let cmd_bytes = cmd.to_le_bytes();
    let mut out = Vec::with_capacity(4 + json_bytes.len());
    out.push(version);
    out.push(cmd_bytes[0]);
    out.push(cmd_bytes[1]);
    out.push(sub_cmd);
    out.extend_from_slice(&json_bytes);
    out
}

pub fn parse_ws_header(buf: &[u8]) -> Option<(u8, u16, u8)> {
    if buf.len() < 4 {
        return None;
    }
    Some((buf[0], u16::from_le_bytes([buf[1], buf[2]]), buf[3]))
}

async fn run_ws_loop(
    ctx: Arc<ZaloContext>,
    tx: broadcast::Sender<ZaloEvent>,
    ws_url: String,
    outbound_tx: mpsc::UnboundedSender<OutboundCmd>,
    mut outbound_rx: mpsc::UnboundedReceiver<OutboundCmd>,
    cancel: CancellationToken,
) {
    let mut req = match ws_url.into_client_request() {
        Ok(r) => r,
        Err(e) => {
            let _ = tx.send(ZaloEvent::Error(format!("Failed to build ws request: {e}")));
            let _ = tx.send(ZaloEvent::Closed {
                code: CloseReason::AbnormalClosure.code(),
                reason: e.to_string(),
            });
            return;
        }
    };

    let cookie_str = ctx.cookie.get_cookie_string("https://chat.zalo.me");
    {
        let headers = req.headers_mut();
        headers.remove("sec-websocket-extensions");
        headers.insert("origin", HeaderValue::from_static("https://chat.zalo.me"));
        headers.insert("cache-control", HeaderValue::from_static("no-cache"));
        headers.insert("pragma", HeaderValue::from_static("no-cache"));
        headers.insert(
            "accept-language",
            HeaderValue::from_static("en-US,en;q=0.9"),
        );
        if let Ok(ua) = HeaderValue::from_str(&ctx.user_agent) {
            headers.insert("user-agent", ua);
        }
        if !cookie_str.is_empty() {
            if let Ok(ck) = HeaderValue::from_str(&cookie_str) {
                headers.insert("cookie", ck);
            }
        }
    }

    let (ws_stream, _) = match connect_async(req).await {
        Ok(res) => res,
        Err(e) => {
            let _ = tx.send(ZaloEvent::Error(format!("WebSocket connect error: {e}")));
            let _ = tx.send(ZaloEvent::Closed {
                code: CloseReason::AbnormalClosure.code(),
                reason: e.to_string(),
            });
            return;
        }
    };

    let _ = tx.send(ZaloEvent::Connected);

    let (mut write, mut read) = ws_stream.split();
    let ping_cancel = CancellationToken::new();
    let mut cipher_key: Option<String> = None;
    let mut close_info = (CloseReason::AbnormalClosure.code(), String::new());

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                let _ = write.send(WsMessage::Close(Some(CloseFrame {
                    code: CloseCode::Normal,
                    reason: "".into(),
                }))).await;
                close_info = (CloseReason::ManualClosure.code(), String::new());
                break;
            }
            cmd = outbound_rx.recv() => {
                match cmd {
                    Some(OutboundCmd::Binary(bytes)) => {
                        if let Err(e) = write.send(WsMessage::Binary(bytes.into())).await {
                            let _ = tx.send(ZaloEvent::Error(format!("WebSocket send error: {e}")));
                            break;
                        }
                    }
                    Some(OutboundCmd::Close(code, reason)) => {
                        let _ = write.send(WsMessage::Close(Some(CloseFrame {
                            code: CloseCode::from(code),
                            reason: reason.clone().into(),
                        }))).await;
                        close_info = (code, reason);
                        break;
                    }
                    None => break,
                }
            }
            msg_opt = read.next() => {
                match msg_opt {
                    Some(Ok(WsMessage::Binary(data))) => {
                        if let Some((code, reason)) = handle_binary_frame(
                            &ctx,
                            &tx,
                            &outbound_tx,
                            &ping_cancel,
                            &mut cipher_key,
                            &data,
                        ) {
                            let _ = write.send(WsMessage::Close(Some(CloseFrame {
                                code: CloseCode::from(code),
                                reason: reason.clone().into(),
                            }))).await;
                            close_info = (code, reason);
                            break;
                        }
                    }
                    Some(Ok(WsMessage::Close(frame))) => {
                        if let Some(f) = frame {
                            close_info = (u16::from(f.code), f.reason.to_string());
                        }
                        break;
                    }
                    Some(Ok(WsMessage::Ping(payload))) => {
                        let _ = write.send(WsMessage::Pong(payload)).await;
                    }
                    Some(Ok(_)) => {}
                    Some(Err(e)) => {
                        let _ = tx.send(ZaloEvent::Error(format!("WebSocket read error: {e}")));
                        break;
                    }
                    None => break,
                }
            }
        }
    }

    ping_cancel.cancel();
    let _ = tx.send(ZaloEvent::Disconnected {
        code: close_info.0,
        reason: close_info.1.clone(),
    });
    let _ = tx.send(ZaloEvent::Closed {
        code: close_info.0,
        reason: close_info.1,
    });
}

fn handle_binary_frame(
    ctx: &ZaloContext,
    tx: &broadcast::Sender<ZaloEvent>,
    outbound_tx: &mpsc::UnboundedSender<OutboundCmd>,
    ping_cancel: &CancellationToken,
    cipher_key: &mut Option<String>,
    data: &[u8],
) -> Option<(u16, String)> {
    let Some((version, cmd, sub_cmd)) = parse_ws_header(data) else {
        let _ = tx.send(ZaloEvent::Error(
            "Invalid WS header (< 4 bytes)".to_string(),
        ));
        return None;
    };

    let body_bytes = &data[4..];
    if body_bytes.is_empty() {
        return None;
    }

    let body_str = match std::str::from_utf8(body_bytes) {
        Ok(s) if !s.is_empty() => s,
        Ok(_) => return None,
        Err(e) => {
            let _ = tx.send(ZaloEvent::Error(format!("Invalid UTF-8 in WS frame: {e}")));
            return None;
        }
    };

    let parsed: Value = match serde_json::from_str(body_str) {
        Ok(v) => v,
        Err(e) => {
            let _ = tx.send(ZaloEvent::Error(format!("Invalid JSON in WS frame: {e}")));
            return None;
        }
    };

    let self_listen = ctx.options.self_listen;

    if version == 1 && cmd == 1 && sub_cmd == 1 {
        if let Some(key) = parsed.get("key").and_then(|v| v.as_str()) {
            *cipher_key = Some(key.to_string());
            let _ = tx.send(ZaloEvent::CipherKey(key.to_string()));

            let interval_ms = ctx
                .settings
                .pointer("/features/socket/ping_interval")
                .and_then(|v| v.as_u64())
                .unwrap_or(30_000)
                .max(1000);

            let ping_tx = outbound_tx.clone();
            let token = ping_cancel.child_token();
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(Duration::from_millis(interval_ms));
                ticker.tick().await; // skip immediate tick
                loop {
                    tokio::select! {
                        _ = token.cancelled() => break,
                        _ = ticker.tick() => {
                            let payload = json!({ "eventId": chrono::Utc::now().timestamp_millis() });
                            let frame = encode_ws_frame(1, 2, 1, &payload);
                            if ping_tx.send(OutboundCmd::Binary(frame)).is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        }
        return None;
    }

    if version == 1 && cmd == 3000 && sub_cmd == 0 {
        return Some((
            CloseReason::DuplicateConnection.code(),
            "Another connection is opened".to_string(),
        ));
    }

    let decode = |p: &Value, ck: &Option<String>| -> Option<Value> {
        match decode_event_data(p, ck.as_deref()) {
            Ok(v) => Some(v),
            Err(e) => {
                let _ = tx.send(ZaloEvent::Error(format!("decode_event_data error: {e}")));
                None
            }
        }
    };

    if version == 1 && cmd == 501 && sub_cmd == 0 {
        if let Some(decoded) = decode(&parsed, cipher_key) {
            if let Some(msgs) = decoded.pointer("/data/msgs").and_then(|v| v.as_array()) {
                for msg in msgs {
                    if msg
                        .get("content")
                        .is_some_and(|c| c.is_object() && c.get("deleteMsg").is_some())
                    {
                        let undo = ZaloUndo::from_raw(&ctx.uid, msg.clone(), false);
                        if undo.is_self && !self_listen {
                            continue;
                        }
                        let _ = tx.send(ZaloEvent::Undo(undo));
                    } else {
                        match serde_json::from_value::<ZaloMessageData>(msg.clone()) {
                            Ok(msg_data) => {
                                let zmsg =
                                    ZaloMessage::from_raw(&ctx.uid, ThreadType::User, msg_data);
                                if zmsg.is_self && !self_listen {
                                    continue;
                                }
                                let _ = tx.send(ZaloEvent::Message(zmsg));
                            }
                            Err(e) => {
                                let _ =
                                    tx.send(ZaloEvent::Error(format!("Message parse error: {e}")));
                            }
                        }
                    }
                }
            }
        }
    } else if version == 1 && cmd == 521 && sub_cmd == 0 {
        if let Some(decoded) = decode(&parsed, cipher_key) {
            if let Some(msgs) = decoded
                .pointer("/data/groupMsgs")
                .and_then(|v| v.as_array())
            {
                for msg in msgs {
                    if msg
                        .get("content")
                        .is_some_and(|c| c.is_object() && c.get("deleteMsg").is_some())
                    {
                        let undo = ZaloUndo::from_raw(&ctx.uid, msg.clone(), true);
                        if undo.is_self && !self_listen {
                            continue;
                        }
                        let _ = tx.send(ZaloEvent::Undo(undo));
                    } else {
                        match serde_json::from_value::<ZaloMessageData>(msg.clone()) {
                            Ok(msg_data) => {
                                let zmsg =
                                    ZaloMessage::from_raw(&ctx.uid, ThreadType::Group, msg_data);
                                if zmsg.is_self && !self_listen {
                                    continue;
                                }
                                let _ = tx.send(ZaloEvent::Message(zmsg));
                            }
                            Err(e) => {
                                let _ = tx.send(ZaloEvent::Error(format!(
                                    "GroupMessage parse error: {e}"
                                )));
                            }
                        }
                    }
                }
            }
        }
    } else if version == 1 && cmd == 601 && sub_cmd == 0 {
        if let Some(decoded) = decode(&parsed, cipher_key) {
            if let Some(controls) = decoded.pointer("/data/controls").and_then(|v| v.as_array()) {
                for control in controls {
                    let Some(content) = control.get("content") else {
                        continue;
                    };
                    let act_type = content
                        .get("act_type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if act_type == "file_done" {
                        let file_url = content
                            .pointer("/data/url")
                            .map(val_str)
                            .unwrap_or_default();
                        let file_id = content.get("fileId").map(val_str).unwrap_or_default();
                        if let Some(sender) = ctx
                            .upload_callbacks
                            .lock()
                            .expect("upload_callbacks mutex poisoned")
                            .remove(&file_id)
                        {
                            let _ = sender.send((file_id.clone(), file_url.clone()));
                        }
                        let _ = tx.send(ZaloEvent::UploadAttachment { file_id, file_url });
                    } else if act_type == "group" {
                        let act = content.get("act").and_then(|v| v.as_str()).unwrap_or("");
                        if act == "join_reject" {
                            continue;
                        }
                        let raw_data = content.get("data").cloned().unwrap_or(Value::Null);
                        let group_data = if let Some(s) = raw_data.as_str() {
                            serde_json::from_str(s).unwrap_or(raw_data)
                        } else {
                            raw_data
                        };
                        let ev = ZaloGroupEvent::from_raw(&ctx.uid, group_data, act);
                        if ev.is_self && !self_listen {
                            continue;
                        }
                        let _ = tx.send(ZaloEvent::GroupEvent(ev));
                    } else if act_type == "fr" {
                        let act = content.get("act").and_then(|v| v.as_str()).unwrap_or("");
                        if act == "req" {
                            continue;
                        }
                        let raw_data = content.get("data").cloned().unwrap_or(Value::Null);
                        let mut friend_data = if let Some(s) = raw_data.as_str() {
                            match serde_json::from_str::<Value>(s) {
                                Ok(Value::Number(_)) => raw_data.clone(),
                                Ok(v) => v,
                                Err(_) => raw_data.clone(),
                            }
                        } else {
                            raw_data
                        };
                        if let Some(topic) =
                            friend_data.get_mut("topic").and_then(|v| v.as_object_mut())
                        {
                            if let Some(p_str) = topic
                                .get("params")
                                .and_then(|v| v.as_str())
                                .map(str::to_string)
                            {
                                if let Ok(pv) = serde_json::from_str::<Value>(&p_str) {
                                    topic.insert("params".to_string(), pv);
                                }
                            }
                        }
                        let ev = ZaloFriendEvent::from_raw(&ctx.uid, friend_data, act);
                        if ev.is_self && !self_listen {
                            continue;
                        }
                        let _ = tx.send(ZaloEvent::FriendEvent(ev));
                    }
                }
            }
        }
    } else if cmd == 612 {
        if let Some(decoded) = decode(&parsed, cipher_key) {
            if let Some(reacts) = decoded.pointer("/data/reacts").and_then(|v| v.as_array()) {
                for react in reacts {
                    let mut r = react.clone();
                    if let Some(s) = r
                        .get("content")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                    {
                        if let Ok(parsed_c) = serde_json::from_str::<Value>(&s) {
                            r["content"] = parsed_c;
                        }
                    }
                    let obj = ZaloReaction::from_raw(&ctx.uid, r, false);
                    if obj.is_self && !self_listen {
                        continue;
                    }
                    let _ = tx.send(ZaloEvent::Reaction(obj));
                }
            }
            if let Some(react_groups) = decoded
                .pointer("/data/reactGroups")
                .and_then(|v| v.as_array())
            {
                for react in react_groups {
                    let mut r = react.clone();
                    if let Some(s) = r
                        .get("content")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                    {
                        if let Ok(parsed_c) = serde_json::from_str::<Value>(&s) {
                            r["content"] = parsed_c;
                        }
                    }
                    let obj = ZaloReaction::from_raw(&ctx.uid, r, true);
                    if obj.is_self && !self_listen {
                        continue;
                    }
                    let _ = tx.send(ZaloEvent::Reaction(obj));
                }
            }
        }
    } else if cmd == 610 || cmd == 611 {
        if let Some(decoded) = decode(&parsed, cipher_key) {
            let is_group = cmd == 611;
            let key = if is_group { "reactGroups" } else { "reacts" };
            if let Some(reacts) = decoded
                .get("data")
                .and_then(|d| d.get(key))
                .and_then(|v| v.as_array())
            {
                let objs = reacts
                    .iter()
                    .map(|r| ZaloReaction::from_raw(&ctx.uid, r.clone(), is_group))
                    .collect();
                let _ = tx.send(ZaloEvent::OldReactions(objs, is_group));
            }
        }
    } else if cmd == 510 && sub_cmd == 1 {
        if let Some(decoded) = decode(&parsed, cipher_key) {
            if let Some(msgs) = decoded.pointer("/data/msgs").and_then(|v| v.as_array()) {
                let mut out = Vec::with_capacity(msgs.len());
                for msg in msgs {
                    if let Ok(md) = serde_json::from_value::<ZaloMessageData>(msg.clone()) {
                        out.push(ZaloMessage::from_raw(&ctx.uid, ThreadType::User, md));
                    }
                }
                let _ = tx.send(ZaloEvent::OldMessages(out, ThreadType::User));
            }
        }
    } else if cmd == 511 && sub_cmd == 1 {
        if let Some(decoded) = decode(&parsed, cipher_key) {
            if let Some(msgs) = decoded
                .pointer("/data/groupMsgs")
                .and_then(|v| v.as_array())
            {
                let mut out = Vec::with_capacity(msgs.len());
                for msg in msgs {
                    if let Ok(md) = serde_json::from_value::<ZaloMessageData>(msg.clone()) {
                        out.push(ZaloMessage::from_raw(&ctx.uid, ThreadType::Group, md));
                    }
                }
                let _ = tx.send(ZaloEvent::OldMessages(out, ThreadType::Group));
            }
        }
    } else if cmd == 602 && sub_cmd == 0 {
        if let Some(decoded) = decode(&parsed, cipher_key) {
            if let Some(actions) = decoded.pointer("/data/actions").and_then(|v| v.as_array()) {
                for action in actions {
                    if action.get("act_type").and_then(|v| v.as_str()) == Some("typing") {
                        let raw = action.get("data").and_then(|v| v.as_str()).unwrap_or("");
                        if let Ok(typing_data) =
                            serde_json::from_str::<Value>(&format!("{{{raw}}}"))
                        {
                            match action.get("act").and_then(|v| v.as_str()) {
                                Some("typing") => {
                                    let _ = tx.send(ZaloEvent::Typing(ZaloTyping::from_raw(
                                        ThreadType::User,
                                        typing_data,
                                    )));
                                }
                                Some("gtyping") => {
                                    let _ = tx.send(ZaloEvent::Typing(ZaloTyping::from_raw(
                                        ThreadType::Group,
                                        typing_data,
                                    )));
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
    } else if cmd == 502 && sub_cmd == 0 {
        if let Some(decoded) = decode(&parsed, cipher_key) {
            if let Some(delivereds) = decoded
                .pointer("/data/delivereds")
                .and_then(|v| v.as_array())
            {
                if !delivereds.is_empty() {
                    let objs = delivereds
                        .iter()
                        .map(|d| {
                            ZaloDeliveredMessage::from_raw(&ctx.uid, ThreadType::User, d.clone())
                        })
                        .collect();
                    let _ = tx.send(ZaloEvent::DeliveredMessages(objs));
                }
            }
            if let Some(seens) = decoded.pointer("/data/seens").and_then(|v| v.as_array()) {
                if !seens.is_empty() {
                    let objs = seens
                        .iter()
                        .map(|s| ZaloSeenMessage::from_raw(&ctx.uid, ThreadType::User, s.clone()))
                        .collect();
                    let _ = tx.send(ZaloEvent::SeenMessages(objs));
                }
            }
        }
    } else if cmd == 522 && sub_cmd == 0 {
        if let Some(decoded) = decode(&parsed, cipher_key) {
            if let Some(delivereds) = decoded
                .pointer("/data/delivereds")
                .and_then(|v| v.as_array())
            {
                if !delivereds.is_empty() {
                    let objs = delivereds
                        .iter()
                        .map(|d| {
                            ZaloDeliveredMessage::from_raw(&ctx.uid, ThreadType::Group, d.clone())
                        })
                        .filter(|d| self_listen || !d.is_self)
                        .collect();
                    let _ = tx.send(ZaloEvent::DeliveredMessages(objs));
                }
            }
            if let Some(seens) = decoded
                .pointer("/data/groupSeens")
                .and_then(|v| v.as_array())
            {
                if !seens.is_empty() {
                    let objs = seens
                        .iter()
                        .map(|s| ZaloSeenMessage::from_raw(&ctx.uid, ThreadType::Group, s.clone()))
                        .filter(|s| self_listen || !s.is_self)
                        .collect();
                    let _ = tx.send(ZaloEvent::SeenMessages(objs));
                }
            }
        }
    }

    None
}
