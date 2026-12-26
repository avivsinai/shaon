use std::collections::{btree_map::Entry, BTreeMap};
use std::sync::LazyLock;

use anyhow::{anyhow, bail, Context, Result};
use hr_core::{
    frontend::is_time_pattern, AttendanceChange, AttendanceSource, CalendarDay, MonthCalendar,
    ReplaceAction, ReplacedReport, WriteDay,
};
use jiff::{
    civil::{date, Date},
    Timestamp,
};
use scraper::{ElementRef, Html, Selector};
use serde::{Deserialize, Serialize};

use crate::client::{
    format_form_fields_for_display, shift_month, HilanClient, WriteOutcomeUnknown,
    WRITE_OUTCOME_UNKNOWN,
};

// Pre-compiled scraper selectors. Building a Selector allocates, so cache the
// constant-string ones at module scope to keep hot parsing paths allocation-free.
static DAY_CELL_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("td[Days]").expect("valid selector"));
static DAY_NUM_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("tr.dayImageNumberContainer td.dTS").expect("valid selector"));
static CAL_MESSAGE_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("td.calendarMessageCell .cDM").expect("valid selector"));
static CAL_ICON_SEL: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse("td.imageContainerStyle span.calendarIcon").expect("valid selector")
});
static REPORT_DAY_ROW_SEL: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse(r#"tr[id*="_RG_Days_"][id$="_row_0"]"#).expect("valid selector")
});
static REPORT_DATE_CELL_SEL: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse(r#"td[id*="cellOf_ReportDate_row_"]"#).expect("valid selector")
});
static TABLE_CELL_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("td").expect("valid selector"));
static INPUT_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("input").expect("valid selector"));
static SELECT_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("select").expect("valid selector"));
static OPTION_SELECTED_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("option[selected]").expect("valid selector"));
static OPTION_ANY_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("option").expect("valid selector"));
#[cfg(test)]
static ROW_0_TOP_CELL_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse(r#"tr[id$="_row_0"] > td"#).expect("valid selector"));

/// Default attendance type labels synthesized by the parser.
const LABEL_WORK_DAY: &str = "work day";
const LABEL_VACATION: &str = "vacation";
const EMPTY_OBJECT_ID: &str = "00000000-0000-0000-0000-000000000000";

/// Hilan calendar-row form field name fragments. The actual form field
/// names embed these as `{prefix}$cellOf_{FRAGMENT}_row_0_0${FRAGMENT}_row_0_0`,
/// and the detail-row parser matches them against `name`/`id` attributes.
const FIELD_MANUAL_ENTRY: &str = "ManualEntry_EmployeeReports";
const FIELD_MANUAL_EXIT: &str = "ManualExit_EmployeeReports";
const FIELD_MANUAL_TOTAL: &str = "ManualTotal_EmployeeReports";
const FIELD_COMMENT: &str = "Comment_EmployeeReports";
const FIELD_SYMBOL: &str = "Symbol.SymbolId_EmployeeReports";
const FIELD_COMPLETION: &str = "CompletionToStandard_EmployeeReports";
const FIELD_PROJECT: &str = "Project.ProjectForView_EmployeeReports";
const CONFLICTING_REPORT_MESSAGE_FRAGMENT: &str = "קיים דיווח";
const CALENDAR_BROWSER_FIELDS: &[&str] = &[
    "DisableTimeout",
    "H-XSRF-Token",
    "Time",
    "__EVENTARGUMENT",
    "__EVENTTARGET",
    "__LASTFOCUS",
    "__VIEWSTATE",
    "__VIEWSTATEGENERATOR",
    "__calendarSelectedDays",
    "ctl00$DummyAutoCompleteText",
    "ctl00$DummyAutoComplete_Value",
    "ctl00$mp$Strip$ACESearch_Value",
    "ctl00$mp$Strip$blSaveList",
    "ctl00$mp$Strip$hCurrentItemId",
    "ctl00$mp$Strip$hSelectedIds",
    "ctl00$mp$Strip$txtSearch",
    "ctl00$mp$currentMonth",
    "ctl00$mp$scriptBox",
    "ctl00$datePickerTmp$jdatePicker",
    "ctl00_datePickerTmp_State",
];
const ERROR_WIZARD_BROWSER_FIELDS: &[&str] = &[
    "DisableTimeout",
    "H-XSRF-Token",
    "Time",
    "__EVENTARGUMENT",
    "__EVENTTARGET",
    "__VIEWSTATE",
    "__VIEWSTATEGENERATOR",
    "ctl00$DummyAutoCompleteText",
    "ctl00$DummyAutoComplete_Value",
    "ctl00$mp$ScriptBox",
    "ctl00$datePickerTmp$jdatePicker",
    "ctl00_datePickerTmp_State",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubmitPage {
    Calendar,
    ErrorWizard,
}

#[derive(Debug, Clone)]
pub(crate) struct CalendarSubmitContext {
    pub url: String,
    pub date: Date,
    pub employee_id: String,
    pub fields: BTreeMap<String, String>,
    pub reports: Vec<CalendarExistingReport>,
    pub picker_rows: std::collections::BTreeSet<String>,
    pub reports_verified: bool,
    pub type_names: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CalendarExistingReport {
    pub object_id: String,
    pub employee_id: u32,
    pub row_name: String,
    pub symbol_code: Option<String>,
    pub symbol_name: Option<String>,
    pub is_absence: bool,
    pub report_date_iso_utc: String,
    pub is_range: bool,
    pub entry_time: Option<String>,
    pub exit_time: Option<String>,
    pub project_id: Option<String>,
}

// A row slot is reusable. Confirm the DOM control values against the unique
// server record for the selected day before treating a save as committed.
fn parse_saved_grid_values(
    html: &str,
    employee_id: &str,
    date: Date,
    row_name: &str,
) -> Result<(ParsedCalendarReportRow, CalendarExistingReport)> {
    let rows = parse_calendar_report_rows_from_dom(html, employee_id, date)?;
    let mut matches = rows
        .iter()
        .filter(|row| extract_request_row_name(&row.row_name) == row_name);
    let row = matches
        .next()
        .context("saved calendar row missing")?
        .clone();
    if matches.next().is_some() || row.symbol_code.is_none() {
        bail!("saved calendar row is ambiguous or lacks a type");
    }
    let (reports, verified) = pair_calendar_reports(html, date, rows)?;
    if !verified {
        bail!("could not verify the saved calendar grid");
    }
    let report = reports
        .into_iter()
        .find(|report| report.row_name == row.row_name)
        .context("missing server record for saved calendar row")?;
    Ok((row, report))
}

fn verify_saved_calendar_row(
    html: &str,
    employee_id: &str,
    short_employee_id: u32,
    row_name: &str,
    object_id: &str,
    submit: &AttendanceChange,
    project_id: Option<&str>,
) -> Result<Option<String>> {
    let (row, report) = parse_saved_grid_values(html, employee_id, submit.date, row_name)?;
    if report.employee_id != short_employee_id
        || report.object_id.trim().is_empty()
        || report.object_id == EMPTY_OBJECT_ID
        || (object_id != EMPTY_OBJECT_ID && report.object_id != object_id)
    {
        bail!(
            "Hilan did not confirm the saved calendar record for {}",
            submit.date
        );
    }
    if effective_type_code(submit).is_some_and(|code| row.symbol_code.as_deref() != Some(code)) {
        bail!(
            "Hilan did not confirm the requested attendance type for {}",
            submit.date
        );
    }
    if project_id.is_some_and(|id| row.project_id.as_deref() != Some(id)) {
        bail!(
            "Hilan did not confirm the requested project for {}",
            submit.date
        );
    }
    let time_matches = |requested: Option<&str>, clear: bool, saved: Option<&str>| {
        if let Some(requested) = requested {
            normalized_time(Some(requested))
                .is_some_and(|time| normalized_time(saved).as_ref() == Some(&time))
        } else {
            !clear || saved == Some("")
        }
    };
    if !time_matches(
        submit.entry_time.as_deref(),
        submit.clear_entry,
        row.entry_time.as_deref(),
    ) || !time_matches(
        submit.exit_time.as_deref(),
        submit.clear_exit,
        row.exit_time.as_deref(),
    ) {
        bail!(
            "Hilan did not confirm the requested times for {}",
            submit.date
        );
    }
    Ok(row.project_id)
}

fn normalized_time(value: Option<&str>) -> Option<String> {
    let value = value?;
    let mut parts = value.trim().split(':');
    let hour = parts.next()?.parse::<u8>().ok()?;
    let minute = parts.next()?.parse::<u8>().ok()?;
    if hour > 23 || minute > 59 || parts.next().is_some_and(|s| s.parse::<u8>().is_err()) {
        return None;
    }
    Some(format!("{hour:02}:{minute:02}"))
}

#[derive(Debug, Clone)]
struct ParsedCalendarReportRow {
    row_name: String,
    entry_time: Option<String>,
    exit_time: Option<String>,
    project_id: Option<String>,
    project_is_empty: bool,
    time_cells_empty: bool,
    symbol_code: Option<String>,
    symbol_name: Option<String>,
    is_absence: bool,
    symbol_explicitly_selected: bool,
    symbol_from_cell: bool,
    matches_target_scope: bool,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
struct RowDataSymbol {
    #[serde(rename = "First")]
    first: Option<String>,
    #[serde(rename = "Second")]
    second: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
struct RowDataEntry {
    #[serde(rename = "ID")]
    id: String,
    #[serde(rename = "EmployeeId")]
    employee_id: u32,
    #[serde(rename = "ReportDate")]
    report_date: String,
    #[serde(rename = "FromDate")]
    from_date: Option<String>,
    #[serde(rename = "IsRange")]
    is_range: bool,
    #[serde(rename = "IsReportDeleted")]
    is_report_deleted: bool,
    #[serde(rename = "Symbol")]
    symbol: Option<RowDataSymbol>,
}

fn browser_field_allowlist(page: SubmitPage) -> &'static [&'static str] {
    match page {
        SubmitPage::Calendar => CALENDAR_BROWSER_FIELDS,
        SubmitPage::ErrorWizard => ERROR_WIZARD_BROWSER_FIELDS,
    }
}

fn retain_browser_fields(replay_fields: &mut BTreeMap<String, String>, allowlist: &[&str]) {
    replay_fields.retain(|key, _| allowlist.contains(&key.as_str()));
}

/// Keywords that indicate an attendance type in calendar cells.
///
/// Shared between `try_parse_day_row` and `parse_calendar_grid` to
/// avoid drift between the two code paths.
pub(crate) const TYPE_KEYWORDS: &[&str] = &[
    "work day",
    "work from home",
    "vacation",
    "sickness",
    "d off",
    "day off",
    "reserve",
    "mourning",
    "course",
    "work abroad",
    "conference",
    "offsite",
    "parental",
    "יום עבודה",
    "עבודה מהבית",
    "עבודה",
    "חופשה",
    "מחלה",
];

/// The type code to post: the requested one, or a work day when only hours are reported.
fn effective_type_code(submit: &AttendanceChange) -> Option<&str> {
    submit
        .attendance_type_code
        .as_deref()
        .or(submit.use_default_attendance_type.then_some("0"))
}

#[derive(Debug, Serialize)]
pub struct SubmitPreview {
    pub url: String,
    pub button_name: String,
    pub button_value: String,
    pub employee_id: String,
    pub payload_display: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_project_id: Option<String>,
    pub executed: bool,
    pub day: WriteDay,
}

/// Fetch and parse the attendance calendar for a given month.
pub async fn read_calendar(client: &mut HilanClient, month: Date) -> Result<MonthCalendar> {
    read_calendar_with_fields(client, month)
        .await
        .map(|(calendar, _, _)| calendar)
}

async fn read_calendar_with_fields(
    client: &mut HilanClient,
    month: Date,
) -> Result<(MonthCalendar, BTreeMap<String, String>, bool)> {
    let url = format!(
        "{}/Hilannetv2/Attendance/calendarpage.aspx?isOnSelf=true",
        client.base_url
    );

    let (html, fields) = client
        .get_aspx_form(&url)
        .await
        .context("read attendance calendar page")?;
    let (html, fields) = load_month_page(client, &url, html, fields, month).await?;

    // Extract employee_id from hidden field
    let employee_id = fields
        .iter()
        .find(|(k, _)| k.contains("hCurrentItemId"))
        .map(|(_, v)| v.clone())
        .unwrap_or_default();

    if employee_id.is_empty() {
        return Err(anyhow!(
            "Could not find employee ID (hCurrentItemId) on calendar page"
        ));
    }

    let mut days = parse_calendar_html(&html, month)?;
    let mut can_batch = true;
    // Check if the parsed days have actual attendance data (not just day numbers
    // from the mini calendar). The mini calendar returns 30 days with no types,
    // times, or errors — just blank CalendarDay entries.
    let has_real_data = days.iter().any(|d| {
        d.entry_time.is_some()
            || d.exit_time.is_some()
            || d.total_hours.is_some()
            || d.attendance_type.is_some()
            || d.has_error
    });
    if !has_real_data {
        tracing::debug!(
            "Calendar page has {} day(s) but no attendance data for {}; trying async postback for full grid",
            days.len(),
            month.strftime("%Y-%m")
        );
        // The calendar grid lazy-loads via ASP.NET UpdatePanel. The RefreshPeriod
        // button is inside an UpdatePanel with ChildrenAsTriggers=true, so clicking
        // it triggers an async postback. The delta response contains the full grid.
        match load_full_grid_async(client, &url, &fields, month).await {
            Ok(async_days) if !async_days.is_empty() => {
                can_batch = false;
                days = async_days;
            }
            Ok(_) => {
                can_batch = false;
                tracing::debug!(
                    "async postback returned no days, falling back to day-by-day probe"
                );
                days = probe_month_days(client, &url, &fields, month).await?;
            }
            Err(e) => {
                can_batch = false;
                if e.chain()
                    .any(|cause| cause.is::<crate::client::TwoFactorRequiredError>())
                {
                    return Err(e);
                }
                tracing::debug!("async postback failed: {e}, falling back to day-by-day probe");
                days = probe_month_days(client, &url, &fields, month).await?;
            }
        }
    }
    tracing::debug!(
        "Parsed {} calendar days for {} (employee {})",
        days.len(),
        month.strftime("%Y-%m"),
        employee_id
    );

    Ok((
        MonthCalendar {
            month,
            employee_id,
            days,
        },
        fields,
        can_batch,
    ))
}

async fn load_month_page(
    client: &mut HilanClient,
    url: &str,
    mut html: String,
    mut fields: BTreeMap<String, String>,
    requested_month: Date,
) -> Result<(String, BTreeMap<String, String>)> {
    let requested_month = requested_month.first_of_month();
    let mut current_month = displayed_month(&fields)?;

    if current_month == requested_month {
        return Ok((html, fields));
    }

    let month_value = month_field_value(requested_month);
    let selected_day = calendar_selected_day_value(requested_month);

    // First try the most direct path: set the hidden month field and submit the
    // standard period refresh. This is not constrained by the visible month list
    // window, so it can jump to months beyond the +/-12 range shown in the UI.
    match client
        .post_aspx_form(
            url,
            &fields,
            &[
                ("__calendarSelectedDays", selected_day.as_str()),
                ("ctl00$mp$currentMonth", month_value.as_str()),
            ],
            "ctl00$mp$RefreshPeriod",
            "דיווח תקופתי",
            true,
        )
        .await
    {
        Ok(new_html) => {
            let new_fields = crate::client::parse_aspx_form_fields(&new_html);
            if let Ok(displayed) = displayed_month(&new_fields) {
                if displayed == requested_month {
                    tracing::debug!(
                        "direct month refresh to {} succeeded",
                        requested_month.strftime("%Y-%m")
                    );
                    return Ok((new_html, new_fields));
                }
                tracing::debug!(
                    "direct month refresh landed on {} instead of {}; trying other navigation paths",
                    displayed.strftime("%Y-%m"),
                    requested_month.strftime("%Y-%m")
                );
                html = new_html;
                fields = new_fields;
                current_month = displayed;
            }
        }
        Err(err) => {
            if err
                .chain()
                .any(|cause| cause.is::<crate::client::TwoFactorRequiredError>())
            {
                return Err(err);
            }
            tracing::debug!(
                "direct month refresh to {} failed: {err}",
                requested_month.strftime("%Y-%m")
            );
        }
    }

    // Next try the dropdown month-change event. This works when the target month
    // is present in Hilan's visible month-list window and is still a single POST.
    match client
        .post_aspx_event(
            url,
            &fields,
            &[
                ("__calendarSelectedDays", selected_day.as_str()),
                ("ctl00$mp$currentMonth", month_value.as_str()),
            ],
            "ctl00$mp$calendar_monthChanged",
            &month_value,
            true,
        )
        .await
    {
        Ok(new_html) => {
            let new_fields = crate::client::parse_aspx_form_fields(&new_html);
            if let Ok(displayed) = displayed_month(&new_fields) {
                if displayed == requested_month {
                    tracing::debug!(
                        "direct dropdown jump to {} succeeded",
                        requested_month.strftime("%Y-%m")
                    );
                    return Ok((new_html, new_fields));
                }
                tracing::debug!(
                    "direct dropdown jump landed on {} instead of {}; falling back to step-by-step",
                    displayed.strftime("%Y-%m"),
                    requested_month.strftime("%Y-%m")
                );
                // Use the jumped page as starting point if it moved closer.
                html = new_html;
                fields = new_fields;
                current_month = displayed;
            }
        }
        Err(err) => {
            if err
                .chain()
                .any(|cause| cause.is::<crate::client::TwoFactorRequiredError>())
            {
                return Err(err);
            }
            tracing::debug!(
                "direct dropdown jump to {} failed: {err}",
                requested_month.strftime("%Y-%m")
            );
        }
    }

    // Step-by-step fallback (or finish remaining distance after partial jump)
    const MAX_NAV_STEPS: u32 = 24;
    let mut nav_step = 0u32;
    while current_month != requested_month {
        nav_step += 1;
        if nav_step > MAX_NAV_STEPS {
            return Err(anyhow!(
                "calendar navigation exceeded {MAX_NAV_STEPS} steps (stuck at {})",
                current_month.strftime("%Y-%m")
            ));
        }
        let go_forward = current_month < requested_month;
        let next_month = shift_month(current_month, if go_forward { 1 } else { -1 })?;
        let selected_day = calendar_selected_day_value(next_month);
        let month_value = month_field_value(next_month);
        let event_target = if go_forward {
            "ctl00_mp_calendar_next"
        } else {
            "ctl00_mp_calendar_prev"
        };

        html = client
            .post_aspx_event(
                url,
                &fields,
                &[
                    ("__calendarSelectedDays", selected_day.as_str()),
                    ("ctl00$mp$currentMonth", month_value.as_str()),
                ],
                event_target,
                "",
                true,
            )
            .await
            .with_context(|| {
                format!(
                    "navigate attendance calendar from {} to {}",
                    current_month.strftime("%Y-%m"),
                    next_month.strftime("%Y-%m")
                )
            })?;
        fields = crate::client::parse_aspx_form_fields(&html);
        dump_debug_html(&format!("nav-{}", next_month.strftime("%Y-%m")), &html);
        let displayed = displayed_month(&fields)?;
        if displayed == current_month {
            return Err(anyhow!(
                "calendar navigation via {} did not change displayed month from {}",
                event_target,
                current_month.strftime("%Y-%m")
            ));
        }
        current_month = displayed;
    }

    Ok((html, fields))
}

/// Try to load the full calendar grid via ASP.NET async postback.
///
/// The calendar page uses UpdatePanel for the grid. RefreshPeriod (period view)
/// is inside an UpdatePanel with ChildrenAsTriggers=true, meaning the browser
/// sends it as an async postback. The response is in ASP.NET delta format with
/// the full grid HTML embedded in the updatePanel entries.
async fn load_full_grid_async(
    client: &mut HilanClient,
    url: &str,
    fields: &BTreeMap<String, String>,
    month: Date,
) -> Result<Vec<CalendarDay>> {
    let month_value = month_field_value(month);

    let delta = client
        .post_aspx_async(
            url,
            fields,
            &[
                ("ctl00$mp$currentMonth", month_value.as_str()),
                ("ctl00$mp$RefreshPeriod", "דיווח תקופתי"),
            ],
            "ctl00$ms",
            "ctl00$mp$RefreshPeriod",
        )
        .await
        .context("async postback for RefreshPeriod")?;

    dump_debug_html(&format!("async-{}", month.strftime("%Y-%m")), &delta);

    // If the response looks like full HTML (not delta), try parsing it directly
    if delta.contains("<html") || delta.contains("<!DOCTYPE") {
        return parse_calendar_html(&delta, month);
    }

    // Parse delta once and search for grid content
    let entries = crate::client::parse_aspx_delta(&delta);
    tracing::debug!(
        "async postback delta has {} entries: {:?}",
        entries.len(),
        entries.keys().collect::<Vec<_>>()
    );

    // First pass: check panels with known grid IDs
    for ((entry_type, entry_id), content) in &entries {
        if entry_type == "updatePanel"
            && (entry_id.contains("upGrid") || entry_id.contains("reportsGrid_bodyUpdate"))
        {
            let panel_days = parse_calendar_html(content, month)?;
            if !panel_days.is_empty() {
                return Ok(panel_days);
            }
        }
    }
    // Fallback: scan all updatePanel content for row data
    for ((entry_type, _), content) in &entries {
        if entry_type == "updatePanel" && content.contains("row_") {
            let panel_days = parse_calendar_html(content, month)?;
            if !panel_days.is_empty() {
                return Ok(panel_days);
            }
        }
    }

    Ok(Vec::new())
}

async fn probe_month_days(
    client: &mut HilanClient,
    url: &str,
    fields: &BTreeMap<String, String>,
    month: Date,
) -> Result<Vec<CalendarDay>> {
    let month = month.first_of_month();
    let mut fields = fields.clone();
    let mut days = Vec::with_capacity(month.days_in_month() as usize);

    for day_num in 1..=month.days_in_month() {
        let date = Date::new(month.year(), month.month(), day_num).with_context(|| {
            format!("invalid date while probing month: {month} + day {day_num}")
        })?;
        let selected_day = calendar_selected_day_value(date);
        let month_value = month_field_value(date);
        let html = client
            .post_aspx_form(
                url,
                &fields,
                &[
                    ("__calendarSelectedDays", selected_day.as_str()),
                    ("ctl00$mp$currentMonth", month_value.as_str()),
                ],
                "ctl00$mp$RefreshSelectedDays",
                "ימים נבחרים",
                true, // read-only navigation, safe to retry
            )
            .await
            .with_context(|| {
                format!("load attendance details for {}", date.strftime("%Y-%m-%d"))
            })?;
        fields = crate::client::parse_aspx_form_fields(&html);

        if day_num <= 3 {
            dump_debug_html(
                &format!("probe-{}-{:02}", month.strftime("%Y-%m"), day_num),
                &html,
            );
        }
        let parsed_day = parse_calendar_html(&html, month)?
            .into_iter()
            .find(|candidate| candidate.date == date)
            .unwrap_or_else(|| blank_calendar_day(date));
        days.push(parsed_day);
    }

    Ok(days)
}

pub async fn read_status_calendar(client: &mut HilanClient, month: Date) -> Result<MonthCalendar> {
    let (mut calendar, fields, can_batch) = read_calendar_with_fields(client, month).await?;
    if !can_batch {
        return Ok(calendar);
    }
    let selected_days: Vec<String> = calendar
        .days
        .iter()
        .filter(|day| day.total_hours.is_some() && day.source == AttendanceSource::UserReported)
        .map(|day| calendar_selected_day_value(day.date))
        .collect();
    if selected_days.is_empty() {
        return Ok(calendar);
    }

    let url = format!(
        "{}/Hilannetv2/Attendance/calendarpage.aspx?isOnSelf=true",
        client.base_url
    );
    let selected = format!(",{}", selected_days.join(","));
    let response = match client
        .post_aspx_async_event_write(
            &url,
            &fields,
            &[
                ("__calendarSelectedDays", selected.as_str()),
                ("ctl00$mp$currentMonth", month_field_value(month).as_str()),
                ("ctl00$mp$RefreshSelectedDays", "ימים נבחרים"),
            ],
            "ctl00$ms",
            "ctl00$mp$upBtns|ctl00$mp$RefreshSelectedDays",
            "",
            "",
            false,
        )
        .await
    {
        Ok(response) => response,
        Err(_) => {
            tracing::warn!(
                "optional attendance detail lookup failed; entry and exit times left empty"
            );
            return Ok(calendar);
        }
    };
    let entries = crate::client::parse_aspx_delta(&response);
    let html = entries
        .into_iter()
        .filter(|((entry_type, _), content)| {
            entry_type == "updatePanel" && content.contains("row_")
        })
        .map(|(_, content)| content)
        .collect::<Vec<_>>()
        .join("\n");
    merge_status_details(&mut calendar, &html);
    Ok(calendar)
}

fn merge_status_details(calendar: &mut MonthCalendar, html: &str) {
    let document = Html::parse_document(html);
    let row_selector = Selector::parse("tr").expect("valid table row selector");
    for day in calendar
        .days
        .iter_mut()
        .filter(|day| day.total_hours.is_some() && day.source == AttendanceSource::UserReported)
    {
        let day_prefix = day_field_prefix(&calendar.employee_id, day.date);
        let outer_prefix = format!("{}_row_", day_prefix.replace('$', "_"));
        let expected_date = format!("{:02}/{:02}", day.date.day(), day.date.month());
        let mut pairs = Vec::new();
        let mut invalid = false;
        for row in document.select(&row_selector) {
            let Some(outer_index) = row
                .value()
                .attr("id")
                .and_then(|id| id.strip_prefix(&outer_prefix))
                .filter(|index| index.parse::<u32>().is_ok())
            else {
                continue;
            };
            let date_suffix = format!("cellOf_ReportDate_row_{outer_index}");
            let date_cells = row
                .children()
                .filter_map(ElementRef::wrap)
                .filter(|cell| {
                    cell.value().name() == "td"
                        && cell
                            .value()
                            .attr("id")
                            .is_some_and(|id| id.ends_with(&date_suffix))
                })
                .collect::<Vec<_>>();
            if date_cells.len() != 1 {
                invalid = true;
                continue;
            }
            if date_cells[0]
                .value()
                .attr("ov")
                .is_none_or(|value| value.split_whitespace().next() != Some(&expected_date))
            {
                continue;
            }
            let entry_marker = format!("$cellOf_{FIELD_MANUAL_ENTRY}_row_{outer_index}_");
            for input in row.select(&INPUT_SEL) {
                let Some(name) = input.value().attr("name") else {
                    invalid = true;
                    continue;
                };
                let Some(start) = name.find(&entry_marker) else {
                    continue;
                };
                let start = start + entry_marker.len();
                let Some(report_index) = name[start..]
                    .split('$')
                    .next()
                    .filter(|index| index.parse::<u32>().is_ok())
                else {
                    invalid = true;
                    continue;
                };
                let report = format!("row_{outer_index}_{report_index}");
                if name != calendar_row_field(&day_prefix, FIELD_MANUAL_ENTRY, &report) {
                    invalid = true;
                    continue;
                }
                let exit_name = calendar_row_field(&day_prefix, FIELD_MANUAL_EXIT, &report);
                let exits = row
                    .select(&INPUT_SEL)
                    .filter(|input| input.value().attr("name") == Some(&exit_name))
                    .collect::<Vec<_>>();
                let entry = normalized_time(input.value().attr("value"));
                match (entry, exits.as_slice()) {
                    (Some(entry), [exit]) => {
                        if let Some(exit) = normalized_time(exit.value().attr("value")) {
                            pairs.push((entry, exit));
                        } else {
                            invalid = true;
                        }
                    }
                    _ => invalid = true,
                }
            }
        }
        pairs.sort();
        pairs.dedup();
        if !invalid && pairs.len() == 1 {
            day.entry_time = Some(pairs[0].0.clone());
            day.exit_time = Some(pairs[0].1.clone());
        }
    }
}

/// Parse the calendar HTML grid and extract day information.
fn parse_calendar_html(html: &str, month: Date) -> Result<Vec<CalendarDay>> {
    let document = Html::parse_document(html);
    let mut days = parse_calendar_grid(&document, month);
    days.extend(parse_calendar_detail_rows_from_dom(&document, month));

    if days.is_empty() {
        // Fallback for the tabular attendance grid, which appears in some
        // postback/update-panel responses instead of the visual month calendar.
        let row_sel = Selector::parse("tr").map_err(|e| anyhow!("selector parse error: {e}"))?;
        for row in document.select(&row_sel) {
            let cells: Vec<String> = row
                .children()
                .filter_map(ElementRef::wrap)
                .filter(|cell| cell.value().name() == "td")
                .map(|cell| cell_visible_text(&cell))
                .collect();

            if cells.len() < 3 {
                continue;
            }

            if let Some(day) = try_parse_day_row(&cells, month) {
                days.push(day);
            }
        }
    }

    let days = merge_calendar_days(days);

    Ok(days)
}

fn merge_calendar_days(days: Vec<CalendarDay>) -> Vec<CalendarDay> {
    let mut merged = BTreeMap::new();
    for day in days {
        match merged.entry(day.date) {
            Entry::Vacant(entry) => {
                entry.insert(day);
            }
            Entry::Occupied(mut entry) => {
                merge_calendar_day_into(entry.get_mut(), day);
            }
        }
    }
    merged.into_values().collect()
}

fn merge_calendar_day_into(existing: &mut CalendarDay, candidate: CalendarDay) {
    let candidate_source = candidate.source;

    if !candidate.day_name.is_empty() {
        existing.day_name = candidate.day_name;
    }
    existing.has_error |= candidate.has_error;
    if candidate.error_message.is_some() {
        existing.error_message = candidate.error_message;
    }
    if candidate.entry_time.is_some() {
        existing.entry_time = candidate.entry_time;
    }
    if candidate.exit_time.is_some() {
        existing.exit_time = candidate.exit_time;
    }
    if candidate.attendance_type.is_some() {
        existing.attendance_type = candidate.attendance_type;
    }
    if candidate.total_hours.is_some() {
        existing.total_hours = candidate.total_hours;
    }
    existing.source = preferred_source(existing.source, candidate_source);
}

fn parse_calendar_detail_rows_from_dom(document: &Html, month: Date) -> Vec<CalendarDay> {
    let mut days = Vec::new();

    for row in document.select(&REPORT_DAY_ROW_SEL) {
        let Some(date) = parse_detail_row_date(&row, month) else {
            continue;
        };

        let entry_time = detail_input_value(&row, FIELD_MANUAL_ENTRY)
            .or_else(|| detail_cell_time(&row, &format!("cellOf_{FIELD_MANUAL_ENTRY}")));
        let exit_time = detail_input_value(&row, FIELD_MANUAL_EXIT)
            .or_else(|| detail_cell_time(&row, &format!("cellOf_{FIELD_MANUAL_EXIT}")));
        let total_hours = detail_cell_time(&row, &format!("cellOf_{FIELD_MANUAL_TOTAL}"));
        let attendance_type = detail_cell_text(&row, &format!("cellOf_{FIELD_SYMBOL}"))
            .or_else(|| detail_select_text(&row, FIELD_SYMBOL));

        if entry_time.is_none()
            && exit_time.is_none()
            && total_hours.is_none()
            && attendance_type.is_none()
        {
            continue;
        }

        let source = if attendance_type.is_some() || entry_time.is_some() || exit_time.is_some() {
            source_from_calendar_state("", None, attendance_type.as_deref())
        } else {
            AttendanceSource::Unreported
        };

        days.push(CalendarDay {
            date,
            day_name: date.strftime("%a").to_string(),
            has_error: false,
            error_message: None,
            entry_time,
            exit_time,
            attendance_type,
            total_hours,
            source,
        });
    }

    days
}

fn parse_detail_row_date(row: &ElementRef<'_>, month: Date) -> Option<Date> {
    let cell = row.select(&REPORT_DATE_CELL_SEL).next()?;
    let day_num = cell
        .value()
        .attr("ov")
        .and_then(extract_day_number)
        .or_else(|| cell.value().attr("title").and_then(extract_day_number))
        .or_else(|| extract_day_number(&cell_visible_text(&cell)))?;

    Date::new(month.year(), month.month(), day_num).ok()
}

fn detail_input_value(row: &ElementRef<'_>, field_fragment: &str) -> Option<String> {
    row.select(&INPUT_SEL)
        .find(|input| {
            element_attr_contains(input, "name", field_fragment)
                || element_attr_contains(input, "id", field_fragment)
        })
        .and_then(|input| normalized_cell_value(input.value().attr("value")))
}

fn detail_cell_time(row: &ElementRef<'_>, cell_fragment: &str) -> Option<String> {
    detail_cell_text(row, cell_fragment).filter(|text| is_time_pattern(text))
}

fn detail_cell_text(row: &ElementRef<'_>, cell_fragment: &str) -> Option<String> {
    row.select(&TABLE_CELL_SEL)
        .find(|cell| element_attr_contains(cell, "id", cell_fragment))
        .and_then(|cell| {
            let text = cell_visible_text(&cell);
            normalized_cell_value(Some(text.as_str()))
                .or_else(|| normalized_cell_value(cell.value().attr("ov")))
        })
}

fn detail_select_text(row: &ElementRef<'_>, field_fragment: &str) -> Option<String> {
    let select = row.select(&SELECT_SEL).find(|select| {
        element_attr_contains(select, "name", field_fragment)
            || element_attr_contains(select, "id", field_fragment)
    })?;

    select
        .select(&OPTION_SELECTED_SEL)
        .next()
        .or_else(|| {
            select
                .select(&OPTION_ANY_SEL)
                .find(|option| option.value().attr("value").is_some_and(|v| !v.is_empty()))
        })
        .or_else(|| select.select(&OPTION_ANY_SEL).next())
        .and_then(|option| normalized_cell_value(Some(&option.text().collect::<String>())))
}

fn element_attr_contains(element: &ElementRef<'_>, attr: &str, needle: &str) -> bool {
    element
        .value()
        .attr(attr)
        .is_some_and(|value| value.contains(needle))
}

fn normalized_cell_value(value: Option<&str>) -> Option<String> {
    let value = value?.replace('\u{a0}', " ");
    let value = value.trim();
    if value.is_empty() || value == "--:--" || value == "&nbsp;" {
        None
    } else {
        Some(value.to_string())
    }
}

/// Try to interpret a table row as a calendar day entry.
fn try_parse_day_row(cells: &[String], month: Date) -> Option<CalendarDay> {
    // Common patterns:
    // Cell 0: date like "01" or "1" or "01/04" or day name
    // Cell 1: day name or entry time
    // Cell 2+: entry, exit, type, hours, status

    let first = cells.first()?;

    // Try to extract a day number from the first cell
    let day_num = extract_day_number(first)?;

    let date = Date::new(month.year(), month.month(), day_num).ok()?;

    // Hebrew day names for matching
    let hebrew_days = ["ראשון", "שני", "שלישי", "רביעי", "חמישי", "שישי", "שבת"];
    let english_days = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

    let mut day_name = String::new();
    let mut entry_time = None;
    let mut exit_time = None;
    let mut attendance_type = None;
    let mut total_hours = None;
    let mut has_error = false;
    let mut error_message = None;

    let row_text = cells.join(" ");

    // Check for error indicators
    if row_text.contains("שגיאה")
        || row_text.contains("חסר")
        || row_text.contains("error")
        || row_text.contains("✗")
        || row_text.contains("×")
    {
        has_error = true;
    }

    // Scan cells for known patterns
    for (i, cell) in cells.iter().enumerate() {
        let trimmed = cell.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Day name detection
        if i <= 2 {
            for &hd in &hebrew_days {
                if trimmed.contains(hd) {
                    day_name = hd.to_string();
                }
            }
            for &ed in &english_days {
                if trimmed.contains(ed) {
                    day_name = ed.to_string();
                }
            }
        }

        // Time pattern: HH:MM
        if is_time_pattern(trimmed) {
            if entry_time.is_none() {
                entry_time = Some(trimmed.to_string());
            } else if exit_time.is_none() {
                exit_time = Some(trimmed.to_string());
            }
        }

        // Attendance type keywords
        for kw in TYPE_KEYWORDS {
            if trimmed.to_lowercase().contains(kw) && attendance_type.is_none() {
                attendance_type = Some(trimmed.to_string());
            }
        }

        // Hours pattern: H:MM or HH:MM (as total hours, usually after times)
        if i > 2 && is_time_pattern(trimmed) && entry_time.is_some() && total_hours.is_none() {
            total_hours = Some(trimmed.to_string());
        }

        // Error message extraction
        if has_error
            && error_message.is_none()
            && (trimmed.contains("חסר דיווח")
                || trimmed.contains("missing")
                || trimmed.contains("שגיאה"))
        {
            error_message = Some(trimmed.to_string());
        }
    }

    // If we have no day name, derive from the date
    if day_name.is_empty() {
        day_name = date.strftime("%a").to_string();
    }

    let source = if let Some(attendance_type) = attendance_type.as_deref() {
        source_from_calendar_state("", None, Some(attendance_type))
    } else if entry_time.is_some() {
        AttendanceSource::UserReported
    } else {
        AttendanceSource::Unreported
    };

    Some(CalendarDay {
        date,
        day_name,
        has_error,
        error_message,
        entry_time,
        exit_time,
        attendance_type,
        total_hours,
        source,
    })
}

/// Parse the Hilan visual calendar grid (month view with clickable day cells).
///
/// The calendar renders each day as a `<td>` with:
/// - `aria-label="N"` — the day number
/// - `title="H:MM"` — clock-in time (if present)
/// - `class` containing `cDIES` or similar calendar day class
/// - `Days="NNNNN"` — day index (epoch-based)
/// - Nested: `<td class="dTS">N</td>` — displayed day number
/// - Nested: `<span class="calendarIcon mx-1 fh-x">` — absence/vacation icon
/// - Nested: `<span class="calendarIcon mx-1 fh-error">` — error icon
/// - Nested: `<div class="cDM">H:MM</div>` — clock-in time display
fn parse_calendar_grid(document: &Html, month: Date) -> Vec<CalendarDay> {
    let mut days = Vec::new();

    // Target calendar day cells: both regular (cDIES) and absence (calendarAbcenseDay).
    // Both have the `Days` attribute.
    for td in document.select(&DAY_CELL_SEL) {
        // Prefer the visible day-number cell over outer attributes.
        let day_num = td
            .select(&DAY_NUM_SEL)
            .next()
            .map(|cell| cell_visible_text(&cell))
            .as_deref()
            .and_then(extract_day_number_strict)
            .or_else(|| {
                td.value()
                    .attr("aria-label")
                    .and_then(|label| label.parse::<i8>().ok())
                    .filter(|&n| (1..=31).contains(&n))
            });

        let day_num = match day_num {
            Some(n) => n,
            None => continue,
        };

        let Ok(date) = Date::new(month.year(), month.month(), day_num) else {
            continue;
        };

        // Determine attendance source from CSS class:
        // - "calendarAbcenseDay" = user-reported absence (vacation, sickness, etc.)
        // - "cED" = system auto-filled (user didn't report)
        // - neither = user-reported work day or unreported
        let td_class = td.value().attr("class").unwrap_or("");
        let is_absence_day = td_class.contains("calendarAbcenseDay");
        let is_auto_filled = td_class.contains("cED");

        let mut has_error = false;
        let mut error_message = None;
        let mut attendance_type = None;

        let message_text = td
            .select(&CAL_MESSAGE_SEL)
            .map(|cell| cell_visible_text(&cell))
            .map(|text| text.trim().to_string())
            .find(|text| !text.is_empty());

        // The title attribute contains either:
        // - A clock-in time like "9:07" for days with physical clock-in
        // - An attendance type name like "work from home" for manually reported days
        // - Empty/missing for truly unreported days
        let title_value = td
            .value()
            .attr("title")
            .map(str::trim)
            .filter(|t| !t.is_empty());
        // Visual title and cDM are duration/total-hours displays, not entry
        // controls. Detail rows merged later provide actual entry/exit times.
        let mut total_hours = title_value
            .filter(|title| is_time_pattern(title))
            .map(ToOwned::to_owned);

        // If title is not a time, it's an attendance type name
        if total_hours.is_none() {
            if let Some(title) = title_value {
                if !is_time_pattern(title) {
                    attendance_type = Some(title.to_string());
                }
            }
        }

        if total_hours.is_none() {
            total_hours = message_text
                .as_deref()
                .filter(|text| is_time_pattern(text))
                .map(ToOwned::to_owned);
        }

        for icon in td.select(&CAL_ICON_SEL) {
            let icon_class = icon.value().attr("class").unwrap_or("");
            if icon_class.contains("fh-x") {
                // "x" icon = system auto-filled as vacation
                if attendance_type.is_none() {
                    attendance_type = Some(LABEL_VACATION.to_string());
                }
            } else if icon_class.contains("fh-error") || icon_class.contains("fh-warning") {
                has_error = true;
            }
        }

        if let Some(message) = &message_text {
            let lower = message.to_lowercase();
            if message.contains("שגיאה") || lower.contains("error") || lower.contains("missing")
            {
                has_error = true;
                error_message = Some(message.clone());
            } else if attendance_type.is_none() {
                for kw in TYPE_KEYWORDS {
                    if lower.contains(kw) {
                        attendance_type = Some(message.clone());
                        break;
                    }
                }
            }
        }

        // A duration-only cell is still a user-reported work day. Never let
        // auto-fill infer that it is empty and write over it.
        let entry_time = None;
        let exit_time = None;
        if total_hours.is_some() && attendance_type.is_none() {
            attendance_type = Some(LABEL_WORK_DAY.to_string());
        }

        let source = if is_auto_filled {
            AttendanceSource::SystemAutoFill
        } else if is_absence_day {
            AttendanceSource::UserReported
        } else {
            source_from_calendar_state(td_class, title_value, attendance_type.as_deref())
        };

        days.push(CalendarDay {
            date,
            day_name: date.strftime("%a").to_string(),
            has_error,
            error_message,
            entry_time,
            exit_time,
            attendance_type,
            total_hours,
            source,
        });
    }

    days
}

/// Extract visible text from a table cell, respecting `<select>` elements.
///
/// When a `<select>` is present, only the text of the selected `<option>`
/// (or the first `<option>` if none is marked selected) is included —
/// not the text of every option in the dropdown.
fn cell_visible_text(cell: &ElementRef<'_>) -> String {
    // If the cell contains no <select>, use the normal text extraction.
    let has_select = cell.select(&SELECT_SEL).next().is_some();
    if !has_select {
        return cell
            .text()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
    }

    fn normalized_ov(value: Option<&str>) -> Option<&str> {
        value.filter(|ov| !ov.chars().all(char::is_whitespace))
    }

    fn collect_visible_parts(
        element: &ElementRef<'_>,
        inherited_ov: Option<&str>,
        parts: &mut Vec<String>,
    ) {
        let current_ov = normalized_ov(element.value().attr("ov")).or(inherited_ov);

        if element.value().name() == "select" {
            let selected_text = element
                .select(&OPTION_SELECTED_SEL)
                .next()
                .or_else(|| {
                    current_ov.and_then(|ov| {
                        element
                            .select(&OPTION_ANY_SEL)
                            .find(|opt| opt.value().attr("value") == Some(ov))
                    })
                })
                .or_else(|| element.select(&OPTION_ANY_SEL).next())
                .map(|opt| opt.text().collect::<String>());

            if let Some(text) = selected_text {
                let text = text.trim();
                if !text.is_empty() {
                    parts.push(text.to_string());
                }
            }
            return;
        }

        for child in element.children() {
            if let Some(child_el) = ElementRef::wrap(child) {
                collect_visible_parts(&child_el, current_ov, parts);
            } else if let Some(text_node) = child.value().as_text() {
                let text = text_node.trim();
                if !text.is_empty() {
                    parts.push(text.to_string());
                }
            }
        }
    }

    let mut parts = Vec::new();
    collect_visible_parts(cell, None, &mut parts);
    parts.join(" ")
}

/// Extract a day number (1-31) from a string that starts with digits.
fn extract_day_number(s: &str) -> Option<i8> {
    let digits: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let num: i8 = digits.parse().ok()?;
    if (1..=31).contains(&num) {
        Some(num)
    } else {
        None
    }
}

/// Stricter day number extraction: the cell text should be short
/// or the number should be prominent (not embedded in a long string).
fn extract_day_number_strict(s: &str) -> Option<i8> {
    let trimmed = s.trim();
    // If the entire content is just a number, or starts with a number
    // followed by whitespace or non-digit content
    let digits: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    // Reject time strings like "09:00" or "12:30-18:00" where digits are followed by ':'
    let remaining = trimmed[digits.len()..].chars().next();
    if remaining == Some(':') {
        return None;
    }
    let num: i8 = digits.parse().ok()?;
    if (1..=31).contains(&num) {
        Some(num)
    } else {
        None
    }
}

fn preferred_source(left: AttendanceSource, right: AttendanceSource) -> AttendanceSource {
    fn priority(source: AttendanceSource) -> u8 {
        match source {
            AttendanceSource::Unreported => 0,
            AttendanceSource::SystemAutoFill => 1,
            AttendanceSource::Holiday => 2,
            AttendanceSource::UserReported => 3,
        }
    }

    if priority(left) >= priority(right) {
        left
    } else {
        right
    }
}

fn source_from_calendar_state(
    td_class: &str,
    title_value: Option<&str>,
    attendance_type: Option<&str>,
) -> AttendanceSource {
    if title_value.is_some() || attendance_type.is_some() {
        if td_class.contains("cHD")
            || td_class.contains("holiday")
            || is_holiday_text(title_value.or(attendance_type).unwrap_or_default())
        {
            AttendanceSource::Holiday
        } else {
            AttendanceSource::UserReported
        }
    } else {
        AttendanceSource::Unreported
    }
}

fn is_holiday_text(value: &str) -> bool {
    let lower = value.to_lowercase();
    lower.contains("חג")
        || lower.contains("d.off")
        || lower.contains("day off")
        || lower
            .split_whitespace()
            .any(|part| part == "ho" || part == "h.o")
}

pub async fn submit_day(
    client: &mut HilanClient,
    submit: &AttendanceChange,
    execute: bool,
) -> Result<SubmitPreview> {
    let context = load_calendar_submit_context(client, submit.date).await?;
    submit_day_with_context(client, submit, execute, context).await
}

pub(crate) async fn submit_day_with_context(
    client: &mut HilanClient,
    submit: &AttendanceChange,
    execute: bool,
    context: CalendarSubmitContext,
) -> Result<SubmitPreview> {
    submit_day_with_context_and_project(client, submit, None, execute, context).await
}

pub(crate) async fn submit_day_with_context_and_project(
    client: &mut HilanClient,
    submit: &AttendanceChange,
    pre_resolved_project: Option<&crate::api::ProjectItem>,
    execute: bool,
    mut context: CalendarSubmitContext,
) -> Result<SubmitPreview> {
    // Resolve any requested project AND validate the target row + project picker
    // BEFORE deleting conflicting absence rows so a bad project code, ambiguous
    // row, or missing picker never leaves an absence deleted without submitting
    // the replacement.
    let owned_project = match (pre_resolved_project, &submit.project) {
        (Some(_), _) => None,
        (None, Some(query)) => Some(
            crate::api::resolve_project(
                client,
                submit.date,
                &context.employee_id,
                query,
                submit.project_exact_id,
            )
            .await?,
        ),
        (None, None) => None,
    };
    let resolved_project = pre_resolved_project.or(owned_project.as_ref());

    validate_calendar_project_target(&context, submit)?;

    let mut steps = Vec::new();
    let mut deleted_count = 0usize;

    if let Some(desired_type_code) = submit.attendance_type_code.as_deref() {
        let (delete_previews, refreshed_context) = delete_conflicting_absence_reports(
            client,
            context,
            desired_type_code,
            submit.project.is_some().then_some(submit),
            execute,
        )
        .await?;
        deleted_count = delete_previews.len();
        steps.extend(delete_previews.into_iter().map(|preview| {
            (
                "delete the conflicting calendar row before applying the requested attendance",
                preview,
            )
        }));
        context = refreshed_context;
    }

    let with_delete_receipt = |err: anyhow::Error, count: usize| -> anyhow::Error {
        if execute && count > 0 {
            err.context(format!(
                "partial commit for {}: deleted {} conflicting calendar row(s), then follow-up submit failed",
                submit.date.strftime("%Y-%m-%d"),
                count
            ))
        } else {
            err
        }
    };

    if execute && deleted_count > 0 {
        validate_calendar_project_target(&context, submit)
            .map_err(|err| with_delete_receipt(err, deleted_count))?;
    }

    let (object_id, row_name) = calendar_submit_target(&context, submit)
        .map_err(|err| with_delete_receipt(err, deleted_count))?;
    let (object_id, row_name) = (object_id.to_string(), row_name.to_string());
    let submit_result = replay_submit_with_fields(
        client,
        &context.url,
        submit,
        resolved_project,
        &object_id,
        &row_name,
        "שמירה",
        execute,
        context.fields.clone(),
        SubmitPage::Calendar,
    )
    .await;

    match submit_result {
        Ok(preview) => Ok(compose_submit_preview_steps(
            with_calendar_facts(preview, &context, &object_id),
            &steps,
            "apply the requested attendance via the calendar page",
        )),
        Err(err)
            if execute
                && deleted_count == 0
                && is_conflicting_report_error(&err)
                && submit.attendance_type_code.is_some() =>
        {
            let desired_type_code = submit
                .attendance_type_code
                .as_deref()
                .expect("guard ensures desired attendance type exists");
            let refreshed_context = load_calendar_submit_context(client, submit.date)
                .await
                .with_context(|| {
                    format!(
                        "reload calendar submit context after conflict for {}",
                        submit.date.strftime("%Y-%m-%d")
                    )
                })?;
            validate_calendar_project_target(&refreshed_context, submit)?;
            let (delete_previews, refreshed_context) = delete_conflicting_absence_reports(
                client,
                refreshed_context,
                desired_type_code,
                submit.project.is_some().then_some(submit),
                execute,
            )
            .await?;
            let retry_deleted = delete_previews.len();
            if retry_deleted > 0 {
                steps.extend(delete_previews.into_iter().map(|preview| {
                    (
                        "delete the conflicting calendar row after Hilan rejected the first submit",
                        preview,
                    )
                }));
                validate_calendar_project_target(&refreshed_context, submit)
                    .map_err(|err| with_delete_receipt(err, retry_deleted))?;
                let (object_id, row_name) = calendar_submit_target(&refreshed_context, submit)
                    .map_err(|err| with_delete_receipt(err, retry_deleted))?;
                let (object_id, row_name) = (object_id.to_string(), row_name.to_string());
                let preview = replay_submit_with_fields(
                    client,
                    &refreshed_context.url,
                    submit,
                    resolved_project,
                    &object_id,
                    &row_name,
                    "שמירה",
                    execute,
                    refreshed_context.fields.clone(),
                    SubmitPage::Calendar,
                )
                .await
                .map_err(|err| with_delete_receipt(err, retry_deleted))?;
                Ok(compose_submit_preview_steps(
                    with_calendar_facts(preview, &refreshed_context, &object_id),
                    &steps,
                    "apply the requested attendance via the calendar page",
                ))
            } else {
                Err(err)
            }
        }
        Err(err) => Err(with_delete_receipt(err, deleted_count)),
    }
}

fn with_calendar_facts(
    mut preview: SubmitPreview,
    context: &CalendarSubmitContext,
    object_id: &str,
) -> SubmitPreview {
    let day = &mut preview.day;
    day.attendance_type = day
        .attendance_type_code
        .as_ref()
        .and_then(|code| context.type_names.get(code).cloned());
    day.replaces = Some(
        context
            .reports
            .iter()
            .filter(|report| object_id != EMPTY_OBJECT_ID && report.object_id == object_id)
            .map(|report| replaced_report(context, report, ReplaceAction::Update))
            .collect(),
    );
    if !context.reports_verified {
        day.note = Some(
            "Hilan's reports for this day could not be matched with certainty; what this write replaces can be wrong or incomplete.".to_string(),
        );
    }
    preview
}

fn replaced_report(
    context: &CalendarSubmitContext,
    report: &CalendarExistingReport,
    action: ReplaceAction,
) -> ReplacedReport {
    let project_key = format!(
        "{}$cellOf_{FIELD_PROJECT}_{}$ctl00",
        day_field_prefix(&context.employee_id, context.date),
        extract_request_row_name(&report.row_name)
    );
    ReplacedReport {
        action,
        attendance_type_code: report.symbol_code.clone(),
        attendance_type: report.symbol_name.clone(),
        multi_day: report.is_range,
        entry_time: report.entry_time.clone(),
        exit_time: report.exit_time.clone(),
        project: non_empty(context.fields.get(&project_key)).or_else(|| report.project_id.clone()),
    }
}

fn non_empty(value: Option<&String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty()).cloned()
}

/// What all steps of one write replace, or `None` when no step knows it.
pub(crate) fn replaced_by_steps<'a>(
    steps: impl IntoIterator<Item = &'a SubmitPreview>,
) -> Option<Vec<ReplacedReport>> {
    steps
        .into_iter()
        .filter_map(|step| step.day.replaces.clone())
        .reduce(|mut all, step| {
            all.extend(step);
            all
        })
}

fn extract_request_row_name(delete_row_name: &str) -> &str {
    delete_row_name
        .rsplit("EmployeeReports_")
        .next()
        .filter(|s| s.starts_with("row_"))
        .unwrap_or("row_0_0")
}

/// Validate that a calendar page has a uniquely verified target row and exposes
/// the `Project.ProjectForView` picker on that row in the selected day's own
/// grid markup, BEFORE deleting any conflicting absence rows.
pub(crate) fn validate_calendar_project_target(
    context: &CalendarSubmitContext,
    submit: &AttendanceChange,
) -> Result<()> {
    if submit.project.is_none() {
        return Ok(());
    }
    let projected_context = match submit.attendance_type_code.as_deref() {
        Some(desired_type_code) => {
            let conflicting_ids: std::collections::BTreeSet<String> =
                conflicting_absence_reports(context, desired_type_code)
                    .into_iter()
                    .map(|r| r.object_id)
                    .collect();
            let mut projected = context.clone();
            projected
                .reports
                .retain(|r| !conflicting_ids.contains(&r.object_id));
            projected
        }
        None => context.clone(),
    };
    let (_, expected_row) = calendar_submit_target(&projected_context, submit)?;
    if !context.picker_rows.contains(expected_row) {
        bail!(
            "Hilan calendar form for {} does not expose a Project picker on {}; cannot apply --project.",
            submit.date.strftime("%Y-%m-%d"),
            expected_row
        );
    }
    Ok(())
}

fn extract_picker_rows(
    html: &str,
    employee_id: &str,
    date: Date,
) -> std::collections::BTreeSet<String> {
    let prefix = day_field_prefix(employee_id, date);
    let key_prefix = format!("{prefix}$cellOf_{FIELD_PROJECT}_");
    let mut day_fields = BTreeMap::new();
    if html.contains("<html") || html.contains("<!DOCTYPE") {
        day_fields = crate::client::parse_aspx_form_fields(html);
    } else {
        let entries = crate::client::parse_aspx_delta(html);
        for ((entry_type, _), content) in entries {
            if entry_type == "updatePanel" {
                day_fields.extend(parse_aspx_fragment_fields(&content));
            }
        }
    }
    day_fields
        .keys()
        .filter_map(|key| {
            key.strip_prefix(&key_prefix)
                .and_then(|rest| rest.strip_suffix("$ctl00"))
                .map(str::to_string)
        })
        .collect()
}

fn calendar_submit_target<'a>(
    context: &'a CalendarSubmitContext,
    submit: &AttendanceChange,
) -> Result<(&'a str, &'a str)> {
    // Preserve the existing row selection unchanged when `--project` is absent.
    if submit.project.is_none() {
        return Ok(context
            .reports
            .iter()
            .find(|report| report.object_id != EMPTY_OBJECT_ID)
            .map(|report| {
                (
                    report.object_id.as_str(),
                    extract_request_row_name(&report.row_name),
                )
            })
            .unwrap_or((EMPTY_OBJECT_ID, "row_0_0")));
    }

    if !context.reports_verified {
        bail!(
            "Could not verify existing attendance rows for {}; cannot safely apply --project.",
            submit.date.strftime("%Y-%m-%d")
        );
    }

    // In project mode, require a uniquely verified row or a known empty slot.
    let populated: Vec<&CalendarExistingReport> = context
        .reports
        .iter()
        .filter(|report| report.object_id != EMPTY_OBJECT_ID)
        .collect();

    if populated.is_empty() {
        return Ok((EMPTY_OBJECT_ID, "row_0_0"));
    }

    if populated.len() == 1 {
        let report = populated[0];
        return Ok((
            report.object_id.as_str(),
            extract_request_row_name(&report.row_name),
        ));
    }

    if let Some(desired) = submit.attendance_type_code.as_deref() {
        let matching: Vec<&&CalendarExistingReport> = populated
            .iter()
            .filter(|report| report.symbol_code.as_deref() == Some(desired))
            .collect();
        if matching.len() == 1 {
            let report = *matching[0];
            return Ok((
                report.object_id.as_str(),
                extract_request_row_name(&report.row_name),
            ));
        }
    }

    bail!(
        "Multiple attendance rows exist for {}; cannot uniquely identify which row to update with --project.",
        submit.date.strftime("%Y-%m-%d")
    )
}

pub(crate) async fn load_calendar_submit_context(
    client: &mut HilanClient,
    date: Date,
) -> Result<CalendarSubmitContext> {
    let url = calendar_page_url(client);
    let (html, fields) = load_calendar_submit_form(client, &url, date).await?;
    let employee_id = match fields.get("ctl00$mp$Strip$hCurrentItemId") {
        Some(id) if !id.is_empty() => id.clone(),
        _ => {
            crate::api::bootstrap(client)
                .await
                .context("bootstrap employee info for calendar submit context")?
                .user_id
        }
    };
    let (reports, reports_verified) =
        parse_calendar_existing_reports_checked(&html, &employee_id, date)?;
    let picker_rows = extract_picker_rows(&html, &employee_id, date);

    Ok(CalendarSubmitContext {
        url,
        date,
        employee_id,
        fields,
        reports,
        picker_rows,
        reports_verified,
        type_names: attendance_type_names(&html),
    })
}

/// The type names that the selected day's own type lists show, by code.
fn attendance_type_names(html: &str) -> BTreeMap<String, String> {
    static TYPE_OPTIONS: LazyLock<Selector> = LazyLock::new(|| {
        Selector::parse(r#"tr[id*="_EmployeeReports_row_"] select[name*="Symbol.SymbolId"] option"#)
            .expect("valid selector")
    });
    Html::parse_document(html)
        .select(&TYPE_OPTIONS)
        .filter_map(|option| {
            let name = option.text().collect::<String>().trim().to_string();
            let code = option.value().attr("value")?;
            (!code.is_empty() && !name.is_empty()).then(|| (code.to_string(), name))
        })
        .collect()
}

fn conflicting_absence_reports(
    context: &CalendarSubmitContext,
    desired_type_code: &str,
) -> Vec<CalendarExistingReport> {
    context
        .reports
        .iter()
        .filter(|report| {
            report.is_absence && report.symbol_code.as_deref() != Some(desired_type_code)
        })
        .cloned()
        .collect()
}

pub(crate) fn has_matching_report(
    context: &CalendarSubmitContext,
    desired_type_code: &str,
) -> bool {
    context
        .reports
        .iter()
        .any(|report| report.symbol_code.as_deref() == Some(desired_type_code))
}

pub(crate) async fn delete_calendar_report(
    client: &mut HilanClient,
    context: &CalendarSubmitContext,
    report: &CalendarExistingReport,
    execute: bool,
) -> Result<(SubmitPreview, CalendarSubmitContext, bool)> {
    let grid_event_target = format!(
        "{}$reportsGrid",
        day_field_prefix(&context.employee_id, context.date)
    );
    let grid_dom_id = calendar_grid_dom_id(&context.employee_id, context.date);
    let action_key = format!("{}_action", grid_dom_id.replace('_', "$"));
    let mut replay_fields = context.fields.clone();
    retain_browser_fields(&mut replay_fields, CALENDAR_BROWSER_FIELDS);

    let sm_value = format!("{grid_event_target}_updatePanel|{grid_event_target}");
    let event_argument = serde_json::json!({
        "ObjectId": report.object_id,
        "RowName": report.row_name,
        "EmployeeId": report.employee_id,
        "ReportDate": report.report_date_iso_utc,
    })
    .to_string();

    let overrides = [
        (action_key.clone(), "DELETE_ROW".to_string()),
        ("ctl00$ms".to_string(), sm_value.clone()),
        ("__EVENTTARGET".to_string(), grid_event_target.clone()),
        ("__EVENTARGUMENT".to_string(), event_argument.clone()),
        ("__ASYNCPOST".to_string(), "true".to_string()),
        (
            "H-XSRF-Token".to_string(),
            replay_fields
                .get("H-XSRF-Token")
                .cloned()
                .unwrap_or_default(),
        ),
    ];
    let override_refs: Vec<(&str, &str)> = overrides
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    let payload_display = format_form_fields_for_display(&replay_fields, &override_refs);

    let preview = SubmitPreview {
        url: context.url.clone(),
        button_name: "__EVENTTARGET".to_string(),
        button_value: grid_event_target.clone(),
        employee_id: context.employee_id.clone(),
        payload_display,
        resolved_project: None,
        resolved_project_id: None,
        executed: execute,
        day: WriteDay {
            date: context.date,
            replaces: Some(vec![replaced_report(
                context,
                report,
                ReplaceAction::Delete,
            )]),
            ..Default::default()
        },
    };

    if !execute {
        return Ok((preview, context.clone(), false));
    }

    let response = client
        .post_aspx_async_event_write(
            &context.url,
            &replay_fields,
            &override_refs,
            "ctl00$ms",
            &sm_value,
            &grid_event_target,
            &event_argument,
            false,
        )
        .await
        .with_context(|| format!("delete calendar attendance row for {}", context.date))?;
    dump_debug_html(
        &format!("delete-response-{}", context.date.strftime("%Y-%m-%d")),
        &response,
    );
    if let Some(message) = extract_submit_error_message(&response) {
        bail!("Hilan rejected attendance delete: {message}");
    }

    let fields = if response.contains("<html") || response.contains("<!DOCTYPE") {
        crate::client::parse_aspx_form_fields(&response)
    } else {
        let entries = crate::client::parse_aspx_delta(&response);
        merge_delta_fields(&replay_fields, &entries)
    };
    let response_has_grid = response.contains(&grid_dom_id)
        || response.contains("EmployeeReports_row_")
        || response.contains("RowData");
    let (reports, reports_verified) =
        parse_calendar_existing_reports_checked(&response, &context.employee_id, context.date)
            .unwrap_or_else(|_| (Vec::new(), false));
    let picker_rows = extract_picker_rows(&response, &context.employee_id, context.date);
    Ok((
        preview,
        CalendarSubmitContext {
            url: context.url.clone(),
            date: context.date,
            employee_id: context.employee_id.clone(),
            fields,
            reports,
            picker_rows,
            reports_verified,
            type_names: context.type_names.clone(),
        },
        response_has_grid,
    ))
}

#[derive(Debug)]
pub(crate) struct PartialDeleteError {
    pub(crate) date: Date,
    pub(crate) committed: Vec<SubmitPreview>,
    pub(crate) source: anyhow::Error,
}

impl std::fmt::Display for PartialDeleteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.committed.is_empty() {
            write!(
                f,
                "delete attempt on {} failed with 0 confirmed deletes: {:#}",
                self.date.strftime("%Y-%m-%d"),
                self.source,
            )
        } else {
            write!(
                f,
                "partial commit for {}: deleted {} conflicting calendar row(s), then follow-up step failed: {:#}",
                self.date.strftime("%Y-%m-%d"),
                self.committed.len(),
                self.source,
            )
        }
    }
}

impl std::error::Error for PartialDeleteError {}

pub(crate) async fn delete_conflicting_absence_reports(
    client: &mut HilanClient,
    mut context: CalendarSubmitContext,
    desired_type_code: &str,
    project_submit: Option<&AttendanceChange>,
    execute: bool,
) -> Result<(Vec<SubmitPreview>, CalendarSubmitContext)> {
    let mut previews = Vec::new();

    loop {
        if execute && !previews.is_empty() {
            if let Some(submit) = project_submit {
                if let Err(err) = validate_calendar_project_target(&context, submit) {
                    return Err(PartialDeleteError {
                        date: context.date,
                        committed: previews,
                        source: err,
                    }
                    .into());
                }
            }
        }

        let Some(report) = conflicting_absence_reports(&context, desired_type_code)
            .into_iter()
            .next()
        else {
            return Ok((previews, context));
        };

        let deleted_object_id = report.object_id.clone();
        let previous_context = context.clone();
        let (preview, refreshed_context, response_has_grid) =
            match delete_calendar_report(client, &context, &report, execute).await {
                Ok(result) => result,
                Err(err) if execute && !previews.is_empty() => {
                    return Err(PartialDeleteError {
                        date: context.date,
                        committed: previews,
                        source: err,
                    }
                    .into());
                }
                Err(err) => return Err(err),
            };
        context = if execute && !response_has_grid {
            // An accepted delete can return a minimal delta with only
            // script/hidden fields (no updated grid or row controls). Reload
            // the fresh selected-day form and confirm the deleted row is absent
            // from a verified grid before promoting this delete to `previews`.
            let reloaded = match load_calendar_submit_context(client, context.date).await {
                Ok(reloaded) => reloaded,
                Err(err) => {
                    return Err(PartialDeleteError {
                        date: context.date,
                        committed: previews,
                        source: err
                            .context("delete outcome unknown: reloading selected-day form failed"),
                    }
                    .into());
                }
            };
            if !reloaded.reports_verified
                || reloaded
                    .reports
                    .iter()
                    .any(|existing| existing.object_id == deleted_object_id)
            {
                return Err(PartialDeleteError {
                    date: context.date,
                    committed: previews,
                    source: anyhow!(
                        "delete outcome unknown: reloaded server grid did not verify removal of row '{deleted_object_id}'"
                    ),
                }
                .into());
            }
            reloaded
        } else {
            if execute
                && (!refreshed_context.reports_verified
                    || refreshed_context
                        .reports
                        .iter()
                        .any(|existing| existing.object_id == deleted_object_id))
            {
                return Err(PartialDeleteError {
                    date: context.date,
                    committed: previews,
                    source: anyhow!(
                        "delete outcome unknown: refreshed server grid did not verify removal of row '{deleted_object_id}'"
                    ),
                }
                .into());
            }
            merge_deleted_report_context(
                previous_context,
                refreshed_context,
                &deleted_object_id,
                response_has_grid,
            )
        };
        // Promote the current delete to confirmed receipts only after the
        // server grid confirms removal (or in dry-run preview mode).
        previews.push(preview);
    }
}

pub async fn fix_error_day(
    client: &mut HilanClient,
    submit: &AttendanceChange,
    report_id: &str,
    error_type: &str,
    execute: bool,
) -> Result<SubmitPreview> {
    let preview = fix_error_day_with_project(client, submit, None, report_id, error_type, execute)
        .await?
        .0;
    if execute {
        // The wizard accepts a save it ignored, so success means that the error is gone.
        let day = submit.date.strftime("%Y-%m-%d");
        let tasks = crate::api::get_error_tasks(client).await.map_err(|err| {
            WriteOutcomeUnknown(format!(
                "could not check whether the error for {day} is gone: {err:#}"
            ))
        })?;
        if tasks.iter().any(|task| {
            task.date == submit.date && task.report_id == report_id && task.error_type == error_type
        }) {
            return Err(WriteOutcomeUnknown(format!(
                "Hilan still lists the error for {day} after the save"
            ))
            .into());
        }
    }
    Ok(preview)
}

/// The preview, and the type names that the error form lists by code.
pub(crate) async fn fix_error_day_with_project(
    client: &mut HilanClient,
    submit: &AttendanceChange,
    resolved_project: Option<&crate::api::ProjectItem>,
    report_id: &str,
    error_type: &str,
    execute: bool,
) -> Result<(SubmitPreview, BTreeMap<String, String>)> {
    let url = format!(
        "{}/Hilannetv2/EmployeeErrorHandling.aspx?date={}&reportId={}&errorType={}&HideStrip=1&HideEmployeeStrip=1",
        client.base_url,
        submit.date.strftime("%d/%m/%Y"),
        report_id,
        error_type
    );

    client.ensure_authenticated().await?;
    let (html, fields) = client
        .get_aspx_form(&url)
        .await
        .with_context(|| format!("load form for {}", submit.date.strftime("%Y-%m-%d")))?;

    let mut preview = replay_submit_with_fields(
        client,
        &url,
        submit,
        resolved_project,
        report_id,
        "row_0_0",
        "שמור וסגור",
        execute,
        fields,
        SubmitPage::ErrorWizard,
    )
    .await?;
    let type_names = attendance_type_names(&html);
    let day = &mut preview.day;
    day.attendance_type = day
        .attendance_type_code
        .as_ref()
        .and_then(|code| type_names.get(code).cloned());
    day.note = Some(
        "The Hilan error form does not show which reports for this day the write replaces."
            .to_string(),
    );
    Ok((preview, type_names))
}

async fn load_calendar_submit_form(
    client: &mut HilanClient,
    url: &str,
    date: Date,
) -> Result<(String, BTreeMap<String, String>)> {
    client.ensure_authenticated().await?;
    let (html, fields) = client
        .get_aspx_form(url)
        .await
        .with_context(|| format!("load calendar form for {}", date.strftime("%Y-%m-%d")))?;
    let (_html, fields) = load_month_page(client, url, html, fields, date).await?;
    let selected_day = calendar_selected_day_value(date);
    // RefreshSelectedDays expects the browser's leading-comma encoding; save posts the bare day.
    let refresh_selected_days = format!(",{selected_day}");
    let month_value = month_field_value(date);
    let response = client
        .post_aspx_async_event_write(
            url,
            &fields,
            &[
                ("__calendarSelectedDays", refresh_selected_days.as_str()),
                ("ctl00$mp$currentMonth", month_value.as_str()),
                ("ctl00$mp$RefreshSelectedDays", "ימים נבחרים"),
            ],
            "ctl00$ms",
            "ctl00$mp$upBtns|ctl00$mp$RefreshSelectedDays",
            "",
            "",
            true,
        )
        .await
        .with_context(|| format!("select calendar day {}", date.strftime("%Y-%m-%d")))?;
    dump_debug_html(
        &format!("select-day-{}", date.strftime("%Y-%m-%d")),
        &response,
    );

    let mut fields = if response.contains("<html") || response.contains("<!DOCTYPE") {
        crate::client::parse_aspx_form_fields(&response)
    } else {
        let entries = crate::client::parse_aspx_delta(&response);
        merge_delta_fields(&fields, &entries)
    };

    let selected_row_date = selected_row_date(&response).ok_or_else(|| {
        anyhow!(
            "calendar selection response for {} did not expose a selected row date",
            date.strftime("%Y-%m-%d")
        )
    })?;
    if selected_row_date != date {
        bail!(
            "calendar selection stayed on {} instead of {}",
            selected_row_date.strftime("%Y-%m-%d"),
            date.strftime("%Y-%m-%d")
        );
    }
    if calendar_save_button_disabled(&response, date) == Some(true) {
        let range = calendar_editable_range(&response)
            .map(|(min, max)| format!("; editable range is {min} through {max}"))
            .unwrap_or_default();
        bail!(
            "Hilan does not allow self-service edits for {} (selected calendar row is disabled{range})",
            date.strftime("%Y-%m-%d")
        );
    }
    // Delta refreshes omit these browser-maintained fields, but the final save depends on them.
    fields.insert("__calendarSelectedDays".to_string(), selected_day);
    fields.insert("ctl00$mp$currentMonth".to_string(), month_value);

    Ok((response, fields))
}

async fn replay_submit_with_fields(
    client: &mut HilanClient,
    url: &str,
    submit: &AttendanceChange,
    resolved_project: Option<&crate::api::ProjectItem>,
    object_id: &str,
    row_name: &str,
    button_value: &str,
    execute: bool,
    base_fields: BTreeMap<String, String>,
    page: SubmitPage,
) -> Result<SubmitPreview> {
    // `hCurrentItemId` on the form is the long UserId (e.g., 460627).
    // The DirtyFields JSON needs the short EmployeeId (e.g., 27) from the bootstrap API.
    let bootstrap = crate::api::bootstrap(client)
        .await
        .context("bootstrap employee info for form replay")?;
    let employee_id = match base_fields.get("ctl00$mp$Strip$hCurrentItemId") {
        Some(id) if !id.is_empty() => id.clone(),
        _ => bootstrap.user_id.clone(),
    };
    let short_employee_id = bootstrap.employee_id;

    let prefix = day_field_prefix(&employee_id, submit.date);
    let row_field = |field: &str| calendar_row_field(&prefix, field, row_name);
    let entry_key = row_field(FIELD_MANUAL_ENTRY);
    let exit_key = row_field(FIELD_MANUAL_EXIT);
    let comment_key = row_field(FIELD_COMMENT);
    let type_key = row_field(FIELD_SYMBOL);
    let completion_key = row_field(FIELD_COMPLETION);
    let project_text_key = format!("{prefix}$cellOf_{FIELD_PROJECT}_{row_name}$ctl00");
    let project_value_key = format!("{project_text_key}$value");
    let button_name = format!("{prefix}$btnSave");

    let mut replay_fields = base_fields;
    replay_fields.remove(&completion_key);

    let needs_completion_dirty = submit.entry_time.is_none() && submit.exit_time.is_none();
    // Calendar writes still need CompletionToStandard in DirtyFields for browser fidelity,
    // but the checkbox form field itself must stay off there or Hilan narrows the type list.
    let needs_completion_checkbox = page == SubmitPage::ErrorWizard && needs_completion_dirty;

    // The browser only posts ~25 specific fields on async save. Our scraper finds
    // additional hidden fields (employee strip, calendar state) that aren't submitted
    // by the browser. Drop those to match browser fidelity.
    let allowlist = browser_field_allowlist(page);
    replay_fields.retain(|key, _| allowlist.contains(&key.as_str()) || key.starts_with(&prefix));
    if page == SubmitPage::Calendar {
        replay_fields.insert("ctl00$mp$Strip$ACESearch_Value".to_string(), String::new());
    }

    let mut overrides: Vec<(String, String)> = Vec::new();

    if let Some(entry_time) = &submit.entry_time {
        overrides.push((entry_key.clone(), entry_time.clone()));
    } else if submit.clear_entry {
        overrides.push((entry_key.clone(), String::new()));
    }

    if let Some(exit_time) = &submit.exit_time {
        overrides.push((exit_key.clone(), exit_time.clone()));
    } else if submit.clear_exit {
        overrides.push((exit_key.clone(), String::new()));
    }

    if let Some(type_code) = effective_type_code(submit) {
        overrides.push((type_key.clone(), type_code.to_string()));
    }

    if let Some(comment) = &submit.comment {
        overrides.push((comment_key.clone(), comment.clone()));
    } else if submit.clear_comment {
        overrides.push((comment_key.clone(), String::new()));
    }

    let mut resolved_project_name = None;
    let mut resolved_project_id = None;
    if let Some(project_query) = &submit.project {
        if !replay_fields.contains_key(&project_text_key) {
            let page_label = match page {
                SubmitPage::Calendar => "calendar",
                SubmitPage::ErrorWizard => "error-wizard",
            };
            bail!(
                "Hilan {page_label} form for {} does not expose a Project picker on {}; cannot apply --project.",
                submit.date.strftime("%Y-%m-%d"),
                row_name
            );
        }
        let resolved = match resolved_project {
            Some(project) => project.clone(),
            None => {
                crate::api::resolve_project(
                    client,
                    submit.date,
                    &employee_id,
                    project_query,
                    submit.project_exact_id,
                )
                .await?
            }
        };
        resolved_project_name = Some(resolved.name.clone());
        resolved_project_id = Some(resolved.id.clone());
        overrides.push((project_text_key.clone(), resolved.name));
        overrides.push((project_value_key, resolved.id));
    }

    if needs_completion_checkbox {
        overrides.push((completion_key.clone(), "on".to_string()));
    }

    let script_box_key = match page {
        SubmitPage::Calendar => "ctl00$mp$scriptBox",
        SubmitPage::ErrorWizard => "ctl00$mp$ScriptBox",
    };
    overrides.push((
        script_box_key.to_string(),
        replay_fields
            .get(script_box_key)
            .cloned()
            .unwrap_or_default(),
    ));
    overrides.push((
        "H-XSRF-Token".to_string(),
        replay_fields
            .get("H-XSRF-Token")
            .cloned()
            .unwrap_or_default(),
    ));

    // Build the DirtyFields JSON that Hilan requires to confirm which fields changed.
    // Without this, the server silently ignores all form field updates.
    let include_completion_dirty = page == SubmitPage::Calendar || needs_completion_dirty;
    let dirty_fields_json = build_dirty_fields_json(
        submit,
        short_employee_id,
        object_id,
        row_name,
        include_completion_dirty,
    );
    let reports_grid_key = format!(
        "ctl00_mp_RG_Days_{}_{:04}_{:02}_reportsGrid_data",
        employee_id,
        submit.date.year(),
        submit.date.month()
    );
    overrides.push((reports_grid_key.clone(), dirty_fields_json));
    overrides.push((
        "ReportPageMode".to_string(),
        match page {
            SubmitPage::Calendar => "2",
            SubmitPage::ErrorWizard => "Days",
        }
        .to_string(),
    ));
    overrides.push((
        "hiddenInputToUpdateATBuffer_CommonToolkitScripts".to_string(),
        "1".to_string(),
    ));
    if page == SubmitPage::Calendar {
        overrides.push(("__NextBtnState".to_string(), "false".to_string()));
        overrides.push(("__PrevBtnState".to_string(), "false".to_string()));
    }
    // The button name/value pair (browser sends this even on async postback)
    overrides.push((button_name.clone(), button_value.to_string()));

    let override_refs: Vec<(&str, &str)> = overrides
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();

    let payload_display = format_form_fields_for_display(&replay_fields, &override_refs);
    let posted = |key: &str| {
        let changed = overrides.iter().rev().find(|(name, _)| name == key);
        non_empty(changed.map(|(_, value)| value).or(replay_fields.get(key)))
    };
    let day = WriteDay {
        date: submit.date,
        attendance_type_code: posted(&type_key),
        entry_time: posted(&entry_key),
        exit_time: posted(&exit_key),
        project: posted(&project_text_key),
        ..Default::default()
    };

    if execute {
        let reply = client
            .post_aspx_async_write(
                url,
                &replay_fields,
                &override_refs,
                "ctl00$ms",
                &button_name,
                false, // state-changing write — must NOT be retried
            )
            .await;
        let unanswered = match reply {
            Ok(response) => {
                dump_debug_html(
                    &format!("submit-response-{}", submit.date.strftime("%Y-%m-%d")),
                    &response,
                );
                if let Some(message) = extract_submit_error_message(&response) {
                    bail!("Hilan rejected attendance submit: {message}");
                }
                None
            }
            // The calendar readback below can still settle an unanswered save.
            Err(err) if page == SubmitPage::Calendar && err.is::<WriteOutcomeUnknown>() => {
                Some(err)
            }
            Err(err) => {
                return Err(err.context(format!("submit attendance form for {}", submit.date)))
            }
        };
        if page == SubmitPage::Calendar {
            let verify = async {
                let (readback, _) = load_calendar_submit_form(client, url, submit.date).await?;
                verify_saved_calendar_row(
                    &readback,
                    &employee_id,
                    short_employee_id,
                    row_name,
                    object_id,
                    submit,
                    resolved_project_id.as_deref(),
                )
            }
            .await;
            match verify {
                Ok(project_id) => resolved_project_id = project_id.or(resolved_project_id),
                Err(err) => {
                    let mut reason = format!("{err:#}");
                    if let Some(unanswered) = unanswered {
                        reason = format!("{unanswered:#}; readback: {reason}");
                    }
                    // The save and the readback can each carry the prefix that the error adds.
                    let reason = reason.replace(WRITE_OUTCOME_UNKNOWN, "");
                    return Err(WriteOutcomeUnknown(reason).into());
                }
            }
        }
    }

    Ok(SubmitPreview {
        url: url.to_string(),
        button_name,
        button_value: button_value.to_string(),
        employee_id,
        payload_display,
        resolved_project: resolved_project_name,
        resolved_project_id,
        executed: execute,
        day,
    })
}

/// Build the `DirtyFields` JSON that Hilan requires to confirm field changes.
/// Without this, the server silently discards the POST.
fn build_dirty_fields_json(
    submit: &AttendanceChange,
    short_employee_id: u32,
    object_id: &str,
    row_name: &str,
    completion_to_standard: bool,
) -> String {
    // The browser marks the full editable row dirty even when the values are blank.
    let mut dirty = vec![
        "\"ManualEntry\":true",
        "\"ManualExit\":true",
        "\"Comment\":true",
        "\"Symbol.SymbolId\":true",
    ];
    if submit.project.is_some() {
        dirty.push("\"Project.ProjectForView\":true");
    }
    if completion_to_standard {
        dirty.push("\"CompletionToStandard\":true");
    }
    format!(
        "[{{\"DirtyFields\":{{{}}},\"EmployeeId\":{},\"IsRangeObject\":false,\"ReportDate\":\"{}-{}-{}\",\"RequestRowName\":\"{}\",\"ReportTypeName\":\"RG\",\"ObjectId\":\"{}\"}}]",
        dirty.join(","),
        short_employee_id,
        submit.date.year(),
        submit.date.month(),
        submit.date.day(),
        row_name,
        object_id,
    )
}

fn compose_submit_preview_steps(
    mut final_preview: SubmitPreview,
    earlier_steps: &[(&'static str, SubmitPreview)],
    final_label: &'static str,
) -> SubmitPreview {
    if earlier_steps.is_empty() {
        return final_preview;
    }

    let mut steps: Vec<(&str, &SubmitPreview)> = earlier_steps
        .iter()
        .map(|(label, preview)| (*label, preview))
        .collect();
    steps.push((final_label, &final_preview));
    let rendered = render_step_list(&steps);
    final_preview.payload_display = rendered;
    final_preview.day.replaces = replaced_by_steps(
        earlier_steps
            .iter()
            .map(|(_, step)| step)
            .chain([&final_preview]),
    );
    final_preview
}

pub(crate) fn render_submit_preview_step(
    step_number: usize,
    label: &str,
    preview: &SubmitPreview,
) -> String {
    format!(
        "Step {step_number}: {label}\nTarget URL: {}\nButton: {} = {}\n{}",
        preview.url, preview.button_name, preview.button_value, preview.payload_display
    )
}

/// Render a list of labeled submit steps as a single display string joined by
/// blank lines. Returned verbatim by both the attendance composer and the
/// provider preview helper so the two render identical output.
pub(crate) fn render_step_list(steps: &[(&str, &SubmitPreview)]) -> String {
    steps
        .iter()
        .enumerate()
        .map(|(index, (label, preview))| render_submit_preview_step(index + 1, label, preview))
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn is_conflicting_report_error(err: &anyhow::Error) -> bool {
    err.to_string()
        .contains(CONFLICTING_REPORT_MESSAGE_FRAGMENT)
}

fn calendar_page_url(client: &HilanClient) -> String {
    format!(
        "{}/Hilannetv2/Attendance/calendarpage.aspx?isOnSelf=true",
        client.base_url
    )
}

fn calendar_grid_dom_id(employee_id: &str, date: Date) -> String {
    format!(
        "ctl00_mp_RG_Days_{}_{:04}_{:02}_reportsGrid",
        employee_id,
        date.year(),
        date.month()
    )
}

fn parse_calendar_existing_reports_checked(
    html: &str,
    employee_id: &str,
    date: Date,
) -> Result<(Vec<CalendarExistingReport>, bool)> {
    let dom_rows = parse_calendar_report_rows_from_dom(html, employee_id, date)?;
    pair_calendar_reports(html, date, dom_rows)
}

fn pair_calendar_reports(
    html: &str,
    date: Date,
    dom_rows: Vec<ParsedCalendarReportRow>,
) -> Result<(Vec<CalendarExistingReport>, bool)> {
    if dom_rows.is_empty() {
        let verified = parse_row_data_entries(html, date)
            .map(|rows| rows.iter().all(|r| r.id == EMPTY_OBJECT_ID))
            .unwrap_or(false);
        return Ok((Vec::new(), verified));
    }

    let data_rows = parse_row_data_entries(html, date)?;
    // A new slot can display a default via td[ov] even though Hilan has
    // no saved symbol. Never turn that default into a report or a save receipt.
    if let ([dom], [data]) = (dom_rows.as_slice(), data_rows.as_slice()) {
        if data.id == EMPTY_OBJECT_ID
            && data.symbol.is_none()
            && !data.is_range
            && row_data_report_date_to_iso_utc(data).is_some()
            && dom.matches_target_scope
            && extract_request_row_name(&dom.row_name) == "row_0_0"
            && dom.symbol_from_cell
            && !dom.is_absence
            && dom.entry_time.as_deref() == Some("")
            && dom.exit_time.as_deref() == Some("")
            && dom.time_cells_empty
            && dom.project_is_empty
        {
            return Ok((Vec::new(), true));
        }
    }

    let dom_count = dom_rows.len();
    let mut used = vec![false; data_rows.len()];
    let mut reports = Vec::with_capacity(dom_count);
    let mut all_symbol_matched = true;

    for dom_row in dom_rows {
        if !dom_row.symbol_explicitly_selected || !dom_row.matches_target_scope {
            all_symbol_matched = false;
        }
        // Preserve `main`'s pairing rule (including `None == None` for blank
        // rows) separately from `reports_verified`.
        let matching_indices: Vec<usize> = data_rows
            .iter()
            .enumerate()
            .filter_map(|(idx, row)| {
                (!used[idx]
                    && dom_row.symbol_code.as_deref()
                        == row.symbol.as_ref().and_then(|s| s.first.as_deref()))
                .then_some(idx)
            })
            .collect();
        let match_idx = match matching_indices.as_slice() {
            [only] => Some(*only),
            [first, ..] => {
                // Multiple distinct server records share this symbol; retain
                // first-unused pairing for legacy submits, but mark unverified
                // so project mode rejects before any write.
                all_symbol_matched = false;
                Some(*first)
            }
            [] => {
                // Legacy fallback: retain first-unused pairing for non-project
                // submits, but mark the row list unverified for project mode.
                all_symbol_matched = false;
                used.iter().position(|is_used| !is_used)
            }
        };

        let Some(idx) = match_idx else {
            all_symbol_matched = false;
            continue;
        };
        used[idx] = true;
        let row = &data_rows[idx];
        let report_date_iso_utc = row_data_report_date_to_iso_utc(row).ok_or_else(|| {
            anyhow!(
                "parse row-data report date for {}",
                date.strftime("%Y-%m-%d")
            )
        })?;
        reports.push(CalendarExistingReport {
            object_id: row.id.clone(),
            employee_id: row.employee_id,
            row_name: dom_row.row_name,
            symbol_code: dom_row
                .symbol_code
                .or_else(|| row.symbol.as_ref().and_then(|symbol| symbol.first.clone())),
            symbol_name: dom_row
                .symbol_name
                .or_else(|| row.symbol.as_ref().and_then(|symbol| symbol.second.clone())),
            is_absence: dom_row.is_absence,
            report_date_iso_utc,
            is_range: row.is_range,
            entry_time: non_empty(dom_row.entry_time.as_ref()),
            exit_time: non_empty(dom_row.exit_time.as_ref()),
            project_id: dom_row.project_id,
        });
    }

    let all_populated_matched = data_rows
        .iter()
        .enumerate()
        .all(|(idx, row)| used[idx] || row.id == EMPTY_OBJECT_ID);
    let verified = all_symbol_matched && reports.len() == dom_count && all_populated_matched;
    Ok((reports, verified))
}

#[cfg(test)]
fn parse_calendar_existing_reports(
    html: &str,
    employee_id: &str,
    date: Date,
) -> Result<Vec<CalendarExistingReport>> {
    parse_calendar_existing_reports_checked(html, employee_id, date).map(|(reports, _)| reports)
}

fn parse_calendar_report_rows_from_dom(
    html: &str,
    employee_id: &str,
    date: Date,
) -> Result<Vec<ParsedCalendarReportRow>> {
    let document = Html::parse_document(html);
    let row_selector = Selector::parse(r#"tr[id*="_EmployeeReports_row_"]"#)
        .map_err(|e| anyhow!("selector parse error: {e}"))?;
    let select_selector =
        Selector::parse("select").map_err(|e| anyhow!("selector parse error: {e}"))?;
    let option_selector =
        Selector::parse("option").map_err(|e| anyhow!("selector parse error: {e}"))?;

    let expected_row_prefix = format!(
        "RG_Days_{}_{:04}_{:02}_EmployeeReports_row_",
        employee_id,
        date.year(),
        date.month()
    );
    let mut rows = Vec::new();
    for row in document.select(&row_selector) {
        let Some(row_id) = row.value().attr("id") else {
            continue;
        };
        let Some(suffix) = row_id.split("_EmployeeReports_row_").nth(1) else {
            continue;
        };
        let Some(select) = row.select(&select_selector).next() else {
            continue;
        };
        let explicit_selected = select
            .select(&option_selector)
            .find(|option| option.value().attr("selected").is_some())
            .or_else(|| {
                // Hilanet's calendar grid also records the server-selected symbol
                // in the enclosing `<td>`'s `ov="..."` attribute when omitting
                // `selected="selected"` on the default `<option>`.
                let td_ov = select
                    .parent()
                    .and_then(scraper::ElementRef::wrap)
                    .and_then(|td| td.value().attr("ov"))
                    .map(str::trim)
                    .filter(|ov| !ov.is_empty())?;
                select
                    .select(&option_selector)
                    .find(|option| option.value().attr("value") == Some(td_ov))
            });
        let symbol_explicitly_selected = explicit_selected.is_some();
        let selected = explicit_selected.or_else(|| {
            select
                .select(&option_selector)
                .find(|option| option.value().attr("value").is_some_and(|v| !v.is_empty()))
        });
        let symbol_code = selected
            .as_ref()
            .and_then(|option| option.value().attr("value"))
            .filter(|value| !value.is_empty())
            .map(ToString::to_string);
        let symbol_name = selected
            .as_ref()
            .map(|option| option.text().collect::<String>().trim().to_string());
        // A missing time control is not proof that Hilan cleared it.
        let prefix = day_field_prefix(employee_id, date);
        let row_name = format!("row_{suffix}");
        let unique_input = |name: String| {
            let mut controls = row
                .select(&INPUT_SEL)
                .filter(|input| input.value().attr("name") == Some(&name));
            let input = controls.next()?;
            controls.next().is_none().then_some(input)
        };
        let time_value = |field: &str| {
            let Some(input) = unique_input(calendar_row_field(&prefix, field, &row_name)) else {
                return (None, false);
            };
            // Readback prefers the input, including an explicit clear. An empty
            // slot also needs independent evidence from the enclosing cell.
            let cell = input.parent().and_then(ElementRef::wrap);
            let value = input
                .value()
                .attr("value")
                .or_else(|| cell?.value().attr("ov"))
                .map(|value| value.trim().to_owned());
            let cell_empty = input
                .ancestors()
                .filter_map(ElementRef::wrap)
                .find(|element| element.value().name() == "td")
                .is_some_and(|cell| {
                    cell.value().attr("ov").is_none_or(|v| v.trim().is_empty())
                        && cell_visible_text(&cell).is_empty()
                });
            (value, cell_empty)
        };
        let (entry_time, entry_cell_empty) = time_value(FIELD_MANUAL_ENTRY);
        let (exit_time, exit_cell_empty) = time_value(FIELD_MANUAL_EXIT);
        // Hilanet creates the hidden project field on demand. Only absence
        // or a single blank hidden input proves the slot has no project.
        let project_name = format!("{prefix}$cellOf_{FIELD_PROJECT}_{row_name}$ctl00$value");
        let mut controls = row
            .descendants()
            .filter_map(ElementRef::wrap)
            .filter(|element| element.value().attr("name") == Some(&project_name));
        let project_value = match (controls.next(), controls.next()) {
            (None, None) => Some(""),
            (Some(input), None)
                if input.value().name() == "input"
                    && input.value().attr("type") == Some("hidden") =>
            {
                input.value().attr("value")
            }
            _ => None,
        };
        let project_id = project_value
            .and_then(|value| value.split('|').next())
            .filter(|id| !id.trim().is_empty())
            .map(ToString::to_string);
        let is_absence = selected.as_ref().and_then(|option| {
            option
                .value()
                .attr("isAbsenceSymbol")
                .or_else(|| option.value().attr("isabsencesymbol"))
        }) == Some("true");

        rows.push(ParsedCalendarReportRow {
            row_name: delete_row_name(employee_id, date, suffix),
            entry_time,
            exit_time,
            project_id,
            time_cells_empty: entry_cell_empty && exit_cell_empty,
            project_is_empty: project_value.is_some_and(|value| value.trim().is_empty()),
            symbol_code,
            symbol_name,
            is_absence,
            symbol_explicitly_selected,
            symbol_from_cell: explicit_selected.is_some_and(|option| {
                option.value().attr("selected").is_none()
                    && select.value().attr("name")
                        == Some(calendar_row_field(&prefix, FIELD_SYMBOL, &row_name).as_str())
            }),
            matches_target_scope: row_id.contains(&expected_row_prefix),
        });
    }

    Ok(rows)
}

fn parse_row_data_entries(html: &str, date: Date) -> Result<Vec<RowDataEntry>> {
    let row_date = format!("{}-{}-{}", date.year(), date.month(), date.day());
    let raw = extract_row_data_json_for_date(html, &row_date)
        .ok_or_else(|| anyhow!("missing RowData JSON for {}", date.strftime("%Y-%m-%d")))?;
    let decoded: String = serde_json::from_str(&format!("\"{raw}\"")).with_context(|| {
        format!(
            "decode RowData JSON string for {}",
            date.strftime("%Y-%m-%d")
        )
    })?;
    let rows: Vec<RowDataEntry> = serde_json::from_str(&decoded)
        .with_context(|| format!("parse RowData array for {}", date.strftime("%Y-%m-%d")))?;
    let mut unique: Vec<RowDataEntry> = Vec::new();
    for row in rows {
        if row.is_report_deleted {
            continue;
        }
        if let Some(existing) = unique.iter().find(|existing| existing.id == row.id) {
            if row.id == EMPTY_OBJECT_ID && existing != &row {
                bail!("conflicting empty calendar slots for {date}");
            }
            continue;
        }
        unique.push(row);
    }
    Ok(unique)
}

fn extract_row_data_json_for_date<'a>(html: &'a str, row_date: &str) -> Option<&'a str> {
    let needle = "RowData\":\"";
    let row_date_needle = format!("\",\"RowDate\":\"{row_date}\"");
    let row_date_start = html.find(&row_date_needle)?;
    let start = html[..row_date_start].rfind(needle)?;
    let content_start = start + needle.len();
    Some(&html[content_start..row_date_start])
}

/// Whether Hilan rendered the selected day's save button as disabled.
///
/// The `CanBeChanged` flag in `HReportsGridRowBehavior` is NOT a reliable
/// signal: Hilan serializes it as `false` even for days it accepts edits
/// for. Locked days (outside the self-service window) are instead rendered
/// with `disabled="disabled"` on the grid's edit inputs and save button.
fn calendar_save_button_disabled(html: &str, date: Date) -> Option<bool> {
    let document = Html::parse_document(html);
    let name_suffix = format!("_{:04}_{:02}$btnSave", date.year(), date.month());
    let id_suffix = format!("_{:04}_{:02}_btnSave", date.year(), date.month());
    document
        .select(&INPUT_SEL)
        .find(|input| {
            let value = input.value();
            value
                .attr("name")
                .is_some_and(|name| name.contains("$RG_Days_") && name.ends_with(&name_suffix))
                || value
                    .attr("id")
                    .is_some_and(|id| id.contains("_RG_Days_") && id.ends_with(&id_suffix))
        })
        .map(|input| input.value().attr("disabled").is_some())
}

fn calendar_editable_range(html: &str) -> Option<(Date, Date)> {
    let min = json_date_value(html, "\"MinDate\":\"")?;
    let max = json_date_value(html, "\"MaxDate\":\"")?;
    Some((min, max))
}

fn json_date_value(html: &str, needle: &str) -> Option<Date> {
    let start = html.find(needle)? + needle.len();
    let date = html.get(start..start + "YYYY-MM-DD".len())?;
    Date::strptime("%Y-%m-%d", date).ok()
}

fn row_data_report_date_to_iso_utc(row: &RowDataEntry) -> Option<String> {
    let raw = if row.is_range {
        row.from_date.as_deref().unwrap_or(&row.report_date)
    } else {
        &row.report_date
    };
    aspx_json_date_to_iso_utc(raw)
}

fn aspx_json_date_to_iso_utc(raw: &str) -> Option<String> {
    let millis = raw
        .strip_prefix("/Date(")?
        .strip_suffix(")/")?
        .parse::<i64>()
        .ok()?;
    let timestamp = Timestamp::from_millisecond(millis).ok()?;
    Some(format!("{timestamp:.3}"))
}

fn delete_row_name(employee_id: &str, date: Date, suffix: &str) -> String {
    format!(
        "{}$cellOf_SysColumn_Delete_EmployeeReports_row_{}$sysCol_EmployeeReports_row_{}",
        day_field_prefix(employee_id, date),
        suffix,
        suffix
    )
}

fn merge_deleted_report_context(
    previous: CalendarSubmitContext,
    mut refreshed: CalendarSubmitContext,
    deleted_object_id: &str,
    response_has_grid: bool,
) -> CalendarSubmitContext {
    if refreshed.reports.is_empty() && !refreshed.reports_verified {
        refreshed.reports = previous.reports;
        if !response_has_grid {
            refreshed.reports_verified = previous.reports_verified;
        }
    }
    if !response_has_grid && refreshed.picker_rows.is_empty() {
        refreshed.picker_rows = previous.picker_rows;
    }
    refreshed
        .reports
        .retain(|existing| existing.object_id != deleted_object_id);
    refreshed
}

fn merge_delta_fields(
    base_fields: &BTreeMap<String, String>,
    entries: &BTreeMap<(String, String), String>,
) -> BTreeMap<String, String> {
    let mut fields = base_fields.clone();

    for ((entry_type, entry_id), content) in entries {
        if entry_type == "hiddenField" {
            fields.insert(entry_id.clone(), content.clone());
        }
    }

    for ((entry_type, _), content) in entries {
        if entry_type != "updatePanel" {
            continue;
        }
        for (name, value) in parse_aspx_fragment_fields(content) {
            fields.insert(name, value);
        }
    }

    fields
}

fn parse_aspx_fragment_fields(fragment: &str) -> BTreeMap<String, String> {
    let wrapped = format!(r#"<html><body><form id="aspnetForm">{fragment}</form></body></html>"#);
    crate::client::parse_aspx_form_fields(&wrapped)
}

fn extract_submit_error_message(response: &str) -> Option<String> {
    let entries = crate::client::parse_aspx_delta(response);
    for ((entry_type, _), content) in &entries {
        if entry_type == "scriptStartupBlock" || entry_type == "scriptBlock" {
            if let Some(message) = extract_js_message(content) {
                return Some(message);
            }
        }
    }
    extract_js_message(response)
}

fn extract_js_message(text: &str) -> Option<String> {
    for prefix in ["alert('", "HWarning('", "HError('"] {
        if let Some(start) = text.find(prefix) {
            let rest = &text[start + prefix.len()..];
            if let Some(end) = rest.find("')") {
                return Some(rest[..end].to_string());
            }
        }
    }
    None
}

fn selected_row_date(html: &str) -> Option<Date> {
    // Hilan serializes RowDate without zero-padding on month/day,
    // e.g. `"RowDate":"2026-4-9"` rather than `"2026-04-09"`. Parse manually.
    // Use escaped quotes (not raw strings — `"#` would terminate r#"..."# early).
    let needle = "\"RowDate\":\"";
    let start = html.find(needle)?;
    let rest = &html[start + needle.len()..];
    let end = rest.find('"')?;
    let raw = &rest[..end];
    let parts: Vec<&str> = raw.split('-').collect();
    if parts.len() != 3 {
        return None;
    }
    let (y, m, d) = (
        parts[0].parse().ok()?,
        parts[1].parse().ok()?,
        parts[2].parse().ok()?,
    );
    Date::new(y, m, d).ok()
}

fn calendar_row_field(prefix: &str, field: &str, row_name: &str) -> String {
    format!("{prefix}$cellOf_{field}_{row_name}${field}_{row_name}")
}

fn day_field_prefix(employee_id: &str, date: Date) -> String {
    format!(
        "ctl00$mp$RG_Days_{}_{:04}_{:02}",
        employee_id,
        date.year(),
        date.month()
    )
}

fn month_field_value(date: Date) -> String {
    format!("01/{:02}/{:04}", date.month(), date.year())
}

fn displayed_month(fields: &BTreeMap<String, String>) -> Result<Date> {
    let raw = fields
        .get("ctl00$mp$currentMonth")
        .ok_or_else(|| anyhow!("calendar page is missing ctl00$mp$currentMonth"))?;
    let parsed = Date::strptime("%d/%m/%Y", raw)
        .with_context(|| format!("parse displayed month from '{raw}'"))?;
    Ok(parsed.first_of_month())
}

fn calendar_selected_day_value(day: Date) -> String {
    // Inferred from the captured Hilanet payload where 2026-04-10 maps to 9596.
    const EPOCH: Date = date(2000, 1, 1);
    (day - EPOCH).get_days().to_string()
}

fn blank_calendar_day(date: Date) -> CalendarDay {
    CalendarDay {
        date,
        day_name: date.strftime("%a").to_string(),
        has_error: false,
        error_message: None,
        entry_time: None,
        exit_time: None,
        attendance_type: None,
        total_hours: None,
        source: AttendanceSource::Unreported,
    }
}

fn dump_debug_html(label: &str, content: &str) {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !ENABLED.get_or_init(|| std::env::var("SHAON_DUMP_HTML").is_ok()) {
        return;
    }
    let dump_path = format!("/tmp/shaon-{label}.html");
    let _ = std::fs::write(&dump_path, content);
    tracing::debug!("{label}: {} bytes → {dump_path}", content.len());
}

#[cfg(fuzzing)]
#[doc(hidden)]
pub mod properties;

#[cfg(test)]
mod tests {
    use super::*;
    use scraper::Html;

    #[test]
    fn test_extract_day_number_strict_time_strings() {
        assert_eq!(extract_day_number_strict("09:00"), None);
        assert_eq!(extract_day_number_strict("12:30-18:00"), None);
        assert_eq!(extract_day_number_strict("9:00"), None);
        assert_eq!(extract_day_number_strict("23:59"), None);
        assert_eq!(extract_day_number_strict("0:00"), None);
    }

    #[test]
    fn test_extract_day_number_strict_valid_days() {
        assert_eq!(extract_day_number_strict("9"), Some(9));
        assert_eq!(extract_day_number_strict("9 Sunday"), Some(9));
        assert_eq!(extract_day_number_strict("31"), Some(31));
        assert_eq!(extract_day_number_strict("1"), Some(1));
        assert_eq!(extract_day_number_strict(" 15 "), Some(15));
        assert_eq!(extract_day_number_strict("28"), Some(28));
    }

    #[test]
    fn test_extract_day_number_strict_invalid() {
        assert_eq!(extract_day_number_strict("0"), None);
        assert_eq!(extract_day_number_strict("32"), None);
        assert_eq!(extract_day_number_strict("abc"), None);
        assert_eq!(extract_day_number_strict(""), None);
        assert_eq!(extract_day_number_strict("  "), None);
        assert_eq!(extract_day_number_strict("100"), None);
    }

    #[test]
    fn live_employee_wrapper_cell_does_not_expand_all_dropdown_options() {
        let row = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/calendar/calendar-row0.html"
        ));
        let html = format!("<table><tbody>{row}</tbody></table>");
        let document = Html::parse_document(&html);
        let employee_wrapper_cell = document
            .select(&ROW_0_TOP_CELL_SEL)
            .nth(2)
            .expect("employee wrapper cell");

        let text = cell_visible_text(&employee_wrapper_cell);

        assert_eq!(text, "work day");
    }

    #[test]
    fn live_calendar_row_parses_default_work_day_type() {
        let row = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/calendar/calendar-row0.html"
        ));
        let html = format!("<html><body><table><tbody>{row}</tbody></table></body></html>");
        let month = Date::new(2026, 4, 1).unwrap();

        let days = parse_calendar_html(&html, month).expect("parse live calendar row fixture");
        let expected_date = Date::new(2026, 4, 10).unwrap();
        let day = days
            .iter()
            .find(|day| day.date == expected_date)
            .expect("day 2026-04-10");

        assert_eq!(day.attendance_type.as_deref(), Some("work day"));
    }

    #[test]
    fn visual_calendar_cell_parses_work_day_from_message_text() {
        let html = r#"
            <html><body><table><tbody><tr>
                <td class="cDIES" Days="9437" tabindex="0" aria-label="2">
                    <table class="iDSIE">
                        <tr class="dayImageNumberContainer">
                            <td class="dTS">2</td>
                            <td class="imageContainerStyle"></td>
                        </tr>
                        <tr>
                            <td class="calendarMessageCell" colspan="2"><div class="cDM">6:55</div></td>
                        </tr>
                    </table>
                </td>
            </tr></tbody></table></body></html>
        "#;
        let month = Date::new(2025, 11, 1).unwrap();

        let days = parse_calendar_html(html, month).expect("parse visual calendar work day");
        let day = days
            .iter()
            .find(|day| day.date == Date::new(2025, 11, 2).unwrap())
            .expect("day 2025-11-02");

        assert_eq!(day.entry_time, None);
        assert_eq!(day.total_hours.as_deref(), Some("6:55"));
        assert_eq!(day.attendance_type.as_deref(), Some("work day"));
        assert_eq!(day.source, AttendanceSource::UserReported);
        assert!(day.is_reported());
        assert!(!day.has_error);
    }

    #[test]
    fn status_details_match_reversed_indexed_days_and_keep_totals() {
        fn day(day: i8, entry: &str) -> CalendarDay {
            CalendarDay {
                date: Date::new(2026, 12, day).unwrap(),
                day_name: String::new(),
                has_error: false,
                error_message: None,
                entry_time: None,
                exit_time: None,
                attendance_type: Some(LABEL_WORK_DAY.to_string()),
                total_hours: Some(entry.to_string()),
                source: AttendanceSource::UserReported,
            }
        }
        fn selected_day(day: i8, entry: &str, exit: &str) -> String {
            format!(
                r#"<table><tr id="ctl00_mp_RG_Days_460627_2026_12_row_{day}">
                <td id="cellOf_ReportDate_row_{day}" ov="{day:02}/12 יום"></td><td><table>
                <tr id="ctl00_mp_RG_Days_460627_2026_12_EmployeeReports_row_{day}_1">
                <td><input name="ctl00$mp$RG_Days_460627_2026_12$cellOf_ManualEntry_EmployeeReports_row_{day}_1$ManualEntry_EmployeeReports_row_{day}_1" value="{entry}" /></td>
                <td><input name="ctl00$mp$RG_Days_460627_2026_12$cellOf_ManualExit_EmployeeReports_row_{day}_1$ManualExit_EmployeeReports_row_{day}_1" value="{exit}" /></td>
                </tr></table></td></tr></table>"#
            )
        }
        let mut calendar = MonthCalendar {
            month: Date::new(2026, 12, 1).unwrap(),
            employee_id: "460627".to_string(),
            days: vec![day(1, "9:00"), day(2, "9:00"), day(3, "09:00")],
        };
        let html = format!(
            "{}{}",
            selected_day(2, "09:00:00", "18:00:00"),
            selected_day(1, "09:00", "17:45")
        );
        merge_status_details(&mut calendar, &html);
        assert_eq!(calendar.days[0].entry_time.as_deref(), Some("09:00"));
        assert_eq!(calendar.days[0].exit_time.as_deref(), Some("17:45"));
        assert_eq!(calendar.days[0].total_hours.as_deref(), Some("9:00"));
        assert_eq!(calendar.days[1].entry_time.as_deref(), Some("09:00"));
        assert_eq!(calendar.days[1].exit_time.as_deref(), Some("18:00"));
        assert_eq!(calendar.days[1].total_hours.as_deref(), Some("9:00"));
        assert_eq!(calendar.days[2].entry_time, None);
        assert_eq!(calendar.days[2].exit_time, None);

        let mut ambiguous = MonthCalendar {
            days: vec![day(1, "9:00")],
            ..calendar
        };
        let html = format!(
            "{}{}",
            selected_day(1, "09:00", "17:45"),
            selected_day(1, "09:00", "18:00")
        );
        merge_status_details(&mut ambiguous, &html);
        assert_eq!(ambiguous.days[0].entry_time, None);
        assert_eq!(ambiguous.days[0].exit_time, None);
        assert_eq!(ambiguous.days[0].total_hours.as_deref(), Some("9:00"));

        let split = selected_day(1, "09:00", "18:00")
            .replace(r#"value="18:00""#, r#"value="""#)
            .replace("</tr></table></td></tr></table>", r#"</tr><tr><td><input name="ctl00$mp$RG_Days_460627_2026_12$cellOf_ManualExit_EmployeeReports_row_1_2$ManualExit_EmployeeReports_row_1_2" value="18:00" /></td></tr></table></td></tr></table>"#);
        let mut split_calendar = MonthCalendar {
            days: vec![day(1, "9:00")],
            ..ambiguous
        };
        merge_status_details(&mut split_calendar, &split);
        assert_eq!(split_calendar.days[0].entry_time, None);
        assert_eq!(split_calendar.days[0].exit_time, None);

        let duplicate_exit = selected_day(1, "09:00", "18:00").replace(
            "</tr></table></td></tr></table>",
            r#"</tr><tr><td><input name="ctl00$mp$RG_Days_460627_2026_12$cellOf_ManualExit_EmployeeReports_row_1_1$ManualExit_EmployeeReports_row_1_1" value="18:00" /></td></tr></table></td></tr></table>"#,
        );
        let mut duplicate_calendar = MonthCalendar {
            days: vec![day(1, "9:00")],
            ..split_calendar
        };
        merge_status_details(&mut duplicate_calendar, &duplicate_exit);
        assert_eq!(duplicate_calendar.days[0].entry_time, None);
        assert_eq!(duplicate_calendar.days[0].exit_time, None);

        let duplicate_date = selected_day(1, "09:00", "18:00").replace(
            "</td><td><table>",
            r#"</td><td id="cellOf_ReportDate_row_1" ov="01/12 יום"></td><td><table>"#,
        );
        let mut duplicate_date_calendar = MonthCalendar {
            days: vec![day(1, "9:00")],
            ..duplicate_calendar
        };
        merge_status_details(&mut duplicate_date_calendar, &duplicate_date);
        assert_eq!(duplicate_date_calendar.days[0].entry_time, None);
        assert_eq!(duplicate_date_calendar.days[0].exit_time, None);
    }

    #[test]
    fn selected_day_detail_row_enriches_visual_calendar_status() {
        let html = r#"
            <html><body>
                <table><tbody><tr>
                    <td class="cDIES CSD" Days="9612" tabindex="0" aria-label="26" title="9:00">
                        <table class="iDSIE">
                            <tr class="dayImageNumberContainer">
                                <td class="dTS">26</td>
                                <td class="imageContainerStyle"></td>
                            </tr>
                            <tr>
                                <td class="calendarMessageCell" colspan="2"><div class="cDM">9:00</div></td>
                            </tr>
                        </table>
                    </td>
                </tr></tbody></table>
                <table><tbody>
                    <tr id="ctl00_mp_RG_Days_460627_2026_04_row_0">
                        <td id="ctl00_mp_RG_Days_460627_2026_04_cellOf_ReportDate_row_0" ov="26/04 יום&nbsp;א">
                            <span>26/04 יום&nbsp;א</span>
                        </td>
                        <td>
                            <table><tbody>
                                <tr id="ctl00_mp_RG_Days_460627_2026_04_EmployeeReports_row_0_0">
                                    <td>
                                        <input name="ctl00$mp$RG_Days_460627_2026_04$cellOf_ManualEntry_EmployeeReports_row_0_0$ManualEntry_EmployeeReports_row_0_0" value="09:00" />
                                    </td>
                                    <td>
                                        <input name="ctl00$mp$RG_Days_460627_2026_04$cellOf_ManualExit_EmployeeReports_row_0_0$ManualExit_EmployeeReports_row_0_0" value="18:00" />
                                    </td>
                                    <td>
                                        <select name="ctl00$mp$RG_Days_460627_2026_04$cellOf_Symbol.SymbolId_EmployeeReports_row_0_0$Symbol.SymbolId_EmployeeReports_row_0_0">
                                            <option value="0">work day</option>
                                            <option selected="selected" value="120">work from home</option>
                                        </select>
                                    </td>
                                </tr>
                            </tbody></table>
                        </td>
                    </tr>
                </tbody></table>
            </body></html>
        "#;
        let month = Date::new(2026, 4, 1).unwrap();

        let mut days = parse_calendar_html(html, month).expect("parse selected day detail");
        let calendar = MonthCalendar {
            month,
            employee_id: "460627".to_string(),
            days: std::mem::take(&mut days),
        };
        let day = calendar
            .days
            .iter()
            .find(|day| day.date == Date::new(2026, 4, 26).unwrap())
            .expect("day 2026-04-26");

        assert_eq!(
            day.entry_time.as_deref(),
            Some("09:00"),
            "visual duration must not erase real grid entry"
        );
        assert_eq!(day.exit_time.as_deref(), Some("18:00"));
        assert_eq!(day.total_hours.as_deref(), Some("9:00"));
        assert_eq!(day.attendance_type.as_deref(), Some("work from home"));
        assert_eq!(day.source, AttendanceSource::UserReported);
    }

    #[tokio::test]
    async fn duration_only_visual_day_is_already_filled_for_auto_fill() {
        let html = r#"
            <table><tr><td class="cDIES" Days="9441" aria-label="6">
            <table><tr><td class="dTS">6</td></tr><tr><td class="calendarMessageCell">
            <div class="cDM">05:55</div></td></tr></table></td></tr></table>
        "#;
        let month = Date::new(2025, 11, 1).unwrap();
        let calendar = MonthCalendar {
            month,
            employee_id: "460627".to_string(),
            days: parse_calendar_html(html, month).expect("parse real visual calendar"),
        };
        let result = hr_core::use_cases::auto_fill(
            &mut NoWriteProvider,
            &calendar,
            hr_core::use_cases::AutoFillOptions {
                type_code: Some("0".to_string()),
                type_display: "work day".to_string(),
                hours: Some(("09:00".to_string(), "18:00".to_string())),
                project: None,
                include_weekends: false,
                mode: hr_core::WriteMode::Execute,
                max_days: 5,
                today: Date::new(2025, 11, 6).unwrap(),
            },
        )
        .await
        .expect("duration-only day must not be written");
        assert!(result.filled.is_empty());
        assert_eq!(result.skipped.len(), 1);
        assert_eq!(
            result.skipped[0].reason, "already_filled",
            "real parser must preserve reported duration-only days"
        );
    }

    #[tokio::test]
    async fn untitled_leave_day_is_already_filled_for_auto_fill() {
        let html = r#"
            <table><tr><td class="calendarAbcenseDay" Days="9441" aria-label="6">
            <table><tr><td class="dTS">6</td></tr><tr><td class="calendarMessageCell">
            <div class="cDM">&nbsp;</div></td></tr></table></td></tr></table>
        "#;
        let month = Date::new(2025, 11, 1).unwrap();
        let calendar = MonthCalendar {
            month,
            employee_id: "460627".to_string(),
            days: parse_calendar_html(html, month).expect("parse leave cell"),
        };
        let result = hr_core::use_cases::auto_fill(
            &mut NoWriteProvider,
            &calendar,
            hr_core::use_cases::AutoFillOptions {
                type_code: Some("0".to_string()),
                type_display: "work day".to_string(),
                hours: Some(("09:00".to_string(), "18:00".to_string())),
                project: None,
                include_weekends: false,
                mode: hr_core::WriteMode::DryRun,
                max_days: 5,
                today: Date::new(2025, 11, 6).unwrap(),
            },
        )
        .await
        .expect("preview auto-fill");
        assert_eq!(
            result.summary.total_candidates, 0,
            "auto-fill must not replace a leave day that overview counts as reported"
        );
        assert_eq!(result.skipped[0].reason, "already_filled");
    }

    struct NoWriteProvider;

    #[async_trait::async_trait]
    impl hr_core::AttendanceProvider for NoWriteProvider {
        async fn identity(&mut self) -> Result<hr_core::UserIdentity, hr_core::ProviderError> {
            unimplemented!()
        }
        async fn month_calendar(
            &mut self,
            _month: Date,
        ) -> Result<hr_core::MonthCalendar, hr_core::ProviderError> {
            unimplemented!()
        }
        async fn attendance_types(
            &mut self,
        ) -> Result<Vec<hr_core::AttendanceType>, hr_core::ProviderError> {
            unimplemented!()
        }
        async fn fix_targets(
            &mut self,
            _month: Date,
        ) -> Result<Vec<hr_core::FixTarget>, hr_core::ProviderError> {
            unimplemented!()
        }
        async fn submit_day(
            &mut self,
            _change: &hr_core::AttendanceChange,
            _mode: hr_core::WriteMode,
        ) -> Result<hr_core::WritePreview, hr_core::ProviderError> {
            panic!("duration-only reported day must not be submitted")
        }
        async fn fix_day(
            &mut self,
            _target: &hr_core::FixTarget,
            _change: &hr_core::AttendanceChange,
            _mode: hr_core::WriteMode,
        ) -> Result<hr_core::WritePreview, hr_core::ProviderError> {
            unimplemented!()
        }
    }

    #[test]
    fn visual_calendar_cell_parses_fh_x_as_system_auto_fill() {
        let html = r#"
            <html><body><table><tbody><tr>
                <td class="cDIES cED" Days="9441" tabindex="0" aria-label="6">
                    <table class="iDSIE">
                        <tr class="dayImageNumberContainer">
                            <td class="dTS">6</td>
                            <td class="imageContainerStyle">
                                <span class="calendarIcon mx-1 fh-x"></span>
                            </td>
                        </tr>
                        <tr>
                            <td class="calendarMessageCell" colspan="2"><div class="cDM">&nbsp;</div></td>
                        </tr>
                    </table>
                </td>
            </tr></tbody></table></body></html>
        "#;
        let month = Date::new(2025, 11, 1).unwrap();

        let days = parse_calendar_html(html, month).expect("parse visual calendar absence");
        let day = days
            .iter()
            .find(|day| day.date == Date::new(2025, 11, 6).unwrap())
            .expect("day 2025-11-06");

        assert_eq!(day.attendance_type.as_deref(), Some("vacation"));
        assert_eq!(day.source, AttendanceSource::SystemAutoFill);
        assert!(day.is_auto_filled());
        assert!(!day.is_reported());
        assert!(!day.has_error);
        assert!(day.entry_time.is_none());
    }

    #[test]
    fn visual_calendar_cell_parses_calendar_absence_day_as_user_reported() {
        let html = r#"
            <html><body><table><tbody><tr>
                <td class="calendarAbcenseDay" Days="9255" tabindex="0" aria-label="4" title="vacation">
                    <table class="iDSIE">
                        <tr class="dayImageNumberContainer">
                            <td class="dTS">4</td>
                            <td class="imageContainerStyle"></td>
                        </tr>
                        <tr>
                            <td class="calendarMessageCell" colspan="2"><div class="cDM">&nbsp;</div></td>
                        </tr>
                    </table>
                </td>
            </tr></tbody></table></body></html>
        "#;
        let month = Date::new(2025, 4, 1).unwrap();

        let days = parse_calendar_html(html, month).expect("parse user-reported vacation");
        let day = days
            .iter()
            .find(|day| day.date == Date::new(2025, 4, 4).unwrap())
            .expect("day 2025-04-04");

        assert_eq!(day.attendance_type.as_deref(), Some("vacation"));
        assert_eq!(day.source, AttendanceSource::UserReported);
        assert!(day.is_reported());
        assert!(!day.is_auto_filled());
    }

    #[test]
    fn visual_calendar_cell_parses_holiday_as_holiday_source() {
        let html = r#"
            <html><body><table><tbody><tr>
                <td class="cHD" Days="9521" tabindex="0" aria-label="25" title="חג">
                    <table class="iDSIE">
                        <tr class="dayImageNumberContainer">
                            <td class="dTS">25</td>
                            <td class="imageContainerStyle"></td>
                        </tr>
                        <tr>
                            <td class="calendarMessageCell" colspan="2"><div class="cDM">חג</div></td>
                        </tr>
                    </table>
                </td>
            </tr></tbody></table></body></html>
        "#;
        let month = Date::new(2025, 9, 1).unwrap();

        let days = parse_calendar_html(html, month).expect("parse holiday cell");
        let day = days
            .iter()
            .find(|day| day.date == Date::new(2025, 9, 25).unwrap())
            .expect("day 2025-09-25");

        assert_eq!(day.attendance_type.as_deref(), Some("חג"));
        assert_eq!(day.source, AttendanceSource::Holiday);
        assert!(day.is_reported());
        assert!(!day.is_auto_filled());
    }

    #[test]
    fn displayed_month_reads_hidden_calendar_month() {
        let fields = std::collections::BTreeMap::from([(
            "ctl00$mp$currentMonth".to_string(),
            "01/04/2026".to_string(),
        )]);

        assert_eq!(
            displayed_month(&fields).unwrap(),
            Date::new(2026, 4, 1).unwrap()
        );
    }

    #[test]
    fn shift_month_moves_across_year_boundaries() {
        assert_eq!(
            shift_month(Date::new(2026, 1, 1).unwrap(), -1).unwrap(),
            Date::new(2025, 12, 1).unwrap()
        );
        assert_eq!(
            shift_month(Date::new(2026, 12, 1).unwrap(), 1).unwrap(),
            Date::new(2027, 1, 1).unwrap()
        );
    }

    #[test]
    fn calendar_selection_counts_civil_days_from_hilan_epoch() {
        assert_eq!(calendar_selected_day_value(date(1999, 12, 31)), "-1");
        assert_eq!(calendar_selected_day_value(date(2000, 2, 29)), "59");
        assert_eq!(calendar_selected_day_value(date(2000, 3, 1)), "60");
        assert_eq!(calendar_selected_day_value(date(2026, 4, 10)), "9596");
    }

    #[test]
    fn aspx_report_date_preserves_utc_and_millisecond_precision() {
        for (input, expected) in [
            ("/Date(-1)/", Some("1969-12-31T23:59:59.999Z")),
            ("/Date(0)/", Some("1970-01-01T00:00:00.000Z")),
            ("/Date(100)/", Some("1970-01-01T00:00:00.100Z")),
            ("/Date(86400000)/", Some("1970-01-02T00:00:00.000Z")),
            ("/Date(123+0200)/", None),
            ("/Date(9223372036854775807)/", None),
        ] {
            assert_eq!(aspx_json_date_to_iso_utc(input).as_deref(), expected);
        }
    }

    #[test]
    fn dirty_fields_json_matches_browser_shape_for_completion_submit() {
        let submit = AttendanceChange {
            date: Date::new(2026, 4, 9).unwrap(),
            attendance_type_code: Some("120".to_string()),
            entry_time: None,
            exit_time: None,
            comment: None,
            project: None,
            project_exact_id: false,
            clear_entry: false,
            clear_exit: false,
            clear_comment: false,
            use_default_attendance_type: false,
        };

        let json = build_dirty_fields_json(&submit, 27, EMPTY_OBJECT_ID, "row_0_0", true);

        assert!(json.contains("\"ManualEntry\":true"));
        assert!(json.contains("\"ManualExit\":true"));
        assert!(json.contains("\"Comment\":true"));
        assert!(json.contains("\"Symbol.SymbolId\":true"));
        assert!(json.contains("\"CompletionToStandard\":true"));
        assert!(json.contains("\"EmployeeId\":27"));
        assert!(json.contains("\"ReportDate\":\"2026-4-9\""));
        assert!(json.contains(&format!("\"ObjectId\":\"{}\"", EMPTY_OBJECT_ID)));
    }

    #[test]
    fn dirty_fields_json_uses_passed_object_id() {
        let submit = AttendanceChange {
            date: Date::new(2026, 4, 9).unwrap(),
            attendance_type_code: Some("120".to_string()),
            entry_time: Some("09:00".to_string()),
            exit_time: Some("18:00".to_string()),
            comment: Some("office".to_string()),
            project: None,
            project_exact_id: false,
            clear_entry: false,
            clear_exit: false,
            clear_comment: false,
            use_default_attendance_type: false,
        };

        let json = build_dirty_fields_json(&submit, 27, "report-1", "row_0_0", false);

        assert!(json.contains("\"ObjectId\":\"report-1\""));
        assert!(!json.contains("\"CompletionToStandard\":true"));
        assert!(!json.contains("\"Project.ProjectForView\":true"));

        let mut with_project = submit;
        with_project.project = Some("1001".to_string());
        let json_with_project =
            build_dirty_fields_json(&with_project, 27, "report-1", "row_0_1", false);
        assert!(json_with_project.contains("\"Project.ProjectForView\":true"));
        assert!(json_with_project.contains("\"RequestRowName\":\"row_0_1\""));
    }

    #[test]
    fn calendar_submit_target_preserves_existing_row_without_project_and_requires_uniqueness_with_project(
    ) {
        let date = Date::new(2026, 4, 10).unwrap();
        let make_report = |id: &str, row: &str, sym: &str| CalendarExistingReport {
            object_id: id.to_string(),
            employee_id: 27,
            row_name: format!("ctl00$mp$RG_Days_460627_2026_04$sysCol_EmployeeReports_{row}"),
            symbol_code: Some(sym.to_string()),
            symbol_name: Some("type".to_string()),
            is_absence: false,
            report_date_iso_utc: "2026-04-09T21:00:00.000Z".to_string(),
            is_range: false,
            entry_time: None,
            exit_time: None,
            project_id: None,
        };
        let multi_same_type = CalendarSubmitContext {
            url: "https://example/cal".to_string(),
            date,
            employee_id: "460627".to_string(),
            fields: BTreeMap::new(),
            reports: vec![
                make_report("obj-1", "row_0_1", "120"),
                make_report("obj-2", "row_0_0", "120"),
            ],
            picker_rows: std::collections::BTreeSet::from([
                "row_0_0".to_string(),
                "row_0_1".to_string(),
            ]),
            reports_verified: true,
            type_names: BTreeMap::new(),
        };

        let mut submit = AttendanceChange {
            date,
            attendance_type_code: Some("120".to_string()),
            entry_time: Some("09:00".to_string()),
            exit_time: Some("18:00".to_string()),
            comment: None,
            project: None,
            project_exact_id: false,
            clear_entry: false,
            clear_exit: false,
            clear_comment: false,
            use_default_attendance_type: false,
        };

        // Without --project: preserves the first populated row
        assert_eq!(
            calendar_submit_target(&multi_same_type, &submit).unwrap(),
            ("obj-1", "row_0_1")
        );

        // With --project and multiple same-type rows: rejects as ambiguous
        submit.project = Some("1001".to_string());
        assert!(calendar_submit_target(&multi_same_type, &submit).is_err());

        // With --project and one uniquely matching row among multiple: targets that row
        let unique_match = CalendarSubmitContext {
            reports: vec![
                make_report("obj-1", "row_0_0", "0"),
                make_report("obj-2", "row_0_1", "120"),
            ],
            ..multi_same_type.clone()
        };
        assert_eq!(
            calendar_submit_target(&unique_match, &submit).unwrap(),
            ("obj-2", "row_0_1")
        );

        // With --project and no attendance_type_code on multiple rows: rejects
        submit.attendance_type_code = None;
        assert!(calendar_submit_target(&unique_match, &submit).is_err());

        // With --project and empty day: targets known empty slot
        let empty = CalendarSubmitContext {
            reports: Vec::new(),
            ..multi_same_type
        };
        assert_eq!(
            calendar_submit_target(&empty, &submit).unwrap(),
            (EMPTY_OBJECT_ID, "row_0_0")
        );
    }

    #[test]
    fn extract_picker_rows_parses_form_free_update_panel_delta() {
        let date = Date::new(2026, 4, 10).unwrap();
        let fragment = r#"<table><tr><td><input name="ctl00$mp$RG_Days_460627_2026_04$cellOf_Project.ProjectForView_EmployeeReports_row_0_0$ctl00" type="text" value="Type project code/name" /></td></tr></table>"#;
        let delta = format!("{}|updatePanel|calendarGrid|{}|", fragment.len(), fragment);

        let rows = extract_picker_rows(&delta, "460627", date);
        assert!(
            rows.contains("row_0_0"),
            "form-free updatePanel delta must extract ProjectForView picker row"
        );
    }

    #[test]
    fn saved_calendar_record_requires_the_requested_type_object_and_confirmed_clears() {
        let date = Date::new(2026, 4, 10).unwrap();
        let row = include_str!("../tests/fixtures/calendar/calendar-row0.html");
        let html = format!(
            r#"<table>{row}</table>
            <script>var grid = {{"RowData":"[{{\"ID\":\"work-day\",\"IsRange\":false,\"EmployeeId\":27,\"ReportDate\":\"/Date(1775768400000)/\",\"IsReportDeleted\":false,\"Symbol\":{{\"First\":\"0\"}}}}]","RowDate":"2026-4-10"}};</script>"#
        );
        let mut submit = AttendanceChange {
            date,
            attendance_type_code: Some("120".to_owned()),
            entry_time: None,
            exit_time: None,
            comment: None,
            project: None,
            project_exact_id: false,
            clear_entry: true,
            clear_exit: true,
            clear_comment: false,
            use_default_attendance_type: false,
        };
        let verify = |html: &str, id: &str, submit: &AttendanceChange| {
            verify_saved_calendar_row(html, "999999", 27, "row_0_0", id, submit, None)
        };
        assert!(
            verify(&html, "work-day", &submit).is_err(),
            "a saved work day cannot confirm type 120"
        );
        submit.attendance_type_code = None;
        submit.use_default_attendance_type = true;
        verify(&html, "work-day", &submit).expect("explicit type 0 and two blank time controls");
        assert!(
            verify(&html, "other-record", &submit).is_err(),
            "a reused slot cannot confirm an update"
        );
        let missing_exit = html.replace("ManualExit", "OtherControl");
        assert!(
            verify(&missing_exit, "work-day", &submit).is_err(),
            "a missing exit control cannot confirm a clear"
        );
    }

    #[test]
    fn default_symbol_on_empty_slot_is_not_a_saved_report() {
        let date = Date::new(2026, 4, 10).unwrap();
        let prefix = day_field_prefix("460627", date);
        let symbol = calendar_row_field(&prefix, FIELD_SYMBOL, "row_0_0");
        let entry = calendar_row_field(&prefix, FIELD_MANUAL_ENTRY, "row_0_0");
        let exit = calendar_row_field(&prefix, FIELD_MANUAL_EXIT, "row_0_0");
        let grid = format!(
            r#"<table><tr id="ctl00_mp_RG_Days_460627_2026_04_EmployeeReports_row_0_0">
                <td ov="120"><select name="{symbol}"><option value="120">home</option></select></td>
                <td><input name="{entry}" value=""></td>
                <td><input name="{exit}" value=""></td>
                <td><input name="{prefix}$cellOf_{FIELD_PROJECT}_row_0_0$ctl00"></td>
            </tr></table>"#
        );
        let empty = serde_json::json!({
            "ID": EMPTY_OBJECT_ID, "IsRange": false, "EmployeeId": 27,
            "ReportDate": "/Date(1775768400000)/", "IsReportDeleted": false, "Symbol": null
        });
        let page = |grid: &str, rows: serde_json::Value| {
            let data = serde_json::to_string(&rows.to_string()).unwrap();
            format!(r#"{grid}<script>{{"RowData":{data},"RowDate":"2026-4-10"}}</script>"#)
        };
        let html = page(&grid, serde_json::json!([empty, empty]));
        let parse =
            |html: &str| parse_calendar_existing_reports_checked(html, "460627", date).unwrap();
        let (reports, verified) = parse(&html);
        assert!(verified);
        assert!(reports.is_empty());
        assert!(parse_saved_grid_values(&html, "460627", date, "row_0_0").is_err());

        for field in [&entry, &exit] {
            let grid_with_time = grid.replace(
                &format!(r#"<td><input name="{field}""#),
                &format!(r#"<td ov="09:00"><input name="{field}""#),
            );
            let with_cell_time = page(&grid_with_time, serde_json::json!([empty]));
            assert!(!parse(&with_cell_time).1, "recorded cell time in {field}");
            let visible_time = with_cell_time.replace(r#"<td ov="09:00">"#, "<td>09:00");
            assert!(!parse(&visible_time).1);

            let mut saved = empty.clone();
            saved["ID"] = serde_json::json!("saved");
            saved["Symbol"] = serde_json::json!({"First": "120"});
            let saved_html = page(&grid_with_time, serde_json::json!([saved]));
            let (row, _) = parse_saved_grid_values(&saved_html, "460627", date, "row_0_0").unwrap();
            assert_eq!(row.entry_time.as_deref(), Some(""));
            assert_eq!(row.exit_time.as_deref(), Some(""));
        }

        let name = format!("{prefix}$cellOf_{FIELD_PROJECT}_row_0_0$ctl00$value");
        let with_project =
            |controls: &str| html.replace("</tr>", &format!("<td>{controls}</td></tr>"));
        let blank = format!(r#"<input type="hidden" name="{name}" value="">"#);
        let saved = format!(r#"<input type="hidden" name="{name}" value="1001|alpha">"#);
        assert!(parse(&with_project(&blank)).1);
        for controls in [
            format!("{blank}{saved}"),
            format!("{blank}{blank}"),
            saved,
            format!(r#"<input type="text" name="{name}" value="">"#),
            format!(r#"<input type="hidden" name="{name}">"#),
            format!(r#"<input type="hidden" name="{name}" value="|alpha">"#),
            format!(r#"<textarea name="{name}"></textarea>"#),
        ] {
            assert!(!parse(&with_project(&controls)).1, "{controls}");
        }

        for invalid in [
            html.replace(EMPTY_OBJECT_ID, "existing"),
            html.replace(r#"ov="120""#, ""),
            html.replace(r#"value="""#, r#"value="09:00""#),
            html.replace(&entry, "missing"),
            html.replace(&symbol, "wrong-control"),
            html.replace("<option ", "<option selected "),
            html.replace("<option ", r#"<option isabsencesymbol="true" "#),
            html.replace("row_0_0", "row_0_1"),
            html.replace("460627", "999999"),
            format!("{grid}{html}"),
        ] {
            assert!(!parse(&invalid).1);
        }
        let mut conflicting = empty.clone();
        conflicting["Symbol"] = serde_json::json!({"First": "481"});
        let conflicting_html = page(&grid, serde_json::json!([empty, conflicting]));
        assert!(
            parse_calendar_existing_reports_checked(&conflicting_html, "460627", date).is_err()
        );

        let mut existing = empty.clone();
        existing["ID"] = serde_json::json!("existing");
        assert!(!parse(&page(&grid, serde_json::json!([empty, existing]))).1);
    }

    #[test]
    fn parse_calendar_existing_reports_checked_pairs_blank_rows_and_enforces_selection_and_scope() {
        let date = Date::new(2026, 4, 10).unwrap();
        let row_data = serde_json::json!([
            {
                "ID": "obj-481",
                "IsRange": false,
                "EmployeeId": 27,
                "ReportDate": "/Date(1775768400000)/",
                "IsReportDeleted": false,
                "Symbol": { "First": "481", "Second": "vacation" }
            },
            {
                "ID": "obj-blank",
                "IsRange": false,
                "EmployeeId": 27,
                "ReportDate": "/Date(1775768400000)/",
                "IsReportDeleted": false,
                "Symbol": null
            }
        ]);
        let escaped = serde_json::to_string(&row_data.to_string()).unwrap();
        let escaped = escaped.trim_matches('"');
        let script = format!(
            r#"<script>$create(HReportsGridRowBehavior, {{"RowData":"{escaped}","RowDate":"2026-4-10"}});</script>"#
        );

        // 1. DOM [blank (explicitly selected), 481] vs server [481, blank]:
        //    each DOM row must pair with its own symbol (None==None, 481==481).
        let html = format!(
            r#"<table>
                <tr id="ctl00_mp_RG_Days_460627_2026_04_EmployeeReports_row_0_0">
                    <td><select><option selected="selected" value=""></option><option value="481" isabsencesymbol="true">vacation</option></select></td>
                </tr>
                <tr id="ctl00_mp_RG_Days_460627_2026_04_EmployeeReports_row_0_1">
                    <td><select><option value=""></option><option selected="selected" value="481" isabsencesymbol="true">vacation</option></select></td>
                    <td><input name="ctl00$mp$RG_Days_460627_2026_04$cellOf_ManualEntry_EmployeeReports_row_0_1$ManualEntry_EmployeeReports_row_0_1" value="09:00" /></td>
                    <td><input name="ctl00$mp$RG_Days_460627_2026_04$cellOf_ManualExit_EmployeeReports_row_0_1$ManualExit_EmployeeReports_row_0_1" value="18:00" /></td>
                    <td><input name="ctl00$mp$RG_Days_460627_2026_04$cellOf_Project.ProjectForView_EmployeeReports_row_0_1$ctl00" value="481 - RoadWork" />
                        <input type="hidden" name="ctl00$mp$RG_Days_460627_2026_04$cellOf_Project.ProjectForView_EmployeeReports_row_0_1$ctl00$value" value="481|481:RoadWork" /></td>
                </tr>
            </table>{script}"#
        );
        let (reports, verified) =
            parse_calendar_existing_reports_checked(&html, "460627", date).unwrap();
        assert!(verified);
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[0].object_id, "obj-blank");
        assert_eq!(reports[1].object_id, "obj-481");
        assert!(reports[1].is_absence);
        let (saved, _) = parse_saved_grid_values(&html, "460627", date, "row_0_1").unwrap();
        assert_eq!(saved.entry_time.as_deref(), Some("09:00"));
        assert_eq!(saved.exit_time.as_deref(), Some("18:00"));
        assert_eq!(
            saved.project_id.as_deref(),
            Some("481"),
            "read the hidden ID, not the visible project name"
        );
        assert_eq!(normalized_time(Some("9:00:00")).as_deref(), Some("09:00"));

        // 2. Guessed symbol (no <option selected>) must NOT mark verified=true
        let unguessed_html = html.replace(r#"selected="selected" value="481""#, r#"value="481""#);
        let (_, verified_no_selected) =
            parse_calendar_existing_reports_checked(&unguessed_html, "460627", date).unwrap();
        assert!(!verified_no_selected);
        assert!(
            parse_saved_grid_values(&unguessed_html, "460627", date, "row_0_1").is_err(),
            "a guessed symbol cannot confirm a save"
        );

        // 3. Row belonging to a different employee must NOT mark verified=true
        let wrong_emp_html = html.replace("RG_Days_460627_2026_04", "RG_Days_999999_2026_04");
        let (_, verified_wrong_emp) =
            parse_calendar_existing_reports_checked(&wrong_emp_html, "460627", date).unwrap();
        assert!(!verified_wrong_emp);
    }

    #[test]
    fn merge_delta_fields_applies_hidden_and_panel_updates() {
        let base = BTreeMap::from([
            ("__VIEWSTATE".to_string(), "old-state".to_string()),
            ("__calendarSelectedDays".to_string(), "9596".to_string()),
        ]);
        let entries = BTreeMap::from([
            (
                ("hiddenField".to_string(), "__VIEWSTATE".to_string()),
                "new-state".to_string(),
            ),
            (
                (
                    "updatePanel".to_string(),
                    "ctl00_mp_calendarUpdator".to_string(),
                ),
                r#"<input type="hidden" name="__calendarSelectedDays" value="9598,9595" />
                   <input type="text" name="ctl00$mp$scriptBox" value="" />"#
                    .to_string(),
            ),
        ]);

        let merged = merge_delta_fields(&base, &entries);

        assert_eq!(
            merged.get("__VIEWSTATE").map(String::as_str),
            Some("new-state")
        );
        assert_eq!(
            merged.get("__calendarSelectedDays").map(String::as_str),
            Some("9598,9595")
        );
        assert_eq!(
            merged.get("ctl00$mp$scriptBox").map(String::as_str),
            Some("")
        );
    }

    #[test]
    fn extract_submit_error_message_reads_alert_from_delta() {
        let delta =
            "40|scriptStartupBlock|ScriptContentNoTags|alert('09/04 - קיים דיווח בזמן המדווח');|";

        assert_eq!(
            extract_submit_error_message(delta).as_deref(),
            Some("09/04 - קיים דיווח בזמן המדווח")
        );
    }

    #[test]
    fn extract_submit_error_message_reads_hwarning_from_delta() {
        let delta =
            "35|scriptStartupBlock|ScriptContentNoTags|HWarning('יש לבחור סוג דיווח אחר');|";

        assert_eq!(
            extract_submit_error_message(delta).as_deref(),
            Some("יש לבחור סוג דיווח אחר")
        );
    }

    #[test]
    fn parse_calendar_existing_reports_extracts_delete_target_metadata() {
        let html = r#"
            <html><body>
                <table>
                    <tr id="ctl00_mp_RG_Days_460627_2026_04_EmployeeReports_row_0_1">
                        <td>
                            <select>
                                <option value="">בחר</option>
                                <option selected="selected" value="481" isAbsenceSymbol="true">vacation</option>
                            </select>
                        </td>
                    </tr>
                </table>
                <script>
                    $create(Hilan.HilanNet.Web.Controls.HAttendanceGrid.HReportsGridRow.HReportsGridRowBehavior, {"RowData":"[{\"ID\":\"628cce48-84b5-4a3d-b507-c40169cdfefe\",\"IsRange\":false,\"EmployeeId\":27,\"ReportDate\":\"\\/Date(1775682000000)\\/\",\"IsReportDeleted\":false,\"Symbol\":{\"First\":\"481\",\"Second\":\"vacation\"}}]","RowDate":"2026-4-9"});
                </script>
            </body></html>
        "#;

        let reports =
            parse_calendar_existing_reports(html, "460627", Date::new(2026, 4, 9).unwrap())
                .unwrap();

        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].object_id, "628cce48-84b5-4a3d-b507-c40169cdfefe");
        assert_eq!(reports[0].employee_id, 27);
        assert_eq!(reports[0].symbol_code.as_deref(), Some("481"));
        assert_eq!(reports[0].symbol_name.as_deref(), Some("vacation"));
        assert!(reports[0].is_absence);
        assert_eq!(
            reports[0].row_name,
            "ctl00$mp$RG_Days_460627_2026_04$cellOf_SysColumn_Delete_EmployeeReports_row_0_1$sysCol_EmployeeReports_row_0_1"
        );
        assert_eq!(reports[0].report_date_iso_utc, "2026-04-08T21:00:00.000Z");
    }

    #[test]
    fn conflicting_absence_reports_collects_all_non_matching_absence_rows() {
        let date = Date::new(2026, 4, 9).unwrap();
        let context = CalendarSubmitContext {
            url: "https://example.test/calendar".to_string(),
            date,
            employee_id: "460627".to_string(),
            fields: BTreeMap::new(),
            picker_rows: std::collections::BTreeSet::new(),
            reports_verified: true,
            type_names: BTreeMap::new(),
            reports: vec![
                CalendarExistingReport {
                    object_id: "keep-match".to_string(),
                    employee_id: 27,
                    row_name: "row-0".to_string(),
                    symbol_code: Some("120".to_string()),
                    symbol_name: Some("work from home".to_string()),
                    is_absence: true,
                    report_date_iso_utc: "2026-04-08T21:00:00.000Z".to_string(),
                    is_range: false,
                    entry_time: None,
                    exit_time: None,
                    project_id: None,
                },
                CalendarExistingReport {
                    object_id: "delete-vacation".to_string(),
                    employee_id: 27,
                    row_name: "row-1".to_string(),
                    symbol_code: Some("481".to_string()),
                    symbol_name: Some("vacation".to_string()),
                    is_absence: true,
                    report_date_iso_utc: "2026-04-08T21:00:00.000Z".to_string(),
                    is_range: false,
                    entry_time: None,
                    exit_time: None,
                    project_id: None,
                },
                CalendarExistingReport {
                    object_id: "keep-non-absence".to_string(),
                    employee_id: 27,
                    row_name: "row-2".to_string(),
                    symbol_code: Some("0".to_string()),
                    symbol_name: Some("work day".to_string()),
                    is_absence: false,
                    report_date_iso_utc: "2026-04-08T21:00:00.000Z".to_string(),
                    is_range: false,
                    entry_time: None,
                    exit_time: None,
                    project_id: None,
                },
                CalendarExistingReport {
                    object_id: "delete-sick".to_string(),
                    employee_id: 27,
                    row_name: "row-3".to_string(),
                    symbol_code: Some("999".to_string()),
                    symbol_name: Some("sick".to_string()),
                    is_absence: true,
                    report_date_iso_utc: "2026-04-08T21:00:00.000Z".to_string(),
                    is_range: false,
                    entry_time: None,
                    exit_time: None,
                    project_id: None,
                },
            ],
        };

        let reports = conflicting_absence_reports(&context, "120");
        let object_ids = reports
            .iter()
            .map(|report| report.object_id.as_str())
            .collect::<Vec<_>>();

        assert_eq!(object_ids, vec!["delete-vacation", "delete-sick"]);
    }

    #[test]
    fn parse_row_data_entries_uses_row_data_for_requested_date() {
        let html = r#"
            <script>
                $create(Hilan.HilanNet.Web.Controls.HAttendanceGrid.HReportsGridRow.HReportsGridRowBehavior, {"RowData":"[{\"ID\":\"first-row\",\"IsRange\":false,\"EmployeeId\":27,\"ReportDate\":\"\\/Date(1775595600000)\\/\",\"IsReportDeleted\":false,\"Symbol\":{\"First\":\"481\",\"Second\":\"vacation\"}}]","RowDate":"2026-4-8"});
                $create(Hilan.HilanNet.Web.Controls.HAttendanceGrid.HReportsGridRow.HReportsGridRowBehavior, {"RowData":"[{\"ID\":\"second-row\",\"IsRange\":false,\"EmployeeId\":27,\"ReportDate\":\"\\/Date(1775682000000)\\/\",\"IsReportDeleted\":false,\"Symbol\":{\"First\":\"120\",\"Second\":\"work from home\"}}]","RowDate":"2026-4-9"});
            </script>
        "#;

        let rows = parse_row_data_entries(html, Date::new(2026, 4, 9).unwrap())
            .expect("parse requested row data");

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "second-row");
        assert_eq!(
            rows[0]
                .symbol
                .as_ref()
                .and_then(|symbol| symbol.first.as_deref()),
            Some("120")
        );
    }

    #[test]
    fn selected_row_metadata_reports_disabled_edit_window() {
        // Day outside the self-service window: Hilan disables the save button.
        let html = r#"
            <script>
                $create(Hilan.HilanNet.Web.Controls.HAttendanceGridV2.HReportsGridControlBehavior, {"MaxDate":"2026-09-30T00:00:00","MinDate":"2026-06-01T00:00:00"}, null, null, $get("ctl00_mp_RG_Days_460627_2026_05_reportsGrid"));
            </script>
            <input type="submit" name="ctl00$mp$RG_Days_460627_2026_05$btnSave" value="שמירה" disabled="disabled" id="ctl00_mp_RG_Days_460627_2026_05_btnSave" class="primary me-1 hbutton2 buttonNormalBody" />
        "#;

        assert_eq!(
            calendar_save_button_disabled(html, Date::new(2026, 5, 27).unwrap()),
            Some(true)
        );
        assert_eq!(
            calendar_editable_range(html),
            Some((
                Date::new(2026, 6, 1).unwrap(),
                Date::new(2026, 9, 30).unwrap()
            ))
        );
    }

    #[test]
    fn editable_day_save_button_is_enabled_despite_can_be_changed_false() {
        // Hilan renders `"CanBeChanged":false` even for editable days; the
        // save button state is the authoritative signal (regression: #91
        // rejected every self-service edit).
        let html = r#"
            <script>
                $create(Hilan.HilanNet.Web.Controls.HAttendanceGrid.HReportsGridRow.HReportsGridRowBehavior, {"CanBeChanged":false,"RowDate":"2026-7-7"});
            </script>
            <input type="submit" name="ctl00$mp$RG_Days_460627_2026_07$btnSave" value="שמירה" id="ctl00_mp_RG_Days_460627_2026_07_btnSave" class="primary me-1 hbutton2 buttonNormalBody" onmousedown="this.className='x'" />
        "#;

        assert_eq!(
            calendar_save_button_disabled(html, Date::new(2026, 7, 7).unwrap()),
            Some(false)
        );
    }

    #[test]
    fn save_button_lookup_ignores_other_month_grids() {
        let html = r#"
            <input type="submit" name="ctl00$mp$RG_Days_460627_2026_06$btnSave" value="שמירה" disabled="disabled" id="ctl00_mp_RG_Days_460627_2026_06_btnSave" />
            <input type="submit" name="ctl00$mp$RG_Days_460627_2026_07$btnSave" value="שמירה" id="ctl00_mp_RG_Days_460627_2026_07_btnSave" />
        "#;

        assert_eq!(
            calendar_save_button_disabled(html, Date::new(2026, 7, 7).unwrap()),
            Some(false)
        );
        assert_eq!(
            calendar_save_button_disabled(html, Date::new(2026, 6, 15).unwrap()),
            Some(true)
        );
    }

    #[test]
    fn delete_action_key_matches_browser_shape() {
        let date = Date::new(2026, 4, 9).unwrap();
        let action_key = format!(
            "{}_action",
            calendar_grid_dom_id("460627", date).replace('_', "$")
        );

        assert_eq!(
            action_key,
            "ctl00$mp$RG$Days$460627$2026$04$reportsGrid_action"
        );
    }
}
