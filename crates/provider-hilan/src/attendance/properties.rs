//! Exercise valid calendar records and bounded malformed parser input.
use super::{parse_calendar_html, parse_row_data_entries, parse_saved_grid_values, Date};
use crate::client::parse_aspx_delta;

const MAX_RAW_INPUT: usize = 16 * 1024;

fn raw_text(data: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(&data[..data.len().min(MAX_RAW_INPUT)])
}

pub fn check_raw_aspx_delta(data: &[u8]) {
    let delta = raw_text(data);
    for ((_, _), content) in parse_aspx_delta(&delta) {
        assert!(content.len() <= delta.len());
        assert!(delta.contains(&content));
    }
}

pub fn check_raw_calendar(data: &[u8]) {
    let month = Date::new(2026, 4, 1).unwrap();
    // parse_calendar_html treats unrecognized markup as an empty month; its
    // only constructed selector is static, so malformed input cannot error.
    let days = parse_calendar_html(&raw_text(data), month).unwrap();
    assert!(days.windows(2).all(|pair| pair[0].date < pair[1].date));
    assert!(days
        .iter()
        .all(|day| day.date.year() == 2026 && day.date.month() == 4));
}

pub fn check_raw_saved_grid(data: &[u8]) {
    if let Ok((row, report)) = parse_saved_grid_values(
        &raw_text(data),
        "999999",
        Date::new(2026, 4, 10).unwrap(),
        "row_0_0",
    ) {
        assert_eq!(row.row_name, report.row_name);
        // parse_saved_grid_values rejects a row without a symbol before Ok.
        assert!(row.symbol_code.is_some());
    }
}

pub fn check_raw_row_data_or_empty(data: &[u8]) {
    if let Ok(rows) = parse_row_data_entries(&raw_text(data), Date::new(2026, 4, 10).unwrap()) {
        // parse_row_data_entries filters deleted rows and deduplicates by id
        // before returning; these assertions pin that parser contract.
        assert!(rows.iter().all(|row| !row.is_report_deleted));
        let mut ids: Vec<_> = rows.iter().map(|row| &row.id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), rows.len());
    }
}

pub fn check_calendar(data: &[u8]) {
    let date = Date::new(2026, 4, 10).unwrap();
    let row = include_str!("../../tests/fixtures/calendar/calendar-row0.html");
    let mut id = String::from("work-day-");
    for byte in data.iter().take(64) {
        id.push(char::from(b'a' + byte % 26));
    }
    let employee = 1 + u32::from(data.last().copied().unwrap_or_default());
    let html = format!(
        r#"<table>{row}</table><!-- יום | עבודה -->
        <script>var grid = {{"RowData":"[{{\"ID\":\"{id}\",\"IsRange\":false,\"EmployeeId\":{employee},\"ReportDate\":\"/Date(1775768400000)/\",\"IsReportDeleted\":false,\"Symbol\":{{\"First\":\"0\"}}}}]","RowDate":"2026-4-10"}};</script>"#
    );
    let delta = format!("{}|updatePanel|grid|{html}|", html.chars().count());
    let panels = parse_aspx_delta(&delta);
    let panel = &panels[&("updatePanel".into(), "grid".into())];
    assert_eq!(panel, &html);
    let days = parse_calendar_html(panel, date).unwrap();
    let day = days.iter().find(|day| day.date == date).unwrap();
    assert_eq!(day.attendance_type.as_deref(), Some("work day"));
    let entries = parse_row_data_entries(panel, date).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].id, id);
    assert_eq!(entries[0].employee_id, employee);
    let (_, report) = parse_saved_grid_values(panel, "999999", date, "row_0_0").unwrap();
    assert_eq!(report.object_id, id);
}
