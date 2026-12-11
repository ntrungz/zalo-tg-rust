use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use std::fmt;
use std::path::PathBuf;

pub fn de_str<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let v = Option::<Value>::deserialize(deserializer)?;
    Ok(match v {
        Some(Value::String(s)) => s,
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    })
}

pub fn de_opt_str<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let v = Option::<Value>::deserialize(deserializer)?;
    Ok(match v {
        Some(Value::String(s)) => Some(s),
        Some(Value::Number(n)) => Some(n.to_string()),
        Some(Value::Bool(b)) => Some(b.to_string()),
        Some(Value::Null) | None => None,
        Some(other) => Some(other.to_string()),
    })
}

pub fn de_i64<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: Deserializer<'de>,
{
    let v = Option::<Value>::deserialize(deserializer)?;
    Ok(match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    })
}

pub fn de_opt_i64<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    let v = Option::<Value>::deserialize(deserializer)?;
    Ok(match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    })
}

pub fn de_usize_clamped<'de, D>(deserializer: D) -> Result<usize, D::Error>
where
    D: Deserializer<'de>,
{
    let v = Option::<Value>::deserialize(deserializer)?;
    Ok(match v {
        Some(Value::Number(n)) => {
            if let Some(u) = n.as_u64() {
                u as usize
            } else if let Some(i) = n.as_i64() {
                i.max(0) as usize
            } else if let Some(f) = n.as_f64() {
                if f <= 0.0 {
                    0
                } else {
                    f as usize
                }
            } else {
                0
            }
        }
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0).max(0) as usize,
        _ => 0,
    })
}

pub fn de_u8_clamped<'de, D>(deserializer: D) -> Result<u8, D::Error>
where
    D: Deserializer<'de>,
{
    let v = Option::<Value>::deserialize(deserializer)?;
    Ok(match v {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0).clamp(0, 255) as u8,
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0).clamp(0, 255) as u8,
        _ => 0,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum ThreadType {
    User = 0,
    Group = 1,
}

impl ThreadType {
    pub fn as_u8(self) -> u8 {
        self as u8
    }
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::User),
            1 => Some(Self::Group),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum CloseReason {
    ManualClosure = 1000,
    AbnormalClosure = 1006,
    DuplicateConnection = 3000,
    KickConnection = 3003,
    Other(u16),
}

impl CloseReason {
    pub fn from_code(code: u16) -> Self {
        match code {
            1000 => Self::ManualClosure,
            1006 => Self::AbnormalClosure,
            3000 => Self::DuplicateConnection,
            3003 => Self::KickConnection,
            other => Self::Other(other),
        }
    }
    pub fn code(self) -> u16 {
        match self {
            Self::ManualClosure => 1000,
            Self::AbnormalClosure => 1006,
            Self::DuplicateConnection => 3000,
            Self::KickConnection => 3003,
            Self::Other(c) => c,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reactions {
    Heart,
    Like,
    Haha,
    Wow,
    Cry,
    Angry,
    Kiss,
    TearsOfJoy,
    Shit,
    Rose,
    BrokenHeart,
    Dislike,
    Love,
    Confused,
    Wink,
    Fade,
    Sun,
    Birthday,
    Bomb,
    Ok,
    Peace,
    Thanks,
    Punch,
    Share,
    Pray,
    No,
    Bad,
    LoveYou,
    Sad,
    VerySad,
    Cool,
    Nerd,
    BigSmile,
    Sunglasses,
    Neutral,
    SadFace,
    Bye,
    Sleepy,
    Wipe,
    Dig,
    Anguish,
    Handclap,
    AngryFace,
    FChair,
    LChair,
    RChair,
    Silent,
    Surprise,
    Embarrassed,
    Afraid,
    Sad2,
    BigLaugh,
    Rich,
    Beer,
    None,
    Custom(String),
}

impl Reactions {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Heart => "/-heart",
            Self::Like => "/-strong",
            Self::Haha => ":>",
            Self::Wow => ":o",
            Self::Cry => ":-((",
            Self::Angry => ":-h",
            Self::Kiss => ":-*",
            Self::TearsOfJoy => ":')",
            Self::Shit => "/-shit",
            Self::Rose => "/-rose",
            Self::BrokenHeart => "/-break",
            Self::Dislike => "/-weak",
            Self::Love => ";xx",
            Self::Confused => ";-/",
            Self::Wink => ";-)",
            Self::Fade => "/-fade",
            Self::Sun => "/-li",
            Self::Birthday => "/-bd",
            Self::Bomb => "/-bome",
            Self::Ok => "/-ok",
            Self::Peace => "/-v",
            Self::Thanks => "/-thanks",
            Self::Punch => "/-punch",
            Self::Share => "/-share",
            Self::Pray => "_()_",
            Self::No => "/-no",
            Self::Bad => "/-bad",
            Self::LoveYou => "/-loveu",
            Self::Sad => "--b",
            Self::VerySad => ":((",
            Self::Cool => "x-)",
            Self::Nerd => "8-)",
            Self::BigSmile => ";-d",
            Self::Sunglasses => "b-)",
            Self::Neutral => ":--|",
            Self::SadFace => "p-(",
            Self::Bye => ":-bye",
            Self::Sleepy => "|-)",
            Self::Wipe => ":wipe",
            Self::Dig => ":-dig",
            Self::Anguish => "&-(",
            Self::Handclap => ":handclap",
            Self::AngryFace => ">-|",
            Self::FChair => ":-f",
            Self::LChair => ":-l",
            Self::RChair => ":-r",
            Self::Silent => ";-x",
            Self::Surprise => ":-o",
            Self::Embarrassed => ";-s",
            Self::Afraid => ";-a",
            Self::Sad2 => ":-<",
            Self::BigLaugh => ":))",
            Self::Rich => "$-)",
            Self::Beer => "/-beer",
            Self::None => "",
            Self::Custom(s) => s.as_str(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ZaloApiError {
    pub message: String,
    pub code: Option<i64>,
}

impl fmt::Display for ZaloApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(code) = self.code {
            write!(f, "ZaloApiError({code}): {}", self.message)
        } else {
            write!(f, "ZaloApiError: {}", self.message)
        }
    }
}

impl std::error::Error for ZaloApiError {}

pub fn val_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Credentials {
    pub imei: String,
    pub cookie: Value,
    #[serde(rename = "userAgent")]
    pub user_agent: String,
    #[serde(default)]
    pub language: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ZaloTMention {
    #[serde(default, deserialize_with = "de_str")]
    pub uid: String,
    #[serde(default, deserialize_with = "de_usize_clamped")]
    pub pos: usize,
    #[serde(default, deserialize_with = "de_usize_clamped")]
    pub len: usize,
    #[serde(default, deserialize_with = "de_u8_clamped")]
    pub r#type: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ZaloTQuote {
    #[serde(default, deserialize_with = "de_str")]
    pub owner_id: String,
    #[serde(default, deserialize_with = "de_i64")]
    pub cli_msg_id: i64,
    #[serde(default, deserialize_with = "de_i64")]
    pub global_msg_id: i64,
    #[serde(default, deserialize_with = "de_i64")]
    pub cli_msg_type: i64,
    #[serde(default, deserialize_with = "de_i64")]
    pub ts: i64,
    #[serde(default, deserialize_with = "de_str")]
    pub msg: String,
    #[serde(default, deserialize_with = "de_str")]
    pub attach: String,
    #[serde(default, deserialize_with = "de_str")]
    pub from_d: String,
    #[serde(default, deserialize_with = "de_i64")]
    pub ttl: i64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ZaloMessageData {
    #[serde(default)]
    pub content: Value,
    #[serde(default, deserialize_with = "de_str")]
    pub msg_id: String,
    #[serde(default, deserialize_with = "de_opt_str")]
    pub cli_msg_id: Option<String>,
    #[serde(default, deserialize_with = "de_opt_str")]
    pub real_msg_id: Option<String>,
    #[serde(default, deserialize_with = "de_str")]
    pub uid_from: String,
    #[serde(default, deserialize_with = "de_opt_str")]
    pub d_name: Option<String>,
    #[serde(default, deserialize_with = "de_str")]
    pub id_to: String,
    #[serde(default, deserialize_with = "de_str")]
    pub ts: String,
    #[serde(default, deserialize_with = "de_opt_str")]
    pub msg_type: Option<String>,
    #[serde(default, deserialize_with = "de_opt_i64")]
    pub ttl: Option<i64>,
    #[serde(default)]
    pub quote: Option<ZaloTQuote>,
    #[serde(default)]
    pub mentions: Option<Vec<ZaloTMention>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone)]
pub struct ZaloMessage {
    pub thread_type: ThreadType,
    pub thread_id: String,
    pub is_self: bool,
    pub data: ZaloMessageData,
}

impl ZaloMessage {
    pub fn from_raw(uid: &str, thread_type: ThreadType, mut data: ZaloMessageData) -> Self {
        let is_self = data.uid_from == "0";
        let thread_id = match thread_type {
            ThreadType::User => {
                if is_self {
                    data.id_to.clone()
                } else {
                    data.uid_from.clone()
                }
            }
            ThreadType::Group => data.id_to.clone(),
        };
        if thread_type == ThreadType::User && data.id_to == "0" {
            data.id_to = uid.to_string();
        }
        if data.uid_from == "0" {
            data.uid_from = uid.to_string();
        }
        Self {
            thread_type,
            thread_id,
            is_self,
            data,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ZaloUndo {
    pub data: Value,
    pub thread_id: String,
    pub is_self: bool,
    pub is_group: bool,
}

impl ZaloUndo {
    pub fn from_raw(uid: &str, mut data: Value, is_group: bool) -> Self {
        let uid_from = data.get("uidFrom").map(val_str).unwrap_or_default();
        let id_to = data.get("idTo").map(val_str).unwrap_or_default();
        let is_self = uid_from == "0";
        let thread_id = if is_group || is_self {
            id_to.clone()
        } else {
            uid_from.clone()
        };
        if id_to == "0" {
            data["idTo"] = Value::String(uid.to_string());
        }
        if uid_from == "0" {
            data["uidFrom"] = Value::String(uid.to_string());
        }
        Self {
            data,
            thread_id,
            is_self,
            is_group,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ZaloReaction {
    pub data: Value,
    pub thread_id: String,
    pub is_self: bool,
    pub is_group: bool,
}

impl ZaloReaction {
    pub fn from_raw(uid: &str, mut data: Value, is_group: bool) -> Self {
        let uid_from = data.get("uidFrom").map(val_str).unwrap_or_default();
        let id_to = data.get("idTo").map(val_str).unwrap_or_default();
        let is_self = uid_from == "0";
        let thread_id = if is_group || is_self {
            id_to.clone()
        } else {
            uid_from.clone()
        };
        if id_to == "0" {
            data["idTo"] = Value::String(uid.to_string());
        }
        if uid_from == "0" {
            data["uidFrom"] = Value::String(uid.to_string());
        }
        Self {
            data,
            thread_id,
            is_self,
            is_group,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ZaloGroupEvent {
    pub r#type: String,
    pub act: String,
    pub data: Value,
    pub thread_id: String,
    pub is_self: bool,
}

pub fn get_group_event_type(act: &str) -> &'static str {
    match act {
        "join_request" => "join_request",
        "join" => "join",
        "leave" => "leave",
        "remove_member" => "remove_member",
        "block_member" => "block_member",
        "update_setting" => "update_setting",
        "update_avatar" => "update_avatar",
        "update" => "update",
        "new_link" => "new_link",
        "add_admin" => "add_admin",
        "remove_admin" => "remove_admin",
        "new_pin_topic" => "new_pin_topic",
        "update_pin_topic" => "update_pin_topic",
        "update_topic" => "update_topic",
        "update_board" => "update_board",
        "remove_board" => "remove_board",
        "reorder_pin_topic" => "reorder_pin_topic",
        "unpin_topic" => "unpin_topic",
        "remove_topic" => "remove_topic",
        "accept_remind" => "accept_remind",
        "reject_remind" => "reject_remind",
        "remind_topic" => "remind_topic",
        _ => "unknown",
    }
}

impl ZaloGroupEvent {
    pub fn from_raw(uid: &str, data: Value, act: &str) -> Self {
        let ev_type = get_group_event_type(act).to_string();
        let thread_id = data
            .get("group_id")
            .or_else(|| data.get("groupId"))
            .map(val_str)
            .unwrap_or_default();

        let is_self = match ev_type.as_str() {
            "join_request" => false,
            "new_pin_topic" | "unpin_topic" | "update_pin_topic" | "reorder_pin_topic" => {
                data.get("actorId").map(val_str).as_deref() == Some(uid)
            }
            "update_board" | "remove_board" => {
                data.get("sourceId").map(val_str).as_deref() == Some(uid)
            }
            "accept_remind" | "reject_remind" => data
                .get("updateMembers")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().any(|m| val_str(m) == uid))
                .unwrap_or(false),
            "remind_topic" => data.get("creatorId").map(val_str).as_deref() == Some(uid),
            _ => {
                let in_members = data
                    .get("updateMembers")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .any(|m| m.get("id").map(val_str).as_deref() == Some(uid))
                    })
                    .unwrap_or(false);
                let is_source = data.get("sourceId").map(val_str).as_deref() == Some(uid);
                in_members || is_source
            }
        };

        Self {
            r#type: ev_type,
            act: act.to_string(),
            data,
            thread_id,
            is_self,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ZaloFriendEvent {
    pub r#type: u8,
    pub data: Value,
    pub thread_id: String,
    pub is_self: bool,
}

pub fn get_friend_event_type(act: &str) -> u8 {
    match act {
        "add" => 0,
        "remove" => 1,
        "req_v2" => 2,
        "undo_req" => 3,
        "reject" => 4,
        "seen_fr_req" => 5,
        "block" => 6,
        "unblock" => 7,
        "block_call" => 8,
        "unblock_call" => 9,
        "pin_unpin" => 10,
        "pin_create" => 11,
        _ => 12,
    }
}

impl ZaloFriendEvent {
    pub fn from_raw(uid: &str, data: Value, act: &str) -> Self {
        let ev_type = get_friend_event_type(act);
        match ev_type {
            0 | 1 | 6 | 7 | 8 | 9 => Self {
                r#type: ev_type,
                thread_id: val_str(&data),
                is_self: !matches!(ev_type, 0 | 1),
                data,
            },
            2 | 3 | 4 => Self {
                r#type: ev_type,
                thread_id: data.get("toUid").map(val_str).unwrap_or_default(),
                is_self: data.get("fromUid").map(val_str).as_deref() == Some(uid),
                data,
            },
            5 => Self {
                r#type: ev_type,
                thread_id: uid.to_string(),
                is_self: true,
                data,
            },
            10 | 11 => Self {
                r#type: ev_type,
                thread_id: data.get("conversationId").map(val_str).unwrap_or_default(),
                is_self: data.get("actorId").map(val_str).as_deref() == Some(uid),
                data,
            },
            _ => Self {
                r#type: 12,
                data: Value::String(data.to_string()),
                thread_id: String::new(),
                is_self: false,
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct ZaloTyping {
    pub r#type: ThreadType,
    pub data: Value,
    pub thread_id: String,
    pub is_self: bool,
}

impl ZaloTyping {
    pub fn from_raw(thread_type: ThreadType, data: Value) -> Self {
        let thread_id = match thread_type {
            ThreadType::User => data.get("uid").map(val_str).unwrap_or_default(),
            ThreadType::Group => data.get("gid").map(val_str).unwrap_or_default(),
        };
        Self {
            r#type: thread_type,
            data,
            thread_id,
            is_self: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ZaloSeenMessage {
    pub r#type: ThreadType,
    pub data: Value,
    pub thread_id: String,
    pub is_self: bool,
}

impl ZaloSeenMessage {
    pub fn from_raw(uid: &str, thread_type: ThreadType, data: Value) -> Self {
        match thread_type {
            ThreadType::User => Self {
                r#type: ThreadType::User,
                thread_id: data.get("idTo").map(val_str).unwrap_or_default(),
                is_self: false,
                data,
            },
            ThreadType::Group => {
                let is_self = data
                    .get("seenUids")
                    .and_then(|v| v.as_array())
                    .map(|arr| arr.iter().any(|x| val_str(x) == uid))
                    .unwrap_or(false);
                Self {
                    r#type: ThreadType::Group,
                    thread_id: data.get("groupId").map(val_str).unwrap_or_default(),
                    is_self,
                    data,
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ZaloDeliveredMessage {
    pub r#type: ThreadType,
    pub data: Value,
    pub thread_id: String,
    pub is_self: bool,
}

impl ZaloDeliveredMessage {
    pub fn from_raw(uid: &str, thread_type: ThreadType, data: Value) -> Self {
        match thread_type {
            ThreadType::User => {
                let thread_id = data
                    .get("deliveredUids")
                    .and_then(|v| v.as_array())
                    .and_then(|arr| arr.first())
                    .map(val_str)
                    .unwrap_or_default();
                Self {
                    r#type: ThreadType::User,
                    thread_id,
                    is_self: false,
                    data,
                }
            }
            ThreadType::Group => {
                let is_self = data
                    .get("deliveredUids")
                    .and_then(|v| v.as_array())
                    .map(|arr| arr.iter().any(|x| val_str(x) == uid))
                    .unwrap_or(false);
                Self {
                    r#type: ThreadType::Group,
                    thread_id: data.get("groupId").map(val_str).unwrap_or_default(),
                    is_self,
                    data,
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum ZaloEvent {
    Connected,
    Disconnected { code: u16, reason: String },
    Closed { code: u16, reason: String },
    Error(String),
    CipherKey(String),
    Message(ZaloMessage),
    OldMessages(Vec<ZaloMessage>, ThreadType),
    Undo(ZaloUndo),
    Reaction(ZaloReaction),
    OldReactions(Vec<ZaloReaction>, bool),
    GroupEvent(ZaloGroupEvent),
    FriendEvent(ZaloFriendEvent),
    Typing(ZaloTyping),
    SeenMessages(Vec<ZaloSeenMessage>),
    DeliveredMessages(Vec<ZaloDeliveredMessage>),
    UploadAttachment { file_id: String, file_url: String },
}

#[derive(Debug, Clone)]
pub enum LoginQrEvent {
    QrCodeGenerated {
        code: String,
        image_base64: String,
        image_path: PathBuf,
    },
    QrCodeExpired,
    QrCodeScanned {
        display_name: String,
    },
    QrCodeDeclined,
    GotLoginInfo {
        credentials: Credentials,
    },
}

#[derive(Debug, Clone, Default)]
pub struct MessageStyle {
    pub start: usize,
    pub len: usize,
    pub st: String,
}

#[derive(Debug, Clone, Default)]
pub struct SendMessageMention {
    pub pos: usize,
    pub uid: String,
    pub len: usize,
}

#[derive(Debug, Clone, Default)]
pub struct SendMessageQuote {
    pub content: Value,
    pub msg_type: String,
    pub uid_from: String,
    pub msg_id: String,
    pub cli_msg_id: String,
    pub ts: String,
    pub ttl: i64,
    pub property_ext: Value,
}

#[derive(Debug, Clone)]
pub struct ImageMetadata {
    pub width: u32,
    pub height: u32,
    pub total_size: u64,
}

#[derive(Debug, Clone)]
pub enum AttachmentSource {
    Path(PathBuf),
    Bytes {
        filename: String,
        data: Vec<u8>,
        metadata: Option<ImageMetadata>,
    },
}

#[derive(Debug, Clone, Default)]
pub struct MessageContent {
    pub msg: String,
    pub styles: Vec<MessageStyle>,
    pub urgency: Option<u8>,
    pub mentions: Vec<SendMessageMention>,
    pub quote: Option<SendMessageQuote>,
    pub attachments: Vec<AttachmentSource>,
    pub ttl: Option<i64>,
}

impl From<&str> for MessageContent {
    fn from(s: &str) -> Self {
        Self {
            msg: s.to_string(),
            ..Default::default()
        }
    }
}

impl From<String> for MessageContent {
    fn from(s: String) -> Self {
        Self {
            msg: s,
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SendVoiceOptions {
    pub voice_url: String,
    pub ttl: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct SendVideoOptions {
    pub video_url: String,
    pub thumbnail_url: String,
    pub msg: Option<String>,
    pub duration: Option<u64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub ttl: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct UndoOptions {
    pub msg_id: String,
    pub cli_msg_id: String,
}

#[derive(Debug, Clone)]
pub struct ReactionDest {
    pub msg_id: String,
    pub cli_msg_id: String,
    pub thread_id: String,
    pub thread_type: ThreadType,
}

#[derive(Debug, Clone, Default)]
pub struct CreatePollOptions {
    pub question: String,
    pub options: Vec<String>,
    pub expired_time: i64,
    pub allow_multi_choices: bool,
    pub allow_add_new_option: bool,
    pub hide_vote_preview: bool,
    pub is_anonymous: bool,
}

#[derive(Debug, Clone)]
pub struct ReviewPendingMemberOptions {
    pub members: Vec<String>,
    pub is_approve: bool,
}

#[derive(Debug, Clone, Default)]
pub struct GroupInviteBoxListParams {
    pub page: Option<u32>,
    pub count: Option<u32>,
    pub mpage: Option<u32>,
    pub mcount: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_resilient_message_deserialization_and_normalization() {
        let raw = json!({
            "content": "hello @all",
            "msgId": 7777777777777777777_u64,
            "cliMsgId": 1700000000001_i64,
            "uidFrom": "0",
            "idTo": 999888,
            "ts": 1700000000123_i64,
            "ttl": "0",
            "mentions": [
                { "uid": -1, "pos": -2, "len": 4, "type": 1 },
                { "uid": 12345, "pos": 6, "len": 3, "type": "0" }
            ],
            "quote": {
                "ownerId": 555666,
                "cliMsgId": "1002",
                "globalMsgId": 1001,
                "cliMsgType": 1,
                "ts": "1700000000000",
                "msg": 1234,
                "ttl": "0"
            }
        });

        let md: ZaloMessageData = serde_json::from_value(raw).unwrap();
        assert_eq!(md.msg_id, "7777777777777777777");
        assert_eq!(md.cli_msg_id.as_deref(), Some("1700000000001"));
        assert_eq!(md.id_to, "999888");
        assert_eq!(md.ttl, Some(0));

        let mentions = md.mentions.as_ref().unwrap();
        assert_eq!(mentions[0].uid, "-1");
        assert_eq!(mentions[0].pos, 0); // clamped from -2
        assert_eq!(mentions[1].uid, "12345");
        assert_eq!(mentions[1].r#type, 0);

        let q = md.quote.as_ref().unwrap();
        assert_eq!(q.owner_id, "555666");
        assert_eq!(q.cli_msg_id, 1002);
        assert_eq!(q.msg, "1234");

        let user_msg = ZaloMessage::from_raw("111222", ThreadType::User, md.clone());
        assert!(user_msg.is_self);
        assert_eq!(user_msg.thread_id, "999888");
        assert_eq!(user_msg.data.uid_from, "111222");

        let group_msg = ZaloMessage::from_raw("111222", ThreadType::Group, md);
        assert!(group_msg.is_self);
        assert_eq!(group_msg.thread_id, "999888");
        assert_eq!(group_msg.data.uid_from, "111222");
    }

    #[test]
    fn test_reaction_and_undo_normalization() {
        let r = ZaloReaction::from_raw("111", json!({ "uidFrom": "222", "idTo": "0" }), false);
        assert!(!r.is_self);
        assert_eq!(r.thread_id, "222");
        assert_eq!(r.data["idTo"], "111");

        let u = ZaloUndo::from_raw("111", json!({ "uidFrom": "0", "idTo": "333" }), true);
        assert!(u.is_self);
        assert!(u.is_group);
        assert_eq!(u.thread_id, "333");
        assert_eq!(u.data["uidFrom"], "111");
    }
}
