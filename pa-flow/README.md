# PA Timesheet Digest Flow

Power Automate (cloud flow) definition for the daily timesheet digest.
Deployed and running in the owner's M365 tenant since 2026-11; this folder
versions the definition so releases carry it (see issue #113).

## What it does

- **Trigger**: `Recurrence`, daily **17:30 Asia/Hong_Kong**.
- **Day window**: today 00:00–24:00 HKT (converted to UTC for the Graph-style queries).
- **Sources**:
  - Outlook calendar via `GetCalendarViewV3` (the day's events, with durations).
  - Outlook inbox + `Sent Items` via `GetEmailsV3` (`Filter_emails_today` keeps today's).
  - SharePoint list **`Projects`** via `GetItems` (`$top=100`) — the keyword table
    each calendar event / email is matched against (per-project keywords).
- **Matching**: for each project row, its keywords are tested against each event
  title/body and email subject; matched events contribute **minutes** and titles,
  matched emails contribute **counts and subjects**. Events/emails matching no
  project are collected as **unclassified** so nothing silently disappears.
- **Outputs** (only when at least one project has data, `Condition_has_rows`):
  - `Create_file`: `timesheet-<yyyy-MM-dd-HHmmss>.csv` in the owner's
    **OneDrive for Business** (CSV table of per-project minutes/titles/emails).
  - `Send_digest_email` (`SendEmailV3`): digest sent **to the owner themselves**
    (`Get_my_profile` mail), bullets per project.

## Files

| file | purpose |
|---|---|
| `timesheet-digest-flow.json` | The flow definition (Logic Apps/Power Automate export schema). Connection references are by name only (`shared_office365`, `shared_sharepointonline`, `shared_onedriveforbusiness`); the SharePoint `dataset` is the placeholder `https://YOURTENANT.sharepoint.com/sites/YOURSITE` — **substitute the real site when importing**. The tenant's live copy holds the real values. |
| `validate2.ps1` | Static integrity check: JSON parses; every `body()/outputs()/items()/variables()` reference resolves to a declared node/variable. Run after any hand edit. |

## Re-import / update in the tenant

1. Edit `timesheet-digest-flow.json` (keep names unique — `validate2.ps1` relies on it).
2. `powershell -ExecutionPolicy Bypass -File pa-flow/validate2.ps1` → must print
   `JSON valid` and `none` for every bad-ref line.
3. Power Automate portal → **My flows → Import** (or edit the existing flow's
   definition via the portal's code view), then:
   - re-link the three connections (Office 365 Outlook, SharePoint, OneDrive for Business);
   - set the real SharePoint **site address** where the definition has the placeholder;
   - leave the recurrence at 17:30 `Asia/Hong_Kong`.
4. Save, then **run once manually** and check the run history.

## Verify a run

- Portal: flow → **Run history** — last scheduled (17:30) run `Succeeded`.
- Mailbox: today's `Timesheet con…` digest email received after 17:30.
- OneDrive: `timesheet-*.csv` for today exists.
