# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/),
and this project adheres to [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.15.1] - 2026-12-26
### Fixed
- A failed payslip or Form 106 download no longer names the user ID in the error. The request URL holds `UserId` (org ID + username); a transport error such as a dropped connection printed it. The error keeps the document label, for example `GET Payslip 2026-05`.


## [0.15.0] - 2026-12-25
### Changed
- Declare Rust 1.89.0 as the minimum supported version, required by the locked dependencies.
- The CLI and the MCP server build their JSON from the same code. MCP `shaon_salary` shows 2 months by default, as `payroll salary` does; it showed 3.
- **Breaking:** `attendance report range` and MCP `shaon_fill` skip holidays and the days that have a report or an error, as auto-fill does, and list them in `skipped` with their current report. They used to replace reported hours and delete leave. To replace those reports, pass `--replace-reported` or MCP `replace_reported: true`; `replaces` then names each replaced report, in the preview and in the result. A day that Hilan's calendar does not list fails with `calendar_day_missing` before any write.
- **Breaking:** a write preview shows the facts to confirm: one row per day with the type, times and project, and the reports that the write deletes (such as leave) or updates. The raw form payload is no longer in these responses; CLI `--verbose` adds it. JSON fields:
  - `attendance report today`, `day` and `range`, `attendance resolve`, and MCP `shaon_clock_in`, `shaon_clock_out`, `shaon_fill` and `shaon_resolve` return the same object: `action`, `mode`, `executed`, `employee_id`, `days`. A row of `days` has `date`, `attendance_type_code`, `attendance_type`, `entry_time`, `exit_time`, `project`, `replaces` and, when something is not known, `note`.
  - Removed from these responses: `url`, `button_name`, `button_value` and `payload_display` in the CLI (now in `provider_debug` with `--verbose`), `summary` in `attendance report day` and `range` and in `attendance resolve`, and `resolved_project` and `resolved_project_id` in `attendance report today`; `summary`, `url`, `button` and `payload_display` in MCP; and `from`, `to`, `entry`, `exit`, `days_processed`, `execute` and `results` in `shaon_fill`.
  - `attendance report range` prints one object. It printed an array with one object per day.
  - `action` in the CLI is `clock_in`, `clock_out`, `report_day`, `fill` or `resolve`. It was `report-today-in`, `report-today-out`, `report-day`, `report-range` or `resolve`.

### Fixed
- The `fill_missing` action in `attendance overview` and MCP `shaon_overview` now suggests auto-fill for the month, which writes only the missing days. It used to suggest a date range that also replaced reported days and deleted leave between them. In JSON, `month` and `dates` replace `from` and `to`, and `command`, `tool` and, above the 10-day limit, `max_days` are new.
- Auto-fill skips every day that `attendance overview` counts as reported. It used to replace leave days that Hilan shows without a type name, and delete the leave.
- A save that Hilan does not answer (timeout, dropped connection, HTTP 5xx) is checked against the calendar and is reported as saved or as `attendance_submit_outcome_unknown`, which stops auto-fill. It used to be reported as failed.
- `attendance resolve` and MCP `shaon_resolve` report success only after Hilan no longer lists the error; otherwise they fail with `attendance_fix_outcome_unknown`.
- A master key that is missing or malformed for one run no longer deletes the saved session and its trusted-browser cookie, so the next run with the right key needs no new two-factor code.
- MCP tools mark every failure with `isError: true`. They used to return the error object as a successful result.
- `attendance auto-fill --execute` and MCP `shaon_auto_fill` fail with `auto_fill_days_failed` when a day is not saved, and list the saved and failed days in `details`. The CLI used to exit 0. A successful result no longer has `summary.failed`.
- With `--json`, every failure that has an error code prints one `error` object with `code`, `message`, `retryable` and `details`. Only two-factor errors did; the others printed text on stderr.
- `attendance errors`, `attendance overview`, MCP `shaon_errors` and `shaon_overview` have a `warnings` list that says when the fix lookup failed. The days used to look like errors without a fix.
- MCP write tools refuse a malformed time with `invalid_time` before any request. `shaon_fill` used to send an entry such as `9` to Hilan.
- `--type` and the MCP `type` accept only a code or a name from `attendance types`; the other values fail with `unknown_attendance_type` before any write, and the error lists the available types. Only `attendance report today` checked a number; the other writes sent any number, or an empty value, to Hilan. So a code now needs the type list, as a name does: when the 24-hour cache is old, the command first loads the list, and fails if it cannot. The `attendance_type` of an auto-fill result is now the name also when the type was given as a code.
- With `--json`, a malformed date, month or time, an inverted date range, `attendance auto-fill` without `--type` or `--hours`, and a day without exactly one error to resolve print an `error` object with a code. They used to print text on stderr.
- `attendance report today` uses the same write path as `attendance report day`, so its failures have a code, such as `attendance_submit_failed`.
- `attendance overview`, `attendance errors`, MCP `shaon_overview` and `shaon_errors` warn with `attendance_types_failed` and the cause when the attendance types cannot be loaded. The list used to be empty without a reason.
- Errors and warnings from a failed read, such as `fix_targets_failed`, name the cause, for example the HTTP status. They used to name only the step that failed.
- An error for a save with an unknown outcome says it once. The text used to repeat itself.
- A time with one minute digit, such as `9:5`, is refused with `invalid_time`.
- The preview of `attendance resolve` and MCP `shaon_resolve` for a missing report shows the name that Hilan gives to the type. It used to show "work from home" for type 120 in every organization.
- `attendance report range --execute` and MCP `shaon_fill` with no day to write return `executed: true`, which agrees with `mode: "executed"`. They used to return `false`.
- On Linux, `shaon auth`, the missing-password errors and the docs say that a reboot clears the stored login, and name the way to keep it: `SHAON_PASSWORD` with `SHAON_MASTER_KEY`.


## [0.14.11] - 2026-12-16
### Fixed
- Clocking out now updates the existing clock-in calendar row instead of targeting a different row.
- Payslip and Form 106 downloads now restrict replacement files to the owner before writing sensitive contents.


## [0.14.10] - 2026-12-14
### Changed
- Publish skills with a pinned version of Skild and locked dependencies.


## [0.14.9] - 2026-12-14
### Added
- Add `shaon logout` to delete the configured account's stored Keychain credentials.

### Fixed
- Isolate development builds in the `shaon-cli-dev` Keychain service so rebuilds do not prompt for the release credentials.


## [0.14.8] - 2026-12-13
### Security
- Require HTTPS for Hilan requests and redirects. Test-only injected base URLs remain limited to loopback HTTP.


## [0.14.7] - 2026-12-13
### Security
- Update `quinn-udp` to 0.5.16 to address a receive-loop denial-of-service advisory.


## [0.14.6] - 2026-12-13
### Fixed
- Project reporting now accepts an empty calendar slot when Hilanet displays a default work type but has no saved attendance record.


## [0.14.5] - 2026-12-13
### Fixed
- `attendance status` and MCP `shaon_status` report actual entry and exit times instead of treating the calendar's total hours as an entry. The existing JSON `total_hours` field is now populated from visual duration cells and retained when optional grid details are unavailable or ambiguous. Auto-fill skips duration-only reported days as already filled.


## [0.14.4] - 2026-12-13
### Fixed
- `attendance status` and MCP `shaon_status` keep the base calendar available when optional exit-time enrichment fails.


## [0.14.3] - 2026-12-13
### Fixed
- `attendance status --json` and MCP `shaon_status` now show saved exit times for reported workdays using one batched read-only calendar request.


## [0.14.2] - 2026-12-13
### Fixed
- Calendar saves now verify the attendance type, record identity, cleared times and hidden project ID. If Hilan cannot confirm a change, Shaon reports an unknown outcome and does not retry the save.


## [0.14.1] - 2026-12-13
### Fixed
- Auto-fill stops after an unknown attendance save outcome and reports completed and failed days instead of attempting later dates.
- Attendance writes reload the selected calendar row and confirm its saved entry, exit and project values; an unconfirmed save returns an error without retrying the write.


## [0.14.0] - 2026-12-13
### Added
- Optional `--project <code-or-name>` flag on attendance write commands (`attendance report today --in`, `day`, `range`, `auto-fill`, `resolve`) and matching `project` parameter on MCP attendance write tools, resolving projects via `HUtilService.asmx/GetProjects` for Hilanet tenants with project reporting.


## [0.13.0] - 2026-12-13
### Added
- Interactive 2-step verification (SMS / Authenticator OTP with hidden input, bounded SMS resend with cooldown) and explicit opt-in trusted-browser (`saveBrowser`) cookie persistence in `shaon auth` (`--save-browser` or interactive confirmation), plus structured `two_factor_required` errors for non-interactive CLI `--json` and MCP callers.

## [0.12.3] - 2026-12-12
### Changed
- Updated the MCP SDK and its macros to 3.13.0.


## [0.12.2] - 2026-12-11
### Security
- Updated `serde_json` to 1.0.157 to address RUSTSEC-2026-0649, RUSTSEC-2026-0650, and RUSTSEC-2026-0659.

## [0.12.1] - 2026-12-06
### Changed
- Minimum supported Rust version is now 1.85, required by jiff 1.0.


## [0.12.0] - 2026-11-27
### Changed
- The Rust API now uses `shaon::core::Date`. `previous_month_start` returns `Result<Date, jiff::Error>`. CLI and MCP wire formats are unchanged.

### Security
- Updated to the published MCP SDK (`rmcp` 3.12.0) and disabled its Chrono feature, removing Chrono from the locked dependency graph.
- Updated `url` to 2.5.9 and `cookie` to 0.18.3. The existing Cargo Deny policy applies to the updated dependency graph.


## [0.11.0] - 2026-11-21
### Added
- `shaon payroll form106 download --year YYYY` and the MCP tool `shaon_form106_download` download the annual Form 106 tax statement as a PDF sealed with the Hilan password.


## [0.10.6] - 2026-10-25
### Fixed
- The Homebrew and Scoop packaging jobs now open and merge their PRs with a short-lived release App token scoped to homebrew-tap,scoop-bucket. v0.10.4's packaging steps failed with 401 Bad credentials (expired PACKAGING_REPO_GITHUB_TOKEN PAT).
- The release workflow re-fetches the freshly created tag so tag-validating steps see it.


## [0.10.4] - 2026-10-25
### Fixed
- The release workflow creates the `v*` tag with the release App and creates
  the GitHub release with the same App token. The v0.10.3 tag was created but
  its release step failed with 401 Bad credentials (expired PAT), so no
  release was published; this release publishes the v0.10.3 artifacts as
  v0.10.4.

## [0.10.3] - 2026-10-25
### Security
- Updated rustls to 0.23.46, rustls-webpki to 0.103.16 and quinn-proto to 0.11.19 to fix current RustSec advisories.
- Updated the bundled root certificates (webpki-roots 1.0.10).
- Release and skill-publishing workflows run on Node 24.

### Changed
- Bumped `rmcp` to 3.7.0 and `tokio` to 1.54.1.


## [0.10.2] - 2026-10-20
### Fixed
- macOS release binaries are signed with a Developer ID and notarized when the release signing secrets are configured. Keychain then keys the `shaon-cli` item's partition to the team ID instead of the build hash, so one "Always Allow" survives `brew upgrade`. The first run of the first signed release asks one last time.


## [0.10.1] - 2026-10-19
### Changed
- Bumped `serde_json` to 1.0.154 and `zeroize` to 1.9.1.


## [0.10.0] - 2026-10-11
### Changed
- Migrated the MCP server to rmcp 3 (breaking dependency upgrade); also bumped lopdf, rustls, base64 and other dependencies.
- macOS release binaries are now built on macos-15 runners.

### Fixed
- The MCP server now reports `shaon` as its server identity in `serverInfo`.
- Bumped `rand` to 0.8.6 to address an unsoundness advisory with a custom logger.
- Satisfied Rust 1.99 clippy lints.


## [0.9.3] - 2026-07-06
### Fixed
- Attendance day edits no longer reject every self-service day. The 0.9.2 disabled-row guard read the grid's `CanBeChanged` flag, which Hilan serializes as `false` even for editable days, so every calendar write failed closed. The guard now keys off the rendered save-button `disabled` attribute, which correctly distinguishes locked days (outside the self-service window) from editable ones.


## [0.9.2] - 2026-06-29
### Fixed
- Attendance day reporting now fails closed when Hilan renders the selected calendar row as disabled, including the self-service editable date range in the error, so dry runs do not advertise stale months as reportable.


## [0.9.1] - 2026-05-03
### Fixed
- macOS binaries are now signed through `scripts/codesign-macos.sh` with the canonical identifier `io.github.avivsinai.shaon` and an explicit identifier-based designated requirement, so Keychain approvals survive local rebuilds and release upgrades. Existing macOS users may need one final "Always Allow" approval, or to recreate the `shaon-cli` Keychain item, because old approvals were tied to the previous signing requirement.

### Changed
- `scripts/run.sh` and the release workflow now share the same macOS codesigning helper; `scripts/setup-codesign.sh` is retained as a compatibility notice and is no longer required for normal builds.


## [0.9.0] - 2026-05-03
### Changed
- Calendar attendance submit now mirrors Hilan's async browser transport more closely, including selected-day refresh encoding, browser headers, redirect rejection, hidden field preservation, and existing row ObjectId reuse when overwriting a day.
- Calendar status parsing now reads selected-day detail rows so entry, exit, total-hours, and attendance-type values survive the visual calendar merge.

### Security
- Post-login `GetAppInitialData` hydration errors no longer include response bodies, avoiding Hilan app-bootstrap PII in propagated errors and warning logs.

## [0.8.3] - 2026-04-13
### Added
- Windows packaging is now part of the release pipeline, enabling Scoop distribution for future releases.
- Release metadata validation now checks skill frontmatter versions in addition to plugin manifests and `Cargo.toml`.

### Changed
- Release automation now follows the same PR-based flow as `yoetz`: merge `chore(release): vX.Y.Z` on `main`, let CI create the tag/release, and then open `gh`-driven PRs to update Homebrew and Scoop.
- `README.md` now documents the marketplace, `skills.sh`, Homebrew, Scoop, checksum verification, and release/download surfaces in the same style as the other public Aviv Sinai CLI repos.
- Plugin metadata and the `shaon` skill frontmatter are now kept in-version with the workspace release.


## [0.8.2] - 2026-04-13
### Added
- New `attendance_fix_partial_commit` provider error code with structured `details.partial_commit = { date, desired_type_code?, completed_steps[], failed_step, remaining_steps[], source }` for the multi-step `ErrorWizardThenCalendar` fix flow. All step arrays use the same shape `{ key, label, committed, outcome }` where outcome ∈ `committed` / `skipped` / `failed_outcome_unknown` / `failed_rejected` / `not_attempted`. CLI renders a human block listing committed/failed/remaining steps; MCP surfaces the JSON via `ToolError.details`.

### Changed
- `shaon auth` now re-prompts and refreshes stored credentials when the existing password fails verification, and `shaon auth --force-prompt` forces a deterministic credential refresh.
- `shaon payroll payslip password` now requires `--force-sensitive-output` and carries stronger current-password-only warning text in CLI/docs/skill routing.
- `shaon_fill` MCP responses now return full per-day preview objects instead of only `{date, executed, employee_id}` stubs.

### Security
- Async ASP.NET write responses now fail closed with an outcome-unknown error when Hilan returns HTML/login content or malformed delta instead of a valid async write response.
- Downloaded payslip PDFs are now chmod `0600` on Unix after write.

## [0.8.1] - 2026-04-12
### Added
- **Responsibility and Scope** section in README with user-responsibility language, single-user scope statement, independence disclaimer, and MIT AS-IS / no-warranty language.
- **Human-attested writes** section in `skills/shaon/SKILL.md` directing agents to run dry-run first, surface the preview, and require explicit user confirmation before any `--execute`.
- **Responsible Contributions** guardrails in `CONTRIBUTING.md` (no aggregation, no third-party scraping, no CAPTCHA/MFA bypass, no circumvention of provider terms).

### Changed
- All MCP write-tool descriptions and `execute` field descriptions now read "Human-attested write. Only set `execute=true` after the user has reviewed the dry-run preview and explicitly confirmed submission." — generic MCP clients that do not load the skill see this guidance via the tool schema directly.
- `shaon_payslip_download` MCP tool: `include_bytes` is now explicit opt-in (previously defaulted to `true` when no `output_path` was supplied). Description warns that MCP responses may be logged.
- `payroll payslip password` is demoted from common command listings and now carries a **Sensitive** warning everywhere it appears — it reveals the current Hilan login password in plaintext. Help text, README, and skill routing all call this out.
- `ARCHITECTURE.md` no longer claims "no write happens by accident"; language is now "shaon is designed to make accidental writes hard, not impossible."
- `PROTOCOL.md` manager / approver / roster protocol notes are explicitly marked as observed-only and out of scope for shaon contributions.
- Top-level descriptions in README, SKILL.md, and `plugin.json` narrowed to "personal attendance, payslip, salary, and related self-service tasks on the user's own Hilan account."
- `SECURITY.md`: vulnerability reporting now goes through GitHub Security Advisories; removed public contact email. Credential-storage note rephrased from an absolute claim to "by default, stored in the OS keychain for local interactive use."

### Security
- Reduced the default agent-visible surface for payslip bytes and the current login password — both are now opt-in with explicit warnings.

## [0.8.0] - 2026-04-12
### Added
- `attendance report day` makes single-day reporting first-class instead of routing through a one-day range fill.
- MCP now exposes `shaon_resolve` for error-day fixes and `shaon_payslip_download` for password-protected payslip retrieval.
- `payslip view` opens a payslip in Preview on macOS via `open -fa Preview`; no file is stored in shaon's cache.
- `payslip password` prints the current Hilan password used for new password-protected payslip PDFs.

### Changed
- The CLI is now a pristine hierarchical tree: `attendance`, `payroll`, `reports`, plus top-level `auth`, `serve`, and `completions`.
- `auth` is now the only local credential setup flow. Re-run `shaon auth` if you need to refresh stored credentials.
- Old flat command names were removed without aliases or migration shims.
- `attendance resolve` now auto-detects the provider fix target from overview/error data instead of exposing `report_id` / `error_type`.
- `sheet`, `corrections`, and `reports show` now use a stable JSON report schema instead of raw provider table payloads.
- `sync-types` was replaced by the hidden admin command `cache refresh attendance-types`.
- Bundled keychain credentials now store the Hilan password and a local master key together in the `shaon-cli` entry.
- `SHAON_MASTER_KEY` now controls headless local cache encryption alongside `SHAON_PASSWORD`.
- Downloaded payslip PDFs are now password-protected with the Hilan password before being written to disk.

### Security
- Session-cookie encryption keys are now derived from the local master key with HKDF-SHA256 before AES-256-GCM encryption at rest.

## [0.7.0] - 2026-04-12
### Added
- **Self-signed codesign identity** (`scripts/setup-codesign.sh`): creates a local codesigning identity so macOS Keychain "Always Allow" persists across rebuilds. Previously ad-hoc `codesign -s -` produced a new cdhash-based designated requirement per build, re-prompting every time. `scripts/run.sh` now prefers the identity; ad-hoc fallback only when it's missing.
- **`ARCHITECTURE.md`**: high-level map of workspace crates, trait boundaries, and the two-layer Hilan protocol.
- **End-to-end orchestration tests**: `spawn_test_server` coverage of `ErrorWizardThenCalendar` (no-conflict + delete-then-resubmit paths).

### Fixed
- **Unified submit/fix flow**: auto-deletes conflicting absence rows before applying a work-type. Vacation → WFH no longer silently rejected with `קיים דיווח בזמן המדווח`; one `shaon fix` or `shaon fill --execute` call handles the two-step orchestration transparently.
- **Payslip download**: `OrgId` now sourced from `api::bootstrap()` instead of a fragile homepage HTML regex. Resolves `payslip_download_failed: Could not find OrgId`.
- **Parser: `selected_row_date`**: raw string terminator bug (`"#` ended the `r#"…"#` literal) caused the fail-closed guard to trip on every valid response.
- **Parser: `parse_aspx_delta`**: UTF-8 safe slicing; previously panicked on Hebrew alert payloads (`קיים דיווח…`).
- **Parser: RowData binding**: returns the block matching the requested `ReportDate` instead of the first one on the page.
- **Multi-row conflict deletion**: deletes all blocking absence rows for the target day, not just the first.
- **Session expiry detection**: narrowed to path-based match so `/HilanCenter/Public/api/LoginApi/…` (the login endpoint itself) isn't flagged as an auth redirect.
- **Hilan async writes**: explicit `alert()` / `HWarning()` / `HError()` detection in delta responses. No more silent `executed: true` when the server actually rejected.

### Changed
- **Bootstrap cached per client/session**: invalidated on reauth. Removes 3× redundant `GetData` calls per write.
- **DRY**: calendar / error-wizard `browser_fields` allowlists hoisted to module-level constants.
- **DRY**: step-preview rendering consolidated into a shared `render_step_list` helper used by both `attendance::compose_submit_preview_steps` and `provider::preview_with_steps`.
- **LazyLock**: 16 × `Selector::parse(...).unwrap()` migrated to module-scope `LazyLock` statics.
- **Release workflow + Homebrew formula**: `caveats` block explains the ad-hoc install path and points users at `setup-codesign.sh` for a stable local signing identity. `scripts/install.sh` prints the same guidance on macOS.
- **Logo**: tightened to industry-standard ~10% safe-zone (character fills ~80% of canvas).

### Security
- **`scripts/setup-codesign.sh`**: does NOT pass `-A` to `security import`. Explicit `-T /usr/bin/codesign` allowlist only; other local processes can't use the signing key without user approval.

## [0.6.0] - 2026-04-11
### Added
- **`AttendanceSource` enum**: distinguishes user-reported, system-auto-filled, holiday, and unreported days
- **Direct month navigation**: jump to any month via `calendar_monthChanged` postback instead of clicking prev/next repeatedly
- **ASP.NET async postback support**: `post_aspx_async()` with delta response parser for UpdatePanel content
- **401/403 re-authentication**: automatic re-login on session expiry (not just login redirects)
- **Request rate-pacing**: 200ms minimum delay between HTTP requests to prevent WAF blocks
- **`SHAON_SESSION_KEY` env var**: bypass OS keychain for session cookie decryption in headless/CI environments
- **Clanker logo**: robot punching a time clock

### Fixed
- **Calendar parsing**: parse the visual calendar grid (`td[Days]` cells) instead of the never-rendered attendance data grid — was returning only 1 day per month
- **Attendance type extraction**: read `title` attribute for type names (e.g., "work from home") and `fh-x` icon for system auto-fill
- **Month navigation**: use `calendar_monthChanged` event for direct jumps; fall back to step-by-step prev/next with iteration cap (24 steps max)
- **Build cache**: `run.sh` now checks `crates/` directory for changes, not just `src/`

### Changed
- `CalendarDay.is_reported()` now checks `AttendanceSource` instead of presence of entry_time/attendance_type
- `CalendarDay` includes `source` field in JSON output

## [0.5.0] - 2026-04-10
### Added

- **Workspace architecture**: split into `hr-core` (generic traits/DTOs), `provider-hilan`, `shaon-cli`, `shaon-mcp`
- **`AttendanceProvider` trait**: generic interface for HR providers with optional `SalaryProvider`, `PayslipProvider`, `ReportProvider`, `AbsenceProvider`
- **`overview` command**: full agent context in one call (identity, summary, types, errors, suggestions)
- **`auto-fill` command**: batch fill missing days with safety cap (`--max-days`)
- **MCP server** (`shaon serve`): 12 tools via rmcp 1.3 stdio transport
- **Encrypted session cookies**: AES-256-GCM with random DEK in OS keychain
- **Session reuse**: persistent cookies across CLI invocations (no re-login)
- **Salary via ASMX API**: direct JSON parsing instead of HTML scraping
- **Fix param discovery**: auto-extract `reportId`/`errorType` from tasks API
- **Lazy ontology sync**: types auto-refresh with 24h TTL
- **Shell completions**: `shaon completions bash|zsh|fish`
- **Version stamping**: dev builds show git hash (`0.5.0+abc1234`)
- **Tracing**: `--verbose`/`--quiet` flags with structured logging to stderr

### Changed

- Config path: `~/.shaon/` (simple dotfile, no platform-specific paths)
- Calendar parser: reads `ov` attribute for attendance type (not dropdown text)
- ASMX API: parse raw JSON directly (no `{"d": ...}` wrapper assumption)
- Salary: uses `PaymentsAndDeductionsApiapi/GetInitialData` JSON API
- Codesign: stable shaon identifier for keychain persistence
- Release script: PR-based workflow (creates branch + PR, not direct push)

### Fixed

- Calendar parser fabricating days from time strings like "09:00"
- `fill` re-authenticating per day (session reuse)
- `clock-in` silently clearing existing exit time/comment
- Salary percent_diff losing sign on decreases
- OrgId regex failing on escaped JSON in homepage
- Keychain not persisting (missing `apple-native` feature)
- Rate limiting from excessive logins

### Security

- Credentials in OS keychain (macOS Keychain, Linux kernel keyring, which a reboot clears)
- Session cookies encrypted at rest (AES-256-GCM)
- Native-TLS eliminated (rustls-only)
- Subdomain validation prevents URL manipulation
- Username masked in logs (PII protection)
- Gitleaks + cargo-deny in CI


## [0.4.0] - 2026-04-10

### Added

- Codex plugin manifest for the shared agent distribution
- Shared skill symlinks under `.claude/skills` and `.agents/skills`
- Release automation hooks for Homebrew tap updates


## [0.3.0] - 2026-04-10

Initial public release.

### Added

- Auth and setup: `auth`, `sync-types`, `types`
- Attendance reads: `status`, `errors`, `report`, `sheet`, `corrections`, `absences`
- Attendance writes: `clock-in`, `clock-out`, `fill`, `fix`
- Payroll: `payslip`, `salary`
- Safe-by-default write model (`--execute` required for live submission)
- ASP.NET WebForms form replay for attendance pages
- Direct ASMX JSON endpoint support
- TOML config with per-platform paths
- Claude Code skill and plugin manifest
- CI workflow (Ubuntu + macOS, clippy, fmt, test)
- MIT license

[0.3.0]: https://github.com/avivsinai/shaon/releases/tag/v0.3.0
[0.4.0]: https://github.com/avivsinai/shaon/releases/tag/v0.4.0
[0.5.0]: https://github.com/avivsinai/shaon/releases/tag/v0.5.0
[0.6.0]: https://github.com/avivsinai/shaon/releases/tag/v0.6.0
[0.7.0]: https://github.com/avivsinai/shaon/releases/tag/v0.7.0
[0.8.0]: https://github.com/avivsinai/shaon/releases/tag/v0.8.0
[0.8.1]: https://github.com/avivsinai/shaon/releases/tag/v0.8.1
[0.8.2]: https://github.com/avivsinai/shaon/releases/tag/v0.8.2
[Unreleased]: https://github.com/avivsinai/shaon/compare/v0.8.2...HEAD
