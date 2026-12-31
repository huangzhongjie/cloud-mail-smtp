//! cloud-mail HTTP API 客户端。
//!
//! 接口文档：<https://docs.skymail.ink/api/api-doc>
//! 响应统一为 `{ code, message, data }`，`code == 200` 表示成功；
//! 除 `/api/login` 外，请求头 `Authorization` 需填入登录返回的 JWT（不带 Bearer 前缀）。

use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use reqwest::Method;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{Mutex, RwLock};
use tracing::warn;

use crate::model::{Account, CustomFolder, EmailItem, EmailListData};

#[derive(Debug, Clone, thiserror::Error)]
#[error("cloud-mail api error (code={code}): {message}")]
pub struct ApiError {
    pub code: i64,
    pub message: String,
}

impl ApiError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        let raw: String = message.into();
        let mut msg = String::with_capacity(raw.len().min(320));
        let mut last_space = false;
        let mut n = 0usize;
        for ch in raw.chars() {
            if ch.is_whitespace() {
                if !last_space {
                    msg.push(' ');
                    n += 1;
                }
                last_space = true;
            } else {
                msg.push(ch);
                n += 1;
                last_space = false;
            }
            if n >= 300 {
                msg.push('…');
                break;
            }
        }
        ApiError {
            code,
            message: msg.trim().to_string(),
        }
    }

    pub fn transient(&self) -> bool {
        self.code == 0 || self.code >= 500
    }
}

#[derive(Clone)]
struct Credentials {
    email: String,
    password: String,
}

#[derive(Deserialize)]
struct Envelope {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    message: String,
    #[serde(default)]
    data: Value,
}

pub struct ApiClient {
    http: reqwest::Client,
    base_url: String,
    creds: RwLock<Credentials>,
    token: RwLock<Option<String>>,
    login_lock: Mutex<()>,
}

pub fn build_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .connect_timeout(Duration::from_secs(15))
        .user_agent(concat!("cloud-mail-smtp/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("build http client")
}

pub async fn api_login(
    http: &reqwest::Client,
    base_url: &str,
    email: &str,
    password: &str,
) -> Result<String, ApiError> {
    let url = format!("{}/api/login", base_url.trim_end_matches('/'));
    let mut attempt = 0u32;
    loop {
        let res: Result<String, ApiError> = async {
            let resp = http
                .post(&url)
                .json(&json!({ "email": email, "password": password }))
                .send()
                .await
                .map_err(|e| ApiError::new(0, format!("登录请求失败: {}", e)))?;
            let status = resp.status().as_u16() as i64;
            let text = resp.text().await.unwrap_or_default();
            let env: Envelope = serde_json::from_str(&text).map_err(|_| {
                ApiError::new(status, format!("登录响应解析失败: {}", truncate(&text)))
            })?;
            if env.code != 200 {
                return Err(ApiError::new(env.code, env.message));
            }
            env.data
                .get("token")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .ok_or_else(|| ApiError::new(500, "登录响应缺少 token"))
        }
        .await;

        match res {
            Ok(t) => return Ok(t),
            Err(e) if (e.transient() || e.code >= 500) && attempt < 3 => {
                attempt += 1;
                warn!(
                    "登录接口临时失败（第 {} 次重试，{}ms 后）: {}",
                    attempt,
                    400 * attempt as u64,
                    e
                );
                tokio::time::sleep(Duration::from_millis(400 * attempt as u64)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

#[derive(Debug, Clone)]
pub struct EmailQuery {
    /// 0 收件 / 1 发件（仅默认邮箱使用）
    pub kind: i32,
    /// 账号过滤：`None` = 全部邮箱（allReceive=1）；`Some(id)` = 单个邮箱（allReceive=0）
    pub account_id: Option<u64>,
    /// 0 按最新在前（desc），1 按最旧在前（asc）；回收站固定按时间+ID 倒序
    pub time_sort: i32,
    /// 游标邮件 id；0 表示第一页
    pub email_id: u64,
    /// 回收站复合游标的 createTime（必须来自上一页最后一条）
    pub create_time: Option<String>,
    pub size: u32,
    pub text: Option<String>,
    pub search_type: Option<String>,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    /// 自定义文件夹 ID；None 表示默认邮箱。自定义文件夹跨账号、跨收发件类型。
    pub folder_id: Option<u64>,
    /// true 时请求 `folder=trash`（后端对应 isDel=2，且包含全部邮箱和自定义文件夹）
    pub trash: bool,
    /// true 时请求 `/api/star/list`（用户级星标视图，跨邮箱/跨文件夹，仅含正常邮件）
    pub star: bool,
}

impl Default for EmailQuery {
    fn default() -> Self {
        EmailQuery {
            kind: 0,
            account_id: None,
            time_sort: 0,
            email_id: 0,
            create_time: None,
            size: 50,
            text: None,
            search_type: None,
            start_date: None,
            end_date: None,
            folder_id: None,
            trash: false,
            star: false,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SendAttachment {
    pub filename: String,
    pub content: String,
    pub content_type: String,
    pub size: usize,
    #[serde(rename = "type")]
    pub mime_type: String,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SendPayload {
    pub account_id: u64,
    pub name: String,
    pub receive_email: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cc_email: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub bcc_email: Vec<String>,
    pub subject: String,
    pub content: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub send_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email_id: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<SendAttachment>,
}

impl ApiClient {
    pub fn new(base_url: &str, email: &str, password: &str) -> Arc<Self> {
        let creds = Credentials {
            email: email.to_string(),
            password: password.to_string(),
        };
        Arc::new(ApiClient {
            http: build_http_client(),
            base_url: base_url.trim_end_matches('/').to_string(),
            creds: RwLock::new(creds),
            token: RwLock::new(None),
            login_lock: Mutex::new(()),
        })
    }

    pub async fn set_token(&self, token: String) {
        *self.token.write().await = Some(token);
    }

    pub async fn password_matches(&self, password: &str) -> bool {
        self.creds.read().await.password == password
    }

    pub async fn replace_credentials(&self, password: String, token: String) {
        self.creds.write().await.password = password;
        *self.token.write().await = Some(token);
    }

    async fn current_token(&self) -> Result<String, ApiError> {
        if let Some(t) = self.token.read().await.clone() {
            return Ok(t);
        }
        self.relogin(false).await
    }

    async fn relogin(&self, force: bool) -> Result<String, ApiError> {
        let _guard = self.login_lock.lock().await;
        if !force {
            if let Some(t) = self.token.read().await.clone() {
                return Ok(t);
            }
        }
        let (email, password) = {
            let c = self.creds.read().await;
            (c.email.clone(), c.password.clone())
        };
        let token = api_login(&self.http, &self.base_url, &email, &password).await?;
        *self.token.write().await = Some(token.clone());
        Ok(token)
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        query: &[(String, String)],
        body: Option<&Value>,
    ) -> Result<Value, ApiError> {
        let mut relogins: u32 = 0;
        let mut same_token_retries: u32 = 0;
        let mut server_retries: u32 = 0;
        let retry_server = path != "/api/email/send";
        loop {
            let token = self.current_token().await?;
            let url = format!("{}{}", self.base_url, path);
            let mut headers = HeaderMap::new();
            headers.insert(
                AUTHORIZATION,
                HeaderValue::from_str(&token).map_err(|_| ApiError::new(401, "非法 token"))?,
            );
            let mut req = self
                .http
                .request(method.clone(), &url)
                .headers(headers.clone());
            if !query.is_empty() {
                req = req.query(query);
            }
            if let Some(b) = body {
                req = req.header(CONTENT_TYPE, "application/json").json(b);
            }
            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    if retry_server && server_retries < 5 {
                        server_retries += 1;
                        let delay = (300u64 * 2u64.pow(server_retries.min(4) as u32)).min(3000);
                        warn!("请求 {} 网络错误（{}），{}ms 后重试", path, e, delay);
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                        continue;
                    }
                    return Err(ApiError::new(0, format!("请求 {} 失败: {}", path, e)));
                }
            };
            let status = resp.status().as_u16() as i64;
            let text = resp.text().await.unwrap_or_default();

            let parsed: Result<Envelope, _> = serde_json::from_str(&text);
            let env = match parsed {
                Ok(e) => e,
                Err(_) => {
                    if retry_server && status >= 500 && server_retries < 5 {
                        server_retries += 1;
                        let delay = (300u64 * 2u64.pow(server_retries.min(4) as u32)).min(3000);
                        warn!("{} 返回 {}（非 JSON），{}ms 后重试", path, status, delay);
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                        continue;
                    }
                    return Err(ApiError::new(
                        status,
                        format!("响应解析失败(status={}): {}", status, truncate(&text)),
                    ));
                }
            };
            if env.code == 200 {
                return Ok(env.data);
            }
            if retry_server && (env.code >= 500 || status >= 500) && server_retries < 5 {
                server_retries += 1;
                let delay = (300u64 * 2u64.pow(server_retries.min(4) as u32)).min(3000);
                warn!(
                    "{} 返回 {}（{}），{}ms 后重试",
                    path, status, env.code, delay
                );
                tokio::time::sleep(Duration::from_millis(delay)).await;
                continue;
            }
            let is_auth = env.code == 401 || status == 401;
            if !is_auth {
                return Err(ApiError::new(env.code, env.message));
            }
            if same_token_retries < 2 {
                same_token_retries += 1;
                tokio::time::sleep(Duration::from_millis(300 * same_token_retries as u64)).await;
                continue;
            }
            if relogins < 3 {
                relogins += 1;
                same_token_retries = 0;
                warn!(
                    "cloud-mail 登录态失效（401），第 {} 次重新登录后重试 {}",
                    relogins, path
                );
                match self.relogin(true).await {
                    Ok(_) => continue,
                    Err(e) => {
                        warn!("重新登录失败（第 {} 次）: {}", relogins, e);
                        tokio::time::sleep(Duration::from_millis(500 * relogins as u64)).await;
                        if relogins >= 3 {
                            return Err(e);
                        }
                        continue;
                    }
                }
            }
            return Err(ApiError::new(env.code, env.message));
        }
    }

    async fn get(&self, path: &str, query: &[(String, String)]) -> Result<Value, ApiError> {
        self.request(Method::GET, path, query, None).await
    }

    // ---------- 业务接口 ----------

    pub async fn accounts(&self) -> Result<Vec<Account>, ApiError> {
        let mut all: Vec<Account> = Vec::new();
        let mut cursor_id: u64 = 0;
        let mut cursor_sort: i64 = 9_999_999_999;
        for _ in 0..100 {
            let q = vec![
                ("size".to_string(), "30".to_string()),
                ("accountId".to_string(), cursor_id.to_string()),
                ("lastSort".to_string(), cursor_sort.to_string()),
            ];
            let data = self.get("/api/account/list", &q).await?;
            let page: Vec<Account> =
                serde_json::from_value(data).map_err(|e| ApiError::new(500, e.to_string()))?;
            let got = page.len();
            if let Some(last) = page.last() {
                cursor_id = last.account_id;
                cursor_sort = last.sort;
            }
            all.extend(page);
            if got < 30 {
                break;
            }
        }
        Ok(all)
    }

    pub async fn email_list(&self, q: &EmailQuery) -> Result<EmailListData, ApiError> {
        let params = email_list_params(q);
        let path = if q.star {
            "/api/star/list"
        } else {
            "/api/email/list"
        };
        let data = self.get(path, &params).await?;
        let resp: EmailListData =
            serde_json::from_value(data).map_err(|e| ApiError::new(500, e.to_string()))?;
        Ok(resp)
    }

    /// 按需读取单封邮件完整正文、附件与 Message-ID（列表接口只返回摘要）。
    pub async fn email_message(&self, email_id: u64) -> Result<EmailItem, ApiError> {
        let params = vec![("emailId".to_string(), email_id.to_string())];
        let data = self.get("/api/email/message", &params).await?;
        serde_json::from_value(data).map_err(|e| ApiError::new(500, e.to_string()))
    }

    pub async fn email_latest(
        &self,
        account_id: Option<u64>,
        email_id: u64,
    ) -> Result<Vec<EmailItem>, ApiError> {
        let params: Vec<(String, String)> = vec![
            ("accountId".into(), account_id.unwrap_or(0).to_string()),
            (
                "allReceive".into(),
                if account_id.is_some() {
                    "0".into()
                } else {
                    "1".into()
                },
            ),
            ("emailId".into(), email_id.to_string()),
        ];
        let data = self.get("/api/email/latest", &params).await?;
        let list: Vec<EmailItem> =
            serde_json::from_value(data).map_err(|e| ApiError::new(500, e.to_string()))?;
        Ok(list)
    }

    pub async fn mark_read(&self, ids: &[u64]) -> Result<(), ApiError> {
        self.mark_seen_state(ids, true).await
    }

    pub async fn mark_unread(&self, ids: &[u64]) -> Result<(), ApiError> {
        self.mark_seen_state(ids, false).await
    }

    async fn mark_seen_state(&self, ids: &[u64], read: bool) -> Result<(), ApiError> {
        if ids.is_empty() {
            return Ok(());
        }
        let unread = if read { 1 } else { 0 };
        for chunk in ids.chunks(95) {
            self.request(
                Method::PUT,
                "/api/email/read",
                &[],
                Some(&json!({ "emailIds": chunk, "unread": unread })),
            )
            .await?;
        }
        Ok(())
    }

    /// 将正常邮件软删进回收站（isDel: 0 → 2）。
    pub async fn delete(&self, ids: &[u64]) -> Result<(), ApiError> {
        for chunk in ids.chunks(95) {
            let joined = chunk
                .iter()
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(",");
            self.request(
                Method::DELETE,
                "/api/email/delete",
                &[("emailIds".to_string(), joined)],
                None,
            )
            .await?;
        }
        Ok(())
    }

    /// 回收站内彻底删除（由服务端 syncDelete 设置决定是否物理删除记录）。
    pub async fn permanent_delete(&self, ids: &[u64]) -> Result<(), ApiError> {
        if ids.is_empty() {
            return Ok(());
        }
        for chunk in ids.chunks(95) {
            let joined = chunk
                .iter()
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(",");
            self.request(
                Method::DELETE,
                "/api/email/trashDelete",
                &[("emailIds".to_string(), joined)],
                None,
            )
            .await?;
        }
        Ok(())
    }

    /// 从回收站恢复邮件。
    pub async fn restore(&self, ids: &[u64]) -> Result<(), ApiError> {
        for chunk in ids.chunks(95) {
            self.request(
                Method::PUT,
                "/api/email/restore",
                &[],
                Some(&json!({ "emailIds": chunk })),
            )
            .await?;
        }
        Ok(())
    }

    // ---------- 自定义文件夹 ----------

    pub async fn custom_folders(&self) -> Result<Vec<CustomFolder>, ApiError> {
        let data = self.get("/api/folder/list", &[]).await?;
        serde_json::from_value(data).map_err(|e| ApiError::new(500, e.to_string()))
    }

    pub async fn folder_add(&self, name: &str) -> Result<u64, ApiError> {
        let data = self
            .request(
                Method::POST,
                "/api/folder/add",
                &[],
                Some(&json!({ "name": name })),
            )
            .await?;
        serde_json::from_value(data)
            .map_err(|e| ApiError::new(500, format!("新建文件夹返回异常: {}", e)))
    }

    pub async fn folder_update(&self, folder_id: u64, name: &str) -> Result<(), ApiError> {
        self.request(
            Method::PUT,
            "/api/folder/update",
            &[],
            Some(&json!({ "folderId": folder_id, "name": name })),
        )
        .await?;
        Ok(())
    }

    pub async fn folder_delete(&self, folder_id: u64) -> Result<(), ApiError> {
        self.request(
            Method::DELETE,
            "/api/folder/delete",
            &[("folderId".to_string(), folder_id.to_string())],
            None,
        )
        .await?;
        Ok(())
    }

    /// 移动正常邮件到自定义文件夹（folderId > 0）或移出回默认邮箱（folderId = 0）。
    /// 上游单次最多 95 封，这里自动分批并汇总实际移动成功的 ID。
    pub async fn move_emails(&self, ids: &[u64], folder_id: u64) -> Result<Vec<u64>, ApiError> {
        let mut moved_all = Vec::new();
        for chunk in ids.chunks(95) {
            let data = self
                .request(
                    Method::PUT,
                    "/api/email/move",
                    &[],
                    Some(&json!({ "emailIds": chunk, "folderId": folder_id })),
                )
                .await?;
            let moved: Vec<u64> = serde_json::from_value(data)
                .map_err(|e| ApiError::new(500, format!("移动邮件返回异常: {}", e)))?;
            moved_all.extend(moved);
        }
        Ok(moved_all)
    }

    pub async fn star_add(&self, email_id: u64) -> Result<(), ApiError> {
        self.request(
            Method::POST,
            "/api/star/add",
            &[],
            Some(&json!({ "emailId": email_id })),
        )
        .await?;
        Ok(())
    }

    pub async fn star_cancel(&self, email_id: u64) -> Result<(), ApiError> {
        self.request(
            Method::DELETE,
            "/api/star/cancel",
            &[("emailId".to_string(), email_id.to_string())],
            None,
        )
        .await?;
        Ok(())
    }

    pub async fn send(&self, payload: &SendPayload) -> Result<Vec<EmailItem>, ApiError> {
        let body = serde_json::to_value(payload).map_err(|e| ApiError::new(500, e.to_string()))?;
        let data = self
            .request(Method::POST, "/api/email/send", &[], Some(&body))
            .await?;
        let list = match data {
            Value::Array(_) => data,
            Value::Object(ref m) => m.get("emails").cloned().unwrap_or(Value::Array(vec![])),
            _ => Value::Array(vec![]),
        };
        serde_json::from_value(list).map_err(|e| ApiError::new(500, e.to_string()))
    }

    pub async fn website_config(&self) -> Result<Value, ApiError> {
        self.get("/api/setting/websiteConfig", &[]).await
    }

    pub async fn download(&self, url: &str) -> Result<(Vec<u8>, Option<String>), ApiError> {
        let resp = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| ApiError::new(0, format!("下载附件失败 {}: {}", url, e)))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(ApiError::new(
                status.as_u16() as i64,
                format!("下载附件失败 {}: HTTP {}", url, status.as_u16()),
            ));
        }
        let ctype = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| ApiError::new(0, format!("读取附件内容失败: {}", e)))?;
        Ok((bytes.to_vec(), ctype))
    }
}

fn email_list_params(q: &EmailQuery) -> Vec<(String, String)> {
    if q.star {
        // /api/star/list 按 emailId DESC 翻页（不传 emailId 取首页），响应不含 total。
        let mut p = vec![("size".into(), q.size.clamp(1, 50).to_string())];
        append_list_filters(&mut p, q);
        return p;
    }
    if q.trash {
        let mut p = vec![
            ("folder".into(), "trash".into()),
            ("emailId".into(), q.email_id.to_string()),
            ("size".into(), q.size.clamp(1, 50).to_string()),
            (
                "searchType".into(),
                q.search_type
                    .clone()
                    .unwrap_or_else(|| "subject".to_string()),
            ),
            ("text".into(), q.text.clone().unwrap_or_default()),
            ("startDate".into(), q.start_date.clone().unwrap_or_default()),
            ("endDate".into(), q.end_date.clone().unwrap_or_default()),
        ];
        if q.email_id > 0 {
            if let Some(ct) = q.create_time.as_deref().filter(|s| !s.trim().is_empty()) {
                p.push(("createTime".into(), ct.to_string()));
            }
        }
        return p;
    }

    if let Some(fid) = q.folder_id.filter(|id| *id > 0) {
        let mut p = vec![
            ("folderId".into(), fid.to_string()),
            ("size".into(), q.size.clamp(1, 50).to_string()),
            ("timeSort".into(), q.time_sort.to_string()),
        ];
        append_list_filters(&mut p, q);
        return p;
    }

    let mut p: Vec<(String, String)> = vec![
        ("accountId".into(), q.account_id.unwrap_or(0).to_string()),
        (
            "allReceive".into(),
            if q.account_id.is_some() {
                "0".into()
            } else {
                "1".into()
            },
        ),
        ("type".into(), q.kind.to_string()),
        ("size".into(), q.size.clamp(1, 50).to_string()),
        ("timeSort".into(), q.time_sort.to_string()),
    ];
    append_list_filters(&mut p, q);
    p
}

fn append_list_filters(p: &mut Vec<(String, String)>, q: &EmailQuery) {
    if q.email_id > 0 {
        p.push(("emailId".into(), q.email_id.to_string()));
    }
    if let Some(t) = &q.text {
        if !t.trim().is_empty() {
            p.push(("text".into(), t.clone()));
        }
    }
    if let Some(s) = &q.search_type {
        p.push(("searchType".into(), s.clone()));
    }
    if let Some(s) = &q.start_date {
        p.push(("startDate".into(), s.clone()));
    }
    if let Some(s) = &q.end_date {
        p.push(("endDate".into(), s.clone()));
    }
}

fn truncate(s: &str) -> String {
    s.chars().take(200).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn param<'a>(params: &'a [(String, String)], key: &str) -> Option<&'a str> {
        params
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn email_query_params_align_with_current_backend() {
        let trash = EmailQuery {
            trash: true,
            email_id: 42,
            create_time: Some("2026-12-26 10:00:00".into()),
            size: 80,
            ..Default::default()
        };
        let p = email_list_params(&trash);
        assert_eq!(param(&p, "folder"), Some("trash"));
        assert_eq!(param(&p, "emailId"), Some("42"));
        assert_eq!(param(&p, "createTime"), Some("2026-12-26 10:00:00"));
        assert_eq!(param(&p, "size"), Some("50"));
        assert_eq!(param(&p, "isDel"), None);

        let custom = EmailQuery {
            folder_id: Some(7),
            account_id: Some(99),
            kind: 1,
            ..Default::default()
        };
        let p = email_list_params(&custom);
        assert_eq!(param(&p, "folderId"), Some("7"));
        assert_eq!(param(&p, "accountId"), None, "自定义文件夹不能按账号过滤");
        assert_eq!(param(&p, "type"), None, "自定义文件夹跨收发件类型");

        let normal = EmailQuery {
            kind: 1,
            account_id: Some(3),
            ..Default::default()
        };
        let p = email_list_params(&normal);
        assert_eq!(param(&p, "type"), Some("1"));
        assert_eq!(param(&p, "accountId"), Some("3"));
        assert_eq!(param(&p, "allReceive"), Some("0"));
        assert_eq!(param(&p, "folderId"), None);
    }

    #[test]
    fn error_transient_and_compact() {
        assert!(ApiError::new(500, "Failed query").transient());
        assert!(ApiError::new(503, "").transient());
        assert!(ApiError::new(0, "network").transient());
        assert!(!ApiError::new(400, "bad").transient());
        assert!(!ApiError::new(401, "unauth").transient());

        let long = format!("Failed query: {}\nparams: 1,2,3", "a\n  b ".repeat(500));
        let e = ApiError::new(500, long);
        assert!(e.message.chars().count() <= 301);
        assert!(!e.message.contains('\n'));
        assert!(e.message.starts_with("Failed query: a b a b"));
    }
}
