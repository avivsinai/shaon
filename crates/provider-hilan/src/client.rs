use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{anyhow, bail, Context, Result};
use hkdf::Hkdf;
use hr_core::{SalaryEntry, SalarySummary};
use jiff::{
    civil::Date,
    fmt::strtime::{BrokenDownTime, Config as StrtimeConfig, PosixCustom},
    Span, ToSpan, ZonedDateTime,
};
use regex::Regex;
use reqwest_cookie_store::CookieStoreMutex;
use scraper::{Html, Selector};
use secrecy::ExposeSecret;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use zeroize::Zeroizing;

static ORG_ID_RE: LazyLock<Regex> = LazyLock::new(|| {
    // Match OrgId in both plain JSON ("OrgId":"1234") and escaped JSON (\"OrgId\":\"1234\")
    Regex::new(r#"\\?"OrgId\\?"[:\s]*\\?"(\d+)\\?""#).expect("invalid OrgId regex")
});

const MAX_PROVIDER_TEXT_CHARS: usize = 200;

// Static scraper selectors used in form + table parsing. Building a Selector
// allocates; pre-compile once so hot paths don't pay the cost per call.
static FORM_ASPNET_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse(r#"form#aspnetForm"#).expect("valid selector"));
static FORM_FALLBACK_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("form").expect("valid selector"));
static FORM_INPUT_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("input").expect("valid selector"));
static FORM_SELECT_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("select").expect("valid selector"));
static FORM_OPTION_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("option").expect("valid selector"));
static FORM_SELECTED_OPTION_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("option[selected]").expect("valid selector"));
static FORM_TEXTAREA_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("textarea").expect("valid selector"));

use crate::config::{Config, LOCAL_MASTER_KEY_LEN};
use crate::payslip::seal_pdf;

pub struct HilanClient {
    pub(crate) client: reqwest::Client,
    pub(crate) base_url: String,
    config: Config,
    org_id: Option<String>,
    bootstrap_info: Option<crate::api::BootstrapInfo>,
    session_candidate: bool,
    cookie_store: Arc<CookieStoreMutex>,
    last_request_at: Option<tokio::time::Instant>,
}

const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const BROWSER_ACCEPT_LANGUAGE: &str = "en-IL,en;q=0.9,he-IL;q=0.8,he;q=0.7,en-US;q=0.6";
const COOKIE_KEY_LEN: usize = 32;
const COOKIE_NONCE_LEN: usize = 12;
const LOCAL_KEY_DERIVATION_SALT: &[u8] = b"shaon-v1";
const COOKIE_CACHE_KEY_INFO: &[u8] = b"shaon-cookie-cache-v1";

#[derive(Debug, Serialize)]
pub struct PayslipDownload {
    pub month: Date,
    pub path: PathBuf,
    pub size_bytes: usize,
}

#[derive(Debug, Serialize)]
pub struct Form106Download {
    pub year: i32,
    pub path: PathBuf,
    pub size_bytes: usize,
}

struct TextResponse {
    status: reqwest::StatusCode,
    final_url: String,
    body: String,
}

const LOGIN_CODE_PASSWORD_CHANGE: i32 = 6;
const LOGIN_CODE_TEMP_LOCKOUT: i32 = 18;
const LOGIN_CODE_SMS_NOT_PROVIDED: i32 = 20;
const LOGIN_CODE_VERIFICATION_SENT: i32 = 21;
const LOGIN_CODE_VERIFICATION_INVALID: i32 = 22;
const LOGIN_CODE_VERIFICATION_EXPIRED: i32 = 23;
const LOGIN_CODE_VERIFICATION_MAX_ATTEMPTS: i32 = 24;
const LOGIN_CODE_VERIFICATION_MAX_ATTEMPTS_EXCEEDED: i32 = 25;
const LOGIN_CODE_VERIFICATION_SEND_ERROR: i32 = 26;

/// 2-step verification delivery method reported by Hilanet (`HLoginVerificationMethod`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationMethod {
    /// No specific method reported.
    None,
    /// One-time code sent via SMS.
    Sms,
    /// One-time code from an authenticator app (TOTP).
    Authenticator,
    /// Unrecognized numeric method code from Hilanet.
    Unknown(i32),
}

impl VerificationMethod {
    /// Parse Hilanet's `VerificationMethod` integer (`0 = None`, `1 = Sms`, `2 = Authenticator`).
    pub fn from_code(code: Option<i32>) -> Self {
        match code {
            None | Some(0) => Self::None,
            Some(1) => Self::Sms,
            Some(2) => Self::Authenticator,
            Some(other) => Self::Unknown(other),
        }
    }

    /// Convert back to the numeric code expected by `LoginRequest`'s `verificationMethod` field.
    pub fn as_code(self) -> Option<i32> {
        match self {
            Self::None => None,
            Self::Sms => Some(1),
            Self::Authenticator => Some(2),
            Self::Unknown(code) => Some(code),
        }
    }
}

impl fmt::Display for VerificationMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => write!(f, "verification"),
            Self::Sms => write!(f, "SMS"),
            Self::Authenticator => write!(f, "Authenticator"),
            Self::Unknown(code) => write!(f, "method {code}"),
        }
    }
}

/// Details of a 2-step verification challenge returned by Hilanet's login endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VerificationChallenge {
    /// Delivery method for the one-time code.
    pub method: VerificationMethod,
    /// Numeric `HLoginResultCodes` status from Hilanet (e.g. `21` sent, `22` invalid, `23` expired).
    pub code: Option<i32>,
    /// Independently masked phone number hint (`***NNNN`) for SMS verification.
    pub cell_phone: Option<String>,
    /// Whether Hilanet offered (`Some(true)`), explicitly withdrew (`Some(false)`),
    /// or omitted (`None`) the "remember this browser" option in this response.
    pub save_browser_offered: Option<bool>,
}

impl VerificationChallenge {
    /// Returns `true` only when Hilanet explicitly offered to remember this browser.
    pub fn is_save_browser_offered(&self) -> bool {
        self.save_browser_offered == Some(true)
    }
}

/// Outcome of a Hilanet login or 2-step verification request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginOutcome {
    /// Authentication succeeded; post-login session hydration and cookie persistence completed.
    Authenticated,
    /// Hilanet requires an interactive 2-step verification code to complete login.
    VerificationRequired(VerificationChallenge),
}

/// Returned when a non-interactive login path encounters a Hilanet 2-step verification challenge.
#[derive(Debug, Clone)]
pub struct TwoFactorRequiredError {
    /// Challenge metadata returned by Hilanet.
    pub challenge: VerificationChallenge,
}

impl fmt::Display for TwoFactorRequiredError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Two-factor verification ({}) required. Run `shaon auth` in an interactive terminal to enter the verification code.",
            self.challenge.method
        )
    }
}

impl std::error::Error for TwoFactorRequiredError {}

#[derive(Deserialize)]
struct LoginResponse {
    #[serde(rename = "IsFail")]
    is_fail: bool,
    #[serde(rename = "IsShowCaptcha")]
    is_show_captcha: Option<bool>,
    #[serde(rename = "Code")]
    code: Option<i32>,
    #[serde(rename = "IsShowVerification")]
    is_show_verification: Option<bool>,
    #[serde(rename = "IsShowSmsLogin")]
    is_show_sms_login: Option<bool>,
    #[serde(rename = "VerificationMethod")]
    verification_method: Option<i32>,
    #[serde(rename = "CellPhone")]
    cell_phone: Option<String>,
    #[serde(rename = "IsShowVerificationCode")]
    is_show_verification_code: Option<bool>,
}

#[derive(Deserialize)]
struct ResendSmsResponse {
    #[serde(rename = "IsFail")]
    is_fail: Option<bool>,
    #[serde(rename = "Code")]
    code: Option<i32>,
}

pub(crate) const WRITE_OUTCOME_UNKNOWN: &str = "write outcome unknown: ";

/// Hilan may have applied a state-changing request, but nothing it sent back proves it.
#[derive(Debug)]
pub(crate) struct WriteOutcomeUnknown(pub(crate) String);

impl fmt::Display for WriteOutcomeUnknown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{WRITE_OUTCOME_UNKNOWN}{}", self.0)
    }
}

impl std::error::Error for WriteOutcomeUnknown {}

fn strip_ansi_sequences(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                // CSI sequence: ESC [ ... final byte 0x40..=0x7E
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC sequence: ESC ] ... BEL or ST (ESC \)
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // Two-byte ESC sequence
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Sanitize server-supplied text before displaying it in errors or terminal prompts:
/// strips ANSI escape sequences and control characters, collapses whitespace, and
/// bounds the output length.
pub fn sanitize_provider_text(input: &str, max_chars: usize) -> Option<String> {
    let stripped = strip_ansi_sequences(input);
    let mut cleaned = String::with_capacity(stripped.len());
    for ch in stripped.chars() {
        if ch.is_whitespace() {
            cleaned.push(' ');
        } else if !ch.is_control() {
            cleaned.push(ch);
        }
    }

    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() || max_chars == 0 {
        return None;
    }

    if collapsed.chars().count() <= max_chars {
        Some(collapsed)
    } else if max_chars <= 3 {
        Some(collapsed.chars().take(max_chars).collect())
    } else {
        let mut truncated: String = collapsed.chars().take(max_chars - 3).collect();
        truncated.push_str("...");
        Some(truncated)
    }
}

/// Mask a phone number hint so at most the last 4 digits are displayed.
pub fn mask_phone_hint(input: &str) -> Option<String> {
    let stripped = strip_ansi_sequences(input);
    let digits: String = stripped.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() < 4 {
        return None;
    }
    Some(format!("***{}", &digits[digits.len() - 4..]))
}

fn sanitize_error_body(body: &str) -> Option<String> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(trimmed) {
        if let Some(msg) = json.get("Message").and_then(|v| v.as_str()) {
            return sanitize_provider_text(msg, MAX_PROVIDER_TEXT_CHARS);
        }
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if trimmed.starts_with('<') || lower.contains("<html") || lower.contains("<!doctype") {
        return None;
    }
    sanitize_provider_text(trimmed, MAX_PROVIDER_TEXT_CHARS)
}

fn classify_login_response(base_url: &str, login: LoginResponse) -> Result<LoginOutcome> {
    if login.is_show_captcha == Some(true) {
        bail!(
            "CAPTCHA required. Please log in via browser at {} and solve the captcha, then try again.",
            base_url
        );
    }

    match login.code {
        Some(
            LOGIN_CODE_VERIFICATION_MAX_ATTEMPTS | LOGIN_CODE_VERIFICATION_MAX_ATTEMPTS_EXCEEDED,
        ) => {
            bail!("Verification failed: maximum verification attempts exceeded.");
        }
        Some(LOGIN_CODE_VERIFICATION_SEND_ERROR) => {
            bail!("Verification code send error: Hilan could not send the verification code.");
        }
        _ => {}
    }

    let is_verification = matches!(
        login.code,
        Some(
            LOGIN_CODE_SMS_NOT_PROVIDED
                | LOGIN_CODE_VERIFICATION_SENT
                | LOGIN_CODE_VERIFICATION_INVALID
                | LOGIN_CODE_VERIFICATION_EXPIRED
        )
    ) || login.is_show_verification == Some(true);

    if is_verification {
        let mut method = VerificationMethod::from_code(login.verification_method);
        if method == VerificationMethod::None && login.is_show_sms_login == Some(true) {
            method = VerificationMethod::Sms;
        }
        let save_browser_offered = login.is_show_verification_code;
        let masked_phone = login.cell_phone.as_deref().and_then(mask_phone_hint);

        return Ok(LoginOutcome::VerificationRequired(VerificationChallenge {
            method,
            code: login.code,
            cell_phone: masked_phone,
            save_browser_offered,
        }));
    }

    if login.is_fail {
        match login.code {
            Some(LOGIN_CODE_TEMP_LOCKOUT) => {
                bail!("Temporary login error. Please try again in a few minutes.");
            }
            Some(LOGIN_CODE_PASSWORD_CHANGE) => {
                bail!(
                    "Password change required. Please update your password at {}.",
                    base_url
                );
            }
            Some(code) => {
                bail!("Login failed (code {code}). Check your credentials and try again.");
            }
            None => {
                bail!("Login failed. Check your credentials and try again.");
            }
        }
    }

    Ok(LoginOutcome::Authenticated)
}

fn build_production_http_client(cookie_store: Arc<CookieStoreMutex>) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .cookie_provider(cookie_store)
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(60))
        .use_rustls_tls()
        .https_only(true)
        .build()
        .context("build HTTP client")
}

impl HilanClient {
    pub fn new(config: Config) -> Result<Self> {
        // Load persisted cookies if available.
        // When SHAON_PASSWORD is set without SHAON_MASTER_KEY, skip cookie
        // loading to avoid keychain prompts in headless/CI environments.
        let skip_cookie_cache = config.should_skip_local_cache();
        let cookie_path = crate::config::subdomain_dir(&config.subdomain).join("cookies.json");
        let cookie_store = if cookie_path.exists() && !skip_cookie_cache {
            match load_cookie_store(&config, &cookie_path) {
                Ok(store) => {
                    tracing::debug!("loaded session cookies from {}", cookie_path.display());
                    store
                }
                Err(e) => {
                    tracing::debug!(
                        "stale or undecryptable cookie file {}, starting fresh: {e}",
                        cookie_path.display()
                    );
                    cookie_store::CookieStore::default()
                }
            }
        } else {
            cookie_store::CookieStore::default()
        };
        let cookie_store = Arc::new(CookieStoreMutex::new(cookie_store));

        let client = build_production_http_client(cookie_store.clone())?;

        // Validate subdomain to prevent URL manipulation via malicious config
        if !config
            .subdomain
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
        {
            anyhow::bail!(
                "subdomain '{}' contains invalid characters (only alphanumeric, hyphens, and dots allowed)",
                config.subdomain
            );
        }
        let base_url = format!("https://{}.hilan.co.il", config.subdomain);

        // Check if we have cached session cookies (candidate, not proven auth)
        let has_session_candidate = {
            let store = cookie_store.lock().unwrap();
            // Look for auth-related cookies, not just any cookie
            store.iter_any().count() > 1
        };

        Ok(Self {
            client,
            base_url,
            config,
            org_id: None,
            bootstrap_info: None,
            session_candidate: has_session_candidate,
            cookie_store,
            last_request_at: None,
        })
    }

    /// Borrow the config.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Mutably borrow the config (e.g. for migration).
    pub fn config_mut(&mut self) -> &mut Config {
        &mut self.config
    }

    pub(crate) fn cached_bootstrap(&self) -> Option<crate::api::BootstrapInfo> {
        self.bootstrap_info.clone()
    }

    pub(crate) fn cache_bootstrap(&mut self, info: crate::api::BootstrapInfo) {
        self.org_id = Some(info.org_id.clone());
        self.bootstrap_info = Some(info);
    }

    fn invalidate_session_state(&mut self) {
        self.session_candidate = false;
        self.org_id = None;
        self.bootstrap_info = None;
    }

    /// Ensure we have the minimum state required for authenticated requests.
    ///
    /// If persisted cookies exist, reuse them as a candidate session and defer
    /// validation to the first authenticated request. Otherwise perform a real
    /// credential login immediately.
    pub async fn ensure_authenticated(&mut self) -> Result<()> {
        if !self.session_candidate {
            self.login().await?;
        }
        Ok(())
    }

    /// Fetch the OrgId from the Hilanet homepage.
    ///
    /// When an active session cookie causes `GET /` to redirect directly into
    /// `/Hilannetv2/` (bypassing the login page that embeds `OrgId`), falls
    /// back to `HEmployeeStripApiapi.asmx/GetData` to read `OrganizationId`.
    pub async fn fetch_org_id(&mut self) -> Result<String> {
        tracing::debug!("GET {}", self.base_url);
        let resp = self
            .client
            .get(&self.base_url)
            .send()
            .await
            .context("GET Hilanet homepage")?;

        let final_path = resp.url().path().to_lowercase();
        let text = resp.text().await.context("read homepage body")?;

        if let Some(org_id) = ORG_ID_RE
            .captures(&text)
            .and_then(|cap| cap.get(1))
            .map(|m| m.as_str().to_string())
        {
            self.org_id = Some(org_id.clone());
            return Ok(org_id);
        }

        if final_path.contains("/hilannetv2") {
            let url = format!(
                "{}/Hilannetv2/Services/Public/WS/HEmployeeStripApiapi.asmx/GetData",
                self.base_url
            );
            tracing::debug!("POST {} (orgId fallback on active session)", url);
            let resp = self
                .client
                .post(&url)
                .header("Content-Type", "application/json")
                .body("{}")
                .send()
                .await
                .context("POST employee strip GetData for OrgId")?;
            if resp.status().is_success() {
                let value: serde_json::Value = resp
                    .json()
                    .await
                    .context("parse employee strip GetData JSON for OrgId")?;
                let extract_org_id = |v: &serde_json::Value| {
                    v.as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                };
                let org_id = value
                    .get("OrganizationId")
                    .and_then(extract_org_id)
                    .or_else(|| {
                        value
                            .pointer("/PrincipalUser/OrganizationId")
                            .and_then(extract_org_id)
                    });
                if let Some(org_id) = org_id {
                    self.org_id = Some(org_id.clone());
                    return Ok(org_id);
                }
            }
            bail!(
                "Could not determine OrgId from active Hilanet session via employee strip GetData."
            );
        }

        bail!("Could not find OrgId in Hilanet homepage. Is the subdomain correct?")
    }

    /// Log in to Hilan with credentials, even if cached cookies exist.
    ///
    /// Returns [`TwoFactorRequiredError`] if Hilanet requests an interactive
    /// 2-step verification code (SMS or Authenticator).
    pub async fn login(&mut self) -> Result<()> {
        let secret = self.config.get_password()?;
        self.login_with_password(secret.expose_secret()).await
    }

    /// Log in with an explicit password, failing with [`TwoFactorRequiredError`]
    /// if Hilanet requests 2-step verification.
    pub async fn login_with_password(&mut self, password: &str) -> Result<()> {
        match self.begin_login_with_password(password).await? {
            LoginOutcome::Authenticated => Ok(()),
            LoginOutcome::VerificationRequired(challenge) => {
                Err(TwoFactorRequiredError { challenge }.into())
            }
        }
    }

    /// Begin login with stored credentials, returning [`LoginOutcome::VerificationRequired`]
    /// when Hilanet requires a 2-step verification code.
    pub async fn begin_login(&mut self) -> Result<LoginOutcome> {
        let secret = self.config.get_password()?;
        self.begin_login_with_password(secret.expose_secret()).await
    }

    /// Begin login with an explicit password, returning [`LoginOutcome::VerificationRequired`]
    /// when Hilanet requires a 2-step verification code.
    pub async fn begin_login_with_password(&mut self, password: &str) -> Result<LoginOutcome> {
        self.submit_login_request(password, None).await
    }

    /// Submit a 2-step verification code using stored credentials on the same cookie jar.
    pub async fn complete_verification(
        &mut self,
        verification_code: &str,
        method: VerificationMethod,
        save_browser: bool,
    ) -> Result<LoginOutcome> {
        let secret = self.config.get_password()?;
        self.complete_verification_with_password(
            secret.expose_secret(),
            verification_code,
            method,
            save_browser,
        )
        .await
    }

    /// Submit a 2-step verification code with an explicit password on the same cookie jar.
    pub async fn complete_verification_with_password(
        &mut self,
        password: &str,
        verification_code: &str,
        method: VerificationMethod,
        save_browser: bool,
    ) -> Result<LoginOutcome> {
        let code = verification_code.trim();
        if code.is_empty() {
            bail!("Verification code cannot be empty.");
        }
        self.submit_login_request(password, Some((code, method, save_browser)))
            .await
    }

    /// Request Hilanet to resend the SMS verification code on the current login session.
    pub async fn resend_verification_sms(&mut self) -> Result<()> {
        let url = format!(
            "{}/HilanCenter/Public/api/LoginApi/ResendSms",
            self.base_url
        );
        tracing::debug!("POST {}", url);
        let resp = self
            .client
            .post(&url)
            .header("Content-Type", "application/json")
            .body("{}")
            .send()
            .await
            .context("POST resend verification SMS")?;

        let status = resp.status();
        let body = resp
            .text()
            .await
            .context("read resend verification SMS response")?;
        if !status.is_success() {
            bail!("Resend verification SMS failed with HTTP {status}");
        }
        if body.trim().is_empty() {
            return Ok(());
        }
        let parsed: ResendSmsResponse = serde_json::from_str(&body).map_err(|_| {
            anyhow!("Resend verification SMS failed: unexpected response from provider.")
        })?;
        if parsed.is_fail == Some(true) {
            let reason = match parsed.code {
                Some(
                    LOGIN_CODE_VERIFICATION_MAX_ATTEMPTS
                    | LOGIN_CODE_VERIFICATION_MAX_ATTEMPTS_EXCEEDED,
                ) => "maximum verification attempts exceeded",
                Some(LOGIN_CODE_VERIFICATION_SEND_ERROR) => "provider could not send the SMS",
                Some(LOGIN_CODE_TEMP_LOCKOUT) => "temporarily locked out; try again later",
                _ => "unable to resend verification SMS",
            };
            bail!("Resend verification SMS failed: {reason}.");
        }
        Ok(())
    }

    async fn submit_login_request(
        &mut self,
        password: &str,
        verification: Option<(&str, VerificationMethod, bool)>,
    ) -> Result<LoginOutcome> {
        let org_id = match &self.org_id {
            Some(existing) => existing.clone(),
            None => self.fetch_org_id().await?,
        };

        let url = format!(
            "{}/HilanCenter/Public/api/LoginApi/LoginRequest",
            self.base_url
        );

        tracing::debug!("POST {}", url);
        let pw = Zeroizing::new(password.to_string());

        let method_code =
            verification.and_then(|(_, method, _)| method.as_code().map(|c| c.to_string()));
        let mut form: Vec<(&str, &str)> = vec![
            ("username", self.config.username.as_str()),
            ("password", pw.as_str()),
            ("orgId", org_id.as_str()),
        ];
        if let Some((code, _, save_browser)) = verification {
            form.push(("verificationCode", code));
            form.push(("saveBrowser", if save_browser { "true" } else { "false" }));
            if let Some(ref method_str) = method_code {
                form.push(("verificationMethod", method_str.as_str()));
            }
        }

        let resp = self
            .client
            .post(&url)
            .form(&form)
            .send()
            .await
            .context("POST login request")?;
        drop(pw);

        let login: LoginResponse = resp
            .json()
            .await
            .map_err(|_| anyhow!("Unexpected login response from provider."))?;
        let outcome = classify_login_response(&self.base_url, login)?;

        if matches!(outcome, LoginOutcome::Authenticated) {
            self.finish_login(&org_id).await;
        }

        Ok(outcome)
    }

    async fn finish_login(&mut self, org_id: &str) {
        self.session_candidate = true;
        self.hydrate_post_login_session().await;
        self.save_cookies();
        let masked_user = if self.config.username.len() > 4 {
            format!(
                "***{}",
                &self.config.username[self.config.username.len() - 4..]
            )
        } else {
            "***".to_string()
        };
        tracing::info!("Logged in as {} (org: {})", masked_user, org_id);
    }

    async fn hydrate_post_login_session(&mut self) {
        if let Err(err) = self.try_hydrate_post_login_session().await {
            tracing::warn!(
                "post-login session hydration failed; continuing without browser-parity cookies: {err:#}"
            );
        }
    }

    async fn try_hydrate_post_login_session(&mut self) -> Result<()> {
        let route_url = format!("{}/HilanCenter/Login/Route.aspx?mode=2", self.base_url);

        tracing::debug!("GET {} (post-login hydration)", route_url);
        let route_resp = self
            .client
            .get(&route_url)
            .send()
            .await
            .context("GET post-login route")?;
        let route_status = route_resp.status();
        let final_url = route_resp.url().to_string();
        // Cookies are committed on header receipt; the body is unused. Drop the
        // response without buffering it.
        drop(route_resp);
        if !route_status.is_success() {
            bail!(
                "post-login route returned HTTP {} at {}",
                route_status,
                final_url
            );
        }

        let home_url = format!("{}/Hilannetv2/ng/management/home", self.base_url);
        let initial_data_url = format!(
            "{}/Hilannetv2/Services/Public/WS/HGeneralApiapi.asmx/GetAppInitialData",
            self.base_url
        );

        tracing::debug!("POST {} (post-login hydration)", initial_data_url);
        let initial_resp = self
            .client
            .post(&initial_data_url)
            .header("Content-Type", "application/json")
            .header("X-Requested-With", "XMLHttpRequest")
            .header("Referer", home_url.as_str())
            .body("{}")
            .send()
            .await
            .context("POST post-login app initial data")?;
        let initial_status = initial_resp.status();
        drop(initial_resp);
        if !initial_status.is_success() {
            bail!(
                "post-login app initial data returned HTTP {}",
                initial_status
            );
        }

        Ok(())
    }

    /// Persist session cookies (including any trusted-browser cookie) to disk
    /// for reuse across CLI invocations.
    /// Skips persistence when SHAON_PASSWORD is set without SHAON_MASTER_KEY.
    pub fn save_cookies(&self) {
        if self.config.should_skip_local_cache() {
            return;
        }

        let cookie_dir = crate::config::subdomain_dir(&self.config.subdomain);
        if fs::create_dir_all(&cookie_dir).is_err() {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&cookie_dir, fs::Permissions::from_mode(0o700));
        }
        let cookie_path = cookie_dir.join("cookies.json");
        let serialized = {
            let store = self.cookie_store.lock().unwrap();
            let mut plaintext = Vec::new();
            if cookie_store::serde::json::save_incl_expired_and_nonpersistent(
                &store,
                &mut plaintext,
            )
            .is_err()
            {
                return;
            }
            plaintext
        };

        let local_master_key = match self.config.get_local_master_key() {
            Ok(key) => key,
            Err(e) => {
                tracing::debug!(
                    "could not load local master key, skipping cookie persistence: {e}"
                );
                return;
            }
        };

        let key = match derive_local_dek(&local_master_key, COOKIE_CACHE_KEY_INFO) {
            Ok(key) => key,
            Err(e) => {
                tracing::debug!(
                    "could not derive cookie encryption key, skipping persistence: {e}"
                );
                return;
            }
        };

        let encrypted = match encrypt_cookie_blob(&key, &serialized) {
            Ok(encrypted) => encrypted,
            Err(e) => {
                tracing::debug!("could not encrypt session cookies, skipping persistence: {e}");
                return;
            }
        };

        if fs::write(&cookie_path, encrypted).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&cookie_path, fs::Permissions::from_mode(0o600));
            }
            tracing::debug!(
                "saved encrypted session cookies to {}",
                cookie_path.display()
            );
        }
    }

    pub async fn payslip(&mut self, month: Date, output: Option<&Path>) -> Result<PayslipDownload> {
        let bytes = self.password_protected_payslip_bytes(month).await?;
        let path = self.resolve_payslip_path(month, output)?;
        write_private_file(&path, &bytes)?;

        Ok(PayslipDownload {
            month,
            path,
            size_bytes: bytes.len(),
        })
    }

    pub async fn payslip_pdf_bytes(&mut self, month: Date) -> Result<Vec<u8>> {
        let user_id = self.personal_file_user_id().await?;
        let url = format!(
            "{}/Hilannetv2/PersonalFile/PdfPaySlip.aspx?Date=01/{:02}/{:04}&UserId={}",
            self.base_url,
            month.month(),
            month.year(),
            user_id
        );

        let label = format!("Payslip {}", month.strftime("%Y-%m"));
        self.personal_file_pdf(&label, &url).await
    }

    pub async fn password_protected_payslip_bytes(&mut self, month: Date) -> Result<Vec<u8>> {
        let bytes = self.payslip_pdf_bytes(month).await?;
        let secret = self.config.get_password()?;
        seal_pdf(&bytes, secret.expose_secret()).context("password-protect payslip PDF")
    }

    /// Download the annual Form 106 for `year`, sealed with the Hilan password like a payslip.
    pub async fn form106(&mut self, year: i32, output: Option<&Path>) -> Result<Form106Download> {
        let bytes = self.password_protected_form106_bytes(year).await?;
        let path = self.resolve_payroll_document_path(format!("form106-{year}.pdf"), output);
        write_private_file(&path, &bytes)?;

        Ok(Form106Download {
            year,
            path,
            size_bytes: bytes.len(),
        })
    }

    pub async fn password_protected_form106_bytes(&mut self, year: i32) -> Result<Vec<u8>> {
        let user_id = self.personal_file_user_id().await?;
        let url = format!(
            "{}/Hilannetv2/PersonalFile/Pdf106.aspx/Pdf106-{year}.pdf?UserId={user_id}&Year={year}",
            self.base_url
        );
        let bytes = self
            .personal_file_pdf(&format!("Form 106 {year}"), &url)
            .await?;
        let secret = self.config.get_password()?;
        seal_pdf(&bytes, secret.expose_secret()).context("password-protect Form 106 PDF")
    }

    /// `UserId` query value for personal-file documents: `{orgId}{username}`.
    async fn personal_file_user_id(&mut self) -> Result<String> {
        self.ensure_authenticated().await?;
        if self.org_id.is_none() {
            self.org_id = Some(crate::api::bootstrap(self).await?.org_id);
        }
        let org_id = self
            .org_id
            .as_ref()
            .context("missing org ID after fetching personal-file context")?;
        Ok(format!("{}{}", org_id, self.config.username))
    }

    /// GET a personal-file PDF. Hilan answers an unavailable document with an HTML page.
    async fn personal_file_pdf(&mut self, label: &str, url: &str) -> Result<Vec<u8>> {
        tracing::debug!("GET {label} (UserId=<redacted>)");
        let bytes = self
            .send_bytes_with_retry(&format!("GET {label}"), url)
            .await?;
        if !bytes.starts_with(b"%PDF") {
            bail!(
                "{label} download did not return a PDF. The session may be invalid or the document is unavailable."
            );
        }
        Ok(bytes)
    }

    pub async fn viewable_payslip_pdf_bytes(&mut self, month: Date) -> Result<Vec<u8>> {
        self.payslip_pdf_bytes(month).await
    }

    pub async fn salary(&mut self, months: u32) -> Result<SalarySummary> {
        if months == 0 {
            bail!("months must be greater than 0");
        }

        self.ensure_authenticated().await?;

        match crate::api::get_salary_initial(self).await {
            Ok(data) => match self.salary_summary_from_initial_data(&data, months) {
                Ok(summary) => return Ok(summary),
                Err(err) => {
                    tracing::debug!("salary ASMX data insufficient, falling back to HTML: {err}");
                }
            },
            Err(err) => {
                if err
                    .chain()
                    .any(|cause| cause.is::<TwoFactorRequiredError>())
                {
                    return Err(err);
                }
                tracing::debug!("salary ASMX request failed, falling back to HTML: {err}");
            }
        }

        self.salary_from_html(months).await
    }

    async fn salary_from_html(&mut self, months: u32) -> Result<SalarySummary> {
        let latest_month = shift_month(ZonedDateTime::now().date(), -1)?;
        let offset = i32::try_from(months - 1).context("salary month range is too large")?;
        let oldest_month = shift_month(latest_month, -offset)?;
        let month_range = oldest_month
            .series(1.month())
            .take(months as usize)
            .collect();
        let date_picker_state = format!(
            "01/{:02}/{:04},0,30/{:02}/{:04},0",
            oldest_month.month(),
            oldest_month.year(),
            latest_month.month(),
            latest_month.year()
        );

        let url = format!(
            "{}/Hilannetv2/PersonalFile/SalaryAllSummary.aspx",
            self.base_url
        );

        // Fast path: POST with just the date picker state (no ViewState).
        let direct_html = self.post_salary_page(&url, &date_picker_state, &[]).await?;
        let html = if contains_salary_rows(&direct_html)? {
            direct_html
        } else {
            // Full form replay: GET the page first to obtain ViewState and all
            // form fields, then POST with the complete form plus date range.
            let (get_html, fields) = self
                .get_aspx_form(&url)
                .await
                .context("GET salary summary page for form fields")?;

            // If the initial GET already contains salary rows for the default
            // period, try that before a second POST.
            if contains_salary_rows(&get_html)? {
                get_html
            } else {
                let all_fields: Vec<(String, String)> = fields.into_iter().collect();
                if all_fields.is_empty() {
                    bail!("Salary summary page did not return a salary table or ASP.NET hidden fields");
                }
                self.post_salary_page(&url, &date_picker_state, &all_fields)
                    .await?
            }
        };

        self.parse_salary_summary(&html, month_range)
    }

    fn salary_summary_from_initial_data(
        &self,
        data: &crate::api::SalaryInitialData,
        months: u32,
    ) -> Result<SalarySummary> {
        let requested = months as usize;
        let selected_months = parse_selected_salary_months(data)?;
        let available = selected_months.len().min(data.table_data.len());
        if available == 0 {
            bail!("salary ASMX response did not include any salary rows");
        }

        let label = data
            .table_columns
            .iter()
            .find(|column| column.name == "Bruto")
            .map(|column| column.display_name.clone())
            .unwrap_or_else(|| "Bruto".to_string());

        let count = requested.min(available);
        let months_slice = &selected_months[selected_months.len() - count..];
        let rows_slice = &data.table_data[data.table_data.len() - count..];
        let entries: Vec<SalaryEntry> = months_slice
            .iter()
            .cloned()
            .zip(rows_slice.iter())
            .map(|(month, row)| {
                Ok(SalaryEntry {
                    month,
                    amount: salary_amount(row, "Bruto")?,
                })
            })
            .collect::<Result<_>>()?;

        let percent_diff = entries
            .windows(2)
            .last()
            .and_then(|pair| percent_diff(pair[0].amount, pair[1].amount));

        Ok(SalarySummary {
            label,
            entries,
            percent_diff,
        })
    }

    fn resolve_payslip_path(&self, month: Date, output: Option<&Path>) -> Result<PathBuf> {
        if let Some(path) = output.filter(|path| !path.is_dir()) {
            return Ok(path.to_path_buf());
        }

        // Keep the existing rendering of locale-dependent specifiers such as %x.
        let format_config = StrtimeConfig::new().custom(PosixCustom::new());
        let filename = BrokenDownTime::from(month)
            .to_string_with_config(&format_config, self.config.payslip_fmt())
            .context("format payslip filename from payslip_format")?;
        Ok(self.resolve_payroll_document_path(filename, output))
    }

    fn resolve_payroll_document_path(
        &self,
        default_name: String,
        output: Option<&Path>,
    ) -> PathBuf {
        match output {
            Some(path) if path.is_dir() => path.join(default_name),
            Some(path) => path.to_path_buf(),
            None => self
                .config
                .payslip_folder
                .as_ref()
                .map(PathBuf::from)
                .unwrap_or_default()
                .join(default_name),
        }
    }

    async fn post_salary_page(
        &mut self,
        url: &str,
        date_picker_state: &str,
        hidden_fields: &[(String, String)],
    ) -> Result<String> {
        let mut form = Vec::with_capacity(hidden_fields.len() + 3);
        for (key, value) in hidden_fields {
            if key != "__DatePicker_State" {
                form.push((key.clone(), value.clone()));
            }
        }

        if !form.iter().any(|(key, _)| key == "__EVENTTARGET") {
            form.push(("__EVENTTARGET".to_string(), String::new()));
        }
        if !form.iter().any(|(key, _)| key == "__EVENTARGUMENT") {
            form.push(("__EVENTARGUMENT".to_string(), String::new()));
        }
        form.push((
            "__DatePicker_State".to_string(),
            date_picker_state.to_string(),
        ));

        tracing::debug!("POST {} ({} form fields)", url, form.len());
        let response = self
            .send_with_retry("POST salary summary", true, |c| c.post(url).form(&form))
            .await?;
        if !response.status.is_success() {
            bail!(
                "Salary summary request failed with HTTP {}",
                response.status
            );
        }

        Ok(response.body)
    }

    fn parse_salary_summary(&self, html: &str, months: Vec<Date>) -> Result<SalarySummary> {
        let rows = extract_salary_rows(html)?;

        let (label, amounts) = rows
            .into_iter()
            .find_map(|row| {
                let (label, cells) = row.split_first()?;
                let amounts: Vec<u64> = cells
                    .iter()
                    .filter_map(|cell| extract_amount(cell))
                    .collect();
                if amounts.len() >= months.len() {
                    Some((label.clone(), amounts))
                } else {
                    None
                }
            })
            .ok_or_else(|| anyhow!("Could not find a salary row in the summary table"))?;

        let amounts = amounts[amounts.len() - months.len()..].to_vec();
        let entries: Vec<SalaryEntry> = months
            .into_iter()
            .zip(amounts)
            .map(|(month, amount)| SalaryEntry { month, amount })
            .collect();

        let percent_diff = entries
            .windows(2)
            .last()
            .and_then(|pair| percent_diff(pair[0].amount, pair[1].amount));

        Ok(SalarySummary {
            label,
            entries,
            percent_diff,
        })
    }

    /// Send an HTTP request with optional retry on transient errors and
    /// automatic re-authentication on session expiry.
    ///
    /// `build_request` is called on each attempt to produce a fresh `RequestBuilder`
    /// (since `send()` consumes it). Returns the final HTTP status, URL, and body.
    ///
    /// When `retryable` is `false` the request is sent exactly once — no retries
    /// on transient errors and no re-login on session expiry. Use `false` for
    /// state-changing write submissions that must not be replayed.
    /// Minimum delay between consecutive HTTP requests to avoid WAF/rate-limit blocks.
    const REQUEST_PACE_MS: u64 = 200;

    async fn send_with_retry(
        &mut self,
        label: &str,
        retryable: bool,
        build_request: impl Fn(&reqwest::Client) -> reqwest::RequestBuilder,
    ) -> Result<TextResponse> {
        const MAX_RETRIES: u32 = 3;

        let mut attempt = 0u32;
        loop {
            // Rate-pace: ensure minimum delay between requests (including retries)
            if let Some(last) = self.last_request_at {
                let elapsed = last.elapsed();
                let min_delay = Duration::from_millis(Self::REQUEST_PACE_MS);
                if elapsed < min_delay {
                    tokio::time::sleep(min_delay - elapsed).await;
                }
            }
            self.last_request_at = Some(tokio::time::Instant::now());
            let result = build_request(&self.client)
                .send()
                .await
                .map_err(without_request_url)
                .with_context(|| label.to_string());

            match result {
                Err(e) if retryable && attempt < MAX_RETRIES && is_transient(&e) => {
                    attempt += 1;
                    retry_backoff(attempt, MAX_RETRIES).await;
                }
                Err(e) => return Err(e),
                Ok(resp) => {
                    let needs_reauth = needs_reauth(&resp);

                    if retryable && needs_reauth && attempt < MAX_RETRIES {
                        tracing::debug!(
                            "session expired (status={}, url={}), re-authenticating",
                            resp.status(),
                            resp.url()
                        );
                        self.invalidate_session_state();
                        self.login().await?;
                        attempt += 1;
                        continue;
                    }
                    let status = resp.status();
                    let final_url = resp.url().to_string();
                    if retryable && is_transient_status(status) && attempt < MAX_RETRIES {
                        attempt += 1;
                        retry_backoff(attempt, MAX_RETRIES).await;
                        continue;
                    }
                    let body = resp
                        .text()
                        .await
                        .with_context(|| format!("read body from {label}"))?;
                    return Ok(TextResponse {
                        status,
                        final_url,
                        body,
                    });
                }
            }
        }
    }

    /// GET a URL with retry, returning the response as raw bytes.
    ///
    /// Used for binary downloads (e.g. payslip PDFs) that cannot go through
    /// `send_with_retry` (which reads the body as text).
    async fn send_bytes_with_retry(&mut self, label: &str, url: &str) -> Result<Vec<u8>> {
        const MAX_RETRIES: u32 = 3;
        let mut attempt = 0u32;
        loop {
            let result = self
                .client
                .get(url)
                .send()
                .await
                .map_err(without_request_url)
                .with_context(|| label.to_string());

            match result {
                Err(e) if attempt < MAX_RETRIES && is_transient(&e) => {
                    attempt += 1;
                    retry_backoff(attempt, MAX_RETRIES).await;
                }
                Err(e) => return Err(e),
                Ok(resp) => {
                    let needs_reauth = needs_reauth(&resp);
                    if needs_reauth && attempt < MAX_RETRIES {
                        self.invalidate_session_state();
                        self.login().await?;
                        attempt += 1;
                        continue;
                    }
                    let status = resp.status();
                    if is_transient_status(status) && attempt < MAX_RETRIES {
                        attempt += 1;
                        retry_backoff(attempt, MAX_RETRIES).await;
                        continue;
                    }
                    if !status.is_success() {
                        bail!("{label} returned HTTP {status}");
                    }
                    let body = resp
                        .bytes()
                        .await
                        .with_context(|| format!("read bytes from {label}"))?;
                    return Ok(body.to_vec());
                }
            }
        }
    }

    /// GET a URL and return the response body as text.
    ///
    /// Retries on transient errors and re-authenticates on session expiry.
    pub async fn get_text(&mut self, url: &str) -> Result<String> {
        let response = self
            .send_with_retry(&format!("GET {url}"), true, |c| c.get(url))
            .await?;
        if !response.status.is_success() {
            bail!("GET {url} returned HTTP {}", response.status);
        }
        Ok(response.body)
    }

    /// GET an .aspx page, parse ALL form fields from `<form id="aspnetForm">`, return (html, fields).
    ///
    /// Retries on transient errors and re-authenticates on session expiry.
    #[allow(dead_code)] // shared attendance/WebForms helper
    pub async fn get_aspx_form(&mut self, url: &str) -> Result<(String, BTreeMap<String, String>)> {
        tracing::debug!("GET (aspx form) {}", url);
        let response = self
            .send_with_retry(&format!("GET {url}"), true, |c| c.get(url))
            .await?;
        if !response.status.is_success() {
            bail!("GET {url} returned HTTP {}", response.status);
        }
        let html = response.body;
        let fields = parse_aspx_form_fields(&html);
        tracing::debug!("Parsed {} form fields from {}", fields.len(), url);
        Ok((html, fields))
    }

    /// POST an .aspx page with full form replay.
    ///
    /// Starts with `base_fields`, applies `overrides` (replacing existing keys or adding new ones),
    /// then adds the submit button field. POSTs as `application/x-www-form-urlencoded`.
    ///
    /// When `retryable` is `true`, retries on transient errors and re-authenticates
    /// on session expiry. Pass `false` for state-changing submissions (e.g. attendance
    /// writes) that must fire exactly once.
    #[allow(dead_code)] // shared attendance/WebForms helper
    pub async fn post_aspx_form(
        &mut self,
        url: &str,
        base_fields: &BTreeMap<String, String>,
        overrides: &[(&str, &str)],
        button_name: &str,
        button_value: &str,
        retryable: bool,
    ) -> Result<String> {
        self.post_aspx_merged(
            url,
            base_fields,
            overrides,
            &[(button_name, button_value)],
            retryable,
        )
        .await
    }

    /// POST an .aspx page using ASP.NET `__doPostBack` semantics.
    pub async fn post_aspx_event(
        &mut self,
        url: &str,
        base_fields: &BTreeMap<String, String>,
        overrides: &[(&str, &str)],
        event_target: &str,
        event_argument: &str,
        retryable: bool,
    ) -> Result<String> {
        self.post_aspx_merged(
            url,
            base_fields,
            overrides,
            &[
                ("__EVENTTARGET", event_target),
                ("__EVENTARGUMENT", event_argument),
            ],
            retryable,
        )
        .await
    }

    /// POST an ASP.NET async postback (UpdatePanel / ScriptManager).
    pub async fn post_aspx_async(
        &mut self,
        url: &str,
        base_fields: &BTreeMap<String, String>,
        overrides: &[(&str, &str)],
        script_manager: &str,
        event_target: &str,
    ) -> Result<String> {
        let sm_value = format!("{script_manager}|{event_target}");
        self.post_aspx_merged(
            url,
            base_fields,
            overrides,
            &[
                ("__EVENTTARGET", event_target),
                ("__EVENTARGUMENT", ""),
                ("__ASYNCPOST", "true"),
                (script_manager, &sm_value),
            ],
            true,
        )
        .await
    }

    /// POST an ASP.NET async UpdatePanel button postback with full browser fidelity.
    ///
    /// Sends `__ASYNCPOST=true`, ScriptManager field, `X-MicrosoftAjax: Delta=true` header,
    /// and `X-Requested-With: XMLHttpRequest`. Used for UpdatePanel button submits that
    /// require the server to see the request as an AJAX postback.
    pub async fn post_aspx_async_write(
        &mut self,
        url: &str,
        base_fields: &BTreeMap<String, String>,
        overrides: &[(&str, &str)],
        script_manager: &str,
        event_target: &str,
        retryable: bool,
    ) -> Result<String> {
        let sm_value = format!("{script_manager}|{event_target}");
        let mut merged: BTreeMap<String, String> = base_fields.clone();
        for &(key, value) in overrides {
            merged.insert(key.to_string(), value.to_string());
        }
        merged.insert("__EVENTTARGET".to_string(), String::new());
        merged.insert("__EVENTARGUMENT".to_string(), String::new());
        merged.insert("__ASYNCPOST".to_string(), "true".to_string());
        merged.insert(script_manager.to_string(), sm_value);
        self.send_async_write("async write", url, merged, retryable)
            .await
    }

    /// POST an ASP.NET async event write with explicit `__EVENTTARGET` / `__EVENTARGUMENT`
    /// and a caller-supplied ScriptManager value.
    pub async fn post_aspx_async_event_write(
        &mut self,
        url: &str,
        base_fields: &BTreeMap<String, String>,
        overrides: &[(&str, &str)],
        script_manager: &str,
        script_manager_value: &str,
        event_target: &str,
        event_argument: &str,
        retryable: bool,
    ) -> Result<String> {
        let mut merged: BTreeMap<String, String> = base_fields.clone();
        for &(key, value) in overrides {
            merged.insert(key.to_string(), value.to_string());
        }
        merged.insert("__EVENTTARGET".to_string(), event_target.to_string());
        merged.insert("__EVENTARGUMENT".to_string(), event_argument.to_string());
        merged.insert("__ASYNCPOST".to_string(), "true".to_string());
        merged.insert(script_manager.to_string(), script_manager_value.to_string());
        self.send_async_write("async event write", url, merged, retryable)
            .await
    }

    /// Non-retryable requests change state. Once one may have reached Hilan, only a
    /// valid delta or an explicit rejection (4xx, error page) settles its result.
    async fn send_async_write(
        &mut self,
        kind: &str,
        url: &str,
        fields: BTreeMap<String, String>,
        retryable: bool,
    ) -> Result<String> {
        let form_pairs: Vec<(String, String)> = fields.into_iter().collect();
        let xsrf_token = extract_xsrf_token(&form_pairs);
        let origin = self.base_url.clone();
        let label = format!("POST {url} ({kind})");

        let response = self
            .send_with_retry(&label, retryable, |c| {
                apply_browser_async_headers(
                    c.post(url).form(&form_pairs),
                    origin.as_str(),
                    url,
                    xsrf_token.as_str(),
                )
            })
            .await
            .map_err(|err| {
                if retryable || is_connect_error(&err) {
                    err
                } else {
                    WriteOutcomeUnknown(format!("{err:#}")).into()
                }
            })?;
        if !response.status.is_success() {
            let message = format!("{label} returned HTTP {}", response.status);
            if retryable || response.status.is_client_error() {
                bail!(message);
            }
            return Err(WriteOutcomeUnknown(message).into());
        }
        validate_async_write_response(&response.final_url, &response.body)?;
        Ok(response.body)
    }

    /// Merge base fields + overrides + extras, POST the form, and return the body.
    async fn post_aspx_merged(
        &mut self,
        url: &str,
        base_fields: &BTreeMap<String, String>,
        overrides: &[(&str, &str)],
        extras: &[(&str, &str)],
        retryable: bool,
    ) -> Result<String> {
        let mut merged: BTreeMap<String, String> = base_fields.clone();
        for &(key, value) in overrides.iter().chain(extras.iter()) {
            merged.insert(key.to_string(), value.to_string());
        }
        let form_pairs: Vec<(String, String)> = merged.into_iter().collect();

        let response = self
            .send_with_retry(&format!("POST {url}"), retryable, |c| {
                c.post(url).form(&form_pairs)
            })
            .await?;
        if !response.status.is_success() {
            bail!("POST {url} returned HTTP {}", response.status);
        }
        Ok(response.body)
    }

    /// Call an ASMX JSON API endpoint (`POST /Hilannetv2/Services/Public/WS/{service}.asmx/{method}`)
    /// with an empty `{}` body. Retries on transient errors and re-authenticates on session expiry.
    ///
    /// Use [`Self::asmx_call_with_body`] when the endpoint expects JSON parameters.
    pub async fn asmx_call(&mut self, service: &str, method: &str) -> Result<String> {
        self.asmx_call_with_body(service, method, "{}").await
    }

    /// Invoke a read-only ASMX JSON-RPC endpoint with an explicit JSON request body.
    pub async fn asmx_call_with_body(
        &mut self,
        service: &str,
        method: &str,
        body: &str,
    ) -> Result<String> {
        let url = format!(
            "{}/Hilannetv2/Services/Public/WS/{}.asmx/{}",
            self.base_url, service, method
        );

        tracing::debug!("POST (asmx) {}/{}", service, method);
        let response = self
            .send_with_retry(&format!("POST {url}"), true, |c| {
                c.post(&url)
                    .header("Content-Type", "application/json")
                    .body(body.to_string())
            })
            .await?;
        if !response.status.is_success() {
            match sanitize_error_body(&response.body) {
                Some(msg) => bail!(
                    "{service}/{method} returned HTTP {}: {}",
                    response.status,
                    msg
                ),
                None => bail!("{service}/{method} returned HTTP {}", response.status),
            }
        }
        Ok(response.body)
    }
}

/// Parse all form fields from an ASP.NET WebForms page.
///
/// Parse an ASP.NET async postback (UpdatePanel) delta response.
///
/// The delta format is a sequence of pipe-delimited fields:
/// `length|type|id|content|length|type|id|content|...`
///
/// Types: `updatePanel`, `hiddenField`, `scriptBlock`, `pageTitle`, etc.
/// Returns a map of `(type, id) → content` for all entries.
pub fn parse_aspx_delta(delta: &str) -> BTreeMap<(String, String), String> {
    parse_aspx_delta_checked(delta).unwrap_or_default()
}

fn parse_aspx_delta_checked(delta: &str) -> Result<BTreeMap<(String, String), String>> {
    let mut result = BTreeMap::new();
    let mut pos = 0;
    let bytes = delta.as_bytes();

    while pos < bytes.len() {
        // Read length (digits until '|')
        let len_end = match delta[pos..].find('|') {
            Some(i) => pos + i,
            None => bail!("missing length delimiter at byte {pos}"),
        };
        let len_str = &delta[pos..len_end];
        let content_len: usize = len_str
            .parse()
            .with_context(|| format!("invalid content length '{len_str}' at byte {pos}"))?;
        pos = len_end + 1;

        // Read type (until '|')
        let type_end = match delta[pos..].find('|') {
            Some(i) => pos + i,
            None => bail!("missing entry type delimiter at byte {pos}"),
        };
        let entry_type = delta[pos..type_end].to_string();
        pos = type_end + 1;

        // Read id (until '|')
        let id_end = match delta[pos..].find('|') {
            Some(i) => pos + i,
            None => bail!("missing entry id delimiter at byte {pos}"),
        };
        let entry_id = delta[pos..id_end].to_string();
        pos = id_end + 1;

        // Read content (exactly content_len chars)
        let Some((content, consumed_bytes)) = take_chars(&delta[pos..], content_len) else {
            bail!("delta content shorter than declared length {content_len} at byte {pos}");
        };
        let content = content.to_string();
        pos += consumed_bytes;

        // Skip trailing '|'
        if pos < delta.len() && bytes[pos] == b'|' {
            pos += 1;
        }

        result.insert((entry_type, entry_id), content);
    }

    Ok(result)
}

fn validate_async_write_response(final_url: &str, body: &str) -> Result<()> {
    let unknown = |reason: String| -> Result<()> { Err(WriteOutcomeUnknown(reason).into()) };

    if is_login_path(final_url) {
        return unknown(format!("redirected to login or landing page ({final_url})"));
    }

    let trimmed = body.trim_start();
    if looks_like_html_document(trimmed) {
        return unknown("received HTML instead of ASP.NET delta".to_string());
    }

    let entries = match parse_aspx_delta_checked(trimmed) {
        Ok(entries) => entries,
        Err(err) => return unknown(format!("response was not a valid ASP.NET delta: {err}")),
    };
    if entries.is_empty() {
        return unknown("received an empty ASP.NET delta".to_string());
    }

    for ((entry_type, _), content) in &entries {
        if entry_type != "pageRedirect" {
            continue;
        }
        let target = urlencoding::decode(content)
            .map(|decoded| decoded.into_owned())
            .unwrap_or_else(|_| content.clone());
        if target.to_ascii_lowercase().contains("/error.aspx") {
            bail!("async write rejected by server: redirected to {target}");
        }
        return unknown(format!("redirected by ASP.NET delta to {target}"));
    }

    Ok(())
}

fn extract_xsrf_token(form_pairs: &[(String, String)]) -> String {
    form_pairs
        .iter()
        .find(|(key, _)| key == "H-XSRF-Token")
        .map(|(_, value)| value.clone())
        .unwrap_or_default()
}

fn apply_browser_async_headers(
    builder: reqwest::RequestBuilder,
    origin: &str,
    referer: &str,
    xsrf_token: &str,
) -> reqwest::RequestBuilder {
    // NOTE: Do NOT set Content-Type here. reqwest::RequestBuilder::header()
    // appends (does not replace); since callers invoke .form() before this,
    // adding Content-Type here would create a duplicate Content-Type header
    // and IIS rejects the request with HTTP 400 "invalid header name".
    // Browser sends Content-Type: application/x-www-form-urlencoded; charset=UTF-8,
    // but the server also accepts the no-charset variant set by .form().
    builder
        .header("Accept", "*/*")
        .header("Accept-Language", BROWSER_ACCEPT_LANGUAGE)
        .header("X-MicrosoftAjax", "Delta=true")
        .header("X-Requested-With", "XMLHttpRequest")
        .header("Cache-Control", "no-cache")
        .header("H-XSRF-Token", xsrf_token)
        .header("Origin", origin)
        .header("Referer", referer)
}

fn take_chars(s: &str, char_len: usize) -> Option<(&str, usize)> {
    if char_len == 0 {
        return Some((&s[..0], 0));
    }

    let total_chars = s.chars().count();
    if char_len > total_chars {
        return None;
    }

    let end = if char_len == total_chars {
        s.len()
    } else {
        s.char_indices().nth(char_len).map(|(idx, _)| idx)?
    };

    Some((&s[..end], end))
}

/// Looks for `<form id="aspnetForm">` first; falls back to the first `<form>` if not found.
/// Extracts hidden inputs, text inputs, checkboxes, selects, and textareas.
/// Skips `input[type=submit]` (buttons are added explicitly by the caller).
pub fn parse_aspx_form_fields(html: &str) -> BTreeMap<String, String> {
    let document = Html::parse_document(html);
    let mut fields = BTreeMap::new();

    // Try aspnetForm first, fall back to first <form>
    let form_root = document
        .select(&FORM_ASPNET_SEL)
        .next()
        .or_else(|| document.select(&FORM_FALLBACK_SEL).next());

    let Some(form) = form_root else {
        return fields;
    };

    // hidden + text inputs
    for input in form.select(&FORM_INPUT_SEL) {
        let el = input.value();
        let input_type = el.attr("type").unwrap_or("text").to_lowercase();
        let Some(name) = el.attr("name") else {
            continue;
        };
        if name.is_empty() {
            continue;
        }

        match input_type.as_str() {
            "submit" | "button" | "image" | "reset" => continue,
            "checkbox" => {
                if el.attr("checked").is_some() {
                    fields.insert(name.to_string(), "on".to_string());
                }
            }
            "radio" => {
                if el.attr("checked").is_some() {
                    let value = el.attr("value").unwrap_or("on");
                    fields.insert(name.to_string(), value.to_string());
                }
            }
            _ => {
                // hidden, text, password, etc.
                let value = el.attr("value").unwrap_or("");
                fields.insert(name.to_string(), value.to_string());
            }
        }
    }

    // select elements
    for select in form.select(&FORM_SELECT_SEL) {
        let Some(name) = select.value().attr("name") else {
            continue;
        };
        if name.is_empty() {
            continue;
        }

        // Prefer the option with `selected` attribute, otherwise first option
        let chosen = select
            .select(&FORM_SELECTED_OPTION_SEL)
            .next()
            .or_else(|| select.select(&FORM_OPTION_SEL).next());

        if let Some(opt) = chosen {
            let value = opt.value().attr("value").unwrap_or("");
            fields.insert(name.to_string(), value.to_string());
        }
    }

    // textarea elements
    for textarea in form.select(&FORM_TEXTAREA_SEL) {
        let Some(name) = textarea.value().attr("name") else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        let text: String = textarea.text().collect();
        fields.insert(name.to_string(), text);
    }

    fields
}

/// Format form fields for dry-run display, masking sensitive values.
#[allow(dead_code)] // shared attendance/WebForms helper
pub fn format_form_fields_for_display(
    fields: &BTreeMap<String, String>,
    overrides: &[(&str, &str)],
) -> String {
    let mut lines = Vec::new();

    // Sensitive patterns to mask
    let sensitive_patterns = ["__VIEWSTATE", "password", "Password", "token", "Token"];

    let override_map: std::collections::HashMap<&str, &str> = overrides.iter().copied().collect();

    for (key, value) in fields {
        let override_value = override_map.get(key.as_str());
        let (display_source, marker) = match override_value {
            Some(ov) => (*ov, " [OVERRIDE]"),
            None => (value.as_str(), ""),
        };

        let display_value =
            if sensitive_patterns.iter().any(|pat| key.contains(pat)) && display_source.len() > 8 {
                format!(
                    "{}...({} chars)",
                    &display_source[..4],
                    display_source.len()
                )
            } else if display_source.len() > 80 {
                format!(
                    "{}...({} chars)",
                    &display_source[..40],
                    display_source.len()
                )
            } else {
                display_source.to_string()
            };

        lines.push(format!("  {key} = {display_value}{marker}"));
    }

    // Show overrides that aren't already in fields
    for &(key, value) in overrides {
        if !fields.contains_key(key) {
            lines.push(format!("  {key} = {value} [NEW]"));
        }
    }

    lines.join("\n")
}

/// Write a sensitive document, creating parent directories, readable only by the owner.
fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .with_context(|| format!("create output directory {}", parent.display()))?;
    }
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("open {} for writing", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .with_context(|| format!("chmod 600 {}", path.display()))?;
    }
    std::io::Write::write_all(&mut file, bytes).with_context(|| format!("write {}", path.display()))
}

fn contains_salary_rows(html: &str) -> Result<bool> {
    Ok(!extract_salary_rows(html)?.is_empty())
}

fn extract_salary_rows(html: &str) -> Result<Vec<Vec<String>>> {
    let document = Html::parse_document(html);
    let selector = Selector::parse("tr.RSGrid, tr.ARSGrid")
        .map_err(|_| anyhow!("failed to build salary row selector"))?;
    let cell_selector =
        Selector::parse("td").map_err(|_| anyhow!("failed to build salary cell selector"))?;

    let rows = document
        .select(&selector)
        .map(|row| {
            row.select(&cell_selector)
                .map(|cell| {
                    cell.text()
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|row| !row.is_empty())
        .collect();

    Ok(rows)
}

fn extract_amount(cell: &str) -> Option<u64> {
    let digits: String = cell.chars().filter(|ch| ch.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

fn parse_selected_salary_months(data: &crate::api::SalaryInitialData) -> Result<Vec<Date>> {
    let raw_months: Vec<&str> = if data.selected_dates.is_empty() {
        data.selected_single_date
            .iter()
            .map(String::as_str)
            .collect()
    } else {
        data.selected_dates.iter().map(String::as_str).collect()
    };

    if raw_months.is_empty() {
        bail!("salary ASMX response did not include selected months");
    }

    raw_months
        .into_iter()
        .map(parse_salary_month_token)
        .collect()
}

fn parse_salary_month_token(token: &str) -> Result<Date> {
    Date::strptime("%d/%m/%Y", format!("01/{token}"))
        .with_context(|| format!("parse salary month token {token}"))
}

fn salary_amount(row: &BTreeMap<String, serde_json::Value>, key: &str) -> Result<u64> {
    let value = row
        .get(key)
        .with_context(|| format!("salary ASMX row missing {key}"))?;

    match value {
        serde_json::Value::Number(number) => number
            .as_u64()
            .or_else(|| number.as_f64().map(|value| value.round() as u64))
            .with_context(|| format!("salary ASMX {key} is not a finite amount")),
        serde_json::Value::String(text) => extract_amount(text)
            .with_context(|| format!("salary ASMX {key} string did not contain digits")),
        other => bail!("salary ASMX {key} has unsupported value type: {other}"),
    }
}

fn load_cookie_store(config: &Config, cookie_path: &Path) -> Result<cookie_store::CookieStore> {
    let encrypted =
        fs::read(cookie_path).with_context(|| format!("read {}", cookie_path.display()))?;
    let local_master_key = config.get_local_master_key()?;
    let key = derive_local_dek(&local_master_key, COOKIE_CACHE_KEY_INFO)?;
    let decrypted = decrypt_cookie_blob(&key, &encrypted)?;

    cookie_store::serde::json::load(Cursor::new(decrypted))
        .map_err(|e| anyhow!("deserialize decrypted cookie store JSON: {e}"))
}

fn derive_local_dek(
    local_master_key: &[u8; LOCAL_MASTER_KEY_LEN],
    info: &[u8],
) -> Result<[u8; COOKIE_KEY_LEN]> {
    let hkdf = Hkdf::<Sha256>::new(Some(LOCAL_KEY_DERIVATION_SALT), local_master_key);
    let mut key = [0_u8; COOKIE_KEY_LEN];
    hkdf.expand(info, &mut key)
        .map_err(|e| anyhow!("derive local DEK: {e}"))?;
    Ok(key)
}

fn encrypt_cookie_blob(key: &[u8; COOKIE_KEY_LEN], plaintext: &[u8]) -> Result<Vec<u8>> {
    let cipher =
        Aes256Gcm::new_from_slice(key).map_err(|e| anyhow!("build AES-256-GCM cipher: {e}"))?;

    let mut nonce_bytes = [0_u8; COOKIE_NONCE_LEN];
    let mut rng = rand::rngs::OsRng;
    rand::RngCore::fill_bytes(&mut rng, &mut nonce_bytes);
    let nonce =
        Nonce::try_from(&nonce_bytes[..]).map_err(|e| anyhow!("build AES-GCM nonce: {e}"))?;

    let ciphertext = cipher
        .encrypt(&nonce, plaintext)
        .map_err(|e| anyhow!("encrypt cookie blob: {e}"))?;

    let mut out = Vec::with_capacity(COOKIE_NONCE_LEN + ciphertext.len());
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

fn decrypt_cookie_blob(key: &[u8; COOKIE_KEY_LEN], encrypted: &[u8]) -> Result<Vec<u8>> {
    if encrypted.len() < COOKIE_NONCE_LEN {
        bail!("encrypted cookie blob shorter than nonce");
    }

    let cipher =
        Aes256Gcm::new_from_slice(key).map_err(|e| anyhow!("build AES-256-GCM cipher: {e}"))?;
    let (nonce_bytes, ciphertext) = encrypted.split_at(COOKIE_NONCE_LEN);
    let nonce = Nonce::try_from(nonce_bytes).map_err(|e| anyhow!("build AES-GCM nonce: {e}"))?;

    cipher
        .decrypt(&nonce, ciphertext)
        .map_err(|e| anyhow!("decrypt cookie blob: {e}"))
}

pub(crate) fn shift_month(date: Date, months: i32) -> Result<Date, jiff::Error> {
    date.first_of_month()
        .checked_add(Span::new().try_months(months)?)
}

/// Signed percentage change from `previous` to `current`.
/// Returns `None` when `previous` is zero (division by zero).
fn percent_diff(previous: u64, current: u64) -> Option<f64> {
    if previous == 0 {
        None
    } else {
        Some((current as f64 - previous as f64) / previous as f64 * 100.0)
    }
}

/// Strip the request URL from a `reqwest` error before it enters the error chain.
///
/// Personal-file URLs embed `UserId = org ID + username`, and `reqwest`'s
/// `Display`/`Debug` print the full URL on transport errors. The label kept by
/// the caller already says which document failed; the URL adds only the user
/// ID.
fn without_request_url(err: reqwest::Error) -> reqwest::Error {
    err.without_url()
}

/// Check whether an error is transient (connection reset, timeout, etc.)
/// and therefore worth retrying.
fn is_transient(err: &anyhow::Error) -> bool {
    for cause in err.chain() {
        if let Some(req_err) = cause.downcast_ref::<reqwest::Error>() {
            if req_err.is_timeout() || req_err.is_connect() || req_err.is_request() {
                return true;
            }
        }
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>() {
            return matches!(
                io_err.kind(),
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::TimedOut
            );
        }
    }
    false
}

/// Whether the request failed before a connection existed, so Hilan never received it.
fn is_connect_error(err: &anyhow::Error) -> bool {
    err.chain()
        .filter_map(|cause| cause.downcast_ref::<reqwest::Error>())
        .any(reqwest::Error::is_connect)
}

/// Check whether an HTTP status code is a transient server error.
fn is_transient_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 500 | 502 | 503)
}

/// Detect whether a response was redirected to the Hilan login page,
/// indicating session expiry. Checks the final URL after redirect following.
fn needs_reauth(resp: &reqwest::Response) -> bool {
    resp.status() == reqwest::StatusCode::UNAUTHORIZED
        || resp.status() == reqwest::StatusCode::FORBIDDEN
        || is_login_redirect(resp)
}

fn is_login_redirect(resp: &reqwest::Response) -> bool {
    is_login_path(resp.url().path())
}

fn is_login_path(path_or_url: &str) -> bool {
    let path = path_or_url.to_lowercase();
    path.contains("/login")
        || path.contains("/signin")
        || path.contains("/logon")
        || path.contains("/hilancenter")
}

fn looks_like_html_document(body: &str) -> bool {
    body.trim_start().starts_with('<')
}

/// Sleep with exponential backoff: 500ms, 1s, 2s, ...
async fn retry_backoff(attempt: u32, max_retries: u32) {
    let delay = Duration::from_millis(500 * 2u64.pow(attempt - 1));
    eprintln!("Retrying in {delay:?} (attempt {attempt}/{max_retries})");
    tokio::time::sleep(delay).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::HilanProvider;
    use hr_core::{AttendanceChange, AttendanceProvider, FixTarget, WriteMode};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Mutex;

    #[tokio::test]
    async fn production_http_client_rejects_cleartext_hilan_urls() {
        let cookie_store = Arc::new(CookieStoreMutex::new(cookie_store::CookieStore::default()));
        let client = build_production_http_client(cookie_store).unwrap();
        let error = client.get("http://127.0.0.1:9/").send().await.unwrap_err();
        assert!(
            error.is_builder(),
            "expected local scheme rejection: {error}"
        );
    }

    #[tokio::test]
    async fn status_reads_exit_times_with_one_batched_request() {
        let month_html = r#"<html><form id="aspnetForm">
            <input type="hidden" name="ctl00$mp$currentMonth" value="01/12/2026" />
            <input type="hidden" name="ctl00$mp$hCurrentItemId" value="460627" />
            </form><table><tr><td class="cDIES CSD" Days="9831" aria-label="1" title="9:00">
            <table><tr><td class="dTS">1</td></tr><tr><td class="calendarMessageCell"><div class="cDM">9:00</div></td></tr></table>
            </td><td class="cDIES CSD" Days="9837" aria-label="7" title="5:55">
            <table><tr><td class="dTS">7</td></tr><tr><td class="calendarMessageCell"><div class="cDM">5:55</div></td></tr></table>
            </td></tr></table></html>"#;
        let selected_day = |day: i8, row: i8, entry: &str, exit: &str| {
            format!(
                r#"<table><tr id="ctl00_mp_RG_Days_460627_2026_12_row_{row}">
                <td id="cellOf_ReportDate_row_{row}" ov="{day:02}/12 יום"></td><td><table>
                <tr id="ctl00_mp_RG_Days_460627_2026_12_EmployeeReports_row_{row}_1">
                <td><input name="ctl00$mp$RG_Days_460627_2026_12$cellOf_ManualEntry_EmployeeReports_row_{row}_1$ManualEntry_EmployeeReports_row_{row}_1" value="{entry}" /></td>
                <td><input name="ctl00$mp$RG_Days_460627_2026_12$cellOf_ManualExit_EmployeeReports_row_{row}_1$ManualExit_EmployeeReports_row_{row}_1" value="{exit}" /></td>
                </tr></table></td></tr></table>"#
            )
        };
        let (base_url, server, requests) = spawn_test_server(vec![
            http_response(month_html, "text/html; charset=utf-8"),
            async_delta_response(&[(
                "updatePanel",
                "ctl00_mp_upDays",
                &format!(
                    "{}{}",
                    selected_day(1, 1, "09:00", "18:00"),
                    selected_day(7, 0, "09:30", "15:25")
                ),
            )]),
        ]);
        let mut client = build_test_client_with_config(
            base_url,
            false,
            Config {
                subdomain: "no-local-tests".to_string(),
                username: "12345".to_string(),
                password: None,
                payslip_folder: None,
                payslip_format: None,
            },
        );
        let calendar =
            crate::attendance::read_status_calendar(&mut client, jiff::civil::date(2026, 12, 1))
                .await
                .unwrap();
        server.join().unwrap();
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let body = parse_form_body(&requests[1].body);
        assert_eq!(body.get("__calendarSelectedDays").unwrap(), ",9831,9837");
        assert_eq!(requests[1].method, "POST");
        assert_eq!(
            calendar.days[1].entry_time.as_deref(),
            Some("09:30"),
            "status entry must not be the total-hours cell"
        );
        assert_eq!(calendar.days[0].entry_time.as_deref(), Some("09:00"));
        assert_eq!(calendar.days[0].exit_time.as_deref(), Some("18:00"));
        assert_eq!(calendar.days[0].total_hours.as_deref(), Some("9:00"));
        assert_eq!(calendar.days[1].exit_time.as_deref(), Some("15:25"));
        assert_eq!(calendar.days[1].total_hours.as_deref(), Some("5:55"));
    }

    #[tokio::test]
    async fn status_degrades_when_exit_lookup_returns_html() {
        let month_html = r#"<html><form id="aspnetForm">
            <input type="hidden" name="ctl00$mp$currentMonth" value="01/12/2026" />
            <input type="hidden" name="ctl00$mp$hCurrentItemId" value="460627" />
            </form><table><tr><td class="cDIES CSD" Days="9831" aria-label="1" title="9:00">
            <table><tr><td class="dTS">1</td></tr><tr><td class="calendarMessageCell"><div class="cDM">9:00</div></td></tr></table>
            </td></tr></table></html>"#;
        let (base_url, server, _) = spawn_test_server(vec![
            http_response(month_html, "text/html; charset=utf-8"),
            http_response("<html>session expired</html>", "text/html; charset=utf-8"),
        ]);
        let mut client = build_test_client_with_config(
            base_url,
            false,
            Config {
                subdomain: "no-local-tests".to_string(),
                username: "12345".to_string(),
                password: None,
                payslip_folder: None,
                payslip_format: None,
            },
        );
        let calendar =
            crate::attendance::read_status_calendar(&mut client, jiff::civil::date(2026, 12, 1))
                .await
                .expect("status must succeed when optional exit lookup fails");
        server.join().unwrap();
        assert_eq!(calendar.days.len(), 1);
        assert_eq!(
            calendar.days[0].entry_time, None,
            "failed lookup must not expose total hours as entry"
        );
        assert_eq!(calendar.days[0].exit_time, None);
        assert_eq!(calendar.days[0].total_hours.as_deref(), Some("9:00"));
    }

    #[test]
    fn payslip_path_keeps_default_and_custom_date_formats() {
        let mut client = HilanClient::new(Config {
            subdomain: "shaon-payslip-filename-test".to_string(),
            username: "12345".to_string(),
            password: None,
            payslip_folder: None,
            payslip_format: None,
        })
        .unwrap();
        let month = jiff::civil::date(2026, 4, 1);
        assert_eq!(
            client.resolve_payslip_path(month, None).unwrap(),
            Path::new("2026-04.pdf")
        );

        client.config.payslip_format = Some("%B-%Y (%x).pdf".to_string());
        assert_eq!(
            client.resolve_payslip_path(month, None).unwrap(),
            Path::new("April-2026 (04/01/26).pdf"),
        );
    }

    #[cfg(unix)]
    #[test]
    fn private_file_is_owner_only_before_replacement_bytes_are_written() {
        use std::os::unix::fs::PermissionsExt;

        // The payload is larger than any pipe buffer, so `write_private_file`
        // is still blocked in its write when the reader, after one byte, reads
        // the permission bits. A chmod after the write cannot hide the bug.
        let home = test_home_dir("private-file-replacement-permissions");
        std::fs::create_dir_all(&home).unwrap();
        let path = home.join("payroll.fifo");
        #[allow(unsafe_code)] // libc::mkfifo has no safe wrapper in std
        unsafe {
            assert_eq!(
                libc::mkfifo(
                    std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
                        .unwrap()
                        .as_ptr(),
                    0o644
                ),
                0,
                "mkfifo failed: {}",
                std::io::Error::last_os_error()
            );
        }

        let reader_mode = std::thread::scope(|scope| {
            let observer = {
                let path = path.clone();
                scope.spawn(move || {
                    let mut file = std::fs::File::open(&path).unwrap();
                    let mut first_byte = [0u8; 1];
                    file.read_exact(&mut first_byte).unwrap();
                    let mode = file.metadata().unwrap().permissions().mode() & 0o777;
                    std::io::copy(&mut file, &mut std::io::sink()).unwrap();
                    mode
                })
            };
            write_private_file(&path, &vec![0u8; 1024 * 1024]).unwrap();
            observer.join().unwrap()
        });

        assert_eq!(
            reader_mode, 0o600,
            "replacement bytes must only be written after the file is owner-only"
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    fn test_home_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "hilan-client-tests-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn build_test_client(base_url: String, session_candidate: bool) -> HilanClient {
        let config = Config {
            subdomain: "acme".to_string(),
            username: "12345".to_string(),
            password: None,
            payslip_folder: None,
            payslip_format: None,
        };
        config
            .store_credentials("s3cret", &[0x44; LOCAL_MASTER_KEY_LEN])
            .unwrap();
        build_test_client_with_config(base_url, session_candidate, config)
    }

    fn build_test_client_with_config(
        base_url: String,
        session_candidate: bool,
        config: Config,
    ) -> HilanClient {
        let parsed = reqwest::Url::parse(&base_url).unwrap();
        assert!(
            parsed.scheme() == "https"
                || (parsed.scheme() == "http"
                    && matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))),
            "test Hilan base URL must use HTTPS or loopback HTTP"
        );
        let cookie_store = Arc::new(CookieStoreMutex::new(cookie_store::CookieStore::default()));
        let client = reqwest::Client::builder()
            .cookie_provider(cookie_store.clone())
            .user_agent(USER_AGENT)
            .build()
            .unwrap();

        HilanClient {
            client,
            base_url,
            config,
            org_id: None,
            bootstrap_info: None,
            session_candidate,
            cookie_store,
            last_request_at: None,
        }
    }

    #[derive(Debug)]
    struct RecordedRequest {
        method: String,
        path: String,
        header_lines: Vec<(String, String)>,
        headers: BTreeMap<String, String>,
        body: String,
    }

    fn http_response(body: &str, content_type: &str) -> Vec<u8> {
        http_response_bytes(body.as_bytes(), content_type)
    }

    fn http_response_bytes(body: &[u8], content_type: &str) -> Vec<u8> {
        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let mut response = headers.into_bytes();
        response.extend_from_slice(body);
        response
    }

    fn http_redirect(location: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .into_bytes()
    }

    fn async_delta_response(entries: &[(&str, &str, &str)]) -> Vec<u8> {
        let body = entries
            .iter()
            .map(|(entry_type, entry_id, content)| {
                format!(
                    "{}|{}|{}|{}|",
                    content.chars().count(),
                    entry_type,
                    entry_id,
                    content
                )
            })
            .collect::<String>();
        http_response(&body, "text/plain; charset=utf-8")
    }

    fn spawn_test_server(
        responses: Vec<Vec<u8>>,
    ) -> (
        String,
        std::thread::JoinHandle<()>,
        std::sync::Arc<Mutex<Vec<RecordedRequest>>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = std::sync::Arc::new(Mutex::new(Vec::new()));
        let recorded_clone = recorded.clone();

        let handle = std::thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();

                let mut buffer = Vec::new();
                let mut chunk = [0_u8; 4096];
                let header_end = loop {
                    let read = stream.read(&mut chunk).unwrap();
                    assert!(read > 0, "unexpected EOF while reading request");
                    buffer.extend_from_slice(&chunk[..read]);
                    if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos;
                    }
                };

                let header_bytes = &buffer[..header_end];
                let headers = String::from_utf8_lossy(header_bytes).to_string();
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        if name.eq_ignore_ascii_case("Content-Length") {
                            value.trim().parse::<usize>().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);
                let body_start = header_end + 4;
                while buffer.len() < body_start + content_length {
                    let read = stream.read(&mut chunk).unwrap();
                    assert!(read > 0, "unexpected EOF while reading request body");
                    buffer.extend_from_slice(&chunk[..read]);
                }

                let request_line = headers.lines().next().unwrap_or_default();
                let mut parts = request_line.split_whitespace();
                let method = parts.next().unwrap_or_default().to_string();
                let path = parts.next().unwrap_or_default().to_string();
                let header_lines: Vec<(String, String)> = headers
                    .lines()
                    .skip(1)
                    .filter_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        Some((name.to_ascii_lowercase(), value.trim().to_string()))
                    })
                    .collect();
                let headers = header_lines.iter().cloned().collect();
                let body =
                    String::from_utf8_lossy(&buffer[body_start..body_start + content_length])
                        .to_string();

                recorded_clone.lock().unwrap().push(RecordedRequest {
                    method,
                    path,
                    header_lines,
                    headers,
                    body,
                });

                stream.write_all(&response).unwrap();
                stream.flush().unwrap();
            }
        });

        (format!("http://{addr}"), handle, recorded)
    }

    fn decode_form_component(value: &str) -> String {
        let raw = value.replace('+', " ");
        urlencoding::decode(&raw)
            .expect("decode x-www-form-urlencoded component")
            .into_owned()
    }

    fn parse_form_body(body: &str) -> std::collections::BTreeMap<String, String> {
        body.split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                (decode_form_component(key), decode_form_component(value))
            })
            .collect()
    }

    fn header_count(request: &RecordedRequest, name: &str) -> usize {
        request
            .header_lines
            .iter()
            .filter(|(header_name, _)| header_name.eq_ignore_ascii_case(name))
            .count()
    }

    fn assert_browser_async_headers(request: &RecordedRequest, origin: &str, referer: &str) {
        assert_eq!(
            request.headers.get("accept").map(String::as_str),
            Some("*/*")
        );
        assert_eq!(
            request.headers.get("accept-language").map(String::as_str),
            Some(BROWSER_ACCEPT_LANGUAGE)
        );
        assert_eq!(
            request.headers.get("content-type").map(String::as_str),
            Some("application/x-www-form-urlencoded")
        );
        assert_eq!(header_count(request, "content-type"), 1);
        assert_eq!(
            request.headers.get("origin").map(String::as_str),
            Some(origin)
        );
        assert_eq!(
            request.headers.get("referer").map(String::as_str),
            Some(referer)
        );
        assert_eq!(
            request.headers.get("x-microsoftajax").map(String::as_str),
            Some("Delta=true")
        );
        assert_eq!(
            request.headers.get("x-requested-with").map(String::as_str),
            Some("XMLHttpRequest")
        );
    }

    fn input_field(name: &str, value: &str) -> String {
        format!(r#"<input type="hidden" name="{name}" value="{value}" />"#)
    }

    fn bootstrap_response(user_id: &str, employee_id: u32) -> String {
        format!(
            r#"{{"PrincipalUser":{{"UserId":"{user_id}","EmployeeId":{employee_id},"Name":"Test User","IsManager":false}},"OrganizationId":"4321"}}"#
        )
    }

    fn calendar_row0(employee_id: &str) -> String {
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/calendar/calendar-row0.html"
        ))
        .replace("999999", employee_id)
    }

    fn conflict_calendar_row(employee_id: &str) -> String {
        format!(
            r#"
            <tr id="ctl00_mp_RG_Days_{employee_id}_2026_04_EmployeeReports_row_0_1">
                <td>
                    <select name="ctl00$mp$RG_Days_{employee_id}_2026_04$cellOf_Symbol.SymbolId_EmployeeReports_row_0_1$Symbol.SymbolId_EmployeeReports_row_0_1">
                        <option value="0">work day</option>
                        <option selected="selected" value="481" isabsencesymbol="true">vacation</option>
                        <option value="120">work from home</option>
                    </select>
                </td>
            </tr>
            "#
        )
    }

    fn row_data_script(date: Date, entries: &[serde_json::Value]) -> String {
        let row_data = serde_json::to_string(entries).expect("serialize row data");
        let escaped = serde_json::to_string(&row_data).expect("escape row data");
        let escaped = escaped
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'))
            .expect("quoted json string");

        format!(
            r#"<script>$create(Hilan.HilanNet.Web.Controls.HAttendanceGrid.HReportsGridRow.HReportsGridRowBehavior, {{"RowData":"{escaped}","RowDate":"{}-{}-{}"}});</script>"#,
            date.year(),
            date.month(),
            date.day()
        )
    }

    fn work_day_row_data(object_id: &str, employee_id: u32) -> serde_json::Value {
        serde_json::json!({
            "ID": object_id,
            "IsRange": false,
            "EmployeeId": employee_id,
            "ReportDate": "/Date(1775768400000)/",
            "IsReportDeleted": false,
            "Symbol": {
                "First": "0",
                "Second": "work day"
            }
        })
    }

    fn conflict_absence_row_data(object_id: &str, employee_id: u32) -> serde_json::Value {
        serde_json::json!({
            "ID": object_id,
            "IsRange": false,
            "EmployeeId": employee_id,
            "ReportDate": "/Date(1775768400000)/",
            "IsReportDeleted": false,
            "Symbol": {
                "First": "481",
                "Second": "vacation"
            }
        })
    }

    fn error_wizard_form_html(employee_id: &str) -> String {
        let row = calendar_row0(employee_id);
        format!(
            r#"
            <html><body>
                <form id="aspnetForm">
                    {}
                    {}
                    {}
                    {}
                    {}
                    {}
                    <table><tbody>{row}</tbody></table>
                </form>
            </body></html>
            "#,
            input_field("__VIEWSTATE", "wizard-viewstate"),
            input_field("__VIEWSTATEGENERATOR", "wizard-generator"),
            input_field("H-XSRF-Token", "wizard-xsrf"),
            input_field("ctl00$mp$Strip$hCurrentItemId", employee_id),
            input_field("ctl00$mp$ScriptBox", ""),
            input_field("Time", "09:00")
        )
    }

    fn calendar_form_html(employee_id: &str) -> String {
        calendar_form_html_with_selected_day(employee_id, "")
    }

    fn calendar_form_html_with_selected_day(employee_id: &str, selected_day: &str) -> String {
        format!(
            r#"
            <html><body>
                <form id="aspnetForm">
                    {}
                    {}
                    {}
                    {}
                    {}
                    {}
                    {}
                    {}
                </form>
            </body></html>
            "#,
            input_field("__VIEWSTATE", "calendar-viewstate"),
            input_field("__VIEWSTATEGENERATOR", "calendar-generator"),
            input_field("H-XSRF-Token", "calendar-xsrf"),
            input_field("ctl00$mp$Strip$ACESearch_Value", employee_id),
            input_field("ctl00$mp$Strip$hCurrentItemId", employee_id),
            input_field("ctl00$mp$currentMonth", "01/04/2026"),
            input_field("__calendarSelectedDays", selected_day),
            input_field("ctl00$mp$scriptBox", "")
        )
    }

    fn calendar_selection_delta_fragment(
        employee_id: &str,
        date: Date,
        employee_short_id: u32,
    ) -> String {
        calendar_selection_delta_fragment_with_object_id(
            employee_id,
            date,
            employee_short_id,
            "00000000-0000-0000-0000-000000000000",
        )
    }

    fn calendar_selection_delta_fragment_with_object_id(
        employee_id: &str,
        date: Date,
        employee_short_id: u32,
        object_id: &str,
    ) -> String {
        let row_data = vec![work_day_row_data(object_id, employee_short_id)];
        let report_date_input = format!(
            r#"<input name="ctl00$mp$RG_Days_{employee_id}_{:04}_{:02}$cellOf_ReportDate_row_0$ctl02" type="text" value="" />"#,
            date.year(),
            date.month()
        );
        format!(
            "<table><tbody>{}</tbody></table>{}{}",
            calendar_row0(employee_id),
            report_date_input,
            row_data_script(date, &row_data)
        )
    }

    fn calendar_selection_html(
        employee_id: &str,
        date: Date,
        include_conflict: bool,
        employee_short_id: u32,
    ) -> String {
        let row0 = calendar_row0(employee_id);
        let conflict_row = if include_conflict {
            conflict_calendar_row(employee_id)
        } else {
            String::new()
        };
        let mut row_data = vec![work_day_row_data("existing-work-day", employee_short_id)];
        if include_conflict {
            row_data.push(conflict_absence_row_data(
                "conflict-vacation",
                employee_short_id,
            ));
        }
        let row_data_script = row_data_script(date, &row_data);

        format!(
            r#"
            <html><body>
                <form id="aspnetForm">
                    {}
                    {}
                    {}
                    {}
                    {}
                    {}
                    {}
                    <table><tbody>{row0}{conflict_row}</tbody></table>
                    {row_data_script}
                </form>
            </body></html>
            "#,
            input_field("__VIEWSTATE", "calendar-viewstate"),
            input_field("__VIEWSTATEGENERATOR", "calendar-generator"),
            input_field("H-XSRF-Token", "calendar-xsrf"),
            input_field("ctl00$mp$Strip$hCurrentItemId", employee_id),
            input_field("ctl00$mp$currentMonth", "01/04/2026"),
            input_field("__calendarSelectedDays", "9596"),
            input_field("ctl00$mp$scriptBox", "")
        )
    }

    fn saved_calendar_html(
        employee_id: &str,
        date: Date,
        employee_short_id: u32,
        project_id: Option<&str>,
    ) -> String {
        // All callers save type 120. Both the selected option and RowData
        // must describe the saved row rather than the pre-save work day.
        let mut report = work_day_row_data("existing-work-day", employee_short_id);
        report["Symbol"] = serde_json::json!({"First":"120","Second":"work from home"});
        let mut row = calendar_row0(employee_id)
            .replace(r#"ov="0" dropdownformat"#, r#"ov="120" dropdownformat"#);
        for (field, time) in [("ManualEntry", "09:00"), ("ManualExit", "18:00")] {
            let id = format!("ctl00_mp_RG_Days_{employee_id}_2026_04_cellOf_{field}_EmployeeReports_row_0_0_{field}_EmployeeReports_row_0_0");
            row = row.replace(
                &format!(r#"id="{id}""#),
                &format!(r#"id="{id}" value="{time}""#),
            );
        }
        if let Some(project_id) = project_id {
            let name = format!("ctl00$mp$RG_Days_{employee_id}_2026_04$cellOf_Project.ProjectForView_EmployeeReports_row_0_0$ctl00");
            row = row.replace("</select></td>", &format!(r#"</select></td><td>
                <input name="{name}" value="{project_id} - alpha" />
                <input type="hidden" name="{name}$value" value="{project_id}|{project_id}:alpha" /></td>"#));
        }
        format!("<table>{row}</table>{}", row_data_script(date, &[report]))
    }

    fn change_to_work_from_home(date: Date) -> AttendanceChange {
        AttendanceChange {
            date,
            attendance_type_code: Some("120".to_string()),
            use_default_attendance_type: false,
            entry_time: Some("09:00".to_string()),
            exit_time: Some("18:00".to_string()),
            comment: Some("home".to_string()),
            project: None,
            project_exact_id: false,
            clear_entry: false,
            clear_exit: false,
            clear_comment: false,
        }
    }

    fn missing_report_target(date: Date) -> FixTarget {
        FixTarget {
            date,
            issue_kind: Some("missing".to_string()),
            provider_ref: "missing-report:63".to_string(),
            metadata: std::collections::BTreeMap::from([
                ("report_id".to_string(), "missing-report".to_string()),
                ("error_type".to_string(), "63".to_string()),
            ]),
        }
    }

    // -- percent_diff ----------------------------------------------------------

    #[test]
    fn test_percent_diff_positive() {
        let diff = percent_diff(10_000, 11_000).unwrap();
        assert!(
            (diff - 10.0).abs() < f64::EPSILON,
            "expected +10.0, got {diff}"
        );
    }

    #[test]
    fn test_percent_diff_negative() {
        let diff = percent_diff(10_000, 9_000).unwrap();
        assert!(
            (diff - (-10.0)).abs() < f64::EPSILON,
            "expected -10.0, got {diff}"
        );
    }

    #[test]
    fn test_percent_diff_zero_previous() {
        assert!(percent_diff(0, 5_000).is_none());
    }

    #[test]
    fn test_percent_diff_no_change() {
        let diff = percent_diff(10_000, 10_000).unwrap();
        assert!(diff.abs() < f64::EPSILON, "expected 0.0, got {diff}");
    }

    #[test]
    fn salary_summary_from_initial_data_uses_bruto_column() {
        let text = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/asmx/salary-GetInitialData-full.json"
        ));
        let data = crate::api::parse_salary_initial_data(text).expect("parse salary fixture");

        let client = build_test_client("http://127.0.0.1:1".to_string(), true);
        let summary = client
            .salary_summary_from_initial_data(&data, 1)
            .expect("build salary summary");

        assert_eq!(summary.label, "ברוטו");
        assert_eq!(summary.entries.len(), 1);
        assert_eq!(summary.entries[0].month, Date::new(2026, 3, 1).unwrap());
        assert_eq!(summary.entries[0].amount, 12_345);
        assert!(summary.percent_diff.is_none());
    }

    #[test]
    fn salary_summary_from_initial_data_accepts_partial_month_data() {
        let text = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/asmx/salary-GetInitialData-full.json"
        ));
        let data = crate::api::parse_salary_initial_data(text).expect("parse salary fixture");

        let client = build_test_client("http://127.0.0.1:1".to_string(), true);
        let summary = client
            .salary_summary_from_initial_data(&data, 2)
            .expect("build salary summary from partial data");

        assert_eq!(summary.label, "ברוטו");
        assert_eq!(summary.entries.len(), 1);
        assert_eq!(summary.entries[0].month, Date::new(2026, 3, 1).unwrap());
        assert_eq!(summary.entries[0].amount, 12_345);
    }

    #[test]
    fn hkdf_derivation_is_deterministic_and_purpose_separated() {
        let local_master_key = [0x5a; LOCAL_MASTER_KEY_LEN];

        let cookie_key_a =
            derive_local_dek(&local_master_key, COOKIE_CACHE_KEY_INFO).expect("derive cookie key");
        let cookie_key_b =
            derive_local_dek(&local_master_key, COOKIE_CACHE_KEY_INFO).expect("derive cookie key");
        let payslip_key = derive_local_dek(&local_master_key, b"shaon-payslip-store-v1")
            .expect("derive payslip key");

        assert_eq!(cookie_key_a, cookie_key_b);
        assert_ne!(cookie_key_a, payslip_key);
    }

    #[test]
    fn cookie_encryption_roundtrip_under_hkdf_derived_dek() {
        let local_master_key = [0x5a; LOCAL_MASTER_KEY_LEN];
        let key =
            derive_local_dek(&local_master_key, COOKIE_CACHE_KEY_INFO).expect("derive cookie key");
        let plaintext = br#"{"cookies":[{"name":"HBrowserId","value":"abc123"}]}"#;

        let encrypted = encrypt_cookie_blob(&key, plaintext).expect("encrypt cookies");

        assert_ne!(encrypted, plaintext);
        assert!(encrypted.len() > COOKIE_NONCE_LEN);

        let decrypted = decrypt_cookie_blob(&key, &encrypted).expect("decrypt cookies");
        assert_eq!(decrypted, plaintext);
    }

    #[test]
    fn cookie_decryption_fails_with_wrong_hkdf_info() {
        let local_master_key = [0x5a; LOCAL_MASTER_KEY_LEN];
        let correct_key =
            derive_local_dek(&local_master_key, COOKIE_CACHE_KEY_INFO).expect("derive cookie key");
        let wrong_key = derive_local_dek(&local_master_key, b"shaon-payslip-store-v1")
            .expect("derive wrong-purpose key");
        let plaintext = br#"{"cookies":[{"name":"HBrowserId","value":"abc123"}]}"#;

        let encrypted = encrypt_cookie_blob(&correct_key, plaintext).expect("encrypt cookies");
        let err = decrypt_cookie_blob(&wrong_key, &encrypted).expect_err("wrong info should fail");

        assert!(err.to_string().contains("decrypt cookie blob"));
    }

    #[test]
    fn cookie_decryption_fails_with_wrong_master_key() {
        let correct_master_key = [0x5a; LOCAL_MASTER_KEY_LEN];
        let wrong_master_key = [0x6b; LOCAL_MASTER_KEY_LEN];
        let correct_key = derive_local_dek(&correct_master_key, COOKIE_CACHE_KEY_INFO)
            .expect("derive cookie key");
        let wrong_key =
            derive_local_dek(&wrong_master_key, COOKIE_CACHE_KEY_INFO).expect("derive cookie key");
        let plaintext = br#"{"cookies":[{"name":"HBrowserId","value":"abc123"}]}"#;

        let encrypted = encrypt_cookie_blob(&correct_key, plaintext).expect("encrypt cookies");
        let err =
            decrypt_cookie_blob(&wrong_key, &encrypted).expect_err("wrong master key should fail");

        assert!(err.to_string().contains("decrypt cookie blob"));
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn ensure_authenticated_reuses_candidate_session_without_network() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("candidate-session");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let mut client = build_test_client("http://127.0.0.1:1".to_string(), true);
        client.ensure_authenticated().await.unwrap();

        assert!(client.org_id.is_none());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn login_validates_credentials_even_with_candidate_session() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("credential-login");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let (base_url, handle, recorded) = spawn_test_server(vec![
            http_response(
                r#"<script>window.bootstrap={"OrgId":"1234"}</script>"#,
                "text/html; charset=utf-8",
            ),
            http_response(
                r#"{"IsFail":false,"IsShowCaptcha":false}"#,
                "application/json",
            ),
            http_redirect("/Hilannetv2/main.aspx"),
            http_redirect("/Hilannetv2/ng/management/home"),
            http_response("<html>home</html>", "text/html; charset=utf-8"),
            http_response(r#"{"d":{}}"#, "application/json"),
        ]);

        let expected_referer = format!("{base_url}/Hilannetv2/ng/management/home");
        let mut client = build_test_client(base_url, true);
        client.login().await.unwrap();

        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 6);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].path, "/");
        assert_eq!(requests[1].method, "POST");
        assert_eq!(
            requests[1].path,
            "/HilanCenter/Public/api/LoginApi/LoginRequest"
        );
        assert!(requests[1].body.contains("username=12345"));
        assert!(requests[1].body.contains("password=s3cret"));
        assert!(requests[1].body.contains("orgId=1234"));
        assert_eq!(requests[2].method, "GET");
        assert_eq!(requests[2].path, "/HilanCenter/Login/Route.aspx?mode=2");
        assert_eq!(requests[3].method, "GET");
        assert_eq!(requests[3].path, "/Hilannetv2/main.aspx");
        assert_eq!(requests[4].method, "GET");
        assert_eq!(requests[4].path, "/Hilannetv2/ng/management/home");
        assert_eq!(requests[5].method, "POST");
        assert_eq!(
            requests[5].path,
            "/Hilannetv2/Services/Public/WS/HGeneralApiapi.asmx/GetAppInitialData"
        );
        assert_eq!(requests[5].body, "{}");
        assert_eq!(
            requests[5].headers.get("content-type").map(String::as_str),
            Some("application/json")
        );
        assert_eq!(
            requests[5]
                .headers
                .get("x-requested-with")
                .map(String::as_str),
            Some("XMLHttpRequest")
        );
        assert_eq!(
            requests[5].headers.get("referer").map(String::as_str),
            Some(expected_referer.as_str())
        );

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn bootstrap_caches_get_data_per_session() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("bootstrap-cache");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let (base_url, handle, recorded) = spawn_test_server(vec![http_response(
            r#"{"PrincipalUser":{"UserId":"12345","EmployeeId":99,"Name":"Test User","IsManager":false},"OrganizationId":"4321"}"#,
            "application/json",
        )]);

        let mut client = build_test_client(base_url, true);
        let first = crate::api::bootstrap(&mut client).await.unwrap();
        let second = crate::api::bootstrap(&mut client).await.unwrap();

        assert_eq!(first.org_id, "4321");
        assert_eq!(second.org_id, "4321");

        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(
            requests[0].path,
            "/Hilannetv2/Services/Public/WS/HEmployeeStripApiapi.asmx/GetData"
        );

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn payslip_uses_bootstrap_org_id_without_homepage_scrape() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("payslip-bootstrap-org-id");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let (base_url, handle, recorded) = spawn_test_server(vec![
            http_response(
                r#"{"PrincipalUser":{"UserId":"12345","EmployeeId":99,"Name":"Test User","IsManager":false},"OrganizationId":"4321"}"#,
                "application/json",
            ),
            http_response_bytes(&crate::payslip::sample_pdf_bytes(), "application/pdf"),
        ]);

        let mut client = build_test_client(base_url, true);
        let output = home.join("payslip.pdf");
        let month = Date::new(2026, 3, 1).unwrap();

        let download = client.payslip(month, Some(&output)).await.unwrap();

        assert_eq!(download.path, output);
        assert_eq!(download.month, month);
        let written = std::fs::read(&download.path).unwrap();
        assert_ne!(written, crate::payslip::sample_pdf_bytes());
        let unsealed = crate::payslip::unseal_pdf(&written, "s3cret").unwrap();
        let doc = lopdf::Document::load_mem(&unsealed).unwrap();
        assert_eq!(doc.get_pages().len(), 1);

        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(
            requests[0].path,
            "/Hilannetv2/Services/Public/WS/HEmployeeStripApiapi.asmx/GetData"
        );
        assert_eq!(requests[1].method, "GET");
        assert!(requests[1].path.starts_with(
            "/Hilannetv2/PersonalFile/PdfPaySlip.aspx?Date=01/03/2026&UserId=432112345"
        ));

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn form106_downloads_sealed_pdf_for_year() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("form106-download");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let (base_url, handle, recorded) = spawn_test_server(vec![
            http_response(
                r#"{"PrincipalUser":{"UserId":"12345","EmployeeId":99,"Name":"Test User","IsManager":false},"OrganizationId":"4321"}"#,
                "application/json",
            ),
            http_response_bytes(&crate::payslip::sample_pdf_bytes(), "application/pdf"),
        ]);

        let mut client = build_test_client(base_url, true);
        let download = client.form106(2025, Some(&home)).await.unwrap();

        assert_eq!(download.year, 2025);
        assert_eq!(download.path, home.join("form106-2025.pdf"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let permissions = std::fs::metadata(&download.path).unwrap().permissions();
            assert_eq!(permissions.mode() & 0o777, 0o600);
        }
        let written = std::fs::read(&download.path).unwrap();
        assert_ne!(written, crate::payslip::sample_pdf_bytes());
        let unsealed = crate::payslip::unseal_pdf(&written, "s3cret").unwrap();
        assert_eq!(
            lopdf::Document::load_mem(&unsealed)
                .unwrap()
                .get_pages()
                .len(),
            1
        );

        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].method, "GET");
        assert!(requests[1].path.starts_with(
            "/Hilannetv2/PersonalFile/Pdf106.aspx/Pdf106-2025.pdf?UserId=432112345&Year=2025"
        ));

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn post_aspx_event_sets_event_target_and_overrides() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("aspx-event");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let (base_url, handle, recorded) = spawn_test_server(vec![http_response(
            "<html>ok</html>",
            "text/html; charset=utf-8",
        )]);

        let mut client = build_test_client(base_url.clone(), true);
        let base_fields = BTreeMap::from([
            ("__VIEWSTATE".to_string(), "abc".to_string()),
            ("__EVENTTARGET".to_string(), String::new()),
            ("__EVENTARGUMENT".to_string(), String::new()),
            (
                "ctl00$mp$currentMonth".to_string(),
                "01/04/2026".to_string(),
            ),
        ]);

        client
            .post_aspx_event(
                &format!("{base_url}/calendarpage.aspx"),
                &base_fields,
                &[("ctl00$mp$currentMonth", "01/03/2026")],
                "ctl00_mp_calendar_prev",
                "",
                true,
            )
            .await
            .unwrap();

        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].path, "/calendarpage.aspx");
        assert!(requests[0].body.contains("__VIEWSTATE=abc"));
        assert!(requests[0]
            .body
            .contains("__EVENTTARGET=ctl00_mp_calendar_prev"));
        assert!(requests[0].body.contains("__EVENTARGUMENT="));
        assert!(requests[0]
            .body
            .contains("ctl00%24mp%24currentMonth=01%2F03%2F2026"));

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn error_wizard_then_calendar_fix_executes_without_delete_when_no_conflict() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("fix-wfh-no-conflict");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let date = Date::new(2026, 4, 10).unwrap();
        let employee_id = "460627";
        let employee_short_id = 27;

        let (base_url, handle, recorded) = spawn_test_server(vec![
            http_response(
                &error_wizard_form_html(employee_id),
                "text/html; charset=utf-8",
            ),
            http_response(
                &bootstrap_response(employee_id, employee_short_id),
                "application/json",
            ),
            async_delta_response(&[("scriptStartupBlock", "ScriptContentNoTags", "")]),
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[(
                "updatePanel",
                "calendarGrid",
                &calendar_selection_delta_fragment(employee_id, date, employee_short_id),
            )]),
            async_delta_response(&[("scriptStartupBlock", "ScriptContentNoTags", "")]),
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[(
                "updatePanel",
                "calendarGrid",
                &saved_calendar_html(employee_id, date, employee_short_id, None),
            )]),
        ]);

        let calendar_url =
            format!("{base_url}/Hilannetv2/Attendance/calendarpage.aspx?isOnSelf=true");
        let client = build_test_client(base_url.clone(), true);
        let mut provider = HilanProvider::from_client(client);
        let preview = provider
            .fix_day(
                &missing_report_target(date),
                &change_to_work_from_home(date),
                WriteMode::Execute,
            )
            .await
            .expect("execute missing-report WFH fix");

        assert!(preview.executed);
        assert_eq!(preview.summary, "fixed attendance error for 2026-04-10");
        assert_eq!(
            preview
                .provider_debug
                .as_ref()
                .and_then(|debug| debug.get("steps"))
                .and_then(serde_json::Value::as_array)
                .map(Vec::len),
            Some(2)
        );

        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 8);

        assert_eq!(requests[0].method, "GET");
        assert_eq!(
            requests[0].path,
            "/Hilannetv2/EmployeeErrorHandling.aspx?date=10/04/2026&reportId=missing-report&errorType=63&HideStrip=1&HideEmployeeStrip=1"
        );
        assert_eq!(requests[1].method, "POST");
        assert_eq!(
            requests[1].path,
            "/Hilannetv2/Services/Public/WS/HEmployeeStripApiapi.asmx/GetData"
        );
        assert_eq!(
            requests[3].path,
            "/Hilannetv2/Attendance/calendarpage.aspx?isOnSelf=true"
        );

        let clear_body = parse_form_body(&requests[2].body);
        assert_eq!(
            clear_body.get("__ASYNCPOST").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            clear_body.get("ctl00$ms").map(String::as_str),
            Some("ctl00$ms|ctl00$mp$RG_Days_460627_2026_04$btnSave")
        );
        assert_eq!(
            clear_body.get("__EVENTTARGET").map(String::as_str),
            Some("")
        );
        assert_eq!(
            clear_body.get("__EVENTARGUMENT").map(String::as_str),
            Some("")
        );
        assert_eq!(
            clear_body
                .get("ctl00$mp$RG_Days_460627_2026_04$cellOf_Symbol.SymbolId_EmployeeReports_row_0_0$Symbol.SymbolId_EmployeeReports_row_0_0")
                .map(String::as_str),
            Some("0")
        );
        assert_eq!(
            clear_body
                .get("ctl00$mp$RG_Days_460627_2026_04$btnSave")
                .map(String::as_str),
            Some("שמור וסגור")
        );

        let refresh_body = parse_form_body(&requests[4].body);
        assert_eq!(
            refresh_body.get("__EVENTTARGET").map(String::as_str),
            Some("")
        );
        assert_eq!(
            refresh_body.get("__EVENTARGUMENT").map(String::as_str),
            Some("")
        );
        assert_eq!(
            refresh_body.get("__ASYNCPOST").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            refresh_body.get("ctl00$ms").map(String::as_str),
            Some("ctl00$mp$upBtns|ctl00$mp$RefreshSelectedDays")
        );
        assert_eq!(
            refresh_body
                .get("ctl00$mp$RefreshSelectedDays")
                .map(String::as_str),
            Some("ימים נבחרים")
        );
        assert_eq!(
            refresh_body
                .get("__calendarSelectedDays")
                .map(String::as_str),
            Some(",9596")
        );
        assert_browser_async_headers(&requests[4], &base_url, &calendar_url);

        let save_body = parse_form_body(&requests[5].body);
        assert_eq!(
            save_body.get("__ASYNCPOST").map(String::as_str),
            Some("true")
        );
        assert_eq!(save_body.get("__EVENTTARGET").map(String::as_str), Some(""));
        assert_eq!(
            save_body.get("__EVENTARGUMENT").map(String::as_str),
            Some("")
        );
        assert_eq!(
            save_body.get("ctl00$ms").map(String::as_str),
            Some("ctl00$ms|ctl00$mp$RG_Days_460627_2026_04$btnSave")
        );
        assert_eq!(
            save_body
                .get("ctl00$mp$RG_Days_460627_2026_04$cellOf_Symbol.SymbolId_EmployeeReports_row_0_0$Symbol.SymbolId_EmployeeReports_row_0_0")
                .map(String::as_str),
            Some("120")
        );
        assert_eq!(
            save_body
                .get("ctl00$mp$RG_Days_460627_2026_04$btnSave")
                .map(String::as_str),
            Some("שמירה")
        );
        assert_eq!(
            save_body.get("ReportPageMode").map(String::as_str),
            Some("2")
        );
        assert_eq!(
            save_body
                .get("ctl00$mp$RG_Days_460627_2026_04$cellOf_ReportDate_row_0$ctl02")
                .map(String::as_str),
            Some("")
        );
        let dirty_json = save_body
            .get("ctl00_mp_RG_Days_460627_2026_04_reportsGrid_data")
            .expect("reportsGrid_data dirty fields");
        let dirty_rows: serde_json::Value =
            serde_json::from_str(dirty_json).expect("parse dirty fields json");
        assert_eq!(
            dirty_rows[0]["DirtyFields"]["CompletionToStandard"],
            serde_json::json!(true)
        );
        assert!(
            !requests
                .iter()
                .any(|request| request.body.contains("DELETE_ROW")),
            "no-conflict flow should not issue a delete"
        );

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn calendar_submit_mismatched_readback_is_unknown_and_not_retried() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("calendar-submit-clears");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);
        let date = Date::new(2026, 4, 10).unwrap();
        let employee_id = "460627";
        let short_id = 27;
        let saved = saved_calendar_html(employee_id, date, short_id, None)
            .replace("value=\"18:00\"", "value=\"09:00:00\"");
        let (base_url, handle, _) = spawn_test_server(vec![
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[(
                "updatePanel",
                "calendarGrid",
                &calendar_selection_delta_fragment(employee_id, date, short_id),
            )]),
            http_response(
                &bootstrap_response(employee_id, short_id),
                "application/json",
            ),
            async_delta_response(&[("scriptStartupBlock", "ScriptContentNoTags", "")]),
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[("updatePanel", "calendarGrid", &saved)]),
        ]);
        let client = build_test_client(base_url, true);
        let mut provider = HilanProvider::from_client(client);
        let err = provider
            .submit_day(
                &AttendanceChange {
                    date,
                    attendance_type_code: Some("120".to_string()),
                    use_default_attendance_type: false,
                    entry_time: Some("09:00".to_string()),
                    exit_time: Some("18:00".to_string()),
                    comment: None,
                    project: None,
                    project_exact_id: false,
                    clear_entry: false,
                    clear_exit: false,
                    clear_comment: false,
                },
                WriteMode::Execute,
            )
            .await
            .expect_err("mismatched saved exit must be unknown outcome");
        assert_eq!(err.code, "attendance_submit_outcome_unknown");
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_bad_master_key_keeps_the_saved_session() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("bad-master-key");
        std::env::set_var("HOME", &home);
        std::env::remove_var("SHAON_MASTER_KEY");
        std::env::remove_var("SHAON_PASSWORD");
        let client = build_test_client("http://127.0.0.1:1".to_string(), false);
        let url = reqwest::Url::parse("https://acme.hilan.co.il/").unwrap();
        for cookie in [
            "trusted=browser; Max-Age=86400",
            "session=one; Max-Age=86400",
        ] {
            client
                .cookie_store
                .lock()
                .unwrap()
                .parse(cookie, &url)
                .unwrap();
        }
        client.save_cookies();
        let config = client.config.clone();

        std::env::set_var("SHAON_MASTER_KEY", "not-base64!");
        let locked_out = HilanClient::new(config.clone()).map(|client| client.session_candidate);
        std::env::remove_var("SHAON_MASTER_KEY");
        let recovered = HilanClient::new(config).unwrap().session_candidate;
        std::fs::remove_dir_all(home).unwrap();

        assert!(!locked_out.unwrap());
        assert!(
            recovered,
            "one run with a bad key must not delete the trusted-browser cookie"
        );
    }

    #[allow(clippy::await_holding_lock)]
    async fn save_day_with_reply(
        label: &str,
        save_reply: Vec<u8>,
        row_is_saved: bool,
    ) -> std::result::Result<hr_core::WritePreview, hr_core::ProviderError> {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir(label);
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);
        let date = Date::new(2026, 4, 10).unwrap();
        let employee_id = "460627";
        let short_id = 27;
        let unsaved = calendar_selection_delta_fragment(employee_id, date, short_id);
        let readback = if row_is_saved {
            saved_calendar_html(employee_id, date, short_id, None)
        } else {
            unsaved.clone()
        };
        let (base_url, handle, _) = spawn_test_server(vec![
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[("updatePanel", "calendarGrid", &unsaved)]),
            http_response(
                &bootstrap_response(employee_id, short_id),
                "application/json",
            ),
            save_reply,
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[("updatePanel", "calendarGrid", &readback)]),
        ]);
        let mut provider = HilanProvider::from_client(build_test_client(base_url.clone(), true));
        let outcome = provider
            .submit_day(&change_to_work_from_home(date), WriteMode::Execute)
            .await;
        // Release the server when the save stopped before the readback.
        let address = base_url.trim_start_matches("http://");
        while !handle.is_finished() {
            let _ = std::net::TcpStream::connect(address);
        }
        std::fs::remove_dir_all(home).unwrap();
        outcome
    }

    #[tokio::test]
    async fn unanswered_save_without_a_saved_row_has_an_unknown_outcome() {
        let unavailable =
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let err = save_day_with_reply("save-unanswered-unsaved", unavailable.to_vec(), false)
            .await
            .expect_err("no proof of the save");
        assert_eq!(err.code, "attendance_submit_outcome_unknown", "{err}");
        assert_eq!(err.message.matches("outcome unknown").count(), 1, "{err}");
    }

    #[tokio::test]
    async fn unanswered_save_with_a_saved_row_succeeds() {
        let connection_dropped = Vec::new();
        let outcome = save_day_with_reply("save-unanswered-saved", connection_dropped, true).await;
        assert!(
            outcome.as_ref().is_ok_and(|preview| preview.executed),
            "the readback proves the save: {outcome:?}"
        );
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn a_failed_fix_target_lookup_names_the_http_status() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("fix-targets-http-status");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);
        let (base_url, handle, _) = spawn_test_server(vec![
            b"HTTP/1.1 504 Gateway Timeout\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec(),
        ]);

        let err = HilanProvider::from_client(build_test_client(base_url, true))
            .fix_targets(Date::new(2026, 4, 1).unwrap())
            .await
            .expect_err("the lookup fails");
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();

        assert_eq!(err.code, "fix_targets_failed");
        assert!(err.message.contains("HTTP 504"), "{err}");
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn error_wizard_fix_succeeds_only_when_the_error_task_is_gone() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("fix-wizard-readback");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);
        let date = Date::new(2026, 4, 10).unwrap();
        let employee_id = "460627";
        let still_listed = r#"{"tasks":[{"link":"EmployeeErrorHandling.aspx?date=10/04/2026&reportId=missing-report&errorType=63"}]}"#;

        for (tasks, expected) in [
            (still_listed, Err("attendance_fix_outcome_unknown")),
            (r#"{"tasks":[]}"#, Ok(true)),
        ] {
            let (base_url, handle, _) = spawn_test_server(vec![
                http_response(
                    &error_wizard_form_html(employee_id),
                    "text/html; charset=utf-8",
                ),
                http_response(&bootstrap_response(employee_id, 27), "application/json"),
                async_delta_response(&[("scriptStartupBlock", "ScriptContentNoTags", "")]),
                http_response(tasks, "application/json"),
            ]);
            let mut provider = HilanProvider::from_client(build_test_client(base_url, true));
            let mut change = change_to_work_from_home(date);
            change.attendance_type_code = Some("0".to_string());
            let outcome = provider
                .fix_day(&missing_report_target(date), &change, WriteMode::Execute)
                .await;
            assert_eq!(
                outcome
                    .as_ref()
                    .map(|preview| preview.executed)
                    .map_err(|err| err.code.as_ref()),
                expected,
                "a fix is reported only after Hilan drops the error: {outcome:?}"
            );
            handle.join().unwrap();
        }
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn calendar_submit_save_uses_requested_selected_day_after_refresh() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("calendar-submit-selected-day");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let date = Date::new(2026, 4, 23).unwrap();
        let employee_id = "460627";
        let employee_short_id = 27;

        let (base_url, handle, recorded) = spawn_test_server(vec![
            http_response(
                &calendar_form_html_with_selected_day(employee_id, "9587"),
                "text/html; charset=utf-8",
            ),
            async_delta_response(&[(
                "updatePanel",
                "calendarGrid",
                &calendar_selection_delta_fragment(employee_id, date, employee_short_id),
            )]),
            http_response(
                &bootstrap_response(employee_id, employee_short_id),
                "application/json",
            ),
            async_delta_response(&[("scriptStartupBlock", "ScriptContentNoTags", "")]),
            http_response(
                &calendar_form_html_with_selected_day(employee_id, "9587"),
                "text/html; charset=utf-8",
            ),
            async_delta_response(&[(
                "updatePanel",
                "calendarGrid",
                &saved_calendar_html(employee_id, date, employee_short_id, None),
            )]),
        ]);

        let calendar_url =
            format!("{base_url}/Hilannetv2/Attendance/calendarpage.aspx?isOnSelf=true");
        let client = build_test_client(base_url.clone(), true);
        let mut provider = HilanProvider::from_client(client);
        let preview = provider
            .submit_day(
                &AttendanceChange {
                    date,
                    attendance_type_code: Some("120".to_string()),
                    use_default_attendance_type: false,
                    entry_time: Some("09:00".to_string()),
                    exit_time: Some("18:00".to_string()),
                    comment: None,
                    project: None,
                    project_exact_id: false,
                    clear_entry: false,
                    clear_exit: false,
                    clear_comment: false,
                },
                WriteMode::Execute,
            )
            .await
            .expect("execute calendar submit against local test server");

        assert!(preview.executed);

        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 6);

        let refresh_body = parse_form_body(&requests[1].body);
        assert_eq!(
            refresh_body.get("__EVENTTARGET").map(String::as_str),
            Some("")
        );
        assert_eq!(
            refresh_body.get("__EVENTARGUMENT").map(String::as_str),
            Some("")
        );
        assert_eq!(
            refresh_body.get("__ASYNCPOST").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            refresh_body.get("ctl00$ms").map(String::as_str),
            Some("ctl00$mp$upBtns|ctl00$mp$RefreshSelectedDays")
        );
        assert_eq!(
            refresh_body
                .get("ctl00$mp$RefreshSelectedDays")
                .map(String::as_str),
            Some("ימים נבחרים")
        );
        assert_eq!(
            refresh_body
                .get("__calendarSelectedDays")
                .map(String::as_str),
            Some(",9609")
        );
        assert_browser_async_headers(&requests[1], &base_url, &calendar_url);

        let save_body = parse_form_body(&requests[3].body);
        assert_eq!(
            save_body.get("__calendarSelectedDays").map(String::as_str),
            Some("9609")
        );
        assert_eq!(
            save_body.get("ctl00$mp$currentMonth").map(String::as_str),
            Some("01/04/2026")
        );
        assert_eq!(
            save_body
                .get("ctl00$mp$Strip$ACESearch_Value")
                .map(String::as_str),
            Some("")
        );
        assert_eq!(
            save_body
                .get("ctl00$mp$RG_Days_460627_2026_04$cellOf_ReportDate_row_0$ctl02")
                .map(String::as_str),
            Some("")
        );
        assert_eq!(
            save_body.get("ReportPageMode").map(String::as_str),
            Some("2")
        );
        let dirty_json = save_body
            .get("ctl00_mp_RG_Days_460627_2026_04_reportsGrid_data")
            .expect("reportsGrid_data dirty fields");
        assert!(dirty_json.contains(r#""ReportDate":"2026-4-23""#));
        let dirty_rows: serde_json::Value =
            serde_json::from_str(dirty_json).expect("parse dirty fields json");
        assert_eq!(
            dirty_rows[0]["DirtyFields"]["CompletionToStandard"],
            serde_json::json!(true)
        );

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn calendar_submit_save_reuses_existing_report_object_id() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("calendar-submit-existing-object-id");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let date = Date::new(2026, 4, 23).unwrap();
        let employee_id = "460627";
        let employee_short_id = 27;
        let existing_object_id = "99f11d83-95d6-441c-885c-5515defd0310";

        let (base_url, handle, recorded) = spawn_test_server(vec![
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[(
                "updatePanel",
                "calendarGrid",
                &calendar_selection_delta_fragment_with_object_id(
                    employee_id,
                    date,
                    employee_short_id,
                    existing_object_id,
                ),
            )]),
            http_response(
                &bootstrap_response(employee_id, employee_short_id),
                "application/json",
            ),
            async_delta_response(&[("scriptStartupBlock", "ScriptContentNoTags", "")]),
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[(
                "updatePanel",
                "calendarGrid",
                &saved_calendar_html(employee_id, date, employee_short_id, None)
                    .replace("existing-work-day", existing_object_id),
            )]),
        ]);

        let client = build_test_client(base_url, true);
        let mut provider = HilanProvider::from_client(client);
        let preview = provider
            .submit_day(
                &AttendanceChange {
                    date,
                    attendance_type_code: Some("120".to_string()),
                    use_default_attendance_type: false,
                    entry_time: Some("09:00".to_string()),
                    exit_time: Some("18:00".to_string()),
                    comment: None,
                    project: None,
                    project_exact_id: false,
                    clear_entry: false,
                    clear_exit: false,
                    clear_comment: false,
                },
                WriteMode::Execute,
            )
            .await
            .expect("execute calendar submit against local test server");

        assert!(preview.executed);

        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 6);
        let save_body = parse_form_body(&requests[3].body);
        let dirty_json = save_body
            .get("ctl00_mp_RG_Days_460627_2026_04_reportsGrid_data")
            .expect("reportsGrid_data dirty fields");
        let dirty_rows: serde_json::Value =
            serde_json::from_str(dirty_json).expect("parse dirty fields json");
        assert_eq!(
            dirty_rows[0]["ObjectId"],
            serde_json::json!(existing_object_id)
        );

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn calendar_clock_out_posts_to_the_existing_clock_in_row() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("calendar-clock-out-existing-row");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let date = Date::new(2026, 4, 23).unwrap();
        let employee_id = "460627";
        let employee_short_id = 27;
        let existing_object_id = "99f11d83-95d6-441c-885c-5515defd0310";
        let saved = saved_calendar_html(employee_id, date, employee_short_id, None)
            .replace("EmployeeReports_row_0_0", "EmployeeReports_row_0_1")
            .replace("existing-work-day", existing_object_id);
        let clocked_in = saved.replacen(r#"value="18:00""#, "", 1);
        let (base_url, handle, recorded) = spawn_test_server(vec![
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[("updatePanel", "calendarGrid", &clocked_in)]),
            http_response(
                &bootstrap_response(employee_id, employee_short_id),
                "application/json",
            ),
            async_delta_response(&[("scriptStartupBlock", "ScriptContentNoTags", "")]),
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[("updatePanel", "calendarGrid", &saved)]),
        ]);
        let client = build_test_client(base_url, true);
        let mut provider = HilanProvider::from_client(client);
        let result = provider
            .submit_day(
                &AttendanceChange {
                    date,
                    attendance_type_code: None,
                    use_default_attendance_type: false,
                    entry_time: None,
                    exit_time: Some("18:00".to_string()),
                    comment: None,
                    project: None,
                    project_exact_id: false,
                    clear_entry: false,
                    clear_exit: false,
                    clear_comment: false,
                },
                WriteMode::Execute,
            )
            .await;

        let requests = recorded.lock().unwrap();
        let save_body = parse_form_body(&requests[3].body);
        let dirty_json = save_body
            .get("ctl00_mp_RG_Days_460627_2026_04_reportsGrid_data")
            .expect("reportsGrid_data dirty fields");
        let dirty_rows: serde_json::Value =
            serde_json::from_str(dirty_json).expect("parse dirty fields json");
        assert_eq!(
            dirty_rows[0]["RequestRowName"],
            serde_json::json!("row_0_1"),
            "clock-out must target the existing clock-in row, not a new row"
        );
        assert_eq!(
            save_body
                .get("ctl00$mp$RG_Days_460627_2026_04$cellOf_ManualExit_EmployeeReports_row_0_1$ManualExit_EmployeeReports_row_0_1")
                .map(String::as_str),
            Some("18:00"),
            "clock-out must write its exit time into the existing clock-in row"
        );
        drop(requests);
        result.expect("clock-out must save and verify the existing clock-in row");
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn error_wizard_then_calendar_fix_deletes_conflict_before_submit() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("fix-wfh-delete-conflict");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let date = Date::new(2026, 4, 10).unwrap();
        let employee_id = "460627";
        let employee_short_id = 27;

        let (base_url, handle, recorded) = spawn_test_server(vec![
            http_response(
                &error_wizard_form_html(employee_id),
                "text/html; charset=utf-8",
            ),
            http_response(
                &bootstrap_response(employee_id, employee_short_id),
                "application/json",
            ),
            async_delta_response(&[("scriptStartupBlock", "ScriptContentNoTags", "")]),
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[(
                "updatePanel",
                "calendarGrid",
                &calendar_selection_html(employee_id, date, true, employee_short_id),
            )]),
            async_delta_response(&[(
                "updatePanel",
                "calendarGrid",
                &calendar_selection_html(employee_id, date, false, employee_short_id),
            )]),
            async_delta_response(&[("scriptStartupBlock", "ScriptContentNoTags", "")]),
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[(
                "updatePanel",
                "calendarGrid",
                &saved_calendar_html(employee_id, date, employee_short_id, None),
            )]),
        ]);

        let client = build_test_client(base_url, true);
        let mut provider = HilanProvider::from_client(client);
        let preview = provider
            .fix_day(
                &missing_report_target(date),
                &change_to_work_from_home(date),
                WriteMode::Execute,
            )
            .await
            .expect("execute missing-report WFH fix with conflict");

        assert!(preview.executed);
        assert_eq!(preview.summary, "fixed attendance error for 2026-04-10");
        assert_eq!(
            preview
                .provider_debug
                .as_ref()
                .and_then(|debug| debug.get("steps"))
                .and_then(serde_json::Value::as_array)
                .map(Vec::len),
            Some(3)
        );

        let day = &preview.day;
        assert_eq!(day.attendance_type.as_deref(), Some("work from home"));
        let replaced: Vec<_> = day
            .replaces
            .iter()
            .flatten()
            .map(|report| (report.action, report.attendance_type.as_deref()))
            .collect();
        assert_eq!(
            replaced,
            [
                (hr_core::ReplaceAction::Delete, Some("vacation")),
                (hr_core::ReplaceAction::Update, Some("work day")),
            ]
        );
        assert!(day.note.as_deref().unwrap_or("").contains("error form"));

        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 9);

        let delete_body = parse_form_body(&requests[5].body);
        assert_eq!(
            delete_body
                .get("ctl00$mp$RG$Days$460627$2026$04$reportsGrid_action")
                .map(String::as_str),
            Some("DELETE_ROW")
        );
        assert_eq!(
            delete_body.get("__EVENTTARGET").map(String::as_str),
            Some("ctl00$mp$RG_Days_460627_2026_04$reportsGrid")
        );
        assert_eq!(
            delete_body.get("ctl00$ms").map(String::as_str),
            Some(
                "ctl00$mp$RG_Days_460627_2026_04$reportsGrid_updatePanel|ctl00$mp$RG_Days_460627_2026_04$reportsGrid"
            )
        );
        let delete_event_argument = delete_body
            .get("__EVENTARGUMENT")
            .expect("delete event argument");
        let delete_payload: serde_json::Value =
            serde_json::from_str(delete_event_argument).expect("parse delete event argument");
        assert_eq!(
            delete_payload
                .get("ObjectId")
                .and_then(serde_json::Value::as_str),
            Some("conflict-vacation")
        );
        assert_eq!(
            delete_payload.get("RowName").and_then(serde_json::Value::as_str),
            Some(
                "ctl00$mp$RG_Days_460627_2026_04$cellOf_SysColumn_Delete_EmployeeReports_row_0_1$sysCol_EmployeeReports_row_0_1"
            )
        );
        assert_eq!(
            delete_payload
                .get("EmployeeId")
                .and_then(serde_json::Value::as_u64),
            Some(27)
        );
        assert_eq!(
            delete_payload
                .get("ReportDate")
                .and_then(serde_json::Value::as_str),
            Some("2026-04-09T21:00:00.000Z")
        );

        let save_body = parse_form_body(&requests[6].body);
        assert_eq!(
            save_body
                .get("ctl00$mp$RG_Days_460627_2026_04$cellOf_Symbol.SymbolId_EmployeeReports_row_0_0$Symbol.SymbolId_EmployeeReports_row_0_0")
                .map(String::as_str),
            Some("120")
        );
        assert_eq!(
            save_body
                .get("ctl00$mp$RG_Days_460627_2026_04$btnSave")
                .map(String::as_str),
            Some("שמירה")
        );

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn wizard_dry_run_shows_the_requested_type_and_what_is_unknown() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("wizard-dry-run-facts");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let date = Date::new(2026, 4, 10).unwrap();
        let employee_id = "460627";
        let (base_url, handle, _) = spawn_test_server(vec![
            http_response(
                &error_wizard_form_html(employee_id).replace("work from home", "remote work"),
                "text/html; charset=utf-8",
            ),
            http_response(&bootstrap_response(employee_id, 27), "application/json"),
        ]);

        let preview = HilanProvider::from_client(build_test_client(base_url, true))
            .fix_day(
                &missing_report_target(date),
                &change_to_work_from_home(date),
                WriteMode::DryRun,
            )
            .await
            .expect("dry run");
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();

        let day = &serde_json::to_value(&preview).unwrap()["day"];
        assert_eq!(
            (&day["attendance_type_code"], &day["replaces"]),
            (&serde_json::json!("120"), &serde_json::Value::Null),
            "the wizard clears the error with type 0, but the write ends as work from home"
        );
        assert_eq!(
            day["attendance_type"], "remote work",
            "the type name comes from Hilan's own list"
        );
        assert!(
            day["note"]
                .as_str()
                .unwrap_or("")
                .contains("only during --execute"),
            "{day}"
        );
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn dry_run_over_a_leave_day_names_the_leave_it_deletes() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("dry-run-leave-day");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let date = Date::new(2026, 4, 10).unwrap();
        let employee_id = "460627";
        let entry_id = "ctl00_mp_RG_Days_460627_2026_04_cellOf_ManualEntry_EmployeeReports_row_0_0_ManualEntry_EmployeeReports_row_0_0";
        let (base_url, handle, recorded) = spawn_test_server(vec![
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[(
                "updatePanel",
                "calendarGrid",
                &calendar_selection_html(employee_id, date, true, 27).replace(
                    &format!(r#"id="{entry_id}""#),
                    &format!(r#"id="{entry_id}" value="08:12""#),
                ),
            )]),
            http_response(&bootstrap_response(employee_id, 27), "application/json"),
        ]);

        let preview = HilanProvider::from_client(build_test_client(base_url, true))
            .submit_day(&change_to_work_from_home(date), WriteMode::DryRun)
            .await
            .expect("dry run");
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();

        assert_eq!(
            serde_json::to_value(&preview).unwrap()["day"],
            serde_json::json!({
                "date": "2026-04-10",
                "attendance_type_code": "120",
                "attendance_type": "work from home",
                "entry_time": "09:00",
                "exit_time": "18:00",
                "project": null,
                "replaces": [
                    {
                        "action": "delete",
                        "attendance_type_code": "481",
                        "attendance_type": "vacation",
                        "multi_day": false,
                        "entry_time": null,
                        "exit_time": null,
                        "project": null,
                    },
                    {
                        "action": "update",
                        "attendance_type_code": "0",
                        "attendance_type": "work day",
                        "multi_day": false,
                        "entry_time": "08:12",
                        "exit_time": null,
                        "project": null,
                    },
                ],
            }),
            "the preview must name the leave that the write deletes"
        );
        assert_eq!(recorded.lock().unwrap().len(), 3, "no extra page load");
    }

    #[test]
    fn parse_aspx_delta_extracts_update_panels() {
        // Simplified ASP.NET delta format
        let delta = "4|updatePanel|grid|<tr>|12|hiddenField|__VS|viewstate123|";
        let entries = parse_aspx_delta(delta);
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries.get(&("updatePanel".to_string(), "grid".to_string())),
            Some(&"<tr>".to_string())
        );
        assert_eq!(
            entries.get(&("hiddenField".to_string(), "__VS".to_string())),
            Some(&"viewstate123".to_string())
        );
    }

    #[test]
    fn parse_aspx_delta_handles_empty() {
        let entries = parse_aspx_delta("");
        assert!(entries.is_empty());
    }

    #[test]
    fn parse_aspx_delta_handles_utf8_content_lengths() {
        let content = "alert('09/04 - קיים דיווח בזמן המדווח');";
        let delta = format!(
            "{}|scriptStartupBlock|ScriptContentNoTags|{}|",
            content.chars().count(),
            content
        );

        let entries = parse_aspx_delta(&delta);

        assert_eq!(
            entries.get(&(
                "scriptStartupBlock".to_string(),
                "ScriptContentNoTags".to_string()
            )),
            Some(&content.to_string())
        );
    }

    #[test]
    fn parse_aspx_delta_checked_rejects_malformed_delta() {
        let err =
            parse_aspx_delta_checked("10|updatePanel|grid|<tr>|").expect_err("malformed delta");

        assert!(err.to_string().contains("shorter than declared length"));
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn async_write_rejects_html_response_as_outcome_unknown() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("async-write-html");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let (base_url, handle, _recorded) = spawn_test_server(vec![http_response(
            "<html><body>login</body></html>",
            "text/html; charset=utf-8",
        )]);

        let mut client = build_test_client(base_url.clone(), true);
        let base_fields = BTreeMap::from([("__VIEWSTATE".to_string(), "abc".to_string())]);

        let err = client
            .post_aspx_async_write(
                &format!("{base_url}/calendarpage.aspx"),
                &base_fields,
                &[],
                "ctl00$ms",
                "ctl00$mp$btnSave",
                false,
            )
            .await
            .expect_err("html async write should fail closed");

        assert!(err.to_string().contains("outcome unknown"));

        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn async_write_rejects_page_redirect_to_error() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("async-write-page-redirect");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let (base_url, handle, _recorded) = spawn_test_server(vec![async_delta_response(&[(
            "pageRedirect",
            "",
            "%2fhilannetv2%2fError.aspx%3faspxerrorpath%3d%2fHilannetv2%2fAttendance%2fcalendarpage.aspx",
        )])]);

        let mut client = build_test_client(base_url.clone(), true);
        let base_fields = BTreeMap::from([("__VIEWSTATE".to_string(), "abc".to_string())]);

        let err = client
            .post_aspx_async_write(
                &format!("{base_url}/calendarpage.aspx"),
                &base_fields,
                &[],
                "ctl00$ms",
                "ctl00$mp$btnSave",
                false,
            )
            .await
            .expect_err("Error.aspx pageRedirect should fail closed");

        let message = err.to_string();
        assert!(message.contains("redirected"));
        assert!(message.contains("Error.aspx"));

        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn async_write_helpers_send_browser_security_headers() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("async-write-browser-headers");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let (base_url, handle, recorded) = spawn_test_server(vec![
            async_delta_response(&[("scriptStartupBlock", "ScriptContentNoTags", "")]),
            async_delta_response(&[("scriptStartupBlock", "ScriptContentNoTags", "")]),
        ]);
        let url = format!("{base_url}/calendarpage.aspx?isOnSelf=true");
        let base_fields = BTreeMap::from([
            ("__VIEWSTATE".to_string(), "abc".to_string()),
            ("H-XSRF-Token".to_string(), String::new()),
        ]);

        let mut client = build_test_client(base_url.clone(), true);
        client
            .post_aspx_async_write(
                &url,
                &base_fields,
                &[],
                "ctl00$ms",
                "ctl00$mp$btnSave",
                false,
            )
            .await
            .expect("async write succeeds");
        client
            .post_aspx_async_event_write(
                &url,
                &base_fields,
                &[],
                "ctl00$ms",
                "ctl00$ms|ctl00$mp$reportsGrid",
                "ctl00$mp$reportsGrid",
                "{}",
                false,
            )
            .await
            .expect("async event write succeeds");

        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests.iter() {
            assert_browser_async_headers(request, &base_url, &url);
            assert_eq!(
                request.headers.get("h-xsrf-token").map(String::as_str),
                Some("")
            );
        }

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    fn http_response_with_cookies(body: &str, content_type: &str, cookies: &[&str]) -> Vec<u8> {
        let mut headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n",
            body.len()
        );
        for cookie in cookies {
            headers.push_str(&format!("Set-Cookie: {cookie}\r\n"));
        }
        headers.push_str("Connection: close\r\n\r\n");
        let mut response = headers.into_bytes();
        response.extend_from_slice(body.as_bytes());
        response
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn two_factor_sms_flow_sends_verification_and_saves_trusted_browser_cookie() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("2fa-sms-flow");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let (base_url, handle, recorded) = spawn_test_server(vec![
            http_response(
                r#"<script>window.bootstrap={"OrgId":"4321"}</script>"#,
                "text/html; charset=utf-8",
            ),
            http_response_with_cookies(
                r#"{"IsFail":true,"Code":21,"IsShowVerification":true,"IsShowSmsLogin":true,"VerificationMethod":1,"VerificationCodeSentText":"Code sent to ***1234","CellPhone":"***1234","SaveBrowserText":"Remember this browser","IsShowVerificationCode":true}"#,
                "application/json",
                &["HilanLoginState=step1-token; Path=/; HttpOnly"],
            ),
            http_response_with_cookies(
                r#"{"IsFail":false,"IsShowCaptcha":false}"#,
                "application/json",
                &[
                    "HilanAuth=session-token; Path=/; HttpOnly",
                    "HilanTrustedBrowser=trusted-xyz; Path=/; Max-Age=2592000; HttpOnly",
                ],
            ),
            http_response("<html>route</html>", "text/html; charset=utf-8"),
            http_response(r#"{"d":{}}"#, "application/json"),
        ]);

        let mut client = build_test_client(base_url.clone(), false);
        let outcome = client.begin_login().await.unwrap();
        let challenge = match outcome {
            LoginOutcome::VerificationRequired(challenge) => challenge,
            LoginOutcome::Authenticated => panic!("expected VerificationRequired"),
        };

        assert_eq!(challenge.method, VerificationMethod::Sms);
        assert_eq!(challenge.code, Some(21));
        assert_eq!(challenge.cell_phone.as_deref(), Some("***1234"));
        assert_eq!(challenge.save_browser_offered, Some(true));

        let step2 = client
            .complete_verification(" 654321 ", challenge.method, true)
            .await
            .unwrap();
        assert_eq!(step2, LoginOutcome::Authenticated);

        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 5);
        assert_eq!(
            requests[1].path,
            "/HilanCenter/Public/api/LoginApi/LoginRequest"
        );
        assert_eq!(
            requests[2].path,
            "/HilanCenter/Public/api/LoginApi/LoginRequest"
        );
        assert!(requests[2].body.contains("verificationCode=654321"));
        assert!(requests[2].body.contains("saveBrowser=true"));
        assert!(requests[2].body.contains("verificationMethod=1"));
        assert!(
            requests[2]
                .headers
                .get("cookie")
                .is_some_and(|c| c.contains("HilanLoginState=step1-token")),
            "step 2 must reuse step 1 cookie jar"
        );

        // Verify the trusted-browser cookie was persisted to disk and reloads cleanly
        let cookie_path =
            crate::config::subdomain_dir(&client.config.subdomain).join("cookies.json");
        assert!(cookie_path.exists());
        let reloaded = load_cookie_store(&client.config, &cookie_path).unwrap();
        assert!(
            reloaded
                .iter_any()
                .any(|c| c.name() == "HilanTrustedBrowser" && c.value() == "trusted-xyz"),
            "trusted-browser cookie must be persisted in encrypted cookie store"
        );

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn non_interactive_login_returns_structured_two_factor_error() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("2fa-non-interactive");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let (base_url, handle, _recorded) = spawn_test_server(vec![
            http_response(
                r#"<script>window.bootstrap={"OrgId":"4321"}</script>"#,
                "text/html; charset=utf-8",
            ),
            http_response(
                r#"{"IsFail":true,"Code":21,"IsShowVerification":true,"VerificationMethod":2,"IsShowVerificationCode":true}"#,
                "application/json",
            ),
        ]);

        let mut client = build_test_client(base_url, false);
        let err = client
            .login()
            .await
            .expect_err("non-interactive login must fail when 2FA is required");

        let two_factor = err
            .downcast_ref::<TwoFactorRequiredError>()
            .expect("error should downcast to TwoFactorRequiredError");
        assert_eq!(
            two_factor.challenge.method,
            VerificationMethod::Authenticator
        );
        assert_eq!(two_factor.challenge.save_browser_offered, Some(true));
        assert!(err.to_string().contains("shaon auth"));

        let provider_err = HilanProvider::map_error("attendance_calendar_failed", err);
        assert_eq!(provider_err.code, "two_factor_required");

        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn verification_retry_on_invalid_and_expired_codes_and_terminal_max_attempts() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("2fa-retry-codes");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let (base_url, handle, recorded) = spawn_test_server(vec![
            http_response(
                r#"<script>window.bootstrap={"OrgId":"4321"}</script>"#,
                "text/html; charset=utf-8",
            ),
            // Code 22: invalid code -> VerificationRequired so caller can retry
            http_response(
                r#"{"IsFail":true,"Code":22,"ErrorMessage":"Invalid code"}"#,
                "application/json",
            ),
            // Code 23: expired code -> VerificationRequired so caller can retry/resend
            http_response(
                r#"{"IsFail":true,"Code":23,"ErrorMessage":"Expired code"}"#,
                "application/json",
            ),
            // ResendSms
            http_response(r#"{"IsFail":false}"#, "application/json"),
            // Code 25: max attempts exceeded -> terminal error
            http_response(
                r#"{"IsFail":true,"Code":25,"ErrorMessage":"Too many attempts"}"#,
                "application/json",
            ),
        ]);

        let mut client = build_test_client(base_url, false);
        let invalid = client
            .complete_verification("000000", VerificationMethod::Sms, true)
            .await
            .unwrap();
        match invalid {
            LoginOutcome::VerificationRequired(c) => {
                assert_eq!(c.code, Some(22));
                assert_eq!(c.save_browser_offered, None);
            }
            LoginOutcome::Authenticated => panic!("expected VerificationRequired"),
        }

        let expired = client
            .complete_verification("111111", VerificationMethod::Sms, false)
            .await
            .unwrap();
        match expired {
            LoginOutcome::VerificationRequired(c) => {
                assert_eq!(c.code, Some(23));
                assert_eq!(c.save_browser_offered, None);
            }
            LoginOutcome::Authenticated => panic!("expected VerificationRequired"),
        }

        client.resend_verification_sms().await.unwrap();

        let err = client
            .complete_verification("222222", VerificationMethod::Sms, true)
            .await
            .expect_err("max attempts exceeded should fail");
        assert!(err
            .to_string()
            .contains("maximum verification attempts exceeded"));
        assert!(
            !err.to_string().contains("Too many attempts"),
            "provider prose must not be copied into auth errors"
        );

        let requests = recorded.lock().unwrap();
        assert_eq!(requests[3].method, "POST");
        assert_eq!(
            requests[3].path,
            "/HilanCenter/Public/api/LoginApi/ResendSms"
        );
        assert_eq!(requests[3].body, "{}");
        assert!(requests[2].body.contains("saveBrowser=false"));

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn reauth_on_session_expiry_preserves_trusted_browser_cookie() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("2fa-reauth-trusted-cookie");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let (base_url, handle, recorded) = spawn_test_server(vec![
            // 1. Initial protected request redirects to login (session expired)
            http_redirect("/HilanCenter/Login/Default.aspx"),
            http_response("<html>login</html>", "text/html; charset=utf-8"),
            // 2. Re-auth fetches homepage for OrgId
            http_response(
                r#"<script>window.bootstrap={"OrgId":"4321"}</script>"#,
                "text/html; charset=utf-8",
            ),
            // 3. Re-auth LoginRequest succeeds without 2FA because trusted-browser cookie is sent
            http_response_with_cookies(
                r#"{"IsFail":false}"#,
                "application/json",
                &["HilanAuth=fresh-session; Path=/; HttpOnly"],
            ),
            // 4. Hydration
            http_response("<html>route</html>", "text/html; charset=utf-8"),
            http_response(r#"{"d":{}}"#, "application/json"),
            // 5. Retried protected request succeeds
            http_response("<html>calendar ok</html>", "text/html; charset=utf-8"),
        ]);

        let mut client = build_test_client(base_url.clone(), true);
        // Seed the cookie store with a trusted-browser cookie (as if saved by prior 2FA login)
        {
            let url = reqwest::Url::parse(&base_url).unwrap();
            let mut store = client.cookie_store.lock().unwrap();
            store
                .parse(
                    "HilanTrustedBrowser=trusted-xyz; Path=/; Max-Age=2592000",
                    &url,
                )
                .unwrap();
        }

        let body = client
            .get_text(&format!(
                "{base_url}/Hilannetv2/Attendance/calendarpage.aspx"
            ))
            .await
            .unwrap();
        assert_eq!(body, "<html>calendar ok</html>");

        let requests = recorded.lock().unwrap();
        let login_req = requests
            .iter()
            .find(|r| r.path == "/HilanCenter/Public/api/LoginApi/LoginRequest")
            .expect("expected re-auth LoginRequest");
        assert!(
            login_req
                .headers
                .get("cookie")
                .is_some_and(|c| c.contains("HilanTrustedBrowser=trusted-xyz")),
            "re-auth LoginRequest must still send the trusted-browser cookie"
        );

        let cookie_path =
            crate::config::subdomain_dir(&client.config.subdomain).join("cookies.json");
        let reloaded = load_cookie_store(&client.config, &cookie_path).unwrap();
        assert!(
            reloaded
                .iter_any()
                .any(|c| c.name() == "HilanTrustedBrowser" && c.value() == "trusted-xyz"),
            "trusted-browser cookie must remain persisted in cookies.json after re-auth"
        );

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn fetch_org_id_falls_back_to_get_data_when_already_logged_in() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("fetch-org-id-logged-in");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let (base_url, handle, recorded) = spawn_test_server(vec![
            http_redirect("/Hilannetv2/ng/management/home"),
            http_response("<html><body>Angular app</body></html>", "text/html"),
            http_response(
                r#"{"PrincipalUser":{"UserId":"12345","EmployeeId":12345,"Name":"Test","IsManager":false},"OrganizationId":"4321"}"#,
                "application/json",
            ),
        ]);

        let mut client = build_test_client(base_url, true);
        let org_id = client.fetch_org_id().await.unwrap();
        assert_eq!(org_id, "4321");

        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests[2].path,
            "/Hilannetv2/Services/Public/WS/HEmployeeStripApiapi.asmx/GetData"
        );

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn sanitize_provider_text_strips_ansi_control_chars_and_bounds_length() {
        let dirty = "\x1b[31mLogin\x1b[0m\r\nfailed\x07\x00\t  bad\x1b]0;title\x07 input";
        assert_eq!(
            sanitize_provider_text(dirty, 200).as_deref(),
            Some("Login failed bad input")
        );

        let long = "a".repeat(300);
        let bounded = sanitize_provider_text(&long, 50).expect("bounded");
        assert_eq!(bounded.chars().count(), 50);
        assert!(bounded.ends_with("..."));
    }

    #[test]
    fn mask_phone_hint_keeps_only_last_four_digits() {
        assert_eq!(mask_phone_hint("050-123-4567").as_deref(), Some("***4567"));
        assert_eq!(
            mask_phone_hint("+972 50 123 4567").as_deref(),
            Some("***4567")
        );
        assert_eq!(mask_phone_hint("***1234").as_deref(), Some("***1234"));
        assert_eq!(
            mask_phone_hint("0501234567\x1b[31m").as_deref(),
            Some("***4567")
        );
        assert_eq!(mask_phone_hint("123"), None);
    }

    #[test]
    fn classify_login_response_distinguishes_save_browser_offered_withdrawn_and_omitted() {
        let offered: LoginResponse = serde_json::from_str(
            r#"{"IsFail":true,"Code":21,"IsShowVerification":true,"VerificationMethod":1,"IsShowVerificationCode":true}"#,
        )
        .unwrap();
        match classify_login_response("https://example.hilan.co.il", offered).unwrap() {
            LoginOutcome::VerificationRequired(c) => {
                assert_eq!(c.save_browser_offered, Some(true));
                assert!(c.is_save_browser_offered());
            }
            LoginOutcome::Authenticated => panic!("expected VerificationRequired"),
        }

        let withdrawn: LoginResponse = serde_json::from_str(
            r#"{"IsFail":true,"Code":22,"IsShowVerification":true,"VerificationMethod":1,"IsShowVerificationCode":false,"SaveBrowserText":"ignored"}"#,
        )
        .unwrap();
        match classify_login_response("https://example.hilan.co.il", withdrawn).unwrap() {
            LoginOutcome::VerificationRequired(c) => {
                assert_eq!(c.save_browser_offered, Some(false));
                assert!(!c.is_save_browser_offered());
            }
            LoginOutcome::Authenticated => panic!("expected VerificationRequired"),
        }

        let omitted: LoginResponse = serde_json::from_str(
            r#"{"IsFail":true,"Code":22,"SaveBrowserText":"Remember this browser"}"#,
        )
        .unwrap();
        match classify_login_response("https://example.hilan.co.il", omitted).unwrap() {
            LoginOutcome::VerificationRequired(c) => {
                assert_eq!(c.save_browser_offered, None);
                assert!(!c.is_save_browser_offered());
            }
            LoginOutcome::Authenticated => panic!("expected VerificationRequired"),
        }
    }

    #[test]
    fn auth_diagnostics_never_copy_provider_prose_and_only_mask_phone_hint() {
        const SENTINEL: &str = "UNTRUSTED_PROVIDER_PROSE_999";

        // Verification challenge: only independently masked phone hint survives.
        let challenge_login: LoginResponse = serde_json::from_str(&format!(
            r#"{{
                "IsFail": true,
                "Code": 21,
                "IsShowVerification": true,
                "VerificationMethod": 1,
                "ErrorMessage": "{SENTINEL}",
                "VerificationCodeSentText": "{SENTINEL} 050-123-4567",
                "SaveBrowserText": "{SENTINEL}",
                "CellPhone": "050-123-4567",
                "IsShowVerificationCode": true
            }}"#
        ))
        .unwrap();
        match classify_login_response("https://example.hilan.co.il", challenge_login).unwrap() {
            LoginOutcome::VerificationRequired(challenge) => {
                assert_eq!(challenge.cell_phone.as_deref(), Some("***4567"));
                let serialized = serde_json::to_string(&challenge).unwrap();
                assert!(!serialized.contains(SENTINEL));
                assert!(!serialized.contains("050"));
            }
            LoginOutcome::Authenticated => panic!("expected VerificationRequired"),
        }

        // Terminal auth failures: fixed local messages selected by result code, never ErrorMessage.
        for payload in [
            format!(r#"{{"IsFail":true,"Code":24,"ErrorMessage":"{SENTINEL}"}}"#),
            format!(r#"{{"IsFail":true,"Code":25,"ErrorMessage":"{SENTINEL}"}}"#),
            format!(r#"{{"IsFail":true,"Code":26,"ErrorMessage":"{SENTINEL}"}}"#),
            format!(r#"{{"IsFail":true,"Code":99,"ErrorMessage":"{SENTINEL}"}}"#),
            format!(r#"{{"IsFail":true,"ErrorMessage":"{SENTINEL}"}}"#),
        ] {
            let login: LoginResponse = serde_json::from_str(&payload).unwrap();
            let err = classify_login_response("https://example.hilan.co.il", login)
                .expect_err("expected login error");
            assert!(
                !err.to_string().contains(SENTINEL),
                "provider prose leaked into auth error: {err}"
            );
        }
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn resend_sms_error_uses_fixed_local_message_and_never_copies_provider_prose() {
        const SENTINEL: &str = "UNTRUSTED_RESEND_PROSE_999";
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("resend-sms-no-prose");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let (base_url, handle, _recorded) = spawn_test_server(vec![
            http_response(
                &format!(r#"{{"IsFail":true,"Code":26,"ErrorMessage":"{SENTINEL}"}}"#),
                "application/json",
            ),
            http_response(
                &format!("<html><body>{SENTINEL} login page</body></html>"),
                "text/html; charset=utf-8",
            ),
        ]);

        let mut client = build_test_client(base_url, false);
        let err = client
            .resend_verification_sms()
            .await
            .expect_err("resend failure must return error");
        let rendered = err.to_string();
        assert!(rendered.contains("provider could not send the SMS"));
        assert!(
            !rendered.contains(SENTINEL),
            "provider prose leaked into resend error: {rendered}"
        );

        let html_err = client
            .resend_verification_sms()
            .await
            .expect_err("unexpected HTML 200 response must fail resend");
        let html_rendered = html_err.to_string();
        assert!(html_rendered.contains("unexpected response from provider"));
        assert!(
            !html_rendered.contains(SENTINEL),
            "HTML body leaked into resend error: {html_rendered}"
        );

        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn sanitize_error_body_drops_html_and_stack_traces() {
        let html = "<!DOCTYPE html><html><body>Internal Server Error <script>alert(1)</script></body></html>";
        assert_eq!(sanitize_error_body(html), None);

        let asmx_json = r#"{"Message":"Session \u001b[31mexpired\u001b[0m","StackTrace":"at Hilan.Secret.Internal()","ExceptionType":"System.Exception"}"#;
        let sanitized = sanitize_error_body(asmx_json).expect("sanitized message");
        assert_eq!(sanitized, "Session expired");
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn sync_from_calendar_preserves_two_factor_required_from_absences_fetch() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("sync-from-calendar-2fa");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let calendar_html = r#"<html><body><form id="aspnetForm">
            <input type="hidden" name="__VIEWSTATE" value="vs" />
            <select name="ctl00$mp$Symbol.SymbolId">
                <option value="0">Work Day</option>
                <option value="120">Work From Home</option>
            </select>
        </form></body></html>"#;

        let (base_url, handle, _recorded) = spawn_test_server(vec![
            // 1. GET calendar page succeeds with dropdown types
            http_response(calendar_html, "text/html; charset=utf-8"),
            // 2. POST absences API redirects to login (session expired)
            http_redirect("/HilanCenter/Login/Default.aspx"),
            http_response("<html>login</html>", "text/html; charset=utf-8"),
            // 3. Re-login fetches OrgId then hits 2FA challenge
            http_response(
                r#"<script>window.bootstrap={"OrgId":"4321"}</script>"#,
                "text/html; charset=utf-8",
            ),
            http_response(
                r#"{"IsFail":true,"Code":21,"IsShowVerification":true,"VerificationMethod":1}"#,
                "application/json",
            ),
        ]);

        let mut client = build_test_client(base_url, true);
        let subdomain = client.config.subdomain.clone();
        let err = crate::ontology::sync_from_calendar(&mut client, &subdomain)
            .await
            .expect_err("sync_from_calendar must propagate TwoFactorRequiredError");

        assert!(
            err.chain()
                .any(|cause| cause.is::<TwoFactorRequiredError>()),
            "expected TwoFactorRequiredError in error chain, got: {err:#}"
        );
        assert!(
            !crate::ontology::ontology_path(&subdomain).exists(),
            "partial ontology cache must not be written when 2FA interrupts absences fetch"
        );

        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    fn with_project_picker(html: String, employee_id: &str, date: Date, row_name: &str) -> String {
        let picker = input_field(
            &format!(
                "ctl00$mp$RG_Days_{}_{:04}_{:02}$cellOf_Project.ProjectForView_EmployeeReports_{row_name}$ctl00",
                employee_id,
                date.year(),
                date.month()
            ),
            "Type project code/name",
        );
        html.replace("</form>", &format!("{picker}</form>"))
    }
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn submit_day_with_project_resolves_and_posts_project_fields() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("submit-day-project");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let date = Date::new(2026, 4, 10).unwrap();
        let employee_id = "460627";
        let employee_short_id = 27;

        let (base_url, handle, recorded) = spawn_test_server(vec![
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[(
                "updatePanel",
                "calendarGrid",
                &with_project_picker(
                    calendar_selection_html(employee_id, date, false, employee_short_id),
                    employee_id,
                    date,
                    "row_0_0",
                ),
            )]),
            http_response(
                r#"{"d":[{"__type":"Hilan.HilanNet.Common.ViewModels.Common.HIdNamePair","Id":"1001","Name":"1001 - alpha","AdditionalParameters":null}]}"#,
                "application/json",
            ),
            http_response(
                &bootstrap_response(employee_id, employee_short_id),
                "application/json",
            ),
            async_delta_response(&[("scriptStartupBlock", "ScriptContentNoTags", "")]),
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[(
                "updatePanel",
                "calendarGrid",
                &saved_calendar_html(employee_id, date, employee_short_id, Some("1001")),
            )]),
        ]);

        let client = build_test_client(base_url, true);
        let mut provider = HilanProvider::from_client(client);
        let preview = provider
            .submit_day(
                &AttendanceChange {
                    date,
                    attendance_type_code: Some("120".to_string()),
                    use_default_attendance_type: false,
                    entry_time: Some("09:00".to_string()),
                    exit_time: Some("18:00".to_string()),
                    comment: None,
                    project: Some("alpha".to_string()),
                    project_exact_id: false,
                    clear_entry: false,
                    clear_exit: false,
                    clear_comment: false,
                },
                WriteMode::Execute,
            )
            .await
            .expect("submit day with project");

        assert!(preview.executed);
        assert_eq!(preview.debug_field("project"), Some("1001 - alpha"));
        assert_eq!(preview.debug_field("project_id"), Some("1001"));

        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 7);
        assert_eq!(
            requests[2].path,
            "/Hilannetv2/Services/Public/WS/HUtilService.asmx/GetProjects"
        );
        let project_req: serde_json::Value =
            serde_json::from_str(&requests[2].body).expect("parse GetProjects request");
        assert_eq!(project_req["prefixText"], "alpha");
        assert_eq!(project_req["opName"], "");
        assert_eq!(project_req["parameters"], "1,2026-4-10,460627");

        let save_body = parse_form_body(&requests[4].body);
        assert_eq!(
            save_body
                .get("ctl00$mp$RG_Days_460627_2026_04$cellOf_Project.ProjectForView_EmployeeReports_row_0_0$ctl00")
                .map(String::as_str),
            Some("1001 - alpha")
        );
        assert_eq!(
            save_body
                .get("ctl00$mp$RG_Days_460627_2026_04$cellOf_Project.ProjectForView_EmployeeReports_row_0_0$ctl00$value")
                .map(String::as_str),
            Some("1001")
        );
        let dirty_json = save_body
            .get("ctl00_mp_RG_Days_460627_2026_04_reportsGrid_data")
            .expect("reportsGrid_data dirty fields");
        let dirty_rows: serde_json::Value =
            serde_json::from_str(dirty_json).expect("parse dirty fields json");
        assert_eq!(
            dirty_rows[0]["DirtyFields"]["Project.ProjectForView"],
            serde_json::json!(true)
        );

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn submit_day_with_invalid_project_fails_before_deleting_conflicting_absence() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("submit-day-invalid-project-no-delete");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let date = Date::new(2026, 4, 10).unwrap();
        let employee_id = "460627";
        let employee_short_id = 27;

        // Only 3 responses are queued: GET calendar, RefreshSelectedDays (with
        // a conflicting absence row), and GetProjects returning empty. If the
        // code tried to delete the conflicting absence before resolving the
        // project, a 4th request would be sent before failing.
        let (base_url, handle, recorded) = spawn_test_server(vec![
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[(
                "updatePanel",
                "calendarGrid",
                &calendar_selection_html(employee_id, date, true, employee_short_id),
            )]),
            http_response(r#"{"d":[]}"#, "application/json"),
        ]);

        let client = build_test_client(base_url, true);
        let mut provider = HilanProvider::from_client(client);
        let err = provider
            .submit_day(
                &AttendanceChange {
                    date,
                    attendance_type_code: Some("120".to_string()),
                    use_default_attendance_type: false,
                    entry_time: Some("09:00".to_string()),
                    exit_time: Some("18:00".to_string()),
                    comment: None,
                    project: Some("missing-project".to_string()),
                    project_exact_id: false,
                    clear_entry: false,
                    clear_exit: false,
                    clear_comment: false,
                },
                WriteMode::Execute,
            )
            .await
            .expect_err("invalid project must fail before deleting conflicting absence");

        assert!(err.message.contains("No project found"));
        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests[2].path,
            "/Hilannetv2/Services/Public/WS/HUtilService.asmx/GetProjects"
        );

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn error_wizard_then_calendar_fix_with_project_resolves_once_and_does_not_skip_save() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("fix-wfh-project-single-lookup");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let date = Date::new(2026, 4, 10).unwrap();
        let employee_id = "460627";
        let employee_short_id = 27;

        // Note: GetProjects is only queued ONCE (request 1) before step 1.
        // The calendar selection response has a conflicting absence row that
        // gets deleted, leaving a matching WFH row — yet because a project was
        // requested, the calendar save is NOT skipped and still posts the
        // project fields without calling GetProjects a second time.
        let (base_url, handle, recorded) = spawn_test_server(vec![
            // 0: bootstrap for up-front project lookup
            http_response(
                &bootstrap_response(employee_id, employee_short_id),
                "application/json",
            ),
            // 1: GetProjects (only lookup for the entire multi-step fix)
            http_response(
                r#"{"d":[{"__type":"Hilan.HilanNet.Common.ViewModels.Common.HIdNamePair","Id":"1001","Name":"1001 - alpha","AdditionalParameters":null}]}"#,
                "application/json",
            ),
            // 2: GET error wizard form (with Project picker)
            http_response(
                &with_project_picker(
                    error_wizard_form_html(employee_id),
                    employee_id,
                    date,
                    "row_0_0",
                ),
                "text/html; charset=utf-8",
            ),
            // 3: POST error wizard clear
            async_delta_response(&[("scriptStartupBlock", "ScriptContentNoTags", "")]),
            // 4: GET calendar form
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            // 5: POST RefreshSelectedDays (returns conflicting absence row + Project picker)
            async_delta_response(&[(
                "updatePanel",
                "calendarGrid",
                &with_project_picker(
                    calendar_selection_html(employee_id, date, true, employee_short_id),
                    employee_id,
                    date,
                    "row_0_0",
                ),
            )]),
            // 6: POST delete conflicting absence
            async_delta_response(&[(
                "updatePanel",
                "calendarGrid",
                &with_project_picker(
                    calendar_selection_html(employee_id, date, false, employee_short_id),
                    employee_id,
                    date,
                    "row_0_0",
                ),
            )]),
            // 7: POST calendar save with project
            async_delta_response(&[("scriptStartupBlock", "ScriptContentNoTags", "")]),
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[(
                "updatePanel",
                "calendarGrid",
                &saved_calendar_html(employee_id, date, employee_short_id, Some("1001")),
            )]),
        ]);

        let client = build_test_client(base_url, true);
        let mut provider = HilanProvider::from_client(client);
        let mut change = change_to_work_from_home(date);
        change.project = Some("1001".to_string());
        let preview = provider
            .fix_day(&missing_report_target(date), &change, WriteMode::Execute)
            .await
            .expect("multi-step fix with project");

        assert!(preview.executed);
        assert_eq!(preview.debug_field("project"), Some("1001 - alpha"));

        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 10);
        let project_lookups = requests
            .iter()
            .filter(|r| r.path == "/Hilannetv2/Services/Public/WS/HUtilService.asmx/GetProjects")
            .count();
        assert_eq!(
            project_lookups, 1,
            "GetProjects must be called exactly once"
        );

        let save_body = parse_form_body(&requests[7].body);
        assert_eq!(
            save_body
                .get("ctl00$mp$RG_Days_460627_2026_04$cellOf_Project.ProjectForView_EmployeeReports_row_0_0$ctl00")
                .map(String::as_str),
            Some("1001 - alpha")
        );
        assert_eq!(
            save_body
                .get("ctl00$mp$RG_Days_460627_2026_04$cellOf_Project.ProjectForView_EmployeeReports_row_0_0$ctl00$value")
                .map(String::as_str),
            Some("1001")
        );

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn submit_day_rejects_project_when_calendar_row_lacks_picker_before_deleting_conflict() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("submit-day-missing-picker-no-delete");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let date = Date::new(2026, 4, 10).unwrap();
        let employee_id = "460627";
        let employee_short_id = 27;

        // Calendar selection HTML has NO Project picker input and HAS a conflicting absence row.
        // Only 3 responses are queued (GET calendar, RefreshSelectedDays, GetProjects):
        // submit_day must fail BEFORE sending any delete request.
        let (base_url, handle, recorded) = spawn_test_server(vec![
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[(
                "updatePanel",
                "calendarGrid",
                &calendar_selection_html(employee_id, date, true, employee_short_id),
            )]),
            http_response(
                r#"{"d":[{"__type":"Hilan.HilanNet.Common.ViewModels.Common.HIdNamePair","Id":"1001","Name":"1001 - alpha","AdditionalParameters":null}]}"#,
                "application/json",
            ),
        ]);

        let client = build_test_client(base_url, true);
        let mut provider = HilanProvider::from_client(client);
        let err = provider
            .submit_day(
                &AttendanceChange {
                    date,
                    attendance_type_code: Some("120".to_string()),
                    use_default_attendance_type: false,
                    entry_time: Some("09:00".to_string()),
                    exit_time: Some("18:00".to_string()),
                    comment: None,
                    project: Some("1001".to_string()),
                    project_exact_id: false,
                    clear_entry: false,
                    clear_exit: false,
                    clear_comment: false,
                },
                WriteMode::Execute,
            )
            .await
            .expect_err("missing project picker must fail before conflict deletion");

        assert!(err.message.contains("does not expose a Project picker"));
        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 3, "no delete or save POST may be sent");

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn error_wizard_rejects_project_before_first_write_when_picker_is_absent() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("wizard-missing-picker-no-write");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let date = Date::new(2026, 4, 10).unwrap();
        let employee_id = "460627";
        let employee_short_id = 27;

        // Error wizard HTML has NO Project picker. Only 3 responses are queued
        // (bootstrap, GetProjects, GET error wizard): must reject before any POST.
        let (base_url, handle, recorded) = spawn_test_server(vec![
            http_response(
                &bootstrap_response(employee_id, employee_short_id),
                "application/json",
            ),
            http_response(
                r#"{"d":[{"__type":"Hilan.HilanNet.Common.ViewModels.Common.HIdNamePair","Id":"1001","Name":"1001 - alpha","AdditionalParameters":null}]}"#,
                "application/json",
            ),
            http_response(
                &error_wizard_form_html(employee_id),
                "text/html; charset=utf-8",
            ),
        ]);

        let client = build_test_client(base_url, true);
        let mut provider = HilanProvider::from_client(client);
        let mut change = change_to_work_from_home(date);
        change.project = Some("1001".to_string());
        let err = provider
            .fix_day(&missing_report_target(date), &change, WriteMode::Execute)
            .await
            .expect_err("error wizard without Project picker must reject before first write");

        assert!(err.message.contains("does not expose a Project picker"));
        let requests = recorded.lock().unwrap();
        assert_eq!(
            requests.len(),
            3,
            "must not submit wizard POST when picker is absent"
        );

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn submit_day_with_project_reloads_grid_when_delete_returns_minimal_delta() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("submit-day-minimal-delete-delta");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let date = Date::new(2026, 4, 10).unwrap();
        let employee_id = "460627";
        let employee_short_id = 27;

        let (base_url, handle, recorded) = spawn_test_server(vec![
            // 0: GET calendar
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            // 1: RefreshSelectedDays (has conflicting absence + Project picker)
            async_delta_response(&[(
                "updatePanel",
                "calendarGrid",
                &with_project_picker(
                    calendar_selection_html(employee_id, date, true, employee_short_id),
                    employee_id,
                    date,
                    "row_0_0",
                ),
            )]),
            // 2: GetProjects
            http_response(
                r#"{"d":[{"__type":"Hilan.HilanNet.Common.ViewModels.Common.HIdNamePair","Id":"1001","Name":"1001 - alpha","AdditionalParameters":null}]}"#,
                "application/json",
            ),
            // 3: DELETE_ROW returns valid minimal delta (only script + hiddenField, NO grid)
            async_delta_response(&[
                ("hiddenField", "__VIEWSTATE", "post-delete-viewstate"),
                ("scriptStartupBlock", "ScriptContentNoTags", ""),
            ]),
            // 4: Automatic reload GET calendar
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            // 5: Automatic reload RefreshSelectedDays (conflict gone, Project picker present)
            async_delta_response(&[(
                "updatePanel",
                "calendarGrid",
                &with_project_picker(
                    calendar_selection_html(employee_id, date, false, employee_short_id),
                    employee_id,
                    date,
                    "row_0_0",
                ),
            )]),
            // 6: bootstrap for save
            http_response(
                &bootstrap_response(employee_id, employee_short_id),
                "application/json",
            ),
            // 7: Final calendar save POST
            async_delta_response(&[("scriptStartupBlock", "ScriptContentNoTags", "")]),
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[(
                "updatePanel",
                "calendarGrid",
                &saved_calendar_html(employee_id, date, employee_short_id, Some("1001")),
            )]),
        ]);

        let client = build_test_client(base_url, true);
        let mut provider = HilanProvider::from_client(client);
        let preview = provider
            .submit_day(
                &AttendanceChange {
                    date,
                    attendance_type_code: Some("120".to_string()),
                    use_default_attendance_type: false,
                    entry_time: Some("09:00".to_string()),
                    exit_time: Some("18:00".to_string()),
                    comment: None,
                    project: Some("1001".to_string()),
                    project_exact_id: false,
                    clear_entry: false,
                    clear_exit: false,
                    clear_comment: false,
                },
                WriteMode::Execute,
            )
            .await
            .expect("minimal delete delta must reload grid and succeed");

        assert!(preview.executed);
        assert_eq!(preview.debug_field("project"), Some("1001 - alpha"));

        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 10);
        let save_body = parse_form_body(&requests[7].body);
        assert_eq!(
            save_body
                .get("ctl00$mp$RG_Days_460627_2026_04$cellOf_Project.ProjectForView_EmployeeReports_row_0_0$ctl00")
                .map(String::as_str),
            Some("1001 - alpha")
        );
        assert_eq!(
            save_body
                .get("ctl00$mp$RG_Days_460627_2026_04$cellOf_Project.ProjectForView_EmployeeReports_row_0_0$ctl00$value")
                .map(String::as_str),
            Some("1001")
        );

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn submit_day_with_project_returns_delete_receipt_when_post_delete_reload_lacks_picker() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("submit-day-delete-receipt");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let date = Date::new(2026, 4, 10).unwrap();
        let employee_id = "460627";
        let employee_short_id = 27;

        let (base_url, handle, recorded) = spawn_test_server(vec![
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[(
                "updatePanel",
                "calendarGrid",
                &with_project_picker(
                    calendar_selection_html(employee_id, date, true, employee_short_id),
                    employee_id,
                    date,
                    "row_0_0",
                ),
            )]),
            http_response(
                r#"{"d":[{"__type":"Hilan.HilanNet.Common.ViewModels.Common.HIdNamePair","Id":"1001","Name":"1001 - alpha","AdditionalParameters":null}]}"#,
                "application/json",
            ),
            // DELETE_ROW succeeds with minimal delta
            async_delta_response(&[
                ("hiddenField", "__VIEWSTATE", "post-delete-viewstate"),
                ("scriptStartupBlock", "ScriptContentNoTags", ""),
            ]),
            // Reloaded grid has NO Project picker -> post-delete validation must fail WITH receipt
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[(
                "updatePanel",
                "calendarGrid",
                &calendar_selection_html(employee_id, date, false, employee_short_id),
            )]),
        ]);

        let client = build_test_client(base_url, true);
        let mut provider = HilanProvider::from_client(client);
        let err = provider
            .submit_day(
                &AttendanceChange {
                    date,
                    attendance_type_code: Some("120".to_string()),
                    use_default_attendance_type: false,
                    entry_time: Some("09:00".to_string()),
                    exit_time: Some("18:00".to_string()),
                    comment: None,
                    project: Some("1001".to_string()),
                    project_exact_id: false,
                    clear_entry: false,
                    clear_exit: false,
                    clear_comment: false,
                },
                WriteMode::Execute,
            )
            .await
            .expect_err("missing picker after reload must fail with delete receipt");

        assert!(
            err.message
                .contains("partial commit for 2026-04-10: deleted 1 conflicting calendar row(s)"),
            "error must include committed deletion receipt: {}",
            err.message
        );
        assert!(err.message.contains("does not expose a Project picker"));

        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 6, "must not send final save POST");

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn submit_day_with_project_rejects_mismatched_dom_and_server_row_type_without_writing() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("submit-day-mismatched-row-type");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let date = Date::new(2026, 4, 10).unwrap();
        let employee_id = "460627";
        let employee_short_id = 27;

        // DOM row0 has selected symbol "0" (work day), while RowData reports
        // symbol "120" (mismatch!). Only 3 responses queued -> zero writes allowed.
        let mismatched_html = with_project_picker(
            calendar_selection_html(employee_id, date, false, employee_short_id)
                .replace(r#"\"First\":\"0\""#, r#"\"First\":\"120\""#),
            employee_id,
            date,
            "row_0_0",
        );

        let (base_url, handle, recorded) = spawn_test_server(vec![
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[("updatePanel", "calendarGrid", &mismatched_html)]),
            http_response(
                r#"{"d":[{"__type":"Hilan.HilanNet.Common.ViewModels.Common.HIdNamePair","Id":"1001","Name":"1001 - alpha","AdditionalParameters":null}]}"#,
                "application/json",
            ),
        ]);

        let client = build_test_client(base_url, true);
        let mut provider = HilanProvider::from_client(client);
        let err = provider
            .submit_day(
                &AttendanceChange {
                    date,
                    attendance_type_code: Some("120".to_string()),
                    use_default_attendance_type: false,
                    entry_time: Some("09:00".to_string()),
                    exit_time: Some("18:00".to_string()),
                    comment: None,
                    project: Some("1001".to_string()),
                    project_exact_id: false,
                    clear_entry: false,
                    clear_exit: false,
                    clear_comment: false,
                },
                WriteMode::Execute,
            )
            .await
            .expect_err("mismatched DOM/server row type must reject before writing");

        assert!(
            err.message
                .contains("Could not verify existing attendance rows"),
            "unexpected error: {}",
            err.message
        );
        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 3, "no delete or save write may be sent");

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    fn calendar_selection_two_conflicts_html(
        employee_id: &str,
        date: Date,
        employee_short_id: u32,
        second_symbol: &str,
    ) -> String {
        let row0 = calendar_row0(employee_id);
        let row1 = conflict_calendar_row(employee_id);
        let row2 = format!(
            r#"
            <tr id="ctl00_mp_RG_Days_{employee_id}_2026_04_EmployeeReports_row_0_2">
                <td>
                    <select name="ctl00$mp$RG_Days_{employee_id}_2026_04$cellOf_Symbol.SymbolId_EmployeeReports_row_0_2$Symbol.SymbolId_EmployeeReports_row_0_2">
                        <option value="0">work day</option>
                        <option selected="selected" value="{second_symbol}" isabsencesymbol="true">absence</option>
                    </select>
                </td>
            </tr>
            "#
        );
        let row_data = vec![
            work_day_row_data("existing-work-day", employee_short_id),
            conflict_absence_row_data("conflict-1", employee_short_id),
            serde_json::json!({
                "ID": "conflict-2",
                "IsRange": false,
                "EmployeeId": employee_short_id,
                "ReportDate": "/Date(1775768400000)/",
                "IsReportDeleted": false,
                "Symbol": { "First": second_symbol, "Second": "absence" }
            }),
        ];
        let row_data_script = row_data_script(date, &row_data);
        with_project_picker(
            format!(
                r#"
                <html><body>
                    <form id="aspnetForm">
                        {}
                        {}
                        {}
                        {}
                        {}
                        {}
                        {}
                        <table><tbody>{row0}{row1}{row2}</tbody></table>
                        {row_data_script}
                    </form>
                </body></html>
                "#,
                input_field("__VIEWSTATE", "calendar-selection-viewstate"),
                input_field("__VIEWSTATEGENERATOR", "calendar-selection-generator"),
                input_field("H-XSRF-Token", "calendar-selection-xsrf"),
                input_field("ctl00$mp$Strip$hCurrentItemId", employee_id),
                input_field("ctl00$mp$currentMonth", "01/04/2026"),
                input_field("ctl00$mp$scriptBox", ""),
                input_field("Time", "09:00"),
            ),
            employee_id,
            date,
            "row_0_0",
        )
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn submit_day_with_project_preserves_first_delete_receipt_when_second_delete_fails() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("submit-day-two-conflicts-second-refused");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let date = Date::new(2026, 4, 10).unwrap();
        let employee_id = "460627";
        let employee_short_id = 27;

        let initial_html =
            calendar_selection_two_conflicts_html(employee_id, date, employee_short_id, "483");
        let after_first_delete = with_project_picker(
            calendar_selection_html(employee_id, date, true, employee_short_id)
                .replace("481", "483")
                .replace("conflict-vacation", "conflict-2"),
            employee_id,
            date,
            "row_0_0",
        );

        let (base_url, handle, recorded) = spawn_test_server(vec![
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[("updatePanel", "calendarGrid", &initial_html)]),
            http_response(
                r#"{"d":[{"__type":"Hilan.HilanNet.Common.ViewModels.Common.HIdNamePair","Id":"1001","Name":"1001 - alpha","AdditionalParameters":null}]}"#,
                "application/json",
            ),
            // First delete succeeds, leaving second conflict
            async_delta_response(&[("updatePanel", "calendarGrid", &after_first_delete)]),
            // Second delete refused by server
            async_delta_response(&[("pageRedirect", "", "/Hilannetv2/error.aspx")]),
        ]);

        let client = build_test_client(base_url, true);
        let mut provider = HilanProvider::from_client(client);
        let err = provider
            .submit_day(
                &AttendanceChange {
                    date,
                    attendance_type_code: Some("120".to_string()),
                    use_default_attendance_type: false,
                    entry_time: Some("09:00".to_string()),
                    exit_time: Some("18:00".to_string()),
                    comment: None,
                    project: Some("1001".to_string()),
                    project_exact_id: false,
                    clear_entry: false,
                    clear_exit: false,
                    clear_comment: false,
                },
                WriteMode::Execute,
            )
            .await
            .expect_err("second delete refusal must preserve first delete receipt");

        assert!(
            err.message
                .contains("partial commit for 2026-04-10: deleted 1 conflicting calendar row(s)"),
            "error must include confirmed first delete receipt: {}",
            err.message
        );
        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 5);

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn submit_day_with_project_revalidates_refreshed_form_before_second_delete() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("submit-day-unverified-before-second-delete");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let date = Date::new(2026, 4, 10).unwrap();
        let employee_id = "460627";
        let employee_short_id = 27;

        let initial_html =
            calendar_selection_two_conflicts_html(employee_id, date, employee_short_id, "483");
        // Refreshed form after first delete has mismatched DOM vs RowData symbol
        // so `reports_verified` is false -> must stop BEFORE sending second delete!
        let unverified_after_first = with_project_picker(
            calendar_selection_html(employee_id, date, true, employee_short_id)
                .replace(r#"\"First\":\"481\""#, r#"\"First\":\"999\""#),
            employee_id,
            date,
            "row_0_0",
        );

        let (base_url, handle, recorded) = spawn_test_server(vec![
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[("updatePanel", "calendarGrid", &initial_html)]),
            http_response(
                r#"{"d":[{"__type":"Hilan.HilanNet.Common.ViewModels.Common.HIdNamePair","Id":"1001","Name":"1001 - alpha","AdditionalParameters":null}]}"#,
                "application/json",
            ),
            // First delete returns unverified refreshed grid -> only 4 requests total!
            async_delta_response(&[("updatePanel", "calendarGrid", &unverified_after_first)]),
        ]);

        let client = build_test_client(base_url, true);
        let mut provider = HilanProvider::from_client(client);
        let err = provider
            .submit_day(
                &AttendanceChange {
                    date,
                    attendance_type_code: Some("120".to_string()),
                    use_default_attendance_type: false,
                    entry_time: Some("09:00".to_string()),
                    exit_time: Some("18:00".to_string()),
                    comment: None,
                    project: Some("1001".to_string()),
                    project_exact_id: false,
                    clear_entry: false,
                    clear_exit: false,
                    clear_comment: false,
                },
                WriteMode::Execute,
            )
            .await
            .expect_err("unverified refreshed grid must stop before second delete");

        assert_eq!(err.code, "attendance_submit_outcome_unknown");
        assert!(
            err.message.contains("0 confirmed deletes"),
            "unverified refreshed grid must not promote unconfirmed delete to committed: {}",
            err.message
        );
        assert!(err.message.contains("did not verify removal"));
        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 4, "second delete must NOT be sent");

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn submit_day_with_project_rejects_ambiguous_same_symbol_rows_without_writing() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("submit-day-ambiguous-same-symbol");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let date = Date::new(2026, 4, 10).unwrap();
        let employee_id = "460627";
        let employee_short_id = 27;

        // Two distinct server absence rows share symbol "481" -> ambiguous binding
        // must be rejected BEFORE any delete or save write.
        let ambiguous_html =
            calendar_selection_two_conflicts_html(employee_id, date, employee_short_id, "481");

        let (base_url, handle, recorded) = spawn_test_server(vec![
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[("updatePanel", "calendarGrid", &ambiguous_html)]),
            http_response(
                r#"{"d":[{"__type":"Hilan.HilanNet.Common.ViewModels.Common.HIdNamePair","Id":"1001","Name":"1001 - alpha","AdditionalParameters":null}]}"#,
                "application/json",
            ),
        ]);

        let client = build_test_client(base_url, true);
        let mut provider = HilanProvider::from_client(client);
        let err = provider
            .submit_day(
                &AttendanceChange {
                    date,
                    attendance_type_code: Some("120".to_string()),
                    use_default_attendance_type: false,
                    entry_time: Some("09:00".to_string()),
                    exit_time: Some("18:00".to_string()),
                    comment: None,
                    project: Some("1001".to_string()),
                    project_exact_id: false,
                    clear_entry: false,
                    clear_exit: false,
                    clear_comment: false,
                },
                WriteMode::Execute,
            )
            .await
            .expect_err("ambiguous same-symbol rows must reject before writing");

        assert!(
            err.message
                .contains("Could not verify existing attendance rows"),
            "unexpected error: {}",
            err.message
        );
        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 3, "zero writes allowed on ambiguous rows");

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn submit_day_with_project_stops_when_delete_response_still_shows_deleted_object() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("submit-day-unchanged-grid-after-delete");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let date = Date::new(2026, 4, 10).unwrap();
        let employee_id = "460627";
        let employee_short_id = 27;

        let unchanged_grid = with_project_picker(
            calendar_selection_html(employee_id, date, true, employee_short_id),
            employee_id,
            date,
            "row_0_0",
        );

        // Accepted DELETE_ROW returns an unchanged verified grid still showing
        // `conflict-vacation` -> must stop with partial receipt + outcome unknown,
        // with exactly 1 delete attempt and NO follow-up delete or save.
        let (base_url, handle, recorded) = spawn_test_server(vec![
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[("updatePanel", "calendarGrid", &unchanged_grid)]),
            http_response(
                r#"{"d":[{"__type":"Hilan.HilanNet.Common.ViewModels.Common.HIdNamePair","Id":"1001","Name":"1001 - alpha","AdditionalParameters":null}]}"#,
                "application/json",
            ),
            async_delta_response(&[("updatePanel", "calendarGrid", &unchanged_grid)]),
        ]);

        let client = build_test_client(base_url, true);
        let mut provider = HilanProvider::from_client(client);
        let err = provider
            .submit_day(
                &AttendanceChange {
                    date,
                    attendance_type_code: Some("120".to_string()),
                    use_default_attendance_type: false,
                    entry_time: Some("09:00".to_string()),
                    exit_time: Some("18:00".to_string()),
                    comment: None,
                    project: Some("1001".to_string()),
                    project_exact_id: false,
                    clear_entry: false,
                    clear_exit: false,
                    clear_comment: false,
                },
                WriteMode::Execute,
            )
            .await
            .expect_err("unchanged grid after accepted delete must stop with uncertain outcome");

        assert_eq!(err.code, "attendance_submit_outcome_unknown");
        assert!(
            err.message.contains("0 confirmed deletes"),
            "unconfirmed delete must not be counted as committed: {}",
            err.message
        );
        assert!(err.message.contains("conflict-vacation"));

        let requests = recorded.lock().unwrap();
        assert_eq!(
            requests.len(),
            4,
            "must execute exactly 1 delete attempt and no follow-up delete or save"
        );

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn submit_day_without_project_stops_when_delete_response_grid_is_unverified() {
        let _env_guard = crate::config::test_env_lock().lock().unwrap();
        let home = test_home_dir("submit-day-legacy-unverified-delete-grid");
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);

        let date = Date::new(2026, 4, 10).unwrap();
        let employee_id = "460627";
        let employee_short_id = 27;

        let initial_grid = calendar_selection_html(employee_id, date, true, employee_short_id);
        // Grid-shaped delete response with corrupted/missing RowData -> parses as
        // empty & unverified; must NOT be counted as confirmed delete or followed by save.
        let unparsable_grid = format!(
            "<table><tr id=\"ctl00_mp_RG_Days_{employee_id}_2026_04_EmployeeReports_row_0_0\"><td>broken</td></tr></table>"
        );

        let (base_url, handle, recorded) = spawn_test_server(vec![
            http_response(&calendar_form_html(employee_id), "text/html; charset=utf-8"),
            async_delta_response(&[("updatePanel", "calendarGrid", &initial_grid)]),
            async_delta_response(&[("updatePanel", "calendarGrid", &unparsable_grid)]),
        ]);

        let client = build_test_client(base_url, true);
        let mut provider = HilanProvider::from_client(client);
        let err = provider
            .submit_day(
                &AttendanceChange {
                    date,
                    attendance_type_code: Some("120".to_string()),
                    use_default_attendance_type: false,
                    entry_time: Some("09:00".to_string()),
                    exit_time: Some("18:00".to_string()),
                    comment: None,
                    project: None,
                    project_exact_id: false,
                    clear_entry: false,
                    clear_exit: false,
                    clear_comment: false,
                },
                WriteMode::Execute,
            )
            .await
            .expect_err(
                "unverified delete grid must fail with outcome unknown even without --project",
            );

        assert_eq!(err.code, "attendance_submit_outcome_unknown");
        assert!(
            err.message.contains("0 confirmed deletes"),
            "unverified delete must not be counted as committed: {}",
            err.message
        );
        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 3, "no follow-up save may be sent");

        drop(requests);
        handle.join().unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    /// Which personal-file download a regression test exercises.
    #[derive(Clone, Copy)]
    enum DownloadKind {
        Payslip,
        Form106,
    }

    /// A dropped connection on a personal-file download must produce an error
    /// chain (Display and Debug) that carries the label but never the user ID
    /// (org ID + username) embedded in the request URL.
    async fn personal_file_transport_error_hides_user_id(download: DownloadKind) {
        let user_id = "432112345"; // org 4321 + username 12345
        let bootstrap = r#"{"PrincipalUser":{"UserId":"432112345","EmployeeId":1,"Name":"Test","IsManager":false},"OrganizationId":"4321"}"#;
        // The mock server answers only the bootstrap ASMX call, then exits and
        // drops its listener, so the PDF GET fails with a connect error whose
        // reqwest Display embeds the full request URL.
        let (base_url, server, _requests) =
            spawn_test_server(vec![http_response(bootstrap, "application/json")]);
        let mut client = build_test_client(base_url, true);
        let err = match download {
            DownloadKind::Payslip => client
                .payslip_pdf_bytes(jiff::civil::date(2026, 5, 1))
                .await
                .expect_err("dropped connection must fail the payslip download"),
            DownloadKind::Form106 => client
                .password_protected_form106_bytes(2026)
                .await
                .expect_err("dropped connection must fail the Form 106 download"),
        };
        server.join().unwrap();

        let display = format!("{err:#}");
        let debug = format!("{err:?}");
        for (form, text) in [("Display", display.as_str()), ("Debug", debug.as_str())] {
            assert!(
                !text.contains(user_id),
                "{form} error chain must not contain the user ID: {text}"
            );
        }
        let label = match download {
            DownloadKind::Payslip => "Payslip 2026-05",
            DownloadKind::Form106 => "Form 106 2026",
        };
        assert!(
            display.contains(label),
            "Display error chain must keep the document label: {display}"
        );
    }

    #[tokio::test]
    async fn payslip_transport_error_does_not_leak_user_id() {
        personal_file_transport_error_hides_user_id(DownloadKind::Payslip).await;
    }

    #[tokio::test]
    async fn form106_transport_error_does_not_leak_user_id() {
        personal_file_transport_error_hides_user_id(DownloadKind::Form106).await;
    }
}
