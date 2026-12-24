use anyhow::{bail, Context, Result};
use clap::{Args, CommandFactory, Parser, Subcommand};
use hr_core::{
    AttendanceProvider, AttendanceType as CoreAttendanceType, DocumentDownload,
    FixTarget as CoreFixTarget, PayslipProvider, ProviderError, ReportProvider, ReportSpec,
    ReportTable, SalaryProvider, TaxFormProvider, WriteMode as CoreWriteMode,
    WritePreview as CoreWritePreview,
};
use jiff::{civil::Date, ZonedDateTime};
use secrecy::ExposeSecret;
use serde::Serialize;
use std::collections::BTreeSet;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

use hr_core::use_cases;
use provider_hilan::{attendance, client, ontology, Config, HilanProvider};

use attendance::is_time_pattern;
use client::{
    HilanClient, LoginOutcome, TwoFactorRequiredError, VerificationChallenge, VerificationMethod,
};

// ---------------------------------------------------------------------------
// Overview command response types
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct OverviewResponse {
    user: UserInfo,
    month: String,
    summary: MonthSummary,
    attendance_types: Vec<CoreAttendanceType>,
    error_days: Vec<ErrorDay>,
    missing_days: Vec<MissingDay>,
    suggested_actions: Vec<SuggestedAction>,
    warnings: Vec<ProviderError>,
}

#[derive(Serialize)]
struct StatusResponse {
    month: String,
    employee_id: String,
    days: Vec<StatusDay>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct StatusDay {
    date: String,
    day_name: String,
    has_error: bool,
    error_message: Option<String>,
    entry_time: Option<String>,
    exit_time: Option<String>,
    attendance_type: Option<String>,
    total_hours: Option<String>,
    source: hr_core::AttendanceSource,
}

#[derive(Serialize)]
struct UserInfo {
    user_id: String,
    employee_id: String,
    name: String,
    is_manager: bool,
}

#[derive(Serialize)]
struct MonthSummary {
    total_work_days: u32,
    reported: u32,
    missing: u32,
    errors: u32,
}

#[derive(Serialize)]
struct ErrorDay {
    date: String,
    day_name: String,
    error_message: String,
    fix_params: Option<ErrorFixParams>,
    fix_params_candidates: Vec<ErrorFixParams>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct ErrorFixParams {
    report_id: String,
    error_type: String,
}

#[derive(Serialize)]
struct ErrorsResponse {
    month: String,
    employee_id: String,
    error_count: usize,
    errors: Vec<ErrorDay>,
    warnings: Vec<ProviderError>,
}

#[derive(Serialize)]
struct TypesResponse {
    subdomain: String,
    types: Vec<CoreAttendanceType>,
}

#[derive(Serialize)]
struct AbsencesResponse {
    symbol_count: usize,
    symbols: Vec<hr_core::AbsenceSymbol>,
}

#[derive(Serialize)]
struct SalaryResponse {
    label: String,
    entries: Vec<SalaryEntryResponse>,
    percent_diff: Option<f64>,
}

#[derive(Serialize)]
struct SalaryEntryResponse {
    month: String,
    amount: u64,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct MissingDay {
    date: String,
    day_name: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct FixableDay {
    date: String,
    report_id: String,
    error_type: String,
}

/// Structured suggested actions as a tagged union, not an untyped `params` bag.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SuggestedAction {
    FixErrors {
        reason: String,
        safety: String,
        month: String,
        count: u32,
        fixable_days: Vec<FixableDay>,
    },
    FillMissing {
        reason: String,
        safety: String,
        command: String,
        month: String,
        count: u32,
        dates: Vec<String>,
    },
}

const SHEET_REPORT_PATH: &str = "/Hilannetv2/Attendance/HoursAnalysis.aspx";
const CORRECTIONS_REPORT_PATH: &str = "/Hilannetv2/Attendance/HoursReportLog.aspx";

#[derive(Debug, Parser)]
#[command(
    name = "shaon",
    version,
        long_version = option_env!("SHAON_LONG_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
    about = "Shaon attendance & payslip CLI"
)]
struct Cli {
    /// Enable verbose debug output
    #[arg(global = true, long, short = 'v')]
    verbose: bool,

    /// Suppress all status messages
    #[arg(global = true, long, short = 'q', conflicts_with = "verbose")]
    quiet: bool,

    /// Output JSON instead of human-readable text
    #[arg(global = true, long)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Args, Debug, Clone)]
struct WriteMode {
    /// Preview the payload without sending it (default behavior)
    #[arg(long)]
    dry_run: bool,

    /// Actually submit the write request to Hilan
    #[arg(long, conflicts_with = "dry_run")]
    execute: bool,
}

impl WriteMode {
    fn should_execute(&self) -> bool {
        self.execute
    }

    fn provider_mode(&self) -> CoreWriteMode {
        if self.execute {
            CoreWriteMode::Execute
        } else {
            CoreWriteMode::DryRun
        }
    }
}

#[derive(Serialize)]
struct WriteOutput<'a> {
    action: &'a str,
    mode: &'a str,
    #[serde(flatten)]
    preview: &'a attendance::SubmitPreview,
}

const PAYSLIP_PASSWORD_WARNING: &str = "Sensitive: prints the current Hilan account password in plaintext to standard output. It does not recover historical passwords used for PDFs encrypted before a password change. Output may be captured by shells, terminals, logs, remote sessions, screenshots, and agent transcripts. Run only on a private interactive terminal you control.";

impl<'a> WriteOutput<'a> {
    fn new(action: &'a str, preview: &'a attendance::SubmitPreview) -> Self {
        Self {
            action,
            mode: if preview.executed {
                "executed"
            } else {
                "dry_run"
            },
            preview,
        }
    }
}

#[derive(Serialize)]
struct ProviderWriteOutput<'a> {
    action: &'a str,
    mode: &'a str,
    executed: bool,
    summary: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    button_name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    button_value: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    employee_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    payload_display: Option<&'a str>,
}

impl<'a> ProviderWriteOutput<'a> {
    fn new(action: &'a str, preview: &'a CoreWritePreview) -> Self {
        Self {
            action,
            mode: if preview.executed {
                "executed"
            } else {
                "dry_run"
            },
            executed: preview.executed,
            summary: &preview.summary,
            url: preview.debug_field("url"),
            button_name: preview.debug_field("button_name"),
            button_value: preview.debug_field("button_value"),
            employee_id: preview.debug_field("employee_id"),
            payload_display: preview.debug_field("payload_display"),
        }
    }
}

#[derive(Serialize)]
struct ReportResponse {
    report: ReportMetadata,
    column_count: usize,
    row_count: usize,
    columns: Vec<ReportColumn>,
    rows: Vec<ReportRow>,
}

#[derive(Serialize)]
struct ReportMetadata {
    kind: String,
    requested: String,
    provider_name: String,
}

#[derive(Serialize)]
struct ReportColumn {
    index: usize,
    name: String,
}

#[derive(Serialize)]
struct ReportRow {
    index: usize,
    cells: Vec<String>,
}

#[derive(Args, Debug, Clone)]
struct AuthArgs {
    /// Prompt for a new password even if stored credentials already exist
    #[arg(long)]
    force_prompt: bool,

    /// Opt in to asking Hilan to remember this browser during 2-step verification
    #[arg(long)]
    save_browser: bool,
}

#[derive(Args, Debug, Clone)]
struct OverviewArgs {
    /// Month in YYYY-MM format (defaults to current month)
    #[arg(long)]
    month: Option<String>,

    /// Include full per-day calendar data in output. In JSON mode this adds a
    /// top-level `days` array with the same shape as `attendance status --json`.
    #[arg(long)]
    detailed: bool,
}

#[derive(Args, Debug, Clone)]
struct AttendanceMonthArgs {
    /// Month in YYYY-MM format (defaults to current month)
    #[arg(long)]
    month: Option<String>,
}

#[derive(Args, Debug, Clone)]
struct AttendanceReportTodayArgs {
    /// Report an entry timestamp for now
    #[arg(long = "in", conflicts_with = "out")]
    r#in: bool,

    /// Report an exit timestamp for now
    #[arg(long, conflicts_with = "in")]
    out: bool,

    /// Attendance type override for `--in`
    #[arg(long = "type")]
    attendance_type: Option<String>,

    /// Project code or name for `--in` (for tenants with project reporting)
    #[arg(long)]
    project: Option<String>,

    #[command(flatten)]
    write_mode: WriteMode,
}

#[derive(Args, Debug, Clone)]
struct AttendanceReportDayArgs {
    /// Day to report (YYYY-MM-DD)
    day: String,

    /// Attendance type override
    #[arg(long = "type")]
    attendance_type: Option<String>,

    /// Fixed hours (e.g. "09:00-18:00")
    #[arg(long)]
    hours: Option<String>,

    /// Project code or name (for tenants with project reporting)
    #[arg(long)]
    project: Option<String>,

    #[command(flatten)]
    write_mode: WriteMode,
}

#[derive(Args, Debug, Clone)]
struct AttendanceReportRangeArgs {
    /// Start date (YYYY-MM-DD)
    #[arg(long)]
    from: String,

    /// End date (YYYY-MM-DD)
    #[arg(long)]
    to: String,

    /// Attendance type override
    #[arg(long = "type")]
    attendance_type: Option<String>,

    /// Fixed hours (e.g. "09:00-18:00")
    #[arg(long)]
    hours: Option<String>,

    /// Project code or name (for tenants with project reporting)
    #[arg(long)]
    project: Option<String>,

    /// Include Friday and Saturday (Israeli weekend) instead of skipping them
    #[arg(long)]
    include_weekends: bool,

    #[command(flatten)]
    write_mode: WriteMode,
}

#[derive(Args, Debug, Clone)]
struct AttendanceResolveArgs {
    /// Day to resolve (YYYY-MM-DD)
    day: String,

    /// Attendance type override
    #[arg(long = "type")]
    attendance_type: Option<String>,

    /// Fixed hours (e.g. "09:00-18:00")
    #[arg(long)]
    hours: Option<String>,

    /// Project code or name (for tenants with project reporting)
    #[arg(long)]
    project: Option<String>,

    #[command(flatten)]
    write_mode: WriteMode,
}

#[derive(Args, Debug, Clone)]
struct AutoFillArgs {
    /// Month to auto-fill (default: current month)
    #[arg(long)]
    month: Option<String>,

    /// Attendance type (required unless --hours is provided)
    #[arg(long, short = 't')]
    r#type: Option<String>,

    /// Hours range (e.g., "09:00-18:00")
    #[arg(long)]
    hours: Option<String>,

    /// Project code or name (for tenants with project reporting)
    #[arg(long)]
    project: Option<String>,

    /// Include weekends (Fri/Sat) -- skipped by default
    #[arg(long)]
    include_weekends: bool,

    /// Safety cap: max days to fill in one run (default: 10)
    #[arg(long, default_value_t = use_cases::DEFAULT_AUTO_FILL_MAX_DAYS)]
    max_days: u32,

    #[command(flatten)]
    write_mode: WriteMode,
}

#[derive(Args, Debug, Clone)]
struct SalaryArgs {
    /// Number of months to show (default: 2)
    #[arg(long, default_value = "2")]
    months: u32,
}

#[derive(Subcommand, Debug, Clone)]
enum AttendanceReportCommand {
    /// Report attendance for today using the current local time
    Today(AttendanceReportTodayArgs),

    /// Report attendance for a single day
    Day(AttendanceReportDayArgs),

    /// Report attendance for a date range
    Range(AttendanceReportRangeArgs),
}

#[derive(Subcommand, Debug, Clone)]
enum AttendanceCommand {
    /// Show attendance status for a month
    Status(AttendanceMonthArgs),

    /// Show attendance errors for a month
    Errors(AttendanceMonthArgs),

    /// Get overview for a month: identity, summary, errors, missing days, suggested actions
    Overview(OverviewArgs),

    /// Report attendance explicitly for today, one day, or a range
    Report {
        #[command(subcommand)]
        command: AttendanceReportCommand,
    },

    /// Automatically fill all missing days in a month (dry-run by default)
    AutoFill(AutoFillArgs),

    /// Resolve a single error day using the provider-discovered fix target
    Resolve(AttendanceResolveArgs),

    /// List available attendance types (from cache or server)
    Types,

    /// Show absences initial data (symbols and display names)
    Absences,
}

#[derive(Subcommand, Debug, Clone)]
enum PayslipCommand {
    /// Download a password-protected payslip PDF
    Download {
        /// Month in YYYY-MM format (defaults to previous month)
        #[arg(long)]
        month: Option<String>,

        /// Output file path
        #[arg(long)]
        output: Option<PathBuf>,
    },

    /// Open a payslip in the system PDF viewer; no file is stored in shaon's cache
    View {
        /// Month in YYYY-MM format (defaults to previous month)
        #[arg(long)]
        month: Option<String>,
    },

    /// Sensitive: prints the current Hilan login password in plaintext to standard output. Requires --force-sensitive-output and should only be used on a private terminal you control.
    Password {
        /// Required acknowledgement for printing the current Hilan password in plaintext
        #[arg(long)]
        force_sensitive_output: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
enum PayrollCommand {
    /// Download, inspect, or unlock payslips
    Payslip {
        #[command(subcommand)]
        command: PayslipCommand,
    },

    /// Download the annual Form 106 tax statement
    Form106 {
        #[command(subcommand)]
        command: Form106Command,
    },

    /// Show salary summary for recent months
    Salary(SalaryArgs),
}

#[derive(Subcommand, Debug, Clone)]
enum Form106Command {
    /// Download a password-protected Form 106 PDF
    Download {
        /// Tax year (defaults to the previous year)
        #[arg(long)]
        year: Option<i32>,

        /// Output file path
        #[arg(long)]
        output: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug, Clone)]
enum ReportsCommand {
    /// Fetch a named Hilan report
    Show {
        /// Report name (e.g. ErrorsReportNEW, MissingReportNEW)
        name: String,
    },

    /// Show the analyzed attendance sheet
    Sheet,

    /// Show the attendance correction log
    Corrections,
}

#[derive(Subcommand, Debug, Clone)]
enum CacheRefreshCommand {
    /// Refresh the attendance-type ontology cache
    AttendanceTypes,
}

#[derive(Subcommand, Debug, Clone)]
enum CacheCommand {
    /// Refresh locally cached admin data
    Refresh {
        #[command(subcommand)]
        command: CacheRefreshCommand,
    },
}

#[derive(Subcommand, Debug, Clone)]
enum Commands {
    /// Authenticate with Hilan and store verified credentials
    Auth(AuthArgs),

    /// Delete this account's credentials from the OS keychain
    Logout,

    /// Attendance reads and writes
    Attendance {
        #[command(subcommand)]
        command: AttendanceCommand,
    },

    /// Payroll reads and payslip workflows
    Payroll {
        #[command(subcommand)]
        command: PayrollCommand,
    },

    /// Attendance-adjacent reports
    Reports {
        #[command(subcommand)]
        command: ReportsCommand,
    },

    /// Hidden admin cache operations
    #[command(hide = true)]
    Cache {
        #[command(subcommand)]
        command: CacheCommand,
    },

    /// Start MCP server (stdio transport)
    Serve,

    /// Generate shell completions
    Completions {
        /// Shell to generate completions for
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
}

pub async fn run() -> Result<()> {
    let cli = Cli::parse();

    // MCP serve mode: bypass normal config/client init — each tool call
    // creates its own client. All logging goes to stderr so stdout stays
    // clean for the JSON-RPC protocol stream.
    if matches!(&cli.command, Commands::Serve) {
        return run_mcp_server().await;
    }

    tracing_subscriber::fmt()
        .with_env_filter(build_log_filter(cli.verbose, cli.quiet))
        .with_writer(std::io::stderr)
        .init();

    // Handle completions before config loading — no credentials needed.
    if let Commands::Completions { shell } = &cli.command {
        let mut cmd = Cli::command();
        clap_complete::generate(*shell, &mut cmd, "shaon", &mut std::io::stdout());
        return Ok(());
    }

    let config = match Config::load() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(1);
        }
    };

    let subdomain = config.subdomain.clone();
    let json = cli.json;

    let result = match cli.command {
        Commands::Auth(args) => run_auth(config, json, args).await,
        Commands::Logout => run_logout(config, json),
        Commands::Attendance { command } => {
            let client = provider_hilan::build_provider(config)?.into_inner();
            run_attendance_command(command, client, &subdomain, json).await
        }
        Commands::Payroll { command } => {
            let client = provider_hilan::build_provider(config)?.into_inner();
            run_payroll_command(command, client, json).await
        }
        Commands::Reports { command } => {
            let client = provider_hilan::build_provider(config)?.into_inner();
            run_reports_command(command, client, json).await
        }
        Commands::Cache { command } => {
            let client = provider_hilan::build_provider(config)?.into_inner();
            run_cache_command(command, client, &subdomain, json).await
        }
        Commands::Serve => unreachable!("handled above"),
        Commands::Completions { .. } => unreachable!("handled above"),
    };

    if let Err(err) = result {
        if json {
            if let Some(envelope) = json_error(&err) {
                let _ = print_json(&envelope);
                std::process::exit(1);
            }
        }
        return Err(err);
    }

    Ok(())
}

/// The JSON envelope for a typed failure; `None` for a plain error, such as a bad argument.
fn json_error(err: &anyhow::Error) -> Option<serde_json::Value> {
    let provider_error = err.chain().find_map(|cause| {
        cause.downcast_ref::<ProviderError>().cloned().or_else(|| {
            cause
                .downcast_ref::<RenderedProviderError>()
                .map(|rendered| rendered.provider_error.clone())
        })
    });
    let error = provider_error.or_else(|| {
        err.chain()
            .find_map(|cause| cause.downcast_ref::<TwoFactorRequiredError>())
            .map(|two_factor| {
                HilanProvider::map_error(
                    "two_factor_required",
                    anyhow::Error::new(two_factor.clone()),
                )
            })
    })?;
    Some(serde_json::json!({ "error": error }))
}

fn build_log_filter(verbose: bool, quiet: bool) -> tracing_subscriber::EnvFilter {
    if quiet && !verbose {
        return tracing_subscriber::EnvFilter::new("error");
    }
    let base = if verbose { "debug" } else { "info" };
    tracing_subscriber::EnvFilter::new(format!(
        "{base},cookie_store=warn,reqwest_cookie_store=warn,hyper=warn,hyper_util=warn,h2=warn"
    ))
}

fn run_logout(config: Config, json: bool) -> Result<()> {
    let deleted = config.delete_stored_credentials()?;
    if json {
        print_json(&serde_json::json!({"status": "ok", "deleted": deleted}))?;
    } else if deleted {
        println!("Deleted stored credentials for the configured account.");
    } else {
        println!("No stored credentials found for the configured account.");
    }
    Ok(())
}

async fn run_auth(config: Config, json: bool, args: AuthArgs) -> Result<()> {
    let save_browser = args.save_browser;

    if args.force_prompt {
        prompt_and_store_credentials(config, json, save_browser).await?;
    } else {
        match config.get_password() {
            Ok(secret) => {
                eprintln!("Password already available. Testing login...");
                let mut client = provider_hilan::build_provider(config.clone())?.into_inner();
                match client
                    .begin_login_with_password(secret.expose_secret())
                    .await
                {
                    Ok(LoginOutcome::Authenticated) => {}
                    Ok(LoginOutcome::VerificationRequired(challenge)) => {
                        complete_interactive_verification(
                            &mut client,
                            secret.expose_secret(),
                            challenge,
                            save_browser,
                            json,
                        )
                        .await?;
                    }
                    Err(err) if should_prompt_for_fresh_password(&err) => {
                        eprintln!(
                            "Stored credentials failed verification. Prompting for a new password..."
                        );
                        prompt_and_store_credentials(config, json, save_browser).await?;
                    }
                    Err(err) => return Err(err),
                }
            }
            Err(_) => {
                prompt_and_store_credentials(config, json, save_browser).await?;
            }
        }
    }

    if json {
        print_json(&serde_json::json!({"status": "ok"}))?;
    }
    Ok(())
}

fn should_prompt_for_fresh_password(err: &anyhow::Error) -> bool {
    let message = err.to_string().to_lowercase();
    message.contains("login failed") || message.contains("password change required")
}

async fn prompt_and_store_credentials(
    config: Config,
    json: bool,
    save_browser: bool,
) -> Result<Config> {
    if json || !std::io::stdin().is_terminal() {
        bail!(
            "Credentials are required. Run `shaon auth` in an interactive terminal to authenticate."
        );
    }
    let password = rpassword::prompt_password("Enter your Hilan password (input is hidden): ")
        .context("read password from terminal")?;
    let pending = config.prepare_stored_credentials(password);
    let mut client = provider_hilan::build_provider(config.clone())?.into_inner();
    match client.begin_login_with_password(pending.password()).await? {
        LoginOutcome::Authenticated => {}
        LoginOutcome::VerificationRequired(challenge) => {
            complete_interactive_verification(
                &mut client,
                pending.password(),
                challenge,
                save_browser,
                json,
            )
            .await?;
        }
    }
    let committed = pending.commit()?;
    // Persist cookies after committing credentials so the newly generated
    // local master key is available in the keychain to encrypt both session
    // cookies and any trusted-browser cookie set during 2-step verification.
    client.save_cookies();
    Ok(committed)
}

const MAX_VERIFICATION_ATTEMPTS: usize = 5;
const MAX_SMS_RESENDS: usize = 3;
const SMS_RESEND_COOLDOWN: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
enum ResendBlocked {
    LimitReached { max: usize },
    Cooldown { remaining: Duration },
}

#[derive(Debug, Clone)]
struct ResendLimiter {
    max_resends: usize,
    cooldown: Duration,
    used: usize,
    last_attempt: Option<Instant>,
}

impl ResendLimiter {
    fn new(max_resends: usize, cooldown: Duration) -> Self {
        Self {
            max_resends,
            cooldown,
            used: 0,
            last_attempt: None,
        }
    }

    fn check(&self, now: Instant) -> std::result::Result<(), ResendBlocked> {
        if self.used >= self.max_resends {
            return Err(ResendBlocked::LimitReached {
                max: self.max_resends,
            });
        }
        if let Some(last) = self.last_attempt {
            let elapsed = now.saturating_duration_since(last);
            if elapsed < self.cooldown {
                return Err(ResendBlocked::Cooldown {
                    remaining: self.cooldown - elapsed,
                });
            }
        }
        Ok(())
    }

    fn record_attempt(&mut self, now: Instant) {
        self.used = self.used.saturating_add(1);
        self.last_attempt = Some(now);
    }

    fn remaining_resends(&self) -> usize {
        self.max_resends.saturating_sub(self.used)
    }
}

fn parse_yes_no_default_no(input: &str) -> bool {
    matches!(input.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn prompt_save_browser() -> Result<bool> {
    eprint!("Remember this browser for future logins? [y/N]: ");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    let bytes = std::io::stdin()
        .read_line(&mut answer)
        .context("read browser trust preference from terminal")?;
    if bytes == 0 {
        bail!("Verification cancelled.");
    }
    Ok(parse_yes_no_default_no(&answer))
}

async fn complete_interactive_verification(
    client: &mut HilanClient,
    password: &str,
    mut challenge: VerificationChallenge,
    save_browser_flag: bool,
    json: bool,
) -> Result<()> {
    if json || !std::io::stdin().is_terminal() {
        return Err(TwoFactorRequiredError { challenge }.into());
    }

    print_verification_banner(&challenge, save_browser_flag);

    let mut save_browser_decision = if save_browser_flag { Some(true) } else { None };
    let mut attempts = 0usize;
    let mut resend_limiter = ResendLimiter::new(MAX_SMS_RESENDS, SMS_RESEND_COOLDOWN);

    loop {
        if challenge.is_save_browser_offered() && save_browser_decision.is_none() {
            save_browser_decision = Some(prompt_save_browser()?);
        }

        let prompt = match challenge.method {
            VerificationMethod::Sms => {
                "Enter SMS verification code (input is hidden; type 'resend' for a new SMS): "
            }
            VerificationMethod::Authenticator => {
                "Enter authenticator verification code (input is hidden): "
            }
            VerificationMethod::None | VerificationMethod::Unknown(_) => {
                "Enter verification code (input is hidden): "
            }
        };

        let raw_input = match rpassword::prompt_password(prompt) {
            Ok(value) => Zeroizing::new(value),
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                bail!("Verification cancelled.");
            }
            Err(err) => return Err(err).context("read verification code from terminal"),
        };

        let code = raw_input.trim();
        if code.is_empty() {
            eprintln!("Please enter the verification code.");
            continue;
        }

        if challenge.method == VerificationMethod::Sms && code.eq_ignore_ascii_case("resend") {
            drop(raw_input);
            match resend_limiter.check(Instant::now()) {
                Ok(()) => {
                    let result = client.resend_verification_sms().await;
                    resend_limiter.record_attempt(Instant::now());
                    match result {
                        Ok(()) => eprintln!(
                            "Requested a new verification SMS ({} resend(s) remaining).",
                            resend_limiter.remaining_resends()
                        ),
                        Err(err) => eprintln!(
                            "Could not resend SMS ({err}). You can still enter your existing code."
                        ),
                    }
                }
                Err(ResendBlocked::LimitReached { max }) => {
                    eprintln!(
                        "Maximum SMS resends ({max}) reached. Enter your existing code or re-run `shaon auth`."
                    );
                }
                Err(ResendBlocked::Cooldown { remaining }) => {
                    let secs = remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0);
                    eprintln!("Please wait {secs}s before requesting another SMS.");
                }
            }
            continue;
        }

        attempts += 1;
        let should_save =
            challenge.is_save_browser_offered() && save_browser_decision.unwrap_or(false);
        let outcome = client
            .complete_verification_with_password(password, code, challenge.method, should_save)
            .await;
        drop(raw_input);

        match outcome? {
            LoginOutcome::Authenticated => {
                eprintln!("Verification succeeded.");
                return Ok(());
            }
            LoginOutcome::VerificationRequired(next) => {
                eprintln!("{}", verification_retry_message(next.code));
                challenge = merge_verification_challenge(&challenge, next);
                if attempts >= MAX_VERIFICATION_ATTEMPTS {
                    bail!("Too many verification attempts. Re-run `shaon auth` to try again.");
                }
            }
        }
    }
}

fn verification_retry_message(code: Option<i32>) -> &'static str {
    match code {
        Some(20) => "Verification code is required.",
        Some(22) => "Invalid verification code.",
        Some(23) => "Verification code expired.",
        _ => "Verification code was not accepted.",
    }
}

fn print_verification_banner(challenge: &VerificationChallenge, save_browser_flag: bool) {
    match (challenge.method, &challenge.cell_phone) {
        (VerificationMethod::Sms, Some(phone)) => {
            eprintln!("Two-step verification required. A code was sent via SMS to {phone}.");
        }
        (VerificationMethod::Sms, None) => {
            eprintln!("Two-step verification required. A code was sent via SMS.");
        }
        (VerificationMethod::Authenticator, _) => {
            eprintln!(
                "Two-step verification required. Enter the code from your authenticator app."
            );
        }
        _ => {
            eprintln!("Two-step verification required.");
        }
    }

    if save_browser_flag && challenge.is_save_browser_offered() {
        eprintln!("This browser will be remembered for future logins (--save-browser).");
    }
}

fn merge_verification_challenge(
    previous: &VerificationChallenge,
    next: VerificationChallenge,
) -> VerificationChallenge {
    VerificationChallenge {
        method: if next.method == VerificationMethod::None {
            previous.method
        } else {
            next.method
        },
        code: next.code,
        cell_phone: next.cell_phone.or_else(|| previous.cell_phone.clone()),
        save_browser_offered: next.save_browser_offered.or(previous.save_browser_offered),
    }
}

async fn run_attendance_command(
    command: AttendanceCommand,
    client: HilanClient,
    subdomain: &str,
    json: bool,
) -> Result<()> {
    match command {
        AttendanceCommand::Status(args) => {
            let month = parse_month_or_current(args.month.as_deref())?;
            let mut provider = HilanProvider::from_client(client);
            let cal = provider
                .status_calendar(month)
                .await
                .map_err(provider_error)?;
            if json {
                print_json(&build_status_response(&cal))?;
            } else {
                use_cases::print_calendar(&cal);
            }
        }
        AttendanceCommand::Errors(args) => {
            let month = parse_month_or_current(args.month.as_deref())?;
            let mut provider = HilanProvider::from_client(client);
            let overview =
                use_cases::build_overview(&mut provider, month, ZonedDateTime::now().date())
                    .await
                    .map_err(provider_error)?;
            if json {
                print_json(&build_errors_response(&overview))?;
            } else {
                use_cases::print_error_days(&overview.calendar);
                print_warnings(&overview.warnings);
            }
        }
        AttendanceCommand::Overview(args) => {
            let mut provider = HilanProvider::from_client(client);
            run_overview(&mut provider, args.month.as_deref(), args.detailed, json).await?;
        }
        AttendanceCommand::Report { command } => {
            run_attendance_report_command(command, client, subdomain, json).await?;
        }
        AttendanceCommand::AutoFill(args) => {
            let month_date = parse_month_or_current(args.month.as_deref())?;
            let hours_range = args.hours.as_deref().map(parse_hours_range).transpose()?;
            let mut provider = HilanProvider::from_client(client);

            if args.r#type.is_none() && hours_range.is_none() {
                let mut msg = String::from("attendance auto-fill requires --type or --hours.\n");
                match use_cases::describe_attendance_types(&mut provider).await {
                    Ok(help) => msg.push_str(&help),
                    Err(_) => {
                        msg.push_str(
                            "Use `shaon attendance types` to inspect available types, or pass --type <code>.",
                        );
                    }
                }
                bail!("{msg}");
            }

            let resolved_type =
                use_cases::resolve_attendance_type(&mut provider, args.r#type.as_deref())
                    .await
                    .map_err(provider_error)?;
            let cal = provider
                .month_calendar(month_date)
                .await
                .map_err(provider_error)?;
            let result = use_cases::auto_fill(
                &mut provider,
                &cal,
                use_cases::AutoFillOptions {
                    type_code: resolved_type.as_ref().map(|resolved| resolved.code.clone()),
                    type_display: resolved_type
                        .map(|resolved| resolved.display)
                        .unwrap_or_default(),
                    hours: hours_range,
                    project: args.project.clone(),
                    include_weekends: args.include_weekends,
                    mode: args.write_mode.provider_mode(),
                    max_days: args.max_days,
                    today: ZonedDateTime::now().date(),
                },
            )
            .await
            .map_err(provider_error)?;

            if json {
                print_json(&result)?;
            } else {
                use_cases::print_auto_fill(&result);
            }
        }
        AttendanceCommand::Resolve(args) => {
            let date = parse_date(&args.day)?;
            let hours_range = args.hours.as_deref().map(parse_hours_range).transpose()?;
            let mut provider = HilanProvider::from_client(client);
            let type_code =
                use_cases::resolve_attendance_type(&mut provider, args.attendance_type.as_deref())
                    .await
                    .map_err(provider_error)?
                    .map(|resolved| resolved.code);
            let month = date.first_of_month();
            let fix_targets = provider.fix_targets(month).await.map_err(provider_error)?;
            let target = find_fix_target_for_date(&fix_targets, date)?;
            let preview = use_cases::fix_day(
                &mut provider,
                &target,
                type_code,
                hours_range,
                args.project.clone(),
                args.write_mode.provider_mode(),
            )
            .await
            .map_err(provider_error)?;
            if json {
                print_json(&ProviderWriteOutput::new("resolve", &preview))?;
            } else {
                print_provider_preview("resolve", &preview);
            }
        }
        AttendanceCommand::Types => {
            let mut provider = HilanProvider::from_client(client);
            let types = provider.attendance_types().await.map_err(provider_error)?;
            if json {
                print_json(&build_types_response(subdomain, &types))?;
            } else {
                use_cases::print_attendance_types(&types);
            }
        }
        AttendanceCommand::Absences => {
            let mut provider = HilanProvider::from_client(client);
            let symbols = use_cases::load_absence_symbols(&mut provider)
                .await
                .map_err(provider_error)?;
            if json {
                print_json(&build_absences_response(&symbols))?;
            } else {
                use_cases::print_absence_symbols(&symbols);
            }
        }
    }

    Ok(())
}

async fn run_attendance_report_command(
    command: AttendanceReportCommand,
    mut client: HilanClient,
    subdomain: &str,
    json: bool,
) -> Result<()> {
    match command {
        AttendanceReportCommand::Today(args) => {
            if !args.r#in && !args.out {
                bail!("attendance report today requires one of --in or --out");
            }
            if args.out && args.attendance_type.is_some() {
                bail!("--type is only supported with `shaon attendance report today --in`");
            }
            if args.out && args.project.is_some() {
                bail!("--project is only supported with `shaon attendance report today --in`");
            }

            let execute = args.write_mode.should_execute();
            if args.r#in {
                if args.attendance_type.is_some() {
                    client.ensure_authenticated().await?;
                }
                let type_code = resolve_attendance_type_code(
                    &mut client,
                    subdomain,
                    args.attendance_type.as_deref(),
                )
                .await?;
                let submit = attendance::AttendanceSubmit {
                    date: ZonedDateTime::now().date(),
                    attendance_type_code: type_code,
                    entry_time: Some(current_local_time_hhmm()),
                    exit_time: None,
                    comment: None,
                    project: args.project.clone(),
                    project_exact_id: false,
                    clear_entry: false,
                    clear_exit: false,
                    clear_comment: false,
                    default_work_day: args.attendance_type.is_none(),
                };
                let preview = attendance::submit_day(&mut client, &submit, execute).await?;
                if json {
                    print_json(&WriteOutput::new("report-today-in", &preview))?;
                } else {
                    print_submit_preview("report-today-in", &preview);
                }
            } else {
                let submit = attendance::AttendanceSubmit {
                    date: ZonedDateTime::now().date(),
                    attendance_type_code: None,
                    entry_time: None,
                    exit_time: Some(current_local_time_hhmm()),
                    comment: None,
                    project: None,
                    project_exact_id: false,
                    clear_entry: false,
                    clear_exit: false,
                    clear_comment: false,
                    default_work_day: false,
                };
                let preview = attendance::submit_day(&mut client, &submit, execute).await?;
                if json {
                    print_json(&WriteOutput::new("report-today-out", &preview))?;
                } else {
                    print_submit_preview("report-today-out", &preview);
                }
            }
        }
        AttendanceReportCommand::Day(args) => {
            let date = parse_date(&args.day)?;
            let hours_range = args.hours.as_deref().map(parse_hours_range).transpose()?;
            let mut provider = HilanProvider::from_client(client);
            let type_code =
                use_cases::resolve_attendance_type(&mut provider, args.attendance_type.as_deref())
                    .await
                    .map_err(provider_error)?
                    .map(|resolved| resolved.code);
            let change = build_day_change(date, type_code, hours_range, args.project.clone())?;
            let preview = provider
                .submit_day(&change, args.write_mode.provider_mode())
                .await
                .map_err(provider_error)?;
            if json {
                print_json(&ProviderWriteOutput::new("report-day", &preview))?;
            } else {
                print_provider_preview("report-day", &preview);
            }
        }
        AttendanceReportCommand::Range(args) => {
            let from_date = parse_date(&args.from)?;
            let to_date = parse_date(&args.to)?;
            if from_date > to_date {
                bail!("--from must be before or equal to --to");
            }
            let hours_range = args.hours.as_deref().map(parse_hours_range).transpose()?;
            let mut provider = HilanProvider::from_client(client);
            let type_code =
                use_cases::resolve_attendance_type(&mut provider, args.attendance_type.as_deref())
                    .await
                    .map_err(provider_error)?
                    .map(|resolved| resolved.code);
            let previews = use_cases::fill_range(
                &mut provider,
                from_date,
                to_date,
                use_cases::FillRangeOptions {
                    attendance_type_code: type_code,
                    hours: hours_range,
                    project: args.project.clone(),
                    include_weekends: args.include_weekends,
                    mode: args.write_mode.provider_mode(),
                },
            )
            .await
            .map_err(provider_error)?;

            if json {
                let outputs: Vec<ProviderWriteOutput<'_>> = previews
                    .iter()
                    .map(|preview| ProviderWriteOutput::new("report-range", preview))
                    .collect();
                print_json(&outputs)?;
            } else {
                for preview in &previews {
                    print_provider_preview("report-range", preview);
                }
            }
        }
    }

    Ok(())
}

async fn run_payroll_command(
    command: PayrollCommand,
    client: HilanClient,
    json: bool,
) -> Result<()> {
    match command {
        PayrollCommand::Payslip { command } => run_payslip_command(command, client, json).await?,
        PayrollCommand::Form106 {
            command: Form106Command::Download { year, output },
        } => {
            let year = year.unwrap_or_else(|| i32::from(ZonedDateTime::now().year()) - 1);
            let mut provider = HilanProvider::from_client(client);
            let download = provider
                .download_form106(year, output.as_deref())
                .await
                .map_err(provider_error)?;
            if json {
                print_json(&download)?;
            } else {
                println!(
                    "Saved password-protected Form 106 for {} to {} ({} bytes)",
                    download.year,
                    download.path.display(),
                    download.size_bytes
                );
            }
        }
        PayrollCommand::Salary(args) => {
            let mut provider = HilanProvider::from_client(client);
            let summary = provider
                .salary_summary(args.months)
                .await
                .map_err(provider_error)?;
            if json {
                print_json(&build_salary_response(&summary))?;
            } else {
                if !summary.label.is_empty() {
                    println!("Salary row: {}", summary.label);
                }
                for entry in &summary.entries {
                    println!(
                        "{}: {}",
                        entry.month.strftime("%Y-%m"),
                        format_number(entry.amount)
                    );
                }
                if let Some(percent_diff) = summary.percent_diff {
                    println!("Change over latest month: {:+.2}%", percent_diff);
                }
            }
        }
    }

    Ok(())
}

async fn run_payslip_command(
    command: PayslipCommand,
    mut client: HilanClient,
    json: bool,
) -> Result<()> {
    match command {
        PayslipCommand::Download { month, output } => {
            let month = parse_month_or_previous(month.as_deref())?;
            let mut provider = HilanProvider::from_client(client);
            let download = provider
                .download_payslip(month, output.as_deref())
                .await
                .map_err(provider_error)?;
            print_payslip_download(download, json)?;
        }
        PayslipCommand::View { month } => {
            let month = parse_month_or_previous(month.as_deref())?;
            let bytes = client.viewable_payslip_pdf_bytes(month).await?;
            open_pdf_in_system_viewer(&bytes)?;
            if json {
                print_json(&serde_json::json!({
                    "status": "ok",
                    "month": month.strftime("%Y-%m").to_string(),
                    "viewer": viewer_name(),
                }))?;
            } else {
                println!(
                    "Opened payslip for {} in {}.",
                    month.strftime("%Y-%m"),
                    viewer_name()
                );
            }
        }
        PayslipCommand::Password {
            force_sensitive_output,
        } => {
            if !force_sensitive_output {
                bail!(
                    "Sensitive command. Re-run `shaon payroll payslip password --force-sensitive-output` only on a private interactive terminal you control."
                );
            }
            let password = client.config().get_password()?;
            eprintln!("{PAYSLIP_PASSWORD_WARNING}");
            if json {
                print_json(&serde_json::json!({
                    "password": password.expose_secret(),
                }))?;
            } else {
                println!("{}", password.expose_secret());
            }
        }
    }

    Ok(())
}

async fn run_reports_command(
    command: ReportsCommand,
    client: HilanClient,
    json: bool,
) -> Result<()> {
    let (kind, requested, spec) = match command {
        ReportsCommand::Show { name } => ("named", name.clone(), ReportSpec::Named(name)),
        ReportsCommand::Sheet => (
            "sheet",
            "sheet".to_string(),
            ReportSpec::Path(SHEET_REPORT_PATH.to_string()),
        ),
        ReportsCommand::Corrections => (
            "corrections",
            "corrections".to_string(),
            ReportSpec::Path(CORRECTIONS_REPORT_PATH.to_string()),
        ),
    };

    let mut provider = HilanProvider::from_client(client);
    let table = provider.report(spec).await.map_err(provider_error)?;
    if json {
        print_json(&build_report_response(kind, &requested, &table))?;
    } else {
        use_cases::print_report_table(&table);
    }

    Ok(())
}

async fn run_cache_command(
    command: CacheCommand,
    mut client: HilanClient,
    subdomain: &str,
    json: bool,
) -> Result<()> {
    match command {
        CacheCommand::Refresh {
            command: CacheRefreshCommand::AttendanceTypes,
        } => {
            client.ensure_authenticated().await?;
            let ont = ontology::sync_from_calendar(&mut client, subdomain).await?;
            if json {
                print_json(&ont)?;
            } else {
                ont.print_table();
            }
        }
    }

    Ok(())
}

fn build_day_change(
    date: Date,
    attendance_type_code: Option<String>,
    hours: Option<(String, String)>,
    project: Option<String>,
) -> Result<hr_core::AttendanceChange> {
    let (entry_time, exit_time) = match hours {
        Some((entry, exit)) => (Some(entry), Some(exit)),
        None => (None, None),
    };
    let use_default_attendance_type = attendance_type_code.is_none() && entry_time.is_some();

    if attendance_type_code.is_none() && entry_time.is_none() {
        bail!("attendance report day requires --type or --hours");
    }

    Ok(hr_core::AttendanceChange {
        date,
        attendance_type_code,
        use_default_attendance_type,
        entry_time,
        exit_time,
        comment: None,
        project,
        project_exact_id: false,
        clear_entry: false,
        clear_exit: false,
        clear_comment: false,
    })
}

fn find_fix_target_for_date(fix_targets: &[CoreFixTarget], date: Date) -> Result<CoreFixTarget> {
    let mut matches = fix_targets
        .iter()
        .filter(|target| target.date == date)
        .cloned();

    match (matches.next(), matches.next()) {
        (Some(target), None) => Ok(target),
        (Some(_), Some(_)) => bail!(
            "Found multiple fix targets for {}. Inspect `shaon attendance errors --month {}` and retry.",
            date.strftime("%Y-%m-%d"),
            date.strftime("%Y-%m")
        ),
        _ => bail!(
            "No fix target found for {}. Run `shaon attendance errors --month {}` first and confirm the day is still fixable.",
            date.strftime("%Y-%m-%d"),
            date.strftime("%Y-%m")
        ),
    }
}

fn build_errors_response(overview: &use_cases::OverviewData) -> ErrorsResponse {
    ErrorsResponse {
        month: overview.month.strftime("%Y-%m").to_string(),
        employee_id: overview.calendar.employee_id.clone(),
        error_count: overview.error_days.len(),
        errors: overview
            .error_days
            .iter()
            .map(error_day_from_overview)
            .collect(),
        warnings: overview.warnings.clone(),
    }
}

fn build_status_response(calendar: &hr_core::MonthCalendar) -> StatusResponse {
    StatusResponse {
        month: calendar.month.strftime("%Y-%m").to_string(),
        employee_id: calendar.employee_id.clone(),
        days: calendar
            .days
            .iter()
            .map(status_day_from_calendar_day)
            .collect(),
    }
}

fn build_types_response(subdomain: &str, types: &[CoreAttendanceType]) -> TypesResponse {
    TypesResponse {
        subdomain: subdomain.to_string(),
        types: types.to_vec(),
    }
}

fn build_absences_response(symbols: &[hr_core::AbsenceSymbol]) -> AbsencesResponse {
    AbsencesResponse {
        symbol_count: symbols.len(),
        symbols: symbols.to_vec(),
    }
}

fn build_salary_response(summary: &hr_core::SalarySummary) -> SalaryResponse {
    SalaryResponse {
        label: summary.label.clone(),
        entries: summary
            .entries
            .iter()
            .map(|entry| SalaryEntryResponse {
                month: entry.month.strftime("%Y-%m").to_string(),
                amount: entry.amount,
            })
            .collect(),
        percent_diff: summary.percent_diff,
    }
}

fn build_overview_response(overview: &use_cases::OverviewData) -> OverviewResponse {
    let missing_dates: BTreeSet<Date> = overview.missing_days.iter().copied().collect();

    let missing_days = overview
        .calendar
        .days
        .iter()
        .filter(|day| missing_dates.contains(&day.date))
        .map(missing_day_from_calendar_day)
        .collect();

    let suggested_actions = overview
        .suggested_actions
        .iter()
        .map(suggested_action_from_plan)
        .collect();

    OverviewResponse {
        user: UserInfo {
            user_id: overview.identity.user_id.clone(),
            employee_id: overview.identity.employee_id.clone(),
            name: overview.identity.display_name.clone(),
            is_manager: overview.identity.is_manager,
        },
        month: overview.month.strftime("%Y-%m").to_string(),
        summary: MonthSummary {
            total_work_days: overview.summary.total_work_days,
            reported: overview.summary.reported,
            missing: overview.summary.missing,
            errors: overview.summary.errors,
        },
        attendance_types: overview.attendance_types.clone(),
        error_days: overview
            .error_days
            .iter()
            .map(error_day_from_overview)
            .collect(),
        missing_days,
        suggested_actions,
        warnings: overview.warnings.clone(),
    }
}

fn status_day_from_calendar_day(day: &hr_core::CalendarDay) -> StatusDay {
    StatusDay {
        date: day.date.strftime("%Y-%m-%d").to_string(),
        day_name: day.day_name.clone(),
        has_error: day.has_error,
        error_message: day.error_message.clone(),
        entry_time: day.entry_time.clone(),
        exit_time: day.exit_time.clone(),
        attendance_type: day.attendance_type.clone(),
        total_hours: day.total_hours.clone(),
        source: day.source,
    }
}

fn missing_day_from_calendar_day(day: &hr_core::CalendarDay) -> MissingDay {
    MissingDay {
        date: day.date.strftime("%Y-%m-%d").to_string(),
        day_name: day.day_name.clone(),
    }
}

fn error_day_from_overview(entry: &use_cases::OverviewErrorDay) -> ErrorDay {
    let fix_params_candidates = error_fix_params_candidates(&entry.fix_targets);
    let fix_params = match fix_params_candidates.as_slice() {
        [candidate] => Some(candidate.clone()),
        _ => None,
    };

    ErrorDay {
        date: entry.day.date.strftime("%Y-%m-%d").to_string(),
        day_name: entry.day.day_name.clone(),
        error_message: entry
            .day
            .error_message
            .clone()
            .unwrap_or_else(|| "missing report".to_string()),
        fix_params,
        fix_params_candidates,
    }
}

fn suggested_action_from_plan(action: &use_cases::SuggestedActionPlan) -> SuggestedAction {
    match action {
        use_cases::SuggestedActionPlan::FixErrors {
            month,
            count,
            fixable_targets,
        } => SuggestedAction::FixErrors {
            reason: format!("{count} day(s) have attendance errors"),
            safety: "dry_run_default".to_string(),
            month: month.strftime("%Y-%m").to_string(),
            count: *count,
            fixable_days: fixable_targets
                .iter()
                .filter_map(|target| {
                    error_fix_params_from_target(target).map(|params| FixableDay {
                        date: target.date.strftime("%Y-%m-%d").to_string(),
                        report_id: params.report_id,
                        error_type: params.error_type,
                    })
                })
                .collect(),
        },
        use_cases::SuggestedActionPlan::FillMissing {
            month,
            dates,
            max_days,
        } => {
            let month = month.strftime("%Y-%m").to_string();
            let mut command = format!(
                "shaon attendance auto-fill --month {month} --type <type> --hours <HH:MM-HH:MM>"
            );
            if let Some(max_days) = max_days {
                command.push_str(&format!(" --max-days {max_days}"));
            }
            SuggestedAction::FillMissing {
                reason: format!("{} work day(s) have no attendance report", dates.len()),
                safety: "dry_run_default".to_string(),
                command,
                month,
                count: dates.len() as u32,
                dates: dates
                    .iter()
                    .map(|date| date.strftime("%Y-%m-%d").to_string())
                    .collect(),
            }
        }
    }
}

fn build_report_response(kind: &str, requested: &str, table: &ReportTable) -> ReportResponse {
    ReportResponse {
        report: ReportMetadata {
            kind: kind.to_string(),
            requested: requested.to_string(),
            provider_name: table.name.clone(),
        },
        column_count: table.headers.len(),
        row_count: table.rows.len(),
        columns: table
            .headers
            .iter()
            .enumerate()
            .map(|(index, name)| ReportColumn {
                index,
                name: name.clone(),
            })
            .collect(),
        rows: table
            .rows
            .iter()
            .enumerate()
            .map(|(index, cells)| ReportRow {
                index,
                cells: cells.clone(),
            })
            .collect(),
    }
}

fn print_payslip_download(download: DocumentDownload, json: bool) -> Result<()> {
    if json {
        print_json(&download)?;
    } else {
        println!(
            "Saved password-protected payslip for {} to {} ({} bytes)",
            download.month.strftime("%Y-%m"),
            download.path.display(),
            download.size_bytes
        );
    }

    Ok(())
}

async fn run_mcp_server() -> Result<()> {
    shaon_mcp::serve_stdio().await
}

#[cfg(target_os = "macos")]
fn open_pdf_in_system_viewer(bytes: &[u8]) -> Result<()> {
    let mut child = Command::new("/usr/bin/open")
        .args(["-f", "-a", "Preview"])
        .stdin(Stdio::piped())
        .spawn()
        .context("launch Preview for payslip view")?;

    let mut stdin = child.stdin.take().context("open Preview stdin")?;
    stdin
        .write_all(bytes)
        .context("stream payslip PDF to Preview")?;
    drop(stdin);

    let status = child.wait().context("wait for Preview launcher")?;
    if !status.success() {
        bail!("Preview launcher exited with status {status}");
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn open_pdf_in_system_viewer(_bytes: &[u8]) -> Result<()> {
    bail!("`shaon payroll payslip view` is currently supported only on macOS");
}

#[cfg(target_os = "macos")]
fn viewer_name() -> &'static str {
    "Preview"
}

#[cfg(not(target_os = "macos"))]
fn viewer_name() -> &'static str {
    "the system PDF viewer"
}

fn parse_month_or_previous(month: Option<&str>) -> Result<Date> {
    match month {
        Some(value) => parse_month(value),
        None => Ok(client::previous_month_start(ZonedDateTime::now().date())?),
    }
}

fn parse_month_or_current(month: Option<&str>) -> Result<Date> {
    match month {
        Some(value) => parse_month(value),
        None => Ok(current_month_start()),
    }
}

fn parse_month(value: &str) -> Result<Date> {
    parse_date(&format!("{value}-01"))
}

fn parse_date(value: &str) -> Result<Date> {
    Ok(Date::strptime("%Y-%m-%d", value)?)
}

fn parse_hours_range(value: &str) -> Result<(String, String)> {
    let (entry, exit) = value
        .split_once('-')
        .ok_or_else(|| anyhow::anyhow!("hours must be in HH:MM-HH:MM format"))?;

    if !is_time_pattern(entry) || !is_time_pattern(exit) {
        bail!("hours must be in HH:MM-HH:MM format");
    }

    Ok((entry.to_string(), exit.to_string()))
}

async fn resolve_attendance_type_code(
    client: &mut HilanClient,
    subdomain: &str,
    requested: Option<&str>,
) -> Result<Option<String>> {
    let Some(requested) = requested else {
        return Ok(None);
    };

    let ontology = ontology::OrgOntology::load_or_sync(client, subdomain).await?;
    Ok(Some(ontology.validate_type(requested)?.code.clone()))
}

fn current_local_time_hhmm() -> String {
    ZonedDateTime::now().strftime("%H:%M").to_string()
}

fn print_json(value: &impl Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn print_submit_preview(action: &str, preview: &attendance::SubmitPreview) {
    let mode = if preview.executed {
        "EXECUTED"
    } else {
        "DRY RUN"
    };
    println!("{action} [{mode}]");
    println!("Target URL: {}", preview.url);
    println!("Employee ID: {}", preview.employee_id);
    println!("Button: {} = {}", preview.button_name, preview.button_value);
    println!("{}", preview.payload_display);
}

fn print_provider_preview(action: &str, preview: &CoreWritePreview) {
    let mode = if preview.executed {
        "EXECUTED"
    } else {
        "DRY RUN"
    };
    println!("{action} [{mode}]");
    if let Some(url) = preview.debug_field("url") {
        println!("Target URL: {url}");
    }
    if let Some(employee_id) = preview.debug_field("employee_id") {
        println!("Employee ID: {employee_id}");
    }
    if let (Some(button_name), Some(button_value)) = (
        preview.debug_field("button_name"),
        preview.debug_field("button_value"),
    ) {
        println!("Button: {button_name} = {button_value}");
    }
    if let Some(payload_display) = preview.debug_field("payload_display") {
        println!("{payload_display}");
    } else {
        println!("{}", preview.summary);
    }
}

fn current_month_start() -> Date {
    ZonedDateTime::now().date().first_of_month()
}

fn format_number(value: u64) -> String {
    let digits = value.to_string();
    let len = digits.len();
    let mut out = String::with_capacity(len + len / 3);

    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }

    out
}

// ---------------------------------------------------------------------------
// Overview command implementation
// ---------------------------------------------------------------------------

async fn run_overview(
    provider: &mut impl AttendanceProvider,
    month_arg: Option<&str>,
    detailed: bool,
    json: bool,
) -> Result<()> {
    let month = parse_month_or_current(month_arg)?;
    let today = ZonedDateTime::now().date();
    let overview = use_cases::build_overview(provider, month, today)
        .await
        .map_err(provider_error)?;
    let response = build_overview_response(&overview);

    if json {
        if detailed {
            // `--detailed` extends overview with the full status-day schema.
            let mut value = serde_json::to_value(&response)?;
            value["days"] = serde_json::to_value(build_status_response(&overview.calendar).days)?;
            println!("{}", serde_json::to_string_pretty(&value)?);
        } else {
            print_json(&response)?;
        }
    } else {
        print_overview_human(&response);
        print_warnings(&response.warnings);
        if detailed {
            println!();
            print_calendar_verbose(&overview.calendar);
        }
    }

    Ok(())
}

fn print_warnings(warnings: &[ProviderError]) {
    for warning in warnings {
        eprintln!("Warning: {warning}");
    }
}

fn print_overview_human(ctx: &OverviewResponse) {
    println!(
        "User: {} (employee {})",
        ctx.user.name, ctx.user.employee_id
    );
    println!(
        "Month: {} -- {}/{} reported, {} errors, {} missing",
        ctx.month,
        ctx.summary.reported,
        ctx.summary.total_work_days,
        ctx.summary.errors,
        ctx.summary.missing
    );

    if !ctx.missing_days.is_empty() {
        println!();
        println!("Missing days:");
        for day in &ctx.missing_days {
            println!("  {} ({})", day.date, day.day_name);
        }
    }

    if !ctx.error_days.is_empty() {
        println!();
        println!("Error days:");
        for ed in &ctx.error_days {
            println!("  {} ({}) -- {}", ed.date, ed.day_name, ed.error_message);
        }
    }

    if !ctx.suggested_actions.is_empty() {
        println!();
        println!("Suggested actions:");
        for action in &ctx.suggested_actions {
            let (kind, reason, cmd_hint) = match action {
                SuggestedAction::FixErrors { month, reason, .. } => (
                    "fix_errors",
                    reason.as_str(),
                    format!("shaon attendance errors --month {month}"),
                ),
                SuggestedAction::FillMissing {
                    command, reason, ..
                } => ("fill_missing", reason.as_str(), command.clone()),
            };
            println!("  [{kind}] {reason} -- {cmd_hint}");
        }
    }
}

fn error_fix_params_from_target(target: &hr_core::FixTarget) -> Option<ErrorFixParams> {
    let provider_ref_parts = target.provider_ref.split_once(':');
    let report_id = target
        .metadata
        .get("report_id")
        .cloned()
        .or_else(|| provider_ref_parts.map(|(report_id, _)| report_id.to_string()));
    let error_type = target
        .metadata
        .get("error_type")
        .cloned()
        .or_else(|| provider_ref_parts.map(|(_, error_type)| error_type.to_string()));

    match (report_id, error_type) {
        (Some(report_id), Some(error_type)) => Some(ErrorFixParams {
            report_id,
            error_type,
        }),
        _ => None,
    }
}

fn error_fix_params_candidates(targets: &[hr_core::FixTarget]) -> Vec<ErrorFixParams> {
    targets
        .iter()
        .filter_map(error_fix_params_from_target)
        .collect()
}

fn print_calendar_verbose(calendar: &hr_core::MonthCalendar) {
    println!(
        "Calendar {} (employee {})",
        calendar.month.strftime("%Y-%m"),
        calendar.employee_id
    );
    println!("Date        Day    Entry  Exit   Type                  Source     Hours  Error");
    println!("----------  -----  -----  -----  --------------------  ---------  -----  -----");

    for day in &calendar.days {
        println!(
            "{:<10}  {:<5}  {:<5}  {:<5}  {:<20}  {:<9}  {:<5}  {}",
            day.date.strftime("%Y-%m-%d"),
            day.day_name,
            day.entry_time.as_deref().unwrap_or(""),
            day.exit_time.as_deref().unwrap_or(""),
            use_cases::display_attendance_label(day),
            attendance_source_label(day.source),
            day.total_hours.as_deref().unwrap_or(""),
            if day.has_error { "yes" } else { "" },
        );
    }
}

fn attendance_source_label(source: hr_core::AttendanceSource) -> &'static str {
    match source {
        hr_core::AttendanceSource::UserReported => "user",
        hr_core::AttendanceSource::SystemAutoFill => "auto",
        hr_core::AttendanceSource::Holiday => "holiday",
        hr_core::AttendanceSource::Unreported => "",
    }
}

#[derive(Debug)]
struct RenderedProviderError {
    rendered: String,
    provider_error: ProviderError,
}

impl std::fmt::Display for RenderedProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.rendered)
    }
}

impl std::error::Error for RenderedProviderError {}

fn provider_error(err: ProviderError) -> anyhow::Error {
    if err.code == "attendance_fix_partial_commit" {
        if let Some(rendered) = err
            .details
            .as_ref()
            .and_then(|details| render_partial_commit_message(&err.message, details))
        {
            return anyhow::Error::new(RenderedProviderError {
                rendered,
                provider_error: err,
            });
        }
    }
    anyhow::Error::new(err)
}

fn render_partial_commit_message(headline: &str, details: &serde_json::Value) -> Option<String> {
    let pc = details.get("partial_commit")?;
    let mut out = String::new();
    out.push_str("attendance_fix_partial_commit: ");
    out.push_str(headline);
    out.push_str("\n\nCompleted steps:");
    let completed = pc.get("completed_steps").and_then(|v| v.as_array());
    if completed.map(|a| a.is_empty()).unwrap_or(true) {
        out.push_str("\n  (none)");
    } else {
        for step in completed.unwrap() {
            let outcome = step.get("outcome").and_then(|v| v.as_str()).unwrap_or("?");
            let key = step.get("key").and_then(|v| v.as_str()).unwrap_or("?");
            let label = step.get("label").and_then(|v| v.as_str()).unwrap_or("");
            let marker = if outcome == "skipped" { "-" } else { "✓" };
            out.push_str(&format!("\n  {marker} {key} ({outcome}): {label}"));
        }
    }
    out.push_str("\n\nFailed step:");
    if let Some(failed) = pc.get("failed_step") {
        let outcome = failed
            .get("outcome")
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        let key = failed.get("key").and_then(|v| v.as_str()).unwrap_or("?");
        let label = failed.get("label").and_then(|v| v.as_str()).unwrap_or("");
        out.push_str(&format!("\n  ✗ {key} ({outcome}): {label}"));
    } else {
        out.push_str("\n  (unknown)");
    }
    out.push_str("\n\nRemaining steps (not attempted):");
    let remaining = pc.get("remaining_steps").and_then(|v| v.as_array());
    if remaining.map(|a| a.is_empty()).unwrap_or(true) {
        out.push_str("\n  (none)");
    } else {
        for step in remaining.unwrap() {
            let key = step.get("key").and_then(|v| v.as_str()).unwrap_or("?");
            let label = step.get("label").and_then(|v| v.as_str()).unwrap_or("");
            let outcome = step
                .get("outcome")
                .and_then(|v| v.as_str())
                .unwrap_or("not_attempted");
            out.push_str(&format!("\n  - {key} ({outcome}): {label}"));
        }
    }
    if let Some(action) = details
        .get("two_factor_required")
        .and_then(|tf| tf.get("action"))
        .and_then(|v| v.as_str())
    {
        out.push_str("\n\nTwo-factor verification required:\n  ");
        out.push_str(action);
    }
    out.push_str(
        "\n\nHilan state may be inconsistent. Open the attendance calendar for this date and verify before retrying.",
    );
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hr_core::{
        AbsenceSymbol, AttendanceSource, CalendarDay, MonthCalendar, SalaryEntry, SalarySummary,
        UserIdentity,
    };
    use std::collections::BTreeMap;

    fn sample_overview(targets: Vec<CoreFixTarget>) -> use_cases::OverviewData {
        let month = Date::new(2026, 4, 1).unwrap();
        let fixable_targets = targets.clone();
        let missing_day = CalendarDay {
            date: Date::new(2026, 4, 9).unwrap(),
            day_name: "Wed".to_string(),
            has_error: false,
            error_message: None,
            entry_time: None,
            exit_time: None,
            attendance_type: None,
            total_hours: None,
            source: AttendanceSource::Unreported,
        };
        let error_day = CalendarDay {
            date: Date::new(2026, 4, 10).unwrap(),
            day_name: "Thu".to_string(),
            has_error: true,
            error_message: Some("missing report".to_string()),
            entry_time: None,
            exit_time: None,
            attendance_type: None,
            total_hours: None,
            source: AttendanceSource::Unreported,
        };

        use_cases::OverviewData {
            identity: UserIdentity {
                user_id: "123".to_string(),
                employee_id: "123".to_string(),
                display_name: "Test User".to_string(),
                is_manager: false,
            },
            month,
            calendar: MonthCalendar {
                month,
                employee_id: "123".to_string(),
                days: vec![missing_day.clone(), error_day.clone()],
            },
            attendance_types: Vec::new(),
            summary: use_cases::OverviewSummary {
                total_work_days: 2,
                reported: 0,
                missing: 1,
                errors: 1,
            },
            error_days: vec![use_cases::OverviewErrorDay {
                day: error_day,
                fix_targets: targets,
            }],
            missing_days: vec![missing_day.date],
            suggested_actions: vec![
                use_cases::SuggestedActionPlan::FixErrors {
                    month,
                    count: 1,
                    fixable_targets,
                },
                use_cases::SuggestedActionPlan::FillMissing {
                    month,
                    dates: vec![missing_day.date],
                    max_days: None,
                },
            ],
            warnings: Vec::new(),
        }
    }

    #[test]
    fn attendance_report_day_parses() {
        let cli = Cli::try_parse_from([
            "shaon",
            "attendance",
            "report",
            "day",
            "2026-04-10",
            "--hours",
            "09:00-18:00",
            "--project",
            "1001",
        ])
        .expect("parse command");

        match cli.command {
            Commands::Attendance {
                command:
                    AttendanceCommand::Report {
                        command:
                            AttendanceReportCommand::Day(AttendanceReportDayArgs {
                                day,
                                hours,
                                project,
                                ..
                            }),
                    },
            } => {
                assert_eq!(day, "2026-04-10");
                assert_eq!(hours.as_deref(), Some("09:00-18:00"));
                assert_eq!(project.as_deref(), Some("1001"));
            }
            other => panic!("unexpected command shape: {other:?}"),
        }
    }

    #[test]
    fn top_level_overview_is_rejected() {
        let err = Cli::try_parse_from(["shaon", "overview"]).expect_err("old alias should fail");
        let rendered = err.to_string();
        assert!(rendered.contains("unrecognized subcommand"));
    }

    #[test]
    fn auth_migrate_flag_is_rejected() {
        let err =
            Cli::try_parse_from(["shaon", "auth", "--migrate"]).expect_err("flag should fail");
        let rendered = err.to_string();
        assert!(rendered.contains("unexpected argument '--migrate'"));
    }

    #[test]
    fn auth_save_browser_flag_defaults_false_and_requires_opt_in() {
        let default_cli = Cli::try_parse_from(["shaon", "auth"]).expect("parse default auth");
        match default_cli.command {
            Commands::Auth(AuthArgs {
                force_prompt,
                save_browser,
            }) => {
                assert!(!force_prompt);
                assert!(!save_browser);
            }
            other => panic!("unexpected command shape: {other:?}"),
        }

        let opt_in_cli = Cli::try_parse_from(["shaon", "auth", "--force-prompt", "--save-browser"])
            .expect("parse auth with --save-browser");
        match opt_in_cli.command {
            Commands::Auth(AuthArgs {
                force_prompt,
                save_browser,
            }) => {
                assert!(force_prompt);
                assert!(save_browser);
            }
            other => panic!("unexpected command shape: {other:?}"),
        }
    }

    #[test]
    fn parse_yes_no_default_no_requires_explicit_yes() {
        assert!(!parse_yes_no_default_no(""));
        assert!(!parse_yes_no_default_no("   \n"));
        assert!(!parse_yes_no_default_no("n"));
        assert!(!parse_yes_no_default_no("no"));
        assert!(!parse_yes_no_default_no("maybe"));
        assert!(parse_yes_no_default_no("y"));
        assert!(parse_yes_no_default_no("Y\n"));
        assert!(parse_yes_no_default_no("yes"));
        assert!(parse_yes_no_default_no(" YES "));
    }

    #[test]
    fn resend_limiter_enforces_cooldown_and_max_count_including_failed_sends() {
        let start = Instant::now();
        let mut limiter = ResendLimiter::new(2, Duration::from_secs(30));

        assert_eq!(limiter.check(start), Ok(()));
        // Simulate a failed send attempt — still counts toward cooldown and limit.
        limiter.record_attempt(start);
        assert_eq!(limiter.remaining_resends(), 1);

        assert_eq!(
            limiter.check(start + Duration::from_secs(10)),
            Err(ResendBlocked::Cooldown {
                remaining: Duration::from_secs(20),
            })
        );

        let after_cooldown = start + Duration::from_secs(30);
        assert_eq!(limiter.check(after_cooldown), Ok(()));
        limiter.record_attempt(after_cooldown);
        assert_eq!(limiter.remaining_resends(), 0);

        // Even well past cooldown, the bounded resend count blocks further attempts.
        assert_eq!(
            limiter.check(after_cooldown + Duration::from_secs(120)),
            Err(ResendBlocked::LimitReached { max: 2 })
        );
    }

    #[test]
    fn build_log_filter_blocks_cookie_library_debug_logs_even_when_verbose() {
        use std::sync::{Arc, Mutex};
        use tracing_subscriber::layer::SubscriberExt;

        struct CaptureTargets(Arc<Mutex<Vec<String>>>);
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CaptureTargets {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _ctx: tracing_subscriber::layer::Context<'_, S>,
            ) {
                self.0
                    .lock()
                    .unwrap()
                    .push(event.metadata().target().to_string());
            }
        }

        let captured = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry()
            .with(build_log_filter(true, false))
            .with(CaptureTargets(captured.clone()));

        tracing::subscriber::with_default(subscriber, || {
            tracing::debug!(target: "cookie_store", "secret cookie=abc");
            tracing::debug!(target: "reqwest_cookie_store", "secret cookie=xyz");
            tracing::debug!(target: "hyper", "cookie header");
            tracing::debug!(target: "provider_hilan", "allowed debug");
            tracing::warn!(target: "cookie_store", "warn allowed");
        });

        let targets = captured.lock().unwrap();
        assert_eq!(targets.as_slice(), &["provider_hilan", "cookie_store"]);
    }

    #[test]
    fn should_prompt_for_fresh_password_only_on_credential_failures() {
        let stale = anyhow::anyhow!("Login failed: wrong password");
        let changed = anyhow::anyhow!("Password change required. Please update your password.");
        let captcha = anyhow::anyhow!("CAPTCHA required. Please log in via browser.");

        assert!(should_prompt_for_fresh_password(&stale));
        assert!(should_prompt_for_fresh_password(&changed));
        assert!(!should_prompt_for_fresh_password(&captcha));
    }

    #[test]
    fn two_factor_json_error_serializes_from_both_provider_and_client_errors() {
        let challenge = VerificationChallenge {
            method: VerificationMethod::Sms,
            code: Some(21),
            cell_phone: Some("***1234".to_string()),
            save_browser_offered: Some(true),
        };
        let direct_err: anyhow::Error = TwoFactorRequiredError { challenge }.into();
        let direct_json = json_error(&direct_err).expect("should serialize");
        assert_eq!(direct_json["error"]["code"], "two_factor_required");
        assert_eq!(
            direct_json["error"]["details"]["verification_method"],
            "sms"
        );
        assert_eq!(
            direct_json["error"]["details"]["save_browser_offered"],
            true
        );

        let mapped = HilanProvider::map_error("attendance_calendar_failed", direct_err);
        let wrapped = provider_error(mapped);
        let wrapped_json = json_error(&wrapped).expect("should preserve ProviderError");
        assert_eq!(wrapped_json["error"]["code"], "two_factor_required");

        let partial_commit = ProviderError::new(
            "attendance_fix_partial_commit",
            "partial commit while fixing 2026-04-09",
        )
        .with_details(serde_json::json!({
            "partial_commit": {
                "completed_steps": [{"key": "clear_error", "outcome": "committed", "label": "clear error"}],
                "failed_step": {"key": "load_calendar_context", "outcome": "failed_rejected", "label": "reload"},
                "remaining_steps": [],
            },
            "two_factor_required": {
                "verification_method": "sms",
                "save_browser_offered": true,
                "action": "Run `shaon auth` in an interactive terminal to complete verification.",
            },
        }));
        let partial_wrapped = provider_error(partial_commit);
        assert!(partial_wrapped.to_string().contains("shaon auth"));
        assert!(partial_wrapped.source().is_none());
        let partial_json =
            json_error(&partial_wrapped).expect("should serialize partial commit 2FA");
        assert_eq!(
            partial_json["error"]["code"],
            "attendance_fix_partial_commit"
        );
        assert!(partial_json["error"]["details"]["partial_commit"].is_object());
        assert_eq!(
            partial_json["error"]["details"]["two_factor_required"]["verification_method"],
            "sms"
        );
    }

    #[test]
    fn merge_verification_challenge_carries_omitted_offer_and_clears_explicit_false() {
        let initial = VerificationChallenge {
            method: VerificationMethod::Sms,
            code: Some(21),
            cell_phone: Some("***1234".to_string()),
            save_browser_offered: Some(true),
        };

        // Omitted offer (None) preserves the earlier offer.
        let omitted = VerificationChallenge {
            method: VerificationMethod::None,
            code: Some(22),
            cell_phone: None,
            save_browser_offered: None,
        };
        let merged_omitted = merge_verification_challenge(&initial, omitted);
        assert_eq!(merged_omitted.method, VerificationMethod::Sms);
        assert_eq!(merged_omitted.code, Some(22));
        assert_eq!(merged_omitted.cell_phone.as_deref(), Some("***1234"));
        assert_eq!(merged_omitted.save_browser_offered, Some(true));
        assert!(merged_omitted.is_save_browser_offered());

        // Explicit false clears the earlier offer.
        let withdrawn = VerificationChallenge {
            method: VerificationMethod::None,
            code: Some(22),
            cell_phone: None,
            save_browser_offered: Some(false),
        };
        let merged_withdrawn = merge_verification_challenge(&initial, withdrawn);
        assert_eq!(merged_withdrawn.method, VerificationMethod::Sms);
        assert_eq!(merged_withdrawn.code, Some(22));
        assert_eq!(merged_withdrawn.cell_phone.as_deref(), Some("***1234"));
        assert_eq!(merged_withdrawn.save_browser_offered, Some(false));
        assert!(!merged_withdrawn.is_save_browser_offered());
    }

    #[test]
    fn find_fix_target_for_date_returns_the_matching_target() {
        let target = CoreFixTarget {
            date: Date::new(2026, 4, 10).unwrap(),
            issue_kind: Some("missing_report".to_string()),
            provider_ref: "report:error".to_string(),
            metadata: BTreeMap::from([
                ("report_id".to_string(), "report".to_string()),
                ("error_type".to_string(), "error".to_string()),
            ]),
        };
        let overview = sample_overview(vec![target.clone()]);

        let found = find_fix_target_for_date(
            &overview.error_days[0].fix_targets,
            Date::new(2026, 4, 10).unwrap(),
        )
        .expect("find target");

        assert_eq!(found, target);
    }

    #[test]
    fn find_fix_target_for_date_fails_when_missing() {
        let overview = sample_overview(Vec::new());

        let err = find_fix_target_for_date(
            &overview.error_days[0].fix_targets,
            Date::new(2026, 4, 10).unwrap(),
        )
        .expect_err("missing target should fail");

        assert!(err
            .to_string()
            .contains("No fix target found for 2026-04-10"));
    }

    #[test]
    fn find_fix_target_for_date_fails_when_multiple_targets_match() {
        let date = Date::new(2026, 4, 10).unwrap();
        let overview = sample_overview(vec![
            CoreFixTarget {
                date,
                issue_kind: Some("missing_report".to_string()),
                provider_ref: "report-1:63".to_string(),
                metadata: BTreeMap::from([
                    ("report_id".to_string(), "report-1".to_string()),
                    ("error_type".to_string(), "63".to_string()),
                ]),
            },
            CoreFixTarget {
                date,
                issue_kind: Some("missing_report".to_string()),
                provider_ref: "report-2:18".to_string(),
                metadata: BTreeMap::from([
                    ("report_id".to_string(), "report-2".to_string()),
                    ("error_type".to_string(), "18".to_string()),
                ]),
            },
        ]);

        let err = find_fix_target_for_date(&overview.error_days[0].fix_targets, date)
            .expect_err("multiple targets should fail");

        assert!(err
            .to_string()
            .contains("Found multiple fix targets for 2026-04-10"));
    }

    #[test]
    fn build_errors_response_preserves_multiple_fix_param_candidates() {
        let date = Date::new(2026, 4, 10).unwrap();
        let overview = sample_overview(vec![
            CoreFixTarget {
                date,
                issue_kind: Some("missing_report".to_string()),
                provider_ref: "report-1:63".to_string(),
                metadata: BTreeMap::from([
                    ("report_id".to_string(), "report-1".to_string()),
                    ("error_type".to_string(), "63".to_string()),
                ]),
            },
            CoreFixTarget {
                date,
                issue_kind: Some("missing_report".to_string()),
                provider_ref: "report-2:18".to_string(),
                metadata: BTreeMap::from([
                    ("report_id".to_string(), "report-2".to_string()),
                    ("error_type".to_string(), "18".to_string()),
                ]),
            },
        ]);

        let response = build_errors_response(&overview);

        assert_eq!(response.error_count, 1);
        assert_eq!(response.errors[0].fix_params, None);
        assert_eq!(response.errors[0].fix_params_candidates.len(), 2);
    }

    #[test]
    fn build_errors_response_keeps_empty_fix_param_candidates_visible() {
        let overview = sample_overview(Vec::new());

        let value = serde_json::to_value(build_errors_response(&overview)).expect("serialize");

        assert!(value["errors"][0].get("fix_params_candidates").is_some());
        assert_eq!(
            value["errors"][0]["fix_params_candidates"]
                .as_array()
                .expect("array")
                .len(),
            0
        );
    }

    #[test]
    fn build_status_response_uses_stable_day_schema() {
        let overview = sample_overview(Vec::new());

        let value = serde_json::to_value(build_status_response(&overview.calendar))
            .expect("serialize status response");

        assert_eq!(value["month"], "2026-04");
        assert!(value["days"][0].get("day_name").is_some());
        assert!(value["days"][0].get("day").is_none());
        assert!(value["days"][0].get("source").is_some());
    }

    #[test]
    fn build_overview_response_uses_structured_missing_days_and_actions() {
        let date = Date::new(2026, 4, 10).unwrap();
        let overview = sample_overview(vec![CoreFixTarget {
            date,
            issue_kind: Some("missing_report".to_string()),
            provider_ref: "report:error".to_string(),
            metadata: BTreeMap::from([
                ("report_id".to_string(), "report".to_string()),
                ("error_type".to_string(), "error".to_string()),
            ]),
        }]);

        let value =
            serde_json::to_value(build_overview_response(&overview)).expect("serialize overview");

        assert_eq!(value["missing_days"][0]["date"], "2026-04-09");
        assert_eq!(value["missing_days"][0]["day_name"], "Wed");
        assert_eq!(value["suggested_actions"][0]["kind"], "fix_errors");
        assert_eq!(value["suggested_actions"][0]["month"], "2026-04");
        assert!(value["suggested_actions"][0].get("params").is_none());
        assert_eq!(value["suggested_actions"][1]["kind"], "fill_missing");
        assert_eq!(value["suggested_actions"][1]["month"], "2026-04");
        assert_eq!(value["suggested_actions"][1]["dates"][0], "2026-04-09");
    }

    /// November 2026 with vacation on 8-12 and reported hours on every other work day.
    #[derive(Default)]
    struct NovemberProvider {
        missing: Vec<i8>,
        rejected: Vec<i8>,
        fix_targets_unavailable: bool,
        written: Vec<i8>,
    }

    #[async_trait::async_trait]
    impl AttendanceProvider for NovemberProvider {
        async fn identity(&mut self) -> std::result::Result<UserIdentity, ProviderError> {
            Ok(UserIdentity {
                user_id: "123".to_string(),
                employee_id: "123".to_string(),
                display_name: "Test User".to_string(),
                is_manager: false,
            })
        }

        async fn month_calendar(
            &mut self,
            month: Date,
        ) -> std::result::Result<MonthCalendar, ProviderError> {
            let days = (1..=30)
                .map(|day| {
                    let date = Date::new(2026, 11, day).unwrap();
                    let (hours, attendance_type) = match day {
                        _ if self.missing.contains(&day) || hr_core::is_weekend(date) => {
                            (None, None)
                        }
                        8..=12 => (None, Some("vacation")),
                        _ => (Some(("08:12", "17:40")), Some("work day")),
                    };
                    CalendarDay {
                        date,
                        day_name: date.strftime("%a").to_string(),
                        has_error: false,
                        error_message: None,
                        entry_time: hours.map(|(entry, _)| entry.to_string()),
                        exit_time: hours.map(|(_, exit)| exit.to_string()),
                        attendance_type: attendance_type.map(str::to_string),
                        total_hours: None,
                        source: if attendance_type.is_some() {
                            AttendanceSource::UserReported
                        } else {
                            AttendanceSource::Unreported
                        },
                    }
                })
                .collect();
            Ok(MonthCalendar {
                month,
                employee_id: "123".to_string(),
                days,
            })
        }

        async fn attendance_types(
            &mut self,
        ) -> std::result::Result<Vec<CoreAttendanceType>, ProviderError> {
            Ok(Vec::new())
        }

        async fn fix_targets(
            &mut self,
            _month: Date,
        ) -> std::result::Result<Vec<CoreFixTarget>, ProviderError> {
            if self.fix_targets_unavailable {
                return Err(ProviderError::new("fix_targets_failed", "HTTP 500"));
            }
            Ok(Vec::new())
        }

        async fn submit_day(
            &mut self,
            change: &hr_core::AttendanceChange,
            mode: CoreWriteMode,
        ) -> std::result::Result<CoreWritePreview, ProviderError> {
            assert_eq!(mode, CoreWriteMode::Execute);
            if self.rejected.contains(&change.date.day()) {
                return Err(ProviderError::new(
                    "attendance_submit_failed",
                    "Hilan rejected attendance submit",
                ));
            }
            self.written.push(change.date.day());
            Ok(CoreWritePreview {
                executed: true,
                summary: String::new(),
                provider_debug: None,
            })
        }

        async fn fix_day(
            &mut self,
            _target: &CoreFixTarget,
            _change: &hr_core::AttendanceChange,
            _mode: CoreWriteMode,
        ) -> std::result::Result<CoreWritePreview, ProviderError> {
            unreachable!("no error days")
        }
    }

    #[tokio::test]
    async fn suggested_fill_command_writes_only_the_missing_days() {
        let today = Date::new(2026, 11, 30).unwrap();
        // The second case is above the default cap of 10 days.
        for missing in [vec![2, 26], vec![1, 2, 3, 4, 5, 15, 16, 17, 18, 19, 22]] {
            let mut provider = NovemberProvider {
                missing: missing.clone(),
                ..Default::default()
            };
            let overview = use_cases::build_overview(&mut provider, today.first_of_month(), today)
                .await
                .expect("overview");
            let action =
                serde_json::to_value(&build_overview_response(&overview).suggested_actions[0])
                    .expect("serialize action");
            let command = action["command"]
                .as_str()
                .unwrap_or("")
                .replace("<type>", "0")
                .replace("<HH:MM-HH:MM>", "09:00-18:00");

            match Cli::try_parse_from(command.split(' ').chain(["--execute"])).map(|c| c.command) {
                Ok(Commands::Attendance {
                    command: AttendanceCommand::AutoFill(args),
                }) => {
                    let month = parse_month_or_current(args.month.as_deref()).expect("month");
                    let calendar = provider.month_calendar(month).await.expect("calendar");
                    use_cases::auto_fill(
                        &mut provider,
                        &calendar,
                        use_cases::AutoFillOptions {
                            type_code: args.r#type,
                            type_display: String::new(),
                            hours: args.hours.as_deref().map(|h| parse_hours_range(h).unwrap()),
                            project: args.project,
                            include_weekends: args.include_weekends,
                            mode: args.write_mode.provider_mode(),
                            max_days: args.max_days,
                            today,
                        },
                    )
                    .await
                    .expect("auto-fill");
                }
                _ => panic!("overview must suggest attendance auto-fill, got {action}"),
            }

            assert_eq!(provider.written, missing, "days written by `{command}`");
        }
    }

    #[tokio::test]
    async fn auto_fill_with_a_rejected_day_fails_and_reports_each_day() {
        let today = Date::new(2026, 11, 30).unwrap();
        let mut provider = NovemberProvider {
            missing: vec![2, 26],
            rejected: vec![2],
            ..Default::default()
        };
        let calendar = provider
            .month_calendar(today.first_of_month())
            .await
            .unwrap();
        let result = use_cases::auto_fill(
            &mut provider,
            &calendar,
            use_cases::AutoFillOptions {
                type_code: Some("0".to_string()),
                type_display: "work day".to_string(),
                hours: None,
                project: None,
                include_weekends: false,
                mode: CoreWriteMode::Execute,
                max_days: 10,
                today,
            },
        )
        .await;

        let err = result.expect_err("a rejected day must not end as a success");
        assert_eq!(
            provider.written,
            [26],
            "a rejection does not stop later days"
        );
        assert_eq!(err.code, "auto_fill_days_failed");
        assert!(err
            .message
            .contains("2026-11-02 Mon (attendance_submit_failed"));
        assert!(err.message.contains("Saved 1 day(s): [2026-11-26 Thu]"));
        let details = err.details.expect("progress");
        assert_eq!(details["failed_days"][0]["date"], "2026-11-02 Mon");
        assert_eq!(details["completed_days"][0]["date"], "2026-11-26 Thu");
    }

    #[test]
    fn json_error_keeps_the_code_and_details_of_every_provider_error() {
        let err = provider_error(
            ProviderError::new("attendance_submit_outcome_unknown", "no answer")
                .with_details(serde_json::json!({"completed_days": ["2026-04-05"]})),
        );

        assert_eq!(
            json_error(&err),
            Some(serde_json::json!({"error": {
                "code": "attendance_submit_outcome_unknown",
                "message": "no answer",
                "retryable": false,
                "details": {"completed_days": ["2026-04-05"]},
            }}))
        );
    }

    #[tokio::test]
    async fn errors_response_warns_when_the_fix_targets_are_unavailable() {
        let today = Date::new(2026, 11, 30).unwrap();
        let mut provider = NovemberProvider {
            fix_targets_unavailable: true,
            ..Default::default()
        };
        let overview = use_cases::build_overview(&mut provider, today.first_of_month(), today)
            .await
            .expect("overview without fix targets");

        let value = serde_json::to_value(build_errors_response(&overview)).unwrap();

        assert_eq!(value["warnings"][0]["code"], "fix_targets_failed");
    }

    #[test]
    fn build_types_and_absences_responses_match_mcp_envelopes() {
        let types = vec![CoreAttendanceType {
            code: "120".to_string(),
            name_he: "רגיל".to_string(),
            name_en: Some("regular".to_string()),
        }];
        let symbols = vec![AbsenceSymbol {
            id: "1".to_string(),
            name: "Vacation".to_string(),
            display_name: Some("Vacation".to_string()),
        }];

        let types_value =
            serde_json::to_value(build_types_response("acme", &types)).expect("serialize types");
        let absences_value =
            serde_json::to_value(build_absences_response(&symbols)).expect("serialize absences");

        assert_eq!(types_value["subdomain"], "acme");
        assert_eq!(types_value["types"][0]["code"], "120");
        assert_eq!(absences_value["symbol_count"], 1);
        assert_eq!(absences_value["symbols"][0]["id"], "1");
    }

    #[test]
    fn build_salary_response_formats_months_as_year_month() {
        let summary = SalarySummary {
            label: "Net".to_string(),
            entries: vec![SalaryEntry {
                month: Date::new(2026, 3, 1).unwrap(),
                amount: 123_456,
            }],
            percent_diff: Some(1.5),
        };

        let value = serde_json::to_value(build_salary_response(&summary)).expect("serialize");

        assert_eq!(value["entries"][0]["month"], "2026-03");
        assert_eq!(value["entries"][0]["amount"], 123456);
    }

    #[test]
    fn provider_error_renders_partial_commit_human_block() {
        let err = ProviderError::new(
            "attendance_fix_partial_commit",
            "partial commit while fixing 2026-04-09: 2 step(s) committed, then 'apply ...' failed: outcome unknown",
        )
        .with_details(serde_json::json!({
            "partial_commit": {
                "date": "2026-04-09",
                "completed_steps": [
                    {"key": "clear_error", "label": "clear the Hilan error", "committed": true, "outcome": "committed"},
                    {"key": "delete_conflict", "label": "delete the conflicting calendar row", "committed": true, "outcome": "committed"},
                ],
                "failed_step": {"key": "submit_attendance", "label": "apply the requested attendance via the calendar page", "committed": false, "outcome": "failed_outcome_unknown"},
                "remaining_steps": [],
                "source": "outcome unknown",
            }
        }));

        let rendered = format!("{}", provider_error(err));

        assert!(rendered.contains("attendance_fix_partial_commit"));
        assert!(rendered.contains("Completed steps"));
        assert!(rendered.contains("✓ clear_error (committed)"));
        assert!(rendered.contains("✓ delete_conflict (committed)"));
        assert!(rendered.contains("Failed step"));
        assert!(rendered.contains("✗ submit_attendance (failed_outcome_unknown)"));
        assert!(rendered.contains("(none)")); // remaining
        assert!(rendered.contains("Hilan state may be inconsistent"));
    }

    #[test]
    fn provider_error_falls_back_to_string_when_no_partial_commit_details() {
        let err = ProviderError::new("attendance_fix_failed", "Hilan rejected submission");

        let rendered = format!("{}", provider_error(err));

        assert!(rendered.contains("attendance_fix_failed"));
        assert!(rendered.contains("Hilan rejected submission"));
    }

    #[test]
    fn payslip_password_requires_force_sensitive_output_flag() {
        let err = Cli::try_parse_from(["shaon", "payroll", "payslip", "password"])
            .expect("parse without force flag still succeeds");

        match err.command {
            Commands::Payroll {
                command:
                    PayrollCommand::Payslip {
                        command:
                            PayslipCommand::Password {
                                force_sensitive_output,
                            },
                    },
            } => assert!(!force_sensitive_output),
            other => panic!("unexpected command shape: {other:?}"),
        }
    }
}
