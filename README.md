# shaon

<p align="center">
  <img src="assets/logo.jpg" alt="Shaon — a clanker punching a time clock" width="200">
</p>

[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/avivsinai/shaon/badge)](https://scorecard.dev/viewer/?uri=github.com/avivsinai/shaon)
[![CI](https://github.com/avivsinai/shaon/actions/workflows/ci.yml/badge.svg)](https://github.com/avivsinai/shaon/actions/workflows/ci.yml)
[![Gitleaks](https://github.com/avivsinai/shaon/actions/workflows/gitleaks.yml/badge.svg)](https://github.com/avivsinai/shaon/actions/workflows/gitleaks.yml)
[![Release](https://img.shields.io/github/v/release/avivsinai/shaon?display_name=tag)](https://github.com/avivsinai/shaon/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust: 1.89+](https://img.shields.io/badge/rust-1.89%2B-orange.svg)](https://www.rust-lang.org/)

`shaon` is a Rust CLI, MCP server, and agent skill for personal attendance, payslip, salary, and related self-service tasks on your own Hilan account.

## Features

- **One tool, three surfaces**: use `shaon` as a CLI, an MCP server (`shaon serve`), or an agent skill for Claude Code / Codex-compatible workflows.
- **Safety-first writes**: attendance writes preview by default and require explicit `--execute` for live submission.
- **Payslips, tax forms, and salary**: download or open password-protected payslips, download the annual Form 106, and fetch recent salary history.
- **Agent-friendly JSON**: status, overview, errors, reports, and payroll commands return stable structured output.
- **Release-ready distribution**: GitHub Releases publish checksummed binaries; Homebrew and Scoop are updated from the release workflow.

## Responsibility and Scope

You are responsible for all attendance submissions, payslip downloads, and credential handling performed with this tool. Use is conditional on your compliance with your employer's policies and your Hilanet customer's terms of service. `shaon` is intended for automating your own single-user account; multi-user, aggregation, and third-party-data use are out of scope.

`shaon` is an independent open-source project. It is not endorsed by, affiliated with, or sponsored by Hilan Ltd. Hilan and Hilanet are names and marks of their respective owner, used solely to identify compatibility and the target system. No trademark license is granted, and no claim of sponsorship, endorsement, or affiliation is made.

`shaon` is not payroll, tax, HR, legal, or employment-compliance advice. The software is provided "AS IS" under the MIT License, without warranty of any kind.

## Installation

HTTPS connections trust the operating system's certificate store. Minimal Linux
images need their distribution's `ca-certificates` package installed.

### Homebrew (macOS / Linux)

```bash
brew install avivsinai/tap/shaon
```

### Scoop (Windows)

Windows bucket installs start with the first release produced by the PR-based release workflow in this repo. If the current latest release predates Windows packaging, wait for the next tagged release or build from source.

```powershell
scoop bucket add avivsinai https://github.com/avivsinai/scoop-bucket
scoop install shaon
```

### Install Script

```bash
curl -fsSL https://raw.githubusercontent.com/avivsinai/shaon/main/scripts/install.sh | bash
```

Pin a specific release if needed:

```bash
curl -fsSL https://raw.githubusercontent.com/avivsinai/shaon/main/scripts/install.sh | VERSION=v0.8.2 bash
```

### Cargo

```bash
cargo install --git https://github.com/avivsinai/shaon shaon
```

### Prebuilt Binaries

Download a release asset from [GitHub Releases](https://github.com/avivsinai/shaon/releases) and place the extracted `shaon` binary on your `PATH`.

```bash
# macOS (Apple Silicon)
curl -LO https://github.com/avivsinai/shaon/releases/latest/download/shaon-aarch64-apple-darwin.tar.gz
tar xzf shaon-aarch64-apple-darwin.tar.gz

# macOS (Intel)
curl -LO https://github.com/avivsinai/shaon/releases/latest/download/shaon-x86_64-apple-darwin.tar.gz
tar xzf shaon-x86_64-apple-darwin.tar.gz

# Linux (x86_64)
curl -LO https://github.com/avivsinai/shaon/releases/latest/download/shaon-x86_64-unknown-linux-gnu.tar.gz
tar xzf shaon-x86_64-unknown-linux-gnu.tar.gz
```

If you are working from a repo checkout, prefer:

```bash
scripts/run.sh <command> [args]
```

On macOS, `scripts/run.sh` signs the local build ad-hoc with the stable
identifier `io.github.avivsinai.shaon` and an identifier-based designated
requirement. Release artifacts use the same identifier and are signed with a
Developer ID and notarized when the release signing secrets are configured,
otherwise ad-hoc as for local builds. If you previously approved a build with
a different signature in Keychain, macOS may ask for "Always Allow" once.

### Agent Skill

Install the `shaon` skill for Claude Code or repo-native skill managers:

<details open>
<summary><b>Via skills.sh</b></summary>

```bash
npx skills add avivsinai/shaon -g -y
```

</details>

<details>
<summary><b>Via Skills Marketplace (Claude Code)</b></summary>

> **Known issue:** Claude Code marketplace installs currently clone over SSH, which can prompt for SSH keys unexpectedly. See [anthropics/claude-code#14485](https://github.com/anthropics/claude-code/issues/14485). If that affects your setup, prefer `skills.sh`.

```bash
/plugin marketplace add avivsinai/skills-marketplace
/plugin install shaon@avivsinai-marketplace
```

</details>

<details>
<summary><b>Manual install</b></summary>

```bash
git clone https://github.com/avivsinai/shaon.git
cp -r shaon/.claude/skills/shaon ~/.claude/skills/
```

</details>

Codex CLI does not currently support marketplace indirection. Use the repo-native skill layout or `skills.sh`.

## Quick Start

Create `~/.shaon/config.toml`:

```toml
subdomain = "mycompany"
username = "123456789"

# optional
payslip_folder = "/Users/you/Downloads/payslips"
payslip_format = "%Y-%m.pdf"
```

Authenticate once:

```bash
shaon auth
```

After upgrading from an old build, run `shaon logout` then `shaon auth` once with the installed binary to get a clean Keychain entry.

`shaon logout` deletes the stored keychain credentials for the configured subdomain and username. It succeeds when no entry exists. It does not unset `SHAON_PASSWORD`, `SHAON_MASTER_KEY`, or other environment overrides.

On Linux the credentials are stored in the kernel keyring (keyutils), not in a desktop keyring such as GNOME Keyring. A reboot clears them, and they can expire after a few days without use; then run `shaon auth` again. For a login that survives a reboot, set `SHAON_PASSWORD` and `SHAON_MASTER_KEY` (32 random bytes in base64, for example from `openssl rand -base64 32`; keep the same value) from a secret store that you control.

If stored credentials are stale and you want a deterministic refresh prompt:

```bash
shaon auth --force-prompt
```

If your organization requires 2-step verification (SMS or Authenticator), `shaon auth` prompts interactively for the one-time code (with hidden input). When Hilan offers to remember the browser, `shaon auth` asks for explicit opt-in (`Remember this browser for future logins? [y/N]`, defaulting to No) — or pass `--save-browser` to opt in without prompting — before saving Hilan's trusted-browser cookie in the encrypted cookie store. Non-interactive commands and MCP tools return a `two_factor_required` error directing you to run `shaon auth` interactively.

If Hilan presents a CAPTCHA, solve it in the browser and rerun the command.

## Common Commands

### Read your current state

```bash
shaon attendance overview --month 2026-04
shaon attendance status --month 2026-04
shaon attendance errors --month 2026-04
shaon reports sheet
shaon reports corrections
shaon payroll salary --months 6
```

JSON contract notes for agents:

- `shaon attendance status --json` returns `{ month, employee_id, days[] }` with `day_name`, `entry_time`, `exit_time`, `attendance_type`, `total_hours`, `has_error`, `error_message`, and `source`.
- `shaon attendance overview --json` returns `missing_days` as `{ date, day_name }` objects rather than bare strings.
- `suggested_actions` is a tagged union keyed by `kind`; action fields live at the top level rather than inside a generic `params` bag. `fill_missing` carries `month`, `count`, `dates`, the auto-fill `command` to run, the MCP `tool` that does the same, and `max_days` when more than 10 days are missing.
- `shaon attendance overview --json --detailed` adds a top-level `days[]` array using the same schema as `attendance status --json`.
- A failure that has an error code prints `{ "error": { code, message, retryable, details } }` on stdout under `--json`, and the command exits 1. MCP tools return the same object with `isError: true`. A malformed date, month or time is refused before any request, with `invalid_date`, `invalid_month`, `invalid_hours` or `invalid_time`. A `--type` that is not in `attendance types` is refused before any write with `unknown_attendance_type`, and `attendance auto-fill` without `--type` or `--hours` with `invalid_auto_fill_request`. Failures without a code are plain text on stderr: other missing or conflicting options, configuration errors, and failures of `auth`, `payroll payslip view` and `cache refresh` other than `two_factor_required`.
- `attendance report` and `attendance resolve` print one object for a preview and for a write: `action`, `mode`, `executed`, `employee_id` and `days`. `executed` is true when the command ran with `--execute` and did not fail, also when `days` is empty because there was nothing to write. `attendance report range` leaves a holiday, or a day that has a report or an error, as it is and lists it in `skipped`, with the current report in the fields of `attendance status`; `--replace-reported` (MCP `replace_reported: true`) writes those days too. As in auto-fill, a day that Hilan filled itself does not count as reported. Each row of `days` has the day as it will be (`date`, `attendance_type_code`, `attendance_type`, `entry_time`, `exit_time`, `project`) and `replaces`, the reports that the write deletes or updates, with their type, times and project. `replaces: null` means that they are not known, and `note` says why. With `--verbose`, `provider_debug` adds the raw form payload; MCP has no such option. An `attendance_fix_partial_commit` error still has the payload of the finished steps in `details`, on both.
- `attendance auto-fill` continues after a day that Hilan rejects, and then fails with `auto_fill_days_failed`; `details` lists `completed_days` and `failed_days`.
- `warnings` in `attendance errors` and `attendance overview` lists lookups that failed. With a `fix_targets_failed` warning, a null `fix_params` means unknown, not that the error has no fix. With an `attendance_types_failed` warning, an empty `attendance_types` means unknown.

### Report or fix attendance

```bash
# Preview first: each day shows its type, times and project, and the reports that the write replaces
shaon attendance report day 2026-04-09 --type "regular" --hours 09:00-18:00
shaon attendance resolve 2026-04-09 --type "regular" --hours 09:00-18:00
shaon attendance auto-fill --month 2026-04 --type "work from home" --hours 09:00-18:00

# Optional: pass --project <code-or-name> on tenants with project reporting
shaon attendance report day 2026-04-09 --type "work from home" --hours 09:00-18:00 --project 1001

# Then execute when the preview looks right
shaon attendance report day 2026-04-09 --type "regular" --hours 09:00-18:00 --execute
shaon attendance resolve 2026-04-09 --type "regular" --hours 09:00-18:00 --execute
shaon attendance auto-fill --month 2026-04 --type "work from home" --hours 09:00-18:00 --execute
```

### Payslips

```bash
shaon payroll payslip download --month 2026-03
shaon payroll payslip view --month 2026-03
shaon payroll form106 download --year 2025
```

`payroll form106 download` saves the annual Form 106 (טופס 106) tax statement, sealed with your Hilan password like a payslip. `--year` defaults to the previous year; a year your employer has not issued yet fails with `form106_download_failed`.

`shaon payroll payslip password --force-sensitive-output` prints the current Hilan account password in plaintext to standard output. It does not recover historical passwords used for PDFs encrypted before a password change. Run it only on a private interactive terminal you control.

For the exact live surface, use:

```bash
shaon --help
shaon <command> --help
```

## MCP Server

The tools return the same JSON as the CLI commands under `--json`, from the same code, and refuse the same bad arguments. Only the payslip and Form 106 downloads have their own response.

Start the server with:

```bash
shaon serve
```

Example MCP config with an installed binary:

```json
{
  "mcpServers": {
    "shaon": {
      "command": "shaon",
      "args": ["serve"]
    }
  }
}
```

From a repo checkout, use `scripts/run.sh serve` instead of `shaon serve`.

On Hilanet tenants with project reporting, `shaon_clock_in`, `shaon_fill`, `shaon_auto_fill`, and `shaon_resolve` accept an optional `project` code or name. When a project name is duplicated or autocomplete results are capped, pass the exact project ID; range operations preflight candidate days and pin a single canonical project ID before writing.

An empty day can display a default work type. You can still specify the intended type and project when reporting that day. Shaon checks the calendar row and project picker before submitting.

## Safety

- Treat attendance writes as human-attested actions under your identity.
- Write commands preview by default.
- Use `--execute` in the CLI, or `execute: true` over MCP, only after reviewing the preview, including the reports in `replaces`, and explicitly deciding to submit it.
- Codes that end in `_outcome_unknown` mean that Hilan may have stored the write: it did not answer clearly, and reading the day back did not prove it. Check `attendance status` (or `attendance errors` after `resolve`) before you submit again.
- `attendance report range` and `attendance auto-fill` leave holidays and days that have a report or an error as they are. To correct a day with an error, use `attendance resolve`. Only `attendance report range --replace-reported` (MCP `replace_reported: true`) writes those days.
- Bulk flows such as `attendance auto-fill` stay capped unless you raise the limit explicitly.
- CAPTCHA challenges must be solved manually in the browser.

## Verifying Downloads

After downloading a release binary, verify its checksum:

```bash
curl -LO https://github.com/avivsinai/shaon/releases/latest/download/SHA256SUMS.txt

# macOS
shasum -a 256 -c SHA256SUMS.txt --ignore-missing

# Linux
sha256sum -c SHA256SUMS.txt --ignore-missing
```

## More Docs

- [ARCHITECTURE.md](ARCHITECTURE.md): crate boundaries and runtime surfaces
- [PROTOCOL.md](PROTOCOL.md): Hilanet protocol notes
- [CONTRIBUTING.md](CONTRIBUTING.md): contributor workflow
- [CLAUDE.md](CLAUDE.md): maintainer instructions for coding agents

## License

[MIT](LICENSE)
