# Hilanet Protocol Map

Low-level reverse-engineering notes for shaon's Hilanet integration. This is the wire-format document, not the user guide.

Read these first if you want the higher-level view:

- [README.md](README.md) for install and usage
- [ARCHITECTURE.md](ARCHITECTURE.md) for crate boundaries and runtime flows
- [CLAUDE.md](CLAUDE.md) for maintainer instructions

Examples below come from an example Hilanet instance at `https://{subdomain}.hilan.co.il`, but the same patterns are intended to generalize across subdomains.

## Auth

### Fetch OrgId
```
GET https://{subdomain}.hilan.co.il/
```
Parse `"OrgId":"(\d+)"` from HTML/JS.

This is only needed before authentication, to submit the initial login request. Once authenticated, shaon prefers `HEmployeeStripApiapi.asmx/GetData` as the authoritative source of `OrganizationId`, `UserId`, and `EmployeeId`.

### Login
```
POST https://{subdomain}.hilan.co.il/HilanCenter/Public/api/LoginApi/LoginRequest
Content-Type: application/x-www-form-urlencoded

username={username}&password={password}&orgId={orgId}
```
Response JSON:
```json
{
  "IsFail": false,
  "IsShowCaptcha": false,
  "Code": 0,
  "ErrorMessage": null,
  "IsShowVerification": false,
  "IsShowSmsLogin": false,
  "VerificationMethod": 0,
  "VerificationCodeSentText": null,
  "CellPhone": null,
  "SaveBrowserText": null,
  "IsShowVerificationCode": false
}
```
- `IsShowCaptcha: true` → CAPTCHA required (solve in browser)
- `Code: 6` → password change required
- `Code: 18` → temp lockout
- `Code: 20` (`SMS_CODE_NOT_PROVIDED`), `21` (`VERIFICATION_CODE_SENT`), `22` (`VERIFICATION_CODE_INVALID`), `23` (`VERIFICATION_CODE_EXPIRED`), or `IsShowVerification: true` → 2-step verification required
- `Code: 24` (`VERIFICATION_CODE_MAX_ATTEMPTS`) / `25` (`VERIFICATION_CODE_MAX_ATTEMPTS_EXCEEDED`) → max verification attempts exceeded
- `Code: 26` (`VERIFICATION_CODE_SEND_ERROR`) → failed to send verification code
- `VerificationMethod`: `0` = None, `1` = SMS, `2` = Authenticator
- `IsShowVerificationCode: true` → "Remember this browser" (`saveBrowser`) checkbox is offered
- Sets session cookies for all subsequent requests

### 2-Step Verification (Step 2)
When step 1 returns a verification challenge, submit the same `LoginRequest` endpoint on the same cookie jar with the user-entered code:
```
POST https://{subdomain}.hilan.co.il/HilanCenter/Public/api/LoginApi/LoginRequest
Content-Type: application/x-www-form-urlencoded

username={username}&password={password}&orgId={orgId}&verificationCode={code}&saveBrowser={true|false}&verificationMethod={1|2}
```
- `saveBrowser=true` (when offered and explicitly opted in via `--save-browser` or the interactive confirmation prompt) sets a long-lived trusted-browser cookie that shaon persists in its encrypted cookie store and retains across session re-authentications.
- To request a fresh SMS code on the same login session:
```
POST https://{subdomain}.hilan.co.il/HilanCenter/Public/api/LoginApi/ResendSms
Content-Type: application/json

{}
```

## Two Protocol Layers

Hilanet has two protocol layers:

### 1. Legacy ASP.NET WebForms (`.aspx` pages)
- Used by: attendance calendar, error wizard, analyzed sheet, meals, correction log
- Auth: session cookies
- Pattern: GET page → scrape and replay ALL hidden inputs from the fresh GET → override only edited fields + button name → POST back
- Form IDs embed employee ID + month: `ctl00$mp$RG_Days_{employeeId}_{YYYY}_{MM}`

### 2. Modern ASMX JSON API (`/Services/Public/WS/*.asmx/*`)
- Used by: absences, payslip, home page tasks, employee strip
- Auth: session cookies + sometimes H-XSRF-Token header
- Pattern: POST with `Content-Type: application/json` and `{}` body
- Response: JSON

## Key Identifiers

- **Subdomain**: `{subdomain}` → base URL `https://{subdomain}.hilan.co.il`
- **Employee ID (currentItemId)**: Extracted from `HEmployeeStripApiapi.asmx/GetData` → `PrincipalUser.UserId`
- **EmployeeId (short)**: `PrincipalUser.EmployeeId` (integer, e.g. 27)
- **OrganizationId**: `PrincipalUser.OrganizationId` (e.g. "4606")
- **UserId for payslips**: `{orgId}{username}` concatenated (no separator)
- **currentItemId** in calendar form = `PrincipalUser.UserId` from GetData API

### Bootstrap: Extract Employee Info
```
POST /Hilannetv2/Services/Public/WS/HEmployeeStripApiapi.asmx/GetData
Content-Type: application/json
Body: {}
```
Response contains: `PrincipalUser.UserId`, `PrincipalUser.EmployeeId`, `PrincipalUser.Name`, `OrganizationId`, `PrincipalUser.IsManager`

---

## Attendance Calendar (Read + Write)

### Read: Get Calendar Page
```
GET /Hilannetv2/Attendance/calendarpage.aspx?isOnSelf=true
```
Returns HTML with:
- Monthly calendar grid showing reported/error/missing days
- Bottom form for editing selected day's entry
- ASP.NET form with `__VIEWSTATE`, `__VIEWSTATEGENERATOR`

### Write: Submit Attendance Entry
```
POST /Hilannetv2/Attendance/calendarpage.aspx?isOnSelf=true
Content-Type: application/x-www-form-urlencoded
```

**Implementation strategy**: Full form replay. GET the page, parse ALL hidden inputs via HTML scraper, then POST back with all hidden fields unchanged + only the edited business fields overridden + the save button name. Do NOT hardcode a minimal field list — replay everything from the GET.

**No `__EVENTVALIDATION`** on this page. The H-XSRF-Token hidden field exists but is always empty (not enforced). Cookies are minimal: `h-culture=he-IL`, `HLoginLink={subdomain}`, plus session auth cookies from login.

Key form fields (full set scraped dynamically at runtime — do not hardcode):
| Field | Purpose | Example |
|-------|---------|---------|
| `__VIEWSTATE` | ASP.NET state (from GET) | `kCmX4ck...` |
| `__VIEWSTATEGENERATOR` | ASP.NET generator (from GET) | `152EA2C7` |
| `__EVENTTARGET` | Empty for button-triggered submit | `` |
| `__EVENTARGUMENT` | Empty | `` |
| `__calendarSelectedDays` | Day index in calendar | `9596` |
| `ctl00$mp$currentMonth` | Current month | `01/04/2026` |
| `ctl00$mp$Strip$hCurrentItemId` | Employee ID | `460627` |
| `ctl00$mp$RG_Days_{empId}_{YYYY}_{MM}$cellOf_ManualEntry_EmployeeReports_row_0_0$ManualEntry_EmployeeReports_row_0_0` | Entry time | `09:00` |
| `ctl00$mp$RG_Days_{empId}_{YYYY}_{MM}$cellOf_ManualExit_EmployeeReports_row_0_0$ManualExit_EmployeeReports_row_0_0` | Exit time | `18:00` |
| `ctl00$mp$RG_Days_{empId}_{YYYY}_{MM}$cellOf_Comment_EmployeeReports_row_0_0$Comment_EmployeeReports_row_0_0` | Comment | `` |
| `ctl00$mp$RG_Days_{empId}_{YYYY}_{MM}$cellOf_Symbol.SymbolId_EmployeeReports_row_0_0$Symbol.SymbolId_EmployeeReports_row_0_0` | Attendance type code | `120` (WFH) |
| `ctl00$mp$RG_Days_{empId}_{YYYY}_{MM}$cellOf_Project.ProjectForView_EmployeeReports_row_0_0$ctl00` | Project display text (on tenants with project reporting) | `1001 - alpha` |
| `ctl00$mp$RG_Days_{empId}_{YYYY}_{MM}$cellOf_Project.ProjectForView_EmployeeReports_row_0_0$ctl00$value` | Dynamically-created hidden project ID (when setting a project; also add `"Project.ProjectForView":true` to `DirtyFields`) | `1001` |
| `ctl00$mp$RG_Days_{empId}_{YYYY}_{MM}$cellOf_CompletionToStandard_EmployeeReports_row_0_0$CompletionToStandard_EmployeeReports_row_0_0` | Auto-fill to standard hours | `on` |
| `ctl00$mp$RG_Days_{empId}_{YYYY}_{MM}$btnSave` | Submit button | `שמירה` |

### Empty attendance slots

Hilanet can render a work type through the symbol cell's `ov` attribute on a new `row_0_0` while returning an all-zero object ID and `Symbol: null` in `RowData`. Identical copies of this placeholder can appear twice. A single in-scope slot with blank entry and exit controls and no time in either enclosing cell (including `ov`) can then be treated as empty if the hidden project field is absent or appears once with a blank value. Duplicate or malformed project controls cannot establish an empty slot. The default does not confirm a save. Project reporting still requires the picker on the target row.

### Edit-Lock Signal

The `RefreshSelectedDays` delta declares the self-service window as `"MinDate"`/`"MaxDate"` on `HReportsGridControlBehavior`. For a day outside that window, Hilan renders the grid's edit inputs and save button with `disabled="disabled"`; that rendered attribute is the authoritative "cannot edit" signal.

Do NOT trust `"CanBeChanged"` on `HReportsGridRowBehavior`: Hilan serializes it as `false` even for days it accepts edits for (observed on empty, reported, and system-auto-filled days alike). A day pre-filled by the system (e.g. auto vacation) still renders an enabled `EmployeeReports` row and accepts a full-form-replay save; only the system row itself is locked.

### Filter Buttons
- `ctl00$mp$RefreshSelectedDays` → "ימים נבחרים" (selected days)
- `ctl00$mp$RefreshErrorsDays` → "ימים שגויים" (error days)
- `ctl00$mp$RefreshPeriod` → "דיווח תקופתי" (period report)

---

## Error Wizard (אשף שגויים)

### Read: Error Day Form
```
GET /Hilannetv2/EmployeeErrorHandling.aspx?date={DD/MM/YYYY}&reportId=00000000-0000-0000-0000-000000000000&errorType=63&HideStrip=1&HideEmployeeStrip=1
```
(Note: canonical single-slash path; browsers normalize double-slash but we should use single)

Returns HTML with same form structure as calendar, pre-populated for the error day.

**Open question**: `reportId` and `errorType=63` may vary by error class. The sampled case was "חסר דיווח ליום עם תקן" (missing report for standard day). Other error types may use different `errorType` values. Verify before implementing multi-error-type support.

### Write: Fix Error Day
Same full-form-replay POST as attendance calendar but to the EmployeeErrorHandling URL:
```
POST /Hilannetv2/EmployeeErrorHandling.aspx?date={DD/MM/YYYY}&reportId=...&errorType=63&HideStrip=1&HideEmployeeStrip=1
```
Same form fields — `ManualEntry`, `ManualExit`, `Symbol.SymbolId`, `Comment`, `CompletionToStandard`, `btnSave` ("שמור וסגור").

A valid delta does not prove that the wizard stored the fix. After the save, Shaon reads the home tasks again (`HHomeTasksApiapi/GetData`) and reports success only when the task with this date, `reportId` and `errorType` is gone. When a work-from-home fix continues on the calendar page, the calendar readback proves it instead.

---

## Attendance Types (Org Ontology)

### From Calendar dropdown (English names):
| Code | Name |
|------|------|
| 0 | work day |
| 120 | work from home |
| 481 | vacation |
| 483 | sickness |
| 485 | family sickness |
| 486 | reserve duty |
| 110 | be'er sheva |
| 489 | mourning |
| 140 | course |
| 130 | work abroad |
| 160 | conference |
| 150 | offsite |
| 501 | Parental leave |

### From Absences API (Hebrew names):
Retrieved via `POST /Hilannetv2/Services/Public/WS/HAbsencesApiapi.asmx/GetInitialData` with `{}` body.
Response `Symbols` array contains `{ Id, Name, DisplayName }` — e.g., `{ Id: "481", Name: "חופשה", DisplayName: "481 - חופשה" }`.

Only vacation (481) and sickness (483) appear in the absences API — the full list comes from the calendar page dropdown.

---

## ASMX JSON API Endpoints

Base: `https://{subdomain}.hilan.co.il/Hilannetv2/Services/Public/WS/`

All **read** endpoints use: `POST`, `Content-Type: application/json`, body `{}`, session cookies.
Write/mutating ASMX endpoints may require additional parameters or H-XSRF-Token — not yet verified.
H-XSRF-Token is present as a hidden field on .aspx pages but currently always empty (not enforced as of April 2026).

| Endpoint | Purpose |
|----------|---------|
| `HGeneralApiapi.asmx/GetAppInitialData` | App bootstrap — menu structure, user info, last login |
| `HGeneralApiapi.asmx/GetItemState` | Current employee state |
| `HAbsencesApiapi.asmx/GetInitialData` | Absences page — symbols, table columns, balances |
| `HEmployeeStripApiapi.asmx/GetData` | Employee strip data for the user's own account |
| `HHomeTasksApiapi.asmx/GetTasksInitialCount` | Error/task count on home page |
| `HHomeTasksApiapi.asmx/GetTasksCount` | Detailed task count |
| `HHomeTasksApiapi.asmx/GetReminderCount` | Reminder count |
| `HUtilService.asmx/GetProjects` | Project picker autocomplete (`{"prefixText": "...", "count": 20, "opName": "", "parameters": "1,{YYYY}-{M}-{D},{userId}"}`) |

### GetAppInitialData Response (key fields):
```json
{
  "Menu": {
    "WelcomeText": "שלום, משתמש",
    "LastLoginText": "חיבורך הקודם למערכת: יום שני 10:22",
    "Modules": [...],
    "Tabs": [...]  // Full navigation structure
  }
}
```

---

## Payslip

### Download PDF
```
GET /Hilannetv2/PersonalFile/PdfPaySlip.aspx?Date=01/{MM}/{YYYY}&UserId={orgId}{username}
```
Returns raw PDF. Validate first 4 bytes = `%PDF`.

In the current implementation, the authenticated payslip path gets `orgId` from bootstrap (`GetData`) rather than scraping it from the homepage again.

### Form 106 (annual tax statement)
```
POST /Hilannetv2/Services/Public/WS/Form106Apiapi.asmx/GetInitialData
GET  /Hilannetv2/PersonalFile/Pdf106.aspx/Pdf106-{YYYY}.pdf?UserId={orgId}{username}&Year={YYYY}
```
`GetInitialData` (body `{}`) is what the Angular `personal-file/form-106` page loads. Its model has `Dates` (available years, newest first), `SelectedYear`, `IsPdfPinCodeRequired`, and `PdfViewLink`, which is the relative `Pdf106.aspx` path above. shaon builds that path directly with the payslip `UserId`.

The PDF endpoint returns raw PDF bytes. For a year that has no form, it returns an HTML error page with HTTP 200, so validate the `%PDF` prefix. The page's "download" button uses `GetEncryptedPdf` plus the file-download service; shaon does not use that flow.

### Payslip Range Print
```
GET /Hilannetv2/PersonalFile/PaySlipRangePrint.aspx
```
For printing multiple payslips.

### Modern Payslip Page
```
/Hilannetv2/ng/personal-file/payslip
```
Angular SPA — likely uses ASMX API underneath.

---

## Salary Comparison

```
POST /Hilannetv2/PersonalFile/SalaryAllSummary.aspx
Content-Type: application/x-www-form-urlencoded

__DatePicker_State=01/{MM_start}/{YYYY_start},0,30/{MM_end}/{YYYY_end},0
```
May require `__VIEWSTATE` from initial GET. Response: HTML table with `tr.RSGrid` / `tr.ARSGrid` rows.

---

## Other Observed Pages — In Scope

Pages shaon's shipped commands actually interact with.

### Analyzed Sheet (גיליון מנותח)
```
/Hilannetv2/Attendance/HoursAnalysis.aspx
```
Read-only view of calculated own attendance data. Surfaced as `reports sheet`.

### Correction Log (יומן תיקונים)
```
/Hilannetv2/Attendance/HoursReportLog.aspx
```
Log of attendance corrections the user made on their own account. Surfaced as `reports corrections`.

### Absences (היעדרויות)
```
/Hilannetv2/ng/attendance/absences
```
Angular SPA. Surfaced as `attendance absences` via `HAbsencesApiapi.asmx/GetInitialData` — symbols and balances for the user's own account.

---

## Reports (read-only, self-service)

All at: `/Hilannetv2/Reports/repAttendanceviewerGeneric.aspx?reportName=`

The backing UI is Microsoft SSRS / ReportViewer.

Current shaon behavior:

- `reports show <name>` does a direct GET and parses the first meaningful HTML table from the response
- it does **not** drive the full ReportViewer export flow (`OpType=Export&Format=CSV` / `EXCELOPENXML`)
- bulk date-range export is out of scope for the current `reports show` implementation

Self-service report names accepted by `reports show`:

| reportName | Hebrew | Description |
|------------|--------|-------------|
| `AbsenceReportNEW` | דיווחי נוכחות היעדרות | Own absence reports |
| `AllReportNEW` | נוכחות והיעדרות מרוכז | Combined own attendance & absence |
| `MissingReportNEW` | דיווחי נוכחות חסרים | Missing own attendance reports |
| `ErrorsReportNEW` | דיווחים שגויים | Own attendance error reports |
| `ManualReportingReportNEW` | יומן תיקונים | Own correction log |
| `ManualReportingTotalNEW` | יומן תיקונים מסוכם | Summarized own correction log |
| `AttendanceStatusReportNew2` | סטטוס נוכחות | Own attendance status |
| `CalculateAttendanceData908NEW` | נוכחות מחושבים חודשי | Own monthly calculated |
| `CalculateAttendanceData918NEW` | נוכחות מחושבים יומי | Own daily calculated |

---

## Out of scope

shaon is a single-user self-service tool. Multi-user, manager, approver, roster, employee-directory, file-management, payment-deduction, regulation-exception, and yearly tax-form surfaces of Hilanet exist but are explicitly out of scope. They are not documented here. Adding them would require a project-scope change first; see [CONTRIBUTING.md](CONTRIBUTING.md).
