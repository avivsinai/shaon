use anyhow::{Context, Result};
use jiff::civil::Date;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use crate::client::HilanClient;

// ---------------------------------------------------------------------------
// Data types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BootstrapInfo {
    pub user_id: String,
    pub employee_id: u32,
    pub org_id: String,
    pub name: String,
    pub is_manager: bool,
}

#[derive(Debug, Deserialize)]
pub struct TasksCount {
    #[serde(rename = "TasksCount")]
    pub tasks_count: u32,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct AbsenceSymbol {
    #[serde(rename = "Id")]
    pub id: String,
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "DisplayName")]
    pub display_name: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct AbsencesInitialData {
    #[serde(rename = "Symbols")]
    pub symbols: Vec<AbsenceSymbol>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct SalaryTableColumn {
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "DisplayName")]
    pub display_name: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct SalaryInitialData {
    #[serde(rename = "SelectedDates", default)]
    pub selected_dates: Vec<String>,
    #[serde(rename = "SelectedSingleDate")]
    pub selected_single_date: Option<String>,
    #[serde(rename = "TableColumns", default)]
    pub table_columns: Vec<SalaryTableColumn>,
    #[serde(rename = "TableData", default)]
    pub table_data: Vec<BTreeMap<String, serde_json::Value>>,
}

#[derive(Debug, Clone, Serialize, Eq, PartialEq, Ord, PartialOrd)]
pub struct ErrorTask {
    pub date: Date,
    pub report_id: String,
    pub error_type: String,
}

#[derive(Deserialize)]
struct GetDataResponse {
    #[serde(rename = "PrincipalUser")]
    principal_user: PrincipalUserRaw,
    #[serde(rename = "OrganizationId")]
    organization_id: Option<String>,
}

#[derive(Deserialize)]
struct PrincipalUserRaw {
    #[serde(rename = "UserId")]
    user_id: String,
    #[serde(rename = "EmployeeId")]
    employee_id: u32,
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "IsManager")]
    is_manager: bool,
    #[serde(rename = "OrganizationId")]
    organization_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum TasksCountResponse {
    RawNumber(u32),
    WrappedObject {
        #[serde(rename = "TasksCount")]
        tasks_count: u32,
    },
}

fn parse_bootstrap_info(text: &str) -> serde_json::Result<BootstrapInfo> {
    let data: GetDataResponse = serde_json::from_str(text)?;
    let user = data.principal_user;
    let org_id = data
        .organization_id
        .or(user.organization_id)
        .ok_or_else(|| {
            serde_json::Error::io(std::io::Error::other(
                "bootstrap: OrganizationId not found in GetData response",
            ))
        })?;

    Ok(BootstrapInfo {
        user_id: user.user_id,
        employee_id: user.employee_id,
        org_id,
        name: user.name,
        is_manager: user.is_manager,
    })
}

fn parse_tasks_count(text: &str) -> serde_json::Result<TasksCount> {
    match serde_json::from_str::<TasksCountResponse>(text)? {
        TasksCountResponse::RawNumber(tasks_count) => Ok(TasksCount { tasks_count }),
        TasksCountResponse::WrappedObject { tasks_count } => Ok(TasksCount { tasks_count }),
    }
}

fn parse_absences_initial_data(text: &str) -> serde_json::Result<AbsencesInitialData> {
    serde_json::from_str(text)
}

pub(crate) fn parse_salary_initial_data(text: &str) -> serde_json::Result<SalaryInitialData> {
    serde_json::from_str(text)
}

pub(crate) fn parse_error_tasks(text: &str) -> serde_json::Result<Vec<ErrorTask>> {
    let value: serde_json::Value = serde_json::from_str(text)?;
    Ok(extract_error_tasks(&value))
}

fn extract_error_tasks(value: &serde_json::Value) -> Vec<ErrorTask> {
    let mut seen = BTreeSet::new();
    let mut tasks = Vec::new();
    collect_error_tasks(value, &mut seen, &mut tasks);
    tasks
}

fn collect_error_tasks(
    value: &serde_json::Value,
    seen: &mut BTreeSet<ErrorTask>,
    tasks: &mut Vec<ErrorTask>,
) {
    match value {
        serde_json::Value::Array(items) => {
            for item in items {
                collect_error_tasks(item, seen, tasks);
            }
        }
        serde_json::Value::Object(map) => {
            for key in ["link", "Link"] {
                if let Some(link) = map.get(key).and_then(serde_json::Value::as_str) {
                    if let Some(task) = parse_error_task_link(link) {
                        if seen.insert(task.clone()) {
                            tasks.push(task);
                        }
                    }
                }
            }

            for child in map.values() {
                collect_error_tasks(child, seen, tasks);
            }
        }
        _ => {}
    }
}

fn parse_error_task_link(link: &str) -> Option<ErrorTask> {
    if !link.contains("EmployeeErrorHandling.aspx") {
        return None;
    }

    let (_, query) = link.split_once('?')?;
    let mut date = None;
    let mut report_id = None;
    let mut error_type = None;

    for pair in query.split('&') {
        let (key, value) = pair.split_once('=')?;
        let value = urlencoding::decode(value).ok()?.into_owned();
        match key {
            "date" => date = Date::strptime("%d/%m/%Y", &value).ok(),
            "reportId" => report_id = Some(value),
            "errorType" => error_type = Some(value),
            _ => {}
        }
    }

    Some(ErrorTask {
        date: date?,
        report_id: report_id?,
        error_type: error_type?,
    })
}

// ---------------------------------------------------------------------------
// Public API functions
// ---------------------------------------------------------------------------

/// Fetch bootstrap employee info from the employee strip API.
///
/// Calls `HEmployeeStripApiapi.asmx/GetData` and extracts identity fields
/// from the `PrincipalUser` object in the response.
pub async fn bootstrap(client: &mut HilanClient) -> Result<BootstrapInfo> {
    if let Some(info) = client.cached_bootstrap() {
        return Ok(info);
    }

    let text: String = client
        .asmx_call("HEmployeeStripApiapi", "GetData")
        .await
        .context("bootstrap: GetData")?;

    let info =
        parse_bootstrap_info(&text).context("parse JSON from HEmployeeStripApiapi/GetData")?;
    client.cache_bootstrap(info.clone());
    Ok(info)
}

/// Fetch the pending-tasks count from the home page API.
///
/// Calls `HHomeTasksApiapi.asmx/GetTasksCount`.
#[allow(dead_code)]
pub async fn get_tasks_count(client: &mut HilanClient) -> Result<TasksCount> {
    let text: String = client
        .asmx_call("HHomeTasksApiapi", "GetTasksCount")
        .await
        .context("get_tasks_count")?;

    parse_tasks_count(&text).context("parse JSON from HHomeTasksApiapi/GetTasksCount")
}

/// Fetch absences initial data (symbols / attendance-type list).
///
/// Calls `HAbsencesApiapi.asmx/GetInitialData`.
pub async fn get_absences_initial(client: &mut HilanClient) -> Result<AbsencesInitialData> {
    let text: String = client
        .asmx_call("HAbsencesApiapi", "GetInitialData")
        .await
        .context("get_absences_initial")?;

    parse_absences_initial_data(&text).context("parse JSON from HAbsencesApiapi/GetInitialData")
}

/// Fetch salary summary initial data from the payments-and-deductions API.
///
/// Calls `PaymentsAndDeductionsApiapi.asmx/GetInitialData`.
pub async fn get_salary_initial(client: &mut HilanClient) -> Result<SalaryInitialData> {
    let text: String = client
        .asmx_call("PaymentsAndDeductionsApiapi", "GetInitialData")
        .await
        .context("get_salary_initial")?;

    parse_salary_initial_data(&text)
        .context("parse JSON from PaymentsAndDeductionsApiapi/GetInitialData")
}

/// Fetch error tasks from the home tasks API and extract fix parameters.
///
/// Calls `HHomeTasksApiapi.asmx/GetData`.
pub async fn get_error_tasks(client: &mut HilanClient) -> Result<Vec<ErrorTask>> {
    let text: String = client
        .asmx_call("HHomeTasksApiapi", "GetData")
        .await
        .context("get_error_tasks")?;

    parse_error_tasks(&text).context("parse JSON from HHomeTasksApiapi/GetData")
}

/// A project entry returned by Hilanet's `HUtilService.asmx/GetProjects` endpoint.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ProjectItem {
    #[serde(rename = "Id")]
    pub id: String,
    #[serde(rename = "Name")]
    pub name: String,
}

/// Search available projects for an employee on a given report date.
///
/// Calls `HUtilService.asmx/GetProjects`.
pub async fn search_projects(
    client: &mut HilanClient,
    date: Date,
    user_id: &str,
    query: &str,
    count: usize,
) -> Result<Vec<ProjectItem>> {
    let payload = serde_json::json!({
        "prefixText": query.trim(),
        "count": count,
        "opName": "",
        "parameters": format!("1,{}-{}-{},{}", date.year(), date.month(), date.day(), user_id),
    });
    let text = client
        .asmx_call_with_body("HUtilService", "GetProjects", &payload.to_string())
        .await
        .context("search_projects")?;
    parse_projects(&text).context("parse JSON from HUtilService/GetProjects")
}

const PROJECT_SEARCH_LIMIT: usize = 20;

/// Resolve a user-provided project code or name to a single [`ProjectItem`].
/// When `exact_id_only` is true, only an exact project ID match is accepted.
pub async fn resolve_project(
    client: &mut HilanClient,
    date: Date,
    user_id: &str,
    requested: &str,
    exact_id_only: bool,
) -> Result<ProjectItem> {
    let trimmed = requested.trim();
    if trimmed.is_empty() {
        anyhow::bail!("project cannot be empty");
    }
    let items = search_projects(client, date, user_id, trimmed, PROJECT_SEARCH_LIMIT).await?;
    select_project(trimmed, &items, PROJECT_SEARCH_LIMIT, exact_id_only)
}

fn parse_projects(text: &str) -> Result<Vec<ProjectItem>> {
    let value: serde_json::Value =
        serde_json::from_str(text).context("parse GetProjects JSON response")?;
    if let Some(obj) = value.as_object() {
        if let Some(d) = obj.get("d") {
            if d.is_null() {
                return Ok(Vec::new());
            }
            return serde_json::from_value::<Vec<ProjectItem>>(d.clone())
                .context("deserialize GetProjects 'd' array");
        }
        anyhow::bail!("unexpected GetProjects JSON object without 'd' field");
    }
    serde_json::from_value::<Vec<ProjectItem>>(value).context("deserialize GetProjects list")
}

fn distinct_project_ids<'a>(matches: &[&'a ProjectItem]) -> Vec<&'a str> {
    let mut seen = BTreeSet::new();
    let mut ids = Vec::new();
    for item in matches {
        if seen.insert(item.id.as_str()) {
            ids.push(item.id.as_str());
        }
    }
    ids
}

fn select_project(
    requested: &str,
    items: &[ProjectItem],
    page_limit: usize,
    exact_id_only: bool,
) -> Result<ProjectItem> {
    let needle = requested.trim();
    let may_be_truncated = items.len() >= page_limit;

    // 1. Exact project ID match is unambiguous regardless of autocomplete truncation.
    //    Pinned IDs require an exact case-sensitive match.
    let exact_case_id_matches: Vec<&ProjectItem> =
        items.iter().filter(|p| p.id == needle).collect();
    if distinct_project_ids(&exact_case_id_matches).len() == 1 {
        return Ok(exact_case_id_matches[0].clone());
    }

    if exact_id_only {
        anyhow::bail!("Pinned project ID '{needle}' was not returned by Hilanet.");
    }

    let ci_id_matches: Vec<&ProjectItem> = items
        .iter()
        .filter(|p| p.id.eq_ignore_ascii_case(needle))
        .collect();
    if !ci_id_matches.is_empty() {
        let distinct = distinct_project_ids(&ci_id_matches);
        if distinct.len() == 1 {
            return Ok(ci_id_matches[0].clone());
        }
        anyhow::bail!(
            "Multiple projects match ID '{needle}' with different casing (IDs: {}). Pass the exact project ID.",
            distinct.join(", ")
        );
    }

    // 2. Exact full display name match: reject multiple distinct IDs, and reject
    //    if the autocomplete response hit its cap (cannot prove no duplicate exists).
    let exact_name_matches: Vec<&ProjectItem> = items
        .iter()
        .filter(|p| p.name.eq_ignore_ascii_case(needle))
        .collect();
    if !exact_name_matches.is_empty() {
        let distinct = distinct_project_ids(&exact_name_matches);
        if distinct.len() > 1 {
            anyhow::bail!(
                "Multiple projects share the exact name '{needle}' (IDs: {}). Pass the exact project ID.",
                distinct.join(", ")
            );
        }
        if may_be_truncated {
            anyhow::bail!(
                "Autocomplete response reached the limit of {page_limit} results, so project name '{needle}' cannot be verified as unique. Pass the exact project ID ({}).",
                exact_name_matches[0].id
            );
        }
        return Ok(exact_name_matches[0].clone());
    }

    // 3. Unique exact suffix match after " - ": requires an uncapped response
    //    and a single distinct ID.
    let suffix_matches: Vec<&ProjectItem> = items
        .iter()
        .filter(|p| {
            p.name
                .split_once(" - ")
                .is_some_and(|(_, label)| label.trim().eq_ignore_ascii_case(needle))
        })
        .collect();
    if !suffix_matches.is_empty() {
        let distinct = distinct_project_ids(&suffix_matches);
        if distinct.len() > 1 {
            anyhow::bail!(
                "Multiple projects match '{needle}' (IDs: {}). Pass the exact project ID.",
                distinct.join(", ")
            );
        }
        if may_be_truncated {
            anyhow::bail!(
                "Autocomplete response reached the limit of {page_limit} results, so project suffix '{needle}' cannot be verified as unique. Pass the exact project ID ({}).",
                suffix_matches[0].id
            );
        }
        return Ok(suffix_matches[0].clone());
    }

    if items.is_empty() {
        anyhow::bail!("No project found matching '{needle}'.");
    }
    let choices: Vec<&str> = items.iter().take(5).map(|p| p.name.as_str()).collect();
    anyhow::bail!(
        "No exact project match for '{needle}'. Suggestions: {}. Pass an exact project ID or name.",
        choices.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_get_data_fixture_parses_without_d_wrapper() {
        let text = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/asmx/GetData.json"
        ));

        let data: GetDataResponse = serde_json::from_str(text).expect("parse GetData fixture");

        assert_eq!(data.principal_user.user_id, "999999");
        assert_eq!(data.principal_user.employee_id, 99);
        assert_eq!(data.organization_id.as_deref(), Some("1234"));
    }

    #[test]
    fn live_get_initial_data_fixture_parses_without_d_wrapper() {
        let text = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/asmx/GetInitialData.json"
        ));

        let data = parse_absences_initial_data(text).expect("parse GetInitialData fixture");

        assert_eq!(data.symbols.len(), 2);
        assert_eq!(data.symbols[0].id, "481");
        assert_eq!(data.symbols[0].name, "חופשה");
    }

    #[test]
    fn live_get_tasks_count_fixture_parses_plain_number_response() {
        let text = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/asmx/GetTasksCount.json"
        ));

        let data = parse_tasks_count(text).expect("parse GetTasksCount fixture");

        assert_eq!(data.tasks_count, 0);
    }

    #[test]
    fn live_salary_get_initial_data_fixture_exposes_table_data() {
        let text = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/asmx/salary-GetInitialData-full.json"
        ));

        let data = parse_salary_initial_data(text).expect("parse salary GetInitialData fixture");

        assert_eq!(data.selected_single_date.as_deref(), Some("03/2026"));
        assert_eq!(data.selected_dates, vec!["03/2026"]);
        assert_eq!(data.table_data.len(), 1);
        assert_eq!(
            data.table_columns
                .iter()
                .find(|column| column.name == "Bruto")
                .map(|column| column.display_name.as_str()),
            Some("ברוטו")
        );
        assert_eq!(
            data.table_data[0]
                .get("Range")
                .and_then(serde_json::Value::as_str),
            Some("מרץ 2026")
        );
        assert_eq!(
            data.table_data[0]
                .get("Bruto")
                .and_then(serde_json::Value::as_f64),
            Some(12345.0)
        );
    }

    #[test]
    fn tasks_get_data_fixture_extracts_error_fix_params() {
        let text = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/asmx/tasks-GetData.json"
        ));

        let tasks = parse_error_tasks(text).expect("parse tasks GetData fixture");

        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0].date, Date::new(2026, 4, 9).unwrap());
        assert_eq!(tasks[0].report_id, "00000000-0000-0000-0000-000000000000");
        assert_eq!(tasks[0].error_type, "63");
        assert_eq!(tasks[1].date, Date::new(2026, 4, 6).unwrap());
        assert_eq!(tasks[1].report_id, "00000000-0000-0000-0000-000000000000");
        assert_eq!(tasks[1].error_type, "63");
    }

    #[test]
    fn parse_and_select_project_resolves_id_name_and_unique_suffix() {
        let raw = r#"{"d":[
            {"__type":"Hilan.HilanNet.Common.ViewModels.Common.HIdNamePair","Id":"1001","Name":"1001 - alpha","AdditionalParameters":null},
            {"__type":"Hilan.HilanNet.Common.ViewModels.Common.HIdNamePair","Id":"1002","Name":"1002 - alpha ops","AdditionalParameters":null}
        ]}"#;
        let items = parse_projects(raw).expect("parse wrapped GetProjects response");
        assert_eq!(items.len(), 2);

        assert_eq!(
            select_project("1001", &items, 20, false).unwrap().id,
            "1001"
        );
        assert_eq!(
            select_project("1002 - ALPHA OPS", &items, 20, false)
                .unwrap()
                .id,
            "1002"
        );
        assert_eq!(
            select_project("alpha", &items, 20, false).unwrap().id,
            "1001"
        );

        let ambig =
            select_project("alp", &items, 20, false).expect_err("ambiguous prefix must fail");
        assert!(ambig.to_string().contains("No exact project match"));

        // exact_id_only rejects name/suffix matches and requires case-sensitive ID match
        let exact_only_err = select_project("alpha", &items, 20, true)
            .expect_err("exact_id_only must reject name match");
        assert!(exact_only_err.to_string().contains("Pinned project ID"));
        assert_eq!(select_project("1001", &items, 20, true).unwrap().id, "1001");

        let case_items = vec![ProjectItem {
            id: "aB".to_string(),
            name: "aB - case".to_string(),
        }];
        assert!(
            select_project("Ab", &case_items, 20, true).is_err(),
            "pinned exact ID must be case-sensitive"
        );
        assert_eq!(
            select_project("Ab", &case_items, 20, false).unwrap().id,
            "aB",
            "unpinned lookup allows case-insensitive ID match when unique"
        );

        let dup_case_ids = vec![
            ProjectItem {
                id: "Ab".to_string(),
                name: "shared".to_string(),
            },
            ProjectItem {
                id: "aB".to_string(),
                name: "shared".to_string(),
            },
        ];
        assert!(
            select_project("shared", &dup_case_ids, 20, false).is_err(),
            "distinct IDs differing only by case must be rejected on exact name"
        );

        // Multiple distinct IDs sharing the exact same display name must fail
        let dup_name = vec![
            ProjectItem {
                id: "2001".to_string(),
                name: "shared".to_string(),
            },
            ProjectItem {
                id: "2002".to_string(),
                name: "shared".to_string(),
            },
        ];
        let dup_err = select_project("shared", &dup_name, 20, false)
            .expect_err("multiple distinct IDs for exact name must fail");
        assert!(dup_err.to_string().contains("2001"));
        assert!(dup_err.to_string().contains("2002"));

        // Capped autocomplete response cannot establish suffix or exact-name uniqueness;
        // exact ID still succeeds.
        let capped_suffix_err = select_project("alpha", &items, 2, false)
            .expect_err("capped response must reject suffix match");
        assert!(capped_suffix_err.to_string().contains("reached the limit"));
        let capped_name_err = select_project("1002 - ALPHA OPS", &items, 2, false)
            .expect_err("capped response must reject exact-name match");
        assert!(capped_name_err.to_string().contains("reached the limit"));
        assert_eq!(select_project("1001", &items, 2, false).unwrap().id, "1001");

        // A lone autocomplete result whose ID/name does not exactly match must fail
        let lone_prefix = vec![ProjectItem {
            id: "10010".to_string(),
            name: "10010 - alpha".to_string(),
        }];
        let err = select_project("1001", &lone_prefix, 20, false)
            .expect_err("mistyped code must not silently match lone prefix");
        assert!(err.to_string().contains("10010 - alpha"));

        assert!(parse_projects(r#"{"d":null}"#).unwrap().is_empty());
        assert!(parse_projects(r#"{"Message":"error"}"#).is_err());

        let missing = select_project("zzz", &[], 20, false).expect_err("empty list must fail");
        assert!(missing.to_string().contains("No project found"));
    }
}
