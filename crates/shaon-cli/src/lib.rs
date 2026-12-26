use anyhow::{bail, Context, Result};
use clap::{Args, CommandFactory, Parser, Subcommand};
use hr_core::{
    frontend::*, AttendanceChange, AttendanceProvider, CalendarDay, DocumentDownload,
    PayslipProvider, ProviderError, ReportProvider, ReportSpec, SalaryProvider, TaxFormProvider,
    WriteMode as CoreWriteMode, WritePreview as CoreWritePreview,
};
use jiff::{civil::Date, ZonedDateTime};
use secrecy::ExposeSecret;
use serde::Serialize;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

use hr_core::use_cases;
use provider_hilan::{client, ontology, reports, Config, HilanProvider};

use client::{
    HilanClient, LoginOutcome, TwoFactorRequiredError, VerificationChallenge, VerificationMethod,
};

#[derive(Debug, Parser)]
#[command(
    name = "shaon",
    version,
        long_version = option_env!("SHAON_LONG_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
    about = "Shaon attendance & payslip CLI"
)]
struct Cli {
    /// Enable verbose debug output; write previews also show the raw form payload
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
    /// Preview the day and the reports it replaces, without sending (default behavior)
    #[arg(long)]
    dry_run: bool,

    /// Actually submit the write request to Hilan
    #[arg(long, conflicts_with = "dry_run")]
    execute: bool,
}

impl WriteMode {
    fn provider_mode(&self) -> CoreWriteMode {
        if self.execute {
            CoreWriteMode::Execute
        } else {
            CoreWriteMode::DryRun
        }
    }
}

const PAYSLIP_PASSWORD_WARNING: &str = "Sensitive: prints the current Hilan account password in plaintext to standard output. It does not recover historical passwords used for PDFs encrypted before a password change. Output may be captured by shells, terminals, logs, remote sessions, screenshots, and agent transcripts. Run only on a private interactive terminal you control.";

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

    /// Also write holidays and days that have an error or a report, such as hours or leave, instead of skipping them
    #[arg(long)]
    replace_reported: bool,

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
    /// Number of months to show
    #[arg(long, default_value_t = DEFAULT_SALARY_MONTHS)]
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
            run_attendance_command(command, client, &subdomain, json, cli.verbose).await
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
    verbose: bool,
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
            let mut provider = HilanProvider::from_client(client);
            run_attendance_report_command(command, &mut provider, json, verbose).await?;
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
                return Err(ProviderError::new("invalid_auto_fill_request", msg).into());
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
            let mode = args.write_mode.provider_mode();
            print_write("resolve", mode, &[preview], &[], json, verbose)?;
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
    provider: &mut impl AttendanceProvider,
    json: bool,
    verbose: bool,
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

            let type_code =
                use_cases::resolve_attendance_type(provider, args.attendance_type.as_deref())
                    .await
                    .map_err(provider_error)?
                    .map(|resolved| resolved.code);
            let now = ZonedDateTime::now();
            let time = now.strftime("%H:%M").to_string();
            let (action, change) = if args.r#in {
                (
                    "clock_in",
                    AttendanceChange::clock_in(now.date(), type_code, time, args.project),
                )
            } else {
                ("clock_out", AttendanceChange::clock_out(now.date(), time))
            };
            let preview = provider
                .submit_day(&change, args.write_mode.provider_mode())
                .await
                .map_err(provider_error)?;
            let mode = args.write_mode.provider_mode();
            print_write(action, mode, &[preview], &[], json, verbose)?;
        }
        AttendanceReportCommand::Day(args) => {
            let date = parse_date(&args.day)?;
            let hours_range = args.hours.as_deref().map(parse_hours_range).transpose()?;
            let type_code =
                use_cases::resolve_attendance_type(provider, args.attendance_type.as_deref())
                    .await
                    .map_err(provider_error)?
                    .map(|resolved| resolved.code);
            let change = build_day_change(date, type_code, hours_range, args.project.clone())?;
            let preview = provider
                .submit_day(&change, args.write_mode.provider_mode())
                .await
                .map_err(provider_error)?;
            let mode = args.write_mode.provider_mode();
            print_write("report_day", mode, &[preview], &[], json, verbose)?;
        }
        AttendanceReportCommand::Range(args) => {
            let (from_date, to_date) = parse_date_range(&args.from, &args.to)?;
            let hours_range = args.hours.as_deref().map(parse_hours_range).transpose()?;
            let type_code =
                use_cases::resolve_attendance_type(provider, args.attendance_type.as_deref())
                    .await
                    .map_err(provider_error)?
                    .map(|resolved| resolved.code);
            let result = use_cases::fill_range(
                provider,
                from_date,
                to_date,
                use_cases::FillRangeOptions {
                    attendance_type_code: type_code,
                    hours: hours_range,
                    project: args.project.clone(),
                    include_weekends: args.include_weekends,
                    replace_reported: args.replace_reported,
                    mode: args.write_mode.provider_mode(),
                },
            )
            .await
            .map_err(provider_error)?;

            let mode = args.write_mode.provider_mode();
            print_write(
                "fill",
                mode,
                &result.previews,
                &result.skipped,
                json,
                verbose,
            )?;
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
            ReportSpec::Path(reports::SHEET_REPORT_PATH.to_string()),
        ),
        ReportsCommand::Corrections => (
            "corrections",
            "corrections".to_string(),
            ReportSpec::Path(reports::CORRECTIONS_REPORT_PATH.to_string()),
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
) -> Result<AttendanceChange> {
    let (entry_time, exit_time) = match hours {
        Some((entry, exit)) => (Some(entry), Some(exit)),
        None => (None, None),
    };
    let use_default_attendance_type = attendance_type_code.is_none() && entry_time.is_some();

    if attendance_type_code.is_none() && entry_time.is_none() {
        bail!("attendance report day requires --type or --hours");
    }

    Ok(AttendanceChange {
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

fn print_json(value: &impl Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn print_write(
    action: &str,
    mode: CoreWriteMode,
    previews: &[CoreWritePreview],
    skipped: &[CalendarDay],
    json: bool,
    verbose: bool,
) -> Result<()> {
    let response = build_write_response(action, mode, previews, skipped, verbose);
    if json {
        return print_json(&response);
    }

    let tag = if mode.should_execute() {
        "EXECUTED"
    } else {
        "DRY RUN"
    };
    println!("{action} [{tag}]");
    if let Some(employee_id) = response.employee_id {
        println!("Employee ID: {employee_id}");
    }
    if previews.is_empty() {
        println!("No days to report in this range.");
    }
    for preview in previews {
        print!("{}", render_write_day(&preview.day));
        if verbose {
            for (label, key) in [
                ("Target URL: ", "url"),
                ("Button: ", "button_name"),
                ("Button value: ", "button_value"),
                ("", "payload_display"),
            ] {
                if let Some(value) = preview.debug_field(key) {
                    println!("{label}{value}");
                }
            }
        }
    }
    if !skipped.is_empty() {
        println!("Skipped: reported days, days with an error and holidays (--replace-reported writes them):");
    }
    for day in skipped {
        println!("  {}", render_skipped_day(day));
    }
    Ok(())
}

fn render_skipped_day(day: &CalendarDay) -> String {
    let mut out = format!("{}: {}", day.date, use_cases::display_attendance_label(day));
    for (label, value) in [
        ("entry", &day.entry_time),
        ("exit", &day.exit_time),
        ("total hours", &day.total_hours),
    ] {
        if let Some(value) = value {
            out.push_str(&format!(", {label} {value}"));
        }
    }
    if day.has_error {
        let message = day.error_message.as_deref().unwrap_or("has an error");
        out.push_str(&format!(", {message}"));
    }
    out
}

fn render_write_day(day: &hr_core::WriteDay) -> String {
    let facts = |code: &Option<String>,
                 name: &Option<String>,
                 entry: &Option<String>,
                 exit: &Option<String>,
                 project: &Option<String>| {
        let kind = match (name, code) {
            (Some(name), Some(code)) => format!("{name} ({code})"),
            (Some(value), None) | (None, Some(value)) => value.clone(),
            (None, None) => "no type".to_string(),
        };
        let time = |value: &Option<String>| value.clone().unwrap_or_else(|| "none".to_string());
        let project = project
            .as_ref()
            .map(|project| format!(", project {project}"))
            .unwrap_or_default();
        format!(
            "{kind}, entry {}, exit {}{project}",
            time(entry),
            time(exit)
        )
    };

    let mut out = format!(
        "{}: {}\n",
        day.date,
        facts(
            &day.attendance_type_code,
            &day.attendance_type,
            &day.entry_time,
            &day.exit_time,
            &day.project
        )
    );
    match day.replaces.as_deref() {
        None => out.push_str("  replaces: not known\n"),
        Some([]) => out.push_str("  replaces: no report found\n"),
        Some(reports) => {
            for report in reports {
                let action = match report.action {
                    hr_core::ReplaceAction::Delete => "deletes",
                    hr_core::ReplaceAction::Update => "updates",
                };
                let multi_day = if report.multi_day {
                    ", a report for more than one day"
                } else {
                    ""
                };
                out.push_str(&format!(
                    "  {action}: {}{multi_day}\n",
                    facts(
                        &report.attendance_type_code,
                        &report.attendance_type,
                        &report.entry_time,
                        &report.exit_time,
                        &report.project
                    )
                ));
            }
        }
    }
    if let Some(note) = &day.note {
        out.push_str(&format!("  note: {note}\n"));
    }
    out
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
        AttendanceSource, AttendanceType, CalendarDay, FixTarget, MonthCalendar, UserIdentity,
    };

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
        ) -> std::result::Result<Vec<AttendanceType>, ProviderError> {
            Ok(vec![AttendanceType {
                code: "0".to_string(),
                name_he: String::new(),
                name_en: Some("work day".to_string()),
            }])
        }

        async fn fix_targets(
            &mut self,
            _month: Date,
        ) -> std::result::Result<Vec<FixTarget>, ProviderError> {
            if self.fix_targets_unavailable {
                return Err(ProviderError::new("fix_targets_failed", "HTTP 500"));
            }
            Ok(Vec::new())
        }

        async fn submit_day(
            &mut self,
            change: &AttendanceChange,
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
                day: hr_core::WriteDay::default(),
                provider_debug: None,
            })
        }

        async fn fix_day(
            &mut self,
            _target: &FixTarget,
            _change: &AttendanceChange,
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

    #[tokio::test]
    async fn report_range_replaces_reported_days_only_on_request() {
        let range = "shaon attendance report range --from 2026-11-01 --to 2026-11-12 --type 0";
        for (flag, expected) in [
            ("--execute", vec![2]),
            (
                "--execute --replace-reported",
                vec![1, 2, 3, 4, 5, 8, 9, 10, 11, 12],
            ),
        ] {
            let mut provider = NovemberProvider {
                missing: vec![2],
                ..Default::default()
            };
            let command =
                Cli::try_parse_from(format!("{range} {flag}").split(' ')).map(|cli| cli.command);
            let Ok(Commands::Attendance {
                command: AttendanceCommand::Report { command },
            }) = command
            else {
                panic!("unexpected command shape: {command:?}");
            };

            run_attendance_report_command(command, &mut provider, true, false)
                .await
                .expect("report range");

            assert_eq!(provider.written, expected, "days written with {flag}");
        }
    }

    #[tokio::test]
    async fn a_rejected_report_today_fails_with_the_provider_code() {
        let mut provider = NovemberProvider {
            rejected: (1..=31).collect(),
            ..Default::default()
        };
        let command = Cli::try_parse_from([
            "shaon",
            "attendance",
            "report",
            "today",
            "--in",
            "--execute",
        ])
        .map(|cli| cli.command);
        let Ok(Commands::Attendance {
            command: AttendanceCommand::Report { command },
        }) = command
        else {
            panic!("unexpected command shape: {command:?}");
        };

        let err = run_attendance_report_command(command, &mut provider, true, false)
            .await
            .expect_err("the provider rejects the day");

        assert_eq!(
            json_error(&err).expect("error envelope")["error"]["code"],
            "attendance_submit_failed"
        );
    }

    #[test]
    fn write_preview_text_names_the_leave_it_deletes() {
        let day = hr_core::WriteDay {
            date: Date::new(2026, 11, 8).unwrap(),
            attendance_type_code: Some("0".to_string()),
            attendance_type: Some("work day".to_string()),
            entry_time: Some("09:00".to_string()),
            exit_time: Some("18:00".to_string()),
            project: Some("1001 - alpha".to_string()),
            replaces: Some(vec![hr_core::ReplacedReport {
                action: hr_core::ReplaceAction::Delete,
                attendance_type_code: Some("481".to_string()),
                attendance_type: Some("vacation".to_string()),
                multi_day: true,
                entry_time: None,
                exit_time: None,
                project: None,
            }]),
            note: None,
        };

        assert_eq!(
            render_write_day(&day),
            "2026-11-08: work day (0), entry 09:00, exit 18:00, project 1001 - alpha\n  \
             deletes: vacation (481), entry none, exit none, a report for more than one day\n"
        );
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
