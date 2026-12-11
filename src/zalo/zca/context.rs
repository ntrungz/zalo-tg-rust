use crate::zalo::zca::cookies::CookieJar;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Mutex;
use tokio::sync::oneshot;

#[derive(Debug, Clone)]
pub struct ZaloOptions {
    pub self_listen: bool,
    pub check_update: bool,
    pub logging: bool,
    pub api_type: u32,
    pub api_version: u32,
}

impl Default for ZaloOptions {
    fn default() -> Self {
        Self {
            self_listen: true,
            check_update: false,
            logging: false,
            api_type: 30,
            api_version: 671,
        }
    }
}

pub struct ZaloContext {
    pub options: ZaloOptions,
    pub imei: String,
    pub user_agent: String,
    pub language: String,
    pub cookie: CookieJar,
    pub secret_key: String,
    pub uid: String,
    pub settings: Value,
    pub extra_ver: Value,
    pub login_info: Value,
    pub zpw_service_map: Value,
    pub zpw_ws: Vec<String>,
    pub http_client: reqwest::Client,
    pub upload_callbacks: Mutex<HashMap<String, oneshot::Sender<(String, String)>>>,
}
