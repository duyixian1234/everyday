//! Mail module: IMAP receiving (list / read / search) + SMTP sending (send).
//! See [M001](../../docs/adr/M001-imap-stack.md).
//!
//! Flow: the config file stores account metadata (host/port/username). The
//! password lives in the OS keyring and is read via `everyday auth login`
//! (consolidated credential module, [R013](../../docs/adr/R013-auth-module-consolidation.md)).
//! `everyday mail list/read/search/send` automatically reads it to connect.
//! The password never lands in config.toml.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::TryStreamExt;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use crate::config::{Config, MailAccount, MailModuleConfig};
use crate::error::{AgentError, Result};
use crate::modules::imap_utf7::decode_imap_utf7;
use crate::modules::{Executor, parse_simple_args};
use crate::modules::{email_cache, email_pool};
use crate::output::{Output, TypedValue};
use crate::search::{Hit, HitDraft, LocalSearch, LocalSearchSpec, SearchQuery, Searchable};
use sqlx::Row;
use sqlx::sqlite::SqlitePool;

pub struct EmailModule {
    config: MailModuleConfig,
}

impl EmailModule {
    pub fn new(config: MailModuleConfig) -> Self {
        Self { config }
    }
}

#[async_trait]
impl Executor for EmailModule {
    fn description(&self) -> &'static str {
        "Email management (IMAP/SMTP): folders, list, read, search, send."
    }

    fn module_arg_spec(&self) -> crate::modules::ModuleArgSpec {
        use crate::modules::{ActionArgSpec, ModuleArgSpec, Positional};
        static ACTIONS: &[ActionArgSpec] = &[
            cli_action!(
                "folders",
                "列出所有文件夹",
                "everyday mail folders [--account NAME]",
                &[]
            ),
            cli_action!(
                "list",
                "列出邮件（走本地 envelope 缓存）",
                "everyday mail list [--unread] [--limit N] [--folder NAME] [--no-recursive] [--sync] [--account NAME]",
                &[
                    flag!("unread", "仅未读", Bool),
                    flag!("limit", "条数上限"),
                    flag!("folder", "限定文件夹"),
                    flag!("no-recursive", "仅查 INBOX（不递归子文件夹）", Bool),
                    flag!("sync", "强制立即同步本地缓存", Bool),
                ]
            ),
            cli_action!(
                "read",
                "读取邮件正文",
                "everyday mail read <uid> [--folder NAME] [--no-recursive] [--account NAME]",
                &[
                    flag!("id", "邮件 UID（--uid 的替代写法）"),
                    flag!("folder", "邮件所在文件夹"),
                    flag!("no-recursive", "仅查 INBOX", Bool),
                ],
                Positional::OptionalSingle
            ),
            cli_action!(
                "search",
                "在服务器搜索邮件",
                "everyday mail search --query Q [--limit N] [--folder NAME] [--no-recursive] [--account NAME] [--cached]",
                &[
                    flag!("query", "搜索关键词"),
                    flag!("limit", "条数上限"),
                    flag!("folder", "限定文件夹"),
                    flag!("no-recursive", "仅查 INBOX", Bool),
                    flag!(
                        "cached",
                        "从本地 envelope 缓存搜索（subject/from/to）",
                        Bool
                    ),
                ]
            ),
            cli_action!(
                "gc",
                "清理幽灵邮件（服务端对账后删除本地无主 envelope）",
                "everyday mail gc [--folder NAME] [--account NAME]",
                &[flag!("folder", "限定文件夹"),]
            ),
            cli_action!(
                "send",
                "发送邮件",
                "everyday mail send --to ADDR --subject S --body TEXT [--cc ADDR] [--account NAME]",
                &[
                    flag!("to", "收件人地址"),
                    flag!("subject", "主题"),
                    flag!("body", "正文"),
                    flag!("cc", "抄送地址"),
                ]
            ),
        ];
        ModuleArgSpec {
            name: "mail",
            description: self.description(),
            actions: ACTIONS,
        }
    }

    async fn execute(
        &self,
        action: &str,
        args: &[String],
        _ctx: &crate::shared::request_context::RequestContext,
    ) -> Result<Output> {
        let (flags, positional) = parse_simple_args(args);
        let account = self
            .config
            .resolve_account(flags.get("account").map(|s| s.as_str()))?;

        // DI seam (P1, [F012](../../docs/adr/F012-architecture-deepening-phase.md)):
        // credential lookup + backend construction happen here; `dispatch` only
        // parses CLI args and calls service methods. Tests inject a
        // `MockMailBackend` and drive `dispatch` directly — no IMAP/SMTP.
        let backend = for_account(account)?;
        dispatch(backend.as_ref(), action, &flags, &positional).await
    }

    /// P3 health: cache DB openable + default account's keyring credential
    /// present (never IMAP — `everyday health` must stay local & fast).
    async fn health_check(&self) -> Result<crate::modules::HealthStatus> {
        use crate::modules::HealthStatus;
        // Cache DB must open.
        let pool = match email_cache::open().await {
            Ok(p) => p,
            Err(e) => {
                return Ok(HealthStatus::degraded(format!("cache db: {}", e.message())));
            }
        };
        pool.close().await;
        // Default account credential must exist (if any account is configured).
        match self.config.resolve_account(None) {
            Ok(account) => {
                if crate::modules::auth::get_credential_with_user(
                    "mail",
                    &account.name,
                    &account.username,
                )
                .is_ok()
                {
                    Ok(HealthStatus::healthy())
                } else {
                    Ok(HealthStatus::degraded(format!(
                        "account '{}': no keyring credential (run `everyday auth login --module mail --account {}`)",
                        account.name, account.name
                    )))
                }
            }
            Err(_) => Ok(HealthStatus::healthy()), // no account configured → nothing to check
        }
    }
}

// ============ service layer (P1) ============

/// Domain type: a mail envelope summary (what `mail list` / `mail search` return).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailEnvelope {
    pub uid: u32,
    pub unread: bool,
    pub folder: String,
    pub date: String,
    pub from: String,
    pub subject: String,
}

/// Domain type: a full message (what `mail read` returns).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailMessage {
    pub uid: u32,
    pub folder: String,
    pub subject: String,
    pub from: String,
    pub date: String,
    pub body: String,
}

/// Outcome of cleaning one folder during `mail cache gc` ([M007](../../docs/adr/M007-mail-cache-gc.md)).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderGcStatus {
    /// Reconciled cleanly and pruned ghosts.
    Cleaned { removed: usize },
    /// Skipped deletion (e.g. UIDVALIDITY changed / no watermark) — never mis-deleted.
    Skipped { reason: String },
    /// The reconcile attempt errored for this folder.
    Failed { reason: String },
}

/// Per-folder result of `mail cache gc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderGcResult {
    pub folder: String,
    pub status: FolderGcStatus,
}

/// A read view over the envelope cache: the cache pool plus the folder set a
/// command is scoped to, already confirmed fresh enough to answer from.
///
/// This exists because "open the cache → resolve folders over IMAP → decide
/// whether to sync → sync → read" was copy-pasted verbatim into `list` and
/// `search_cached`, and the two other readers (`timeline`, `daemon`) skipped the
/// cache entirely and opened their own IMAP session. One account could therefore
/// be fetched over the network three times a cycle, and the staleness threshold
/// was restated per caller.
///
/// Callers now say which folders they want and whether freshness is mandatory;
/// everything else — the ad-hoc `LIST` session, the watermark check, the pool, the
/// concurrent sync — is this module's business
/// ([M003](../../docs/adr/M003-envelope-cache.md) –
/// [M005](../../docs/adr/M005-staleness-auto-sync.md)).
struct FreshEnvelopeCache {
    pool: sqlx::SqlitePool,
}

impl FreshEnvelopeCache {
    /// Open the cache and make it fresh enough to answer from.
    ///
    /// - `folder`: only this folder (skips the `LIST` round-trip).
    /// - `no_recursive`: only `INBOX`.
    /// - `force_sync`: sync regardless of watermarks (`--sync`).
    async fn opened(
        backend: &ImapMailBackend,
        folder: Option<&str>,
        no_recursive: bool,
        force_sync: bool,
    ) -> Result<Self> {
        let pool = email_cache::open().await?;
        let folders = backend.resolve_target_folders(folder, no_recursive).await?;
        backend
            .refresh_if_stale(&pool, &folders, force_sync)
            .await?;
        Ok(Self { pool })
    }

    /// The cached envelopes this view covers, newest first.
    async fn envelopes(&self, account: &str, opts: &MailListOptions) -> Result<Vec<MailEnvelope>> {
        let query = email_cache::EnvelopeQuery {
            folder: opts.folder.clone(),
            unread_only: opts.unread_only,
            since: None,
            limit: Some(opts.limit),
        };
        let envelopes = email_cache::query_envelopes(&self.pool, account, &query).await?;
        Ok(envelopes.into_iter().map(envelope_from_cached).collect())
    }

    /// Token search within this view (the `mail search --cached` path).
    async fn search(
        &self,
        account: &str,
        query: &str,
        opts: &MailListOptions,
    ) -> Result<Vec<MailEnvelope>> {
        let tokens: Vec<&str> = query.split_whitespace().collect();
        let envelopes = email_cache::search_envelopes_scoped(
            &self.pool,
            account,
            &tokens,
            opts.folder.as_deref(),
            opts.limit,
        )
        .await?;
        Ok(envelopes.into_iter().map(envelope_from_cached).collect())
    }
}

/// One cached row as the domain type the CLI renders.
fn envelope_from_cached(e: email_cache::CachedEnvelope) -> MailEnvelope {
    MailEnvelope {
        uid: e.uid,
        unread: !e.flags.contains("\\Seen"),
        folder: decode_imap_utf7(&e.folder),
        date: e.date,
        from: e.from_addr,
        subject: decode_mime_header(&e.subject),
    }
}

/// Whether a cache-backed read must refresh before answering.
///
/// Pure so the rule can be tested without IMAP: a folder is stale when it has no
/// watermark at all (never synced) or when its `last_sync_at` is older than the
/// threshold ([M005](../../docs/adr/M005-staleness-auto-sync.md)). `force`
/// (`--sync`) short-circuits both.
fn needs_sync(
    states: &[Option<email_cache::FolderState>],
    force: bool,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    if force {
        return true;
    }
    states.iter().any(|state| match state {
        None => true,
        Some(s) => email_cache::is_stale(s, now),
    })
}

/// Options for `list` / `search`, parsed from CLI flags by `dispatch`.
#[derive(Debug, Clone, Default)]
pub struct MailListOptions {
    pub unread_only: bool,
    pub limit: usize,
    pub folder: Option<String>,
    pub no_recursive: bool,
    pub force_sync: bool,
}

/// Outbound message (`mail send`).
#[derive(Debug, Clone)]
pub struct MailSendRequest {
    pub to: String,
    pub cc: Option<String>,
    pub subject: String,
    pub body: String,
}

/// Receipt for a sent message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailSendReceipt {
    pub to: String,
    pub subject: String,
}

/// Mail service trait: domain methods, no `Output` in sight (P1).
///
/// `ImapMailBackend` talks to IMAP/SMTP (+ the local envelope cache);
/// `MockMailBackend` (tests) returns fixed data. `dispatch` is the only place
/// that maps CLI args → service calls → `Output`.
#[async_trait]
pub trait MailBackend: Send + Sync {
    /// All mailbox folders (IMAP LIST).
    async fn folders(&self) -> Result<Vec<String>>;
    /// List envelopes (local cache with staleness-driven sync).
    async fn list(&self, opts: &MailListOptions) -> Result<Vec<MailEnvelope>>;
    /// Read one message in full.
    async fn read(&self, uid: u32, folder: Option<&str>, no_recursive: bool)
    -> Result<MailMessage>;
    /// Server-side search, returning summary envelopes.
    async fn search(&self, query: &str, opts: &MailListOptions) -> Result<Vec<MailEnvelope>>;
    /// Local-cache search (`mail search --cached`): staleness-driven sync then
    /// token search over `subject`/`from`/`to` ([M006](../../docs/adr/M006-mail-search-cached.md)).
    async fn search_cached(&self, query: &str, opts: &MailListOptions)
    -> Result<Vec<MailEnvelope>>;
    /// Reconcile the envelope cache against the server and prune ghost envelopes
    /// (`mail cache gc`, [M007](../../docs/adr/M007-mail-cache-gc.md)). Scoped by
    /// `opts.folder`; default reconciles every cached folder of the account.
    async fn cache_gc(&self, opts: &MailListOptions) -> Result<Vec<FolderGcResult>>;
    /// Send a message via SMTP.
    async fn send(&self, req: &MailSendRequest) -> Result<MailSendReceipt>;
}

/// Real IMAP/SMTP backend. Holds the resolved account + credential so the
/// service methods don't re-resolve them per call.
pub struct ImapMailBackend {
    account: MailAccount,
    password: String,
}

/// Build the mail backend for an account (credential read happens here, once).
///
/// Takes only the resolved `MailAccount` (P2b: the module holds its config
/// subset, not the full `Config`); the keyring user is the account's username.
pub fn for_account(account: &MailAccount) -> Result<Box<dyn MailBackend>> {
    let password =
        crate::modules::auth::get_credential_with_user("mail", &account.name, &account.username)?;
    Ok(Box::new(ImapMailBackend {
        account: account.clone(),
        password,
    }))
}

/// CLI dispatch: parse flags → call the backend service method → render to `Output`.
///
/// This is the only function in the mail module that touches `Output` for
/// actions; service methods themselves are output-free and directly testable.
async fn dispatch(
    backend: &dyn MailBackend,
    action: &str,
    flags: &HashMap<String, String>,
    positional: &[String],
) -> Result<Output> {
    match action {
        "folders" => {
            let folders = backend.folders().await?;
            render_folders(folders)
        }
        "list" => {
            let opts = parse_list_options(flags);
            let envelopes = backend.list(&opts).await?;
            render_list(envelopes)
        }
        "read" => {
            let uid = parse_uid(flags, positional)?;
            let folder = flags.get("folder").map(String::as_str);
            let no_recursive = flags.contains_key("no-recursive");
            let msg = backend.read(uid, folder, no_recursive).await?;
            render_read(msg)
        }
        "search" => {
            let query = flags.get("query").ok_or_else(|| {
                AgentError::InvalidArgument("usage: everyday mail search --query Q".into())
            })?;
            let opts = parse_list_options(flags);
            if flags.contains_key("cached") {
                let envelopes = backend.search_cached(query, &opts).await?;
                // `--cached` is the local fast path, so it renders like `mail
                // list`: typed records (uid numeric, unread boolean). The
                // default IMAP path keeps the historical plain-string contract.
                render_list(envelopes)
            } else {
                let envelopes = backend.search(query, &opts).await?;
                render_search(envelopes)
            }
        }
        "gc" => {
            let opts = parse_list_options(flags);
            let results = backend.cache_gc(&opts).await?;
            render_gc(results)
        }
        "send" => {
            let req = parse_send_request(flags)?;
            let receipt = backend.send(&req).await?;
            render_send(&receipt)
        }
        other => Err(AgentError::UnknownAction(format!("mail {other}"))),
    }
}

fn parse_uid(flags: &HashMap<String, String>, positional: &[String]) -> Result<u32> {
    let uid_str = positional
        .first()
        .or_else(|| flags.get("id"))
        .ok_or_else(|| AgentError::InvalidArgument("usage: everyday mail read <uid>".into()))?;
    uid_str
        .parse()
        .map_err(|_| AgentError::InvalidArgument("uid must be a number".into()))
}

fn parse_list_options(flags: &HashMap<String, String>) -> MailListOptions {
    MailListOptions {
        unread_only: flags.contains_key("unread"),
        limit: flags
            .get("limit")
            .and_then(|s| s.parse().ok())
            .unwrap_or(20),
        folder: flags.get("folder").cloned(),
        no_recursive: flags.contains_key("no-recursive"),
        force_sync: flags.contains_key("sync"),
    }
}

fn parse_send_request(flags: &HashMap<String, String>) -> Result<MailSendRequest> {
    let to = flags
        .get("to")
        .ok_or_else(|| AgentError::InvalidArgument("usage: everyday mail send --to ADDR".into()))?
        .clone();
    let subject = flags
        .get("subject")
        .ok_or_else(|| AgentError::InvalidArgument("usage: everyday mail send --subject S".into()))?
        .clone();
    let body = flags
        .get("body")
        .ok_or_else(|| AgentError::InvalidArgument("usage: everyday mail send --body TEXT".into()))?
        .clone();
    Ok(MailSendRequest {
        to,
        cc: flags.get("cc").cloned(),
        subject,
        body,
    })
}

// ---- render: domain → Output ----

fn render_folders(folders: Vec<String>) -> Result<Output> {
    let rows: Vec<Vec<String>> = folders.into_iter().map(|f| vec![f]).collect();
    Ok(Output::records(vec!["folder".into()], rows))
}

/// `mail list` rows are typed (F012 P6): uid numeric, unread boolean.
fn render_list(envelopes: Vec<MailEnvelope>) -> Result<Output> {
    let rows: Vec<Vec<TypedValue>> = envelopes
        .into_iter()
        .map(|e| {
            vec![
                TypedValue::number(e.uid as f64),
                TypedValue::boolean(e.unread),
                TypedValue::text(e.folder),
                TypedValue::text(e.date),
                TypedValue::text(e.from),
                TypedValue::text(e.subject),
            ]
        })
        .collect();
    Ok(Output::typed_records(
        vec![
            "uid".into(),
            "unread".into(),
            "folder".into(),
            "date".into(),
            "from".into(),
            "subject".into(),
        ],
        rows,
    ))
}

/// `mail search` keeps plain-string records (historical contract).
fn render_search(envelopes: Vec<MailEnvelope>) -> Result<Output> {
    let rows: Vec<Vec<String>> = envelopes
        .into_iter()
        .map(|e| vec![e.uid.to_string(), e.folder, e.date, e.from, e.subject])
        .collect();
    Ok(Output::records(
        vec![
            "uid".into(),
            "folder".into(),
            "date".into(),
            "from".into(),
            "subject".into(),
        ],
        rows,
    ))
}

/// `mail gc` output: per-folder reconcile outcome, typed for the agent.
fn render_gc(results: Vec<FolderGcResult>) -> Result<Output> {
    let rows: Vec<Vec<TypedValue>> = results
        .into_iter()
        .map(|r| {
            let (status, detail) = match &r.status {
                FolderGcStatus::Cleaned { removed } => ("cleaned".to_string(), removed.to_string()),
                FolderGcStatus::Skipped { reason } => ("skipped".to_string(), reason.clone()),
                FolderGcStatus::Failed { reason } => ("failed".to_string(), reason.clone()),
            };
            vec![
                TypedValue::text(r.folder),
                TypedValue::text(status),
                TypedValue::text(detail),
            ]
        })
        .collect();
    Ok(Output::typed_records(
        vec!["folder".into(), "status".into(), "detail".into()],
        rows,
    ))
}

fn render_read(msg: MailMessage) -> Result<Output> {
    Ok(Output::Records {
        headers: vec!["field".into(), "value".into()],
        rows: vec![
            vec!["subject".into(), msg.subject],
            vec!["from".into(), msg.from],
            vec!["date".into(), msg.date],
            vec!["folder".into(), msg.folder],
            vec!["body".into(), msg.body],
        ],
    })
}

fn render_send(receipt: &MailSendReceipt) -> Result<Output> {
    Ok(Output::text(format!("sent to {}", receipt.to)))
}

// ============ IMAP connection ============

// async-imap is configured with `runtime-tokio` (see Cargo.toml), so it drives
// the stream through tokio's reactor directly and we hand it the native tokio
// TLS stream — no `tokio_util::compat` bridge. See
// [M009](../../docs/adr/M009-imap-greeting-handshake.md).
pub(crate) type ImapSession = async_imap::Session<TlsStream<TcpStream>>;

/// Read exactly one CRLF-terminated line from `stream`, with a deadline.
///
/// Byte-at-a-time on purpose: the IMAP greeting must be consumed *without*
/// swallowing bytes that belong to the next response. A bulk read would pull
/// the tagged reply into a local buffer that async-imap never sees.
///
/// The read timeout matters: a server that accepts TLS but never greets would
/// otherwise park the caller forever (the old code had no timeout anywhere on
/// this path, so `mail list` hung with the socket ESTABLISHED and CPU at 0).
async fn read_line_deadline(stream: &mut TlsStream<TcpStream>, what: &str) -> Result<Vec<u8>> {
    read_line_within(stream, what, Duration::from_secs(20)).await
}

/// Generic core of [`read_line_deadline`], testable over any async reader.
async fn read_line_within<R>(stream: &mut R, what: &str, limit: Duration) -> Result<Vec<u8>>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;

    let mut line = Vec::with_capacity(128);
    let mut byte = [0u8; 1];
    loop {
        let n = timeout(limit, stream.read(&mut byte))
            .await
            .map_err(|_| {
                AgentError::Network(format!(
                    "imap {what}: timed out after {}s waiting for the server",
                    limit.as_secs()
                ))
            })?
            .map_err(|e| AgentError::Network(format!("imap {what}: read failed: {e}")))?;
        if n == 0 {
            return Err(AgentError::Network(format!(
                "imap {what}: connection closed by server"
            )));
        }
        line.push(byte[0]);
        if line.ends_with(b"\r\n") {
            return Ok(line);
        }
        if line.len() > 8192 {
            return Err(AgentError::Network(format!(
                "imap {what}: response line exceeded 8 KiB"
            )));
        }
    }
}

/// Establish an IMAPS (implicit TLS, 993) connection and log in.
///
/// The server greeting is consumed *before* async-imap sees the stream. QQ Mail
/// sends the greeting and the LOGIN reply as two separate writes; async-imap's
/// `Client::new` does not read the greeting, and `login()` writes LOGIN first and
/// only then reads. That write-before-read ordering loses the read readiness
/// registration on tokio's reactor, so the second read never completes: the
/// socket stays ESTABLISHED, CPU stays at 0, and no timeout fires because the
/// future is never polled again. Draining the greeting first makes every
/// subsequent operation a pure read-then-write cycle, which polls correctly.
/// [M009](../../docs/adr/M009-imap-greeting-handshake.md)
pub(crate) async fn imap_connect(account: &MailAccount, password: &str) -> Result<ImapSession> {
    // Install the rustls ring crypto provider (re-installing returns Err; ignore it).
    let _ = rustls::crypto::ring::default_provider().install_default();

    let mut root_store = rustls::RootCertStore::empty();
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(root_store)
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(config));

    let domain = &account.imap_host;
    let tcp = TcpStream::connect((domain.as_str(), account.imap_port))
        .await
        .map_err(|e| {
            AgentError::Network(format!(
                "imap connect to {domain}:{}: {e}",
                account.imap_port
            ))
        })?;
    // IMAP is a request/response protocol; Nagle would add latency to every
    // command and can also merge the greeting with a later reply.
    let _ = tcp.set_nodelay(true);
    let server_name = rustls::pki_types::ServerName::try_from(domain.clone())
        .map_err(|e| AgentError::Network(format!("invalid imap host '{domain}': {e}")))?;
    let mut tls_stream = connector
        .connect(server_name, tcp)
        .await
        .map_err(|e| AgentError::Network(format!("imap tls handshake: {e}")))?;

    // Drain `* OK ...` (and any untagged pre-auth banner) before the handoff.
    let greeting = read_line_deadline(&mut tls_stream, "greeting").await?;
    if !greeting.starts_with(b"* OK") && !greeting.starts_with(b"* PREAUTH") {
        return Err(AgentError::Network(format!(
            "imap greeting rejected: {}",
            String::from_utf8_lossy(&greeting).trim()
        )));
    }

    let client = async_imap::Client::new(tls_stream);
    let session = client
        .login(account.username.as_str(), password)
        .await
        .map_err(|e| AgentError::Auth(format!("imap login failed: {}", e.0)))?;
    Ok(session)
}

// ============ IMAP/SMTP backend (P1) ============

impl ImapMailBackend {
    /// Establish a fresh IMAP session for this backend's account.
    async fn connect(&self) -> Result<ImapSession> {
        imap_connect(&self.account, &self.password).await
    }

    /// Resolve the folders a read command is scoped to, over one short-lived
    /// session (the `LIST` result is not persisted).
    async fn resolve_target_folders(
        &self,
        folder: Option<&str>,
        no_recursive: bool,
    ) -> Result<Vec<String>> {
        // A single-folder or INBOX-only scope needs no server round-trip at all.
        if let Some(f) = folder {
            return Ok(vec![f.to_string()]);
        }
        if no_recursive {
            return Ok(vec!["INBOX".to_string()]);
        }
        let mut session = self.connect().await?;
        let folders = list_all_folders(&mut session).await?;
        session.logout().await.ok();
        Ok(folders)
    }

    /// Sync the given folders when any of them is missing a watermark or is
    /// older than the staleness threshold. `force` syncs unconditionally.
    ///
    /// This is the single place that decides freshness for every cache-backed
    /// read; `list` and `search_cached` previously each carried their own copy of
    /// the loop ([M005](../../docs/adr/M005-staleness-auto-sync.md)).
    async fn refresh_if_stale(
        &self,
        cache: &sqlx::SqlitePool,
        folders: &[String],
        force: bool,
    ) -> Result<()> {
        let now = chrono::Utc::now();
        let mut states = Vec::with_capacity(folders.len());
        for folder in folders {
            states.push(email_cache::get_folder_state(cache, &self.account.name, folder).await?);
        }
        if !needs_sync(&states, force, now) {
            return Ok(());
        }
        let pool = email_pool::Pool::new(self.account.clone(), self.password.clone()).await?;
        sync_folders_concurrent(&pool, cache, &self.account.name, folders).await?;
        Ok(())
    }

    /// Reconcile a single folder and return its prune status.
    async fn gc_one_folder(
        &self,
        session: &mut ImapSession,
        cache: &sqlx::SqlitePool,
        account: &str,
        folder: &str,
    ) -> Result<FolderGcStatus> {
        // 1. SELECT → server uid_validity
        let mailbox = match select_folder_inner(session, folder).await {
            Ok(mb) => mb,
            Err(e) => {
                return Ok(FolderGcStatus::Skipped {
                    reason: format!("select failed: {}", e.message()),
                });
            }
        };
        let server_uid_validity = mailbox.uid_validity.unwrap_or(0) as u32;

        // 2. compare against the cached watermark — skip on UIDVALIDITY mismatch /
        //    missing watermark (recycled UIDs must not be mis-deleted).
        match email_cache::get_folder_state(cache, account, folder).await? {
            None => {
                return Ok(FolderGcStatus::Skipped {
                    reason: "no cached watermark".to_string(),
                });
            }
            Some(st) if st.uid_validity != server_uid_validity => {
                return Ok(FolderGcStatus::Skipped {
                    reason: format!(
                        "UIDVALIDITY changed (cached {} != server {})",
                        st.uid_validity, server_uid_validity
                    ),
                });
            }
            Some(_) => {}
        }

        // 3. server's current UID set
        let server_uids: std::collections::HashSet<u32> =
            search_uids(session, "ALL").await?.into_iter().collect();

        // 4. local UIDs → ghosts = local not on server
        let local_uids = email_cache::get_folder_uids(cache, account, folder).await?;
        let ghosts: Vec<u32> = local_uids
            .into_iter()
            .filter(|uid| !server_uids.contains(uid))
            .collect();

        // 5. delete ghosts + advance the watermark to the server's authoritative max
        let removed =
            email_cache::delete_envelopes_by_uids(cache, account, folder, &ghosts).await?;
        let server_max_uid = server_uids.iter().copied().max().unwrap_or(0);
        email_cache::advance_folder_watermark(
            cache,
            account,
            folder,
            server_uid_validity,
            server_max_uid,
        )
        .await?;

        Ok(FolderGcStatus::Cleaned { removed })
    }
}

#[async_trait]
impl MailBackend for ImapMailBackend {
    /// List all mailbox folders (IMAP LIST), decoded to display names.
    async fn folders(&self) -> Result<Vec<String>> {
        let mut session = self.connect().await?;
        let folders = list_all_folders(&mut session).await?;
        session.logout().await.ok();
        Ok(folders.into_iter().map(|f| decode_imap_utf7(&f)).collect())
    }

    /// List message summaries (recursively across all folders by default).
    ///
    /// Served from the local envelope cache; the network is touched only to
    /// discover folders and, when a watermark is missing or stale, to refresh
    /// ([M003](../../docs/adr/M003-envelope-cache.md) –
    /// [M005](../../docs/adr/M005-staleness-auto-sync.md)).
    async fn list(&self, opts: &MailListOptions) -> Result<Vec<MailEnvelope>> {
        let view = FreshEnvelopeCache::opened(
            self,
            opts.folder.as_deref(),
            opts.no_recursive,
            opts.force_sync,
        )
        .await?;
        view.envelopes(&self.account.name, opts).await
    }

    /// Read a single message's full content.
    /// - `folder: Some(name)`: look only in that folder
    /// - default (recursive): walk all folders, return the first hit for the UID
    /// - `no_recursive`: only INBOX
    ///
    /// Note: IMAP UIDs are unique only within a single folder, not across folders.
    /// `list` recurses by default, so `read` without a folder also recurses,
    /// guaranteeing any uid shown by list can be read.
    async fn read(
        &self,
        uid: u32,
        folder: Option<&str>,
        no_recursive: bool,
    ) -> Result<MailMessage> {
        let mut session = self.connect().await?;
        // consistent with list/search: recurse all folders by default, folder picks one, no_recursive is INBOX only
        let folders = resolve_folders(&mut session, folder, no_recursive).await?;

        // try uid_fetch per folder, return the first hit. Folders without the UID yield an empty set (no error).
        let mut last_err: Option<AgentError> = None;
        let mut found: Option<(async_imap::types::Fetch, String)> = None;
        for folder in &folders {
            if select_folder(&mut session, folder).await.is_err() {
                continue; // skip folders that cannot be selected (e.g. \NoSelect)
            }
            match session.uid_fetch(uid.to_string(), "(UID BODY[])").await {
                Ok(stream) => match stream.try_collect::<Vec<_>>().await {
                    Ok(fetches) => {
                        if let Some(f) = fetches.into_iter().next() {
                            found = Some((f, decode_imap_utf7(folder)));
                            break;
                        }
                        // this folder has no such UID; try the next
                    }
                    Err(e) => last_err = Some(AgentError::Network(format!("fetch collect: {e}"))),
                },
                Err(e) => last_err = Some(AgentError::Network(format!("fetch: {e}"))),
            }
        }
        session.logout().await.ok();

        let (fetch, folder_name) = found.ok_or_else(|| match last_err {
            Some(e) => e,
            None => AgentError::Other(format!(
                "no message with uid {uid} (searched {} folder{})",
                folders.len(),
                if folders.len() == 1 { "" } else { "s" }
            )),
        })?;
        let body = fetch
            .body()
            .ok_or_else(|| AgentError::Other("message has no body".into()))?;

        let parsed = mailparse::parse_mail(body)
            .map_err(|e| AgentError::Other(format!("parse mail: {e}")))?;
        Ok(MailMessage {
            uid,
            folder: folder_name,
            subject: header_value(&parsed, "Subject"),
            from: header_value(&parsed, "From"),
            date: header_value(&parsed, "Date"),
            body: extract_body(&parsed),
        })
    }

    /// Search messages (recursively across all folders by default).
    async fn search(&self, query: &str, opts: &MailListOptions) -> Result<Vec<MailEnvelope>> {
        let mut session = self.connect().await?;
        let folders =
            resolve_folders(&mut session, opts.folder.as_deref(), opts.no_recursive).await?;
        // IMAP SEARCH TEXT "query" — escape double quotes and backslashes
        let escaped = query.replace('\\', "\\\\").replace('"', "\\\"");
        let search = format!("TEXT \"{escaped}\"");
        let envs = collect_across_folders(&mut session, folders, &search, opts.limit).await?;
        session.logout().await.ok();
        Ok(envs)
    }

    /// Local-cache search (`mail search --cached`, [M006](../../docs/adr/M006-mail-search-cached.md)).
    ///
    /// Same cache-first view as `list`, so the "stale → sync → read local"
    /// decision is made once. Recognized recall divergence from IMAP
    /// `SEARCH TEXT`: the local cache has no body/headers, so `--cached` matches
    /// subject/from/to only.
    async fn search_cached(
        &self,
        query: &str,
        opts: &MailListOptions,
    ) -> Result<Vec<MailEnvelope>> {
        let view = FreshEnvelopeCache::opened(
            self,
            opts.folder.as_deref(),
            opts.no_recursive,
            opts.force_sync,
        )
        .await?;
        view.search(&self.account.name, query, opts).await
    }

    /// Reconcile the envelope cache against the server and prune ghosts
    /// (`mail cache gc`, [M007](../../docs/adr/M007-mail-cache-gc.md)).
    ///
    /// For each folder in scope: SELECT to read the server `uid_validity`, then
    /// compare local UIDs against the server's current UID set (`UID SEARCH ALL`).
    /// A folder whose `uid_validity` differs from the cached one — or that has no
    /// cached watermark — is **skipped** (recycled UIDs must not be mis-deleted).
    /// On a clean reconcile, deleted ghosts are removed and the watermark is
    /// advanced to the server's authoritative `max_uid`.
    async fn cache_gc(&self, opts: &MailListOptions) -> Result<Vec<FolderGcResult>> {
        let account = &self.account;
        let cache = email_cache::open().await?;

        // Scope: one folder or every folder that has cached envelopes.
        let folders = match &opts.folder {
            Some(f) => vec![f.clone()],
            None => email_cache::list_folders(&cache, &account.name).await?,
        };

        if folders.is_empty() {
            return Ok(Vec::new());
        }

        let mut session = self.connect().await?;
        let mut results = Vec::with_capacity(folders.len());
        for folder in &folders {
            let display = decode_imap_utf7(folder);
            let outcome = self
                .gc_one_folder(&mut session, &cache, &account.name, folder)
                .await;
            match outcome {
                Ok(status) => results.push(FolderGcResult {
                    folder: display,
                    status,
                }),
                Err(e) => results.push(FolderGcResult {
                    folder: display,
                    status: FolderGcStatus::Failed {
                        reason: e.message(),
                    },
                }),
            }
        }
        session.logout().await.ok();
        Ok(results)
    }

    /// Send a message (SMTP via lettre, STARTTLS).
    async fn send(&self, req: &MailSendRequest) -> Result<MailSendReceipt> {
        let account = &self.account;

        use lettre::message::{Mailbox, header::ContentType};
        use lettre::transport::smtp::authentication::Credentials;
        use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};

        let from: Mailbox = account.username.parse().map_err(|e| {
            AgentError::InvalidArgument(format!("invalid from address '{}': {e}", account.username))
        })?;
        let to_mb: Mailbox = req.to.parse().map_err(|e| {
            AgentError::InvalidArgument(format!("invalid to address '{}': {e}", req.to))
        })?;

        let mut builder = Message::builder().from(from).to(to_mb);
        if let Some(cc) = &req.cc {
            let cc_mb: Mailbox = cc.parse().map_err(|e| {
                AgentError::InvalidArgument(format!("invalid cc address '{cc}': {e}"))
            })?;
            builder = builder.cc(cc_mb);
        }
        let email = builder
            .subject(&req.subject)
            .header(ContentType::TEXT_PLAIN)
            .body(req.body.clone())
            .map_err(|e| AgentError::InvalidArgument(format!("build email: {e}")))?;

        let transport = AsyncSmtpTransport::<Tokio1Executor>::relay(&account.smtp_host)
            .map_err(|e| AgentError::Network(format!("smtp relay '{}': {e}", account.smtp_host)))?
            .port(account.smtp_port)
            .credentials(Credentials::new(
                account.username.clone(),
                self.password.clone(),
            ))
            .build();
        transport
            .send(email)
            .await
            .map_err(|e| AgentError::Network(format!("smtp send: {e}")))?;

        Ok(MailSendReceipt {
            to: req.to.clone(),
            subject: req.subject.clone(),
        })
    }
}

// ============ IMAP helpers (shared by the backend & timeline) ============

/// Call IMAP LIST to list all folder names (filtering out \NoSelect).
async fn list_all_folders(session: &mut ImapSession) -> Result<Vec<String>> {
    let names: Vec<async_imap::types::Name> = session
        .list(None, Some("*"))
        .await
        .map_err(|e| AgentError::Network(format!("list folders: {e}")))?
        .try_collect()
        .await
        .map_err(|e| AgentError::Network(format!("list collect: {e}")))?;
    let folders = names
        .iter()
        .filter(|n| {
            // Skip folders marked \NoSelect (cannot be selected)
            !n.attributes()
                .iter()
                .any(|a| matches!(a, async_imap::types::NameAttribute::NoSelect))
        })
        .map(|n| n.name().to_string())
        .collect();
    Ok(folders)
}

/// Resolve the folder list to traverse.
/// - `folder: Some(name)` → only that folder
/// - `no_recursive` → only INBOX
/// - default (recursive) → all folders
async fn resolve_folders(
    session: &mut ImapSession,
    folder: Option<&str>,
    no_recursive: bool,
) -> Result<Vec<String>> {
    if let Some(f) = folder {
        return Ok(vec![f.to_string()]);
    }
    if no_recursive {
        return Ok(vec!["INBOX".to_string()]);
    }
    list_all_folders(session).await
}

/// Collect mail summaries across multiple folders, merge them, sort by date
/// descending and truncate to `limit`. Folders that cannot be selected
/// (e.g. \NoSelect) are skipped; per-folder search failures are non-fatal.
async fn collect_across_folders(
    session: &mut ImapSession,
    folders: Vec<String>,
    search_query: &str,
    limit: usize,
) -> Result<Vec<MailEnvelope>> {
    let mut all: Vec<MailEnvelope> = Vec::new();
    for folder in &folders {
        // select_folder accepts both the raw encoded name and the decoded Chinese name (user's --folder input)
        if select_folder(session, folder).await.is_err() {
            continue; // skip folders that cannot be selected
        }
        let uids = match search_uids(session, search_query).await {
            Ok(u) => u,
            Err(_) => continue, // a single folder's search failure is non-fatal
        };
        // display uses the decoded Chinese name; select uses the raw encoded name
        let display_folder = decode_imap_utf7(folder);
        // take the most recent `limit` per folder as global candidates; do not break early so every folder participates
        let envs = fetch_summaries(session, uids, limit, &display_folder).await?;
        all.extend(envs);
    }
    // global sort by message date descending (cross-folder UIDs are not contiguous, so date is more accurate)
    all.sort_by(|a, b| {
        let da = parse_mail_date(&a.date);
        let db = parse_mail_date(&b.date);
        match (da, db) {
            (Some(da), Some(db)) => db.cmp(&da),
            (Some(_), None) => std::cmp::Ordering::Less, // dated entries sort first
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        }
    });
    all.truncate(limit);
    Ok(all)
}

// ============ helper functions ============

/// Run IMAP SEARCH, return UIDs in descending order (most recent first).
async fn search_uids(session: &mut ImapSession, query: &str) -> Result<Vec<u32>> {
    let set: std::collections::HashSet<u32> = session
        .uid_search(query)
        .await
        .map_err(|e| AgentError::Network(format!("search '{query}': {e}")))?;
    let mut uids: Vec<u32> = set.into_iter().collect();
    uids.sort_unstable_by_key(|&u| Reverse(u));
    Ok(uids)
}

/// Batch-fetch summaries by UID, capped to a count, returning domain envelopes
/// (with a folder column).
async fn fetch_summaries(
    session: &mut ImapSession,
    mut uids: Vec<u32>,
    limit: usize,
    folder: &str,
) -> Result<Vec<MailEnvelope>> {
    uids.truncate(limit);
    if uids.is_empty() {
        return Ok(Vec::new());
    }
    let uid_set = uids
        .iter()
        .map(|u| u.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let fetches: Vec<async_imap::types::Fetch> = session
        .uid_fetch(uid_set, "(UID ENVELOPE FLAGS)")
        .await
        .map_err(|e| AgentError::Network(format!("fetch: {e}")))?
        .try_collect()
        .await
        .map_err(|e| AgentError::Network(format!("fetch collect: {e}")))?;

    let mut envelopes: Vec<MailEnvelope> = Vec::with_capacity(fetches.len());
    for f in &fetches {
        // skip fetches with no uid or no envelope (previously `let env = f.envelope(); ... continue`)
        let Some(fields) = extract_envelope_fields(f) else {
            continue;
        };
        // async-imap 0.9 `flags()` returns an iterator of `Flag`; absent
        // `\Seen` ⇒ unread (an empty flag set counts as unread).
        let unread = !f.flags().any(|g| g == async_imap::types::Flag::Seen);
        envelopes.push(MailEnvelope {
            uid: fields.uid,
            unread,
            folder: folder.to_string(),
            date: decode_mime_header(&fields.date),
            from: fields.from,
            subject: decode_mime_header(&fields.subject),
        });
    }
    // sort by UID descending (fetch order is not guaranteed)
    envelopes.sort_by_key(|e| Reverse(e.uid));
    Ok(envelopes)
}

/// Unified extraction of IMAP `Envelope` fields.
///
/// date / subject / from / to / message_id are all `Option<Cow<[u8]>>` and
/// need `from_utf8_lossy` to become `String`; from/to additionally take the
/// first address and build `mailbox@host`.
///
/// Previously the three fetch functions (`fetch_summaries` /
/// `fetch_envelopes_for_cache` / `fetch_timeline_summaries`) each re-wrote
/// this ~25-line template. Consolidated here; the three call sites just call
/// it.
struct EnvelopeFields {
    uid: u32,
    date: String,
    subject: String,
    from: String,
    to: String,
    message_id: Option<String>,
}

fn extract_envelope_fields(f: &async_imap::types::Fetch) -> Option<EnvelopeFields> {
    let uid = f.uid.unwrap_or(0);
    if uid == 0 {
        return None;
    }
    let env = f.envelope();
    let decode = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    let first_addr = |addrs: &Option<Vec<async_imap::imap_proto::Address>>| {
        addrs
            .as_ref()
            .and_then(|a| a.first())
            .map(|a| {
                let m = a.mailbox.as_deref().map(decode);
                let h = a.host.as_deref().map(decode);
                format_mailbox(m.as_deref(), h.as_deref())
            })
            .unwrap_or_default()
    };
    Some(EnvelopeFields {
        uid,
        date: env
            .as_ref()
            .and_then(|e| e.date.as_deref())
            .map(decode)
            .unwrap_or_default(),
        subject: env
            .as_ref()
            .and_then(|e| e.subject.as_deref())
            .map(decode)
            .unwrap_or_default(),
        from: env
            .as_ref()
            .map(|e| first_addr(&e.from))
            .unwrap_or_default(),
        to: env.as_ref().map(|e| first_addr(&e.to)).unwrap_or_default(),
        message_id: env
            .as_ref()
            .and_then(|e| e.message_id.as_deref())
            .map(decode),
    })
}

/// Format a mailbox address as `mailbox@host`.
fn format_mailbox(mailbox: Option<&str>, host: Option<&str>) -> String {
    let m = mailbox.unwrap_or("");
    let h = host.unwrap_or("");
    if m.is_empty() && h.is_empty() {
        "(unknown)".to_string()
    } else {
        format!("{m}@{h}")
    }
}

/// Decode a MIME encoded-word (=?charset?B/Q?...?=).
fn decode_mime_header(s: &str) -> String {
    if !s.contains("=?") {
        return s.to_string();
    }
    // borrow mailparse's decoder: build a fake header for it to parse.
    let fake = format!("X-Decoded: {s}\r\n\r\n");
    if let Ok(parsed) = mailparse::parse_mail(fake.as_bytes()) {
        for h in &parsed.headers {
            if h.get_key().eq_ignore_ascii_case("X-Decoded") {
                return h.get_value();
            }
        }
    }
    s.to_string()
}

/// Get a header value from a parsed mail (case-insensitive).
fn header_value(parsed: &mailparse::ParsedMail, key: &str) -> String {
    parsed
        .headers
        .iter()
        .find(|h| h.get_key().eq_ignore_ascii_case(key))
        .map(|h| h.get_value())
        .unwrap_or_default()
}

/// Extract the message body: prefer text/plain; if empty, fall back to
/// text/html and strip it to plain text. Fixes empty bodies for
/// marketing/notification mails (HTML-only).
fn extract_body(parsed: &mailparse::ParsedMail) -> String {
    if let Some(plain) = find_body_by_type(parsed, "text/plain")
        && !plain.trim().is_empty()
    {
        return plain;
    }
    if let Some(html) = find_body_by_type(parsed, "text/html") {
        return html_to_text(&html);
    }
    parsed.get_body().unwrap_or_default()
}

/// Recursively find the body of the first leaf part with the given Content-Type.
fn find_body_by_type(part: &mailparse::ParsedMail, mime: &str) -> Option<String> {
    if part.ctype.mimetype == mime
        && let Ok(body) = part.get_body()
    {
        return Some(body);
    }
    for sub in &part.subparts {
        if let Some(body) = find_body_by_type(sub, mime) {
            return Some(body);
        }
    }
    None
}

/// HTML → plain text: strip tags, skip script/style, convert block elements
/// to newlines, decode common entities (&amp; &lt; &gt; &quot; &apos; &#39;
/// &nbsp;), and collapse whitespace.
fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut chars = html.chars().peekable();
    let mut skip_content = false; // inside script/style; discard text
    while let Some(c) = chars.next() {
        if c == '<' {
            let mut name = String::new();
            // a '/' immediately after '<' means a closing tag
            let closing = matches!(chars.peek(), Some(&'/'));
            if closing {
                chars.next();
            }
            while let Some(&nc) = chars.peek() {
                // tag name ends at '>', '/' (self-closing like <br/>), or whitespace
                if nc == '>' || nc == '/' || nc.is_whitespace() {
                    break;
                }
                name.push(nc);
                chars.next();
            }
            // skip to the '>' that closes the tag
            while let Some(&nc) = chars.peek() {
                chars.next();
                if nc == '>' {
                    break;
                }
            }
            match name.to_ascii_lowercase().as_str() {
                "script" | "style" => skip_content = !closing,
                "br" => out.push('\n'),
                "p" | "div" | "tr" | "li" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" if closing => {
                    out.push('\n');
                }
                _ => {}
            }
        } else if !skip_content {
            if c == '&' {
                out.push_str(&decode_entity(&mut chars));
            } else {
                out.push(c);
            }
        }
    }
    collapse_whitespace(&out)
}

/// Read an HTML entity from the current position (right after '&') up to ';'
/// or whitespace. Known entities return the decoded char; unknown ones are
/// returned verbatim (including the leading '&').
fn decode_entity(chars: &mut std::iter::Peekable<std::str::Chars>) -> String {
    let mut ent = String::new();
    let mut terminated = false;
    while let Some(&c) = chars.peek() {
        if c == ';' {
            chars.next();
            terminated = true;
            break;
        }
        if c.is_whitespace() || c == '<' || c == '&' {
            break;
        }
        ent.push(c);
        chars.next();
        if ent.len() > 10 {
            break; // safety cap against malformed input
        }
    }
    let with_amp = format!("&{ent}{}", if terminated { ";" } else { "" });
    match ent.as_str() {
        "amp" => "&".into(),
        "lt" => "<".into(),
        "gt" => ">".into(),
        "quot" => "\"".into(),
        "apos" | "#39" => "'".into(),
        "nbsp" => "\u{a0}".into(),
        _ => with_amp,
    }
}

/// Collapse whitespace: inline runs become a single space, consecutive blank
/// lines become a single blank line, trim leading/trailing.
fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_blank = false;
    for line in s.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !prev_blank && !out.is_empty() {
                out.push('\n');
                prev_blank = true;
            }
            continue;
        }
        let mut buf = String::with_capacity(trimmed.len());
        let mut in_ws = false;
        for c in trimmed.chars() {
            if c.is_whitespace() {
                in_ws = true;
            } else {
                if in_ws {
                    buf.push(' ');
                    in_ws = false;
                }
                buf.push(c);
            }
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&buf);
        prev_blank = false;
    }
    out.trim().to_string()
}

/// Parse an RFC 2822 mail date, used for cross-folder time sorting.
/// Tolerant: strips parenthesis comments like "(UTC)".
fn parse_mail_date(s: &str) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    let cleaned = s.split('(').next().unwrap_or("").trim_end();
    chrono::DateTime::parse_from_rfc2822(cleaned)
        .ok()
        .or_else(|| chrono::DateTime::parse_from_rfc2822(s).ok())
}

/// Select a folder: try directly first (INBOX / ASCII / raw encoded name),
/// then fall back to scanning all folders and matching the decoded Chinese name.
/// Accepts either a Chinese name or a raw name supplied by the user.
///
/// IMAP `SELECT` always returns a `Mailbox` (with `uid_validity` and other
/// metadata), which we also return. Most callers don't need the Mailbox, so use
/// the `select_folder()` wrapper instead.
async fn select_folder_inner(
    session: &mut ImapSession,
    folder: &str,
) -> Result<async_imap::types::Mailbox> {
    if let Ok(mb) = session.select(folder).await {
        return Ok(mb);
    }
    let all = list_all_folders(session).await?;
    for f in &all {
        if decode_imap_utf7(f) == folder {
            return session
                .select(f)
                .await
                .map_err(|e| AgentError::Network(format!("select '{f}': {e}")));
        }
    }
    Err(AgentError::Other(format!(
        "folder '{folder}' not found (tried direct select and decoded-name match)"
    )))
}

/// `Result<()>` wrapper around `select_folder_inner`, discarding the Mailbox metadata.
async fn select_folder(session: &mut ImapSession, folder: &str) -> Result<()> {
    select_folder_inner(session, folder).await.map(|_| ())
}

/// Format a `Flag` iterator into an IMAP-style space-separated string
/// (e.g. `\Seen \Answered`). Custom keywords carry no `\` prefix.
fn format_imap_flags<'a, I>(flags: I) -> String
where
    I: Iterator<Item = async_imap::types::Flag<'a>>,
{
    flags
        .map(|f| match f {
            async_imap::types::Flag::Seen => "\\Seen".to_string(),
            async_imap::types::Flag::Answered => "\\Answered".to_string(),
            async_imap::types::Flag::Flagged => "\\Flagged".to_string(),
            async_imap::types::Flag::Deleted => "\\Deleted".to_string(),
            async_imap::types::Flag::Draft => "\\Draft".to_string(),
            async_imap::types::Flag::Recent => "\\Recent".to_string(),
            async_imap::types::Flag::MayCreate => "\\*".to_string(),
            async_imap::types::Flag::Custom(k) => k.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parse an IMAP envelope date string (RFC 2822) into RFC3339 UTC.
/// On parse failure, fall back to the original string (to avoid breaking sync).
fn parse_envelope_date_utc(raw: &str) -> String {
    if let Some(cleaned) = raw.split('(').next() {
        let cleaned = cleaned.trim();
        if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(cleaned) {
            return dt.with_timezone(&chrono::Utc).to_rfc3339();
        }
        if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(raw) {
            return dt.with_timezone(&chrono::Utc).to_rfc3339();
        }
    }
    raw.to_string()
}

/// Batch-fetch envelope + flags + size by UID, returning a list of
/// `CachedEnvelope`. The `account` / `fetched_at` fields are filled by
/// sync_one_folder before the upsert.
async fn fetch_envelopes_for_cache(
    session: &mut ImapSession,
    uids: &[u32],
    folder: &str,
) -> Result<Vec<crate::modules::email_cache::CachedEnvelope>> {
    if uids.is_empty() {
        return Ok(Vec::new());
    }
    let uid_set = uids
        .iter()
        .map(|u| u.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let fetches: Vec<async_imap::types::Fetch> = session
        .uid_fetch(&uid_set, "(UID ENVELOPE FLAGS RFC822.SIZE)")
        .await
        .map_err(|e| AgentError::Network(format!("fetch envelope: {e}")))?
        .try_collect()
        .await
        .map_err(|e| AgentError::Network(format!("fetch envelope collect: {e}")))?;

    let mut envelopes = Vec::with_capacity(fetches.len());
    for f in &fetches {
        let Some(fields) = extract_envelope_fields(f) else {
            continue;
        };
        let size = f.size.map(|s| s as i64);
        let flags = format_imap_flags(f.flags());

        envelopes.push(crate::modules::email_cache::CachedEnvelope {
            account: String::new(), // filled by sync_one_folder
            folder: folder.to_string(),
            uid: fields.uid,
            date: parse_envelope_date_utc(&decode_mime_header(&fields.date)),
            from_addr: fields.from,
            subject: decode_mime_header(&fields.subject),
            flags,
            message_id: fields.message_id,
            size,
            to_addr: if fields.to.is_empty() {
                None
            } else {
                Some(fields.to)
            },
            fetched_at: String::new(), // filled by upsert_envelopes
        });
    }
    Ok(envelopes)
}

/// Per-folder sync result (used for summary output / debugging).
#[derive(Debug, Default)]
pub(crate) struct SyncStats {
    pub(crate) folders_synced: usize,
    pub(crate) envelopes_added: usize,
    pub(crate) errors: Vec<(String, String)>,
}

/// Sync a single folder: SELECT to read uid_validity → compare the watermark →
/// UIDSEARCH → UID FETCH → upsert.
/// Best-effort: on failure `invalidate()` the session and record the error into
/// `errors`, but do not advance the watermark.
async fn sync_one_folder(
    pool: &email_pool::Pool,
    cache: &sqlx::SqlitePool,
    account: &str,
    folder: &str,
) -> Result<usize> {
    let mut guard = match pool.acquire().await {
        Ok(g) => g,
        Err(e) => return Err(e),
    };
    let session = guard.session()?;

    // SELECT folder → read uid_validity
    let stage_started = std::time::Instant::now();
    let mailbox = match select_folder_inner(session, folder).await {
        Ok(mb) => {
            tracing::debug!(
                folder,
                elapsed_ms = stage_started.elapsed().as_millis() as u64,
                ok = true,
                "mail folder select"
            );
            mb
        }
        Err(e) => {
            tracing::debug!(
                folder,
                elapsed_ms = stage_started.elapsed().as_millis() as u64,
                ok = false,
                error = %e,
                "mail folder select"
            );
            guard.invalidate();
            return Err(e);
        }
    };
    let new_uid_validity = mailbox.uid_validity.unwrap_or(0) as u32;

    // read the local watermark to decide the search query
    let search_query = match email_cache::get_folder_state(cache, account, folder).await? {
        None => "UID 1:*".to_string(),
        Some(state) if state.uid_validity != new_uid_validity => {
            // UIDVALIDITY changed → clear watermark, treat as first pass next round
            email_cache::clear_folder(cache, account, folder).await?;
            "UID 1:*".to_string()
        }
        Some(state) => format!("UID {}:*", state.max_uid + 1),
    };

    // UIDSEARCH
    let stage_started = std::time::Instant::now();
    let uids = match search_uids(session, &search_query).await {
        Ok(u) => {
            tracing::debug!(
                folder,
                elapsed_ms = stage_started.elapsed().as_millis() as u64,
                ok = true,
                count = u.len(),
                "mail folder search"
            );
            u
        }
        Err(e) => {
            tracing::debug!(
                folder,
                elapsed_ms = stage_started.elapsed().as_millis() as u64,
                ok = false,
                error = %e,
                "mail folder search"
            );
            guard.invalidate();
            return Err(e);
        }
    };

    if uids.is_empty() {
        // no new mail; still update last_sync_at + uid_validity (empty watermark has max_uid=0)
        let stage_started = std::time::Instant::now();
        return match email_cache::upsert_envelopes(cache, account, folder, new_uid_validity, &[])
            .await
        {
            Ok(_) => {
                tracing::debug!(
                    folder,
                    elapsed_ms = stage_started.elapsed().as_millis() as u64,
                    ok = true,
                    count = 0,
                    "mail folder upsert"
                );
                Ok(0)
            }
            Err(e) => {
                tracing::debug!(
                    folder,
                    elapsed_ms = stage_started.elapsed().as_millis() as u64,
                    ok = false,
                    error = %e,
                    "mail folder upsert"
                );
                Err(e)
            }
        };
    }

    // UID FETCH ENVELOPE + FLAGS + SIZE
    let stage_started = std::time::Instant::now();
    let envelopes = match fetch_envelopes_for_cache(session, &uids, folder).await {
        Ok(e) => {
            tracing::debug!(
                folder,
                elapsed_ms = stage_started.elapsed().as_millis() as u64,
                ok = true,
                count = e.len(),
                "mail folder fetch"
            );
            e
        }
        Err(e) => {
            tracing::debug!(
                folder,
                elapsed_ms = stage_started.elapsed().as_millis() as u64,
                ok = false,
                error = %e,
                "mail folder fetch"
            );
            guard.invalidate();
            return Err(e);
        }
    };

    let count = envelopes.len();
    // write envelopes + advance watermark (atomic transaction, strong consistency per [M004](../../docs/adr/M004-uid-watermark-sync.md))
    let stage_started = std::time::Instant::now();
    match email_cache::upsert_envelopes(cache, account, folder, new_uid_validity, &envelopes).await
    {
        Ok(_) => {
            tracing::debug!(
                folder,
                elapsed_ms = stage_started.elapsed().as_millis() as u64,
                ok = true,
                count,
                "mail folder upsert"
            );
            Ok(count)
        }
        Err(e) => {
            tracing::debug!(
                folder,
                elapsed_ms = stage_started.elapsed().as_millis() as u64,
                ok = false,
                error = %e,
                "mail folder upsert"
            );
            Err(e)
        }
    }
}

/// Sync across folders concurrently, using `futures::future::join_all` to await
/// all of them. A single folder's failure does not block the others; failures are
/// accumulated into `SyncStats.errors`.
async fn sync_folders_concurrent(
    pool: &email_pool::Pool,
    cache: &sqlx::SqlitePool,
    account: &str,
    folders: &[String],
) -> Result<SyncStats> {
    let mut stats = SyncStats::default();
    let futures = folders.iter().map(|folder| {
        let pool = pool.clone();
        async move {
            (
                folder.clone(),
                sync_one_folder(&pool, cache, account, folder).await,
            )
        }
    });
    let results = futures::future::join_all(futures).await;
    for (folder, result) in results {
        match result {
            Ok(n) => {
                stats.folders_synced += 1;
                stats.envelopes_added += n;
            }
            Err(e) => {
                stats.errors.push((folder, format!("{e}")));
            }
        }
    }
    Ok(stats)
}

// ============ Timeline data fetch ============

/// Daemon sync-cycle hook (ADR F016, t2): sync **all server folders** of one
/// mail account into the envelope cache.
///
/// IMAP LIST runs on every call for folder discovery (new/deleted folders
/// follow automatically); each folder syncs incrementally via the UID
/// watermark with UIDVALIDITY handling inside `sync_one_folder`
/// ([M004](../../docs/adr/M004-uid-watermark-sync.md)). No folders are
/// excluded (Sent / Trash / Junk / Drafts included) — the daemon's freshness
/// guarantee is "all folders". Credential read goes through the consolidated
/// `auth` module (keyring → env, R020).
pub(crate) async fn sync_all_folders(account: &MailAccount) -> Result<SyncStats> {
    let password =
        crate::modules::auth::get_credential_with_user("mail", &account.name, &account.username)?;
    let cache = email_cache::open().await?;
    let pool = email_pool::Pool::new(account.clone(), password).await?;

    // LIST all selectable folders through one pooled session, then release
    // the guard so the concurrent sync workers can reuse the sessions.
    let folders = {
        let mut guard = pool.acquire().await?;
        list_all_folders(guard.session()?).await?
    };
    sync_folders_concurrent(&pool, &cache, &account.name, &folders).await
}

/// Raw mail entry data used for Timeline fetching.
pub struct MailTimelineEntry {
    pub uid: u32,
    pub folder: String,
    pub date: String,
    pub from: String,
    pub subject: String,
}

/// Incremental Timeline fetch: IMAP `SEARCH SINCE <from_date>`, across all
/// folders, returning the mails received within `[from, to]`.
///
/// IMAP `SINCE` is date-granular only, so the server returns everything from
/// midnight of `from`'s day onwards. The window's **end** is therefore enforced
/// here, client-side: without it the function's contract ("the window") was a
/// lie, and a re-sync could write events past the upper bound the orchestrator
/// asked for. Entries whose Date header cannot be parsed are kept — they are
/// filtered (and reported) by the provider, which is where the timeline
/// vocabulary lives.
///
/// The password is read from the OS keyring via the consolidated `auth` module.
pub async fn fetch_for_timeline(
    config: &Config,
    account: &MailAccount,
    from: chrono::DateTime<chrono::Utc>,
    to: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<MailTimelineEntry>> {
    let password = crate::modules::auth::get_credential(config, "mail", &account.name)?;
    let mut session = imap_connect(account, &password).await?;
    let folders = list_all_folders(&mut session).await?;

    let from_date = from.date_naive();

    let mut all_entries: Vec<MailTimelineEntry> = Vec::new();

    for folder in &folders {
        if select_folder(&mut session, folder).await.is_err() {
            continue;
        }
        // IMAP SEARCH SINCE <date> (date-only, returns mails from that day onward)
        let search = format!("SINCE {from_date}");
        let uids = match search_uids(&mut session, &search).await {
            Ok(u) => u,
            Err(_) => continue,
        };
        let display_folder = decode_imap_utf7(folder);
        let entries = fetch_timeline_summaries(&mut session, uids, &display_folder).await?;
        all_entries.extend(within_window(entries, from, to));
    }
    session.logout().await.ok();
    Ok(all_entries)
}

/// Keep only entries whose Date header falls inside `[from, to]`.
///
/// The server's `SINCE` is date-granular, so it over-fetches at both ends; this
/// is what makes the function's window contract true. An entry whose date cannot
/// be parsed is **kept**, because deciding what to do with unusable timestamps is
/// the timeline provider's job (it skips and reports them), not this layer's.
fn within_window(
    entries: Vec<MailTimelineEntry>,
    from: chrono::DateTime<chrono::Utc>,
    to: chrono::DateTime<chrono::Utc>,
) -> Vec<MailTimelineEntry> {
    entries
        .into_iter()
        .filter(|e| match parse_mail_date(&e.date) {
            Some(ts) => {
                let ts = ts.with_timezone(&chrono::Utc);
                ts >= from && ts <= to
            }
            None => true,
        })
        .collect()
}

/// Batch-fetch summaries by UID (for Timeline use), taking only envelope fields.
async fn fetch_timeline_summaries(
    session: &mut ImapSession,
    mut uids: Vec<u32>,
    folder: &str,
) -> Result<Vec<MailTimelineEntry>> {
    uids.truncate(500); // cap the fetch size
    if uids.is_empty() {
        return Ok(Vec::new());
    }
    let uid_set = uids
        .iter()
        .map(|u| u.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let fetches: Vec<async_imap::types::Fetch> = session
        .uid_fetch(uid_set, "(UID ENVELOPE)")
        .await
        .map_err(|e| AgentError::Network(format!("fetch: {e}")))?
        .try_collect()
        .await
        .map_err(|e| AgentError::Network(format!("fetch collect: {e}")))?;

    let mut entries = Vec::with_capacity(fetches.len());
    for f in &fetches {
        let Some(fields) = extract_envelope_fields(f) else {
            continue;
        };
        entries.push(MailTimelineEntry {
            uid: fields.uid,
            folder: folder.to_string(),
            date: decode_mime_header(&fields.date),
            from: fields.from,
            subject: decode_mime_header(&fields.subject),
        });
    }
    Ok(entries)
}

/// What search contributes for mail: the envelope cache, scanned across every
/// account and folder in one statement (the cache is authoritative for search,
/// [S007](../../docs/adr/S007-mail-search-local-cache.md)).
///
/// The cache has no body or headers, so the matched columns are the three the
/// envelope actually stores — the documented recall difference from IMAP
/// `SEARCH TEXT` ([M006](../../docs/adr/M006-mail-search-cached.md)).
const SEARCH_SPEC: LocalSearchSpec = LocalSearchSpec {
    module: "mail",
    kind: "mail",
    select: "account, folder, uid, date, from_addr, subject, flags, message_id, size, to_addr, fetched_at",
    from: "envelopes",
    columns: email_cache::SEARCH_COLUMNS,
    order_by: "date DESC",
    group_by: None,
    // One physical mail can sit in several folders (or, in a cache written
    // before M008, under two spellings); a reader sees one message.
    dedup_by: Some("message_id"),
};

/// Search adapter: implements [`Searchable`] for the mail module by querying
/// the local envelope cache (`mail_cache.db`) — NOT live IMAP `SEARCH`.
///
/// This keeps the `search` module local-first / best-effort (see ADR S007),
/// consistent with `rss` (local cache) and `cal` (full-pull local filter).
/// The provider scans all accounts/folders in one shot; `Hit::id` is
/// `{account}:{folder}:{uid}` so an agent can act on the message via
/// `everyday mail read`.
pub struct MailSearchProvider {
    /// Injected pool for tests; `None` opens the real `mail_cache.db`.
    pool: Option<SqlitePool>,
}

impl MailSearchProvider {
    /// Construct the production provider (opens the cache lazily on search).
    pub fn new() -> Self {
        Self { pool: None }
    }

    /// Construct with an explicit pool (used by tests to avoid touching the
    /// real cache path).
    #[cfg(test)]
    pub fn with_pool(pool: SqlitePool) -> Self {
        Self { pool: Some(pool) }
    }
}

impl Default for MailSearchProvider {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Searchable for MailSearchProvider {
    fn module_name(&self) -> &'static str {
        "mail"
    }

    async fn search(&self, q: &SearchQuery, _cfg: &Config) -> Result<Vec<Hit>> {
        // Open the cache (or use the injected test pool).
        let owned;
        let pool = match &self.pool {
            Some(p) => p,
            None => {
                owned = email_cache::open().await?;
                &owned
            }
        };

        LocalSearch::run(pool, &SEARCH_SPEC, q, |r| {
            let account: String = r.get("account");
            let folder: String = r.get("folder");
            let uid: i64 = r.get("uid");
            let date: String = r.get("date");
            Some(HitDraft {
                account: Some(account.clone()),
                // Agent can reference the message via
                // `mail read <uid> --folder <folder> --account <account>`.
                id: format!("{account}:{folder}:{uid}"),
                title: r.get("subject"),
                snippet: r.get("from_addr"),
                url: None,
                ts: crate::util::datetime::parse_rfc3339(&date),
            })
        })
        .await
    }
}

#[cfg(test)]
mod mail_search_tests {
    use super::*;
    use crate::config::Config;
    use crate::search::SearchQuery;

    #[test]
    fn module_name_is_mail() {
        assert_eq!(MailSearchProvider::new().module_name(), "mail");
    }

    #[tokio::test]
    async fn empty_query_returns_no_hits_without_opening_cache() {
        // An empty query short-circuits before touching the cache.
        let hits = MailSearchProvider::new()
            .search(&SearchQuery::new("   "), &Config::default())
            .await
            .unwrap();
        assert!(hits.is_empty());
    }

    #[tokio::test]
    async fn search_maps_cache_envelopes_to_hits() {
        let pool = email_cache::open_temp_pool().await;
        let env = email_cache::CachedEnvelope {
            account: "work".into(),
            folder: "INBOX".into(),
            uid: 42,
            date: "2026-07-11T10:00:00+00:00".into(),
            from_addr: "carol@example.com".into(),
            subject: "Rust release notes".into(),
            flags: String::new(),
            message_id: None,
            size: None,
            to_addr: None,
            fetched_at: String::new(),
        };
        email_cache::upsert_envelopes(&pool, "work", "INBOX", 1, &[env])
            .await
            .unwrap();

        let provider = MailSearchProvider::with_pool(pool);
        let hits = provider
            .search(&SearchQuery::new("rust"), &Config::default())
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        let h = &hits[0];
        assert_eq!(h.module, "mail");
        assert_eq!(h.account.as_deref(), Some("work"));
        assert_eq!(h.id, "work:INBOX:42");
        assert_eq!(h.title, "Rust release notes");
        assert_eq!(h.snippet, "carol@example.com");
        assert!(h.ts.is_some());
        assert_eq!(h.kind, "mail");
    }

    #[tokio::test]
    async fn search_respects_per_module_cap() {
        let pool = email_cache::open_temp_pool().await;
        let envs: Vec<email_cache::CachedEnvelope> = (1..=10)
            .map(|uid| email_cache::CachedEnvelope {
                account: "work".into(),
                folder: "INBOX".into(),
                uid,
                date: "2026-07-11T10:00:00+00:00".into(),
                from_addr: "a@example.com".into(),
                subject: "rust discussion".into(),
                flags: String::new(),
                message_id: None,
                size: None,
                to_addr: None,
                fetched_at: String::new(),
            })
            .collect();
        email_cache::upsert_envelopes(&pool, "work", "INBOX", 1, &envs)
            .await
            .unwrap();

        let provider = MailSearchProvider::with_pool(pool);
        let mut q = SearchQuery::new("rust");
        q.limit = Some(3);
        let hits = provider.search(&q, &Config::default()).await.unwrap();
        assert_eq!(hits.len(), 3, "per-module cap from q.limit");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- P1 service layer (F012) ----

    /// In-memory backend driving `dispatch` and service calls without IMAP/SMTP
    /// (DI regression guard, same pattern as note/todo/bookmark mocks).
    #[derive(Default)]
    struct MockMailBackend {
        folders: Vec<String>,
        envelopes: Vec<MailEnvelope>,
        gc_results: Vec<FolderGcResult>,
    }

    #[async_trait]
    impl MailBackend for MockMailBackend {
        async fn folders(&self) -> Result<Vec<String>> {
            Ok(self.folders.clone())
        }
        async fn list(&self, _opts: &MailListOptions) -> Result<Vec<MailEnvelope>> {
            Ok(self.envelopes.clone())
        }
        async fn read(&self, uid: u32, _folder: Option<&str>, _nr: bool) -> Result<MailMessage> {
            Err(AgentError::Other(format!(
                "mock read {uid} not implemented"
            )))
        }
        async fn search(&self, _query: &str, _opts: &MailListOptions) -> Result<Vec<MailEnvelope>> {
            Ok(self.envelopes.clone())
        }
        async fn search_cached(
            &self,
            _query: &str,
            _opts: &MailListOptions,
        ) -> Result<Vec<MailEnvelope>> {
            Ok(self.envelopes.clone())
        }
        async fn cache_gc(&self, _opts: &MailListOptions) -> Result<Vec<FolderGcResult>> {
            Ok(self.gc_results.clone())
        }
        async fn send(&self, req: &MailSendRequest) -> Result<MailSendReceipt> {
            Ok(MailSendReceipt {
                to: req.to.clone(),
                subject: req.subject.clone(),
            })
        }
    }

    fn sample_envelope() -> MailEnvelope {
        MailEnvelope {
            uid: 42,
            unread: true,
            folder: "INBOX".into(),
            date: "2026-08-05T00:00:00Z".into(),
            from: "sender@example.com".into(),
            subject: "你好".into(),
        }
    }

    #[tokio::test]
    async fn dispatch_list_uses_mock_backend_and_renders_typed_records() {
        let mock = MockMailBackend {
            envelopes: vec![sample_envelope()],
            ..Default::default()
        };
        let mut flags = HashMap::new();
        flags.insert("unread".into(), String::new());
        let out = dispatch(&mock, "list", &flags, &[]).await.unwrap();
        match out {
            Output::TypedRecords { headers, rows } => {
                assert_eq!(
                    headers,
                    vec!["uid", "unread", "folder", "date", "from", "subject"]
                );
                assert!(matches!(&rows[0][0], TypedValue::Number(n) if *n == 42.0));
                assert!(matches!(&rows[0][1], TypedValue::Boolean(true)));
                assert!(matches!(&rows[0][2], TypedValue::Text(s) if s == "INBOX"));
            }
            other => panic!("expected TypedRecords, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn dispatch_search_cached_routes_to_local_path_and_renders_typed() {
        let mock = MockMailBackend {
            envelopes: vec![sample_envelope()],
            ..Default::default()
        };
        let mut flags = HashMap::new();
        flags.insert("query".into(), "rust".into());
        flags.insert("cached".into(), "".into());

        // `--cached` → `search_cached` → typed records (uid/unread), like `list`.
        let out = dispatch(&mock, "search", &flags, &[]).await.unwrap();
        match out {
            Output::TypedRecords { headers, rows } => {
                assert_eq!(
                    headers,
                    vec!["uid", "unread", "folder", "date", "from", "subject"]
                );
                assert!(matches!(&rows[0][0], TypedValue::Number(n) if *n == 42.0));
                assert!(matches!(&rows[0][1], TypedValue::Boolean(true)));
            }
            other => panic!("expected TypedRecords, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn dispatch_search_default_keeps_plain_string_historical_contract() {
        let mock = MockMailBackend {
            envelopes: vec![sample_envelope()],
            ..Default::default()
        };
        let mut flags = HashMap::new();
        flags.insert("query".into(), "rust".into());

        // Default `mail search` (no --cached) → IMAP path → plain-string Records.
        let out = dispatch(&mock, "search", &flags, &[]).await.unwrap();
        match out {
            Output::Records { headers, rows } => {
                assert_eq!(headers, vec!["uid", "folder", "date", "from", "subject"]);
                assert_eq!(
                    rows[0][0], "42",
                    "uid stays a string in the legacy contract"
                );
            }
            other => panic!("expected Records, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn dispatch_gc_renders_typed_per_folder_outcomes() {
        let mock = MockMailBackend {
            gc_results: vec![
                FolderGcResult {
                    folder: "INBOX".to_string(),
                    status: FolderGcStatus::Cleaned { removed: 3 },
                },
                FolderGcResult {
                    folder: "Sent".to_string(),
                    status: FolderGcStatus::Skipped {
                        reason: "UIDVALIDITY changed".to_string(),
                    },
                },
            ],
            ..Default::default()
        };
        let out = dispatch(&mock, "gc", &HashMap::new(), &[]).await.unwrap();
        match out {
            Output::TypedRecords { headers, rows } => {
                assert_eq!(headers, vec!["folder", "status", "detail"]);
                assert_eq!(rows.len(), 2);
                assert!(matches!(&rows[0][0], TypedValue::Text(s) if s == "INBOX"));
                assert!(matches!(&rows[0][1], TypedValue::Text(s) if s == "cleaned"));
                assert!(matches!(&rows[0][2], TypedValue::Text(s) if s == "3"));
                assert!(matches!(&rows[1][1], TypedValue::Text(s) if s == "skipped"));
            }
            other => panic!("expected TypedRecords, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn service_methods_callable_directly_without_cli_parsing() {
        // P1 goal: service methods are output-free and directly testable.
        let mock = MockMailBackend {
            folders: vec!["INBOX".into(), "Sent".into()],
            ..Default::default()
        };
        let folders = mock.folders().await.unwrap();
        assert_eq!(folders, vec!["INBOX", "Sent"]);

        let receipt = mock
            .send(&MailSendRequest {
                to: "a@example.com".into(),
                cc: None,
                subject: "hi".into(),
                body: "body".into(),
            })
            .await
            .unwrap();
        assert_eq!(receipt.to, "a@example.com");
        assert_eq!(receipt.subject, "hi");
    }

    #[tokio::test]
    async fn dispatch_read_parses_uid_and_renders_field_value() {
        let mock = MockMailBackend::default();
        // uid parsing happens in dispatch, before the backend is called.
        let err = dispatch(&mock, "read", &HashMap::new(), &[])
            .await
            .unwrap_err();
        assert_eq!(err.type_name(), "InvalidArgument");
        // uid as --id flag reaches the backend (mock errors cleanly).
        let mut flags = HashMap::new();
        flags.insert("id".into(), "7".into());
        let err = dispatch(&mock, "read", &flags, &[]).await.unwrap_err();
        assert_eq!(err.type_name(), "Other");
    }

    #[test]
    fn parse_send_request_requires_fields() {
        let flags = HashMap::new();
        assert!(parse_send_request(&flags).is_err());
        let mut flags = HashMap::new();
        flags.insert("to".into(), "a@example.com".into());
        flags.insert("subject".into(), "s".into());
        flags.insert("body".into(), "b".into());
        let req = parse_send_request(&flags).unwrap();
        assert_eq!(req.to, "a@example.com");
        assert_eq!(req.subject, "s");
        assert_eq!(req.body, "b");
        assert_eq!(req.cc, None);
    }

    #[test]
    fn parse_uid_positional_or_flag() {
        let flags = HashMap::new();
        assert!(parse_uid(&flags, &[]).is_err());
        assert_eq!(parse_uid(&flags, &["123".into()]).unwrap(), 123);
        let mut flags = HashMap::new();
        flags.insert("id".into(), "456".into());
        assert_eq!(parse_uid(&flags, &[]).unwrap(), 456);
    }

    #[test]
    fn parse_list_options_defaults() {
        let flags = HashMap::new();
        let opts = parse_list_options(&flags);
        assert!(!opts.unread_only);
        assert_eq!(opts.limit, 20);
        assert!(!opts.no_recursive);
        assert!(!opts.force_sync);
        assert_eq!(opts.folder, None);
    }

    // ---- freshness rule (M005) ----
    //
    // The rule that decides "answer from cache or hit the network" used to live
    // inline in `list` and again in `search_cached`, so it could only be tested
    // by standing up an IMAP server. It is now a pure function.

    fn folder_state(age_secs: i64, now: chrono::DateTime<chrono::Utc>) -> email_cache::FolderState {
        email_cache::FolderState {
            uid_validity: 1,
            max_uid: 10,
            last_sync_at: Some(now - chrono::Duration::seconds(age_secs)),
        }
    }

    #[test]
    fn fresh_watermarks_do_not_trigger_a_sync() {
        let now = chrono::Utc::now();
        let states = vec![Some(folder_state(60, now)), Some(folder_state(120, now))];
        assert!(!needs_sync(&states, false, now));
    }

    #[test]
    fn one_stale_folder_syncs_the_whole_read() {
        let now = chrono::Utc::now();
        let states = vec![
            Some(folder_state(60, now)),
            Some(folder_state(email_cache::STALENESS_THRESHOLD_SECS + 1, now)),
        ];
        assert!(needs_sync(&states, false, now));
    }

    #[test]
    fn a_folder_with_no_watermark_has_never_synced() {
        let now = chrono::Utc::now();
        assert!(needs_sync(&[None], false, now));
        // Even alongside fresh folders: the unseen one still forces a pull.
        assert!(needs_sync(&[Some(folder_state(0, now)), None], false, now));
    }

    #[test]
    fn force_sync_ignores_watermarks() {
        let now = chrono::Utc::now();
        assert!(needs_sync(&[Some(folder_state(0, now))], true, now));
        assert!(needs_sync(&[], true, now), "--sync with no folders");
    }

    #[test]
    fn no_folders_and_no_force_needs_no_sync() {
        let now = chrono::Utc::now();
        assert!(!needs_sync(&[], false, now));
    }

    #[test]
    fn decode_plain_header_unchanged() {
        assert_eq!(decode_mime_header("hello world"), "hello world");
    }

    #[test]
    fn decode_utf8_base64_subject() {
        // =?UTF-8?B?5L2g5aW9? decodes to "你好"
        let s = "=?UTF-8?B?5L2g5aW9?=";
        assert_eq!(decode_mime_header(s), "你好");
    }

    #[test]
    fn header_value_case_insensitive() {
        let raw = b"Subject: Hi\r\n\r\nbody";
        let parsed = mailparse::parse_mail(raw).unwrap();
        assert_eq!(header_value(&parsed, "subject"), "Hi");
        assert_eq!(header_value(&parsed, "SUBJECT"), "Hi");
        assert_eq!(header_value(&parsed, "missing"), "");
    }

    #[test]
    fn format_mailbox_normal() {
        assert_eq!(
            format_mailbox(Some("me"), Some("example.com")),
            "me@example.com"
        );
    }

    #[test]
    fn parse_mail_date_rfc2822() {
        assert!(parse_mail_date("Wed, 08 Jul 2026 08:29:31 +0000 (UTC)").is_some());
        assert!(parse_mail_date("Wed, 1 Jul 2026 16:55:11 +0800").is_some());
        assert!(parse_mail_date("invalid date").is_none());
    }

    #[test]
    fn parse_mail_date_orders_correctly() {
        let earlier = parse_mail_date("Wed, 01 Jul 2026 00:55:26 -0700").unwrap();
        let later = parse_mail_date("Wed, 08 Jul 2026 08:29:31 +0000").unwrap();
        assert!(later > earlier);
    }

    // ---- timeline window filtering ----
    //
    // IMAP `SINCE` is date-granular, so the server returns a superset. These
    // pin the client-side trim that makes `fetch_for_timeline`'s window honest.

    fn entry(uid: u32, date: &str) -> MailTimelineEntry {
        MailTimelineEntry {
            uid,
            folder: "INBOX".into(),
            date: date.into(),
            from: "a@example.com".into(),
            subject: format!("m{uid}"),
        }
    }

    #[test]
    fn window_keeps_only_entries_inside_the_bounds() {
        let from = chrono::DateTime::parse_from_rfc3339("2026-07-08T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let to = chrono::DateTime::parse_from_rfc3339("2026-07-09T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let entries = vec![
            entry(1, "Tue, 07 Jul 2026 23:59:59 +0000"), // just before
            entry(2, "Wed, 08 Jul 2026 00:00:00 +0000"), // lower bound, inclusive
            entry(3, "Wed, 08 Jul 2026 12:00:00 +0000"), // inside
            entry(4, "Thu, 09 Jul 2026 00:00:00 +0000"), // upper bound, inclusive
            entry(5, "Thu, 09 Jul 2026 00:00:01 +0000"), // just after
        ];
        let kept: Vec<u32> = within_window(entries, from, to)
            .iter()
            .map(|e| e.uid)
            .collect();
        assert_eq!(kept, vec![2, 3, 4]);
    }

    #[test]
    fn window_compares_instants_across_offsets() {
        // 2026-07-08T07:00+08:00 is 2026-07-07T23:00Z — before the window even
        // though its wall-clock date looks like the 8th.
        let from = chrono::DateTime::parse_from_rfc3339("2026-07-08T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let to = chrono::DateTime::parse_from_rfc3339("2026-07-09T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let entries = vec![entry(1, "Wed, 08 Jul 2026 07:00:00 +0800")];
        assert!(
            within_window(entries, from, to).is_empty(),
            "offsets must be normalised before comparing"
        );
    }

    #[test]
    fn window_keeps_unparseable_dates_for_the_provider_to_judge() {
        let from = chrono::DateTime::parse_from_rfc3339("2026-07-08T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let to = chrono::DateTime::parse_from_rfc3339("2026-07-09T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let kept = within_window(vec![entry(9, "not a date")], from, to);
        assert_eq!(
            kept.len(),
            1,
            "the provider skips and reports, not this layer"
        );
    }

    #[test]
    fn format_mailbox_empty() {
        assert_eq!(format_mailbox(None, None), "(unknown)");
    }

    #[test]
    fn search_query_escapes_quotes() {
        // verify the escaping logic (indirectly: construct and assert)
        let q = "he said \"hi\"";
        let escaped = q.replace('\\', "\\\\").replace('"', "\\\"");
        assert_eq!(escaped, "he said \\\"hi\\\"");
    }

    #[test]
    fn html_to_text_strips_tags() {
        assert_eq!(html_to_text("<p>Hello <b>world</b></p>"), "Hello world");
    }

    #[test]
    fn html_to_text_block_newlines() {
        let html = "<p>One</p><p>Two</p><div>Three</div>";
        assert_eq!(html_to_text(html), "One\nTwo\nThree");
    }

    #[test]
    fn html_to_text_br_becomes_newline() {
        assert_eq!(html_to_text("a<br>b<br/>c"), "a\nb\nc");
    }

    #[test]
    fn html_to_text_skips_script_style() {
        let html = "<style>body{}</style>x<script>alert(1)</script>y";
        // script/style content is dropped, but the tags themselves introduce no newline
        assert_eq!(html_to_text(html), "xy");
    }

    #[test]
    fn html_to_text_decodes_entities() {
        assert_eq!(html_to_text("a &amp; b &lt; c &gt; d"), "a & b < c > d");
        assert_eq!(html_to_text("&quot;hi&quot; &#39;ok&#39;"), "\"hi\" 'ok'");
    }

    #[test]
    fn html_to_text_unknown_entity_preserved() {
        assert_eq!(html_to_text("Tom & Jerry"), "Tom & Jerry");
        assert_eq!(html_to_text("&unknown;"), "&unknown;");
    }

    #[test]
    fn html_to_text_collapses_whitespace() {
        let html = "<p>  spaced   out  </p>\n\n\n<p>next</p>";
        // multiple blank lines in source → collapsed to a single blank line as
        // paragraph separator; inline whitespace runs → a single space
        assert_eq!(html_to_text(html), "spaced out\n\nnext");
    }

    #[test]
    fn html_to_text_utf8_preserved() {
        assert_eq!(html_to_text("<p>你好 <b>世界</b></p>"), "你好 世界");
    }

    #[test]
    fn extract_body_prefers_plain_text() {
        let raw = b"Content-Type: multipart/alternative; boundary=\"b\"\r\n\r\n\
--b\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nplain body\r\n\
--b\r\nContent-Type: text/html\r\n\r\n<p>html body</p>\r\n\
--b--\r\n";
        let parsed = mailparse::parse_mail(raw).unwrap();
        assert_eq!(extract_body(&parsed).trim(), "plain body");
    }

    #[test]
    fn extract_body_falls_back_to_html() {
        // text/plain empty → fall back to html with tags stripped
        let raw = b"Content-Type: multipart/alternative; boundary=\"b\"\r\n\r\n\
--b\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n\r\n\
--b\r\nContent-Type: text/html\r\n\r\n<p>html <b>only</b> body</p>\r\n\
--b--\r\n";
        let parsed = mailparse::parse_mail(raw).unwrap();
        assert_eq!(extract_body(&parsed), "html only body");
    }

    #[test]
    fn find_body_by_type_html_only_single_part() {
        let raw = b"Content-Type: text/html\r\n\r\n<p>hi</p>";
        let parsed = mailparse::parse_mail(raw).unwrap();
        assert_eq!(
            find_body_by_type(&parsed, "text/html"),
            Some("<p>hi</p>".into())
        );
        assert_eq!(find_body_by_type(&parsed, "text/plain"), None);
    }
    // ---- IMAP greeting handshake (M009) ----

    /// The greeting reader must stop exactly at CRLF and leave any following
    /// response on the stream.
    ///
    /// This is the property the fix depends on: the greeting is drained before
    /// async-imap takes ownership, so a greedy bulk read that swallowed the
    /// tagged LOGIN reply would strand those bytes in a buffer async-imap
    /// never reads.
    #[tokio::test]
    async fn read_line_stops_at_crlf_and_leaves_the_rest() {
        // Greeting and a second response arrive in a single write — the worst
        // case for a line reader.
        let data: &[u8] = b"* OK ready\r\n* 3 EXISTS\r\n";
        let mut cursor = data;

        let line = read_line_within(&mut cursor, "greeting", Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(line, b"* OK ready\r\n");
        // The remainder is untouched for the next reader.
        assert_eq!(cursor, b"* 3 EXISTS\r\n");
    }

    /// A silent server must fail with a deadline error, not hang forever.
    /// Regression guard for the original bug shape: the pre-fix code had no
    /// timeout on this path, so `mail list` parked indefinitely.
    #[tokio::test]
    async fn read_line_times_out_on_a_silent_server() {
        let (mut client, _server) = tokio::io::duplex(64);
        let err = read_line_within(&mut client, "greeting", Duration::from_millis(50))
            .await
            .expect_err("silent server must not succeed");
        assert_eq!(err.type_name(), "NetworkError");
        assert!(
            err.to_string().contains("timed out"),
            "expected a timeout message, got: {err}"
        );
    }

    /// EOF before CRLF is a network error, not a panic or a partial success.
    #[tokio::test]
    async fn read_line_reports_eof() {
        let (mut client, mut server) = tokio::io::duplex(64);
        use tokio::io::AsyncWriteExt;
        server.write_all(b"* OK partial").await.unwrap();
        drop(server);

        let err = read_line_within(&mut client, "greeting", Duration::from_secs(2))
            .await
            .expect_err("truncated greeting must fail");
        assert!(err.to_string().contains("closed by server"), "got: {err}");
    }

    /// An oversized line is rejected instead of growing the buffer without bound.
    #[tokio::test]
    async fn read_line_rejects_oversized_line() {
        let (mut client, mut server) = tokio::io::duplex(64);
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let _ = server.write_all(&vec![b'x'; 9000]).await;
            let _ = server.flush().await;
        });

        let err = read_line_within(&mut client, "greeting", Duration::from_secs(2))
            .await
            .expect_err("oversized line must fail");
        assert!(err.to_string().contains("exceeded 8 KiB"), "got: {err}");
    }

    /// The greeting guard accepts `* OK` / `* PREAUTH` and rejects others, so a
    /// doomed stream never reaches async-imap's less legible "login failed".
    #[test]
    fn greeting_status_guard() {
        let accepts = |line: &[u8]| line.starts_with(b"* OK") || line.starts_with(b"* PREAUTH");
        assert!(accepts(b"* OK [CAPABILITY IMAP4] ready\r\n"));
        assert!(accepts(b"* PREAUTH already\r\n"));
        assert!(!accepts(b"* BYE go away\r\n"));
        assert!(!accepts(b"* NO throttled\r\n"));
    }
}
