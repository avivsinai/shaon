//! What the CLI and the MCP server share: argument parsing and JSON responses.

use jiff::{ToSpan, ZonedDateTime};
use serde::Serialize;
use std::collections::BTreeSet;

use crate::{
    use_cases, AbsenceSymbol, AttendanceSource, AttendanceType, CalendarDay, Date, FixTarget,
    MonthCalendar, ProviderError, ReportTable, SalarySummary, WriteDay, WriteMode, WritePreview,
};

/// Months that the salary summary shows unless the caller asks for another number.
pub const DEFAULT_SALARY_MONTHS: u32 = 2;

pub fn parse_date(value: &str) -> Result<Date, ProviderError> {
    Date::strptime("%Y-%m-%d", value)
        .map_err(|e| ProviderError::new("invalid_date", format!("invalid date '{value}': {e}")))
}

pub fn parse_date_range(from: &str, to: &str) -> Result<(Date, Date), ProviderError> {
    let (from, to) = (parse_date(from)?, parse_date(to)?);
    if from > to {
        return Err(ProviderError::new(
            "invalid_fill_range",
            "the start date must be before or equal to the end date",
        ));
    }
    Ok((from, to))
}

pub fn parse_month(value: &str) -> Result<Date, ProviderError> {
    Date::strptime("%Y-%m-%d", format!("{value}-01"))
        .map_err(|e| ProviderError::new("invalid_month", format!("invalid month '{value}': {e}")))
}

pub fn parse_month_or_current(value: Option<&str>) -> Result<Date, ProviderError> {
    match value {
        Some(value) => parse_month(value),
        None => Ok(ZonedDateTime::now().date().first_of_month()),
    }
}

pub fn parse_month_or_previous(value: Option<&str>) -> Result<Date, ProviderError> {
    match value {
        Some(value) => parse_month(value),
        None => ZonedDateTime::now()
            .date()
            .first_of_month()
            .checked_sub(1.month())
            .map_err(|e| ProviderError::new("invalid_month", format!("previous month: {e}"))),
    }
}

/// Whether `value` is a time of day in HH:MM format. Hilan also shows `9:07`.
pub fn is_time_pattern(value: &str) -> bool {
    let part = |part: &str, limit: u32| {
        part.len() <= 2
            && part.bytes().all(|byte| byte.is_ascii_digit())
            && part.parse::<u32>().is_ok_and(|number| number < limit)
    };
    value
        .split_once(':')
        .is_some_and(|(hour, minute)| part(hour, 24) && minute.len() == 2 && part(minute, 60))
}

pub fn parse_time(value: &str) -> Result<String, ProviderError> {
    if !is_time_pattern(value) {
        return Err(ProviderError::new(
            "invalid_time",
            format!("invalid time '{value}': use HH:MM format"),
        ));
    }
    Ok(value.to_string())
}

pub fn parse_hours_range(value: &str) -> Result<(String, String), ProviderError> {
    let (entry, exit) = value.split_once('-').ok_or_else(|| {
        ProviderError::new(
            "invalid_hours",
            format!("invalid hours '{value}': use HH:MM-HH:MM format"),
        )
    })?;
    Ok((parse_time(entry)?, parse_time(exit)?))
}

#[derive(Serialize)]
pub struct OverviewResponse {
    pub user: OverviewUser,
    pub month: String,
    pub summary: OverviewSummary,
    pub attendance_types: Vec<AttendanceType>,
    pub error_days: Vec<ErrorDay>,
    pub missing_days: Vec<MissingDay>,
    pub suggested_actions: Vec<SuggestedAction>,
    pub warnings: Vec<ProviderError>,
}

#[derive(Serialize)]
pub struct StatusResponse {
    pub month: String,
    pub employee_id: String,
    pub days: Vec<StatusDay>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct StatusDay {
    pub date: String,
    pub day_name: String,
    pub has_error: bool,
    pub error_message: Option<String>,
    pub entry_time: Option<String>,
    pub exit_time: Option<String>,
    pub attendance_type: Option<String>,
    pub total_hours: Option<String>,
    pub source: AttendanceSource,
}

#[derive(Serialize)]
pub struct OverviewUser {
    pub user_id: String,
    pub employee_id: String,
    pub name: String,
    pub is_manager: bool,
}

#[derive(Serialize)]
pub struct OverviewSummary {
    pub total_work_days: u32,
    pub reported: u32,
    pub missing: u32,
    pub errors: u32,
}

#[derive(Serialize)]
pub struct ErrorDay {
    pub date: String,
    pub day_name: String,
    pub error_message: String,
    pub fix_params: Option<ErrorFixParams>,
    pub fix_params_candidates: Vec<ErrorFixParams>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ErrorFixParams {
    pub report_id: String,
    pub error_type: String,
}

#[derive(Serialize)]
pub struct ErrorsResponse {
    pub month: String,
    pub employee_id: String,
    pub error_count: usize,
    pub errors: Vec<ErrorDay>,
    pub warnings: Vec<ProviderError>,
}

#[derive(Serialize)]
pub struct TypesResponse {
    pub subdomain: String,
    pub types: Vec<AttendanceType>,
}

#[derive(Serialize)]
pub struct AbsencesResponse {
    pub symbol_count: usize,
    pub symbols: Vec<AbsenceSymbol>,
}

#[derive(Serialize)]
pub struct SalaryResponse {
    pub label: String,
    pub entries: Vec<SalaryEntryResponse>,
    pub percent_diff: Option<f64>,
}

#[derive(Serialize)]
pub struct SalaryEntryResponse {
    pub month: String,
    pub amount: u64,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct MissingDay {
    pub date: String,
    pub day_name: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct FixableDay {
    pub date: String,
    pub report_id: String,
    pub error_type: String,
}

/// Structured suggested actions as a tagged union, not an untyped `params` bag.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SuggestedAction {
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
        tool: String,
        month: String,
        count: u32,
        dates: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_days: Option<u32>,
    },
}

#[derive(Serialize)]
pub struct ReportResponse {
    pub report: ReportMetadata,
    pub column_count: usize,
    pub row_count: usize,
    pub columns: Vec<ReportColumn>,
    pub rows: Vec<ReportRow>,
}

#[derive(Serialize)]
pub struct ReportMetadata {
    pub kind: String,
    pub requested: String,
    pub provider_name: String,
}

#[derive(Serialize)]
pub struct ReportColumn {
    pub index: usize,
    pub name: String,
}

#[derive(Serialize)]
pub struct ReportRow {
    pub index: usize,
    pub cells: Vec<String>,
}

/// One row of facts for each day of a write, in a preview and after the write.
#[derive(Serialize)]
pub struct WriteResponse<'a> {
    pub action: &'a str,
    pub mode: &'static str,
    pub executed: bool,
    pub employee_id: Option<&'a str>,
    pub days: Vec<&'a WriteDay>,
    /// The days that a range left as they are: holidays, and days that have a report or an error.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<StatusDay>,
    /// The raw provider requests, only when the caller asks for them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_debug: Option<Vec<&'a serde_json::Value>>,
}

pub fn build_write_response<'a>(
    action: &'a str,
    mode: WriteMode,
    previews: &'a [WritePreview],
    skipped: &[CalendarDay],
    with_provider_debug: bool,
) -> WriteResponse<'a> {
    WriteResponse {
        action,
        mode: if mode.should_execute() {
            "executed"
        } else {
            "dry_run"
        },
        executed: mode.should_execute() && previews.iter().all(|preview| preview.executed),
        employee_id: previews
            .first()
            .and_then(|preview| preview.debug_field("employee_id")),
        days: previews.iter().map(|preview| &preview.day).collect(),
        skipped: skipped.iter().map(status_day_from_calendar_day).collect(),
        provider_debug: with_provider_debug.then(|| {
            previews
                .iter()
                .filter_map(|preview| preview.provider_debug.as_ref())
                .collect()
        }),
    }
}

pub fn find_fix_target_for_date(
    fix_targets: &[FixTarget],
    date: Date,
) -> Result<FixTarget, ProviderError> {
    let mut matches = fix_targets.iter().filter(|target| target.date == date);
    let day = date.strftime("%Y-%m-%d");
    let inspect = format!(
        "Inspect `shaon attendance errors --month {}` or shaon_errors",
        date.strftime("%Y-%m")
    );

    match (matches.next(), matches.next()) {
        (Some(target), None) => Ok(target.clone()),
        (Some(_), Some(_)) => Err(ProviderError::new(
            "multiple_fix_targets",
            format!("Found multiple fix targets for {day}. {inspect} and retry."),
        )),
        _ => Err(ProviderError::new(
            "fix_target_not_found",
            format!(
                "No fix target found for {day}. {inspect} first and confirm the day is still fixable."
            ),
        )),
    }
}

pub fn build_errors_response(overview: &use_cases::OverviewData) -> ErrorsResponse {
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

pub fn build_status_response(calendar: &MonthCalendar) -> StatusResponse {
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

pub fn build_types_response(subdomain: &str, types: &[AttendanceType]) -> TypesResponse {
    TypesResponse {
        subdomain: subdomain.to_string(),
        types: types.to_vec(),
    }
}

pub fn build_absences_response(symbols: &[AbsenceSymbol]) -> AbsencesResponse {
    AbsencesResponse {
        symbol_count: symbols.len(),
        symbols: symbols.to_vec(),
    }
}

pub fn build_salary_response(summary: &SalarySummary) -> SalaryResponse {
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

pub fn build_overview_response(overview: &use_cases::OverviewData) -> OverviewResponse {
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
        user: OverviewUser {
            user_id: overview.identity.user_id.clone(),
            employee_id: overview.identity.employee_id.clone(),
            name: overview.identity.display_name.clone(),
            is_manager: overview.identity.is_manager,
        },
        month: overview.month.strftime("%Y-%m").to_string(),
        summary: OverviewSummary {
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

fn status_day_from_calendar_day(day: &CalendarDay) -> StatusDay {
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

fn missing_day_from_calendar_day(day: &CalendarDay) -> MissingDay {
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
                tool: "shaon_auto_fill".to_string(),
                month,
                count: dates.len() as u32,
                dates: dates
                    .iter()
                    .map(|date| date.strftime("%Y-%m-%d").to_string())
                    .collect(),
                max_days: *max_days,
            }
        }
    }
}

pub fn build_report_response(kind: &str, requested: &str, table: &ReportTable) -> ReportResponse {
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

fn error_fix_params_from_target(target: &FixTarget) -> Option<ErrorFixParams> {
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

fn error_fix_params_candidates(targets: &[FixTarget]) -> Vec<ErrorFixParams> {
    targets
        .iter()
        .filter_map(error_fix_params_from_target)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SalaryEntry, UserIdentity};
    use jiff::civil::date;
    use std::collections::BTreeMap;

    #[test]
    fn date_arguments_keep_leap_days_and_reject_invalid_dates() {
        assert_eq!(parse_date("2024-2-29").unwrap(), date(2024, 2, 29));
        assert_eq!(parse_month("2024-02").unwrap(), date(2024, 2, 1));
        assert_eq!(parse_date("2025-02-29").unwrap_err().code, "invalid_date");
        assert_eq!(parse_month("2024-13").unwrap_err().code, "invalid_month");
    }

    #[test]
    fn a_time_needs_two_minute_digits() {
        assert_eq!(parse_time("9:05"), Ok("9:05".to_string()));
        assert_eq!(
            parse_time("9:5").map_err(|err| err.code),
            Err("invalid_time".into())
        );
    }

    #[test]
    fn an_executed_write_without_days_agrees_with_its_mode() {
        let response = build_write_response("fill", WriteMode::Execute, &[], &[], false);

        assert_eq!((response.mode, response.executed), ("executed", true));
    }

    #[test]
    fn a_write_response_has_the_raw_request_only_when_asked() {
        let previews = [WritePreview {
            executed: false,
            summary: "dry run".to_string(),
            day: WriteDay {
                date: date(2026, 4, 9),
                replaces: Some(Vec::new()),
                ..Default::default()
            },
            provider_debug: Some(
                serde_json::json!({"employee_id": "123", "payload_display": "__VIEWSTATE = x"}),
            ),
        }];
        let response = |verbose| {
            serde_json::to_value(build_write_response(
                "fill",
                WriteMode::DryRun,
                &previews,
                &[],
                verbose,
            ))
            .unwrap()
        };

        assert_eq!(
            response(false),
            serde_json::json!({
                "action": "fill",
                "mode": "dry_run",
                "executed": false,
                "employee_id": "123",
                "days": [{
                    "date": "2026-04-09",
                    "attendance_type_code": null,
                    "attendance_type": null,
                    "entry_time": null,
                    "exit_time": null,
                    "project": null,
                    "replaces": [],
                }],
            })
        );
        assert_eq!(
            response(true)["provider_debug"][0]["payload_display"],
            "__VIEWSTATE = x"
        );
    }

    fn sample_overview(targets: Vec<FixTarget>) -> use_cases::OverviewData {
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
    fn find_fix_target_for_date_returns_the_matching_target() {
        let target = FixTarget {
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
            FixTarget {
                date,
                issue_kind: Some("missing_report".to_string()),
                provider_ref: "report-1:63".to_string(),
                metadata: BTreeMap::from([
                    ("report_id".to_string(), "report-1".to_string()),
                    ("error_type".to_string(), "63".to_string()),
                ]),
            },
            FixTarget {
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
            FixTarget {
                date,
                issue_kind: Some("missing_report".to_string()),
                provider_ref: "report-1:63".to_string(),
                metadata: BTreeMap::from([
                    ("report_id".to_string(), "report-1".to_string()),
                    ("error_type".to_string(), "63".to_string()),
                ]),
            },
            FixTarget {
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
        let overview = sample_overview(vec![FixTarget {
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
        assert_eq!(value["suggested_actions"][1]["tool"], "shaon_auto_fill");
        assert_eq!(value["suggested_actions"][1]["month"], "2026-04");
        assert_eq!(value["suggested_actions"][1]["dates"][0], "2026-04-09");
    }

    #[test]
    fn build_types_and_absences_responses_keep_their_envelopes() {
        let types = vec![AttendanceType {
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
}
