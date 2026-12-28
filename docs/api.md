# JSON API

The HTML pages under `/bot` have a machine-readable counterpart under
`/bot/api/v1`. The authoritative contract is the OpenAPI 3.1 document in
[`openapi.json`](openapi.json), also served live at
`GET /bot/api/v1/openapi.json` — use it to generate clients or validate
responses. This page is just a quick tour.

## Endpoints

| Endpoint | Returns | HTML equivalent |
|---|---|---|
| `GET /bot/api/v1/health` | `{"status": "ok"}` | `GET /bot/health` (plain text) |
| `GET /bot/api/v1/changes` | `{generated_at, total, limit, offset, changes: [Change]}` | — (list/filter view) |
| `GET /bot/api/v1/changes/{id}` | one `Change` | — (full detail) |
| `GET /bot/api/v1/review-status/{id}` | review state + next step owner for one change | `GET /bot/review-status/{id}` |
| `GET /bot/api/v1/report` | counts by time interval × next-step owner, with change numbers | `GET /bot/report`, `/bot/report/{projects}`, `/bot/user/{usernames}` |
| `GET /bot/api/v1/report-by-repo` | per-project counts by next-step owner | `GET /bot/report-by-repo` |
| `GET /bot/api/v1/openapi.json` | this API's OpenAPI schema | — |

`{id}` accepts a change number (`42341`), a Change-Id (`I…`), or a
Gerrit internal ID (`project~branch~I…`).

## Query parameters (`/changes`)

- `project`, `owner` — repeatable or comma-separated, e.g.
  `?project=openbmc/bmcweb,openbmc/pldm&owner=alice`
- `next_step_owner` — `author` | `community` | `maintainer`
- `review_state` — a `kind` value such as `community_review`,
  `pending_feedback`, `ready_to_submit` (see `ReviewStateKind` in the schema)
- `time_interval` — age bucket of the current review state:
  `under_24_hours`, `under_72_hours`, `under_2_weeks`, `under_8_weeks`,
  `over_8_weeks` (repeatable/comma-separated)
- `include_company_changes=false` — exclude company-specific changes;
  `company_only=true` — only company-specific changes. Every `Change`
  carries this classification as `is_company_change`
- `limit` (1–1000, default 100), `offset` (default 0) — `total` in the
  response counts all matches before pagination; results are sorted by
  `updated` descending (change number ascending on ties)

`/report` accepts `project`/`owner` plus the two company parameters;
`/report-by-repo` accepts `owner` plus the company parameters.

## Filters from the HTML pages

The JavaScript filters on the HTML report pages are arguments here:

- **🏢 company toggle** (`templates/base.html`): company-specific
  changes (rejected by `config/rejected_patterns.yaml`, or topic
  `autobump`) are hidden cards by default. In the API that is
  `include_company_changes=false` (community-only, exactly the visible
  HTML cards) or `company_only=true` (only company-specific).
  Company parameters default to *including* company changes, matching
  the HTML report tables, which count them even while their cards are
  hidden; on reports they filter the counts themselves.
- **Collapsible owner sections** (the twisties collapse the Author /
  Community / Maintainer card sections): `next_step_owner=…`.
- **Interval sections**: `time_interval=…` on `/changes` (reports
  always return all intervals).

The per-card × hide button and the light/dark theme toggle are
ephemeral, per-page presentation state with no server-side meaning, so
they intentionally have no API equivalent.

## Errors

All failures are JSON, never HTML:

```json
{"error": {"code": "not_found", "message": "change '99999' not found"}}
{"error": {"code": "invalid_parameter", "message": "invalid limit '0': expected an integer between 1 and 1000"}}
```

Unknown paths under `/bot/api/v1` also return the JSON `not_found` error.

## Caveats

- Only changes the bot currently tracks are visible: open, non-WIP,
  non-RFC Gerrit changes from its last sync. Merged/abandoned/WIP or
  untracked changes return `404` / are absent from lists and reports.
- Timestamps are RFC 3339 UTC strings. Report time intervals are
  measured from `review_state_updated` (when the change entered its
  current review state), matching the HTML reports.
- No authentication. Versioning is by URL prefix (`v1`); breaking
  changes would ship as `v2` alongside `v1`.
