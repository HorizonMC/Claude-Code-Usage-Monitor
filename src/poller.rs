use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::ffi::c_void;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};

use crate::diagnose;
use crate::localization::Strings;
use crate::models::{AppUsageData, UsageData, UsageSection};

const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const MESSAGES_URL: &str = "https://api.anthropic.com/v1/messages";
const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const KIMI_USAGE_URL: &str = "https://api.kimi.com/coding/v1/usages";
/// Same Connect RPC the `cursor-agent` CLI's `/usage` panel calls (unary, JSON).
const GROK_USAGE_URL: &str =
    "https://api2.cursor.sh/aiserver.v1.DashboardService/GetCurrentPeriodUsage";
/// Refresh the cursor-agent token through the CLI once it is this close to expiry
/// (the CLI itself refreshes when under 5 minutes remain).
const GROK_TOKEN_REFRESH_MARGIN_SECS: i64 = 300;
/// Pause before each retry of a failed Grok usage request (so up to 3 attempts).
const GROK_RETRY_DELAYS: &[Duration] = &[Duration::from_secs(2), Duration::from_secs(5)];
const GROK_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const GROK_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Keep showing the last good Grok value this long after polls start failing.
const GROK_STALE_MAX: Duration = Duration::from_secs(2 * 60 * 60);
/// Always-on Grok failure log next to the exe (never contains tokens or headers).
const GROK_POLL_LOG_NAME: &str = "grok-poll.log";
const GROK_POLL_LOG_MAX_BYTES: u64 = 200 * 1024;
const ANTIGRAVITY_CREDENTIAL_TARGET: &str = "gemini:antigravity";
const ANTIGRAVITY_ENDPOINTS: &[&str] = &[
    "https://daily-cloudcode-pa.googleapis.com",
    "https://daily-cloudcode-pa.sandbox.googleapis.com",
    "https://cloudcode-pa.googleapis.com",
];
const CREATE_NO_WINDOW: u32 = 0x08000000;

const MODEL_FALLBACK_CHAIN: &[&str] = &["claude-3-haiku-20240307", "claude-haiku-4-5-20251001"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PollError {
    AuthRequired,
    NoCredentials,
    TokenExpired,
    RequestFailed,
}

/// A Grok poll as the widget should show it.
#[derive(Clone, Debug)]
pub enum GrokOutcome {
    Fresh(UsageData),
    /// The latest poll failed; this is the last good value (younger than GROK_STALE_MAX).
    Stale(UsageData),
    /// The endpoint answered but reports no planUsage for this account.
    Unavailable,
}

/// Why one Grok usage request failed. Only status codes and error kinds; never
/// tokens, headers or response bodies.
#[derive(Clone, Debug, PartialEq)]
enum GrokFetchError {
    NoCredentials,
    Auth(u16),
    /// Non-auth HTTP status plus the Connect error code, if the body had one.
    Status(u16, Option<String>),
    Transport(String),
    Parse(String),
    NoPlanUsage,
}

impl GrokFetchError {
    fn is_retryable(&self) -> bool {
        matches!(self, Self::Status(..) | Self::Transport(_) | Self::Parse(_))
    }

    fn describe(&self) -> String {
        match self {
            Self::NoCredentials => {
                "no-credentials (cursor-agent auth.json missing/unreadable)".to_string()
            }
            Self::Auth(code) => format!("auth status={code}"),
            Self::Status(code, Some(connect_code)) => {
                format!("http status={code} code={connect_code}")
            }
            Self::Status(code, None) => format!("http status={code}"),
            Self::Transport(detail) => format!("transport {detail}"),
            Self::Parse(detail) => format!("parse {detail}"),
            Self::NoPlanUsage => "no-plan-usage (response has no planUsage)".to_string(),
        }
    }

    fn poll_error(&self) -> PollError {
        match self {
            Self::NoCredentials => PollError::NoCredentials,
            Self::Auth(_) => PollError::AuthRequired,
            _ => PollError::RequestFailed,
        }
    }
}

#[derive(Default)]
struct GrokCache {
    last_good: Option<(UsageData, Instant)>,
    failing: bool,
}

static GROK_CACHE: Mutex<GrokCache> = Mutex::new(GrokCache {
    last_good: None,
    failing: false,
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialWatchMode {
    ActiveSource,
    AllSources,
    Antigravity,
}

pub type CredentialWatchSnapshot = Vec<String>;

#[derive(Deserialize)]
struct UsageResponse {
    five_hour: Option<UsageBucket>,
    seven_day: Option<UsageBucket>,
    #[serde(default)]
    limits: Vec<UsageLimitEntry>,
}

#[derive(Deserialize)]
struct UsageLimitEntry {
    kind: Option<String>,
    percent: Option<f64>,
    resets_at: Option<String>,
}

#[derive(Deserialize)]
struct UsageBucket {
    utilization: f64,
    resets_at: Option<String>,
}

#[derive(Deserialize)]
struct CodexAuthFile {
    tokens: Option<CodexTokenData>,
}

#[derive(Clone, Deserialize)]
struct CodexTokenData {
    access_token: String,
    account_id: Option<String>,
}

#[derive(Deserialize)]
struct CodexUsageResponse {
    rate_limit: Option<Option<Box<CodexRateLimitDetails>>>,
}

#[derive(Deserialize)]
struct CodexRateLimitDetails {
    primary_window: Option<Option<Box<CodexRateLimitWindow>>>,
    secondary_window: Option<Option<Box<CodexRateLimitWindow>>>,
}

#[derive(Deserialize)]
struct CodexRateLimitWindow {
    used_percent: f64,
    #[serde(default)]
    limit_window_seconds: Option<i64>,
    reset_at: i64,
}

#[derive(Deserialize)]
struct KimiAuthFile {
    access_token: String,
}

#[derive(Deserialize)]
struct KimiUsageResponse {
    usage: Option<KimiUsageBucket>,
    #[serde(default)]
    limits: Vec<KimiLimitEntry>,
}

#[derive(Deserialize)]
struct KimiUsageBucket {
    limit: String,
    #[serde(default)]
    used: Option<String>,
    #[serde(default)]
    reset_time: Option<String>,
}

#[derive(Deserialize)]
struct KimiLimitEntry {
    window: Option<KimiWindow>,
    detail: Option<KimiUsageBucket>,
}

#[derive(Deserialize)]
struct KimiWindow {
    duration: u64,
}

/// `auth.json` written by the `cursor-agent` CLI (the Grok Bot plan's login).
#[derive(Deserialize)]
struct CursorAuthFile {
    #[serde(rename = "accessToken", default)]
    access_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CursorPeriodUsageResponse {
    /// int64 epoch millis; proto JSON encodes it as a string.
    #[serde(default)]
    billing_cycle_end: Option<serde_json::Value>,
    plan_usage: Option<CursorPlanUsage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CursorPlanUsage {
    total_percent_used: Option<f64>,
    included_spend: Option<f64>,
    limit: Option<f64>,
}

#[derive(Deserialize)]
struct AntigravityAuthFile {
    token: AntigravityTokenData,
}

#[derive(Deserialize)]
struct AntigravityTokenData {
    access_token: String,
}

#[derive(Deserialize)]
struct AntigravityLoadResponse {
    #[serde(rename = "cloudaicompanionProject")]
    project: Option<String>,
    #[serde(rename = "currentTier", default)]
    current_tier: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct AntigravityModelsResponse {
    models: HashMap<String, AntigravityModelInfo>,
}

#[derive(Deserialize)]
struct AntigravityModelInfo {
    #[serde(rename = "quotaInfo")]
    quota_info: Option<AntigravityQuotaInfo>,
}

#[derive(Clone, Deserialize)]
struct AntigravityQuotaInfo {
    #[serde(rename = "remainingFraction")]
    remaining_fraction: Option<f64>,
    #[serde(rename = "resetTime")]
    reset_time: Option<String>,
}

#[derive(Deserialize)]
struct AntigravityQuotaSummaryResponse {
    groups: Option<Vec<AntigravityQuotaSummaryGroup>>,
}

#[derive(Deserialize)]
struct AntigravityQuotaSummaryGroup {
    #[serde(rename = "displayName")]
    display_name: Option<String>,
    description: Option<String>,
    buckets: Option<Vec<AntigravityQuotaSummaryBucket>>,
}

#[derive(Clone, Deserialize)]
struct AntigravityQuotaSummaryBucket {
    #[serde(rename = "bucketId")]
    bucket_id: Option<String>,
    #[serde(rename = "displayName")]
    display_name: Option<String>,
    window: Option<String>,
    #[serde(rename = "remainingFraction")]
    remaining_fraction: Option<f64>,
    #[serde(rename = "resetTime")]
    reset_time: Option<String>,
}

#[repr(C)]
struct CredentialW {
    flags: u32,
    type_: u32,
    target_name: *mut u16,
    comment: *mut u16,
    last_written: u64,
    credential_blob_size: u32,
    credential_blob: *mut u8,
    persist: u32,
    attribute_count: u32,
    attributes: *mut c_void,
    target_alias: *mut u16,
    user_name: *mut u16,
}

#[link(name = "Advapi32")]
extern "system" {
    fn CredReadW(
        target_name: *const u16,
        type_: u32,
        reserved_flags: u32,
        credential: *mut *mut CredentialW,
    ) -> i32;
    fn CredFree(buffer: *mut c_void);
}

pub fn poll(
    show_claude_code: bool,
    show_codex: bool,
    show_antigravity: bool,
    show_kimi: bool,
    show_grok: bool,
) -> Result<AppUsageData, PollError> {
    poll_with(
        show_claude_code,
        show_codex,
        show_antigravity,
        show_kimi,
        show_grok,
        poll_claude_code,
        poll_codex,
        poll_antigravity,
        poll_kimi,
        poll_grok,
    )
}

fn poll_with(
    show_claude_code: bool,
    show_codex: bool,
    show_antigravity: bool,
    show_kimi: bool,
    show_grok: bool,
    mut poll_claude_code: impl FnMut() -> Result<UsageData, PollError>,
    mut poll_codex: impl FnMut() -> Result<UsageData, PollError>,
    mut poll_antigravity: impl FnMut() -> Result<UsageData, PollError>,
    mut poll_kimi: impl FnMut() -> Result<UsageData, PollError>,
    mut poll_grok: impl FnMut() -> Result<GrokOutcome, PollError>,
) -> Result<AppUsageData, PollError> {
    let mut data = AppUsageData::default();
    let mut first_error = None;
    let active_provider_count = show_claude_code as u8
        + show_codex as u8
        + show_antigravity as u8
        + show_kimi as u8
        + show_grok as u8;

    if show_claude_code {
        match poll_claude_code() {
            Ok(claude_code) => data.claude_code = Some(claude_code),
            Err(error) => {
                if active_provider_count > 1 {
                    diagnose::log(format!("Claude Code usage poll failed: {error:?}"));
                }
                first_error.get_or_insert(error);
            }
        }
    }

    if show_codex {
        match poll_codex() {
            Ok(codex) => data.codex = Some(codex),
            Err(error) => {
                if active_provider_count > 1 {
                    diagnose::log(format!("Codex usage poll failed: {error:?}"));
                }
                first_error.get_or_insert(error);
            }
        }
    }

    if show_antigravity {
        match poll_antigravity() {
            Ok(antigravity) => data.antigravity = Some(antigravity),
            Err(error) => {
                if active_provider_count > 1 {
                    diagnose::log(format!("Antigravity usage poll failed: {error:?}"));
                }
                first_error.get_or_insert(error);
            }
        }
    }

    if show_kimi {
        match poll_kimi() {
            Ok(kimi) => data.kimi = Some(kimi),
            Err(error) => {
                if active_provider_count > 1 {
                    diagnose::log(format!("Kimi usage poll failed: {error:?}"));
                }
                first_error.get_or_insert(error);
            }
        }
    }

    if show_grok {
        match poll_grok() {
            Ok(GrokOutcome::Fresh(grok)) => data.grok = Some(grok),
            Ok(GrokOutcome::Stale(grok)) => {
                data.grok = Some(grok);
                data.grok_stale = true;
            }
            Ok(GrokOutcome::Unavailable) => data.grok_unavailable = true,
            Err(error) => {
                if active_provider_count > 1 {
                    diagnose::log(format!("Grok usage poll failed: {error:?}"));
                }
                first_error.get_or_insert(error);
            }
        }
    }

    if data.claude_code.is_none()
        && data.codex.is_none()
        && data.antigravity.is_none()
        && data.kimi.is_none()
        && data.grok.is_none()
        && !data.grok_unavailable
    {
        Err(first_error.unwrap_or(PollError::RequestFailed))
    } else {
        Ok(data)
    }
}

fn poll_claude_code() -> Result<UsageData, PollError> {
    diagnose::log("poll_claude_code: reading credentials");
    let creds = match read_first_credentials() {
        Some(c) => c,
        None => {
            diagnose::log("poll failed: no Claude credentials found");
            return Err(PollError::NoCredentials);
        }
    };
    diagnose::log("poll_claude_code: credentials found, checking expiry");

    let creds = refresh_or_fallback(creds)?;
    diagnose::log("poll_claude_code: fetching usage");

    fetch_usage_with_fallback(&creds.access_token)
}

fn poll_codex() -> Result<UsageData, PollError> {
    let creds = match read_codex_credentials() {
        Some(creds) => creds,
        None => {
            diagnose::log("Codex usage poll failed: no Codex credentials found");
            return Err(PollError::NoCredentials);
        }
    };

    match fetch_codex_usage(&creds.access_token, creds.account_id.as_deref()) {
        Ok(data) => Ok(data),
        Err(PollError::AuthRequired) => {
            cli_refresh_codex_token();
            let refreshed = read_codex_credentials().ok_or(PollError::TokenExpired)?;
            fetch_codex_usage(&refreshed.access_token, refreshed.account_id.as_deref())
        }
        Err(error) => Err(error),
    }
}

fn poll_antigravity() -> Result<UsageData, PollError> {
    let creds = match read_antigravity_credentials() {
        Some(creds) => creds,
        None => {
            diagnose::log("Antigravity usage poll failed: no Antigravity credentials found");
            return Err(PollError::NoCredentials);
        }
    };

    match fetch_antigravity_usage(&creds.access_token) {
        Ok(data) => Ok(data),
        Err(PollError::AuthRequired) => {
            cli_refresh_antigravity_token();
            let refreshed = read_antigravity_credentials().ok_or(PollError::TokenExpired)?;
            fetch_antigravity_usage(&refreshed.access_token)
        }
        Err(error) => Err(error),
    }
}

fn poll_kimi() -> Result<UsageData, PollError> {
    let creds = match read_kimi_credentials() {
        Some(creds) => creds,
        None => {
            diagnose::log("Kimi usage poll failed: no Kimi credentials found");
            return Err(PollError::NoCredentials);
        }
    };

    match fetch_kimi_usage(&creds.access_token) {
        Ok(data) => Ok(data),
        Err(PollError::AuthRequired) => {
            cli_refresh_kimi_token();
            let refreshed = read_kimi_credentials().ok_or(PollError::TokenExpired)?;
            fetch_kimi_usage(&refreshed.access_token)
        }
        Err(error) => Err(error),
    }
}

/// Grok Bot's plan is a Cursor plan: read the `cursor-agent` CLI's own login and
/// ask the same dashboard RPC its `/usage` panel uses. Token refresh is left to
/// the CLI (like Codex/Kimi), which rewrites its auth.json. Transient failures
/// are retried, then the last good value is served (marked stale) for up to
/// GROK_STALE_MAX so a single bad poll doesn't turn the slot into "!".
fn poll_grok() -> Result<GrokOutcome, PollError> {
    let result = fetch_grok_with_retries();
    let mut cache = GROK_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let was_failing = cache.failing;
    let outcome = grok_outcome(&mut cache, result.clone(), Instant::now());
    cache.failing = result.is_err();

    match (&result, &outcome) {
        (Ok(_), _) if was_failing => grok_poll_log("recovered: usage poll ok"),
        (Ok(_), _) => {}
        (Err(error), Ok(GrokOutcome::Stale(_))) => {
            let age_mins = cache
                .last_good
                .as_ref()
                .map(|(_, at)| at.elapsed().as_secs() / 60)
                .unwrap_or(0);
            grok_poll_log(&format!(
                "poll failed: {}; showing last good value ({age_mins}m old)",
                error.describe()
            ));
        }
        (Err(error), Ok(_)) => {
            grok_poll_log(&format!("poll failed: {}; showing n/a", error.describe()))
        }
        (Err(error), Err(_)) => grok_poll_log(&format!(
            "poll failed: {}; no recent good value, showing error",
            error.describe()
        )),
    }
    outcome
}

/// Decide what the Grok slot shows given this poll's result and the cache of
/// the last good value (updated on success).
fn grok_outcome(
    cache: &mut GrokCache,
    result: Result<UsageData, GrokFetchError>,
    now: Instant,
) -> Result<GrokOutcome, PollError> {
    match result {
        Ok(data) => {
            cache.last_good = Some((data.clone(), now));
            Ok(GrokOutcome::Fresh(data))
        }
        Err(error) => {
            let recent = cache
                .last_good
                .as_ref()
                .filter(|(_, at)| now.saturating_duration_since(*at) <= GROK_STALE_MAX)
                .map(|(data, _)| data.clone());
            match (recent, error) {
                (Some(data), _) => Ok(GrokOutcome::Stale(data)),
                (None, GrokFetchError::NoPlanUsage) => Ok(GrokOutcome::Unavailable),
                (None, error) => Err(error.poll_error()),
            }
        }
    }
}

fn fetch_grok_with_retries() -> Result<UsageData, GrokFetchError> {
    let mut attempt = 0;
    loop {
        match poll_grok_once() {
            Err(error) if error.is_retryable() && attempt < GROK_RETRY_DELAYS.len() => {
                grok_poll_log(&format!(
                    "attempt {} failed: {}; retrying",
                    attempt + 1,
                    error.describe()
                ));
                std::thread::sleep(GROK_RETRY_DELAYS[attempt]);
                attempt += 1;
            }
            other => return other,
        }
    }
}

fn poll_grok_once() -> Result<UsageData, GrokFetchError> {
    let token = match read_cursor_access_token() {
        Some(token) => token,
        None => {
            diagnose::log("Grok usage poll failed: no cursor-agent credentials found");
            return Err(GrokFetchError::NoCredentials);
        }
    };

    let token = if jwt_expires_within(&token, GROK_TOKEN_REFRESH_MARGIN_SECS) {
        diagnose::log("cursor-agent token expired or expiring soon; refreshing via CLI");
        cli_refresh_cursor_token();
        read_cursor_access_token().unwrap_or(token)
    } else {
        token
    };

    match fetch_grok_usage(&token) {
        Ok(data) => Ok(data),
        Err(GrokFetchError::Auth(_)) => {
            cli_refresh_cursor_token();
            let refreshed = read_cursor_access_token().ok_or(GrokFetchError::NoCredentials)?;
            fetch_grok_usage(&refreshed)
        }
        Err(error) => Err(error),
    }
}

/// Append one line to grok-poll.log next to the exe, rotating to `.log.1` at
/// GROK_POLL_LOG_MAX_BYTES. Callers must only pass error kinds and status codes.
fn grok_poll_log(message: &str) {
    diagnose::log(format!("grok: {message}"));
    let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(PathBuf::from))
    else {
        return;
    };
    let path = dir.join(GROK_POLL_LOG_NAME);
    if std::fs::metadata(&path)
        .map(|meta| meta.len() >= GROK_POLL_LOG_MAX_BYTES)
        .unwrap_or(false)
    {
        let _ = std::fs::rename(&path, dir.join(format!("{GROK_POLL_LOG_NAME}.1")));
    }
    let profile = std::env::args()
        .skip_while(|arg| arg != "--profile")
        .nth(1)
        .map(|name| {
            name.chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect::<String>()
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "default".to_string());
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(file, "{} [{profile}] {message}", local_timestamp());
    }
}

fn local_timestamp() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

/// Single-line, length-capped text for grok-poll.log.
fn grok_log_text(text: &str, max_chars: usize) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max_chars)
        .collect()
}

fn refresh_or_fallback(mut creds: Credentials) -> Result<Credentials, PollError> {
    loop {
        if !is_token_expired(creds.expires_at) {
            return Ok(creds);
        }

        let source = creds.source.clone();
        cli_refresh_token(&source);

        match read_credentials_from_source(&source) {
            Some(refreshed) if !is_token_expired(refreshed.expires_at) => return Ok(refreshed),
            Some(_) => diagnose::log(format!(
                "credentials from {source:?} still expired after refresh attempt"
            )),
            None => diagnose::log(format!(
                "credentials from {source:?} unavailable after refresh attempt"
            )),
        }

        match read_next_credentials_after(&source) {
            Some(next) => creds = next,
            None => return Err(PollError::TokenExpired),
        }
    }
}

/// Invoke the Claude CLI with a minimal prompt to force its internal
/// OAuth token refresh.
fn cli_refresh_token(source: &CredentialSource) {
    match source {
        CredentialSource::Windows(_) => cli_refresh_windows_token(),
        CredentialSource::Wsl { distro } => cli_refresh_wsl_token(distro),
    }
}

fn cli_refresh_windows_token() {
    if !cli_refresh_allowed(CliProvider::Claude) {
        return;
    }
    let claude_path = resolve_windows_claude_path();
    let is_cmd = claude_path.to_lowercase().ends_with(".cmd");
    diagnose::log(format!(
        "attempting Windows Claude token refresh via {claude_path}"
    ));

    // A bare `-p .` starts every configured MCP server (each one a node/bun
    // process holding hundreds of MB of commit) just to trigger a token
    // refresh. Point the CLI at an empty MCP config so only claude itself runs,
    // and don't leave a junk session behind.
    let mcp_config = empty_mcp_config_path();
    let mut args: Vec<&str> = vec!["-p", ".", "--no-session-persistence"];
    if let Some(path) = mcp_config.as_deref() {
        args.extend(["--strict-mcp-config", "--mcp-config", path]);
    }

    let mut cmd = if is_cmd {
        let mut c = Command::new("cmd.exe");
        c.arg("/c").arg(&claude_path).args(&args);
        c
    } else {
        let mut c = Command::new(&claude_path);
        c.args(&args);
        c
    };
    cmd.env_remove("CLAUDECODE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    run_tree_with_timeout(&mut cmd, CLI_REFRESH_TIMEOUT, "Windows Claude token refresh");
}

/// Path to a JSON file declaring zero MCP servers, written once per run into
/// the temp dir. Passed as a file (not inline JSON) so it survives cmd.exe
/// argument quoting.
fn empty_mcp_config_path() -> Option<String> {
    static PATH: OnceLock<Option<String>> = OnceLock::new();
    PATH.get_or_init(|| {
        let path = std::env::temp_dir().join("claude-code-usage-monitor-empty-mcp.json");
        match std::fs::write(&path, "{\"mcpServers\":{}}\n") {
            Ok(()) => Some(path.to_string_lossy().into_owned()),
            Err(error) => {
                diagnose::log_error("unable to write empty MCP config", error);
                None
            }
        }
    })
    .clone()
}

fn cli_refresh_wsl_token(distro: &str) {
    if !cli_refresh_allowed(CliProvider::Claude) {
        return;
    }
    diagnose::log(format!(
        "attempting WSL Claude token refresh in distro {distro}"
    ));
    let mut cmd = Command::new("wsl.exe");
    cmd.arg("-d")
        .arg(distro)
        .arg("--")
        .arg("bash")
        .arg("-lic")
        .arg("if command -v claude >/dev/null 2>&1; then claude -p .; elif [ -x \"$HOME/.local/bin/claude\" ]; then \"$HOME/.local/bin/claude\" -p .; else exit 127; fi")
        .env_remove("CLAUDECODE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    run_tree_with_timeout(&mut cmd, CLI_REFRESH_TIMEOUT, "WSL Claude token refresh");
}

fn cli_refresh_codex_token() {
    if !cli_refresh_allowed(CliProvider::Codex) {
        return;
    }
    let codex_path = resolve_windows_codex_path();
    let is_cmd = codex_path.to_lowercase().ends_with(".cmd");
    let is_ps1 = codex_path.to_lowercase().ends_with(".ps1");
    diagnose::log(format!(
        "attempting Windows Codex token refresh via {codex_path}"
    ));

    let args: &[&str] = &["exec", "."];

    let mut cmd = if is_cmd {
        let mut c = Command::new("cmd.exe");
        c.arg("/c").arg(&codex_path).args(args);
        c
    } else if is_ps1 {
        let mut c = Command::new("powershell.exe");
        c.arg("-NoProfile")
            .arg("-ExecutionPolicy")
            .arg("Bypass")
            .arg("-File")
            .arg(&codex_path)
            .args(args);
        c
    } else {
        let mut c = Command::new(&codex_path);
        c.args(args);
        c
    };
    cmd.creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    run_tree_with_timeout(&mut cmd, CLI_REFRESH_TIMEOUT, "Windows Codex token refresh");
}

fn cli_refresh_kimi_token() {
    if !cli_refresh_allowed(CliProvider::Kimi) {
        return;
    }
    let kimi_path = resolve_windows_kimi_path();
    let is_cmd = kimi_path.to_lowercase().ends_with(".cmd");
    diagnose::log(format!(
        "attempting Windows Kimi token refresh via {kimi_path}"
    ));

    let args: &[&str] = &["-p", "."];

    let mut cmd = if is_cmd {
        let mut c = Command::new("cmd.exe");
        c.arg("/c").arg(&kimi_path).args(args);
        c
    } else {
        let mut c = Command::new(&kimi_path);
        c.args(args);
        c
    };
    cmd.creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    run_tree_with_timeout(&mut cmd, CLI_REFRESH_TIMEOUT, "Windows Kimi token refresh");
}

/// `cursor-agent status` makes an authenticated API call, which makes the CLI
/// exchange its stored key for a fresh access token and persist it to auth.json.
fn cli_refresh_cursor_token() {
    if !cli_refresh_allowed(CliProvider::Cursor) {
        return;
    }
    let agent_path = resolve_windows_cursor_agent_path();
    let lower = agent_path.to_lowercase();
    diagnose::log(format!(
        "attempting cursor-agent token refresh via {agent_path}"
    ));

    let args: &[&str] = &["status"];

    let mut cmd = if lower.ends_with(".cmd") {
        let mut c = Command::new("cmd.exe");
        c.arg("/c").arg(&agent_path).args(args);
        c
    } else if lower.ends_with(".ps1") {
        let mut c = Command::new("powershell.exe");
        c.arg("-NoProfile")
            .arg("-ExecutionPolicy")
            .arg("Bypass")
            .arg("-File")
            .arg(&agent_path)
            .args(args);
        c
    } else {
        let mut c = Command::new(&agent_path);
        c.args(args);
        c
    };
    cmd.creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    run_tree_with_timeout(&mut cmd, CLI_REFRESH_TIMEOUT, "cursor-agent token refresh");
}

/// The Antigravity access token lives about an hour and only `agy` refreshes it.
/// `agy models` makes an authenticated call (no quota used), so agy refreshes the
/// token and writes it back to the "gemini:antigravity" credential.
fn cli_refresh_antigravity_token() {
    if !cli_refresh_allowed(CliProvider::Antigravity) {
        return;
    }
    let agy_path = resolve_windows_agy_path();
    diagnose::log(format!(
        "attempting Antigravity token refresh via {agy_path}"
    ));

    let mut cmd = if agy_path.to_lowercase().ends_with(".cmd") {
        let mut c = Command::new("cmd.exe");
        c.arg("/c").arg(&agy_path).arg("models");
        c
    } else {
        let mut c = Command::new(&agy_path);
        c.arg("models");
        c
    };
    cmd.creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    run_tree_with_timeout(&mut cmd, CLI_REFRESH_TIMEOUT, "Antigravity token refresh");
}

/// Spawn a command and wait up to `timeout` for it to finish.
/// Returns None if the process fails to start or exceeds the deadline.
fn run_with_timeout(cmd: &mut Command, timeout: Duration) -> Option<std::process::Output> {
    let mut child = cmd.spawn().ok()?;
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().ok(),
            Ok(None) => {
                if start.elapsed() > timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(_) => return None,
        }
    }
}

/// How long a CLI-driven token refresh may run before its whole process tree
/// is killed. Claude Code on a busy machine can take 20+ seconds just to start.
const CLI_REFRESH_TIMEOUT: Duration = Duration::from_secs(45);

/// Minimum gap between two CLI refresh attempts for the same provider. A refresh
/// that did not help within this window will not help when retried 5 seconds
/// later either — retrying only stacks up CLI processes.
const CLI_REFRESH_MIN_GAP: Duration = Duration::from_secs(120);

/// How long a `<cli> --version` probe may take while resolving a CLI path.
const CLI_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum CliProvider {
    Claude,
    Codex,
    Kimi,
    Cursor,
    Antigravity,
}

/// Rate-limit CLI refresh attempts per provider. Returns `false` (and logs)
/// when the previous attempt for this provider was too recent.
fn cli_refresh_allowed(provider: CliProvider) -> bool {
    static LAST_ATTEMPT: OnceLock<Mutex<HashMap<CliProvider, Instant>>> = OnceLock::new();
    let map = LAST_ATTEMPT.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = Instant::now();
    if let Some(last) = map.get(&provider) {
        let elapsed = now.duration_since(*last);
        if elapsed < CLI_REFRESH_MIN_GAP {
            diagnose::log(format!(
                "{provider:?} CLI token refresh skipped: last attempt was {}s ago",
                elapsed.as_secs()
            ));
            return false;
        }
    }
    map.insert(provider, now);
    true
}

/// Owned job-object handle; closing it kills every process still inside.
struct JobHandle(HANDLE);

impl Drop for JobHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn create_kill_on_close_job() -> Option<JobHandle> {
    unsafe {
        let job = CreateJobObjectW(None, PCWSTR::null()).ok()?;
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let result = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if result.is_err() {
            let _ = CloseHandle(job);
            return None;
        }
        Some(JobHandle(job))
    }
}

/// Spawn `cmd` inside a kill-on-close job object and wait up to `timeout`.
///
/// The CLIs are launched through `cmd.exe /c foo.cmd`, so killing the child we
/// spawned only kills the shell and leaves `claude.exe` (plus every MCP server
/// it started) running as an orphan. The job object ties the entire tree to
/// this call: it dies on timeout, and anything left over dies when the job
/// handle is dropped.
fn run_tree_with_timeout(
    cmd: &mut Command,
    timeout: Duration,
    label: &str,
) -> Option<std::process::ExitStatus> {
    let job = create_kill_on_close_job();
    if job.is_none() {
        diagnose::log(format!("{label}: job object unavailable, relying on taskkill /T"));
    }

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => {
            diagnose::log_error(&format!("unable to spawn {label}"), error);
            return None;
        }
    };
    if let Some(job) = job.as_ref() {
        unsafe {
            if let Err(error) = AssignProcessToJobObject(job.0, HANDLE(child.as_raw_handle())) {
                diagnose::log(format!("{label}: AssignProcessToJobObject failed: {error}"));
            }
        }
    }

    let pid = child.id();
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                diagnose::log(format!(
                    "{label}: finished in {}s ({status})",
                    start.elapsed().as_secs()
                ));
                return Some(status);
            }
            Ok(None) if start.elapsed() > timeout => {
                diagnose::log(format!(
                    "{label}: timed out after {}s, killing process tree pid={pid}",
                    timeout.as_secs()
                ));
                kill_process_tree(job.as_ref(), pid);
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(250)),
            Err(_) => return None,
        }
    }
}

fn kill_process_tree(job: Option<&JobHandle>, pid: u32) {
    if let Some(job) = job {
        unsafe {
            let _ = TerminateJobObject(job.0, 1);
        }
    }
    // Fallback for the (tiny) window where cmd.exe spawned its child before
    // the job assignment landed, or when job assignment failed outright.
    let _ = Command::new("taskkill.exe")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Find the first of `names` that answers `--version`, then fall back to
/// `where.exe`, then to `fallback`. Each probe is bounded by a timeout and
/// the answer is cached for the life of the process — every poll used to
/// re-spawn `claude --version`, `codex --version` and `kimi --version`.
fn resolve_cli_path(cache: &'static OnceLock<String>, names: &[&str], fallback: &str) -> String {
    cache
        .get_or_init(|| {
            for name in names {
                let mut probe = Command::new(name);
                probe
                    .arg("--version")
                    .creation_flags(CREATE_NO_WINDOW)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
                if run_tree_with_timeout(&mut probe, CLI_PROBE_TIMEOUT, "CLI version probe")
                    .is_some()
                {
                    return name.to_string();
                }
            }

            for name in names {
                let mut probe = Command::new("where.exe");
                probe
                    .arg(name)
                    .creation_flags(CREATE_NO_WINDOW)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::null());
                if let Some(output) = run_with_timeout(&mut probe, CLI_PROBE_TIMEOUT) {
                    if output.status.success() {
                        let stdout = String::from_utf8_lossy(&output.stdout);
                        if let Some(first_line) = stdout.lines().next() {
                            let path = first_line.trim().to_string();
                            if !path.is_empty() {
                                return path;
                            }
                        }
                    }
                }
            }

            fallback.to_string()
        })
        .clone()
}

/// Resolve the full path to the `claude` CLI executable.
fn resolve_windows_claude_path() -> String {
    static CACHE: OnceLock<String> = OnceLock::new();
    resolve_cli_path(&CACHE, &["claude.cmd", "claude"], "claude.cmd")
}

fn resolve_windows_codex_path() -> String {
    static CACHE: OnceLock<String> = OnceLock::new();
    resolve_cli_path(
        &CACHE,
        &["codex.cmd", "codex.ps1", "codex.exe", "codex"],
        "codex.cmd",
    )
}

fn resolve_windows_kimi_path() -> String {
    static CACHE: OnceLock<String> = OnceLock::new();
    resolve_cli_path(&CACHE, &["kimi.exe", "kimi.cmd", "kimi"], "kimi.exe")
}

/// The cursor-agent installer puts its launcher in %LOCALAPPDATA%\cursor-agent;
/// use that directly, else search PATH like the other CLIs.
fn resolve_windows_cursor_agent_path() -> String {
    static CACHE: OnceLock<String> = OnceLock::new();
    if let Some(local) = dirs::data_local_dir() {
        let launcher = local.join("cursor-agent").join("cursor-agent.cmd");
        if launcher.is_file() {
            return launcher.to_string_lossy().into_owned();
        }
    }
    resolve_cli_path(
        &CACHE,
        &["cursor-agent.cmd", "cursor-agent"],
        "cursor-agent.cmd",
    )
}

/// The agy installer puts the binary in %LOCALAPPDATA%gyin; use that
/// directly, else search PATH like the other CLIs.
fn resolve_windows_agy_path() -> String {
    static CACHE: OnceLock<String> = OnceLock::new();
    if let Some(local) = dirs::data_local_dir() {
        let exe = local.join("agy").join("bin").join("agy.exe");
        if exe.is_file() {
            return exe.to_string_lossy().into_owned();
        }
    }
    resolve_cli_path(&CACHE, &["agy.exe", "agy.cmd", "agy"], "agy.exe")
}

/// Result of [`claude_account_email_cached`].
pub enum ProfileEmail {
    /// The token's owner, as reported by the profile API.
    Known(String),
    /// First lookup still in flight; `on_change` fires when it lands.
    Pending,
    /// No token, or the lookup failed before ever succeeding.
    Unavailable,
}

/// Email of the account that owns this instance's Claude OAuth token, from the
/// profile API (.claude.json's oauthAccount can describe a different login than
/// the token in use). Never blocks: returns the last known email and refreshes
/// in the background hourly, when the token changes, or 5 min after a failure.
/// `on_change` runs on the background thread whenever the email changes, so the
/// caller can repaint instead of waiting for the next usage poll.
pub fn claude_account_email_cached(on_change: fn()) -> ProfileEmail {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use std::time::Instant;
    struct Profile {
        token: String,
        checked: Instant,
        ok: bool,
        email: Option<String>,
    }
    static PROFILE: Mutex<Option<Profile>> = Mutex::new(None);
    static IN_FLIGHT: AtomicBool = AtomicBool::new(false);

    let Some(token) = read_windows_credentials().map(|c| c.access_token) else {
        return ProfileEmail::Unavailable;
    };
    let Ok(guard) = PROFILE.lock() else {
        return ProfileEmail::Unavailable;
    };
    let result = match guard.as_ref() {
        None => ProfileEmail::Pending,
        Some(Profile { email: Some(email), .. }) => ProfileEmail::Known(email.clone()),
        Some(_) => ProfileEmail::Unavailable,
    };
    let stale = match guard.as_ref() {
        None => true,
        Some(p) => {
            let max_age = Duration::from_secs(if p.ok { 3600 } else { 300 });
            p.token != token || p.checked.elapsed() >= max_age
        }
    };
    drop(guard);

    if stale && !IN_FLIGHT.swap(true, Ordering::SeqCst) {
        std::thread::spawn(move || {
            let fetched = fetch_claude_profile_email(&token);
            let mut changed = false;
            if let Ok(mut guard) = PROFILE.lock() {
                let previous = guard.as_ref().and_then(|p| p.email.clone());
                let email = fetched.clone().or(previous.clone());
                changed = guard.is_none() || email != previous;
                *guard = Some(Profile {
                    ok: fetched.is_some(),
                    email,
                    token,
                    checked: Instant::now(),
                });
            }
            IN_FLIGHT.store(false, Ordering::SeqCst);
            if changed {
                on_change();
            }
        });
    }
    result
}

fn fetch_claude_profile_email(token: &str) -> Option<String> {
    let response = build_agent()
        .ok()?
        .get("https://api.anthropic.com/api/oauth/profile")
        .set("Authorization", &format!("Bearer {token}"))
        .set("anthropic-beta", "oauth-2025-04-20")
        .call();
    let body: serde_json::Value = match response {
        Ok(resp) => resp.into_json().ok()?,
        Err(error) => {
            if diagnose::is_enabled() {
                diagnose::log(format!("claude profile lookup failed: {error}"));
            }
            return None;
        }
    };
    body["account"]["email_address"]
        .as_str()
        .or_else(|| body["account"]["email"].as_str())
        .map(str::to_string)
}

fn build_agent() -> Result<ureq::Agent, PollError> {
    let tls = native_tls::TlsConnector::new().map_err(|_| PollError::RequestFailed)?;
    Ok(ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(30))
        .tls_connector(std::sync::Arc::new(tls))
        .build())
}

pub fn credential_watch_snapshot(mode: CredentialWatchMode) -> CredentialWatchSnapshot {
    if mode == CredentialWatchMode::Antigravity {
        return vec![antigravity_credential_watch_signature()];
    }

    let sources = match mode {
        CredentialWatchMode::ActiveSource => read_first_credentials()
            .map(|creds| vec![creds.source])
            .unwrap_or_else(all_known_credential_sources),
        CredentialWatchMode::AllSources => all_known_credential_sources(),
        CredentialWatchMode::Antigravity => unreachable!(),
    };

    let mut snapshot: CredentialWatchSnapshot = sources
        .into_iter()
        .filter_map(|source| credential_watch_signature(&source))
        .collect();
    snapshot.sort();
    snapshot.dedup();
    snapshot
}

fn all_known_credential_sources() -> Vec<CredentialSource> {
    let mut sources = Vec::new();
    if let Some(source) = windows_credential_source() {
        sources.push(source);
    }
    for distro in list_wsl_distros() {
        sources.push(CredentialSource::Wsl { distro });
    }
    sources
}

fn windows_credential_source() -> Option<CredentialSource> {
    // `--claude-config-dir` (exported as CLAUDE_CONFIG_DIR) pins this instance to one account.
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR") {
        return Some(CredentialSource::Windows(
            PathBuf::from(dir).join(".credentials.json"),
        ));
    }
    let home = dirs::home_dir()?;
    Some(CredentialSource::Windows(
        home.join(".claude").join(".credentials.json"),
    ))
}

fn credential_watch_signature(source: &CredentialSource) -> Option<String> {
    match source {
        CredentialSource::Windows(path) => Some(windows_credential_watch_signature(path)),
        CredentialSource::Wsl { distro } => wsl_credential_watch_signature(distro),
    }
}

fn windows_credential_watch_signature(path: &PathBuf) -> String {
    let key = format!("win:{}", path.display());
    match std::fs::metadata(path) {
        Ok(metadata) => {
            let modified = metadata
                .modified()
                .ok()
                .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
                .map(|value| value.as_secs())
                .unwrap_or(0);
            format!("{key}|present|{}|{modified}", metadata.len())
        }
        Err(_) => format!("{key}|missing"),
    }
}

fn wsl_credential_watch_signature(distro: &str) -> Option<String> {
    let output = run_with_timeout(
        Command::new("wsl.exe")
            .arg("-d")
            .arg(distro)
            .arg("--")
            .arg("sh")
            .arg("-lc")
            .arg(
                "if [ -f ~/.claude/.credentials.json ]; then \
                 stat -c 'present|%s|%Y' ~/.claude/.credentials.json; \
                 else echo missing; fi",
            )
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null()),
        Duration::from_secs(5),
    )?;

    let state = if output.status.success() {
        decode_wsl_text(&output.stdout).trim().to_string()
    } else {
        format!("status-{}", output.status)
    };

    Some(format!("wsl:{distro}|{state}"))
}

fn fetch_usage_with_fallback(token: &str) -> Result<UsageData, PollError> {
    diagnose::log("fetch_usage_with_fallback: trying usage endpoint");
    // Try the dedicated usage endpoint first
    match try_usage_endpoint(token)? {
        Some(data) => {
            // If reset timers are missing, fill them in from the Messages API
            if data.session.resets_at.is_none() || data.weekly.resets_at.is_none() {
                if let Ok(fallback) = fetch_usage_via_messages(token) {
                    let mut merged = data;
                    if merged.session.resets_at.is_none() {
                        merged.session.resets_at = fallback.session.resets_at;
                    }
                    if merged.weekly.resets_at.is_none() {
                        merged.weekly.resets_at = fallback.weekly.resets_at;
                    }
                    return Ok(merged);
                }
            }
            return Ok(data);
        }
        None => {}
    }

    // Fall back to Messages API with rate limit headers
    let result = fetch_usage_via_messages(token);
    if result.is_err() {
        diagnose::log("usage endpoint and Messages API fallback both failed");
    }
    result
}

fn try_usage_endpoint(token: &str) -> Result<Option<UsageData>, PollError> {
    diagnose::log("try_usage_endpoint: building agent");
    let agent = build_agent()?;
    diagnose::log("try_usage_endpoint: agent built");

    diagnose::log("try_usage_endpoint: sending request");
    let resp = match agent
        .get(USAGE_URL)
        .set("Authorization", &format!("Bearer {token}"))
        .set("anthropic-beta", "oauth-2025-04-20")
        .call()
    {
        Ok(resp) => {
            diagnose::log(format!("try_usage_endpoint: response status {}", resp.status()));
            resp
        }
        Err(ureq::Error::Status(code, _)) => {
            diagnose::log(format!("try_usage_endpoint: error status {code}"));
            if code == 401 || code == 403 {
                diagnose::log(format!(
                    "usage endpoint returned auth error status {code}; re-login required"
                ));
                return Err(PollError::AuthRequired);
            }
            return Ok(None);
        }
        Err(error) => {
            diagnose::log_error("try_usage_endpoint: request failed", error);
            return Ok(None);
        }
    };

    diagnose::log("try_usage_endpoint: reading JSON");
    let response: UsageResponse = match resp.into_json() {
        Ok(response) => {
            diagnose::log("try_usage_endpoint: JSON parsed");
            response
        }
        Err(error) => {
            diagnose::log_error("try_usage_endpoint: JSON parse failed", error);
            return Ok(None);
        }
    };
    let mut data = UsageData::default();

    if let Some(bucket) = &response.five_hour {
        data.session.percentage = bucket.utilization;
        data.session.resets_at = parse_iso8601(bucket.resets_at.as_deref());
    }

    if let Some(bucket) = &response.seven_day {
        data.weekly.percentage = bucket.utilization;
        data.weekly.resets_at = parse_iso8601(bucket.resets_at.as_deref());
    }

    // Model-scoped weekly cap (e.g. Fable) — separate from the overall weekly
    if let Some(entry) = response
        .limits
        .iter()
        .find(|entry| entry.kind.as_deref() == Some("weekly_scoped"))
    {
        data.model_weekly = Some(UsageSection {
            percentage: entry.percent.unwrap_or(0.0),
            resets_at: parse_iso8601(entry.resets_at.as_deref()),
        });
    }

    Ok(Some(data))
}

fn fetch_usage_via_messages(token: &str) -> Result<UsageData, PollError> {
    let agent = build_agent()?;

    for model in MODEL_FALLBACK_CHAIN {
        let body = serde_json::json!({
            "model": model,
            "max_tokens": 1,
            "messages": [{"role": "user", "content": "."}]
        });

        let response = match agent
            .post(MESSAGES_URL)
            .set("Authorization", &format!("Bearer {token}"))
            .set("anthropic-version", "2023-06-01")
            .set("anthropic-beta", "oauth-2025-04-20")
            .send_json(&body)
        {
            Ok(resp) => resp,
            Err(ureq::Error::Status(code, _)) if code == 401 || code == 403 => {
                diagnose::log(format!(
                    "messages endpoint returned auth error status {code}; re-login required"
                ));
                return Err(PollError::AuthRequired);
            }
            Err(ureq::Error::Status(_code, resp)) => resp,
            Err(_) => continue,
        };

        let h5 = response.header("anthropic-ratelimit-unified-5h-utilization");
        let h7 = response.header("anthropic-ratelimit-unified-7d-utilization");
        let hs = response.header("anthropic-ratelimit-unified-status");

        if h5.is_some() || h7.is_some() || hs.is_some() {
            return Ok(parse_rate_limit_headers(&response));
        }
    }

    Err(PollError::RequestFailed)
}

fn parse_rate_limit_headers(response: &ureq::Response) -> UsageData {
    let mut data = UsageData::default();

    data.session.percentage =
        get_header_f64(response, "anthropic-ratelimit-unified-5h-utilization") * 100.0;
    data.session.resets_at = unix_to_system_time(get_header_i64(
        response,
        "anthropic-ratelimit-unified-5h-reset",
    ));

    data.weekly.percentage =
        get_header_f64(response, "anthropic-ratelimit-unified-7d-utilization") * 100.0;
    data.weekly.resets_at = unix_to_system_time(get_header_i64(
        response,
        "anthropic-ratelimit-unified-7d-reset",
    ));

    let overall_reset = get_header_i64(response, "anthropic-ratelimit-unified-reset");

    if data.session.percentage == 0.0 && data.weekly.percentage == 0.0 {
        let status = response.header("anthropic-ratelimit-unified-status");
        if status == Some("rejected") {
            let claim = response.header("anthropic-ratelimit-unified-representative-claim");
            match claim {
                Some("five_hour") => data.session.percentage = 100.0,
                Some("seven_day") => data.weekly.percentage = 100.0,
                _ => {}
            }
        }

        if data.session.resets_at.is_none() && overall_reset.is_some() {
            data.session.resets_at = unix_to_system_time(overall_reset);
        }
    }

    data
}

fn fetch_codex_usage(token: &str, account_id: Option<&str>) -> Result<UsageData, PollError> {
    let agent = build_agent()?;
    let mut request = agent
        .get(CODEX_USAGE_URL)
        .set("Authorization", &format!("Bearer {token}"))
        .set("User-Agent", "codex-cli");

    if let Some(account_id) = account_id.filter(|value| !value.is_empty()) {
        request = request.set("ChatGPT-Account-Id", account_id);
    }

    let resp = match request.call() {
        Ok(resp) => resp,
        Err(ureq::Error::Status(code, _)) if code == 401 || code == 403 => {
            diagnose::log(format!(
                "Codex usage endpoint returned auth error status {code}; refresh required"
            ));
            return Err(PollError::AuthRequired);
        }
        Err(error) => {
            diagnose::log_error("Codex usage endpoint request failed", error);
            return Err(PollError::RequestFailed);
        }
    };

    let response: CodexUsageResponse = match resp.into_json() {
        Ok(response) => response,
        Err(error) => {
            diagnose::log_error("unable to parse Codex usage response", error);
            return Err(PollError::RequestFailed);
        }
    };

    codex_usage_from_response(response).ok_or(PollError::RequestFailed)
}

// Some plans (e.g. prolite) expose only a weekly window, delivered as
// primary_window; classify by window length rather than by position.
const CODEX_WEEKLY_THRESHOLD_SECS: i64 = 2 * 86_400;

fn codex_usage_from_response(response: CodexUsageResponse) -> Option<UsageData> {
    let details = *response.rate_limit.flatten()?;
    let mut data = UsageData::default();

    let windows = [
        (details.primary_window.flatten(), false),
        (details.secondary_window.flatten(), true),
    ];
    for (window, legacy_is_weekly) in windows {
        let Some(window) = window else { continue };
        let is_weekly = match window.limit_window_seconds {
            Some(secs) => secs >= CODEX_WEEKLY_THRESHOLD_SECS,
            None => legacy_is_weekly,
        };
        let section = codex_section_from_window(&window);
        if is_weekly {
            data.weekly = section;
        } else {
            data.session = section;
        }
    }

    Some(data)
}

fn codex_section_from_window(window: &CodexRateLimitWindow) -> UsageSection {
    UsageSection {
        percentage: window.used_percent,
        resets_at: unix_to_system_time(Some(window.reset_at)),
    }
}

fn fetch_kimi_usage(token: &str) -> Result<UsageData, PollError> {
    let agent = build_agent()?;

    let resp = match agent
        .get(KIMI_USAGE_URL)
        .set("Authorization", &format!("Bearer {token}"))
        .call()
    {
        Ok(resp) => resp,
        Err(ureq::Error::Status(code, _)) if code == 401 || code == 403 => {
            diagnose::log(format!(
                "Kimi usage endpoint returned auth error status {code}; refresh required"
            ));
            return Err(PollError::AuthRequired);
        }
        Err(error) => {
            diagnose::log_error("Kimi usage endpoint request failed", error);
            return Err(PollError::RequestFailed);
        }
    };

    let response: KimiUsageResponse = match resp.into_json() {
        Ok(response) => response,
        Err(error) => {
            diagnose::log_error("unable to parse Kimi usage response", error);
            return Err(PollError::RequestFailed);
        }
    };

    kimi_usage_from_response(response).ok_or(PollError::RequestFailed)
}

fn grok_agent() -> Result<ureq::Agent, GrokFetchError> {
    let tls = native_tls::TlsConnector::new().map_err(|error| {
        GrokFetchError::Transport(grok_log_text(&format!("tls init: {error}"), 200))
    })?;
    Ok(ureq::AgentBuilder::new()
        .timeout_connect(GROK_CONNECT_TIMEOUT)
        .timeout(GROK_REQUEST_TIMEOUT)
        .tls_connector(std::sync::Arc::new(tls))
        .build())
}

fn fetch_grok_usage(token: &str) -> Result<UsageData, GrokFetchError> {
    let agent = grok_agent()?;

    let resp = match agent
        .post(GROK_USAGE_URL)
        .set("Authorization", &format!("Bearer {token}"))
        .set("Content-Type", "application/json")
        .set("Connect-Protocol-Version", "1")
        .set("x-cursor-client-type", "cli")
        .send_string("{}")
    {
        Ok(resp) => resp,
        Err(ureq::Error::Status(code, _)) if code == 401 || code == 403 => {
            diagnose::log(format!(
                "Grok usage endpoint returned auth error status {code}; refresh required"
            ));
            return Err(GrokFetchError::Auth(code));
        }
        Err(ureq::Error::Status(code, resp)) => {
            diagnose::log(format!("Grok usage endpoint returned status {code}"));
            return Err(GrokFetchError::Status(code, connect_error_code(resp)));
        }
        Err(ureq::Error::Transport(transport)) => {
            diagnose::log_error("Grok usage endpoint request failed", &transport);
            return Err(GrokFetchError::Transport(describe_transport(&transport)));
        }
    };

    let response: CursorPeriodUsageResponse = match resp.into_json() {
        Ok(response) => response,
        Err(error) => {
            diagnose::log_error("unable to parse Grok usage response", &error);
            return Err(GrokFetchError::Parse(grok_log_text(
                &error.to_string(),
                200,
            )));
        }
    };

    grok_usage_from_response(response).ok_or_else(|| {
        diagnose::log("Grok usage response has no planUsage (plan not supported)");
        GrokFetchError::NoPlanUsage
    })
}

/// Transport error kind and message (no URL, headers or body).
fn describe_transport(transport: &ureq::Transport) -> String {
    let mut detail = transport.kind().to_string();
    if let Some(message) = transport.message() {
        detail.push_str(": ");
        detail.push_str(message);
    }
    if let Some(source) = std::error::Error::source(transport) {
        detail.push_str(" (");
        detail.push_str(&source.to_string());
        detail.push(')');
    }
    grok_log_text(&detail, 200)
}

/// Connect error bodies look like `{"code":"unavailable","message":...}`; keep
/// only the short, well-formed code.
fn connect_error_code(resp: ureq::Response) -> Option<String> {
    let body = resp.into_string().ok()?;
    let value: serde_json::Value = serde_json::from_str(&body).ok()?;
    let code = value.get("code")?.as_str()?;
    (code.len() <= 40 && code.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .then(|| code.to_string())
}

/// Included-usage percent of the current billing cycle, stored in `weekly`
/// (the cycle is weekly on the Grok Bot plan). Mirrors the CLI: prefer
/// totalPercentUsed, else includedSpend / limit.
fn grok_usage_from_response(response: CursorPeriodUsageResponse) -> Option<UsageData> {
    let plan = response.plan_usage?;
    let percentage = match plan.total_percent_used {
        Some(percent) => percent,
        None => match (plan.included_spend, plan.limit) {
            (Some(used), Some(limit)) if limit > 0.0 => used / limit * 100.0,
            _ => 0.0,
        },
    };
    let resets_at = response
        .billing_cycle_end
        .as_ref()
        .and_then(|value| match value {
            serde_json::Value::String(s) => s.parse::<i64>().ok(),
            other => other.as_i64(),
        })
        .filter(|millis| *millis > 0)
        .and_then(|millis| unix_to_system_time(Some(millis / 1000)));

    Some(UsageData {
        weekly: UsageSection {
            percentage: percentage.clamp(0.0, 100.0),
            resets_at,
        },
        ..UsageData::default()
    })
}

fn kimi_usage_from_response(response: KimiUsageResponse) -> Option<UsageData> {
    let mut data = UsageData::default();

    if let Some(ref bucket) = response.usage {
        data.weekly = kimi_section_from_bucket(bucket);
    }

    // Pick the shortest rolling window as the session (5h) equivalent.
    let mut best_window: Option<(u64, UsageSection)> = None;
    for entry in &response.limits {
        let detail = entry.detail.as_ref()?;
        let duration = entry
            .window
            .as_ref()
            .map(|w| w.duration)
            .unwrap_or(u64::MAX);
        let section = kimi_section_from_bucket(detail);
        if best_window
            .as_ref()
            .map(|(best_duration, _)| duration < *best_duration)
            .unwrap_or(true)
        {
            best_window = Some((duration, section));
        }
    }
    if let Some((_, section)) = best_window {
        data.session = section;
    }

    // If we got at least one valid section, return the data.
    if data.weekly.percentage > 0.0 || data.session.percentage > 0.0 {
        Some(data)
    } else if response.usage.is_some() || !response.limits.is_empty() {
        // Accept zero-usage responses too, as long as the API returned something.
        Some(data)
    } else {
        None
    }
}

fn kimi_section_from_bucket(bucket: &KimiUsageBucket) -> UsageSection {
    let limit: f64 = bucket.limit.parse().unwrap_or(0.0);
    let limit = limit.max(1.0);
    let used: f64 = bucket
        .used
        .as_deref()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.0);
    UsageSection {
        percentage: (used / limit * 100.0).clamp(0.0, 100.0),
        resets_at: parse_iso8601(bucket.reset_time.as_deref()),
    }
}

fn antigravity_credential_watch_signature() -> String {
    let Some(content) = read_windows_generic_credential(ANTIGRAVITY_CREDENTIAL_TARGET) else {
        return format!("{ANTIGRAVITY_CREDENTIAL_TARGET}|missing");
    };

    let mut hasher = DefaultHasher::new();
    content.hash(&mut hasher);
    format!(
        "{ANTIGRAVITY_CREDENTIAL_TARGET}|present|{}|{}",
        content.len(),
        hasher.finish()
    )
}

fn fetch_antigravity_usage(token: &str) -> Result<UsageData, PollError> {
    let mut auth_error = false;
    let mut last_error = PollError::RequestFailed;

    for base_url in ANTIGRAVITY_ENDPOINTS {
        match fetch_antigravity_usage_from_endpoint(base_url, token) {
            Ok(data) => return Ok(data),
            Err(PollError::AuthRequired) => auth_error = true,
            Err(error) => last_error = error,
        }
    }

    if auth_error {
        Err(PollError::AuthRequired)
    } else {
        Err(last_error)
    }
}

fn fetch_antigravity_usage_from_endpoint(
    base_url: &str,
    token: &str,
) -> Result<UsageData, PollError> {
    let (project, plan_label) = fetch_antigravity_project(base_url, token)?;
    if let Some(project) = project.as_deref() {
        match fetch_antigravity_quota_summary(base_url, token, project) {
            Ok(mut data) => {
                data.plan_label = plan_label.clone();
                // Summary may omit Argon and/or Gemini 5h; per-model quota fills the gaps.
                let models = fetch_antigravity_models(base_url, token, Some(project)).ok();
                fill_antigravity_from_models(&mut data, models.as_ref());
                return Ok(data);
            }
            Err(PollError::AuthRequired) => return Err(PollError::AuthRequired),
            Err(error) => diagnose::log(format!(
                "Antigravity retrieveUserQuotaSummary failed, falling back to model quota: {error:?}"
            )),
        }
    }

    let models = fetch_antigravity_models(base_url, token, project.as_deref())?;
    let mut data = UsageData {
        session: antigravity_model_quota_from_map(&models).ok_or(PollError::RequestFailed)?,
        weekly: UsageSection::default(),
        plan_label,
        ..UsageData::default()
    };
    fill_antigravity_from_models(&mut data, Some(&models));
    Ok(data)
}

fn fetch_antigravity_project(
    base_url: &str,
    token: &str,
) -> Result<(Option<String>, Option<String>), PollError> {
    let agent = build_agent()?;
    let body = serde_json::json!({
        "metadata": {
            "ideType": "ANTIGRAVITY"
        }
    });

    let resp = match agent
        .post(&format!("{base_url}/v1internal:loadCodeAssist"))
        .set("Authorization", &format!("Bearer {token}"))
        .set("Content-Type", "application/json")
        .set("User-Agent", "antigravity")
        .send_json(&body)
    {
        Ok(resp) => resp,
        Err(ureq::Error::Status(code, _)) if code == 401 || code == 403 => {
            diagnose::log(format!(
                "Antigravity loadCodeAssist returned auth error status {code}"
            ));
            return Err(PollError::AuthRequired);
        }
        Err(error) => {
            diagnose::log_error("Antigravity loadCodeAssist request failed", error);
            return Err(PollError::RequestFailed);
        }
    };

    let response: AntigravityLoadResponse = match resp.into_json() {
        Ok(response) => response,
        Err(error) => {
            diagnose::log_error("unable to parse Antigravity loadCodeAssist response", error);
            return Err(PollError::RequestFailed);
        }
    };

    let project = response.project.filter(|project| !project.is_empty());
    let plan_label = antigravity_plan_label(response.current_tier.as_ref());
    Ok((project, plan_label))
}

fn antigravity_model_quota_from_map(
    models: &HashMap<String, AntigravityModelInfo>,
) -> Option<UsageSection> {
    best_antigravity_section(models.iter().filter_map(|(model, info)| {
        let quota = info.quota_info.clone()?;
        if !is_antigravity_display_model(model) {
            return None;
        }
        antigravity_section_from_quota(quota)
    }))
}

fn fill_antigravity_from_models(
    data: &mut UsageData,
    models: Option<&HashMap<String, AntigravityModelInfo>>,
) {
    let Some(models) = models else {
        return;
    };
    if data.model_weekly.is_none() {
        data.model_weekly = antigravity_argon_from_models(models);
    }
    if data.gemini_session.is_none() {
        data.gemini_session = antigravity_gemini_from_models(models);
    }
    // On free plans, gemini-4 models often share the Gemini 5h pool. Only keep
    // Argon when its remaining/reset actually differs from Gemini or Claude 5h.
    if let Some(argon) = data.model_weekly.as_ref() {
        let same_as_gemini = data
            .gemini_session
            .as_ref()
            .is_some_and(|gemini| antigravity_sections_equivalent(argon, gemini));
        let same_as_claude_5h = antigravity_sections_equivalent(argon, &data.session);
        if same_as_gemini || same_as_claude_5h {
            data.model_weekly = None;
        }
    }
}

fn antigravity_sections_equivalent(a: &UsageSection, b: &UsageSection) -> bool {
    (a.percentage - b.percentage).abs() < 0.01 && a.resets_at == b.resets_at
}

/// Gemini 4 Argon quota from the per-model list (all argon / gemini-4 variants
/// share it; take the most used).
fn antigravity_argon_from_models(
    models: &HashMap<String, AntigravityModelInfo>,
) -> Option<UsageSection> {
    best_antigravity_section(models.iter().filter_map(|(model, info)| {
        if !is_antigravity_argon_text(Some(model)) {
            return None;
        }
        let quota = info.quota_info.clone()?;
        diagnose::log(format!(
            "Antigravity model {model}: remaining={:?} reset={:?}",
            quota.remaining_fraction, quota.reset_time
        ));
        antigravity_section_from_quota(quota)
    }))
}

/// Gemini 5h pool from per-model quota (shared across non-Argon Gemini models).
fn antigravity_gemini_from_models(
    models: &HashMap<String, AntigravityModelInfo>,
) -> Option<UsageSection> {
    best_antigravity_section(models.iter().filter_map(|(model, info)| {
        if !is_antigravity_gemini_model_name(model) || is_antigravity_argon_text(Some(model)) {
            return None;
        }
        let quota = info.quota_info.clone()?;
        antigravity_section_from_quota(quota)
    }))
}

fn fetch_antigravity_models(
    base_url: &str,
    token: &str,
    project: Option<&str>,
) -> Result<HashMap<String, AntigravityModelInfo>, PollError> {
    let agent = build_agent()?;
    let body = match project {
        Some(project) => serde_json::json!({ "project": project }),
        None => serde_json::json!({}),
    };

    let resp = match agent
        .post(&format!("{base_url}/v1internal:fetchAvailableModels"))
        .set("Authorization", &format!("Bearer {token}"))
        .set("Content-Type", "application/json")
        .set("User-Agent", "antigravity")
        .send_json(&body)
    {
        Ok(resp) => resp,
        Err(ureq::Error::Status(code, _)) if code == 401 || code == 403 => {
            diagnose::log(format!(
                "Antigravity fetchAvailableModels returned auth error status {code}"
            ));
            return Err(PollError::AuthRequired);
        }
        Err(error) => {
            diagnose::log_error("Antigravity fetchAvailableModels request failed", error);
            return Err(PollError::RequestFailed);
        }
    };

    let response: AntigravityModelsResponse = match resp.into_json() {
        Ok(response) => response,
        Err(error) => {
            diagnose::log_error(
                "unable to parse Antigravity fetchAvailableModels response",
                error,
            );
            return Err(PollError::RequestFailed);
        }
    };

    Ok(response.models)
}

fn fetch_antigravity_quota_summary(
    base_url: &str,
    token: &str,
    project: &str,
) -> Result<UsageData, PollError> {
    let agent = build_agent()?;
    let body = serde_json::json!({ "project": project });

    let resp = match agent
        .post(&format!("{base_url}/v1internal:retrieveUserQuotaSummary"))
        .set("Authorization", &format!("Bearer {token}"))
        .set("Content-Type", "application/json")
        .set("User-Agent", "antigravity")
        .send_json(&body)
    {
        Ok(resp) => resp,
        Err(ureq::Error::Status(code, _)) if code == 401 || code == 403 => {
            return Err(PollError::AuthRequired);
        }
        Err(error) => {
            diagnose::log_error("Antigravity retrieveUserQuotaSummary request failed", error);
            return Err(PollError::RequestFailed);
        }
    };

    let response: AntigravityQuotaSummaryResponse = match resp.into_json() {
        Ok(response) => response,
        Err(error) => {
            diagnose::log_error(
                "unable to parse Antigravity retrieveUserQuotaSummary response",
                error,
            );
            return Err(PollError::RequestFailed);
        }
    };

    antigravity_usage_from_summary(response).ok_or(PollError::RequestFailed)
}

fn antigravity_section_from_quota(quota: AntigravityQuotaInfo) -> Option<UsageSection> {
    let remaining = quota.remaining_fraction?.clamp(0.0, 1.0);
    Some(UsageSection {
        percentage: (1.0 - remaining) * 100.0,
        resets_at: parse_iso8601(quota.reset_time.as_deref()),
    })
}

fn antigravity_section_from_summary_bucket(
    bucket: &AntigravityQuotaSummaryBucket,
) -> Option<UsageSection> {
    let remaining = bucket.remaining_fraction?.clamp(0.0, 1.0);
    Some(UsageSection {
        percentage: (1.0 - remaining) * 100.0,
        resets_at: parse_iso8601(bucket.reset_time.as_deref()),
    })
}

/// Which Antigravity quota group the widget shows: Gemini (default) or the
/// "Claude and GPT models" group (settings `antigravity_group: "claude"`).
static ANTIGRAVITY_SHOW_CLAUDE_GROUP: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn set_antigravity_claude_group(enabled: bool) {
    ANTIGRAVITY_SHOW_CLAUDE_GROUP.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

pub fn antigravity_claude_group() -> bool {
    ANTIGRAVITY_SHOW_CLAUDE_GROUP.load(std::sync::atomic::Ordering::Relaxed)
}

fn antigravity_usage_from_summary(response: AntigravityQuotaSummaryResponse) -> Option<UsageData> {
    antigravity_usage_from_summary_for(response, antigravity_claude_group())
}

fn antigravity_usage_from_summary_for(
    response: AntigravityQuotaSummaryResponse,
    _want_claude: bool,
) -> Option<UsageData> {
    let groups = response.groups.unwrap_or_default();
    for group in &groups {
        let buckets: Vec<String> = group
            .buckets
            .iter()
            .flatten()
            .map(|b| {
                format!(
                    "{}/{}/{}={:?} resetTime={}",
                    b.bucket_id.as_deref().unwrap_or("?"),
                    b.display_name.as_deref().unwrap_or("?"),
                    b.window.as_deref().unwrap_or("?"),
                    b.remaining_fraction,
                    if b.reset_time.is_some() { "present" } else { "absent" }
                )
            })
            .collect();
        diagnose::log(format!(
            "Antigravity quota group {:?}: {}",
            group.display_name,
            buckets.join(", ")
        ));
    }

    let mut data = UsageData {
        model_weekly: antigravity_argon_section(&groups),
        ..UsageData::default()
    };
    let mut has_quota = data.model_weekly.is_some();
    let mut fallback = None;

    for group in groups {
        if is_antigravity_argon_group(&group) {
            continue;
        }
        let Some(usage) = antigravity_usage_from_summary_group(&group) else {
            continue;
        };
        if is_antigravity_claude_summary_group(&group) {
            data.session = usage.session;
            data.weekly = usage.weekly;
            has_quota = true;
        } else if is_antigravity_gemini_summary_group(&group) {
            if usage.session.resets_at.is_some() || usage.session.percentage > 0.0 {
                data.gemini_session = Some(usage.session);
                has_quota = true;
            }
        } else if fallback.is_none() {
            fallback = Some(usage);
        }
    }

    if !has_quota {
        if let Some(usage) = fallback {
            data.session = usage.session;
            data.weekly = usage.weekly;
            has_quota = true;
        }
    }

    has_quota.then_some(data)
}

fn is_antigravity_argon_text(text: Option<&str>) -> bool {
    text.is_some_and(|t| {
        let t = t.to_ascii_lowercase();
        t.contains("argon") || t.contains("gemini-4") || t.contains("gemini_4") || t.contains("gemini4")
    })
}

fn is_antigravity_argon_bucket(bucket: &AntigravityQuotaSummaryBucket) -> bool {
    is_antigravity_argon_text(bucket.bucket_id.as_deref())
        || is_antigravity_argon_text(bucket.display_name.as_deref())
}

fn is_antigravity_argon_group(group: &AntigravityQuotaSummaryGroup) -> bool {
    is_antigravity_argon_text(group.display_name.as_deref())
}

/// Gemini 4 Argon has its own (weekly) quota on Pro plans, separate from the
/// Gemini and Claude/GPT groups. Prefer its weekly bucket, else any bucket.
fn antigravity_argon_section(groups: &[AntigravityQuotaSummaryGroup]) -> Option<UsageSection> {
    let buckets: Vec<&AntigravityQuotaSummaryBucket> = groups
        .iter()
        .flat_map(|group| {
            let whole_group = is_antigravity_argon_group(group);
            group
                .buckets
                .iter()
                .flatten()
                .filter(move |bucket| whole_group || is_antigravity_argon_bucket(bucket))
        })
        .collect();
    buckets
        .iter()
        .find(|b| b.window.as_deref().is_some_and(|w| w.eq_ignore_ascii_case("weekly")))
        .or_else(|| buckets.first())
        .and_then(|b| antigravity_section_from_summary_bucket(b))
}

fn antigravity_usage_from_summary_group(group: &AntigravityQuotaSummaryGroup) -> Option<UsageData> {
    let mut data = UsageData::default();
    let mut has_quota = false;

    for bucket in group.buckets.iter().flatten() {
        if is_antigravity_argon_bucket(bucket) {
            continue;
        }
        let Some(section) = antigravity_section_from_summary_bucket(bucket) else {
            continue;
        };

        match bucket.window.as_deref() {
            Some(window) if window.eq_ignore_ascii_case("5h") => {
                data.session = section;
                has_quota = true;
            }
            Some(window) if window.eq_ignore_ascii_case("weekly") => {
                data.weekly = section;
                has_quota = true;
            }
            _ => {}
        }
    }

    has_quota.then_some(data)
}

fn is_antigravity_claude_summary_group(group: &AntigravityQuotaSummaryGroup) -> bool {
    let has_claude = |text: &Option<String>| {
        text.as_deref()
            .is_some_and(|t| t.to_ascii_lowercase().contains("claude"))
    };
    has_claude(&group.display_name) || has_claude(&group.description)
}

fn is_antigravity_gemini_summary_group(group: &AntigravityQuotaSummaryGroup) -> bool {
    !is_antigravity_argon_group(group)
        && is_antigravity_gemini_like_group(group)
}

fn is_antigravity_gemini_like_group(group: &AntigravityQuotaSummaryGroup) -> bool {
    group
        .display_name
        .as_deref()
        .is_some_and(|name| name.to_ascii_lowercase().contains("gemini"))
        || group
            .description
            .as_deref()
            .is_some_and(|description| description.to_ascii_lowercase().contains("gemini"))
        || group.buckets.as_ref().is_some_and(|buckets| {
            buckets.iter().any(|bucket| {
                bucket
                    .bucket_id
                    .as_deref()
                    .is_some_and(|id| id.to_ascii_lowercase().starts_with("gemini-"))
                    || bucket
                        .display_name
                        .as_deref()
                        .is_some_and(|name| name.to_ascii_lowercase().contains("gemini"))
            })
        })
}

fn best_antigravity_section<I>(sections: I) -> Option<UsageSection>
where
    I: IntoIterator<Item = UsageSection>,
{
    sections.into_iter().max_by(|a, b| {
        a.percentage
            .partial_cmp(&b.percentage)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.resets_at.cmp(&b.resets_at))
    })
}

/// Map loadCodeAssist `currentTier` (string or object) to a short plan label.
fn antigravity_plan_label(tier: Option<&serde_json::Value>) -> Option<String> {
    let value = tier?;
    let id = if let Some(s) = value.as_str() {
        s.to_string()
    } else {
        ["id", "tierId", "name", "displayName"]
            .iter()
            .find_map(|key| value.get(*key).and_then(|v| v.as_str()).map(str::to_string))?
    };
    let lower = id.to_ascii_lowercase();
    if lower.contains("pro") || lower.contains("paid") {
        Some("Pro".to_string())
    } else if lower.contains("free") {
        Some("free".to_string())
    } else {
        None
    }
}

fn is_antigravity_gemini_model_name(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.contains("gemini") && !is_antigravity_argon_text(Some(model))
}

fn is_antigravity_display_model(model: &str) -> bool {
    model.starts_with("gemini")
        || model.starts_with("claude")
        || model.starts_with("gpt")
        || model.starts_with("image")
        || model.starts_with("imagen")
}

fn get_header_f64(response: &ureq::Response, name: &str) -> f64 {
    response
        .header(name)
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0)
}

fn get_header_i64(response: &ureq::Response, name: &str) -> Option<i64> {
    response.header(name).and_then(|s| s.parse::<i64>().ok())
}

fn unix_to_system_time(unix_secs: Option<i64>) -> Option<SystemTime> {
    let secs = unix_secs?;
    if secs < 0 {
        return None;
    }
    Some(UNIX_EPOCH + Duration::from_secs(secs as u64))
}

struct Credentials {
    access_token: String,
    expires_at: Option<i64>,
    source: CredentialSource,
}

#[derive(Clone, Debug)]
enum CredentialSource {
    Windows(PathBuf),
    Wsl { distro: String },
}

fn read_first_credentials() -> Option<Credentials> {
    if let Some(creds) = read_windows_credentials() {
        return Some(creds);
    }

    for distro in list_wsl_distros() {
        if let Some(creds) = read_wsl_credentials(&distro) {
            return Some(creds);
        }
    }

    None
}

fn read_windows_credentials() -> Option<Credentials> {
    let CredentialSource::Windows(cred_path) = windows_credential_source()? else {
        return None;
    };
    let content = match std::fs::read_to_string(&cred_path) {
        Ok(content) => content,
        Err(error) => {
            if diagnose::is_enabled() {
                diagnose::log_error(
                    &format!(
                        "unable to read Windows credentials at {}",
                        cred_path.display()
                    ),
                    error,
                );
            }
            return None;
        }
    };
    parse_credentials(&content, CredentialSource::Windows(cred_path))
}

fn read_credentials_from_source(source: &CredentialSource) -> Option<Credentials> {
    match source {
        CredentialSource::Windows(path) => {
            let content = std::fs::read_to_string(path).ok()?;
            parse_credentials(&content, source.clone())
        }
        CredentialSource::Wsl { distro } => read_wsl_credentials(distro),
    }
}

fn codex_auth_path() -> Option<PathBuf> {
    if let Some(codex_home) = std::env::var_os("CODEX_HOME").map(PathBuf::from) {
        return Some(codex_home.join("auth.json"));
    }

    Some(dirs::home_dir()?.join(".codex").join("auth.json"))
}

fn read_codex_credentials() -> Option<CodexTokenData> {
    let auth_path = codex_auth_path()?;
    let content = match std::fs::read_to_string(&auth_path) {
        Ok(content) => content,
        Err(error) => {
            diagnose::log_error(
                &format!(
                    "unable to read Codex credentials at {}",
                    auth_path.display()
                ),
                error,
            );
            return None;
        }
    };

    let auth: CodexAuthFile = serde_json::from_str(&content).ok()?;
    auth.tokens.filter(|tokens| !tokens.access_token.is_empty())
}

fn read_antigravity_credentials() -> Option<AntigravityTokenData> {
    let content = read_windows_generic_credential(ANTIGRAVITY_CREDENTIAL_TARGET)?;
    let auth: AntigravityAuthFile = serde_json::from_str(&content).ok()?;
    if auth.token.access_token.is_empty() {
        None
    } else {
        Some(auth.token)
    }
}

fn kimi_credentials_path() -> Option<PathBuf> {
    Some(dirs::home_dir()?.join(".kimi-code").join("credentials").join("kimi-code.json"))
}

fn read_kimi_credentials() -> Option<KimiAuthFile> {
    let path = kimi_credentials_path()?;
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(error) => {
            diagnose::log_error(
                &format!("unable to read Kimi credentials at {}", path.display()),
                error,
            );
            return None;
        }
    };

    let auth: KimiAuthFile = serde_json::from_str(&content).ok()?;
    if auth.access_token.is_empty() {
        None
    } else {
        Some(auth)
    }
}

fn cursor_auth_path() -> Option<PathBuf> {
    // Same location the CLI uses on Windows: %APPDATA%\Cursor\auth.json.
    let roaming = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(dirs::config_dir)?;
    Some(roaming.join("Cursor").join("auth.json"))
}

fn read_cursor_access_token() -> Option<String> {
    let path = cursor_auth_path()?;
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(error) => {
            diagnose::log_error(
                &format!("unable to read cursor-agent credentials at {}", path.display()),
                error,
            );
            // Newer CLIs may keep only the DPAPI file.
            return read_cursor_dpapi_access_token(&path);
        }
    };
    let auth: Option<CursorAuthFile> = serde_json::from_str(&content).ok();
    match auth.and_then(|auth| auth.access_token).filter(|token| !token.is_empty()) {
        Some(token) => Some(token),
        // `{"storedIn": "os-secret-store"}`: the tokens moved to auth.dpapi next to it.
        None => read_cursor_dpapi_access_token(&path),
    }
}

/// `auth.dpapi` next to auth.json: `{"version":1,"dpapi":"<base64>"}` where the
/// payload is DPAPI (CurrentUser, no entropy) over the same JSON auth.json used
/// to hold (`accessToken`, `refreshToken`, `apiKey`). Never logs token values.
fn read_cursor_dpapi_access_token(auth_json_path: &std::path::Path) -> Option<String> {
    #[derive(Deserialize)]
    struct DpapiWrapper {
        dpapi: String,
    }
    let path = auth_json_path.with_file_name("auth.dpapi");
    let content = std::fs::read_to_string(&path).ok()?;
    let wrapper: DpapiWrapper = match serde_json::from_str(&content) {
        Ok(wrapper) => wrapper,
        Err(_) => {
            diagnose::log(format!("cursor auth.dpapi at {} has an unknown format", path.display()));
            return None;
        }
    };
    let mut encrypted = base64url_decode(wrapper.dpapi.trim())?;
    let plain = dpapi_unprotect(&mut encrypted)?;
    let auth: CursorAuthFile = serde_json::from_slice(&plain).ok()?;
    let token = auth.access_token.filter(|token| !token.is_empty());
    diagnose::log(format!(
        "cursor credentials read from auth.dpapi (access token present: {})",
        token.is_some()
    ));
    token
}

fn dpapi_unprotect(data: &mut [u8]) -> Option<Vec<u8>> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{CryptUnprotectData, CRYPT_INTEGER_BLOB};
    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_mut_ptr(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        if let Err(error) = CryptUnprotectData(&input, None, None, None, None, 0, &mut output) {
            diagnose::log_error("CryptUnprotectData failed for cursor auth.dpapi", error);
            return None;
        }
        let plain = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        let _ = LocalFree(HLOCAL(output.pbData as *mut _));
        Some(plain)
    }
}

fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits = 0u32;
    for c in input.bytes() {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            b'=' => break,
            _ => return None,
        } as u32;
        buf = (buf << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// True when a JWT's `exp` claim is less than `margin_secs` away (or past).
/// Tokens without a readable `exp` are treated as valid; a 401 still triggers refresh.
fn jwt_expires_within(token: &str, margin_secs: i64) -> bool {
    let exp = token
        .split('.')
        .nth(1)
        .and_then(base64url_decode)
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|claims| claims["exp"].as_i64());
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    matches!(exp, Some(exp) if exp - now < margin_secs)
}

fn read_windows_generic_credential(target: &str) -> Option<String> {
    const CRED_TYPE_GENERIC: u32 = 1;

    let mut target_wide: Vec<u16> = target.encode_utf16().chain(std::iter::once(0)).collect();
    let mut credential: *mut CredentialW = std::ptr::null_mut();

    let ok = unsafe {
        CredReadW(
            target_wide.as_mut_ptr(),
            CRED_TYPE_GENERIC,
            0,
            &mut credential,
        )
    };

    if ok == 0 || credential.is_null() {
        diagnose::log(format!(
            "unable to read Windows generic credential target {target}"
        ));
        return None;
    }

    let result = unsafe {
        let cred = &*credential;
        if cred.credential_blob_size == 0 || cred.credential_blob.is_null() {
            CredFree(credential as *mut c_void);
            return None;
        }
        let bytes =
            std::slice::from_raw_parts(cred.credential_blob, cred.credential_blob_size as usize);
        let text = String::from_utf8(bytes.to_vec()).ok();
        CredFree(credential as *mut c_void);
        text
    };

    result
}

fn read_wsl_credentials(distro: &str) -> Option<Credentials> {
    let output = run_with_timeout(
        Command::new("wsl.exe")
            .arg("-d")
            .arg(distro)
            .arg("--")
            .arg("sh")
            .arg("-lc")
            .arg("cat ~/.claude/.credentials.json")
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null()),
        Duration::from_secs(5),
    )?;

    if !output.status.success() {
        diagnose::log(format!(
            "WSL credentials probe failed for distro {distro} with status {}",
            output.status
        ));
        return None;
    }

    let content = String::from_utf8(output.stdout).ok()?;
    parse_credentials(
        &content,
        CredentialSource::Wsl {
            distro: distro.to_string(),
        },
    )
}

fn parse_credentials(content: &str, source: CredentialSource) -> Option<Credentials> {
    let json: serde_json::Value = serde_json::from_str(content).ok()?;

    let oauth = json.get("claudeAiOauth")?;
    let access_token = oauth
        .get("accessToken")
        .and_then(|v| v.as_str())?
        .to_string();
    let expires_at = oauth.get("expiresAt").and_then(|v| v.as_i64());

    Some(Credentials {
        access_token,
        expires_at,
        source,
    })
}

fn read_next_credentials_after(source: &CredentialSource) -> Option<Credentials> {
    match source {
        CredentialSource::Windows(_) => {
            for distro in list_wsl_distros() {
                if let Some(creds) = read_wsl_credentials(&distro) {
                    return Some(creds);
                }
            }
        }
        CredentialSource::Wsl { distro } => {
            let mut past_current = false;
            for candidate_distro in list_wsl_distros() {
                if !past_current {
                    past_current = candidate_distro == *distro;
                    continue;
                }
                if let Some(creds) = read_wsl_credentials(&candidate_distro) {
                    return Some(creds);
                }
            }
        }
    }

    None
}

fn list_wsl_distros() -> Vec<String> {
    // Pinned to one Windows config dir: never fall back to another account in WSL.
    if std::env::var_os("CLAUDE_CONFIG_DIR").is_some() {
        return Vec::new();
    }
    let output = match run_with_timeout(
        Command::new("wsl.exe")
            .args(["-l", "-q"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null()),
        Duration::from_secs(5),
    ) {
        Some(output) if output.status.success() => output,
        _ => {
            diagnose::log("unable to enumerate WSL distros");
            return Vec::new();
        }
    };

    let stdout = decode_wsl_text(&output.stdout);
    stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn decode_wsl_text(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }

    if let Some(decoded) = decode_utf16le(bytes) {
        return decoded;
    }

    String::from_utf8_lossy(bytes).into_owned()
}

fn decode_utf16le(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 2 || bytes.len() % 2 != 0 {
        return None;
    }

    let body = if bytes.starts_with(&[0xFF, 0xFE]) {
        &bytes[2..]
    } else if looks_like_utf16le(bytes) {
        bytes
    } else {
        return None;
    };

    let units: Vec<u16> = body
        .chunks_exact(2)
        .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
        .collect();

    Some(String::from_utf16_lossy(&units))
}

fn looks_like_utf16le(bytes: &[u8]) -> bool {
    let sample_len = bytes.len().min(128);
    let units = sample_len / 2;
    if units == 0 {
        return false;
    }

    let nul_high_bytes = bytes[..sample_len]
        .chunks_exact(2)
        .filter(|chunk| chunk[1] == 0)
        .count();

    nul_high_bytes * 2 >= units
}

fn is_token_expired(expires_at: Option<i64>) -> bool {
    let Some(exp) = expires_at else { return false };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    now >= exp
}

/// Parse an ISO 8601 timestamp string into a SystemTime.
fn parse_iso8601(s: Option<&str>) -> Option<SystemTime> {
    let s = s?;
    // Strip timezone offset to get "YYYY-MM-DDTHH:MM:SS" or with fractional seconds
    // The API returns formats like "2026-03-05T08:00:00.321598+00:00"
    let datetime_part = s.split('+').next().unwrap_or(s);
    let datetime_part = datetime_part.split('Z').next().unwrap_or(datetime_part);

    // Try parsing with and without fractional seconds
    let formats = ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S"];
    for fmt in &formats {
        if let Ok(secs) = parse_datetime_to_unix(datetime_part, fmt) {
            return Some(UNIX_EPOCH + Duration::from_secs(secs));
        }
    }
    None
}

/// Minimal datetime parser — avoids pulling in chrono/time crates.
fn parse_datetime_to_unix(s: &str, _fmt: &str) -> Result<u64, ()> {
    // Extract date and time parts from "YYYY-MM-DDTHH:MM:SS[.frac]"
    let (date_str, time_str) = s.split_once('T').ok_or(())?;
    let date_parts: Vec<&str> = date_str.split('-').collect();
    if date_parts.len() != 3 {
        return Err(());
    }

    let year: u64 = date_parts[0].parse().map_err(|_| ())?;
    let month: u64 = date_parts[1].parse().map_err(|_| ())?;
    let day: u64 = date_parts[2].parse().map_err(|_| ())?;

    // Strip fractional seconds
    let time_base = time_str.split('.').next().unwrap_or(time_str);
    let time_parts: Vec<&str> = time_base.split(':').collect();
    if time_parts.len() != 3 {
        return Err(());
    }

    let hour: u64 = time_parts[0].parse().map_err(|_| ())?;
    let min: u64 = time_parts[1].parse().map_err(|_| ())?;
    let sec: u64 = time_parts[2].parse().map_err(|_| ())?;

    // Days from year (using a simplified calculation for dates after 1970)
    let mut days: u64 = 0;
    for y in 1970..year {
        days += if is_leap(y) { 366 } else { 365 };
    }

    let month_days = [0, 31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    for m in 1..month {
        days += month_days[m as usize];
        if m == 2 && is_leap(year) {
            days += 1;
        }
    }
    days += day - 1;

    Ok(days * 86400 + hour * 3600 + min * 60 + sec)
}

fn is_leap(y: u64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

/// Format a usage section as "X%·Yh" style text (compact, no spaces)
pub fn format_line(section: &UsageSection, strings: Strings) -> String {
    // Under 1% keep one decimal so small but real usage doesn't read as "0%".
    let pct = if section.percentage > 0.0 && section.percentage < 0.95 {
        format!("{:.1}%", section.percentage)
    } else {
        format!("{:.0}%", section.percentage)
    };
    let cd = format_countdown(section.resets_at, strings);
    if cd.is_empty() {
        pct
    } else {
        format!("{pct}\u{00b7}{cd}")
    }
}

fn format_countdown(resets_at: Option<SystemTime>, strings: Strings) -> String {
    let reset = match resets_at {
        Some(t) => t,
        None => return String::new(),
    };

    let remaining = match reset.duration_since(SystemTime::now()) {
        Ok(d) => d,
        Err(_) => return strings.now.to_string(),
    };

    format_countdown_from_secs(remaining.as_secs(), strings)
}

/// Calculate how long until the display text would change
pub fn time_until_display_change(resets_at: Option<SystemTime>) -> Option<Duration> {
    let reset = resets_at?;
    let remaining = reset.duration_since(SystemTime::now()).ok()?;
    Some(time_until_display_change_from_secs(remaining.as_secs()))
}

fn format_countdown_from_secs(total_secs: u64, strings: Strings) -> String {
    let total_mins = total_secs / 60;
    let total_hours = total_secs / 3600;
    let total_days = total_secs / 86400;

    if total_days >= 1 {
        format!("{total_days}{}", strings.day_suffix)
    } else if total_hours >= 1 {
        format!("{total_hours}{}", strings.hour_suffix)
    } else if total_mins >= 1 {
        format!("{total_mins}{}", strings.minute_suffix)
    } else {
        format!("{total_secs}{}", strings.second_suffix)
    }
}

fn time_until_display_change_from_secs(total_secs: u64) -> Duration {
    let total_mins = total_secs / 60;
    let total_hours = total_secs / 3600;
    let total_days = total_secs / 86400;

    let current_bucket_start = if total_days >= 1 {
        total_days * 86400
    } else if total_hours >= 1 {
        total_hours * 3600
    } else if total_mins >= 1 {
        total_mins * 60
    } else {
        total_secs
    };

    Duration::from_secs(total_secs.saturating_sub(current_bucket_start) + 1)
}

/// Returns true if either section has reached "now" (reset time has passed).
pub fn is_past_reset(data: &UsageData) -> bool {
    let now = SystemTime::now();
    let past = |s: &UsageSection| matches!(s.resets_at, Some(t) if now.duration_since(t).is_ok());
    past(&data.session) || past(&data.weekly)
}

pub fn app_is_past_reset(data: &AppUsageData) -> bool {
    data.claude_code.as_ref().is_some_and(is_past_reset)
        || data.codex.as_ref().is_some_and(is_past_reset)
        || data.antigravity.as_ref().is_some_and(is_past_reset)
        || data.kimi.as_ref().is_some_and(is_past_reset)
        || data.grok.as_ref().is_some_and(is_past_reset)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage_with_session_percent(percentage: f64) -> UsageData {
        UsageData {
            session: UsageSection {
                percentage,
                resets_at: None,
            },
            ..UsageData::default()
        }
    }

    fn codex_response(
        primary: Option<CodexRateLimitWindow>,
        secondary: Option<CodexRateLimitWindow>,
    ) -> CodexUsageResponse {
        CodexUsageResponse {
            rate_limit: Some(Some(Box::new(CodexRateLimitDetails {
                primary_window: primary.map(|w| Some(Box::new(w))),
                secondary_window: secondary.map(|w| Some(Box::new(w))),
            }))),
        }
    }

    #[test]
    fn codex_weekly_only_primary_window_maps_to_weekly_row() {
        let data = codex_usage_from_response(codex_response(
            Some(CodexRateLimitWindow {
                used_percent: 2.0,
                limit_window_seconds: Some(604_800),
                reset_at: 1_784_788_159,
            }),
            None,
        ))
        .unwrap();

        assert_eq!(data.weekly.percentage, 2.0);
        assert_eq!(data.session.percentage, 0.0);
        assert!(data.session.resets_at.is_none());
    }

    #[test]
    fn codex_windows_without_length_keep_legacy_positions() {
        let data = codex_usage_from_response(codex_response(
            Some(CodexRateLimitWindow {
                used_percent: 40.0,
                limit_window_seconds: None,
                reset_at: 1_784_788_159,
            }),
            Some(CodexRateLimitWindow {
                used_percent: 7.0,
                limit_window_seconds: None,
                reset_at: 1_784_861_050,
            }),
        ))
        .unwrap();

        assert_eq!(data.session.percentage, 40.0);
        assert_eq!(data.weekly.percentage, 7.0);
    }

    #[test]
    fn claude_failure_does_not_block_codex_when_both_are_enabled() {
        let data = poll_with(
            true,
            true,
            false,
            false,
            false,
            || Err(PollError::AuthRequired),
            || Ok(usage_with_session_percent(42.0)),
            || unreachable!("antigravity is disabled"),
            || unreachable!("kimi is disabled"),
            || unreachable!("grok is disabled"),
        )
        .expect("codex data should keep the poll successful");

        assert!(data.claude_code.is_none());
        assert_eq!(data.codex.unwrap().session.percentage, 42.0);
    }

    #[test]
    fn codex_failure_does_not_block_claude_when_both_are_enabled() {
        let data = poll_with(
            true,
            true,
            false,
            false,
            false,
            || Ok(usage_with_session_percent(64.0)),
            || Err(PollError::RequestFailed),
            || unreachable!("antigravity is disabled"),
            || unreachable!("kimi is disabled"),
            || unreachable!("grok is disabled"),
        )
        .expect("claude data should keep the poll successful");

        assert_eq!(data.claude_code.unwrap().session.percentage, 64.0);
        assert!(data.codex.is_none());
    }

    #[test]
    fn returns_first_error_when_no_enabled_provider_succeeds() {
        let error = poll_with(
            true,
            true,
            true,
            true,
            true,
            || Err(PollError::AuthRequired),
            || Err(PollError::RequestFailed),
            || Err(PollError::NoCredentials),
            || Err(PollError::RequestFailed),
            || Err(PollError::RequestFailed),
        )
        .expect_err("all-provider failure should return an error");

        assert_eq!(error, PollError::AuthRequired);
    }

    #[test]
    fn antigravity_failure_does_not_block_codex_when_both_are_enabled() {
        let data = poll_with(
            false,
            true,
            true,
            false,
            false,
            || unreachable!("claude code is disabled"),
            || Ok(usage_with_session_percent(42.0)),
            || Err(PollError::NoCredentials),
            || unreachable!("kimi is disabled"),
            || unreachable!("grok is disabled"),
        )
        .expect("codex data should keep the poll successful");

        assert!(data.antigravity.is_none());
        assert_eq!(data.codex.unwrap().session.percentage, 42.0);
    }

    #[test]
    fn grok_failure_does_not_block_claude_when_both_are_enabled() {
        let data = poll_with(
            true,
            false,
            false,
            false,
            true,
            || Ok(usage_with_session_percent(64.0)),
            || unreachable!("codex is disabled"),
            || unreachable!("antigravity is disabled"),
            || unreachable!("kimi is disabled"),
            || Err(PollError::AuthRequired),
        )
        .expect("claude data should keep the poll successful");

        assert_eq!(data.claude_code.unwrap().session.percentage, 64.0);
        assert!(data.grok.is_none());
    }

    #[test]
    fn grok_stale_and_unavailable_outcomes_map_into_app_data() {
        let stale = poll_with(
            false,
            false,
            false,
            false,
            true,
            || unreachable!("claude code is disabled"),
            || unreachable!("codex is disabled"),
            || unreachable!("antigravity is disabled"),
            || unreachable!("kimi is disabled"),
            || Ok(GrokOutcome::Stale(usage_with_session_percent(12.0))),
        )
        .expect("stale grok data keeps the poll successful");
        assert!(stale.grok_stale);
        assert_eq!(stale.grok.unwrap().session.percentage, 12.0);

        let unavailable = poll_with(
            false,
            false,
            false,
            false,
            true,
            || unreachable!("claude code is disabled"),
            || unreachable!("codex is disabled"),
            || unreachable!("antigravity is disabled"),
            || unreachable!("kimi is disabled"),
            || Ok(GrokOutcome::Unavailable),
        )
        .expect("n/a grok keeps the poll successful");
        assert!(unavailable.grok_unavailable);
        assert!(unavailable.grok.is_none());
    }

    #[test]
    fn grok_failure_serves_last_good_value_until_stale_limit() {
        let mut cache = GrokCache::default();
        let start = Instant::now();

        assert!(matches!(
            grok_outcome(&mut cache, Ok(usage_with_session_percent(30.0)), start),
            Ok(GrokOutcome::Fresh(_))
        ));

        let transient = GrokFetchError::Transport("Network Error: timed out".to_string());
        match grok_outcome(
            &mut cache,
            Err(transient.clone()),
            start + Duration::from_secs(600),
        ) {
            Ok(GrokOutcome::Stale(data)) => assert_eq!(data.session.percentage, 30.0),
            other => panic!("expected stale value, got {other:?}"),
        }
        match grok_outcome(
            &mut cache,
            Err(GrokFetchError::NoPlanUsage),
            start + Duration::from_secs(600),
        ) {
            Ok(GrokOutcome::Stale(_)) => {}
            other => panic!("expected stale value, got {other:?}"),
        }

        let expired = start + GROK_STALE_MAX + Duration::from_secs(1);
        assert_eq!(
            grok_outcome(&mut cache, Err(transient), expired).unwrap_err(),
            PollError::RequestFailed
        );
        assert_eq!(
            grok_outcome(&mut cache, Err(GrokFetchError::Auth(401)), expired).unwrap_err(),
            PollError::AuthRequired
        );
    }

    #[test]
    fn grok_without_any_success_errors_or_reports_unavailable() {
        let mut cache = GrokCache::default();
        let now = Instant::now();
        assert_eq!(
            grok_outcome(&mut cache, Err(GrokFetchError::Status(503, None)), now).unwrap_err(),
            PollError::RequestFailed
        );
        assert!(matches!(
            grok_outcome(&mut cache, Err(GrokFetchError::NoPlanUsage), now),
            Ok(GrokOutcome::Unavailable)
        ));
        assert_eq!(
            grok_outcome(&mut cache, Err(GrokFetchError::NoCredentials), now).unwrap_err(),
            PollError::NoCredentials
        );
    }

    #[test]
    fn grok_fetch_errors_retry_only_transient_failures() {
        assert!(GrokFetchError::Transport("Io".to_string()).is_retryable());
        assert!(GrokFetchError::Status(502, None).is_retryable());
        assert!(GrokFetchError::Parse("eof".to_string()).is_retryable());
        assert!(!GrokFetchError::Auth(401).is_retryable());
        assert!(!GrokFetchError::NoPlanUsage.is_retryable());
        assert!(!GrokFetchError::NoCredentials.is_retryable());
        assert_eq!(
            GrokFetchError::Status(503, Some("unavailable".to_string())).describe(),
            "http status=503 code=unavailable"
        );
    }

    #[test]
    fn grok_log_text_is_single_line_and_capped() {
        assert_eq!(grok_log_text("a\r\nb", 10), "a  b");
        assert_eq!(grok_log_text("abcdef", 3), "abc");
    }

    #[test]
    fn grok_usage_maps_included_percent_and_cycle_end() {
        let response: CursorPeriodUsageResponse = serde_json::from_str(
            r#"{
                "billingCycleStart": "1792253791161",
                "billingCycleEnd": "1792858591161",
                "planUsage": {
                    "autoPercentUsed": 4.615384615384615,
                    "apiPercentUsed": 0,
                    "totalPercentUsed": 4.615384615384615
                },
                "spendLimitUsage": { "limitType": "user" },
                "enabled": true
            }"#,
        )
        .expect("usage response should deserialize");

        let usage = grok_usage_from_response(response).expect("plan usage should map");
        assert!((usage.weekly.percentage - 4.615384615384615).abs() < 1e-9);
        assert_eq!(
            usage.weekly.resets_at,
            unix_to_system_time(Some(1_792_858_591))
        );
    }

    #[test]
    fn grok_usage_without_plan_usage_is_unavailable() {
        let response: CursorPeriodUsageResponse =
            serde_json::from_str(r#"{"billingCycleEnd":"0"}"#).unwrap();
        assert!(grok_usage_from_response(response).is_none());
    }

    #[test]
    fn jwt_expiry_check_reads_exp_claim() {
        // {"exp":1} and {"exp":4102444800} (2100-01-01), unsigned test tokens.
        assert!(jwt_expires_within("x.eyJleHAiOjF9.y", 300));
        assert!(!jwt_expires_within("x.eyJleHAiOjQxMDI0NDQ4MDB9.y", 300));
        assert!(!jwt_expires_within("not-a-jwt", 300));
    }

    #[test]
    fn antigravity_summary_keeps_every_group() {
        let response: AntigravityQuotaSummaryResponse = serde_json::from_str(
            r#"{
                "groups": [
                    {
                        "displayName": "Claude and GPT models",
                        "buckets": [
                            {
                                "bucketId": "3p-weekly",
                                "window": "weekly",
                                "resetTime": "2026-06-20T18:32:02Z",
                                "remainingFraction": 0.5
                            },
                            {
                                "bucketId": "3p-5h",
                                "window": "5h",
                                "resetTime": "2026-06-13T23:32:02Z",
                                "remainingFraction": 0.75
                            }
                        ]
                    },
                    {
                        "displayName": "Gemini Models",
                        "description": "Models within this group: Gemini Flash, Gemini Pro",
                        "buckets": [
                            {
                                "bucketId": "gemini-weekly",
                                "displayName": "Weekly Limit",
                                "window": "weekly",
                                "resetTime": "2026-06-20T17:08:54Z",
                                "remainingFraction": 0.99304295
                            },
                            {
                                "bucketId": "gemini-5h",
                                "displayName": "Five Hour Limit",
                                "window": "5h",
                                "resetTime": "2026-06-13T22:08:54Z",
                                "remainingFraction": 0.9582575
                            }
                        ]
                    },
                    {
                        "displayName": "Gemini 4 Argon",
                        "buckets": [
                            {
                                "bucketId": "gemini-4-weekly",
                                "window": "weekly",
                                "resetTime": "2026-06-20T17:08:54Z",
                                "remainingFraction": 0.8
                            }
                        ]
                    }
                ]
            }"#,
        )
        .expect("summary response should deserialize");

        let usage = antigravity_usage_from_summary(response).expect("quotas should be parsed");

        assert!((usage.session.percentage - 25.0).abs() < 0.000001);
        assert!((usage.weekly.percentage - 50.0).abs() < 0.000001);
        let gemini = usage.gemini_session.expect("gemini 5h");
        assert!((gemini.percentage - 4.17425).abs() < 0.000001);
        let argon = usage.model_weekly.expect("argon weekly");
        assert!((argon.percentage - 20.0).abs() < 0.000001);
        assert!(usage.session.resets_at.is_some());
        assert!(usage.weekly.resets_at.is_some());
        assert!(gemini.resets_at.is_some());
    }

    #[test]
    fn antigravity_argon_matcher_accepts_gemini4_names() {
        assert!(is_antigravity_argon_text(Some("Argon")));
        assert!(is_antigravity_argon_text(Some("gemini-4-flash")));
        assert!(is_antigravity_argon_text(Some("GEMINI_4_PRO")));
        assert!(is_antigravity_argon_text(Some("gemini4")));
        assert!(!is_antigravity_argon_text(Some("gemini-2.5-pro")));
        assert!(!is_antigravity_argon_text(Some("claude-sonnet")));
    }

    #[test]
    fn antigravity_plan_label_from_tier() {
        assert_eq!(
            antigravity_plan_label(Some(&serde_json::json!("free-tier"))),
            Some("free".to_string())
        );
        assert_eq!(
            antigravity_plan_label(Some(&serde_json::json!({"id": "g1-pro-tier"}))),
            Some("Pro".to_string())
        );
        assert_eq!(
            antigravity_plan_label(Some(&serde_json::json!({"name": "Free"}))),
            Some("free".to_string())
        );
        assert_eq!(antigravity_plan_label(Some(&serde_json::json!({"id": "unknown"}))), None);
        assert_eq!(antigravity_plan_label(None), None);
    }

    #[test]
    fn antigravity_models_fill_missing_gemini_and_argon() {
        let mut models = HashMap::new();
        models.insert(
            "gemini-2.5-pro".to_string(),
            AntigravityModelInfo {
                quota_info: Some(AntigravityQuotaInfo {
                    remaining_fraction: Some(0.6),
                    reset_time: Some("2026-06-13T22:08:54Z".to_string()),
                }),
            },
        );
        models.insert(
            "gemini-4-flash".to_string(),
            AntigravityModelInfo {
                quota_info: Some(AntigravityQuotaInfo {
                    remaining_fraction: Some(0.25),
                    reset_time: Some("2026-06-20T17:08:54Z".to_string()),
                }),
            },
        );
        let mut data = UsageData::default();
        fill_antigravity_from_models(&mut data, Some(&models));
        let gemini = data.gemini_session.expect("gemini 5h from models");
        assert!((gemini.percentage - 40.0).abs() < 0.000001);
        let argon = data.model_weekly.expect("argon from gemini-4 model");
        assert!((argon.percentage - 75.0).abs() < 0.000001);
    }

    #[test]
    fn antigravity_models_do_not_invent_argon_when_quota_matches_gemini() {
        let mut models = HashMap::new();
        let shared = Some(AntigravityQuotaInfo {
            remaining_fraction: Some(1.0),
            reset_time: Some("2026-06-13T22:08:54Z".to_string()),
        });
        models.insert(
            "gemini-2.5-pro".to_string(),
            AntigravityModelInfo { quota_info: shared.clone() },
        );
        models.insert(
            "gemini-4-flash".to_string(),
            AntigravityModelInfo { quota_info: shared },
        );
        let mut data = UsageData::default();
        fill_antigravity_from_models(&mut data, Some(&models));
        assert!(data.gemini_session.is_some());
        assert!(data.model_weekly.is_none());
    }
}

// ---------------------------------------------------------------------------
// Grok (xAI) subscription credits, read from xAI's own `grok` CLI
// (~/.grok/bin/agent.exe): `grok agent stdio` speaks ACP (JSON-RPC over stdio);
// after `authenticate` with the CLI's cached login, the `_x.ai/billing`
// extension returns `config.creditUsagePercent` and `config.currentPeriod`
// (weekly start/end) - the same numbers as `/usage` in the grok TUI.
// The token never passes through this process: the CLI uses ~/.grok/auth.json.
// ---------------------------------------------------------------------------

const XAI_GROK_POLL_LOG_NAME: &str = "xai-grok-poll.log";
const XAI_GROK_STEP_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug)]
pub struct XaiGrokUsage {
    /// Credit used % of the current period, with the period end as reset time.
    pub section: UsageSection,
    /// Length of the current period in seconds (weekly on SuperGrok).
    pub window_secs: f64,
    pub tier: Option<String>,
}

fn xai_grok_poll_log(message: &str) {
    diagnose::log(format!("xai-grok: {message}"));
    let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(PathBuf::from))
    else {
        return;
    };
    let path = dir.join(XAI_GROK_POLL_LOG_NAME);
    if std::fs::metadata(&path)
        .map(|meta| meta.len() >= GROK_POLL_LOG_MAX_BYTES)
        .unwrap_or(false)
    {
        let _ = std::fs::rename(&path, dir.join(format!("{XAI_GROK_POLL_LOG_NAME}.1")));
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(file, "{} {message}", local_timestamp());
    }
}

fn xai_grok_cli_path() -> Option<PathBuf> {
    let path = dirs::home_dir()?.join(".grok").join("bin").join("agent.exe");
    path.exists().then_some(path)
}

/// Poll the xAI Grok subscription credit usage. Errors are short, token-free reasons.
pub fn poll_xai_grok() -> Result<XaiGrokUsage, String> {
    let result = poll_xai_grok_inner();
    match &result {
        Ok(usage) => xai_grok_poll_log(&format!(
            "ok: {:.1}% used, period {}s, tier {}",
            usage.section.percentage,
            usage.window_secs as i64,
            usage.tier.as_deref().unwrap_or("?")
        )),
        Err(reason) => xai_grok_poll_log(&format!("poll failed: {reason}")),
    }
    result
}

fn poll_xai_grok_inner() -> Result<XaiGrokUsage, String> {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    use std::sync::mpsc;

    let exe = xai_grok_cli_path().ok_or("grok CLI not installed (~/.grok/bin/agent.exe)")?;
    let job = create_kill_on_close_job();
    let mut child = Command::new(&exe)
        .args(["agent", "stdio"])
        .current_dir(dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")))
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn failed: {e}"))?;
    if let Some(job) = job.as_ref() {
        unsafe {
            let _ = AssignProcessToJobObject(job.0, HANDLE(child.as_raw_handle()));
        }
    }
    let pid = child.id();
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let (tx, rx) = mpsc::channel::<serde_json::Value>();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) {
                if tx.send(value).is_err() {
                    break;
                }
            }
        }
    });

    let mut request = |id: u64, method: &str, params: serde_json::Value| -> Result<serde_json::Value, String> {
        let line = serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(stdin, "{line}").map_err(|e| format!("{method}: write failed: {e}"))?;
        stdin.flush().map_err(|e| format!("{method}: flush failed: {e}"))?;
        let deadline = Instant::now() + XAI_GROK_STEP_TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let message = rx
                .recv_timeout(left)
                .map_err(|_| format!("{method}: no response within {}s", XAI_GROK_STEP_TIMEOUT.as_secs()))?;
            if message.get("id").and_then(|v| v.as_u64()) != Some(id) {
                continue; // notifications, other ids
            }
            if let Some(error) = message.get("error") {
                return Err(format!(
                    "{method}: error {} {}",
                    error.get("code").and_then(|c| c.as_i64()).unwrap_or(0),
                    grok_log_text(error.get("message").and_then(|m| m.as_str()).unwrap_or(""), 80)
                ));
            }
            return Ok(message.get("result").cloned().unwrap_or(serde_json::Value::Null));
        }
    };

    let outcome = (|| {
        request(1, "initialize", serde_json::json!({"protocolVersion": 1, "clientCapabilities": {}}))?;
        request(2, "authenticate", serde_json::json!({"methodId": "cached_token"}))
            .map_err(|e| format!("not logged in ({e})"))?;
        let billing = request(3, "_x.ai/billing", serde_json::json!({}))?;
        let config = billing.get("config").ok_or("billing: no config")?;
        let percent = config
            .get("creditUsagePercent")
            .and_then(|v| v.as_f64())
            .ok_or("billing: no creditUsagePercent")?;
        let period = config.get("currentPeriod");
        let start = parse_iso8601(period.and_then(|p| p.get("start")).and_then(|v| v.as_str()));
        let end = parse_iso8601(period.and_then(|p| p.get("end")).and_then(|v| v.as_str()));
        let window_secs = match (start, end) {
            (Some(start), Some(end)) => end
                .duration_since(start)
                .map(|d| d.as_secs_f64())
                .unwrap_or(604_800.0),
            _ => 604_800.0,
        };
        Ok(XaiGrokUsage {
            section: UsageSection {
                percentage: percent.clamp(0.0, 100.0),
                resets_at: end,
            },
            window_secs,
            tier: billing
                .get("subscription_tier")
                .and_then(|v| v.as_str())
                .map(str::to_string),
        })
    })();

    drop(stdin);
    kill_process_tree(job.as_ref(), pid);
    let _ = child.wait();
    outcome
}
