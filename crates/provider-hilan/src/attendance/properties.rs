//! Round-trip the saved-calendar fixture through a WebForms update panel.
use super::{parse_calendar_html, parse_row_data_entries, parse_saved_grid_values, Date};
use crate::client::parse_aspx_delta;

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
