use anyhow::Result;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use hr_core::{
    frontend::*, use_cases, AttendanceChange, AttendanceProvider, PayslipProvider, ProviderError,
    ReportProvider, ReportSpec, SalaryProvider, TaxFormProvider, WriteMode, WritePreview,
};
use jiff::{civil::Date, ToSpan, ZonedDateTime};
use provider_hilan::{reports, Config, HilanProvider};
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{Implementation, ServerCapabilities, ServerConfig},
    schemars, tool, tool_handler, tool_router, ServerHandler,
};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug)]
struct ToolError {
    code: String,
    message: String,
    retryable: bool,
    details: Option<serde_json::Value>,
}

impl ToolError {
    fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable: false,
            details: None,
        }
    }
}

impl From<ProviderError> for ToolError {
    fn from(value: ProviderError) -> Self {
        Self {
            code: value.code.into_owned(),
            message: value.message,
            retryable: value.retryable,
            details: value.details,
        }
    }
}

// ---------------------------------------------------------------------------
// Request schemas
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MonthParam {
    #[schemars(description = "Month in YYYY-MM format")]
    pub month: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ClockInParam {
    #[schemars(description = "Time in HH:MM format")]
    pub time: String,
    #[schemars(description = "Project code or name (for tenants with project reporting)")]
    pub project: Option<String>,
    #[schemars(
        description = "Human-attested write. Only set execute=true after the user has reviewed the dry-run preview and explicitly confirmed submission."
    )]
    pub execute: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ClockOutParam {
    #[schemars(description = "Time in HH:MM format")]
    pub time: String,
    #[schemars(
        description = "Human-attested write. Only set execute=true after the user has reviewed the dry-run preview and explicitly confirmed submission."
    )]
    pub execute: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FillParam {
    #[schemars(description = "Start date YYYY-MM-DD")]
    pub from: String,
    #[schemars(description = "End date YYYY-MM-DD")]
    pub to: String,
    #[schemars(description = "Entry time HH:MM")]
    pub entry: String,
    #[schemars(description = "Exit time HH:MM")]
    pub exit: String,
    #[schemars(description = "Attendance type (e.g. 'regular', 'work from home')")]
    pub r#type: Option<String>,
    #[schemars(description = "Project code or name (for tenants with project reporting)")]
    pub project: Option<String>,
    #[schemars(
        description = "Human-attested write. Only set execute=true after the user has reviewed the dry-run preview and explicitly confirmed submission."
    )]
    pub execute: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AutoFillParam {
    #[schemars(description = "Month in YYYY-MM format (default: current month)")]
    pub month: Option<String>,
    #[schemars(description = "Attendance type (required unless hours is provided)")]
    pub r#type: Option<String>,
    #[schemars(description = "Hours range in HH:MM-HH:MM format (e.g. '09:00-18:00')")]
    pub hours: Option<String>,
    #[schemars(description = "Project code or name (for tenants with project reporting)")]
    pub project: Option<String>,
    #[schemars(description = "Include weekends (Fri/Sat) -- skipped by default")]
    pub include_weekends: Option<bool>,
    #[schemars(description = "Safety cap: max days to fill (default: 10)")]
    pub max_days: Option<u32>,
    #[schemars(
        description = "Human-attested write. Only set execute=true after the user has reviewed the dry-run preview and explicitly confirmed submission."
    )]
    pub execute: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SalaryParam {
    #[schemars(description = "Number of months to show (default: 2)")]
    pub months: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ResolveParam {
    #[schemars(description = "Day to resolve in YYYY-MM-DD format")]
    pub date: String,
    #[schemars(description = "Attendance type override")]
    pub r#type: Option<String>,
    #[schemars(description = "Hours range in HH:MM-HH:MM format (e.g. '09:00-18:00')")]
    pub hours: Option<String>,
    #[schemars(description = "Project code or name (for tenants with project reporting)")]
    pub project: Option<String>,
    #[schemars(
        description = "Human-attested write. Only set execute=true after the user has reviewed the dry-run preview and explicitly confirmed submission."
    )]
    pub execute: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct OverviewParam {
    #[schemars(description = "Month in YYYY-MM format (default: current month)")]
    pub month: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PayslipDownloadParam {
    #[schemars(description = "Month in YYYY-MM format (default: previous month)")]
    pub month: Option<String>,
    #[schemars(description = "Optional output path for saving the PDF locally")]
    pub output_path: Option<String>,
    #[schemars(
        description = "Sensitive payroll document. Prefer output_path for local storage; include_bytes is explicit opt-in because MCP responses may be logged."
    )]
    pub include_bytes: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct Form106DownloadParam {
    #[schemars(description = "Tax year, e.g. 2025 (default: previous year)")]
    pub year: Option<i32>,
    #[schemars(description = "Optional output path for saving the PDF locally")]
    pub output_path: Option<String>,
    #[schemars(
        description = "Sensitive tax document. Prefer output_path for local storage; include_bytes is explicit opt-in because MCP responses may be logged."
    )]
    pub include_bytes: Option<bool>,
}

// ---------------------------------------------------------------------------
// MCP Server
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ShaonMcpServer {
    #[allow(dead_code)]
    tool_router: ToolRouter<Self>,
}

impl Default for ShaonMcpServer {
    fn default() -> Self {
        Self::new()
    }
}

impl ShaonMcpServer {
    pub fn new() -> Self {
        Self {
            tool_router: Self::tool_router(),
        }
    }
}

pub async fn serve_stdio() -> Result<()> {
    use rmcp::ServiceExt;

    let server = ShaonMcpServer::new();
    let transport = rmcp::transport::io::stdio();
    server.serve(transport).await?.waiting().await?;
    Ok(())
}

async fn new_provider() -> Result<HilanProvider, ToolError> {
    let config =
        Config::load().map_err(|e| ToolError::new("config_error", format!("config error: {e}")))?;
    provider_hilan::build_provider(config)
        .map_err(|e| ToolError::new("provider_init_failed", format!("provider error: {e}")))
}

/// Convert a fallible async block result into a JSON string. A failure becomes a
/// structured envelope in `Err`, which rmcp sends with `isError: true`.
async fn json_or_error<F, Fut>(f: F) -> Result<String, String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<serde_json::Value, ToolError>>,
{
    f().await
        .and_then(|value| {
            serde_json::to_string_pretty(&value).map_err(|e| {
                ToolError::new("serialization_failed", format!("serialization failed: {e}"))
            })
        })
        .map_err(|err| {
            serde_json::json!({
                "error": {
                    "code": err.code,
                    "message": err.message,
                    "retryable": err.retryable,
                    "details": err.details,
                }
            })
            .to_string()
        })
}

fn to_json_value<T: Serialize>(value: &T) -> Result<serde_json::Value, ToolError> {
    serde_json::to_value(value).map_err(|e| {
        ToolError::new(
            "serialization_failed",
            format!("failed to serialize response: {e}"),
        )
    })
}

fn write_mode(execute: bool) -> WriteMode {
    if execute {
        WriteMode::Execute
    } else {
        WriteMode::DryRun
    }
}

fn fill_dates(from: Date, to: Date) -> Vec<Date> {
    from.series(1.day())
        .take_while(|date| *date <= to)
        .filter(|date| !hr_core::is_weekend(*date))
        .collect()
}

fn write_preview_json(action: &str, preview: &WritePreview) -> serde_json::Value {
    serde_json::json!({
        "action": action,
        "executed": preview.executed,
        "summary": preview.summary,
        "url": preview.debug_field("url"),
        "employee_id": preview.debug_field("employee_id"),
        "button": {
            "name": preview.debug_field("button_name"),
            "value": preview.debug_field("button_value"),
        },
        "payload_display": preview.debug_field("payload_display"),
    })
}

fn fill_result_json(date: Date, preview: &WritePreview) -> serde_json::Value {
    let mut value = write_preview_json("fill_day", preview);
    if let serde_json::Value::Object(ref mut object) = value {
        object.insert(
            "date".to_string(),
            serde_json::json!(date.strftime("%Y-%m-%d").to_string()),
        );
    }
    value
}

/// Read back a document the provider saved (0600, directory-aware) so it can also be returned inline.
fn read_saved_document(path: &Path, error_code: &str) -> Result<Vec<u8>, ToolError> {
    fs::read(path).map_err(|e| {
        ToolError::new(
            error_code,
            format!("failed to read {}: {e}", path.display()),
        )
    })
}

/// MCP response for a downloaded PDF. `saved_path` is `None` when only bytes were requested.
fn document_response(
    key: (&str, serde_json::Value),
    saved_path: Option<&Path>,
    bytes: Option<&[u8]>,
    size_bytes: usize,
) -> serde_json::Value {
    let mut body = serde_json::json!({
        key.0: key.1,
        "mime_type": "application/pdf",
        "password_protected": true,
        "size_bytes": size_bytes,
        "path": saved_path.map(|path| path.display().to_string()),
    });
    if let Some(bytes) = bytes {
        body["bytes_base64"] = serde_json::Value::String(STANDARD.encode(bytes));
    }
    body
}

// ---------------------------------------------------------------------------
// Tool implementations
// ---------------------------------------------------------------------------

#[tool_router]
impl ShaonMcpServer {
    #[tool(
        description = "Get attendance calendar for a month. Returns { month, employee_id, days[] } where each day includes date, day_name, entry_time, exit_time, attendance_type, total_hours, has_error, error_message, and source."
    )]
    async fn shaon_status(
        &self,
        Parameters(req): Parameters<MonthParam>,
    ) -> Result<String, String> {
        json_or_error(|| async {
            let month = parse_month(&req.month)?;
            let mut provider = new_provider().await?;
            let cal = provider
                .status_calendar(month)
                .await
                .map_err(ToolError::from)?;

            to_json_value(&build_status_response(&cal))
        })
        .await
    }

    #[tool(
        description = "Get attendance errors for a month. Returns { month, employee_id, error_count, errors[], warnings[] } where each error day includes date, day_name, error_message, fix_params, and fix_params_candidates. A fix_targets_failed warning means that fix_params is unknown."
    )]
    async fn shaon_errors(
        &self,
        Parameters(req): Parameters<MonthParam>,
    ) -> Result<String, String> {
        json_or_error(|| async {
            let month = parse_month(&req.month)?;
            let mut provider = new_provider().await?;
            let overview =
                use_cases::build_overview(&mut provider, month, ZonedDateTime::now().date())
                    .await
                    .map_err(ToolError::from)?;

            to_json_value(&build_errors_response(&overview))
        })
        .await
    }

    #[tool(description = "List available attendance types from the provider cache or live sync.")]
    async fn shaon_types(&self) -> Result<String, String> {
        json_or_error(|| async {
            let mut provider = new_provider().await?;
            let subdomain = provider.client().config().subdomain.clone();
            let types = provider.attendance_types().await.map_err(ToolError::from)?;
            to_json_value(&build_types_response(&subdomain, &types))
        })
        .await
    }

    #[tool(
        description = "Clock in for today. Defaults to dry-run preview unless execute is true. Human-attested write. Only set execute=true after the user has reviewed the dry-run preview and explicitly confirmed submission."
    )]
    async fn shaon_clock_in(
        &self,
        Parameters(req): Parameters<ClockInParam>,
    ) -> Result<String, String> {
        json_or_error(|| async {
            let change = AttendanceChange::clock_in(
                ZonedDateTime::now().date(),
                None,
                parse_time(&req.time)?,
                req.project.clone(),
            );
            let mut provider = new_provider().await?;
            let preview = provider
                .submit_day(&change, write_mode(req.execute.unwrap_or(false)))
                .await
                .map_err(ToolError::from)?;
            Ok(write_preview_json("clock_in", &preview))
        })
        .await
    }

    #[tool(
        description = "Clock out for today. Defaults to dry-run preview unless execute is true. Human-attested write. Only set execute=true after the user has reviewed the dry-run preview and explicitly confirmed submission."
    )]
    async fn shaon_clock_out(
        &self,
        Parameters(req): Parameters<ClockOutParam>,
    ) -> Result<String, String> {
        json_or_error(|| async {
            let change =
                AttendanceChange::clock_out(ZonedDateTime::now().date(), parse_time(&req.time)?);
            let mut provider = new_provider().await?;
            let preview = provider
                .submit_day(&change, write_mode(req.execute.unwrap_or(false)))
                .await
                .map_err(ToolError::from)?;
            Ok(write_preview_json("clock_out", &preview))
        })
        .await
    }

    #[tool(
        description = "Fill attendance for a date range. Defaults to dry-run preview. Skips weekends (Fri/Sat). Returns one full server-generated preview object per processed day so a client can show the dry-run before approval. Human-attested write. Only set execute=true after the user has reviewed the dry-run preview and explicitly confirmed submission."
    )]
    async fn shaon_fill(&self, Parameters(req): Parameters<FillParam>) -> Result<String, String> {
        json_or_error(|| async {
            let execute = req.execute.unwrap_or(false);
            let (from, to) = parse_date_range(&req.from, &req.to)?;
            let hours = (parse_time(&req.entry)?, parse_time(&req.exit)?);
            let mut provider = new_provider().await?;

            let resolved_type =
                use_cases::resolve_attendance_type(&mut provider, req.r#type.as_deref())
                    .await
                    .map_err(ToolError::from)?;

            let dates = fill_dates(from, to);
            let previews = use_cases::fill_range(
                &mut provider,
                from,
                to,
                use_cases::FillRangeOptions {
                    attendance_type_code: resolved_type
                        .as_ref()
                        .map(|resolved| resolved.code.clone()),
                    hours: Some(hours),
                    project: req.project.clone(),
                    include_weekends: false,
                    mode: write_mode(execute),
                },
            )
            .await
            .map_err(ToolError::from)?;

            let results: Vec<serde_json::Value> = dates
                .into_iter()
                .zip(previews.iter())
                .map(|(date, preview)| fill_result_json(date, preview))
                .collect();

            Ok(serde_json::json!({
                "action": "fill",
                "from": req.from,
                "to": req.to,
                "entry": req.entry,
                "exit": req.exit,
                "days_processed": results.len(),
                "execute": execute,
                "results": results,
            }))
        })
        .await
    }

    #[tool(
        description = "Automatically fill all missing days in a month. Defaults to dry-run preview. Skips weekends. Human-attested write. Only set execute=true after the user has reviewed the dry-run preview and explicitly confirmed submission."
    )]
    async fn shaon_auto_fill(
        &self,
        Parameters(req): Parameters<AutoFillParam>,
    ) -> Result<String, String> {
        json_or_error(|| async {
            let execute = req.execute.unwrap_or(false);
            let include_weekends = req.include_weekends.unwrap_or(false);
            let max_days = req
                .max_days
                .unwrap_or(use_cases::DEFAULT_AUTO_FILL_MAX_DAYS);
            let month = parse_month_or_current(req.month.as_deref())?;
            let hours = req.hours.as_deref().map(parse_hours_range).transpose()?;

            if req.r#type.is_none() && hours.is_none() {
                return Err(ToolError::new(
                    "invalid_auto_fill_request",
                    "auto-fill requires type or hours parameter",
                ));
            }
            let mut provider = new_provider().await?;

            let resolved_type =
                use_cases::resolve_attendance_type(&mut provider, req.r#type.as_deref())
                    .await
                    .map_err(ToolError::from)?;
            let cal = provider
                .month_calendar(month)
                .await
                .map_err(ToolError::from)?;
            let result = use_cases::auto_fill(
                &mut provider,
                &cal,
                use_cases::AutoFillOptions {
                    type_code: resolved_type.as_ref().map(|resolved| resolved.code.clone()),
                    type_display: resolved_type
                        .map(|resolved| resolved.display)
                        .unwrap_or_default(),
                    hours,
                    project: req.project.clone(),
                    include_weekends,
                    mode: write_mode(execute),
                    max_days,
                    today: ZonedDateTime::now().date(),
                },
            )
            .await
            .map_err(ToolError::from)?;

            to_json_value(&result)
        })
        .await
    }

    #[tool(
        description = "Resolve a single attendance error day. Auto-detects the provider fix target for the day. Defaults to dry-run preview. Human-attested write. Only set execute=true after the user has reviewed the dry-run preview and explicitly confirmed submission."
    )]
    async fn shaon_resolve(
        &self,
        Parameters(req): Parameters<ResolveParam>,
    ) -> Result<String, String> {
        json_or_error(|| async {
            let date = parse_date(&req.date)?;
            let month = date.first_of_month();
            let hours = req.hours.as_deref().map(parse_hours_range).transpose()?;
            let mut provider = new_provider().await?;
            let type_code =
                use_cases::resolve_attendance_type(&mut provider, req.r#type.as_deref())
                    .await
                    .map_err(ToolError::from)?
                    .map(|resolved| resolved.code);
            let fix_targets = provider.fix_targets(month).await.map_err(ToolError::from)?;
            let target = find_fix_target_for_date(&fix_targets, date)?;
            let preview = use_cases::fix_day(
                &mut provider,
                &target,
                type_code,
                hours,
                req.project.clone(),
                write_mode(req.execute.unwrap_or(false)),
            )
            .await
            .map_err(ToolError::from)?;
            Ok(write_preview_json("resolve", &preview))
        })
        .await
    }

    #[tool(description = "Get salary summary for recent months.")]
    async fn shaon_salary(
        &self,
        Parameters(req): Parameters<SalaryParam>,
    ) -> Result<String, String> {
        json_or_error(|| async {
            let mut provider = new_provider().await?;
            let summary = provider
                .salary_summary(req.months.unwrap_or(DEFAULT_SALARY_MONTHS))
                .await
                .map_err(ToolError::from)?;

            to_json_value(&build_salary_response(&summary))
        })
        .await
    }

    #[tool(
        description = "Download a password-protected payslip PDF. Sensitive payroll document. Prefer output_path for local storage; include_bytes is explicit opt-in because MCP responses may be logged."
    )]
    async fn shaon_payslip_download(
        &self,
        Parameters(req): Parameters<PayslipDownloadParam>,
    ) -> Result<String, String> {
        json_or_error(|| async {
            let month = parse_month_or_previous(req.month.as_deref())?;
            let output_path = req.output_path.as_ref().map(PathBuf::from);
            let include_bytes = req.include_bytes.unwrap_or(false);

            if !include_bytes && output_path.is_none() {
                return Err(ToolError::new(
                    "invalid_payslip_request",
                    "set include_bytes=true or provide output_path",
                ));
            }

            let key = (
                "month",
                serde_json::json!(month.strftime("%Y-%m").to_string()),
            );
            match output_path.as_deref() {
                Some(output) => {
                    let mut provider = new_provider().await?;
                    let download = provider
                        .download_payslip(month, Some(output))
                        .await
                        .map_err(ToolError::from)?;
                    let bytes = include_bytes
                        .then(|| read_saved_document(&download.path, "payslip_read_failed"))
                        .transpose()?;
                    Ok(document_response(
                        key,
                        Some(&download.path),
                        bytes.as_deref(),
                        download.size_bytes,
                    ))
                }
                None => {
                    let mut client = new_provider().await?.into_inner();
                    let bytes = client
                        .password_protected_payslip_bytes(month)
                        .await
                        .map_err(|err| {
                            ToolError::from(HilanProvider::map_error(
                                "payslip_download_failed",
                                err,
                            ))
                        })?;
                    Ok(document_response(key, None, Some(&bytes), bytes.len()))
                }
            }
        })
        .await
    }

    #[tool(
        description = "Download the annual Form 106 tax statement as a password-protected PDF. Sensitive tax document. Prefer output_path for local storage; include_bytes is explicit opt-in because MCP responses may be logged."
    )]
    async fn shaon_form106_download(
        &self,
        Parameters(req): Parameters<Form106DownloadParam>,
    ) -> Result<String, String> {
        json_or_error(|| async {
            let year = req
                .year
                .unwrap_or_else(|| i32::from(ZonedDateTime::now().year()) - 1);
            let output_path = req.output_path.as_ref().map(PathBuf::from);
            let include_bytes = req.include_bytes.unwrap_or(false);

            if !include_bytes && output_path.is_none() {
                return Err(ToolError::new(
                    "invalid_form106_request",
                    "set include_bytes=true or provide output_path",
                ));
            }

            let key = ("year", serde_json::json!(year));
            match output_path.as_deref() {
                Some(output) => {
                    let mut provider = new_provider().await?;
                    let download = provider
                        .download_form106(year, Some(output))
                        .await
                        .map_err(ToolError::from)?;
                    let bytes = include_bytes
                        .then(|| read_saved_document(&download.path, "form106_read_failed"))
                        .transpose()?;
                    Ok(document_response(
                        key,
                        Some(&download.path),
                        bytes.as_deref(),
                        download.size_bytes,
                    ))
                }
                None => {
                    let mut client = new_provider().await?.into_inner();
                    let bytes = client
                        .password_protected_form106_bytes(year)
                        .await
                        .map_err(|err| {
                            ToolError::from(HilanProvider::map_error(
                                "form106_download_failed",
                                err,
                            ))
                        })?;
                    Ok(document_response(key, None, Some(&bytes), bytes.len()))
                }
            }
        })
        .await
    }

    #[tool(description = "Show the analyzed attendance sheet as a stable report table schema.")]
    async fn shaon_sheet(&self) -> Result<String, String> {
        json_or_error(|| async {
            let mut provider = new_provider().await?;
            let table = provider
                .report(ReportSpec::Path(reports::SHEET_REPORT_PATH.to_string()))
                .await
                .map_err(ToolError::from)?;
            to_json_value(&build_report_response("sheet", "sheet", &table))
        })
        .await
    }

    #[tool(description = "Show the attendance correction log as a stable report table schema.")]
    async fn shaon_corrections(&self) -> Result<String, String> {
        json_or_error(|| async {
            let mut provider = new_provider().await?;
            let table = provider
                .report(ReportSpec::Path(
                    reports::CORRECTIONS_REPORT_PATH.to_string(),
                ))
                .await
                .map_err(ToolError::from)?;
            to_json_value(&build_report_response("corrections", "corrections", &table))
        })
        .await
    }

    #[tool(description = "Show absences initial data (attendance symbols and display names).")]
    async fn shaon_absences(&self) -> Result<String, String> {
        json_or_error(|| async {
            let mut provider = new_provider().await?;
            let symbols = use_cases::load_absence_symbols(&mut provider)
                .await
                .map_err(ToolError::from)?;

            to_json_value(&build_absences_response(&symbols))
        })
        .await
    }

    #[tool(
        description = "Get overview for a month. Returns { user, month, summary, attendance_types, error_days, missing_days, suggested_actions, warnings }. missing_days is an array of { date, day_name }. suggested_actions is a tagged union keyed by kind, with action fields at the top level rather than nested under params. fill_missing names the tool that fills only its missing dates; pass its month, and max_days when present, to that tool."
    )]
    async fn shaon_overview(
        &self,
        Parameters(req): Parameters<OverviewParam>,
    ) -> Result<String, String> {
        json_or_error(|| async {
            let month = parse_month_or_current(req.month.as_deref())?;
            let mut provider = new_provider().await?;
            let overview =
                use_cases::build_overview(&mut provider, month, ZonedDateTime::now().date())
                    .await
                    .map_err(ToolError::from)?;

            to_json_value(&build_overview_response(&overview))
        })
        .await
    }
}

#[tool_handler]
impl ServerHandler for ShaonMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("shaon", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "Shaon attendance & payslip server. \
                 Read tools return JSON data. \
                 Write tools (clock_in, clock_out, fill, auto_fill, resolve) default to dry-run; \
                 set execute=true to submit.",
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;

    #[test]
    fn fill_dates_keeps_sunday_and_skips_friday_and_saturday_across_years() {
        assert_eq!(
            fill_dates(date(2026, 12, 31), date(2027, 1, 3)),
            [date(2026, 12, 31), date(2027, 1, 3)],
        );
        assert_eq!(
            fill_dates(date(9999, 12, 30), Date::MAX),
            [date(9999, 12, 30)]
        );
    }

    #[tokio::test]
    async fn failed_tool_call_is_marked_as_an_error() {
        use rmcp::{handler::server::tool::IntoCallToolResult, model::CallToolResponse};

        let response = ShaonMcpServer::new()
            .shaon_payslip_download(Parameters(PayslipDownloadParam {
                month: None,
                output_path: None,
                include_bytes: None,
            }))
            .await
            .into_call_tool_result();

        let Ok(CallToolResponse::Complete(result)) = response else {
            panic!("expected a complete tool result, got {response:?}");
        };
        assert_eq!(result.is_error, Some(true), "{result:?}");
    }

    #[tokio::test]
    async fn a_malformed_time_is_refused_before_the_provider_starts() {
        let server = ShaonMcpServer::new();
        let fill = |entry: &str, exit: &str| FillParam {
            from: "2026-04-05".to_string(),
            to: "2026-04-05".to_string(),
            entry: entry.to_string(),
            exit: exit.to_string(),
            r#type: None,
            project: None,
            execute: None,
        };
        let results = [
            server.shaon_fill(Parameters(fill("9", "18:00"))).await,
            server.shaon_fill(Parameters(fill("09:00", "25:00"))).await,
            server
                .shaon_clock_in(Parameters(ClockInParam {
                    time: "+9:00".to_string(),
                    project: None,
                    execute: None,
                }))
                .await,
            server
                .shaon_clock_out(Parameters(ClockOutParam {
                    time: "18".to_string(),
                    execute: None,
                }))
                .await,
            server
                .shaon_auto_fill(Parameters(AutoFillParam {
                    month: None,
                    r#type: None,
                    hours: Some("9-18:00".to_string()),
                    project: None,
                    include_weekends: None,
                    max_days: None,
                    execute: None,
                }))
                .await,
            server
                .shaon_resolve(Parameters(ResolveParam {
                    date: "2026-04-05".to_string(),
                    r#type: None,
                    hours: Some("09:00-6pm".to_string()),
                    project: None,
                    execute: None,
                }))
                .await,
        ];

        let codes = results.map(|result| {
            let error: serde_json::Value = serde_json::from_str(&result.unwrap_err()).unwrap();
            error["error"]["code"].as_str().unwrap().to_string()
        });
        assert_eq!(codes, ["invalid_time"; 6]);
    }

    #[test]
    fn get_info_reports_shaon_identity() {
        let info = ShaonMcpServer::new().get_info();
        assert_eq!(info.server_info.name, "shaon");
        assert_eq!(info.server_info.version, env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn clock_in_and_clock_out_schemas_separate_project_field() {
        let clock_in = serde_json::to_value(schemars::schema_for!(ClockInParam)).unwrap();
        let clock_out = serde_json::to_value(schemars::schema_for!(ClockOutParam)).unwrap();

        assert!(clock_in["properties"].get("project").is_some());
        assert!(clock_out["properties"].get("project").is_none());
    }
}
