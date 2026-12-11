pub use crate::zalo::zca::models::{ZaloMessage, ZaloMessageData, ZaloTMention, ZaloTQuote};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;

pub mod msg_types {
    pub const TEXT: &str = "webchat";
    pub const PHOTO: &str = "chat.photo";
    pub const VOICE: &str = "chat.voice";
    pub const STICKER: &str = "chat.sticker";
    pub const DOODLE: &str = "chat.doodle";
    pub const LINK: &str = "chat.recommended";
    pub const VIDEO: &str = "chat.video.msg";
    pub const FILE: &str = "share.file";
    pub const GIF: &str = "chat.gif";
    pub const LOCATION: &str = "chat.location.new";
    pub const WEBCONTENT: &str = "chat.webcontent";
    pub const POLL: &str = "group.poll";
    pub const CONTACT: &str = "chat.forward";
    pub const ECARD: &str = "chat.ecard";
    pub const DELETE: &str = "chat.delete";
}

/// Parsed content object for Zalo media / attachment / rich-text messages.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ZaloMediaContent {
    #[serde(default)]
    pub href: Option<String>,
    #[serde(default)]
    pub thumb: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub params: Option<String>,
    #[serde(default)]
    pub action: Option<String>,
    #[serde(default)]
    pub childnumber: Option<u32>,
    #[serde(default)]
    pub r#type: Option<Value>,
    // Sticker fields
    #[serde(default)]
    pub id: Option<Value>,
    #[serde(default)]
    pub cat_id: Option<Value>,
    #[serde(default)]
    pub cate_id: Option<Value>,
    // Contact card fields
    #[serde(default)]
    pub contact_uid: Option<Value>,
    #[serde(default)]
    pub qr_code_url: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ZaloGridInfo {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub avt: Option<String>,
    #[serde(default)]
    pub total_member: Option<usize>,
    #[serde(default)]
    pub mem_ver_list: Vec<String>,
    #[serde(default)]
    pub current_mems: Vec<ZaloGroupMember>,
    #[serde(default)]
    pub admin_ids: Vec<String>,
    #[serde(default)]
    pub creator_id: Option<String>,
    #[serde(default)]
    pub has_more_member: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ZaloGroupMember {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub d_name: Option<String>,
    #[serde(default)]
    pub zalo_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ZaloGroupInfoResponse {
    #[serde(default)]
    pub grid_info_map: HashMap<String, ZaloGridInfo>,
}
