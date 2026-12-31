//! 状态层：一个 cloud-mail 用户（登录账号）的邮箱账号、邮件快照缓存、
//! 轮询同步、会话内 `\Deleted` 标记与渲染缓存。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use tracing::{debug, info, warn};

use crate::api::{ApiClient, ApiError, EmailQuery, SendPayload};
use crate::config::Config;
use crate::mime::{self, AttData, AttMeta, Rendered};
use crate::model::{Account, CustomFolder, EmailItem};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MailboxKind {
    Inbox,
    Sent,
}

impl MailboxKind {
    pub fn kind(&self) -> i32 {
        match self {
            MailboxKind::Inbox => 0,
            MailboxKind::Sent => 1,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            MailboxKind::Inbox => "INBOX",
            MailboxKind::Sent => "Sent",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FolderKey {
    pub kind: MailboxKind,
    pub account_id: Option<u64>,
    /// 自定义文件夹 ID（Some(>0)）；None 表示默认邮箱或回收站。
    pub folder_id: Option<u64>,
    /// 是否为回收站（上游 folder=trash，isDel=2）。
    pub trash: bool,
    /// 是否为星标虚拟视图（上游 /api/star/list）。
    pub starred: bool,
}

impl FolderKey {
    pub fn standard(kind: MailboxKind, account_id: Option<u64>) -> Self {
        Self {
            kind,
            account_id,
            folder_id: None,
            trash: false,
            starred: false,
        }
    }

    pub fn trash() -> Self {
        Self {
            kind: MailboxKind::Inbox,
            account_id: None,
            folder_id: None,
            trash: true,
            starred: false,
        }
    }

    pub fn starred() -> Self {
        Self {
            kind: MailboxKind::Inbox,
            account_id: None,
            folder_id: None,
            trash: false,
            starred: true,
        }
    }

    pub fn custom(folder_id: u64) -> Self {
        Self {
            kind: MailboxKind::Inbox,
            account_id: None,
            folder_id: Some(folder_id),
            trash: false,
            starred: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Folder {
    pub name: String,
    pub key: FolderKey,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginMode {
    Multi,
    Single(String),
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    /// 按本文件夹 IMAP UID（imap_uid）升序排列。
    pub items: Vec<EmailItem>,
    pub total: u64,
    pub uid_validity: u32,
    /// 下一个将分配的 UID，严格单调递增（不受最大邮件移出影响）。
    pub uid_next: u64,
}

#[derive(Default)]
struct FolderUidMap {
    next_uid: u64,
    /// 仅保存在当前文件夹内存活邮件的 email_id -> IMAP UID；
    /// 移出后再回来会分配新 UID，确保客户端增量同步一定能发现。
    active: HashMap<u64, u64>,
}

enum RangeFetch {
    Items(Vec<EmailItem>),
    Split((String, String), (String, String)),
}

const FETCH_MAX_END: &str = "9999-12-31 23:59:59";
const RANGE_SPLIT_MIN_ITEMS: u64 = 150;
const FETCH_CONCURRENCY: usize = 4;

fn range_jitter(start: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    start.hash(&mut h);
    h.finish() % 250
}

fn fmt_dt(dt: NaiveDateTime) -> String {
    dt.format("%Y-%m-%d %H:%M:%S").to_string()
}

fn split_date_range(start: &str, end: &str) -> Option<((String, String), (String, String))> {
    let s = NaiveDateTime::parse_from_str(start.trim(), "%Y-%m-%d %H:%M:%S").ok()?;
    let e = if end == FETCH_MAX_END {
        Utc::now().naive_utc()
    } else {
        NaiveDateTime::parse_from_str(end.trim(), "%Y-%m-%d %H:%M:%S").ok()?
    };
    let s_sec = Utc.from_utc_datetime(&s).timestamp();
    let e_sec = Utc.from_utc_datetime(&e).timestamp();
    if e_sec - s_sec < 600 {
        return None;
    }
    let mid = s_sec + (e_sec - s_sec) / 2;
    let mid_dt = DateTime::from_timestamp(mid, 0)?.naive_utc();
    let right_start = DateTime::from_timestamp(mid + 1, 0)?.naive_utc();
    Some((
        (start.to_string(), fmt_dt(mid_dt)),
        (fmt_dt(right_start), end.to_string()),
    ))
}

fn mark_partial(items: &mut [EmailItem]) {
    for it in items.iter_mut() {
        it.partial = true;
    }
}

pub struct Store {
    pub cfg: Config,
    pub api: Arc<ApiClient>,
    accounts: RwLock<Vec<Account>>,
    custom_folders: RwLock<Vec<CustomFolder>>,
    snapshots: RwLock<HashMap<FolderKey, Arc<Snapshot>>>,
    uid_maps: Mutex<HashMap<FolderKey, FolderUidMap>>,
    uid_validity: u32,
    deleted: Mutex<HashSet<u64>>,
    rendered: Mutex<HashMap<u64, Arc<Rendered>>>,
    meta: Mutex<HashMap<u64, Arc<Rendered>>>,
    full_items: Mutex<HashMap<u64, Arc<EmailItem>>>,
    notify: tokio::sync::watch::Sender<u64>,
    refresh_lock: tokio::sync::Mutex<()>,
    r2_domain: RwLock<Option<String>>,
    sync_throttle: Mutex<HashMap<FolderKey, std::time::Instant>>,
}

impl Store {
    pub fn new(cfg: Config, email: &str, password: &str) -> Arc<Self> {
        let api = ApiClient::new(&cfg.base_url, email, password);
        let r2_domain = cfg.r2_domain.clone();
        let (notify, _rx) = tokio::sync::watch::channel(0u64);
        Arc::new(Store {
            cfg,
            api,
            accounts: RwLock::new(Vec::new()),
            custom_folders: RwLock::new(Vec::new()),
            snapshots: RwLock::new(HashMap::new()),
            uid_maps: Mutex::new(HashMap::new()),
            // 每次桥接启动生成新的 UIDVALIDITY：重启后本地 UID 重新分配，
            // 客户端看到 UIDVALIDITY 变化会自动清空旧 UID 映射重同步。
            uid_validity: (Utc::now().timestamp().unsigned_abs() % 2_000_000_000) as u32 + 1,
            deleted: Mutex::new(HashSet::new()),
            rendered: Mutex::new(HashMap::new()),
            meta: Mutex::new(HashMap::new()),
            full_items: Mutex::new(HashMap::new()),
            notify,
            refresh_lock: tokio::sync::Mutex::new(()),
            r2_domain: RwLock::new(r2_domain),
            sync_throttle: Mutex::new(HashMap::new()),
        })
    }

    pub async fn init(self: &Arc<Self>) -> anyhow::Result<()> {
        let accounts = self
            .api
            .accounts()
            .await
            .map_err(|e| anyhow::anyhow!("拉取邮箱账号失败: {}", e))?;
        info!("已加载 {} 个邮箱账号", accounts.len());
        for a in &accounts {
            debug!("  account {} -> {}", a.account_id, a.email);
        }
        *self.accounts.write().unwrap() = accounts;

        if let Err(e) = self.refresh_custom_folders().await {
            // 旧版未部署自定义文件夹接口时仍允许登录基本 INBOX/Sent。
            warn!("读取自定义文件夹列表失败: {}", e);
        }

        if self.r2_domain.read().unwrap().is_none() {
            match self.api.website_config().await {
                Ok(v) => {
                    if let Some(d) = v.get("r2Domain").and_then(|x| x.as_str()) {
                        if !d.trim().is_empty() {
                            *self.r2_domain.write().unwrap() = Some(d.trim().to_string());
                        }
                    }
                }
                Err(e) => warn!("读取 websiteConfig 失败（附件将使用站点自身地址）: {}", e),
            }
        }
        Ok(())
    }

    pub fn accounts(&self) -> Vec<Account> {
        self.accounts.read().unwrap().clone()
    }

    pub fn has_account(&self, email: &str) -> bool {
        let e = email.trim().to_ascii_lowercase();
        self.accounts
            .read()
            .unwrap()
            .iter()
            .any(|a| a.email.to_ascii_lowercase() == e)
    }

    pub fn is_own_account(&self, email: &str) -> bool {
        self.has_account(email)
    }

    pub fn pick_account(&self, mode: &LoginMode, from: &str) -> Option<Account> {
        let accounts = self.accounts();
        if accounts.is_empty() {
            return None;
        }
        if let LoginMode::Single(addr) = mode {
            let a = addr.to_ascii_lowercase();
            return accounts
                .into_iter()
                .find(|x| x.email.to_ascii_lowercase() == a);
        }
        let from_lc = from.trim().to_ascii_lowercase();
        if !from_lc.is_empty() {
            if let Some(a) = accounts
                .iter()
                .find(|a| a.email.to_ascii_lowercase() == from_lc)
            {
                return Some(a.clone());
            }
        }
        if let Some(def) = &self.cfg.default_from {
            let d = def.to_ascii_lowercase();
            if let Some(a) = accounts.iter().find(|a| a.email.to_ascii_lowercase() == d) {
                return Some(a.clone());
            }
        }
        accounts.first().cloned()
    }

    pub async fn refresh_custom_folders(&self) -> Result<(), ApiError> {
        let list = self.api.custom_folders().await?;
        *self.custom_folders.write().unwrap() = list;
        Ok(())
    }

    pub fn custom_folders(&self) -> Vec<CustomFolder> {
        self.custom_folders.read().unwrap().clone()
    }

    pub fn folders(&self, mode: &LoginMode) -> Vec<Folder> {
        build_folder_list(mode, &self.accounts(), &self.custom_folders())
    }

    pub fn find_folder(&self, mode: &LoginMode, name: &str) -> Option<Folder> {
        let n = name.trim();
        self.folders(mode)
            .into_iter()
            .find(|f| f.name.eq_ignore_ascii_case(n))
    }

    pub fn snapshot(&self, key: FolderKey) -> Option<Arc<Snapshot>> {
        self.snapshots.read().unwrap().get(&key).cloned()
    }

    pub fn uid_validity(&self) -> u32 {
        self.uid_validity
    }

    pub fn uid_next_for(&self, key: FolderKey) -> u64 {
        self.uid_maps
            .lock()
            .unwrap()
            .get(&key)
            .map(|m| m.next_uid.max(1))
            .unwrap_or(1)
    }

    /// 为给定上游邮件集合分配/复用本文件夹 IMAP UID，并按 IMAP UID 升序返回。
    /// 留在文件夹里的邮件保持原 UID；新出现或移出后返回的邮件分配更大的新 UID。
    fn build_snapshot(
        &self,
        key: FolderKey,
        mut items: Vec<EmailItem>,
        total: u64,
    ) -> Arc<Snapshot> {
        items.sort_by_key(|i| i.email_id);
        items.dedup_by_key(|i| i.email_id);
        let uid_next = {
            let mut maps = self.uid_maps.lock().unwrap();
            let map = maps.entry(key).or_insert_with(|| FolderUidMap {
                next_uid: 1,
                active: HashMap::new(),
            });
            let mut active = HashMap::with_capacity(items.len());
            for it in items.iter_mut() {
                let uid = match map.active.get(&it.email_id) {
                    Some(uid) => *uid,
                    None => {
                        let u = map.next_uid.max(1);
                        map.next_uid = u.saturating_add(1);
                        u
                    }
                };
                it.imap_uid = uid;
                active.insert(it.email_id, uid);
            }
            map.active = active;
            map.next_uid.max(1)
        };
        items.sort_by_key(|i| i.imap_uid);
        Arc::new(Snapshot {
            items,
            total,
            uid_validity: self.uid_validity,
            uid_next,
        })
    }

    pub async fn ensure_snapshot(
        self: &Arc<Self>,
        key: FolderKey,
    ) -> Result<Arc<Snapshot>, ApiError> {
        if let Some(s) = self.snapshot(key) {
            return Ok(s);
        }
        self.refresh_mailbox(key, true).await?;
        Ok(self
            .snapshot(key)
            .unwrap_or_else(|| self.build_snapshot(key, Vec::new(), 0)))
    }

    pub async fn probe_total(&self, key: FolderKey) -> Result<u64, ApiError> {
        let resp = self.api.email_list(&self.query(key, 0, 1, 0)).await?;
        if key.starred {
            return Ok(resp.list.len() as u64);
        }
        Ok(resp.total)
    }

    pub async fn refresh_mailbox(
        self: &Arc<Self>,
        key: FolderKey,
        full: bool,
    ) -> Result<bool, ApiError> {
        let _guard = self.refresh_lock.lock().await;

        let prev = self.snapshot(key);
        let mut items: Vec<EmailItem> = prev.as_ref().map(|s| s.items.clone()).unwrap_or_default();
        items.sort_by_key(|i| i.email_id);
        items.dedup_by_key(|i| i.email_id);

        let mut total: u64;

        // 星标列表是实时视图且接口不返回 total，每次都全量对齐避免残留已取消星标的邮件。
        if full || prev.is_none() || key.starred {
            let (all, t) = self.fetch_all(key).await?;
            items = all;
            total = t;
        } else {
            let newest = self.api.email_list(&self.query(key, 0, 50, 0)).await?;
            total = newest.total;
            let got = newest.list.len();
            for mut it in newest.list {
                it.partial = true;
                upsert_item(&mut items, it);
            }

            // 数量变化或首页已满说明中间页/删除项可能变化，直接完整对齐，避免错误游标导致漏项。
            if total != items.len() as u64 || got >= 50 {
                let (all, t) = self.fetch_all(key).await?;
                items = all;
                total = t;
            }
        }

        let new_snap = self.build_snapshot(key, items, total);

        let changed = match &prev {
            None => true,
            Some(p) => snapshot_changed(p, &new_snap),
        };

        self.snapshots.write().unwrap().insert(key, new_snap);
        Ok(changed)
    }

    pub async fn refresh_inbox_latest(self: &Arc<Self>, key: FolderKey) -> Result<bool, ApiError> {
        let _guard = self.refresh_lock.lock().await;
        let prev = match self.snapshot(key) {
            Some(s) => s,
            None => return Ok(false),
        };
        let mut items: Vec<EmailItem> = prev.items.clone();
        items.sort_by_key(|i| i.email_id);
        items.dedup_by_key(|i| i.email_id);
        let mut cursor = items.iter().map(|i| i.email_id).max().unwrap_or(0);
        let mut changed = false;
        for _ in 0..20 {
            let batch = self.api.email_latest(key.account_id, cursor).await?;
            let n = batch.len();
            if n == 0 {
                break;
            }
            cursor = batch.iter().map(|i| i.email_id).max().unwrap_or(cursor);
            for mut it in batch {
                it.partial = true;
                if let Ok(idx) = items.binary_search_by_key(&it.email_id, |i| i.email_id) {
                    // latest 不返回 isStar，保留快照中已有的星标状态。
                    it.is_star = items[idx].is_star;
                    items[idx] = it;
                } else {
                    items.push(it);
                }
                changed = true;
            }
            if n < 50 {
                break;
            }
        }
        if !changed {
            return Ok(false);
        }
        let total = items.len() as u64;
        let new_snap = self.build_snapshot(key, items, total);
        self.snapshots.write().unwrap().insert(key, new_snap);
        Ok(true)
    }

    /// 拉取用户当前完整的星标邮件集合（/api/star/list 分页），同步到所有已缓存的普通/自定义/星标快照。
    /// 用于捕获网页端或其他客户端的加星、取消星标（/email/latest 不返回 isStar）。
    pub async fn sync_star_flags(self: &Arc<Self>) -> Result<bool, ApiError> {
        let _guard = self.refresh_lock.lock().await;
        let mut star_items: Vec<EmailItem> = Vec::new();
        let mut cursor: u64 = 0;
        for _page in 0..200 {
            let q = self.query(FolderKey::starred(), cursor, 50, 0);
            let resp = self.api.email_list(&q).await?;
            if resp.list.is_empty() {
                break;
            }
            let n = resp.list.len();
            let last_id = resp.list.last().map(|i| i.email_id).unwrap_or(cursor);
            for mut it in resp.list {
                it.partial = true;
                it.is_star = 1;
                star_items.push(it);
            }
            if n < 50 || (cursor != 0 && last_id == cursor) {
                break;
            }
            cursor = last_id;
        }
        star_items.sort_by_key(|i| i.email_id);
        star_items.dedup_by_key(|i| i.email_id);
        let star_set: HashSet<u64> = star_items.iter().map(|i| i.email_id).collect();

        let keys: Vec<FolderKey> = self.snapshots.read().unwrap().keys().copied().collect();
        let mut any_changed = false;
        for key in keys {
            let prev = match self.snapshot(key) {
                Some(p) => p,
                None => continue,
            };
            if key.starred {
                let total = star_items.len() as u64;
                let new_snap = self.build_snapshot(key, star_items.clone(), total);
                if snapshot_changed(&prev, &new_snap) {
                    self.snapshots.write().unwrap().insert(key, new_snap);
                    any_changed = true;
                }
                continue;
            }
            if key.trash {
                // 回收站列表自带 isStar，不由“仅正常邮件”的星标列表覆盖。
                continue;
            }
            let mut changed = false;
            let mut items = prev.items.clone();
            for it in items.iter_mut() {
                let want = if star_set.contains(&it.email_id) {
                    1
                } else {
                    0
                };
                if it.is_star != want {
                    it.is_star = want;
                    changed = true;
                }
            }
            if changed {
                let total = prev.total;
                let new_snap = self.build_snapshot(key, items, total);
                self.snapshots.write().unwrap().insert(key, new_snap);
                any_changed = true;
            }
        }
        if any_changed {
            self.signal();
        }
        Ok(any_changed)
    }

    pub async fn sync_on_demand(self: &Arc<Self>, key: FolderKey) -> bool {
        if self.snapshot(key).is_none() {
            return false;
        }
        {
            let mut g = self.sync_throttle.lock().unwrap();
            if let Some(t) = g.get(&key) {
                if t.elapsed() < Duration::from_secs(5) {
                    return false;
                }
            }
            g.insert(key, std::time::Instant::now());
        }
        let star_changed = self.sync_star_flags().await.unwrap_or(false);
        let res = if key.kind == MailboxKind::Inbox
            && !key.trash
            && !key.starred
            && key.folder_id.is_none()
        {
            self.refresh_inbox_latest(key).await
        } else {
            self.refresh_mailbox(key, false).await
        };
        match res {
            Ok(changed) => {
                let changed = changed || star_changed;
                if changed {
                    self.signal();
                }
                changed
            }
            Err(e) => {
                warn!("客户端同步 {} 失败: {}", key.kind.name(), e);
                star_changed
            }
        }
    }

    fn query(&self, key: FolderKey, email_id: u64, size: u32, time_sort: i32) -> EmailQuery {
        build_email_query(key, email_id, size, time_sort)
    }

    pub async fn full_item(&self, item: &EmailItem) -> Result<Arc<EmailItem>, ApiError> {
        if !item.partial {
            return Ok(Arc::new(item.clone()));
        }
        if let Some(it) = self.full_items.lock().unwrap().get(&item.email_id).cloned() {
            return Ok(it);
        }

        // 当前上游列表接口只返回摘要；完整正文、附件、Message-ID 统一走详情接口。
        // 详情接口同时允许正常邮件和回收站邮件（isDel IN (0, 2)）。
        let mut full = self.api.email_message(item.email_id).await?;
        full.partial = false;
        full.is_star = item.is_star;
        let full = Arc::new(full);
        {
            let mut c = self.full_items.lock().unwrap();
            if c.len() >= 3000 {
                c.clear();
            }
            c.insert(item.email_id, full.clone());
        }
        Ok(full)
    }

    pub async fn prefetch_full(self: &Arc<Self>, items: &[EmailItem]) {
        let sem = Arc::new(tokio::sync::Semaphore::new(8));
        let mut set = tokio::task::JoinSet::new();
        for it in items {
            if !it.partial {
                continue;
            }
            let me = self.clone();
            let it = it.clone();
            let sem = sem.clone();
            set.spawn(async move {
                let _permit = sem.acquire_owned().await;
                let _ = me.full_item(&it).await;
            });
        }
        while set.join_next().await.is_some() {}
    }

    async fn fetch_all(
        self: &Arc<Self>,
        key: FolderKey,
    ) -> Result<(Vec<EmailItem>, u64), ApiError> {
        // 回收站按 (createTime DESC, emailId DESC) 排序，走顺序复合游标分页。
        if key.trash || key.starred {
            return self.fetch_all_seq(key).await;
        }
        match self.fetch_all_parallel(key).await {
            Ok(v) => Ok(v),
            Err(e) => {
                warn!("并行分页拉取失败（{}），退回顺序分页", e);
                self.fetch_all_seq(key).await
            }
        }
    }

    async fn fetch_all_seq(&self, key: FolderKey) -> Result<(Vec<EmailItem>, u64), ApiError> {
        let mut all: Vec<EmailItem> = Vec::new();
        let mut cursor: u64 = 0;
        let mut cursor_time: Option<String> = None;
        let mut total: u64 = 0;
        for page in 0..2000 {
            let mut q = self.query(key, cursor, 50, 0);
            q.create_time = cursor_time.clone();
            let resp = self.api.email_list(&q).await?;
            if page == 0 {
                total = resp.total;
            }
            if resp.list.is_empty() {
                break;
            }
            let n = resp.list.len();
            let last = resp.list.last().expect("non-empty page");
            let next_cursor = last.email_id;
            let next_time = last.create_time.clone();
            if cursor != 0
                && next_cursor == cursor
                && Some(next_time.as_str()) == cursor_time.as_deref()
            {
                warn!("分页游标未前进，停止拉取 {}", key.kind.name());
                break;
            }
            cursor = next_cursor;
            cursor_time = Some(next_time);
            for mut it in resp.list {
                it.partial = true;
                all.push(it);
            }
            if n < 50 {
                break;
            }
        }
        all.sort_by_key(|i| i.email_id);
        all.dedup_by_key(|i| i.email_id);
        if key.starred {
            for it in all.iter_mut() {
                it.is_star = 1;
            }
            total = all.len() as u64;
        }
        Ok((all, total))
    }

    async fn fetch_all_parallel(
        self: &Arc<Self>,
        key: FolderKey,
    ) -> Result<(Vec<EmailItem>, u64), ApiError> {
        let first = self.api.email_list(&self.query(key, 0, 50, 0)).await?;
        let total = first.total;
        let mut items: Vec<EmailItem> = first.list;
        if total <= items.len() as u64 {
            mark_partial(&mut items);
            items.sort_by_key(|i| i.email_id);
            return Ok((items, total));
        }

        let oldest = self.api.email_list(&self.query(key, 0, 1, 1)).await?;
        let start_time = oldest
            .list
            .first()
            .map(|e| e.create_time.clone())
            .filter(|s| !s.trim().is_empty());
        let start_time = match start_time {
            Some(s) => s,
            None => return Err(ApiError::new(500, "无法确定最旧邮件时间")),
        };

        let sem = Arc::new(tokio::sync::Semaphore::new(FETCH_CONCURRENCY));
        let mut set: tokio::task::JoinSet<Result<RangeFetch, ApiError>> =
            tokio::task::JoinSet::new();
        {
            let me = self.clone();
            let sem = sem.clone();
            let start = start_time.clone();
            let end = FETCH_MAX_END.to_string();
            set.spawn(async move {
                let _permit = sem.acquire_owned().await;
                tokio::time::sleep(Duration::from_millis(range_jitter(&start))).await;
                me.fetch_range(key, start, end).await
            });
        }
        while let Some(res) = set.join_next().await {
            match res {
                Ok(Ok(RangeFetch::Items(v))) => items.extend(v),
                Ok(Ok(RangeFetch::Split(left, right))) => {
                    for (s, e) in [left, right] {
                        let me = self.clone();
                        let sem = sem.clone();
                        set.spawn(async move {
                            let _permit = sem.acquire_owned().await;
                            tokio::time::sleep(Duration::from_millis(range_jitter(&s))).await;
                            me.fetch_range(key, s, e).await
                        });
                    }
                }
                Ok(Err(e)) => {
                    set.abort_all();
                    return Err(e);
                }
                Err(_) => {
                    set.abort_all();
                    return Err(ApiError::new(500, "分页任务异常"));
                }
            }
        }

        mark_partial(&mut items);
        items.sort_by_key(|i| i.email_id);
        items.dedup_by_key(|i| i.email_id);
        if items.len() as u64 != total {
            return Err(ApiError::new(
                500,
                format!("并行分页数量不一致（{} / total {}）", items.len(), total),
            ));
        }
        Ok((items, total))
    }

    async fn fetch_range(
        self: &Arc<Self>,
        key: FolderKey,
        start: String,
        end: String,
    ) -> Result<RangeFetch, ApiError> {
        let mut q = self.query(key, 0, 50, 0);
        q.start_date = Some(start.clone());
        q.end_date = Some(end.clone());
        let first = self.api.email_list(&q).await?;
        let total = first.total;
        if total > RANGE_SPLIT_MIN_ITEMS {
            if let Some((left, right)) = split_date_range(&start, &end) {
                return Ok(RangeFetch::Split(left, right));
            }
        }
        let mut items = first.list;
        let mut pages = 1;
        while (items.len() as u64) < total && pages < 200 {
            let cursor = items.last().map(|i| i.email_id).unwrap_or(0);
            if cursor == 0 {
                break;
            }
            let mut q2 = q.clone();
            q2.email_id = cursor;
            let resp = self.api.email_list(&q2).await?;
            let n = resp.list.len();
            if n == 0 {
                break;
            }
            items.extend(resp.list);
            pages += 1;
            if n < 50 {
                break;
            }
        }
        if items.len() as u64 != total {
            return Err(ApiError::new(
                500,
                format!(
                    "区间 {} ~ {} 数量不一致（{} / total {}）",
                    start,
                    end,
                    items.len(),
                    total
                ),
            ));
        }
        Ok(RangeFetch::Items(items))
    }

    pub fn is_deleted(&self, id: u64) -> bool {
        self.deleted.lock().unwrap().contains(&id)
    }

    pub fn is_seen(&self, item: &EmailItem) -> bool {
        item.kind == 1 || item.unread == 1
    }

    pub fn flags_for(&self, item: &EmailItem) -> Vec<String> {
        let mut f = Vec::new();
        if self.is_seen(item) {
            f.push("\\Seen".to_string());
        }
        if item.is_star == 1 {
            f.push("\\Flagged".to_string());
        }
        if self.is_deleted(item.email_id) {
            f.push("\\Deleted".to_string());
        }
        f
    }

    pub async fn set_seen(self: &Arc<Self>, ids: &[u64]) -> Result<(), ApiError> {
        self.api.mark_read(ids).await?;
        for id in ids {
            self.patch_item_any(*id, |it| it.unread = 1);
        }
        self.signal();
        Ok(())
    }

    pub async fn set_unseen(self: &Arc<Self>, ids: &[u64]) -> Result<(), ApiError> {
        if ids.is_empty() {
            return Ok(());
        }
        self.api.mark_unread(ids).await?;
        for id in ids {
            self.patch_item_any(*id, |it| it.unread = 0);
        }
        self.signal();
        Ok(())
    }

    pub async fn set_flagged(self: &Arc<Self>, id: u64, flagged: bool) -> Result<(), ApiError> {
        if flagged {
            self.api.star_add(id).await?;
        } else {
            self.api.star_cancel(id).await?;
        }
        self.patch_item_any(id, |it| it.is_star = if flagged { 1 } else { 0 });
        let star_key = FolderKey::starred();
        if let Some(prev) = self.snapshot(star_key) {
            let mut items: Vec<EmailItem> = prev
                .items
                .iter()
                .filter(|i| i.email_id != id)
                .cloned()
                .collect();
            if flagged {
                let found = self
                    .snapshots
                    .read()
                    .unwrap()
                    .values()
                    .flat_map(|s| s.items.iter())
                    .find(|i| i.email_id == id)
                    .cloned();
                if let Some(mut it) = found {
                    it.is_star = 1;
                    it.partial = true;
                    items.push(it);
                }
            }
            let total = items.len() as u64;
            let snap = self.build_snapshot(star_key, items, total);
            self.snapshots.write().unwrap().insert(star_key, snap);
        }
        self.signal();
        Ok(())
    }

    pub fn set_deleted(&self, ids: &[u64], deleted: bool) {
        {
            let mut d = self.deleted.lock().unwrap();
            for id in ids {
                if deleted {
                    d.insert(*id);
                } else {
                    d.remove(id);
                }
            }
        }
        self.signal();
    }

    /// 邮件被移出当前文件夹（删除到回收站、彻底删除、MOVE 到别处）后同步本地缓存：
    /// 当前文件夹立即精确移除，其余已缓存文件夹重新拉取，避免 SELECT 命中 5 秒节流读到旧快照。
    pub async fn after_folder_change(self: &Arc<Self>, source: FolderKey, ids: &[u64]) {
        let set: HashSet<u64> = ids.iter().copied().collect();
        {
            let mut d = self.deleted.lock().unwrap();
            for id in ids {
                d.remove(id);
            }
        }
        {
            let mut map = self.snapshots.write().unwrap();
            if let Some(snap) = map.get(&source).cloned() {
                let mut s = (*snap).clone();
                let before = s.items.len();
                s.items.retain(|i| !set.contains(&i.email_id));
                let removed = before - s.items.len();
                s.total = s.total.saturating_sub(removed as u64);
                map.insert(source, Arc::new(s));
            }
        }

        let others: Vec<FolderKey> = self
            .snapshots
            .read()
            .unwrap()
            .keys()
            .filter(|k| **k != source)
            .copied()
            .collect();
        for k in others {
            if let Err(e) = self.refresh_mailbox(k, false).await {
                debug!(
                    "变更后刷新文件夹快照失败（{}），下次访问重拉: {}",
                    e,
                    k.kind.name()
                );
                self.snapshots.write().unwrap().remove(&k);
            }
        }
        self.signal();
    }

    /// 自定义文件夹被删除后，邮件会回到默认邮箱且文件夹列表变化，清空邮件快照。
    pub fn clear_snapshots(&self) {
        self.snapshots.write().unwrap().clear();
        self.signal();
    }

    fn patch_item_any(&self, id: u64, f: impl Fn(&mut EmailItem)) {
        let mut map = self.snapshots.write().unwrap();
        for (_, snap) in map.iter_mut() {
            if !snap.items.iter().any(|i| i.email_id == id) {
                continue;
            }
            let mut s = (**snap).clone();
            for it in s.items.iter_mut().filter(|i| i.email_id == id) {
                f(it);
            }
            *snap = Arc::new(s);
        }
    }

    pub async fn attachment_url(&self, key: &str) -> String {
        let key = key.trim().trim_start_matches('/');
        if key.starts_with("http://") || key.starts_with("https://") {
            return key.to_string();
        }
        let r2 = self.r2_domain.read().unwrap().clone();
        if let Some(d) = r2 {
            let d = d.trim_end_matches('/');
            if d.starts_with("http") {
                return format!("{}/{}", d, key);
            }
            return format!("https://{}/{}", d, key);
        }
        format!("{}/{}", self.cfg.base_url, key)
    }

    pub async fn render_meta(self: &Arc<Self>, item: &EmailItem) -> Arc<Rendered> {
        if !item.partial {
            if let Some(r) = self.meta.lock().unwrap().get(&item.email_id).cloned() {
                return r;
            }
        }
        let metas: Vec<AttMeta> = item
            .regular_attachments()
            .iter()
            .map(|a| AttMeta {
                filename: if a.filename.trim().is_empty() {
                    "attachment".to_string()
                } else {
                    a.filename.clone()
                },
                mime: a
                    .mime_type
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "application/octet-stream".to_string()),
                size: a.size.max(0) as usize,
            })
            .collect();
        let r = Arc::new(mime::render_meta(item, &metas, &self.cfg.bridge_domain));
        if !item.partial {
            let mut cache = self.meta.lock().unwrap();
            if cache.len() >= 512 {
                cache.clear();
            }
            cache.insert(item.email_id, r.clone());
        }
        r
    }

    pub async fn render(self: &Arc<Self>, item: &EmailItem) -> Arc<Rendered> {
        if let Some(r) = self.rendered.lock().unwrap().get(&item.email_id).cloned() {
            return r;
        }
        let full: Option<Arc<EmailItem>> = if item.partial {
            self.full_item(item).await.ok().filter(|f| !f.partial)
        } else {
            None
        };
        let fallback;
        let item: &EmailItem = match full.as_deref() {
            Some(f) => f,
            None => {
                fallback = {
                    let mut it = item.clone();
                    if it.text.trim().is_empty() && it.content.trim().is_empty() {
                        it.text = if !it.summary.trim().is_empty() {
                            it.summary.clone()
                        } else {
                            it.list_text.clone()
                        };
                    }
                    it
                };
                &fallback
            }
        };
        let cacheable = !item.partial;
        let mut atts: Vec<AttData> = Vec::new();
        for a in item.regular_attachments() {
            let url = self.attachment_url(&a.key).await;
            match self.api.download(&url).await {
                Ok((data, ctype)) => {
                    let mime = a
                        .mime_type
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .or(ctype)
                        .unwrap_or_else(|| "application/octet-stream".to_string());
                    atts.push(AttData {
                        filename: if a.filename.trim().is_empty() {
                            "attachment".to_string()
                        } else {
                            a.filename.clone()
                        },
                        mime,
                        data,
                    });
                }
                Err(e) => warn!("下载附件失败 email={} key={} : {}", item.email_id, a.key, e),
            }
        }
        let r = Arc::new(mime::render(item, &atts, &self.cfg.bridge_domain));
        if cacheable {
            let mut cache = self.rendered.lock().unwrap();
            if cache.len() >= 256 {
                cache.clear();
            }
            cache.insert(item.email_id, r.clone());
        }
        r
    }

    pub fn find_reply_target(&self, in_reply_to: &str) -> Option<u64> {
        let key = crate::util::normalize_msgid(in_reply_to);
        if key.is_empty() {
            return None;
        }
        {
            let map = self.snapshots.read().unwrap();
            for snap in map.values() {
                if let Some(it) = snap
                    .items
                    .iter()
                    .rev()
                    .find(|i| i.msgid_keys().iter().any(|k| k == &key))
                {
                    return Some(it.email_id);
                }
            }
        }
        let cache = self.full_items.lock().unwrap();
        cache
            .values()
            .find(|i| i.msgid_keys().iter().any(|k| k == &key))
            .map(|i| i.email_id)
    }

    pub async fn send_mail(
        self: &Arc<Self>,
        payload: SendPayload,
    ) -> Result<Vec<EmailItem>, ApiError> {
        let before_id = self.latest_sent_id().await.unwrap_or(0);
        let mut last_err: Option<ApiError> = None;
        for attempt in 0..3u32 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(600 * attempt as u64)).await;
                if let Some(found) = self.find_sent_match(&payload, before_id).await {
                    warn!(
                        "发信接口上次调用疑似已成功（emailId={}），不重复发送",
                        found.email_id
                    );
                    self.after_send_notify();
                    return Ok(vec![found]);
                }
            }
            match self.api.send(&payload).await {
                Ok(res) => {
                    self.after_send_notify();
                    return Ok(res);
                }
                Err(e) if e.transient() && attempt < 2 => {
                    warn!("发信临时失败（第 {} 次，准备重试）: {}", attempt + 1, e);
                    last_err = Some(e);
                }
                Err(e) => return Err(e),
            }
        }
        Err(last_err.unwrap_or_else(|| ApiError::new(500, "发信失败")))
    }

    fn after_send_notify(self: &Arc<Self>) {
        self.signal();
        let me = self.clone();
        tokio::spawn(async move {
            let keys: Vec<FolderKey> = me.snapshots.read().unwrap().keys().copied().collect();
            for key in keys {
                if let Err(e) = me.refresh_mailbox(key, false).await {
                    debug!("发信后刷新 {} 失败: {}", key.kind.name(), e);
                }
            }
            me.signal();
        });
    }

    async fn latest_sent_id(&self) -> Option<u64> {
        let key = FolderKey::standard(MailboxKind::Sent, None);
        let mut q = self.query(key, 0, 1, 0);
        q.start_date = Some(fmt_dt(
            (Utc::now() - chrono::Duration::hours(1)).naive_utc(),
        ));
        let resp = self.api.email_list(&q).await.ok()?;
        resp.list.first().map(|e| e.email_id)
    }

    async fn find_sent_match(&self, payload: &SendPayload, before_id: u64) -> Option<EmailItem> {
        let key = FolderKey::standard(MailboxKind::Sent, None);
        let mut q = self.query(key, 0, 5, 0);
        q.start_date = Some(fmt_dt(
            (Utc::now() - chrono::Duration::hours(1)).naive_utc(),
        ));
        let resp = self.api.email_list(&q).await.ok()?;
        let now = Utc::now();
        let want_subject = payload.subject.trim();
        let tos: Vec<String> = payload
            .receive_email
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .collect();
        for e in resp.list.into_iter().take(5) {
            if e.email_id <= before_id {
                continue;
            }
            if e.subject.trim() != want_subject {
                continue;
            }
            if let Some(t) = crate::util::parse_create_time(&e.create_time) {
                if (now - t).num_seconds() > 600 {
                    continue;
                }
            }
            let rcpts: Vec<String> = crate::model::parse_addr_json(e.recipient.as_ref())
                .into_iter()
                .map(|a| a.address.trim().to_ascii_lowercase())
                .collect();
            if tos.iter().any(|t| rcpts.iter().any(|r| r == t)) {
                return Some(e);
            }
        }
        None
    }

    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.notify.subscribe()
    }

    pub fn signal(&self) {
        self.notify.send_modify(|v| *v = v.wrapping_add(1));
    }

    pub fn spawn_poller(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let me = self.clone();
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(me.cfg.poll_interval.max(Duration::from_secs(5)));
            iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            iv.tick().await;
            let mut tick: u64 = 0;
            let mut last_full: HashMap<FolderKey, tokio::time::Instant> = HashMap::new();
            loop {
                iv.tick().await;
                tick += 1;
                if let Err(e) = me.refresh_custom_folders().await {
                    debug!("轮询刷新自定义文件夹列表失败: {}", e);
                }
                if let Err(e) = me.sync_star_flags().await {
                    debug!("轮询同步星标状态失败: {}", e);
                }
                let reconcile = tick % 10 == 0;
                let keys: Vec<FolderKey> = me.snapshots.read().unwrap().keys().copied().collect();
                let mut errs = 0u32;
                for key in keys {
                    let small = me
                        .snapshot(key)
                        .map(|s| s.items.len() <= 200)
                        .unwrap_or(true);
                    let now = tokio::time::Instant::now();
                    let daily_due = me.cfg.full_sync_interval > Duration::ZERO
                        && match last_full.get(&key) {
                            Some(t) => now.duration_since(*t) >= me.cfg.full_sync_interval,
                            None => false,
                        };
                    if !last_full.contains_key(&key) {
                        last_full.insert(key, now);
                    }
                    let key_full = (reconcile && small) || daily_due;
                    if key.kind == MailboxKind::Sent && !key_full && !reconcile && tick % 5 != 0 {
                        continue;
                    }
                    let res = if key.kind == MailboxKind::Inbox
                        && !key.trash
                        && !key.starred
                        && key.folder_id.is_none()
                        && !key_full
                        && !reconcile
                    {
                        me.refresh_inbox_latest(key).await
                    } else {
                        me.refresh_mailbox(key, key_full).await
                    };
                    match res {
                        Ok(changed) => {
                            if key_full {
                                last_full.insert(key, tokio::time::Instant::now());
                                if daily_due {
                                    info!("{} 每日全量同步完成", key.kind.name());
                                }
                            }
                            if changed {
                                debug!("轮询发现 {} 有变化", key.kind.name());
                                me.signal();
                            }
                        }
                        Err(e) => {
                            warn!("轮询 {} 失败: {}", key.kind.name(), e);
                            errs += 1;
                        }
                    }
                }
                if errs > 0 {
                    let secs = (30u64 * 2u64.pow(errs.min(4))).min(300);
                    warn!("本轮轮询 {} 个失败，{} 秒后重试", errs, secs);
                    tokio::time::sleep(Duration::from_secs(secs)).await;
                }
            }
        })
    }
}

fn build_email_query(key: FolderKey, email_id: u64, size: u32, time_sort: i32) -> EmailQuery {
    EmailQuery {
        kind: key.kind.kind(),
        account_id: if key.folder_id.is_some() || key.trash || key.starred {
            None
        } else {
            key.account_id
        },
        time_sort,
        email_id,
        size,
        folder_id: key.folder_id.filter(|id| *id > 0),
        trash: key.trash,
        star: key.starred,
        ..Default::default()
    }
}

fn build_folder_list(
    mode: &LoginMode,
    accounts: &[Account],
    custom_folders: &[CustomFolder],
) -> Vec<Folder> {
    let mut out = Vec::new();
    match mode {
        LoginMode::Single(addr) => {
            if let Some(a) = accounts.iter().find(|a| a.email.eq_ignore_ascii_case(addr)) {
                out.push(Folder {
                    name: "INBOX".to_string(),
                    key: FolderKey::standard(MailboxKind::Inbox, Some(a.account_id)),
                });
                out.push(Folder {
                    name: "Sent".to_string(),
                    key: FolderKey::standard(MailboxKind::Sent, Some(a.account_id)),
                });
            }
        }
        LoginMode::Multi => {
            out.push(Folder {
                name: "INBOX".to_string(),
                key: FolderKey::standard(MailboxKind::Inbox, None),
            });
            out.push(Folder {
                name: "Sent".to_string(),
                key: FolderKey::standard(MailboxKind::Sent, None),
            });
            out.push(Folder {
                name: "Trash".to_string(),
                key: FolderKey::trash(),
            });
            out.push(Folder {
                name: "Starred".to_string(),
                key: FolderKey::starred(),
            });
            let mut accs = accounts.to_vec();
            accs.sort_by_key(|a| a.account_id);
            for a in accs {
                let e = a.email.trim().to_string();
                if e.is_empty() {
                    continue;
                }
                out.push(Folder {
                    name: e.clone(),
                    key: FolderKey::standard(MailboxKind::Inbox, Some(a.account_id)),
                });
                out.push(Folder {
                    name: format!("Sent:{}", e),
                    key: FolderKey::standard(MailboxKind::Sent, Some(a.account_id)),
                });
            }

            // 自定义文件夹属于用户、跨邮箱。默认直接显示原名；若与内置/邮箱文件夹重名，
            // 放到 Folders/ 前缀下保证 IMAP 名称唯一且永不遮蔽 INBOX/Sent/Trash。
            let mut used: Vec<String> = out.iter().map(|f| f.name.to_ascii_lowercase()).collect();
            for cf in custom_folders {
                let base = cf.name.trim();
                let base = if base.is_empty() {
                    format!("Folder {}", cf.folder_id)
                } else {
                    base.to_string()
                };
                let mut candidate = if used
                    .iter()
                    .any(|u| u.eq_ignore_ascii_case(&base.to_ascii_lowercase()))
                {
                    format!("Folders/{}", base)
                } else {
                    base.clone()
                };
                let mut suffix = cf.folder_id;
                while used
                    .iter()
                    .any(|u| u.eq_ignore_ascii_case(&candidate.to_ascii_lowercase()))
                {
                    candidate = format!("Folders/{} ({})", base, suffix);
                    suffix = suffix.saturating_add(1);
                }
                used.push(candidate.to_ascii_lowercase());
                out.push(Folder {
                    name: candidate,
                    key: FolderKey::custom(cf.folder_id),
                });
            }
        }
    }
    out
}

fn upsert_item(items: &mut Vec<EmailItem>, item: EmailItem) {
    match items.binary_search_by_key(&item.email_id, |i| i.email_id) {
        Ok(idx) => items[idx] = item,
        Err(idx) => items.insert(idx, item),
    }
}

fn snapshot_changed(a: &Snapshot, b: &Snapshot) -> bool {
    if a.items.len() != b.items.len() || a.total != b.total {
        return true;
    }
    for (x, y) in a.items.iter().zip(b.items.iter()) {
        if x.email_id != y.email_id
            || x.unread != y.unread
            || x.is_star != y.is_star
            || x.folder_id != y.folder_id
            || x.is_del != y.is_del
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imap_uids_are_per_folder_monotonic_and_never_reused() {
        let cfg = Config::for_test("http://127.0.0.1:1");
        let store = Store::new(cfg, "admin@example.com", "secret");
        let key = FolderKey::standard(MailboxKind::Inbox, None);
        let items = |ids: &[u64]| {
            ids.iter()
                .map(|id| EmailItem {
                    email_id: *id,
                    ..Default::default()
                })
                .collect::<Vec<_>>()
        };

        let s1 = store.build_snapshot(key, items(&[10, 20, 30]), 3);
        assert_eq!(
            s1.items.iter().map(|i| i.imap_uid).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(s1.uid_next, 4);

        // 最高 UID 邮件 30 移出，同时更小 email_id 的邮件 25 移入：新 UID 必须大于旧最大 UID，UIDNEXT 不倒退。
        let s2 = store.build_snapshot(key, items(&[10, 20, 25]), 3);
        let uid25 = s2.items.iter().find(|i| i.email_id == 25).unwrap().imap_uid;
        assert_eq!(uid25, 4);
        assert_eq!(
            s2.items.iter().map(|i| i.imap_uid).collect::<Vec<_>>(),
            vec![1, 2, 4]
        );
        assert_eq!(s2.uid_next, 5);

        // 全部移出再回来也拿全新 UID，不复用旧 UID；不同文件夹 UID 命名空间独立。
        let s3 = store.build_snapshot(key, items(&[]), 0);
        assert!(s3.items.is_empty() && s3.uid_next == 5);
        let s4 = store.build_snapshot(key, items(&[10]), 1);
        assert_eq!(s4.items[0].imap_uid, 5);
        let trash = store.build_snapshot(FolderKey::trash(), items(&[10]), 1);
        assert_eq!(trash.items[0].imap_uid, 1);
    }

    #[test]
    fn custom_folder_listing_avoids_builtin_collisions() {
        let accounts = vec![
            Account {
                account_id: 1,
                email: "admin@example.com".into(),
                ..Default::default()
            },
            Account {
                account_id: 2,
                email: "alias@example.com".into(),
                ..Default::default()
            },
        ];
        let custom = vec![
            CustomFolder {
                folder_id: 5,
                name: "工作".into(),
            },
            CustomFolder {
                folder_id: 6,
                name: "Trash".into(),
            },
        ];
        let multi = build_folder_list(&LoginMode::Multi, &accounts, &custom);
        let names: Vec<&str> = multi.iter().map(|f| f.name.as_str()).collect();
        assert!(names.contains(&"Trash"));
        assert!(names.contains(&"工作"));
        assert!(names.contains(&"Folders/Trash"));
        assert!(names.contains(&"Starred"));
        let star = multi.iter().find(|f| f.name == "Starred").unwrap();
        assert!(star.key.starred);
        let trash = multi.iter().find(|f| f.name == "Trash").unwrap();
        assert!(trash.key.trash);
        let custom_trash = multi.iter().find(|f| f.name == "Folders/Trash").unwrap();
        assert_eq!(custom_trash.key.folder_id, Some(6));
        assert!(!custom_trash.key.trash);

        let single = build_folder_list(
            &LoginMode::Single("admin@example.com".into()),
            &accounts,
            &custom,
        );
        assert_eq!(single.len(), 2);
        assert_eq!(build_email_query(trash.key, 10, 50, 0).trash, true);
        assert_eq!(
            build_email_query(custom_trash.key, 10, 50, 0).folder_id,
            Some(6)
        );
    }

    #[test]
    fn date_range_split() {
        let (left, right) = split_date_range("2026-01-01 00:00:00", "2026-12-31 23:59:59").unwrap();
        assert_eq!(left.0, "2026-01-01 00:00:00");
        assert_eq!(right.1, "2026-12-31 23:59:59");
        assert!(
            left.1 < right.0,
            "左右区间不能重叠：{} vs {}",
            left.1,
            right.0
        );
        assert!(split_date_range("2026-01-01 00:00:00", "2026-01-01 00:05:00").is_none());
    }
}
