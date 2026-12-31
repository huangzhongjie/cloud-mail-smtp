//! IMAP4rev1 服务端：把 cloud-mail 的收件 / 发件记录翻译为 IMAP 协议。

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::Arc;
use std::time::Duration;

use tokio_rustls::TlsAcceptor;
use tracing::{debug, info, warn};

use crate::mime;
use crate::model::EmailItem;
use crate::net::{null_conn, AsyncStream, Conn};
use crate::registry::Registry;
use crate::store::{Folder, LoginMode, MailboxKind, Store};
use crate::util::*;

pub async fn serve(
    stream: Box<dyn AsyncStream>,
    registry: Arc<Registry>,
    tls: Option<TlsAcceptor>,
    implicit_tls: bool,
) {
    let conn = Conn::new(stream);
    let mut s = Session {
        registry,
        conn,
        tls,
        tls_active: implicit_tls,
        authed: false,
        store: None,
        mode: LoginMode::Multi,
        selected: None,
        read_only: false,
        known: Vec::new(),
        known_flags: HashMap::new(),
    };
    if let Err(e) = s.run().await {
        debug!("IMAP 会话结束: {}", e);
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Atom(String),
    Str(String),
    List(Vec<Tok>),
}

impl Tok {
    fn atom(&self) -> Option<&str> {
        match self {
            Tok::Atom(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn string(&self) -> Option<String> {
        match self {
            Tok::Atom(s) | Tok::Str(s) => Some(s.clone()),
            Tok::List(_) => None,
        }
    }
}

fn skip_ws(c: &[char], pos: &mut usize) {
    while *pos < c.len() && (c[*pos] == ' ' || c[*pos] == '\t') {
        *pos += 1;
    }
}

fn tokenize(input: &[u8]) -> Option<Vec<Tok>> {
    let s = String::from_utf8_lossy(input);
    let chars: Vec<char> = s.chars().collect();
    let mut pos = 0usize;
    let mut out = Vec::new();
    loop {
        skip_ws(&chars, &mut pos);
        if pos >= chars.len() {
            break;
        }
        if chars[pos] == ')' {
            pos += 1;
            continue;
        }
        out.push(parse_tok(&chars, &mut pos)?);
    }
    Some(out)
}

fn parse_tok(c: &[char], pos: &mut usize) -> Option<Tok> {
    skip_ws(c, pos);
    if *pos >= c.len() {
        return None;
    }
    match c[*pos] {
        '(' => {
            *pos += 1;
            let mut items = Vec::new();
            loop {
                skip_ws(c, pos);
                if *pos >= c.len() {
                    return None;
                }
                if c[*pos] == ')' {
                    *pos += 1;
                    break;
                }
                items.push(parse_tok(c, pos)?);
            }
            Some(Tok::List(items))
        }
        '"' => {
            *pos += 1;
            let mut s = String::new();
            while *pos < c.len() {
                let ch = c[*pos];
                if ch == '\\' && *pos + 1 < c.len() {
                    s.push(c[*pos + 1]);
                    *pos += 2;
                    continue;
                }
                if ch == '"' {
                    *pos += 1;
                    break;
                }
                s.push(ch);
                *pos += 1;
            }
            Some(Tok::Str(s))
        }
        _ => {
            let mut s = String::new();
            let mut bracket = 0i32;
            while *pos < c.len() {
                let ch = c[*pos];
                if ch == '[' {
                    bracket += 1;
                } else if ch == ']' {
                    bracket -= 1;
                }
                if bracket <= 0 && (ch == ' ' || ch == '\t' || ch == '(' || ch == ')') {
                    break;
                }
                s.push(ch);
                *pos += 1;
            }
            if s.is_empty() {
                return None;
            }
            Some(Tok::Atom(s))
        }
    }
}

fn io_err(e: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::Other, e.to_string())
}

fn sanitize_text(s: &str) -> String {
    s.chars()
        .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
        .take(200)
        .collect()
}

fn valid_custom_folder_name(name: &str) -> Result<String, &'static str> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Folder name cannot be empty");
    }
    if name.chars().count() > 50 {
        return Err("Folder name must not exceed 50 characters");
    }
    if name.chars().any(|c| matches!(c, '\0' | '\r' | '\n')) {
        return Err("Folder name contains invalid control characters");
    }
    Ok(name.to_string())
}

struct Session {
    registry: Arc<Registry>,
    conn: Conn,
    tls: Option<TlsAcceptor>,
    tls_active: bool,
    authed: bool,
    store: Option<Arc<Store>>,
    mode: LoginMode,
    selected: Option<Folder>,
    read_only: bool,
    known: Vec<u64>,
    known_flags: HashMap<u64, Vec<String>>,
}

impl Session {
    async fn send(&mut self, s: &str) -> io::Result<()> {
        self.conn.write_all(s.as_bytes()).await
    }

    async fn ok(&mut self, tag: &str, text: &str) -> io::Result<()> {
        self.send(&format!("{} OK {}\r\n", tag, text)).await
    }

    async fn no(&mut self, tag: &str, text: &str) -> io::Result<()> {
        self.send(&format!("{} NO {}\r\n", tag, text)).await
    }

    async fn bad(&mut self, tag: &str, text: &str) -> io::Result<()> {
        self.send(&format!("{} BAD {}\r\n", tag, text)).await
    }

    fn capabilities(&self) -> String {
        let mut v = vec![
            "IMAP4rev1",
            "AUTH=PLAIN",
            "IDLE",
            "NAMESPACE",
            "ID",
            "MOVE",
            "SPECIAL-USE",
            "UIDPLUS",
        ];
        if self.tls.is_some() && !self.tls_active {
            v.push("STARTTLS");
        }
        v.join(" ")
    }

    fn st(&self) -> &Arc<Store> {
        self.store
            .as_ref()
            .expect("authenticated session has store")
    }

    async fn do_login(&mut self, user: &str, pass: &str) -> Result<(), String> {
        let (store, mode) = match self.registry.login(user, pass).await {
            Ok(v) => v,
            Err(e) => {
                warn!("IMAP 认证失败: {} — {}", user, sanitize_text(&e));
                return Err(e);
            }
        };
        info!("IMAP 认证成功: {}", user);
        self.store = Some(store);
        self.mode = mode;
        self.authed = true;
        self.selected = None;
        self.known.clear();
        self.known_flags.clear();
        Ok(())
    }

    async fn greeting(&mut self) -> io::Result<()> {
        let caps = self.capabilities();
        let domain = self.registry.cfg().imap_domain.clone();
        self.send(&format!(
            "* OK [CAPABILITY {}] {} IMAP4rev1 cloud-mail-smtp ready\r\n",
            caps, domain
        ))
        .await
    }

    async fn run(&mut self) -> io::Result<()> {
        self.greeting().await?;
        loop {
            let line = match self.conn.read_line().await? {
                Some(l) => l,
                None => return Ok(()),
            };
            if line.iter().all(|b| b.is_ascii_whitespace()) {
                continue;
            }
            let full = self.read_full_command(line).await?;
            let toks = match tokenize(&full) {
                Some(t) => t,
                None => {
                    self.send("* BAD Invalid command\r\n").await?;
                    continue;
                }
            };
            let tag = toks
                .first()
                .and_then(|t| t.atom())
                .unwrap_or("*")
                .to_string();
            if toks.len() < 2 {
                self.bad(&tag, "Missing command").await?;
                continue;
            }
            let cmd = toks[1].atom().unwrap_or("").to_ascii_uppercase();
            let args = if toks.len() > 2 { &toks[2..] } else { &[][..] };

            if self.authed
                && self.selected.is_some()
                && !matches!(cmd.as_str(), "IDLE" | "LOGOUT" | "CLOSE")
            {
                self.sync_view().await?;
            }

            let quit = self.dispatch(&tag, &cmd, args).await?;
            if quit {
                return Ok(());
            }
        }
    }

    async fn read_full_command(&mut self, mut line: Vec<u8>) -> io::Result<Vec<u8>> {
        let mut out: Vec<u8> = Vec::new();
        loop {
            let s = String::from_utf8_lossy(&line).to_string();
            let trimmed = s.trim_end();
            let mut continued = false;
            if trimmed.ends_with('}') {
                if let Some(open) = trimmed.rfind('{') {
                    let inner = trimmed[open + 1..trimmed.len() - 1].trim_end_matches('+');
                    if let Ok(n) = inner.parse::<usize>() {
                        if n <= 16 * 1024 * 1024 {
                            out.extend_from_slice(trimmed[..open].as_bytes());
                            let lit = self.conn.read_exact_n(n).await?;
                            out.push(b'"');
                            for &b in &lit {
                                match b {
                                    b'"' | b'\\' => {
                                        out.push(b'\\');
                                        out.push(b);
                                    }
                                    b'\r' | b'\n' => out.push(b' '),
                                    _ => out.push(b),
                                }
                            }
                            out.push(b'"');
                            line = self.conn.read_line().await?.unwrap_or_default();
                            continued = true;
                        }
                    }
                }
            }
            if !continued {
                out.extend_from_slice(trimmed.as_bytes());
                break;
            }
        }
        Ok(out)
    }

    async fn dispatch(&mut self, tag: &str, cmd: &str, args: &[Tok]) -> io::Result<bool> {
        let needs_auth = !matches!(
            cmd,
            "CAPABILITY"
                | "NOOP"
                | "LOGOUT"
                | "ID"
                | "LOGIN"
                | "AUTHENTICATE"
                | "STARTTLS"
                | "ENABLE"
        );
        if needs_auth && !self.authed {
            self.no(tag, "[AUTHENTICATIONFAILED] Please authenticate first")
                .await?;
            return Ok(false);
        }

        match cmd {
            "CAPABILITY" => {
                let caps = self.capabilities();
                self.send(&format!("* CAPABILITY {}\r\n", caps)).await?;
                self.ok(tag, "CAPABILITY completed").await?;
            }
            "NOOP" => {
                self.sync_selected().await?;
                self.ok(tag, "NOOP completed").await?;
            }
            "CHECK" => {
                self.sync_selected().await?;
                self.ok(tag, "CHECK completed").await?;
            }
            "LOGOUT" => {
                self.send("* BYE cloud-mail-smtp logging out\r\n").await?;
                self.ok(tag, "LOGOUT completed").await?;
                return Ok(true);
            }
            "ID" => {
                self.send("* ID NIL\r\n").await?;
                self.ok(tag, "ID completed").await?;
            }
            "ENABLE" => {
                self.send("* ENABLED\r\n").await?;
                self.ok(tag, "ENABLE completed").await?;
            }
            "LOGIN" => {
                let user = args.first().and_then(|t| t.string()).unwrap_or_default();
                let pass = args.get(1).and_then(|t| t.string()).unwrap_or_default();
                if self.authed {
                    self.ok(tag, "LOGIN completed").await?;
                } else {
                    match self.do_login(&user, &pass).await {
                        Ok(()) => {
                            let caps = self.capabilities();
                            self.send(&format!(
                                "{} OK [CAPABILITY {}] LOGIN completed\r\n",
                                tag, caps
                            ))
                            .await?;
                        }
                        Err(msg) => {
                            self.no(
                                tag,
                                &format!("[AUTHENTICATIONFAILED] {}", sanitize_text(&msg)),
                            )
                            .await?;
                        }
                    }
                }
            }
            "AUTHENTICATE" => self.cmd_authenticate(tag, args).await?,
            "STARTTLS" => {
                if self.tls_active || self.tls.is_none() {
                    self.no(tag, "STARTTLS not available").await?;
                } else {
                    self.send(&format!("{} OK Begin TLS negotiation now\r\n", tag))
                        .await?;
                    self.upgrade_tls().await?;
                    self.authed = false;
                    self.store = None;
                    self.mode = LoginMode::Multi;
                    self.selected = None;
                    self.known.clear();
                    self.known_flags.clear();
                }
            }
            "NAMESPACE" => {
                self.send("* NAMESPACE ((\"\" \"/\")) NIL NIL\r\n").await?;
                self.ok(tag, "NAMESPACE completed").await?;
            }
            "SELECT" => self.cmd_select(tag, false, args).await?,
            "EXAMINE" => self.cmd_select(tag, true, args).await?,
            "STATUS" => self.cmd_status(tag, args).await?,
            "LIST" | "LSUB" => self.cmd_list(tag, args, cmd == "LSUB").await?,
            "SUBSCRIBE" | "UNSUBSCRIBE" => self.ok(tag, &format!("{} completed", cmd)).await?,
            "CREATE" => self.cmd_create(tag, args).await?,
            "DELETE" => self.cmd_delete_mailbox(tag, args).await?,
            "RENAME" => self.cmd_rename(tag, args).await?,
            "APPEND" => {
                self.no(tag, "[UNSUPPORTED] APPEND is not supported by cloud-mail")
                    .await?
            }
            "COPY" | "MOVE" => self.cmd_copy_move(tag, false, args, cmd == "MOVE").await?,
            "CLOSE" => self.cmd_close(tag).await?,
            "EXPUNGE" => self.cmd_expunge(tag, false, None).await?,
            "FETCH" => self.cmd_fetch(tag, false, args).await?,
            "SEARCH" => self.cmd_search(tag, false, args).await?,
            "STORE" => self.cmd_store(tag, false, args).await?,
            "UID" => {
                let sub = args
                    .first()
                    .and_then(|t| t.atom())
                    .unwrap_or("")
                    .to_ascii_uppercase();
                let rest = if args.len() > 1 { &args[1..] } else { &[][..] };
                match sub.as_str() {
                    "FETCH" => self.cmd_fetch(tag, true, rest).await?,
                    "SEARCH" => self.cmd_search(tag, true, rest).await?,
                    "STORE" => self.cmd_store(tag, true, rest).await?,
                    "EXPUNGE" => {
                        let set = rest.first().and_then(|t| t.string());
                        self.cmd_expunge(tag, true, set.as_deref()).await?
                    }
                    "COPY" | "MOVE" => self.cmd_copy_move(tag, true, rest, sub == "MOVE").await?,
                    _ => self.bad(tag, "Unknown UID subcommand").await?,
                }
            }
            "IDLE" => return self.cmd_idle(tag).await,
            _ => self.bad(tag, &format!("Unknown command {}", cmd)).await?,
        }
        Ok(false)
    }

    async fn cmd_authenticate(&mut self, tag: &str, args: &[Tok]) -> io::Result<()> {
        let mech = args
            .first()
            .and_then(|t| t.atom())
            .unwrap_or("")
            .to_ascii_uppercase();
        let creds = match mech.as_str() {
            "PLAIN" => {
                let payload = match args.get(1).and_then(|t| t.string()) {
                    Some(ir) if ir == "=" => String::new(),
                    Some(ir) => ir,
                    None => {
                        self.send("+ \r\n").await?;
                        let line = self.conn.read_line().await?.unwrap_or_default();
                        String::from_utf8_lossy(&line).to_string()
                    }
                };
                let raw = b64_decode(payload.trim()).unwrap_or_default();
                let parts: Vec<&[u8]> = raw.split(|&b| b == 0).collect();
                let (u, p) = match parts.len() {
                    3 => (
                        String::from_utf8_lossy(parts[1]).to_string(),
                        String::from_utf8_lossy(parts[2]).to_string(),
                    ),
                    2 => (
                        String::from_utf8_lossy(parts[0]).to_string(),
                        String::from_utf8_lossy(parts[1]).to_string(),
                    ),
                    _ => (String::new(), String::new()),
                };
                Some((u, p))
            }
            "LOGIN" => {
                self.send("+ VXNlcm5hbWU6\r\n").await?;
                let u = self.conn.read_line().await?.unwrap_or_default();
                let u = b64_decode(String::from_utf8_lossy(&u).trim())
                    .map(|b| String::from_utf8_lossy(&b).to_string())
                    .unwrap_or_default();
                self.send("+ UGFzc3dvcmQ6\r\n").await?;
                let p = self.conn.read_line().await?.unwrap_or_default();
                let p = b64_decode(String::from_utf8_lossy(&p).trim())
                    .map(|b| String::from_utf8_lossy(&b).to_string())
                    .unwrap_or_default();
                Some((u, p))
            }
            _ => None,
        };

        match creds {
            Some((u, p)) => match self.do_login(&u, &p).await {
                Ok(()) => {
                    let caps = self.capabilities();
                    self.send(&format!(
                        "{} OK [CAPABILITY {}] AUTHENTICATE completed\r\n",
                        tag, caps
                    ))
                    .await
                }
                Err(msg) => {
                    self.no(
                        tag,
                        &format!("[AUTHENTICATIONFAILED] {}", sanitize_text(&msg)),
                    )
                    .await
                }
            },
            None => self.no(tag, "Unsupported authentication mechanism").await,
        }
    }

    async fn upgrade_tls(&mut self) -> io::Result<()> {
        let acceptor = match self.tls.clone() {
            Some(a) => a,
            None => return Ok(()),
        };
        let old = std::mem::replace(&mut self.conn, null_conn());
        let inner = old.into_inner();
        let tls_stream = acceptor.accept(inner).await.map_err(io_err)?;
        self.conn = Conn::new(Box::new(tls_stream));
        self.tls_active = true;
        Ok(())
    }

    async fn sync_selected(&mut self) -> io::Result<()> {
        if !self.authed {
            return Ok(());
        }
        let key = match &self.selected {
            Some(f) => f.key,
            None => return Ok(()),
        };
        let store = self.st().clone();
        if !store.sync_on_demand(key).await {
            return Ok(());
        }
        if let Some(snap) = store.snapshot(key) {
            let ids: Vec<u64> = snap.items.iter().map(|i| i.imap_uid).collect();
            if ids.len() > self.known.len() && ids[..self.known.len()] == self.known[..] {
                self.known = ids;
                self.send(&format!("* {} EXISTS\r\n", self.known.len()))
                    .await?;
            }
        }
        Ok(())
    }

    async fn cmd_select(&mut self, tag: &str, readonly: bool, args: &[Tok]) -> io::Result<()> {
        let raw_name = match args.first().and_then(|t| t.string()) {
            Some(n) => n,
            None => return self.bad(tag, "Missing mailbox name").await,
        };
        let name = decode_imap_mailbox(&raw_name);
        let store = self.st().clone();
        if let Err(e) = store.refresh_custom_folders().await {
            debug!("SELECT 前刷新自定义文件夹失败: {}", e);
        }
        let folder = match store.find_folder(&self.mode, &name) {
            Some(f) => f,
            None => return self.no(tag, "Mailbox does not exist").await,
        };
        store.sync_on_demand(folder.key).await;
        let snap = match store.ensure_snapshot(folder.key).await {
            Ok(s) => s,
            Err(e) => return self.no(tag, &format!("Cannot open mailbox: {}", e)).await,
        };
        self.selected = Some(folder);
        self.read_only = readonly;
        self.known = snap.items.iter().map(|i| i.imap_uid).collect();
        self.known_flags.clear();
        for it in &snap.items {
            self.known_flags.insert(it.imap_uid, store.flags_for(it));
        }
        let uidnext = snap.uid_next;
        let uidvalidity = snap.uid_validity;
        let resp = format!(
            "* {} EXISTS\r\n\
             * 0 RECENT\r\n\
             * OK [UIDVALIDITY {}] UIDs valid\r\n\
             * OK [UIDNEXT {}] Predicted next UID\r\n\
             * FLAGS (\\Seen \\Flagged \\Deleted)\r\n\
             * OK [PERMANENTFLAGS (\\Seen \\Flagged \\Deleted)] Flags permitted\r\n\
             {} OK [{}] {} completed\r\n",
            self.known.len(),
            uidvalidity,
            uidnext,
            tag,
            if readonly { "READ-ONLY" } else { "READ-WRITE" },
            if readonly { "EXAMINE" } else { "SELECT" }
        );
        self.send(&resp).await
    }

    async fn cmd_status(&mut self, tag: &str, args: &[Tok]) -> io::Result<()> {
        let raw_name = args.first().and_then(|t| t.string()).unwrap_or_default();
        let name = decode_imap_mailbox(&raw_name);
        let store = self.st().clone();
        if let Err(e) = store.refresh_custom_folders().await {
            debug!("STATUS 前刷新自定义文件夹失败: {}", e);
        }
        let folder = match store.find_folder(&self.mode, &name) {
            Some(f) => f,
            None => return self.no(tag, "Mailbox does not exist").await,
        };
        let want: Vec<String> = match args.get(1) {
            Some(Tok::List(l)) => l
                .iter()
                .filter_map(|t| t.atom())
                .map(|s| s.to_ascii_uppercase())
                .collect(),
            Some(_) => args[1..]
                .iter()
                .filter_map(|t| t.atom())
                .map(|s| s.to_ascii_uppercase())
                .collect(),
            None => Vec::new(),
        };
        store.sync_on_demand(folder.key).await;
        let (messages, unseen, uidnext, uidvalidity, sizes) = match store
            .ensure_snapshot(folder.key)
            .await
        {
            Ok(s) => (
                s.items.len(),
                s.items.iter().filter(|i| !store.is_seen(i)).count(),
                s.uid_next,
                s.uid_validity,
                s.items.iter().map(|i| i.approx_size()).sum::<u64>(),
            ),
            Err(e) => {
                warn!("STATUS {} 快照失败（{}），改轻量探测总数", folder.name, e);
                match store.probe_total(folder.key).await {
                    Ok(total) => (
                        total as usize,
                        0,
                        store.uid_next_for(folder.key),
                        store.uid_validity(),
                        0,
                    ),
                    Err(e2) => return self.no(tag, &format!("Cannot open mailbox: {}", e2)).await,
                }
            }
        };
        let mut parts = Vec::new();
        for w in &want {
            match w.as_str() {
                "MESSAGES" => parts.push(format!("MESSAGES {}", messages)),
                "UNSEEN" => parts.push(format!("UNSEEN {}", unseen)),
                "UIDNEXT" => parts.push(format!("UIDNEXT {}", uidnext)),
                "UIDVALIDITY" => parts.push(format!("UIDVALIDITY {}", uidvalidity)),
                "RECENT" => parts.push("RECENT 0".to_string()),
                "SIZE" => parts.push(format!("SIZE {}", sizes)),
                _ => {}
            }
        }
        let echo = if raw_name.is_empty() {
            imap_quoted(&encode_imap_mailbox(&folder.name))
        } else {
            imap_quoted(&raw_name)
        };
        self.send(&format!("* STATUS {} ({})\r\n", echo, parts.join(" ")))
            .await?;
        self.ok(tag, "STATUS completed").await
    }

    async fn cmd_list(&mut self, tag: &str, args: &[Tok], lsub: bool) -> io::Result<()> {
        // 支持 RFC 6154：LIST (SPECIAL-USE) "" "*"（以及普通 LIST "" "*"）。
        let options = match args.first() {
            Some(Tok::List(items)) => Some(
                items
                    .iter()
                    .filter_map(|t| t.atom())
                    .map(|s| s.to_ascii_uppercase())
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        };
        let special_only = options
            .as_ref()
            .map(|opts| opts.iter().any(|o| o == "SPECIAL-USE"))
            .unwrap_or(false);
        let pattern_idx = if options.is_some() { 2 } else { 1 };
        let pattern_raw = args
            .get(pattern_idx)
            .and_then(|t| t.string())
            .unwrap_or_else(|| "*".to_string());
        let pattern = decode_imap_mailbox(&pattern_raw);
        let verb = if lsub { "LSUB" } else { "LIST" };
        if pattern.is_empty() {
            self.send(&format!("* {} (\\Noselect) \"/\" \"\"\r\n", verb))
                .await?;
            return self.ok(tag, &format!("{} completed", verb)).await;
        }
        let store = self.st().clone();
        if let Err(e) = store.refresh_custom_folders().await {
            debug!("LIST 前刷新自定义文件夹失败: {}", e);
        }
        let folders = store.folders(&self.mode);
        let mut names: Vec<(String, Option<Folder>)> = folders
            .iter()
            .cloned()
            .map(|f| (f.name.clone(), Some(f)))
            .collect();
        for f in &folders {
            for (idx, ch) in f.name.char_indices() {
                if ch == '/' && idx > 0 {
                    let parent = &f.name[..idx];
                    if !names.iter().any(|(n, _)| n.eq_ignore_ascii_case(parent)) {
                        names.push((parent.to_string(), None));
                    }
                }
            }
        }
        names.sort_by(|a, b| a.0.to_ascii_lowercase().cmp(&b.0.to_ascii_lowercase()));
        let upper = pattern.to_ascii_uppercase();
        for (name, folder) in &names {
            if !imap_wildcard_match(&pattern, name, '/')
                && !imap_wildcard_match(&upper, &name.to_ascii_uppercase(), '/')
            {
                continue;
            }
            let prefix = format!("{}/", name);
            let has_children = names
                .iter()
                .any(|(c, _)| c.len() > name.len() && c.starts_with(&prefix));
            let mut attrs = Vec::new();
            if folder.is_none() {
                attrs.push("\\Noselect");
            }
            attrs.push(if has_children {
                "\\HasChildren"
            } else {
                "\\HasNoChildren"
            });
            if let Some(f) = folder {
                if f.key.trash {
                    attrs.push("\\Trash");
                } else if f.key.starred {
                    attrs.push("\\Flagged");
                } else if f.key.folder_id.is_none() && f.key.kind == MailboxKind::Sent {
                    attrs.push("\\Sent");
                }
            }
            if special_only {
                let special = folder
                    .as_ref()
                    .map(|f| {
                        f.key.trash
                            || f.key.starred
                            || (f.key.folder_id.is_none() && f.key.kind == MailboxKind::Sent)
                    })
                    .unwrap_or(false);
                if !special {
                    continue;
                }
            }
            self.send(&format!(
                "* {} ({}) \"/\" {}\r\n",
                verb,
                attrs.join(" "),
                imap_quoted(&encode_imap_mailbox(name))
            ))
            .await?;
        }
        self.ok(tag, &format!("{} completed", verb)).await
    }

    async fn sync_view(&mut self) -> io::Result<()> {
        let key = match &self.selected {
            Some(f) => f.key,
            None => return Ok(()),
        };
        let store = self.st().clone();
        let snap = match store.snapshot(key) {
            Some(s) => s,
            None => return Ok(()),
        };
        let new_uids: Vec<u64> = snap.items.iter().map(|i| i.imap_uid).collect();

        let new_set: HashSet<u64> = new_uids.iter().copied().collect();
        let mut i = 0;
        while i < self.known.len() {
            if !new_set.contains(&self.known[i]) {
                let uid = self.known[i];
                self.send(&format!("* {} EXPUNGE\r\n", i + 1)).await?;
                self.known.remove(i);
                self.known_flags.remove(&uid);
            } else {
                i += 1;
            }
        }

        let known_set: HashSet<u64> = self.known.iter().copied().collect();
        let mut added = 0usize;
        for uid in &new_uids {
            if !known_set.contains(uid) {
                self.known.push(*uid);
                added += 1;
            }
        }
        if added > 0 {
            self.known.sort_unstable();
            let n = self.known.len();
            self.send(&format!("* {} EXISTS\r\n", n)).await?;
        }

        for it in &snap.items {
            let seq = match self.known.binary_search(&it.imap_uid) {
                Ok(idx) => idx + 1,
                Err(_) => continue,
            };
            let cur = store.flags_for(it);
            let cur_s = cur.join(" ");
            let old_s = self
                .known_flags
                .get(&it.imap_uid)
                .map(|v| v.join(" "))
                .unwrap_or_default();
            if old_s != cur_s {
                self.known_flags.insert(it.imap_uid, cur);
                self.send(&format!(
                    "* {} FETCH (UID {} FLAGS ({}))\r\n",
                    seq, it.imap_uid, cur_s
                ))
                .await?;
            }
        }
        Ok(())
    }

    fn resolve_set(&self, set: &str, uid_mode: bool) -> Option<Vec<(u32, u64)>> {
        let mut out = Vec::new();
        if uid_mode {
            let max = self.known.last().copied().unwrap_or(0);
            let ids = parse_id_set(set, max)?;
            for id in ids {
                if let Ok(idx) = self.known.binary_search(&id) {
                    out.push(((idx + 1) as u32, id));
                }
            }
        } else {
            let max = self.known.len() as u64;
            let seqs = parse_id_set(set, max)?;
            for s in seqs {
                if s >= 1 && (s as usize) <= self.known.len() {
                    out.push((s as u32, self.known[(s - 1) as usize]));
                }
            }
        }
        Some(out)
    }

    async fn cmd_fetch(&mut self, tag: &str, uid_mode: bool, args: &[Tok]) -> io::Result<()> {
        let set = match args.first().and_then(|t| t.string()) {
            Some(s) => s,
            None => return self.bad(tag, "Missing sequence set").await,
        };
        let items = match parse_fetch_items(args.get(1)) {
            Some(v) if !v.is_empty() => v,
            _ => return self.bad(tag, "Invalid fetch items").await,
        };
        let entries = match self.resolve_set(&set, uid_mode) {
            Some(e) => e,
            None => return self.bad(tag, "Invalid sequence set").await,
        };
        let key = match &self.selected {
            Some(f) => f.key,
            None => return self.bad(tag, "No mailbox selected").await,
        };
        let store = self.st().clone();
        let snap = match store.snapshot(key) {
            Some(s) => s,
            None => return self.ok(tag, "FETCH completed").await,
        };

        let need_full = items.iter().any(|i| match i {
            FetchItem::Body { section, .. } => !section.is_header_only(),
            FetchItem::Rfc822 | FetchItem::Rfc822Text => true,
            _ => false,
        });
        let mark_seen = items.iter().any(|i| match i {
            FetchItem::Body {
                peek,
                section,
                partial: _,
            } => !*peek && !section.is_header_only(),
            FetchItem::Rfc822 | FetchItem::Rfc822Text => true,
            _ => false,
        });
        let need_full_item = items.iter().any(|it| {
            matches!(
                it,
                FetchItem::BodyStructure
                    | FetchItem::Rfc822Size
                    | FetchItem::Body { .. }
                    | FetchItem::Rfc822
                    | FetchItem::Rfc822Header
                    | FetchItem::Rfc822Text
            )
        });
        if need_full_item {
            let mut want: Vec<EmailItem> = Vec::new();
            for (_, uid) in &entries {
                if let Ok(idx) = snap.items.binary_search_by_key(uid, |i| i.imap_uid) {
                    let it = &snap.items[idx];
                    if it.partial {
                        want.push(it.clone());
                    }
                }
            }
            if !want.is_empty() {
                store.prefetch_full(&want).await;
            }
        }

        for (seq, uid) in entries {
            let item = match snap.items.binary_search_by_key(&uid, |i| i.imap_uid) {
                Ok(idx) => snap.items[idx].clone(),
                Err(_) => continue,
            };
            if mark_seen {
                let _ = store.set_seen(&[item.email_id]).await;
            }
            let full_item: Option<Arc<EmailItem>> = if need_full_item {
                match store.full_item(&item).await {
                    Ok(f) => Some(f),
                    Err(e) => {
                        warn!("补齐邮件 {} 完整记录失败（{}），使用摘要渲染", uid, e);
                        None
                    }
                }
            } else {
                None
            };
            let src: &EmailItem = full_item.as_deref().unwrap_or(&item);
            let rendered = if need_full {
                store.render(src).await
            } else {
                store.render_meta(src).await
            };

            let mut out: Vec<u8> = Vec::with_capacity(512);
            out.extend_from_slice(format!("* {} FETCH (", seq).as_bytes());
            let mut first = true;
            if uid_mode && !items.iter().any(|it| matches!(it, FetchItem::Uid)) {
                push_atom(&mut out, &mut first, &format!("UID {}", uid));
            }
            for it in &items {
                match it {
                    FetchItem::Flags => {
                        let mut flags = store.flags_for(&item);
                        if mark_seen && !has_flag(&flags, "\\Seen") {
                            flags.insert(0, "\\Seen".to_string());
                        }
                        push_atom(
                            &mut out,
                            &mut first,
                            &format!("FLAGS ({})", flags.join(" ")),
                        );
                    }
                    FetchItem::Uid => push_atom(&mut out, &mut first, &format!("UID {}", uid)),
                    FetchItem::InternalDate => push_atom(
                        &mut out,
                        &mut first,
                        &format!(
                            "INTERNALDATE \"{}\"",
                            format_imap_datetime(rendered.internal_date)
                        ),
                    ),
                    FetchItem::Rfc822Size => push_atom(
                        &mut out,
                        &mut first,
                        &format!("RFC822.SIZE {}", rendered.size),
                    ),
                    FetchItem::Envelope => push_atom(
                        &mut out,
                        &mut first,
                        &format!("ENVELOPE {}", rendered.envelope),
                    ),
                    FetchItem::BodyStructure => push_atom(
                        &mut out,
                        &mut first,
                        &format!("BODYSTRUCTURE {}", rendered.bodystructure),
                    ),
                    FetchItem::Body {
                        section, partial, ..
                    } => {
                        let data = section_data(&rendered, section);
                        let mut key = format!("BODY[{}]", section.name());
                        let bytes: &[u8] = match partial {
                            Some((off, cnt)) => {
                                let start = (*off).min(data.len());
                                let end = match cnt {
                                    Some(c) => (start + c).min(data.len()),
                                    None => data.len(),
                                };
                                key.push_str(&format!("<{}>", off));
                                &data[start..end]
                            }
                            None => &data[..],
                        };
                        push_literal(&mut out, &mut first, &key, bytes);
                    }
                    FetchItem::Rfc822 => {
                        push_literal(&mut out, &mut first, "RFC822", &rendered.raw)
                    }
                    FetchItem::Rfc822Header => {
                        push_literal(&mut out, &mut first, "RFC822.HEADER", rendered.header())
                    }
                    FetchItem::Rfc822Text => {
                        push_literal(&mut out, &mut first, "RFC822.TEXT", rendered.text())
                    }
                }
            }
            out.extend_from_slice(b")\r\n");
            self.conn.write_all(&out).await?;
        }
        self.ok(
            tag,
            if uid_mode {
                "UID FETCH completed"
            } else {
                "FETCH completed"
            },
        )
        .await
    }

    async fn cmd_store(&mut self, tag: &str, uid_mode: bool, args: &[Tok]) -> io::Result<()> {
        let set = match args.first().and_then(|t| t.string()) {
            Some(s) => s,
            None => return self.bad(tag, "Missing sequence set").await,
        };
        let mode = args
            .get(1)
            .and_then(|t| t.atom())
            .unwrap_or("")
            .to_ascii_uppercase();
        let silent = mode.ends_with(".SILENT");
        let op = mode.trim_end_matches(".SILENT").to_string();
        if !matches!(op.as_str(), "FLAGS" | "+FLAGS" | "-FLAGS") {
            return self.bad(tag, "Invalid STORE item").await;
        }

        let mut requested: Vec<String> = Vec::new();
        match args.get(2) {
            Some(Tok::List(l)) => {
                for t in l {
                    if let Some(a) = t.atom() {
                        requested.push(a.to_ascii_uppercase());
                    }
                }
            }
            Some(Tok::Atom(a)) => requested.push(a.to_ascii_uppercase()),
            _ => return self.bad(tag, "Missing flags").await,
        }

        if requested.iter().any(|f| f == "\\ANSWERED") {
            return self
                .no(tag, "[UNSUPPORTED] cloud-mail does not support \\Answered")
                .await;
        }
        let entries = match self.resolve_set(&set, uid_mode) {
            Some(e) => e,
            None => return self.bad(tag, "Invalid sequence set").await,
        };
        let key = match &self.selected {
            Some(f) => f.key,
            None => return self.bad(tag, "No mailbox selected").await,
        };
        let store = self.st().clone();
        let snap = match store.snapshot(key) {
            Some(s) => s,
            None => return self.ok(tag, "STORE completed").await,
        };

        let want = |f: &str| requested.iter().any(|r| r.eq_ignore_ascii_case(f));

        for (seq, uid) in entries {
            let item = match snap.items.binary_search_by_key(&uid, |i| i.imap_uid) {
                Ok(idx) => snap.items[idx].clone(),
                Err(_) => continue,
            };
            let cur = store.flags_for(&item);
            let cur_seen = has_flag(&cur, "\\Seen");
            let cur_flagged = has_flag(&cur, "\\Flagged");
            let cur_deleted = store.is_deleted(item.email_id);

            let (new_seen, new_flagged, new_deleted) = match op.as_str() {
                "FLAGS" => (want("\\SEEN"), want("\\FLAGGED"), want("\\DELETED")),
                "+FLAGS" => (
                    cur_seen || want("\\SEEN"),
                    cur_flagged || want("\\FLAGGED"),
                    cur_deleted || want("\\DELETED"),
                ),
                _ => (
                    cur_seen && !want("\\SEEN"),
                    cur_flagged && !want("\\FLAGGED"),
                    cur_deleted && !want("\\DELETED"),
                ),
            };

            if new_seen != cur_seen {
                if new_seen {
                    let _ = store.set_seen(&[item.email_id]).await;
                } else {
                    let _ = store.set_unseen(&[item.email_id]).await;
                }
            }
            if new_flagged != cur_flagged {
                let _ = store.set_flagged(item.email_id, new_flagged).await;
            }
            if new_deleted != cur_deleted {
                store.set_deleted(&[item.email_id], new_deleted);
            }

            let mut flags: Vec<String> = Vec::new();
            if new_seen {
                flags.push("\\Seen".to_string());
            }
            if new_flagged {
                flags.push("\\Flagged".to_string());
            }
            if new_deleted {
                flags.push("\\Deleted".to_string());
            }
            self.known_flags.insert(uid, flags.clone());
            if !silent {
                self.send(&format!(
                    "* {} FETCH (UID {} FLAGS ({}))\r\n",
                    seq,
                    uid,
                    flags.join(" ")
                ))
                .await?;
            }
        }
        self.ok(
            tag,
            if uid_mode {
                "UID STORE completed"
            } else {
                "STORE completed"
            },
        )
        .await
    }

    async fn cmd_search(&mut self, tag: &str, uid_mode: bool, args: &[Tok]) -> io::Result<()> {
        let mut p = SearchParser { toks: args, pos: 0 };
        let mut keys = Vec::new();
        while p.pos < p.toks.len() {
            match p.parse_key() {
                Some(k) => keys.push(k),
                None => return self.bad(tag, "Invalid search criteria").await,
            }
        }
        if keys.is_empty() {
            keys.push(SearchKey::All);
        }

        let key = match &self.selected {
            Some(f) => f.key,
            None => return self.bad(tag, "No mailbox selected").await,
        };
        let store = self.st().clone();
        let snap = match store.snapshot(key) {
            Some(s) => s,
            None => return self.ok(tag, "SEARCH completed").await,
        };

        // 列表摘要缺少 messageId / 正文；涉及头部或正文检索时先并发补齐完整记录（带缓存）。
        let need_full_search = keys.iter().any(search_needs_full);
        let mut full_map: HashMap<u64, Arc<EmailItem>> = HashMap::new();
        if need_full_search {
            let partials: Vec<EmailItem> =
                snap.items.iter().filter(|i| i.partial).cloned().collect();
            if !partials.is_empty() {
                store.prefetch_full(&partials).await;
            }
            for it in &snap.items {
                if let Ok(f) = store.full_item(it).await {
                    full_map.insert(it.imap_uid, f);
                }
            }
        }

        let seq_max = snap.items.len() as u64;
        let uid_max = snap.items.last().map(|i| i.imap_uid).unwrap_or(0);
        let mut hits: Vec<u64> = Vec::new();
        for (idx, item) in snap.items.iter().enumerate() {
            let eff_item = full_map
                .get(&item.imap_uid)
                .map(|a| a.as_ref())
                .unwrap_or(item);
            let ctx = SearchCtx {
                seq: (idx + 1) as u64,
                uid: item.imap_uid,
                item: eff_item,
                store: &store,
                seq_max,
                uid_max,
            };
            if keys.iter().all(|k| eval_search(k, &ctx)) {
                hits.push(if uid_mode {
                    item.imap_uid
                } else {
                    (idx + 1) as u64
                });
            }
        }

        if hits.is_empty() {
            self.send("* SEARCH\r\n").await?;
        } else {
            let list = hits
                .iter()
                .map(|h| h.to_string())
                .collect::<Vec<_>>()
                .join(" ");
            self.send(&format!("* SEARCH {}\r\n", list)).await?;
        }
        self.ok(
            tag,
            if uid_mode {
                "UID SEARCH completed"
            } else {
                "SEARCH completed"
            },
        )
        .await
    }

    async fn cmd_expunge(
        &mut self,
        tag: &str,
        uid_mode: bool,
        uid_set: Option<&str>,
    ) -> io::Result<()> {
        if self.read_only {
            return self.no(tag, "Mailbox is read-only").await;
        }
        let key = match &self.selected {
            Some(f) => f.key,
            None => return self.bad(tag, "No mailbox selected").await,
        };
        let store = self.st().clone();
        let snap = match store.snapshot(key) {
            Some(s) => s,
            None => return self.ok(tag, "EXPUNGE completed").await,
        };
        let filter: HashSet<u64> = match (uid_mode, uid_set) {
            (true, Some(s)) => {
                let max = self.known.last().copied().unwrap_or(0);
                parse_id_set(s, max)
                    .map(|v| v.into_iter().collect())
                    .unwrap_or_default()
            }
            _ => self.known.iter().copied().collect(),
        };

        let targets: Vec<(u64, u64)> = snap
            .items
            .iter()
            .filter(|i| store.is_deleted(i.email_id) && filter.contains(&i.imap_uid))
            .map(|i| (i.email_id, i.imap_uid))
            .collect();
        if targets.is_empty() {
            return self.ok(tag, "EXPUNGE completed").await;
        }

        let api_ids: Vec<u64> = targets.iter().map(|(eid, _)| *eid).collect();
        let in_trash = self.selected.as_ref().map(|f| f.key.trash).unwrap_or(false);

        let result = if in_trash {
            store.api.permanent_delete(&api_ids).await
        } else {
            store.api.delete(&api_ids).await
        };

        if let Err(e) = result {
            return self.no(tag, &format!("Delete failed: {}", e)).await;
        }
        store.after_folder_change(key, &api_ids).await;

        let set: HashSet<u64> = targets.into_iter().map(|(_, uid)| uid).collect();
        let mut i = 0;
        while i < self.known.len() {
            let uid = self.known[i];
            if set.contains(&uid) {
                self.send(&format!("* {} EXPUNGE\r\n", i + 1)).await?;
                self.known.remove(i);
                self.known_flags.remove(&uid);
            } else {
                i += 1;
            }
        }
        self.ok(tag, "EXPUNGE completed").await
    }

    async fn cmd_close(&mut self, tag: &str) -> io::Result<()> {
        let key = match &self.selected {
            Some(f) => f.key,
            None => return self.bad(tag, "No mailbox selected").await,
        };
        let store = self.st().clone();
        if !self.read_only {
            if let Some(snap) = store.snapshot(key) {
                let ids: Vec<u64> = snap
                    .items
                    .iter()
                    .filter(|i| store.is_deleted(i.email_id))
                    .map(|i| i.email_id)
                    .collect();
                if !ids.is_empty() {
                    let in_trash = self.selected.as_ref().map(|f| f.key.trash).unwrap_or(false);
                    let res = if in_trash {
                        store.api.permanent_delete(&ids).await
                    } else {
                        store.api.delete(&ids).await
                    };
                    if let Err(e) = res {
                        warn!("CLOSE 删除失败: {}", e);
                    } else {
                        store.after_folder_change(key, &ids).await;
                    }
                }
            }
        }
        self.selected = None;
        self.read_only = false;
        self.known.clear();
        self.known_flags.clear();
        self.ok(tag, "CLOSE completed").await
    }

    async fn cmd_create(&mut self, tag: &str, args: &[Tok]) -> io::Result<()> {
        let raw = args.first().and_then(|t| t.string()).unwrap_or_default();
        let decoded = decode_imap_mailbox(&raw);
        let name = match valid_custom_folder_name(&decoded) {
            Ok(n) => n,
            Err(msg) => return self.no(tag, msg).await,
        };
        let store = self.st().clone();
        match store.api.folder_add(&name).await {
            Ok(_) => {
                if let Err(e) = store.refresh_custom_folders().await {
                    warn!("新建文件夹成功但刷新列表失败: {}", e);
                }
                store.signal();
                self.ok(tag, "CREATE completed").await
            }
            Err(e) => {
                self.no(
                    tag,
                    &format!("Create failed: {}", sanitize_text(&e.to_string())),
                )
                .await
            }
        }
    }

    async fn cmd_delete_mailbox(&mut self, tag: &str, args: &[Tok]) -> io::Result<()> {
        let raw = args.first().and_then(|t| t.string()).unwrap_or_default();
        let name = decode_imap_mailbox(&raw);
        let store = self.st().clone();
        let _ = store.refresh_custom_folders().await;
        let folder = match store.find_folder(&self.mode, &name) {
            Some(f) => f,
            None => return self.no(tag, "Mailbox does not exist").await,
        };
        let folder_id = match folder.key.folder_id {
            Some(id) if !folder.key.trash && !folder.key.starred => id,
            _ => return self.no(tag, "Built-in mailbox cannot be deleted").await,
        };
        if self.selected.as_ref().and_then(|f| f.key.folder_id) == Some(folder_id) {
            return self
                .no(tag, "Selected mailbox must be closed before DELETE")
                .await;
        }
        match store.api.folder_delete(folder_id).await {
            Ok(()) => {
                let _ = store.refresh_custom_folders().await;
                store.clear_snapshots();
                // 若当前打开了别的邮箱，邮件可能刚因删除文件夹回到默认邮箱，立即重同步视图。
                if let Some(key) = self.selected.as_ref().map(|f| f.key) {
                    let _ = store.ensure_snapshot(key).await;
                    self.sync_view().await?;
                }
                store.signal();
                self.ok(tag, "DELETE completed").await
            }
            Err(e) => {
                self.no(
                    tag,
                    &format!("Delete failed: {}", sanitize_text(&e.to_string())),
                )
                .await
            }
        }
    }

    async fn cmd_rename(&mut self, tag: &str, args: &[Tok]) -> io::Result<()> {
        let old_raw = args.first().and_then(|t| t.string()).unwrap_or_default();
        let new_raw = args.get(1).and_then(|t| t.string()).unwrap_or_default();
        let old_name = decode_imap_mailbox(&old_raw);
        let new_decoded = decode_imap_mailbox(&new_raw);
        let new_name = match valid_custom_folder_name(&new_decoded) {
            Ok(n) => n,
            Err(msg) => return self.no(tag, msg).await,
        };
        let store = self.st().clone();
        let _ = store.refresh_custom_folders().await;
        let folder = match store.find_folder(&self.mode, &old_name) {
            Some(f) => f,
            None => return self.no(tag, "Source mailbox does not exist").await,
        };
        let folder_id = match folder.key.folder_id {
            Some(id) if !folder.key.trash && !folder.key.starred => id,
            _ => return self.no(tag, "Built-in mailbox cannot be renamed").await,
        };
        if store
            .custom_folders()
            .iter()
            .any(|cf| cf.folder_id != folder_id && cf.name.eq_ignore_ascii_case(&new_name))
        {
            return self.no(tag, "Folder name already exists").await;
        }
        match store.api.folder_update(folder_id, &new_name).await {
            Ok(()) => {
                if let Err(e) = store.refresh_custom_folders().await {
                    warn!("重命名成功但刷新文件夹列表失败: {}", e);
                }
                if self.selected.as_ref().and_then(|f| f.key.folder_id) == Some(folder_id) {
                    self.selected = store
                        .folders(&self.mode)
                        .into_iter()
                        .find(|f| f.key.folder_id == Some(folder_id));
                }
                store.signal();
                self.ok(tag, "RENAME completed").await
            }
            Err(e) => {
                self.no(
                    tag,
                    &format!("Rename failed: {}", sanitize_text(&e.to_string())),
                )
                .await
            }
        }
    }

    async fn cmd_copy_move(
        &mut self,
        tag: &str,
        uid_mode: bool,
        args: &[Tok],
        is_move: bool,
    ) -> io::Result<()> {
        let set = match args.first().and_then(|t| t.string()) {
            Some(s) => s,
            None => return self.bad(tag, "Missing sequence set").await,
        };
        let dest_raw = match args.get(1).and_then(|t| t.string()) {
            Some(s) => s,
            None => return self.bad(tag, "Missing destination mailbox").await,
        };
        let source = match self.selected.clone() {
            Some(f) => f,
            None => return self.bad(tag, "No mailbox selected").await,
        };
        if is_move && self.read_only {
            return self.no(tag, "Mailbox opened read-only").await;
        }

        let store = self.st().clone();
        if let Err(e) = store.refresh_custom_folders().await {
            debug!("MOVE 前刷新自定义文件夹失败: {}", e);
        }
        let dest_name = decode_imap_mailbox(&dest_raw);
        let dest = match store.find_folder(&self.mode, &dest_name) {
            Some(f) => f,
            None => return self.no(tag, "Destination mailbox does not exist").await,
        };

        let entries = match self.resolve_set(&set, uid_mode) {
            Some(e) => e,
            None => return self.bad(tag, "Invalid sequence set").await,
        };

        // cloud-mail 没有复制接口；绝不能像旧逻辑那样在 COPY 时修改或删除源邮件。
        if !is_move {
            return self
                .no(
                    tag,
                    "[UNSUPPORTED] COPY is not supported by cloud-mail; use MOVE",
                )
                .await;
        }
        if dest.key.starred || source.key.starred {
            return self
                .no(
                    tag,
                    "[UNSUPPORTED] Starred is a virtual view; use STORE +/-FLAGS \\Flagged to star or unstar",
                )
                .await;
        }
        if entries.is_empty() || source.key == dest.key {
            return self.ok(tag, "MOVE completed").await;
        }

        let src_snap = match store.snapshot(source.key) {
            Some(s) => s,
            None => return self.no(tag, "Source mailbox snapshot is unavailable").await,
        };
        let mut by_uid: HashMap<u64, u64> = HashMap::with_capacity(src_snap.items.len());
        for it in &src_snap.items {
            by_uid.insert(it.imap_uid, it.email_id);
        }
        // (源文件夹 IMAP UID, 上游 email_id) 按源 IMAP UID 升序。
        let requested: Vec<(u64, u64)> = entries
            .into_iter()
            .filter_map(|(_, uid)| by_uid.get(&uid).map(|eid| (uid, *eid)))
            .collect();
        if requested.is_empty() {
            return self.ok(tag, "MOVE completed").await;
        }
        let email_ids: Vec<u64> = requested.iter().map(|(_, eid)| *eid).collect();

        // 返回 (离开源文件夹的 email_id, 是否全部到达目的地)。发件/收件类型与账号由上游保留。
        let outcome: Result<(Vec<u64>, bool), crate::api::ApiError> = async {
            if dest.key.trash {
                store.api.delete(&email_ids).await?;
                Ok((email_ids.clone(), true))
            } else if source.key.trash {
                // 恢复回到原 isDel=0 位置，再按目标规范化一次（避免原自定义文件夹拦截恢复目标）。
                store.api.restore(&email_ids).await?;
                let target_folder_id = dest.key.folder_id.unwrap_or(0);
                let moved = store.api.move_emails(&email_ids, target_folder_id).await?;
                let all_ok = moved.len() == email_ids.len();
                Ok((email_ids.clone(), all_ok))
            } else if let Some(fid) = dest.key.folder_id {
                let moved = store.api.move_emails(&email_ids, fid).await?;
                let all_ok = moved.len() == email_ids.len();
                Ok((moved, all_ok))
            } else {
                if source.key.folder_id.is_none() {
                    return Err(crate::api::ApiError::new(
                        400,
                        "Default mailbox to default mailbox MOVE is unsupported (message type/account is immutable)",
                    ));
                }
                let moved = store.api.move_emails(&email_ids, 0).await?;
                let all_ok = moved.len() == email_ids.len();
                Ok((moved, all_ok))
            }
        }
        .await;

        match outcome {
            Ok((removed_from_source, all_ok)) => {
                store
                    .after_folder_change(source.key, &removed_from_source)
                    .await;
                self.sync_view().await?;

                // 为支持 UIDPLUS 的客户端生成 RFC 4315 COPYUID：位置一一对应源/目标 IMAP UID。
                let removed_set: HashSet<u64> = removed_from_source.iter().copied().collect();
                let mut dest_snap = store.snapshot(dest.key);
                let need_more = |snap: &Option<Arc<crate::store::Snapshot>>| match snap {
                    Some(s) => {
                        let have: HashSet<u64> = s.items.iter().map(|i| i.email_id).collect();
                        removed_set.iter().any(|id| !have.contains(id))
                    }
                    None => !removed_set.is_empty(),
                };
                if need_more(&dest_snap) {
                    let _ = store.refresh_mailbox(dest.key, false).await;
                    dest_snap = store.snapshot(dest.key);
                }
                let mut dst_by_email: HashMap<u64, u64> = HashMap::new();
                if let Some(s) = dest_snap {
                    for it in &s.items {
                        dst_by_email.insert(it.email_id, it.imap_uid);
                    }
                }
                let mut pairs: Vec<(u64, u64)> = requested
                    .iter()
                    .filter(|(_, eid)| removed_set.contains(eid))
                    .filter_map(|(src_uid, eid)| dst_by_email.get(eid).map(|d| (*src_uid, *d)))
                    .collect();
                pairs.sort_by_key(|(src, _)| *src);

                if all_ok && !pairs.is_empty() {
                    let src_list = pairs
                        .iter()
                        .map(|(s, _)| s.to_string())
                        .collect::<Vec<_>>()
                        .join(",");
                    let dst_list = pairs
                        .iter()
                        .map(|(_, d)| d.to_string())
                        .collect::<Vec<_>>()
                        .join(",");
                    return self
                        .send(&format!(
                            "{} OK [COPYUID {} {} {}] MOVE completed\r\n",
                            tag,
                            store.uid_validity(),
                            src_list,
                            dst_list
                        ))
                        .await;
                }
                self.ok(tag, "MOVE completed").await
            }
            Err(e) => {
                // 恢复成功后第二次移动若失败，源文件夹快照也可能变化，强制从服务端对齐。
                let _ = store.refresh_mailbox(source.key, true).await;
                self.sync_view().await?;
                self.no(
                    tag,
                    &format!("Move failed: {}", sanitize_text(&e.to_string())),
                )
                .await
            }
        }
    }

    async fn cmd_idle(&mut self, tag: &str) -> io::Result<bool> {
        self.send("+ idling\r\n").await?;
        let mut rx = self.st().subscribe();
        self.sync_view().await?;

        loop {
            tokio::select! {
                r = rx.changed() => {
                    if r.is_err() { break; }
                    self.sync_view().await?;
                }
                line = self.conn.read_line() => {
                    match line? {
                        None => return Ok(true),
                        Some(l) => {
                            let s = String::from_utf8_lossy(&l).trim().to_ascii_uppercase();
                            if s == "DONE" { break; }
                            if s.is_empty() { continue; }
                            self.send("* BAD Expected DONE\r\n").await?;
                        }
                    }
                }
                _ = tokio::time::sleep(Duration::from_secs(25 * 60)) => {
                    self.send("* OK Still here\r\n").await?;
                }
            }
        }
        self.ok(tag, "IDLE terminated").await?;
        Ok(false)
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Section {
    Full,
    Header,
    Text,
    HeaderFields(Vec<String>),
    HeaderFieldsNot(Vec<String>),
    Part { path: Vec<usize>, sub: PartSub },
    Other,
}

#[derive(Debug, Clone, PartialEq)]
enum PartSub {
    Data,
    Mime,
    Text,
    Header,
    HeaderFields(Vec<String>),
    HeaderFieldsNot(Vec<String>),
}

impl PartSub {
    fn suffix(&self) -> String {
        match self {
            PartSub::Data => String::new(),
            PartSub::Mime => ".MIME".to_string(),
            PartSub::Text => ".TEXT".to_string(),
            PartSub::Header => ".HEADER".to_string(),
            PartSub::HeaderFields(n) => format!(".HEADER.FIELDS ({})", n.join(" ")),
            PartSub::HeaderFieldsNot(n) => format!(".HEADER.FIELDS.NOT ({})", n.join(" ")),
        }
    }

    fn header_only(&self) -> bool {
        matches!(
            self,
            PartSub::Mime
                | PartSub::Header
                | PartSub::HeaderFields(_)
                | PartSub::HeaderFieldsNot(_)
        )
    }
}

impl Section {
    fn name(&self) -> String {
        match self {
            Section::Full | Section::Other => String::new(),
            Section::Header => "HEADER".to_string(),
            Section::Text => "TEXT".to_string(),
            Section::HeaderFields(n) => format!("HEADER.FIELDS ({})", n.join(" ")),
            Section::HeaderFieldsNot(n) => format!("HEADER.FIELDS.NOT ({})", n.join(" ")),
            Section::Part { path, sub } => {
                let p = path
                    .iter()
                    .map(|n| n.to_string())
                    .collect::<Vec<_>>()
                    .join(".");
                format!("{}{}", p, sub.suffix())
            }
        }
    }

    fn is_header_only(&self) -> bool {
        match self {
            Section::Header | Section::HeaderFields(_) | Section::HeaderFieldsNot(_) => true,
            Section::Part { sub, .. } => sub.header_only(),
            _ => false,
        }
    }
}

#[derive(Debug, Clone)]
enum FetchItem {
    Flags,
    Uid,
    InternalDate,
    Rfc822Size,
    Envelope,
    BodyStructure,
    Body {
        peek: bool,
        section: Section,
        partial: Option<(usize, Option<usize>)>,
    },
    Rfc822,
    Rfc822Header,
    Rfc822Text,
}

fn parse_fetch_items(tok: Option<&Tok>) -> Option<Vec<FetchItem>> {
    let tok = tok?;
    match tok {
        Tok::List(list) => {
            let mut out = Vec::new();
            for t in list {
                let a = t.atom()?;
                out.extend(parse_fetch_atom(a)?);
            }
            Some(out)
        }
        Tok::Atom(a) => parse_fetch_atom(a),
        Tok::Str(_) => None,
    }
}

fn parse_fetch_atom(a: &str) -> Option<Vec<FetchItem>> {
    let up = a.to_ascii_uppercase();
    let simple = |it: FetchItem| Some(vec![it]);
    match up.as_str() {
        "FLAGS" => simple(FetchItem::Flags),
        "UID" => simple(FetchItem::Uid),
        "INTERNALDATE" => simple(FetchItem::InternalDate),
        "RFC822.SIZE" => simple(FetchItem::Rfc822Size),
        "ENVELOPE" => simple(FetchItem::Envelope),
        "BODYSTRUCTURE" => simple(FetchItem::BodyStructure),
        "RFC822" => simple(FetchItem::Rfc822),
        "RFC822.HEADER" => simple(FetchItem::Rfc822Header),
        "RFC822.TEXT" => simple(FetchItem::Rfc822Text),
        "BODY" => simple(FetchItem::Body {
            peek: false,
            section: Section::Full,
            partial: None,
        }),
        "BODY.PEEK" => simple(FetchItem::Body {
            peek: true,
            section: Section::Full,
            partial: None,
        }),
        "ALL" => Some(vec![
            FetchItem::Flags,
            FetchItem::InternalDate,
            FetchItem::Rfc822Size,
            FetchItem::Envelope,
        ]),
        "FAST" => Some(vec![
            FetchItem::Flags,
            FetchItem::InternalDate,
            FetchItem::Rfc822Size,
        ]),
        "FULL" => Some(vec![
            FetchItem::Flags,
            FetchItem::InternalDate,
            FetchItem::Rfc822Size,
            FetchItem::Envelope,
            FetchItem::BodyStructure,
        ]),
        _ => {
            let (peek, rest) = if let Some(r) = up.strip_prefix("BODY.PEEK[") {
                (true, r)
            } else if let Some(r) = up.strip_prefix("BODY[") {
                (false, r)
            } else {
                return None;
            };
            let end = rest.rfind(']')?;
            let inner = &rest[..end];
            let tail = &rest[end + 1..];
            let section = parse_section(inner);
            let partial = if tail.starts_with('<') && tail.ends_with('>') {
                let t = &tail[1..tail.len() - 1];
                match t.split_once('.') {
                    Some((off, cnt)) => {
                        let off: usize = off.parse().ok()?;
                        let cnt: Option<usize> = if cnt.is_empty() {
                            None
                        } else {
                            Some(cnt.parse().ok()?)
                        };
                        Some((off, cnt))
                    }
                    None => Some((t.parse().ok()?, None)),
                }
            } else {
                None
            };
            Some(vec![FetchItem::Body {
                peek,
                section,
                partial,
            }])
        }
    }
}

fn parse_section(inner: &str) -> Section {
    let t = inner.trim();
    if t.is_empty() {
        return Section::Full;
    }
    if t.eq_ignore_ascii_case("HEADER") {
        return Section::Header;
    }
    if t.eq_ignore_ascii_case("TEXT") {
        return Section::Text;
    }
    if let Some(rest) = strip_prefix_nocase(t, "HEADER.FIELDS.NOT") {
        return Section::HeaderFieldsNot(parse_field_list(rest));
    }
    if let Some(rest) = strip_prefix_nocase(t, "HEADER.FIELDS") {
        return Section::HeaderFields(parse_field_list(rest));
    }
    let mut path: Vec<usize> = Vec::new();
    let mut rest = t;
    loop {
        let end = rest.find('.').unwrap_or(rest.len());
        let head = &rest[..end];
        match head.parse::<usize>() {
            Ok(n) if n > 0 => {
                path.push(n);
                if end == rest.len() {
                    return Section::Part {
                        path,
                        sub: PartSub::Data,
                    };
                }
                rest = &rest[end + 1..];
            }
            _ => break,
        }
    }
    if path.is_empty() {
        return Section::Other;
    }
    let sub = if rest.eq_ignore_ascii_case("MIME") {
        PartSub::Mime
    } else if rest.eq_ignore_ascii_case("TEXT") {
        PartSub::Text
    } else if rest.eq_ignore_ascii_case("HEADER") {
        PartSub::Header
    } else if let Some(r) = strip_prefix_nocase(rest, "HEADER.FIELDS.NOT") {
        PartSub::HeaderFieldsNot(parse_field_list(r))
    } else if let Some(r) = strip_prefix_nocase(rest, "HEADER.FIELDS") {
        PartSub::HeaderFields(parse_field_list(r))
    } else {
        return Section::Other;
    };
    Section::Part { path, sub }
}

fn strip_prefix_nocase<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn parse_field_list(s: &str) -> Vec<String> {
    let s = s.trim();
    let s = s.strip_prefix('(').unwrap_or(s);
    let s = s.strip_suffix(')').unwrap_or(s);
    s.split_whitespace().map(|x| x.to_string()).collect()
}

fn section_data<'a>(rendered: &'a mime::Rendered, section: &Section) -> Cow<'a, [u8]> {
    match section {
        Section::Full => Cow::Borrowed(rendered.raw.as_slice()),
        Section::Header => Cow::Borrowed(rendered.header()),
        Section::Text => Cow::Borrowed(rendered.text()),
        Section::HeaderFields(n) => Cow::Owned(mime::filter_headers(rendered.header(), n, false)),
        Section::HeaderFieldsNot(n) => Cow::Owned(mime::filter_headers(rendered.header(), n, true)),
        Section::Part { path, sub } => match rendered.part(path) {
            None => Cow::Owned(Vec::new()),
            Some((hdr, body)) => match sub {
                PartSub::Data | PartSub::Text => Cow::Borrowed(body),
                PartSub::Mime | PartSub::Header => Cow::Borrowed(hdr),
                PartSub::HeaderFields(n) => Cow::Owned(mime::filter_headers(hdr, n, false)),
                PartSub::HeaderFieldsNot(n) => Cow::Owned(mime::filter_headers(hdr, n, true)),
            },
        },
        Section::Other => Cow::Owned(Vec::new()),
    }
}

fn push_atom(out: &mut Vec<u8>, first: &mut bool, s: &str) {
    if !*first {
        out.extend_from_slice(b" ");
    }
    *first = false;
    out.extend_from_slice(s.as_bytes());
}

fn push_literal(out: &mut Vec<u8>, first: &mut bool, key: &str, data: &[u8]) {
    if !*first {
        out.extend_from_slice(b" ");
    }
    *first = false;
    out.extend_from_slice(key.as_bytes());
    out.extend_from_slice(format!(" {{{}}}\r\n", data.len()).as_bytes());
    out.extend_from_slice(data);
}

fn has_flag(flags: &[String], f: &str) -> bool {
    flags.iter().any(|x| x.eq_ignore_ascii_case(f))
}

enum SearchKey {
    All,
    Seen(bool),
    Flagged(bool),
    Answered(bool),
    Deleted(bool),
    Draft(bool),
    Recent,
    New,
    Old,
    Header(String, String),
    Body(String),
    Text(String),
    RawHeader(String, String),
    Larger(u64),
    Smaller(u64),
    Before(chrono::NaiveDate),
    On(chrono::NaiveDate),
    Since(chrono::NaiveDate),
    Seq(String),
    Uid(String),
    Not(Box<SearchKey>),
    Or(Box<SearchKey>, Box<SearchKey>),
    And(Vec<SearchKey>),
}

struct SearchParser<'a> {
    toks: &'a [Tok],
    pos: usize,
}

impl<'a> SearchParser<'a> {
    fn next_string(&mut self) -> Option<String> {
        let t = self.toks.get(self.pos)?;
        let s = t.string()?;
        self.pos += 1;
        Some(s)
    }

    fn parse_key(&mut self) -> Option<SearchKey> {
        let tok = self.toks.get(self.pos)?;
        match tok {
            Tok::List(items) => {
                self.pos += 1;
                let mut inner = SearchParser {
                    toks: items,
                    pos: 0,
                };
                let mut keys = Vec::new();
                while inner.pos < inner.toks.len() {
                    keys.push(inner.parse_key()?);
                }
                if keys.len() == 1 {
                    Some(keys.remove(0))
                } else {
                    Some(SearchKey::And(keys))
                }
            }
            Tok::Atom(a) => {
                let up = a.to_ascii_uppercase();
                self.pos += 1;
                let key = match up.as_str() {
                    "ALL" => SearchKey::All,
                    "SEEN" => SearchKey::Seen(true),
                    "UNSEEN" => SearchKey::Seen(false),
                    "FLAGGED" => SearchKey::Flagged(true),
                    "UNFLAGGED" => SearchKey::Flagged(false),
                    "ANSWERED" => SearchKey::Answered(true),
                    "UNANSWERED" => SearchKey::Answered(false),
                    "DELETED" => SearchKey::Deleted(true),
                    "UNDELETED" => SearchKey::Deleted(false),
                    "DRAFT" => SearchKey::Draft(true),
                    "UNDRAFT" => SearchKey::Draft(false),
                    "RECENT" => SearchKey::Recent,
                    "NEW" => SearchKey::New,
                    "OLD" => SearchKey::Old,
                    "FROM" | "TO" | "CC" | "BCC" | "SUBJECT" => {
                        let v = self.next_string()?;
                        SearchKey::Header(up.clone(), v)
                    }
                    "BODY" => SearchKey::Body(self.next_string()?),
                    "TEXT" => SearchKey::Text(self.next_string()?),
                    "HEADER" => {
                        let name = self.next_string()?;
                        let v = self.next_string()?;
                        SearchKey::RawHeader(name, v)
                    }
                    "LARGER" => SearchKey::Larger(self.next_string()?.parse().ok()?),
                    "SMALLER" => SearchKey::Smaller(self.next_string()?.parse().ok()?),
                    "BEFORE" | "ON" | "SINCE" | "SENTBEFORE" | "SENTON" | "SENTSINCE" => {
                        let d = parse_imap_date(&self.next_string()?)?;
                        match up.as_str() {
                            "BEFORE" | "SENTBEFORE" => SearchKey::Before(d),
                            "ON" | "SENTON" => SearchKey::On(d),
                            _ => SearchKey::Since(d),
                        }
                    }
                    "UID" => SearchKey::Uid(self.next_string()?),
                    "NOT" => SearchKey::Not(Box::new(self.parse_key()?)),
                    "OR" => {
                        let a = self.parse_key()?;
                        let b = self.parse_key()?;
                        SearchKey::Or(Box::new(a), Box::new(b))
                    }
                    _ => SearchKey::Seq(a.clone()),
                };
                Some(key)
            }
            Tok::Str(s) => {
                let key = SearchKey::Seq(s.clone());
                self.pos += 1;
                Some(key)
            }
        }
    }
}

struct SearchCtx<'a> {
    seq: u64,
    uid: u64,
    item: &'a EmailItem,
    store: &'a Store,
    seq_max: u64,
    uid_max: u64,
}

fn search_needs_full(k: &SearchKey) -> bool {
    match k {
        SearchKey::Header(..)
        | SearchKey::RawHeader(..)
        | SearchKey::Body(..)
        | SearchKey::Text(..) => true,
        SearchKey::Not(inner) => search_needs_full(inner),
        SearchKey::Or(a, b) => search_needs_full(a) || search_needs_full(b),
        SearchKey::And(list) => list.iter().any(search_needs_full),
        _ => false,
    }
}

fn eval_search(k: &SearchKey, c: &SearchCtx) -> bool {
    match k {
        SearchKey::All => true,
        SearchKey::Seen(v) => {
            let f = c.store.flags_for(c.item);
            has_flag(&f, "\\Seen") == *v
        }
        SearchKey::Flagged(v) => has_flag(&c.store.flags_for(c.item), "\\Flagged") == *v,
        SearchKey::Answered(v) => has_flag(&c.store.flags_for(c.item), "\\Answered") == *v,
        SearchKey::Deleted(v) => c.store.is_deleted(c.item.email_id) == *v,
        SearchKey::Draft(v) => !*v,
        SearchKey::Recent => false,
        SearchKey::New => false,
        SearchKey::Old => true,
        SearchKey::Header(name, value) => header_text(c.item, name, &c.store.cfg.bridge_domain)
            .to_ascii_lowercase()
            .contains(&value.to_ascii_lowercase()),
        SearchKey::RawHeader(name, value) => header_text(c.item, name, &c.store.cfg.bridge_domain)
            .to_ascii_lowercase()
            .contains(&value.to_ascii_lowercase()),
        SearchKey::Body(v) => {
            let hay = format!(
                "{}\n{}\n{}\n{}",
                c.item.text, c.item.content, c.item.summary, c.item.list_text
            )
            .to_ascii_lowercase();
            hay.contains(&v.to_ascii_lowercase())
        }
        SearchKey::Text(v) => {
            let hay = format!(
                "{}\n{}\n{}\n{}\n{}\n{}",
                c.item.subject,
                c.item.text,
                c.item.content,
                c.item.summary,
                c.item.list_text,
                header_text(c.item, "FROM", &c.store.cfg.bridge_domain)
            )
            .to_ascii_lowercase();
            hay.contains(&v.to_ascii_lowercase())
        }
        SearchKey::Larger(n) => c.item.approx_size() > *n,
        SearchKey::Smaller(n) => c.item.approx_size() < *n,
        SearchKey::Before(d) => c
            .item
            .date()
            .map(|dt| dt.date_naive() < *d)
            .unwrap_or(false),
        SearchKey::On(d) => c
            .item
            .date()
            .map(|dt| dt.date_naive() == *d)
            .unwrap_or(false),
        SearchKey::Since(d) => c
            .item
            .date()
            .map(|dt| dt.date_naive() >= *d)
            .unwrap_or(false),
        SearchKey::Seq(set) => parse_id_set(set, c.seq_max)
            .map(|v| v.contains(&c.seq))
            .unwrap_or(false),
        SearchKey::Uid(set) => parse_id_set(set, c.uid_max)
            .map(|v| v.contains(&c.uid))
            .unwrap_or(false),
        SearchKey::Not(inner) => !eval_search(inner, c),
        SearchKey::Or(a, b) => eval_search(a, c) || eval_search(b, c),
        SearchKey::And(list) => list.iter().all(|x| eval_search(x, c)),
    }
}

fn header_text(item: &EmailItem, name: &str, bridge_domain: &str) -> String {
    let n = name.to_ascii_uppercase();
    let join = |v: Vec<crate::model::Addr>| {
        v.into_iter()
            .map(|a| format!("{} {}", a.name, a.address))
            .collect::<Vec<_>>()
            .join(", ")
    };
    match n.as_str() {
        "FROM" | "SENDER" => join(item.from_addrs()),
        "TO" => join(item.to_addrs()),
        "CC" => join(item.cc_addrs()),
        "BCC" => join(item.bcc_addrs()),
        "SUBJECT" => item.subject.clone(),
        "MESSAGE-ID" => item.message_id_header(bridge_domain),
        "IN-REPLY-TO" => item.in_reply_to.clone(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenize_basic() {
        let t = tokenize(b"a1 SELECT \"INBOX\"").unwrap();
        assert_eq!(t.len(), 3);
        assert_eq!(t[0].atom(), Some("a1"));
        assert_eq!(t[2].string().as_deref(), Some("INBOX"));
    }

    #[test]
    fn tokenize_fetch_items_with_brackets() {
        let t = tokenize(b"a2 FETCH 1:* (FLAGS BODY.PEEK[HEADER.FIELDS (FROM SUBJECT)]<0.1000>)")
            .unwrap();
        let list = match &t[3] {
            Tok::List(l) => l,
            _ => panic!("expected list"),
        };
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].atom(), Some("FLAGS"));
        assert_eq!(
            list[1].atom(),
            Some("BODY.PEEK[HEADER.FIELDS (FROM SUBJECT)]<0.1000>")
        );
    }

    #[test]
    fn parse_fetch_body_partial() {
        let items = parse_fetch_atom("BODY.PEEK[HEADER.FIELDS (FROM SUBJECT)]<0.1000>").unwrap();
        assert_eq!(items.len(), 1);
        match &items[0] {
            FetchItem::Body {
                peek,
                section,
                partial,
            } => {
                assert!(*peek);
                assert_eq!(
                    section,
                    &Section::HeaderFields(vec!["FROM".into(), "SUBJECT".into()])
                );
                assert_eq!(*partial, Some((0, Some(1000))));
            }
            _ => panic!("expected body"),
        }
    }

    #[test]
    fn parse_fetch_numbered_sections() {
        let cases = [
            ("BODY[1]", vec![1usize], PartSub::Data, "1"),
            ("BODY[1.1]", vec![1, 1], PartSub::Data, "1.1"),
            ("BODY[1.2]", vec![1, 2], PartSub::Data, "1.2"),
            ("BODY.PEEK[2.MIME]", vec![2], PartSub::Mime, "2.MIME"),
            ("BODY[1.TEXT]", vec![1], PartSub::Text, "1.TEXT"),
        ];
        for (atom, path, sub, name) in cases {
            let items = parse_fetch_atom(atom).unwrap();
            match &items[0] {
                FetchItem::Body { section, .. } => {
                    assert_eq!(
                        section,
                        &Section::Part {
                            path: path.clone(),
                            sub: sub.clone()
                        },
                        "{atom}"
                    );
                    assert_eq!(section.name(), name, "{atom}");
                }
                _ => panic!("expected body for {atom}"),
            }
        }
    }

    #[test]
    fn parse_fetch_macros_and_attachments() {
        let items = parse_fetch_atom("FULL").unwrap();
        assert!(items.iter().any(|i| matches!(i, FetchItem::BodyStructure)));

        let items = parse_fetch_atom("BODY[TEXT]").unwrap();
        match &items[0] {
            FetchItem::Body { peek, section, .. } => {
                assert!(!*peek);
                assert_eq!(section, &Section::Text);
            }
            _ => panic!("expected body"),
        }
    }

    #[test]
    fn search_parse_simple() {
        let toks = tokenize(b"UNSEEN FROM \"a@b.com\" NOT DELETED").unwrap();
        let mut p = SearchParser {
            toks: &toks,
            pos: 0,
        };
        let mut keys = Vec::new();
        while p.pos < p.toks.len() {
            keys.push(p.parse_key().unwrap());
        }
        assert_eq!(keys.len(), 3);
        assert!(matches!(keys[0], SearchKey::Seen(false)));
        match &keys[1] {
            SearchKey::Header(name, v) => {
                assert_eq!(name, "FROM");
                assert_eq!(v, "a@b.com");
            }
            _ => panic!("expected header"),
        }
    }
}
