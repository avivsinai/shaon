use jiff::{civil::Date, ToSpan};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

use crate::{
    AbsenceProvider, AbsenceSymbol, AttendanceChange, AttendanceProvider, AttendanceType,
    CalendarDay, FixTarget, MonthCalendar, ProviderError, ReportTable, UserIdentity, WriteMode,
    WritePreview,
};

/// Most days `auto_fill` writes in one run unless the caller raises the limit.
pub const DEFAULT_AUTO_FILL_MAX_DAYS: u32 = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverviewSummary {
    pub total_work_days: u32,
    pub reported: u32,
    pub missing: u32,
    pub errors: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverviewErrorDay {
    pub day: CalendarDay,
    pub fix_targets: Vec<FixTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SuggestedActionPlan {
    FixErrors {
        month: Date,
        count: u32,
        fixable_targets: Vec<FixTarget>,
    },
    FillMissing {
        month: Date,
        dates: Vec<Date>,
        /// The auto-fill limit to pass when `dates` exceeds the default one.
        max_days: Option<u32>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverviewData {
    pub identity: UserIdentity,
    pub month: Date,
    pub calendar: MonthCalendar,
    pub attendance_types: Vec<AttendanceType>,
    pub summary: OverviewSummary,
    pub error_days: Vec<OverviewErrorDay>,
    pub missing_days: Vec<Date>,
    pub suggested_actions: Vec<SuggestedActionPlan>,
    /// Lookups that failed, so an empty part of the overview is unknown, not absent.
    pub warnings: Vec<ProviderError>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAttendanceType {
    pub code: String,
    pub display: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FillRangeOptions {
    pub attendance_type_code: Option<String>,
    pub hours: Option<(String, String)>,
    pub project: Option<String>,
    pub include_weekends: bool,
    /// Also write holidays and the days that have a report or an error. Without it, they are skipped.
    pub replace_reported: bool,
    pub mode: WriteMode,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FillRangeResult {
    pub previews: Vec<WritePreview>,
    /// The days left as they are: holidays, and days that have a report or an error.
    pub skipped: Vec<CalendarDay>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoFillOptions {
    pub type_code: Option<String>,
    pub type_display: String,
    pub hours: Option<(String, String)>,
    pub project: Option<String>,
    pub include_weekends: bool,
    pub mode: WriteMode,
    pub max_days: u32,
    pub today: Date,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AutoFillDayResult {
    pub date: String,
    pub attendance_type: String,
    pub hours: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub status: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SkippedDay {
    pub date: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AutoFillSummary {
    pub total_candidates: u32,
    pub filled: u32,
    pub skipped: u32,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AutoFillResult {
    pub month: String,
    pub mode: String,
    pub attendance_type: String,
    pub filled: Vec<AutoFillDayResult>,
    pub skipped: Vec<SkippedDay>,
    pub summary: AutoFillSummary,
}

pub async fn build_overview<P: AttendanceProvider>(
    provider: &mut P,
    month: Date,
    today: Date,
) -> Result<OverviewData, ProviderError> {
    let identity = provider.identity().await?;
    let calendar = provider.month_calendar(month).await?;
    let mut warnings = Vec::new();
    let attendance_types = items_or_warning(
        provider.attendance_types().await,
        "attendance types",
        &mut warnings,
    )?;
    let fix_targets = items_or_warning(
        provider.fix_targets(month).await,
        "fix targets",
        &mut warnings,
    )?;
    let fix_targets_by_date = group_fix_targets_by_date(fix_targets);

    let is_current_month = month.year() == today.year() && month.month() == today.month();
    let is_past = |day: &CalendarDay| !(is_current_month && day.date > today);

    let error_days: Vec<OverviewErrorDay> = calendar
        .days
        .iter()
        .filter(|day| day.has_error)
        .cloned()
        .map(|day| OverviewErrorDay {
            fix_targets: fix_targets_by_date
                .get(&day.date)
                .cloned()
                .unwrap_or_default(),
            day,
        })
        .collect();

    let missing_days: Vec<Date> = calendar
        .days
        .iter()
        .filter(|day| day.is_work_day() && !day.is_reported() && !day.has_error && is_past(day))
        .map(|day| day.date)
        .collect();

    let total_work_days = calendar
        .days
        .iter()
        .filter(|day| day.is_work_day() && is_past(day))
        .count() as u32;

    let summary = OverviewSummary {
        total_work_days,
        reported: calendar
            .days
            .iter()
            .filter(|day| day.is_work_day() && day.is_reported() && is_past(day))
            .count() as u32,
        missing: missing_days.len() as u32,
        errors: error_days.len() as u32,
    };

    let mut suggested_actions = Vec::new();
    if !error_days.is_empty() {
        let fixable_targets = error_days
            .iter()
            .flat_map(|day| day.fix_targets.iter().cloned())
            .collect();
        suggested_actions.push(SuggestedActionPlan::FixErrors {
            month,
            count: error_days.len() as u32,
            fixable_targets,
        });
    }
    if !missing_days.is_empty() {
        suggested_actions.push(SuggestedActionPlan::FillMissing {
            month,
            dates: missing_days.clone(),
            max_days: Some(summary.missing).filter(|count| *count > DEFAULT_AUTO_FILL_MAX_DAYS),
        });
    }

    Ok(OverviewData {
        identity,
        month,
        calendar,
        attendance_types,
        summary,
        error_days,
        missing_days,
        suggested_actions,
        warnings,
    })
}

fn require_preview_project_id(preview: &WritePreview, date: Date) -> Result<String, ProviderError> {
    preview
        .debug_field("project_id")
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            ProviderError::new(
                "missing_project_id",
                format!(
                    "Preview for {} did not return a resolved project_id.",
                    date.strftime("%Y-%m-%d")
                ),
            )
        })
}

/// Preflight every candidate day with `DryRun` and pin one canonical `project_id`
/// before any `Execute` write. Returns `(effective_project, exact_id_only)`.
async fn preflight_and_pin_project<P: AttendanceProvider>(
    provider: &mut P,
    candidates: &[(Date, AttendanceChange)],
    requested_project: &str,
) -> Result<(String, bool), ProviderError> {
    let mut pinned_id: Option<String> = None;
    for (date, base_change) in candidates {
        let mut preflight_change = base_change.clone();
        if let Some(id) = &pinned_id {
            preflight_change.project = Some(id.clone());
            preflight_change.project_exact_id = true;
        }
        let preview = provider
            .submit_day(&preflight_change, WriteMode::DryRun)
            .await?;
        let resolved_id = require_preview_project_id(&preview, *date)?;
        match &pinned_id {
            None => pinned_id = Some(resolved_id),
            Some(existing) if existing != &resolved_id => {
                return Err(ProviderError::new(
                    "ambiguous_range_project",
                    format!(
                        "Project resolved to '{}' on {} instead of pinned ID '{}'; aborted before writing.",
                        resolved_id,
                        date.strftime("%Y-%m-%d"),
                        existing,
                    ),
                ));
            }
            Some(_) => {}
        }
    }
    match pinned_id {
        Some(id) => Ok((id, true)),
        None => Ok((requested_project.to_string(), false)),
    }
}

/// Split `dates` into the days to write and the days that `auto_fill` would skip too. An error
/// counts, because the month view can hide the stored half of a day that misses its exit.
async fn split_reported_days<P: AttendanceProvider>(
    provider: &mut P,
    dates: Vec<Date>,
) -> Result<(Vec<Date>, Vec<CalendarDay>), ProviderError> {
    let months: BTreeSet<Date> = dates.iter().map(|date| date.first_of_month()).collect();
    let mut calendar = BTreeMap::new();
    for month in months {
        let days = provider.month_calendar(month).await?.days;
        calendar.extend(days.into_iter().map(|day| (day.date, day)));
    }

    let mut unreported = Vec::new();
    let mut reported = Vec::new();
    for date in dates {
        match calendar.remove(&date) {
            Some(day) if day.has_error || day.is_reported() || is_day_partial(&day) => {
                reported.push(day)
            }
            Some(_) => unreported.push(date),
            None => {
                return Err(ProviderError::new(
                    "calendar_day_missing",
                    format!(
                        "The calendar does not list {date}, so it is not known whether the day has a report. Nothing was written. With --replace-reported (MCP replace_reported), the preview shows what each day replaces."
                    ),
                ))
            }
        }
    }
    Ok((unreported, reported))
}

pub async fn fill_range<P: AttendanceProvider>(
    provider: &mut P,
    from: Date,
    to: Date,
    options: FillRangeOptions,
) -> Result<FillRangeResult, ProviderError> {
    if from > to {
        return Err(ProviderError::new(
            "invalid_fill_range",
            "--from must be before or equal to --to",
        ));
    }

    if options.attendance_type_code.is_none() && options.hours.is_none() {
        return Err(ProviderError::new(
            "invalid_fill_request",
            "fill requires at least one of attendance_type_code or hours",
        ));
    }

    let dates: Vec<Date> = from
        .series(1.day())
        .take_while(|date| *date <= to)
        .filter(|current| options.include_weekends || !crate::is_weekend(*current))
        .collect();
    let (dates, skipped) = if options.replace_reported {
        (dates, Vec::new())
    } else {
        split_reported_days(provider, dates).await?
    };

    if matches!(options.mode, WriteMode::DryRun) && options.project.is_some() {
        let mut previews = Vec::new();
        let mut pinned_id: Option<String> = None;
        for current in dates {
            let (project, exact) = match &pinned_id {
                Some(id) => (Some(id.clone()), true),
                None => (options.project.clone(), false),
            };
            let change = fill_change(
                current,
                options.attendance_type_code.clone(),
                options.hours.clone(),
                project,
                exact,
            );
            let preview = provider.submit_day(&change, WriteMode::DryRun).await?;
            let resolved_id = require_preview_project_id(&preview, current)?;
            match &pinned_id {
                None => pinned_id = Some(resolved_id),
                Some(existing) if existing != &resolved_id => {
                    return Err(ProviderError::new(
                        "ambiguous_range_project",
                        format!(
                            "Project resolved to '{}' on {} instead of pinned ID '{}'; aborted before writing.",
                            resolved_id,
                            current.strftime("%Y-%m-%d"),
                            existing,
                        ),
                    ));
                }
                Some(_) => {}
            }
            previews.push(preview);
        }
        return Ok(FillRangeResult { previews, skipped });
    }

    let (effective_project, exact_id_only) = match (options.mode, options.project.as_deref()) {
        (WriteMode::Execute, Some(requested)) => {
            let candidates: Vec<(Date, AttendanceChange)> = dates
                .iter()
                .map(|date| {
                    (
                        *date,
                        fill_change(
                            *date,
                            options.attendance_type_code.clone(),
                            options.hours.clone(),
                            Some(requested.to_string()),
                            false,
                        ),
                    )
                })
                .collect();
            let (pinned, exact) =
                preflight_and_pin_project(provider, &candidates, requested).await?;
            (Some(pinned), exact)
        }
        _ => (options.project.clone(), false),
    };

    let mut previews = Vec::new();
    let mut committed_days = Vec::new();
    for current in dates {
        let change = fill_change(
            current,
            options.attendance_type_code.clone(),
            options.hours.clone(),
            effective_project.clone(),
            exact_id_only,
        );
        match provider.submit_day(&change, options.mode).await {
            Ok(preview) => {
                if matches!(options.mode, WriteMode::Execute) {
                    committed_days.push(current.strftime("%Y-%m-%d").to_string());
                }
                previews.push(preview);
            }
            Err(err)
                if matches!(options.mode, WriteMode::Execute) && !committed_days.is_empty() =>
            {
                let failed_date = current.strftime("%Y-%m-%d").to_string();
                return Err(ProviderError::new(
                    err.code.clone(),
                    format!(
                        "{} (already committed {} day(s): {}; failed on {})",
                        err.message,
                        committed_days.len(),
                        committed_days.join(", "),
                        failed_date
                    ),
                )
                .retryable(err.retryable)
                .with_details(serde_json::json!({
                    "completed_days": committed_days,
                    "failed_date": failed_date,
                    "source_code": err.code,
                    "source_message": err.message,
                    "source_details": err.details,
                })));
            }
            Err(err) => return Err(err),
        }
    }

    Ok(FillRangeResult { previews, skipped })
}

pub async fn fix_day<P: AttendanceProvider>(
    provider: &mut P,
    target: &FixTarget,
    attendance_type_code: Option<String>,
    hours: Option<(String, String)>,
    project: Option<String>,
    mode: WriteMode,
) -> Result<WritePreview, ProviderError> {
    if attendance_type_code.is_none() && hours.is_none() {
        return Err(ProviderError::new(
            "invalid_fix_request",
            "fix requires at least one of attendance_type_code or hours",
        ));
    }

    let (entry_time, exit_time, clear_entry, clear_exit) = match hours {
        Some((entry, exit)) => (Some(entry), Some(exit), false, false),
        None => (None, None, false, false),
    };

    let change = AttendanceChange {
        date: target.date,
        attendance_type_code,
        use_default_attendance_type: false,
        entry_time,
        exit_time,
        comment: None,
        project,
        project_exact_id: false,
        clear_entry,
        clear_exit,
        clear_comment: false,
    };

    provider.fix_day(target, &change, mode).await
}

pub async fn auto_fill<P: AttendanceProvider>(
    provider: &mut P,
    calendar: &MonthCalendar,
    options: AutoFillOptions,
) -> Result<AutoFillResult, ProviderError> {
    let hours_display = options
        .hours
        .as_ref()
        .map(|(entry, exit)| format!("{entry}-{exit}"));
    let mut candidates = Vec::new();
    let mut skipped = Vec::new();

    for day in &calendar.days {
        let date_str = day.date.strftime("%Y-%m-%d").to_string();
        let day_label = day.date.strftime("%a").to_string();
        let date_display = format!("{date_str} {day_label}");

        if day.date > options.today {
            skipped.push(SkippedDay {
                date: date_display,
                reason: "future".to_string(),
            });
            continue;
        }
        if day.has_error {
            skipped.push(SkippedDay {
                date: date_display,
                reason: "has_error".to_string(),
            });
            continue;
        }
        if day.is_reported() && !is_day_partial(day) {
            skipped.push(SkippedDay {
                date: date_display,
                reason: "already_filled".to_string(),
            });
            continue;
        }
        if is_day_partial(day) {
            skipped.push(SkippedDay {
                date: date_display,
                reason: "partial_data".to_string(),
            });
            continue;
        }
        if !options.include_weekends && crate::is_weekend(day.date) {
            skipped.push(SkippedDay {
                date: date_display,
                reason: "weekend".to_string(),
            });
            continue;
        }

        candidates.push((date_display, auto_fill_change(day.date, &options)));
    }

    let candidate_count = candidates.len() as u32;
    if matches!(options.mode, WriteMode::Execute) && candidate_count > options.max_days {
        return Err(ProviderError::new(
            "auto_fill_limit_exceeded",
            format!(
                "{candidate_count} days exceeds safety limit of {}",
                options.max_days
            ),
        ));
    }

    let (pinned_project, exact_id_only) = match (options.mode, options.project.as_deref()) {
        (WriteMode::Execute, Some(requested)) => {
            let preflight_candidates: Vec<(Date, AttendanceChange)> = candidates
                .iter()
                .map(|(_, change)| (change.date, change.clone()))
                .collect();
            let (pinned, exact) =
                preflight_and_pin_project(provider, &preflight_candidates, requested).await?;
            (Some(pinned), exact)
        }
        _ => (options.project.clone(), false),
    };

    let mut filled: Vec<AutoFillDayResult> = Vec::new();
    let mut dry_run_pinned_id: Option<String> = None;
    for (date, base_change) in &candidates {
        let mut change = base_change.clone();
        if exact_id_only {
            change.project = pinned_project.clone();
            change.project_exact_id = true;
        } else if matches!(options.mode, WriteMode::DryRun) {
            if let Some(id) = &dry_run_pinned_id {
                change.project = Some(id.clone());
                change.project_exact_id = true;
            }
        }
        let (status, error, resolved_project) = if matches!(options.mode, WriteMode::Execute) {
            match provider.submit_day(&change, WriteMode::Execute).await {
                Ok(preview) => (
                    "success".to_string(),
                    None,
                    preview
                        .debug_field("project")
                        .map(str::to_string)
                        .or_else(|| options.project.clone()),
                ),
                Err(mut err)
                    if err.code == "two_factor_required"
                        || err.code == "attendance_submit_outcome_unknown" =>
                {
                    let is_unknown_save = err.code == "attendance_submit_outcome_unknown";
                    let stopped_before_date = if is_unknown_save {
                        candidates
                            .iter()
                            .position(|(candidate, _)| candidate == date)
                            .and_then(|index| candidates.get(index + 1))
                            .map(|(next, _)| next.clone())
                    } else {
                        Some(date.clone())
                    };
                    let stop_error = err.to_string();
                    let unknown_day = is_unknown_save.then(|| AutoFillDayResult {
                        date: date.clone(),
                        attendance_type: options.type_display.clone(),
                        hours: hours_display.clone(),
                        project: options.project.clone(),
                        status: "failed".to_string(),
                        error: Some(stop_error.clone()),
                    });
                    if !filled.is_empty() || is_unknown_save {
                        let completed_days: Vec<&AutoFillDayResult> = filled
                            .iter()
                            .filter(|day| day.status == "success")
                            .collect();
                        let failed_days: Vec<&AutoFillDayResult> = filled
                            .iter()
                            .filter(|day| day.status == "failed")
                            .chain(unknown_day.as_ref())
                            .collect();

                        let mut progress_parts = Vec::new();
                        if !completed_days.is_empty() {
                            let completed_dates: Vec<&str> =
                                completed_days.iter().map(|day| day.date.as_str()).collect();
                            progress_parts.push(format!(
                                "already submitting {} day(s): {}",
                                completed_dates.len(),
                                completed_dates.join(", ")
                            ));
                        }
                        if !failed_days.is_empty() {
                            let failed_summaries: Vec<String> = failed_days
                                .iter()
                                .map(|day| match day.error.as_deref() {
                                    // The message already starts with this error.
                                    Some(error) if error != stop_error => {
                                        format!("{} ({error})", day.date)
                                    }
                                    _ => day.date.clone(),
                                })
                                .collect();
                            progress_parts.push(format!(
                                "{} failed day(s): {}",
                                failed_summaries.len(),
                                failed_summaries.join(", ")
                            ));
                        }
                        if !progress_parts.is_empty() {
                            err.message = format!(
                                "{} Stopped before {} after {}.",
                                err.message,
                                stopped_before_date
                                    .as_deref()
                                    .unwrap_or("the remaining days"),
                                progress_parts.join(" and "),
                            );
                        }

                        let completed_json =
                            serde_json::to_value(&completed_days).unwrap_or_default();
                        let failed_json = serde_json::to_value(&failed_days).unwrap_or_default();
                        match &mut err.details {
                            Some(serde_json::Value::Object(map)) => {
                                map.insert("completed_days".to_string(), completed_json);
                                map.insert("failed_days".to_string(), failed_json);
                                map.insert(
                                    "stopped_before_date".to_string(),
                                    serde_json::to_value(stopped_before_date).unwrap_or_default(),
                                );
                            }
                            _ => {
                                err.details = Some(serde_json::json!({
                                    "completed_days": completed_json,
                                    "failed_days": failed_json,
                                    "stopped_before_date": stopped_before_date,
                                }));
                            }
                        }
                    }
                    return Err(err);
                }
                Err(err) => (
                    "failed".to_string(),
                    Some(err.to_string()),
                    options.project.clone(),
                ),
            }
        } else if options.project.is_some() {
            // Validate project resolution during dry-run preview, pinning the
            // first day's project ID so preview matches `--execute` behavior.
            let preview = provider.submit_day(&change, WriteMode::DryRun).await?;
            let resolved_id = require_preview_project_id(&preview, change.date)?;
            match &dry_run_pinned_id {
                None => dry_run_pinned_id = Some(resolved_id),
                Some(existing) if existing != &resolved_id => {
                    return Err(ProviderError::new(
                        "ambiguous_range_project",
                        format!(
                            "Project resolved to '{}' on {} instead of pinned ID '{}'; aborted before writing.",
                            resolved_id,
                            change.date.strftime("%Y-%m-%d"),
                            existing,
                        ),
                    ));
                }
                Some(_) => {}
            }
            let resolved = preview
                .debug_field("project")
                .map(str::to_string)
                .or_else(|| options.project.clone());
            ("would_fill".to_string(), None, resolved)
        } else {
            ("would_fill".to_string(), None, None)
        };

        filled.push(AutoFillDayResult {
            date: date.clone(),
            attendance_type: options.type_display.clone(),
            hours: hours_display.clone(),
            project: resolved_project,
            status,
            error,
        });
    }

    let (failed_days, completed_days): (Vec<_>, Vec<_>) =
        filled.iter().partition(|day| day.status == "failed");
    if !failed_days.is_empty() {
        let failures: Vec<String> = failed_days
            .iter()
            .map(|day| {
                format!(
                    "{} ({})",
                    day.date,
                    day.error.as_deref().unwrap_or_default()
                )
            })
            .collect();
        let saved: Vec<&str> = completed_days.iter().map(|day| day.date.as_str()).collect();
        return Err(ProviderError::new(
            "auto_fill_days_failed",
            format!(
                "{} of {candidate_count} day(s) were not saved: {}. Saved {} day(s): [{}].",
                failed_days.len(),
                failures.join(", "),
                saved.len(),
                saved.join(", "),
            ),
        )
        .with_details(serde_json::json!({
            "completed_days": completed_days,
            "failed_days": failed_days,
        })));
    }
    let filled_count = filled.len() as u32;
    let skipped_count = skipped.len() as u32;

    Ok(AutoFillResult {
        month: calendar.month.strftime("%Y-%m").to_string(),
        mode: if matches!(options.mode, WriteMode::Execute) {
            "executed".to_string()
        } else {
            "dry_run".to_string()
        },
        attendance_type: options.type_display,
        filled,
        skipped,
        summary: AutoFillSummary {
            total_candidates: candidate_count,
            filled: filled_count,
            skipped: skipped_count,
        },
    })
}

pub async fn resolve_attendance_type<P: AttendanceProvider>(
    provider: &mut P,
    requested: Option<&str>,
) -> Result<Option<ResolvedAttendanceType>, ProviderError> {
    let Some(requested) = requested else {
        return Ok(None);
    };

    let requested_lower = requested.to_lowercase();
    let types = provider.attendance_types().await?;
    types
        .iter()
        .find(|attendance_type| {
            // `name_he` is empty when Hilan gives no Hebrew name; an empty request must not match it.
            !requested.is_empty()
                && (attendance_type.code.to_lowercase() == requested_lower
                    || attendance_type.name_he.to_lowercase() == requested_lower
                    || attendance_type
                        .name_en
                        .as_deref()
                        .is_some_and(|name| name.to_lowercase() == requested_lower))
        })
        .map(|attendance_type| ResolvedAttendanceType {
            display: attendance_type
                .name_en
                .clone()
                .unwrap_or_else(|| attendance_type.name_he.clone()),
            code: attendance_type.code.clone(),
        })
        .ok_or_else(|| {
            ProviderError::new(
                "unknown_attendance_type",
                format!(
                    "Unknown attendance type '{requested}'. {}",
                    format_attendance_types(&types)
                ),
            )
        })
        .map(Some)
}

pub async fn describe_attendance_types<P: AttendanceProvider>(
    provider: &mut P,
) -> Result<String, ProviderError> {
    Ok(format_attendance_types(&provider.attendance_types().await?))
}

fn format_attendance_types(types: &[AttendanceType]) -> String {
    if types.is_empty() {
        return "No attendance types available.".to_string();
    }

    let mut out = String::from("Available attendance types:\n");
    for attendance_type in types {
        let en = attendance_type
            .name_en
            .as_deref()
            .map(|name| format!(" ({name})"))
            .unwrap_or_default();
        out.push_str(&format!(
            "  {} -- {}{}\n",
            attendance_type.code, attendance_type.name_he, en
        ));
    }
    out
}

pub fn error_days(calendar: &MonthCalendar) -> Vec<&CalendarDay> {
    calendar.days.iter().filter(|day| day.has_error).collect()
}

pub fn print_error_days(calendar: &MonthCalendar) {
    let error_days = error_days(calendar);
    if error_days.is_empty() {
        println!("No attendance errors found.");
        return;
    }

    println!(
        "Attendance errors for {} ({}): {} day(s)",
        calendar.month.strftime("%Y-%m"),
        calendar.employee_id,
        error_days.len()
    );
    println!();

    let date_w = 10;
    let day_w = 5;
    let msg_w = 40;

    println!(
        "{:<date_w$}  {:<day_w$}  {:<msg_w$}",
        "Date", "Day", "Error",
    );
    println!("{:-<date_w$}  {:-<day_w$}  {:-<msg_w$}", "", "", "",);

    for day in error_days {
        let msg = day.error_message.as_deref().unwrap_or("missing report");
        println!(
            "{:<date_w$}  {:<day_w$}  {:<msg_w$}",
            day.date.strftime("%Y-%m-%d"),
            day.day_name,
            msg,
        );
    }
}

pub fn print_auto_fill(result: &AutoFillResult) {
    let mode_tag = if result.mode == "dry_run" {
        " [DRY RUN]"
    } else {
        ""
    };
    println!("Auto-fill {}{}", result.month, mode_tag);
    println!();

    for day in &result.filled {
        let hours_part = day
            .hours
            .as_deref()
            .map(|hours| format!(" {hours}"))
            .unwrap_or_default();
        let project_part = day
            .project
            .as_deref()
            .map(|project| format!(" (project: {project})"))
            .unwrap_or_default();
        let status_part = match day.status.as_str() {
            "would_fill" => " [would fill]".to_string(),
            "success" => " [filled]".to_string(),
            other => format!(" [{other}]"),
        };
        println!(
            "  {} \u{2014} {}{}{}{}",
            day.date, day.attendance_type, hours_part, project_part, status_part
        );
    }

    if result
        .skipped
        .iter()
        .any(|day| day.reason == "partial_data")
    {
        println!();
        println!("Skipped (partial data):");
        for day in result
            .skipped
            .iter()
            .filter(|day| day.reason == "partial_data")
        {
            println!("  {} \u{2014} skipped (partial data)", day.date);
        }
    }

    println!();
    if result.mode == "dry_run" {
        println!(
            "Summary: {} days to fill, {} skipped",
            result.summary.total_candidates, result.summary.skipped,
        );
        println!("Run with --execute to submit.");
    } else {
        println!(
            "Summary: {} filled, {} skipped",
            result.summary.filled, result.summary.skipped,
        );
    }
}

pub fn print_calendar(calendar: &MonthCalendar) {
    println!(
        "Attendance for {} (employee {})",
        calendar.month.strftime("%Y-%m"),
        calendar.employee_id
    );
    println!();

    let date_w = 10;
    let day_w = 5;
    let entry_w = 5;
    let exit_w = 5;
    let type_w = 15;
    let hours_w = 5;
    let status_w = 6;

    println!(
        "{:<date_w$}  {:<day_w$}  {:<entry_w$}  {:<exit_w$}  {:<type_w$}  {:<hours_w$}  {:<status_w$}",
        "Date", "Day", "Entry", "Exit", "Type", "Hours", "Status",
    );
    println!(
        "{:-<date_w$}  {:-<day_w$}  {:-<entry_w$}  {:-<exit_w$}  {:-<type_w$}  {:-<hours_w$}  {:-<status_w$}",
        "", "", "", "", "", "", "",
    );

    for day in &calendar.days {
        let entry = day.entry_time.as_deref().unwrap_or("-");
        let exit = day.exit_time.as_deref().unwrap_or("-");
        let attendance_type = display_attendance_label(day);
        let hours = day.total_hours.as_deref().unwrap_or("-");
        let status = if day.has_error {
            "x"
        } else if day.is_auto_filled() {
            "auto"
        } else if day.is_reported() {
            "ok"
        } else {
            "?"
        };

        println!(
            "{:<date_w$}  {:<day_w$}  {:<entry_w$}  {:<exit_w$}  {:<type_w$}  {:<hours_w$}  {:<status_w$}",
            day.date.strftime("%Y-%m-%d"),
            day.day_name,
            entry,
            exit,
            attendance_type,
            hours,
            status,
        );
    }

    let total = calendar.days.iter().filter(|day| day.is_work_day()).count();
    let errors = calendar
        .days
        .iter()
        .filter(|day| day.is_work_day() && day.has_error)
        .count();
    let reported = calendar
        .days
        .iter()
        .filter(|day| day.is_work_day() && day.is_reported())
        .count();
    let missing = calendar
        .days
        .iter()
        .filter(|day| day.is_work_day() && !day.has_error && !day.is_reported())
        .count();

    println!();
    println!("{total} work days: {reported} reported, {errors} errors, {missing} missing");
}

pub fn display_attendance_label(day: &CalendarDay) -> String {
    match day.source {
        crate::AttendanceSource::SystemAutoFill => day
            .attendance_type
            .as_deref()
            .map(|kind| format!("{kind} (auto)"))
            .unwrap_or_else(|| "auto".to_string()),
        crate::AttendanceSource::Holiday => day
            .attendance_type
            .clone()
            .unwrap_or_else(|| "holiday".to_string()),
        _ => day
            .attendance_type
            .clone()
            .unwrap_or_else(|| "-".to_string()),
    }
}

pub fn print_attendance_types(types: &[AttendanceType]) {
    if types.is_empty() {
        println!("No attendance types found.");
        return;
    }

    let code_w = types
        .iter()
        .map(|item| item.code.len())
        .max()
        .unwrap_or(4)
        .max(4);
    let he_w = types
        .iter()
        .map(|item| item.name_he.len())
        .max()
        .unwrap_or(6)
        .max(6);
    let en_w = types
        .iter()
        .map(|item| item.name_en.as_deref().map_or(0, str::len))
        .max()
        .unwrap_or(7)
        .max(7);

    println!(
        "{:<code_w$}  {:<he_w$}  {:<en_w$}",
        "Code", "Hebrew", "English",
    );
    println!("{:-<code_w$}  {:-<he_w$}  {:-<en_w$}", "", "", "",);
    for item in types {
        println!(
            "{:<code_w$}  {:<he_w$}  {:<en_w$}",
            item.code,
            item.name_he,
            item.name_en.as_deref().unwrap_or(""),
        );
    }
}

pub fn print_absence_symbols(symbols: &[AbsenceSymbol]) {
    if symbols.is_empty() {
        println!("No absence symbols found.");
        return;
    }

    println!("{:<6}  {:<20}  Display", "ID", "Name");
    println!("{:-<6}  {:-<20}  {:-<30}", "", "", "");
    for symbol in symbols {
        println!(
            "{:<6}  {:<20}  {}",
            symbol.id,
            symbol.name,
            symbol.display_name.as_deref().unwrap_or(""),
        );
    }
}

pub fn print_report_table(table: &ReportTable) {
    if table.headers.is_empty() && table.rows.is_empty() {
        println!("(empty report - no data rows found)");
        return;
    }

    let col_count = table
        .headers
        .len()
        .max(table.rows.iter().map(|row| row.len()).max().unwrap_or(0));

    if col_count == 0 {
        println!("(empty report - no columns found)");
        return;
    }

    let mut widths = vec![0usize; col_count];
    for (index, header) in table.headers.iter().enumerate() {
        widths[index] = widths[index].max(header.chars().count());
    }
    for row in &table.rows {
        for (index, cell) in row.iter().enumerate() {
            if index < col_count {
                widths[index] = widths[index].max(cell.chars().count());
            }
        }
    }
    for width in &mut widths {
        *width = (*width).clamp(2, 40);
    }

    if !table.headers.is_empty() {
        let header_line: Vec<String> = (0..col_count)
            .map(|index| {
                let value = table.headers.get(index).map(String::as_str).unwrap_or("");
                pad_or_truncate(value, widths[index])
            })
            .collect();
        println!("{}", header_line.join("  "));

        let separator: Vec<String> = widths.iter().map(|width| "-".repeat(*width)).collect();
        println!("{}", separator.join("  "));
    }

    for row in &table.rows {
        let line: Vec<String> = (0..col_count)
            .map(|index| {
                let value = row.get(index).map(String::as_str).unwrap_or("");
                pad_or_truncate(value, widths[index])
            })
            .collect();
        println!("{}", line.join("  "));
    }

    println!("\n({} rows)", table.rows.len());
}

pub async fn load_absence_symbols<P: AbsenceProvider>(
    provider: &mut P,
) -> Result<Vec<AbsenceSymbol>, ProviderError> {
    provider.absence_symbols().await
}

fn pad_or_truncate(value: &str, width: usize) -> String {
    let truncated: String = value.chars().take(width).collect();
    format!("{truncated:<width$}")
}

/// Continue without the items when their lookup fails, and warn about it. Two-factor stops.
fn items_or_warning<T>(
    lookup: Result<Vec<T>, ProviderError>,
    what: &str,
    warnings: &mut Vec<ProviderError>,
) -> Result<Vec<T>, ProviderError> {
    lookup.or_else(|mut err| {
        if err.code == "two_factor_required" {
            return Err(err);
        }
        err.message = format!("could not look up the {what}: {}", err.message);
        warnings.push(err);
        Ok(Vec::new())
    })
}

fn group_fix_targets_by_date(fix_targets: Vec<FixTarget>) -> BTreeMap<Date, Vec<FixTarget>> {
    let mut by_date = BTreeMap::new();
    for target in fix_targets {
        by_date
            .entry(target.date)
            .or_insert_with(Vec::new)
            .push(target);
    }
    by_date
}

fn fill_change(
    date: Date,
    attendance_type_code: Option<String>,
    hours: Option<(String, String)>,
    project: Option<String>,
    project_exact_id: bool,
) -> AttendanceChange {
    let (entry_time, exit_time, clear_entry, clear_exit) = match hours {
        Some((entry, exit)) => (Some(entry), Some(exit), false, false),
        None => (None, None, true, true),
    };

    AttendanceChange {
        date,
        use_default_attendance_type: attendance_type_code.is_none() && entry_time.is_some(),
        attendance_type_code,
        entry_time,
        exit_time,
        comment: None,
        project,
        project_exact_id,
        clear_entry,
        clear_exit,
        clear_comment: true,
    }
}

fn auto_fill_change(date: Date, options: &AutoFillOptions) -> AttendanceChange {
    let (entry_time, exit_time, clear_entry, clear_exit) = match &options.hours {
        Some((entry, exit)) => (Some(entry.clone()), Some(exit.clone()), false, false),
        None => (None, None, true, true),
    };

    AttendanceChange {
        date,
        use_default_attendance_type: options.type_code.is_none() && entry_time.is_some(),
        attendance_type_code: options.type_code.clone(),
        entry_time,
        exit_time,
        comment: None,
        project: options.project.clone(),
        project_exact_id: false,
        clear_entry,
        clear_exit,
        clear_comment: true,
    }
}

fn is_day_partial(day: &CalendarDay) -> bool {
    !day.is_auto_filled() && day.entry_time.is_some() != day.exit_time.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AttendanceSource;
    use std::collections::BTreeMap;

    fn sample_target(date: Date, report_id: &str, error_type: &str) -> FixTarget {
        FixTarget {
            date,
            issue_kind: None,
            provider_ref: format!("{report_id}:{error_type}"),
            metadata: BTreeMap::from([
                ("report_id".to_string(), report_id.to_string()),
                ("error_type".to_string(), error_type.to_string()),
            ]),
        }
    }

    #[test]
    fn group_fix_targets_by_date_preserves_multiple_targets_for_same_day() {
        let date = Date::new(2026, 4, 10).unwrap();
        let grouped = group_fix_targets_by_date(vec![
            sample_target(date, "report-1", "63"),
            sample_target(date, "report-2", "18"),
        ]);

        let targets = grouped.get(&date).expect("targets for date");
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].provider_ref, "report-1:63");
        assert_eq!(targets[1].provider_ref, "report-2:18");
    }

    #[test]
    fn build_overview_preserves_all_fix_targets_on_error_day() {
        let date = Date::new(2026, 4, 10).unwrap();
        let calendar = MonthCalendar {
            month: date.first_of_month(),
            employee_id: "123".to_string(),
            days: vec![CalendarDay {
                date,
                day_name: "Sun".to_string(),
                has_error: true,
                error_message: Some("missing report".to_string()),
                entry_time: None,
                exit_time: None,
                attendance_type: None,
                total_hours: None,
                source: AttendanceSource::Unreported,
            }],
        };
        let fix_targets_by_date = group_fix_targets_by_date(vec![
            sample_target(date, "report-1", "63"),
            sample_target(date, "report-2", "18"),
        ]);

        let error_days: Vec<OverviewErrorDay> = calendar
            .days
            .iter()
            .filter(|day| day.has_error)
            .cloned()
            .map(|day| OverviewErrorDay {
                fix_targets: fix_targets_by_date
                    .get(&day.date)
                    .cloned()
                    .unwrap_or_default(),
                day,
            })
            .collect();

        assert_eq!(error_days.len(), 1);
        assert_eq!(error_days[0].fix_targets.len(), 2);
    }
}
