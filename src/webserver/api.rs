//! JSON API (`/bot/api/v1`) — machine-readable counterpart to the HTML
//! pages in `serve.rs`.
//!
//! The contract for every endpoint here is documented in
//! `docs/openapi.json` (OpenAPI 3.1), which is also served verbatim at
//! `GET /bot/api/v1/openapi.json`. DTOs in this module are written to
//! match that schema exactly; keep the two in sync.

use crate::changes::container::Change as TrackedChange;
use crate::changes::filter::should_include_change;
use crate::changes::report::TimeInterval;
use crate::changes::status::{NextStepOwner, ReviewState};
use crate::context::ServiceContext;
use crate::gerrit::data::{AccountInfo, ApprovalInfo, ChangeStatus};
use axum::{
    Extension, Router,
    extract::{Path, Query},
    http::{StatusCode, Uri},
    response::{IntoResponse, Json, Response},
    routing::get,
};
use chrono::Utc;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};

const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 1000;
const OPENAPI_SPEC: &str = include_str!("../../docs/openapi.json");

pub fn router() -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/changes", get(list_changes))
        .route("/changes/{id}", get(get_change))
        .route("/review-status/{id}", get(review_status))
        .route("/report", get(report))
        .route("/report-by-repo", get(report_by_repo))
        .route("/openapi.json", get(openapi))
        .fallback(not_found_fallback)
}

// ---------------------------------------------------------------------------
// DTOs (serialized shapes — see docs/openapi.json `components/schemas`)
// ---------------------------------------------------------------------------

#[derive(Serialize)]
pub struct HealthResponse {
    pub status: &'static str,
}

#[derive(Serialize)]
pub struct ErrorResponse {
    pub error: ErrorDetail,
}

#[derive(Serialize)]
pub struct ErrorDetail {
    pub code: String,
    pub message: String,
}

#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum ChangeStatusDto {
    New,
    Merged,
    Abandoned,
}

impl From<&ChangeStatus> for ChangeStatusDto {
    fn from(status: &ChangeStatus) -> Self {
        match status {
            ChangeStatus::New => ChangeStatusDto::New,
            ChangeStatus::Merged => ChangeStatusDto::Merged,
            ChangeStatus::Abandoned => ChangeStatusDto::Abandoned,
        }
    }
}

#[derive(Serialize, Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[serde(rename_all = "snake_case")]
pub enum ReviewStateKind {
    Unknown,
    MissingCi,
    FailingCi,
    MergeConflict,
    PendingFeedback,
    PendingCommentResolution,
    CommunityReview,
    MaintainerReview,
    ReadyToSubmit,
}

fn parse_review_state_kind(value: &str) -> Option<ReviewStateKind> {
    Some(match value {
        "unknown" => ReviewStateKind::Unknown,
        "missing_ci" => ReviewStateKind::MissingCi,
        "failing_ci" => ReviewStateKind::FailingCi,
        "merge_conflict" => ReviewStateKind::MergeConflict,
        "pending_feedback" => ReviewStateKind::PendingFeedback,
        "pending_comment_resolution" => {
            ReviewStateKind::PendingCommentResolution
        }
        "community_review" => ReviewStateKind::CommunityReview,
        "maintainer_review" => ReviewStateKind::MaintainerReview,
        "ready_to_submit" => ReviewStateKind::ReadyToSubmit,
        _ => return None,
    })
}

fn review_state_kind(state: &ReviewState) -> ReviewStateKind {
    match state {
        ReviewState::Unknown => ReviewStateKind::Unknown,
        ReviewState::MissingCI => ReviewStateKind::MissingCi,
        ReviewState::FailingCI => ReviewStateKind::FailingCi,
        ReviewState::MergeConflict => ReviewStateKind::MergeConflict,
        ReviewState::PendingFeedback(_) => ReviewStateKind::PendingFeedback,
        ReviewState::PendingCommentResolution(_) => {
            ReviewStateKind::PendingCommentResolution
        }
        ReviewState::CommunityReview => ReviewStateKind::CommunityReview,
        ReviewState::MaintainerReview => ReviewStateKind::MaintainerReview,
        ReviewState::ReadyToSubmit => ReviewStateKind::ReadyToSubmit,
    }
}

#[derive(Serialize, Clone, PartialEq, Debug)]
pub struct ReviewStateDto {
    pub kind: ReviewStateKind,
    /// Human-readable label, identical to the text shown on the
    /// HTML pages and in the Discord bot.
    pub label: String,
    /// Set only when `kind` is `pending_feedback`.
    pub pending_feedback_from: Option<String>,
    /// Set only when `kind` is `pending_comment_resolution`.
    pub pending_comment_count: Option<u64>,
}

impl From<&ReviewState> for ReviewStateDto {
    fn from(state: &ReviewState) -> Self {
        let (pending_feedback_from, pending_comment_count) = match state {
            ReviewState::PendingFeedback(user) => (Some(user.clone()), None),
            ReviewState::PendingCommentResolution(count) => {
                (None, Some(*count))
            }
            _ => (None, None),
        };
        ReviewStateDto {
            kind: review_state_kind(state),
            label: format!("{state:?}"),
            pending_feedback_from,
            pending_comment_count,
        }
    }
}

#[derive(Serialize, Clone, PartialEq, Debug)]
pub struct AccountDto {
    pub username: String,
}

impl From<&AccountInfo> for AccountDto {
    fn from(account: &AccountInfo) -> Self {
        AccountDto {
            username: account.username.clone(),
        }
    }
}

#[derive(Serialize, Clone, PartialEq, Debug)]
pub struct ApprovalDto {
    pub username: String,
    pub value: i64,
}

impl From<&ApprovalInfo> for ApprovalDto {
    fn from(approval: &ApprovalInfo) -> Self {
        ApprovalDto {
            username: approval.username.clone(),
            value: approval.value,
        }
    }
}

#[derive(Serialize, Clone, PartialEq, Debug)]
pub struct SubmitRecordDto {
    pub rule_name: String,
    pub status: String,
}

fn submit_record_status(
    status: &crate::gerrit::data::SubmitRecordStatus,
) -> &'static str {
    match status {
        crate::gerrit::data::SubmitRecordStatus::Ok => "ok",
        crate::gerrit::data::SubmitRecordStatus::NotReady => "not_ready",
        crate::gerrit::data::SubmitRecordStatus::Closed => "closed",
        crate::gerrit::data::SubmitRecordStatus::Forced => "forced",
        crate::gerrit::data::SubmitRecordStatus::RuleError => "rule_error",
    }
}

pub fn gerrit_url(project: &str, number: u64) -> String {
    format!("https://gerrit.openbmc.org/c/{project}/+/{number}")
}

#[derive(Serialize, Clone, PartialEq, Debug)]
pub struct ChangeDto {
    /// Gerrit internal ID (`project~branch~change_id`).
    pub id: String,
    pub number: u64,
    pub change_id: String,
    pub project: String,
    pub branch: String,
    pub topic: String,
    pub subject: String,
    pub owner: AccountDto,
    pub status: ChangeStatusDto,
    pub work_in_progress: bool,
    pub mergeable: bool,
    pub insertions: i64,
    pub deletions: i64,
    pub unresolved_comment_count: u64,
    pub created: String,
    pub updated: String,
    pub gerrit_url: String,
    pub review_state: ReviewStateDto,
    pub review_state_updated: String,
    pub next_step_owner: &'static str,
    /// Whether this is a company-specific change per the
    /// rejected-patterns config (see `changes::filter`): the HTML
    /// report pages tag these `company-change` and hide them behind
    /// the 🏢 toggle by default.
    pub is_company_change: bool,
    pub labels: BTreeMap<String, Vec<ApprovalDto>>,
    pub submit_records: Vec<SubmitRecordDto>,
}

impl From<&TrackedChange> for ChangeDto {
    fn from(tracked: &TrackedChange) -> Self {
        let change = &tracked.change;
        ChangeDto {
            id: change.id.clone(),
            number: change.id_number,
            change_id: change.change_id.clone(),
            project: change.project.clone(),
            branch: change.branch.clone(),
            topic: change.topic.clone(),
            subject: change.subject.clone(),
            owner: AccountDto::from(&change.owner),
            status: ChangeStatusDto::from(&change.status),
            work_in_progress: change.work_in_progress,
            mergeable: change.mergeable,
            insertions: change.insertions,
            deletions: change.deletions,
            unresolved_comment_count: change.unresolved_comment_count,
            created: change.created.to_rfc3339(),
            updated: change.updated.to_rfc3339(),
            gerrit_url: gerrit_url(&change.project, change.id_number),
            review_state: ReviewStateDto::from(&tracked.review_state),
            review_state_updated: tracked.review_state_updated.to_rfc3339(),
            next_step_owner: NextStepOwner::from(tracked.review_state.clone())
                .as_str(),
            is_company_change: !should_include_change(change),
            labels: change
                .labels
                .iter()
                .map(|(name, approvals)| {
                    (
                        name.clone(),
                        approvals.iter().map(ApprovalDto::from).collect(),
                    )
                })
                .collect(),
            submit_records: change
                .submit_records
                .iter()
                .map(|record| SubmitRecordDto {
                    rule_name: record.rule_name.clone(),
                    status: submit_record_status(&record.status).to_string(),
                })
                .collect(),
        }
    }
}

#[derive(Serialize)]
pub struct ChangeListResponse {
    pub generated_at: String,
    pub total: u64,
    pub limit: usize,
    pub offset: usize,
    pub changes: Vec<ChangeDto>,
}

#[derive(Serialize)]
pub struct ReviewStatusResponse {
    /// The identifier exactly as supplied in the request path.
    pub requested_id: String,
    pub number: u64,
    pub project: String,
    pub gerrit_url: String,
    pub review_state: ReviewStateDto,
    pub next_step_owner: &'static str,
    pub review_state_updated: String,
}

#[derive(Serialize, Default, Clone, Copy, PartialEq, Eq, Debug)]
pub struct OwnerCounts {
    pub author: u64,
    pub community: u64,
    pub maintainer: u64,
}

impl OwnerCounts {
    fn add(&mut self, owner: NextStepOwner) {
        match owner {
            NextStepOwner::Author => self.author += 1,
            NextStepOwner::Community => self.community += 1,
            NextStepOwner::Maintainer => self.maintainer += 1,
        }
    }
}

impl std::ops::AddAssign for OwnerCounts {
    fn add_assign(&mut self, rhs: Self) {
        self.author += rhs.author;
        self.community += rhs.community;
        self.maintainer += rhs.maintainer;
    }
}

#[derive(Serialize, Default, Clone, PartialEq, Eq, Debug)]
pub struct ChangeNumbersByOwner {
    pub author: Vec<u64>,
    pub community: Vec<u64>,
    pub maintainer: Vec<u64>,
}

impl ChangeNumbersByOwner {
    fn push(&mut self, owner: NextStepOwner, number: u64) {
        match owner {
            NextStepOwner::Author => self.author.push(number),
            NextStepOwner::Community => self.community.push(number),
            NextStepOwner::Maintainer => self.maintainer.push(number),
        }
    }

    /// Sort each list ascending and return the matching counts.
    fn sorted_counts(&mut self) -> OwnerCounts {
        self.author.sort_unstable();
        self.community.sort_unstable();
        self.maintainer.sort_unstable();
        OwnerCounts {
            author: self.author.len() as u64,
            community: self.community.len() as u64,
            maintainer: self.maintainer.len() as u64,
        }
    }
}

#[derive(Serialize)]
pub struct IntervalReport {
    pub interval: &'static str,
    pub counts: OwnerCounts,
    pub change_numbers: ChangeNumbersByOwner,
}

#[derive(Serialize, Clone, PartialEq, Eq, Debug)]
pub struct ReportFilters {
    pub projects: Vec<String>,
    pub owners: Vec<String>,
    pub include_company_changes: bool,
    pub company_only: bool,
}

impl Default for ReportFilters {
    fn default() -> Self {
        ReportFilters {
            projects: Vec::new(),
            owners: Vec::new(),
            // Match the HTML report tables, which count every tracked
            // change; the 🏢 toggle only hides company-change cards.
            include_company_changes: true,
            company_only: false,
        }
    }
}

#[derive(Serialize)]
pub struct OwnerTimeReportResponse {
    pub generated_at: String,
    pub filters: ReportFilters,
    pub intervals: Vec<IntervalReport>,
    pub totals: OwnerCounts,
}

#[derive(Serialize, Clone, PartialEq, Eq, Debug)]
pub struct RepoReportFilters {
    pub owners: Vec<String>,
    pub include_company_changes: bool,
    pub company_only: bool,
}

impl Default for RepoReportFilters {
    fn default() -> Self {
        RepoReportFilters {
            owners: Vec::new(),
            include_company_changes: true,
            company_only: false,
        }
    }
}

/// Company-change selection shared by all endpoints. Mirrors the 🏢
/// toggle on the HTML report pages: `include_company_changes=false`
/// excludes company-specific changes, `company_only=true` keeps only
/// them. Defaults match the HTML report tables (count everything).
fn parse_company_filter(query: &QueryParams) -> Result<(bool, bool), ApiError> {
    let include_company_changes =
        parse_bool(query, "include_company_changes", true)?;
    let company_only = parse_bool(query, "company_only", false)?;
    if company_only && !include_company_changes {
        return Err(ApiError::bad_request(
            "conflicting parameters: company_only=true requires \
             include_company_changes=true"
                .to_string(),
        ));
    }
    Ok((include_company_changes, company_only))
}

/// Whether `change` passes the company-change selection.
fn passes_company_filter(
    change: &crate::gerrit::data::ChangeInfo,
    include_company_changes: bool,
    company_only: bool,
) -> bool {
    if include_company_changes && !company_only {
        return true;
    }
    let is_company_change = !should_include_change(change);
    if company_only {
        is_company_change
    } else {
        !is_company_change
    }
}

fn parse_time_intervals(
    query: &QueryParams,
) -> Result<Vec<TimeInterval>, ApiError> {
    param_values(query, "time_interval")
        .iter()
        .map(|value| {
            TimeInterval::ALL
                .iter()
                .find(|interval| interval.as_str() == value)
                .copied()
                .ok_or_else(|| {
                    ApiError::bad_request(format!(
                        "invalid time_interval '{value}': expected one of \
                         under_24_hours, under_72_hours, under_2_weeks, \
                         under_8_weeks, over_8_weeks"
                    ))
                })
        })
        .collect()
}

#[derive(Serialize)]
pub struct RepoReport {
    pub project: String,
    pub counts: OwnerCounts,
}

#[derive(Serialize)]
pub struct RepoReportResponse {
    pub generated_at: String,
    pub filters: RepoReportFilters,
    pub repos: Vec<RepoReport>,
}

// ---------------------------------------------------------------------------
// Errors — every failure is JSON: {"error": {"code": ..., "message": ...}}
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl ApiError {
    fn bad_request(message: String) -> Self {
        ApiError {
            status: StatusCode::BAD_REQUEST,
            code: "invalid_parameter",
            message,
        }
    }

    fn not_found(message: String) -> Self {
        ApiError {
            status: StatusCode::NOT_FOUND,
            code: "not_found",
            message,
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(ErrorResponse {
                error: ErrorDetail {
                    code: self.code.to_string(),
                    message: self.message,
                },
            }),
        )
            .into_response()
    }
}

// ---------------------------------------------------------------------------
// Query parsing. Hand-rolled over HashMap<String, Vec<String>> so that
// validation failures become schema-conformant JSON 400s rather than
// axum's default text/plain rejections. All list parameters accept both
// repeated keys (?project=a&project=b) and comma-separated values
// (?project=a,b).
// ---------------------------------------------------------------------------

type QueryParams = HashMap<String, Vec<String>>;

/// Collect `(key, value)` query pairs into the multimap shape the
/// parsers expect. Extracting `Vec<(String, String)>` (rather than a
/// `HashMap<String, Vec<String>>`) is deliberate: the latter rejects
/// single-value keys like `?limit=0` during extraction.
fn collect_query(pairs: Vec<(String, String)>) -> QueryParams {
    let mut query = QueryParams::new();
    for (key, value) in pairs {
        query.entry(key).or_default().push(value);
    }
    query
}

fn param_values(query: &QueryParams, name: &str) -> Vec<String> {
    query
        .get(name)
        .map(|values| {
            values
                .iter()
                .flat_map(|value| value.split(','))
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn parse_bool(
    query: &QueryParams,
    name: &str,
    default: bool,
) -> Result<bool, ApiError> {
    match query.get(name).and_then(|values| values.first()) {
        None => Ok(default),
        Some(value) => match value.trim() {
            "true" => Ok(true),
            "false" => Ok(false),
            other => Err(ApiError::bad_request(format!(
                "invalid {name} '{other}': expected 'true' or 'false'"
            ))),
        },
    }
}

fn parse_pagination(query: &QueryParams) -> Result<(usize, usize), ApiError> {
    let limit = match query.get("limit").and_then(|v| v.first()) {
        None => DEFAULT_LIMIT,
        Some(raw) => raw.trim().parse::<usize>().map_err(|_| {
            ApiError::bad_request(format!(
                "invalid limit '{raw}': expected an integer between 1 and {MAX_LIMIT}"
            ))
        })?,
    };
    if limit == 0 || limit > MAX_LIMIT {
        return Err(ApiError::bad_request(format!(
            "invalid limit '{limit}': expected an integer between 1 and {MAX_LIMIT}"
        )));
    }
    let offset = match query.get("offset").and_then(|v| v.first()) {
        None => 0,
        Some(raw) => raw.trim().parse::<usize>().map_err(|_| {
            ApiError::bad_request(format!(
                "invalid offset '{raw}': expected a non-negative integer"
            ))
        })?,
    };
    Ok((limit, offset))
}

fn parse_next_step_owners(
    query: &QueryParams,
) -> Result<Vec<NextStepOwner>, ApiError> {
    param_values(query, "next_step_owner")
        .iter()
        .map(|value| {
            NextStepOwner::ALL
                .iter()
                .find(|owner| owner.as_str() == value)
                .copied()
                .ok_or_else(|| {
                    ApiError::bad_request(format!(
                        "invalid next_step_owner '{value}': expected one of \
                         author, community, maintainer"
                    ))
                })
        })
        .collect()
}

fn parse_review_states(
    query: &QueryParams,
) -> Result<Vec<ReviewStateKind>, ApiError> {
    param_values(query, "review_state")
        .iter()
        .map(|value| {
            parse_review_state_kind(value).ok_or_else(|| {
                ApiError::bad_request(format!(
                    "invalid review_state '{value}': expected one of \
                     unknown, missing_ci, failing_ci, merge_conflict, \
                     pending_feedback, pending_comment_resolution, \
                     community_review, maintainer_review, ready_to_submit"
                ))
            })
        })
        .collect()
}

#[derive(Debug, PartialEq)]
pub struct ChangeFilter {
    pub projects: Vec<String>,
    pub owners: Vec<String>,
    pub next_step_owners: Vec<NextStepOwner>,
    pub review_states: Vec<ReviewStateKind>,
    pub time_intervals: Vec<TimeInterval>,
    pub include_company_changes: bool,
    pub company_only: bool,
    pub limit: usize,
    pub offset: usize,
}

fn parse_change_filter(query: &QueryParams) -> Result<ChangeFilter, ApiError> {
    let (limit, offset) = parse_pagination(query)?;
    let (include_company_changes, company_only) = parse_company_filter(query)?;
    Ok(ChangeFilter {
        projects: param_values(query, "project"),
        owners: param_values(query, "owner"),
        next_step_owners: parse_next_step_owners(query)?,
        review_states: parse_review_states(query)?,
        time_intervals: parse_time_intervals(query)?,
        include_company_changes,
        company_only,
        limit,
        offset,
    })
}

// ---------------------------------------------------------------------------
// Core logic over a snapshot of the tracked changes. Pure functions on
// &[TrackedChange] so they can be unit-tested without a ServiceContext.
// ---------------------------------------------------------------------------

fn snapshot(context: &ServiceContext) -> Vec<TrackedChange> {
    context
        .lock()
        .unwrap()
        .changes
        .changes
        .values()
        .cloned()
        .collect()
}

/// Apply the project's / owner's / next-step-owner / review-state /
/// time-interval / company-change filters, sorted by `updated`
/// descending (ties broken by change number ascending so pagination
/// is stable).
fn filter_changes(
    changes: &[TrackedChange],
    filter: &ChangeFilter,
) -> Vec<TrackedChange> {
    let projects: HashSet<&str> =
        filter.projects.iter().map(String::as_str).collect();
    let owners: HashSet<&str> =
        filter.owners.iter().map(String::as_str).collect();
    let next_step_owners: HashSet<NextStepOwner> =
        filter.next_step_owners.iter().copied().collect();
    let review_states: HashSet<ReviewStateKind> =
        filter.review_states.iter().copied().collect();
    let time_intervals: HashSet<TimeInterval> =
        filter.time_intervals.iter().copied().collect();

    let mut filtered: Vec<TrackedChange> = changes
        .iter()
        .filter(|tracked| {
            let change = &tracked.change;
            (projects.is_empty() || projects.contains(change.project.as_str()))
                && (owners.is_empty()
                    || owners.contains(change.owner.username.as_str()))
                && (next_step_owners.is_empty()
                    || next_step_owners.contains(&NextStepOwner::from(
                        tracked.review_state.clone(),
                    )))
                && (review_states.is_empty()
                    || review_states
                        .contains(&review_state_kind(&tracked.review_state)))
                && (time_intervals.is_empty()
                    || time_intervals.contains(&TimeInterval::from_timestamp(
                        tracked.review_state_updated,
                    )))
                && passes_company_filter(
                    change,
                    filter.include_company_changes,
                    filter.company_only,
                )
        })
        .cloned()
        .collect();

    filtered.sort_by(|a, b| {
        b.change
            .updated
            .cmp(&a.change.updated)
            .then(a.change.id_number.cmp(&b.change.id_number))
    });
    filtered
}

fn build_owner_time_report(
    changes: &[TrackedChange],
    filters: &ReportFilters,
    generated_at: String,
) -> OwnerTimeReportResponse {
    let projects: HashSet<&str> =
        filters.projects.iter().map(String::as_str).collect();
    let owners: HashSet<&str> =
        filters.owners.iter().map(String::as_str).collect();

    let mut buckets: Vec<ChangeNumbersByOwner> = TimeInterval::ALL
        .iter()
        .map(|_| ChangeNumbersByOwner::default())
        .collect();
    let mut totals = OwnerCounts::default();

    for tracked in changes {
        let change = &tracked.change;
        if !projects.is_empty() && !projects.contains(change.project.as_str()) {
            continue;
        }
        if !owners.is_empty()
            && !owners.contains(change.owner.username.as_str())
        {
            continue;
        }
        if !passes_company_filter(
            change,
            filters.include_company_changes,
            filters.company_only,
        ) {
            continue;
        }
        let interval =
            TimeInterval::from_timestamp(tracked.review_state_updated);
        let index = TimeInterval::ALL
            .iter()
            .position(|candidate| *candidate == interval)
            .unwrap();
        let owner = NextStepOwner::from(tracked.review_state.clone());
        buckets[index].push(owner, change.id_number);
        totals.add(owner);
    }

    let intervals = TimeInterval::ALL
        .iter()
        .zip(buckets.iter_mut())
        .map(|(interval, numbers)| IntervalReport {
            interval: interval.as_str(),
            counts: numbers.sorted_counts(),
            change_numbers: std::mem::take(numbers),
        })
        .collect();

    OwnerTimeReportResponse {
        generated_at,
        filters: filters.clone(),
        intervals,
        totals,
    }
}

fn build_repo_report(
    changes: &[TrackedChange],
    filters: &RepoReportFilters,
    generated_at: String,
) -> RepoReportResponse {
    let owners: HashSet<&str> =
        filters.owners.iter().map(String::as_str).collect();

    // BTreeMap keeps repos sorted by project name.
    let mut by_repo: BTreeMap<String, OwnerCounts> = BTreeMap::new();
    for tracked in changes {
        let change = &tracked.change;
        if !owners.is_empty()
            && !owners.contains(change.owner.username.as_str())
        {
            continue;
        }
        if !passes_company_filter(
            change,
            filters.include_company_changes,
            filters.company_only,
        ) {
            continue;
        }
        let owner = NextStepOwner::from(tracked.review_state.clone());
        by_repo
            .entry(change.project.clone())
            .or_default()
            .add(owner);
    }

    RepoReportResponse {
        generated_at,
        filters: filters.clone(),
        repos: by_repo
            .into_iter()
            .map(|(project, counts)| RepoReport { project, counts })
            .collect(),
    }
}

/// Look up by change number, Change-Id (`I…`), or Gerrit internal ID.
fn find_change<'a>(
    changes: &'a [TrackedChange],
    id: &str,
) -> Option<&'a TrackedChange> {
    if let Ok(number) = id.parse::<u64>() {
        changes
            .iter()
            .find(|tracked| tracked.change.id_number == number)
    } else {
        changes.iter().find(|tracked| {
            tracked.change.change_id == id || tracked.change.id == id
        })
    }
}

fn generated_at() -> String {
    Utc::now().to_rfc3339()
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

async fn health() -> Json<HealthResponse> {
    Json(HealthResponse { status: "ok" })
}

async fn list_changes(
    Extension(context): Extension<ServiceContext>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Json<ChangeListResponse>, ApiError> {
    let query = collect_query(pairs);
    let filter = parse_change_filter(&query)?;
    let filtered = filter_changes(&snapshot(&context), &filter);
    let total = filtered.len() as u64;
    let changes = filtered
        .into_iter()
        .skip(filter.offset)
        .take(filter.limit)
        .map(|tracked| ChangeDto::from(&tracked))
        .collect();
    Ok(Json(ChangeListResponse {
        generated_at: generated_at(),
        total,
        limit: filter.limit,
        offset: filter.offset,
        changes,
    }))
}

async fn get_change(
    Path(id): Path<String>,
    Extension(context): Extension<ServiceContext>,
) -> Result<Json<ChangeDto>, ApiError> {
    let changes = snapshot(&context);
    find_change(&changes, &id)
        .map(|tracked| Json(ChangeDto::from(tracked)))
        .ok_or_else(|| ApiError::not_found(format!("change '{id}' not found")))
}

async fn review_status(
    Path(id): Path<String>,
    Extension(context): Extension<ServiceContext>,
) -> Result<Json<ReviewStatusResponse>, ApiError> {
    let changes = snapshot(&context);
    let tracked = find_change(&changes, &id).ok_or_else(|| {
        ApiError::not_found(format!("change '{id}' not found"))
    })?;
    Ok(Json(ReviewStatusResponse {
        requested_id: id,
        number: tracked.change.id_number,
        project: tracked.change.project.clone(),
        gerrit_url: gerrit_url(
            &tracked.change.project,
            tracked.change.id_number,
        ),
        review_state: ReviewStateDto::from(&tracked.review_state),
        next_step_owner: NextStepOwner::from(tracked.review_state.clone())
            .as_str(),
        review_state_updated: tracked.review_state_updated.to_rfc3339(),
    }))
}

async fn report(
    Extension(context): Extension<ServiceContext>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Json<OwnerTimeReportResponse>, ApiError> {
    let query = collect_query(pairs);
    let (include_company_changes, company_only) = parse_company_filter(&query)?;
    let filters = ReportFilters {
        projects: param_values(&query, "project"),
        owners: param_values(&query, "owner"),
        include_company_changes,
        company_only,
    };
    Ok(Json(build_owner_time_report(
        &snapshot(&context),
        &filters,
        generated_at(),
    )))
}

async fn report_by_repo(
    Extension(context): Extension<ServiceContext>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Json<RepoReportResponse>, ApiError> {
    let query = collect_query(pairs);
    let (include_company_changes, company_only) = parse_company_filter(&query)?;
    let filters = RepoReportFilters {
        owners: param_values(&query, "owner"),
        include_company_changes,
        company_only,
    };
    Ok(Json(build_repo_report(
        &snapshot(&context),
        &filters,
        generated_at(),
    )))
}

async fn openapi() -> Response {
    Response::builder()
        .header("Content-Type", "application/json")
        .body(axum::body::Body::from(OPENAPI_SPEC))
        .unwrap()
}

async fn not_found_fallback(uri: Uri) -> ApiError {
    ApiError::not_found(format!("no such API endpoint: {}", uri.path()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::ServiceContextData;
    use crate::gerrit::data::{ChangeInfo, ChangeStatus};
    use axum::body::Body;
    use axum::http::Request;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    fn tracked_change(
        number: u64,
        project: &str,
        owner: &str,
        review_state: ReviewState,
        updated_hours_ago: i64,
    ) -> TrackedChange {
        let updated = Utc::now()
            - chrono::TimeDelta::try_hours(updated_hours_ago).unwrap();
        let unresolved = match &review_state {
            ReviewState::PendingCommentResolution(count) => *count,
            _ => 0,
        };
        TrackedChange {
            change: ChangeInfo {
                id: format!("{project}~main~I{number}"),
                id_number: number,
                change_id: format!("I{number:040}"),
                project: project.to_string(),
                branch: "main".to_string(),
                topic: String::new(),
                subject: format!("Change {number}"),
                owner: AccountInfo {
                    username: owner.to_string(),
                },
                created: updated - chrono::TimeDelta::try_days(1).unwrap(),
                updated,
                status: ChangeStatus::New,
                work_in_progress: false,
                mergeable: true,
                insertions: 10,
                deletions: 2,
                unresolved_comment_count: unresolved,
                labels: HashMap::new(),
                submit_records: Vec::new(),
                current_revision: "abc123".to_string(),
                revisions: HashMap::new(),
            },
            review_state,
            review_state_updated: updated,
        }
    }

    fn fixture_changes() -> Vec<TrackedChange> {
        vec![
            tracked_change(
                101,
                "openbmc/phosphor-dbus-interfaces",
                "alice",
                ReviewState::CommunityReview,
                12,
            ),
            tracked_change(
                102,
                "openbmc/phosphor-dbus-interfaces",
                "bob",
                ReviewState::MaintainerReview,
                100,
            ),
            tracked_change(
                103,
                "openbmc/bmcweb",
                "alice",
                ReviewState::PendingFeedback("carol".to_string()),
                48,
            ),
            tracked_change(
                104,
                "openbmc/bmcweb",
                "dave",
                ReviewState::PendingCommentResolution(3),
                2000,
            ),
        ]
    }

    fn test_context(changes: Vec<TrackedChange>) -> ServiceContext {
        let mut container = crate::changes::container::Container::new();
        for change in &changes {
            container
                .changes
                .insert(change.change.id_number, change.clone());
            container.changes_by_id.insert(
                change.change.change_id.clone(),
                change.change.id_number,
            );
        }
        ServiceContext(Arc::new(Mutex::new(ServiceContextData {
            gerrit: crate::gerrit::connection::test_connection(),
            changes: container,
        })))
    }

    fn app(changes: Vec<TrackedChange>) -> axum::Router {
        crate::webserver::serve::router(test_context(changes))
    }

    async fn get_json(
        app: axum::Router,
        uri: &str,
    ) -> (StatusCode, serde_json::Value) {
        let response = app
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            panic!(
                "expected JSON response (status {status}): {:?}: {error}",
                String::from_utf8_lossy(&bytes)
            )
        });
        (status, body)
    }

    #[test]
    fn parse_change_filter_accepts_repeated_and_comma_values() {
        let mut query: QueryParams = HashMap::new();
        query.insert(
            "project".to_string(),
            vec!["openbmc/bmcweb, openbmc/pldm".to_string()],
        );
        query.insert("owner".to_string(), vec!["alice".to_string()]);
        query.insert("next_step_owner".to_string(), vec!["author".to_string()]);
        query.insert(
            "time_interval".to_string(),
            vec!["under_24_hours".to_string()],
        );
        let filter = parse_change_filter(&query).unwrap();
        assert_eq!(filter.projects, ["openbmc/bmcweb", "openbmc/pldm"]);
        assert_eq!(filter.owners, ["alice"]);
        assert_eq!(filter.next_step_owners, [NextStepOwner::Author]);
        assert_eq!(filter.time_intervals, [TimeInterval::Under24Hours]);
        assert_eq!(filter.limit, DEFAULT_LIMIT);
        assert_eq!(filter.offset, 0);
        // Company changes are included by default, like the HTML
        // report tables (the 🏢 toggle only hides cards).
        assert!(filter.include_company_changes);
        assert!(!filter.company_only);
    }

    #[test]
    fn parse_change_filter_rejects_bad_values() {
        for (key, value) in [
            ("limit", "0"),
            ("limit", "99999"),
            ("limit", "abc"),
            ("offset", "-1"),
            ("next_step_owner", "nobody"),
            ("review_state", "nope"),
            ("time_interval", "recently"),
            ("include_company_changes", "yes"),
            ("company_only", "yes"),
        ] {
            let mut query: QueryParams = HashMap::new();
            query.insert(key.to_string(), vec![value.to_string()]);
            assert!(
                parse_change_filter(&query).is_err(),
                "expected {key}={value} to be rejected"
            );
        }
    }

    #[test]
    fn owner_time_report_counts_match_change_numbers() {
        let changes = fixture_changes();
        let report = build_owner_time_report(
            &changes,
            &ReportFilters::default(),
            "2026-01-01T00:00:00+00:00".to_string(),
        );
        // 101 community <24h, 103 author <72h, 102 maintainer <2w,
        // 104 author >8w (2000h ago).
        assert_eq!(report.intervals.len(), 5);
        assert_eq!(report.intervals[0].interval, "under_24_hours");
        assert_eq!(report.intervals[0].counts.community, 1);
        assert_eq!(report.intervals[0].change_numbers.community, [101]);
        assert_eq!(report.intervals[1].counts.author, 1);
        assert_eq!(report.intervals[2].counts.maintainer, 1);
        assert_eq!(report.intervals[4].counts.author, 1);
        assert_eq!(
            report.totals,
            OwnerCounts {
                author: 2,
                community: 1,
                maintainer: 1,
            }
        );
        for interval in &report.intervals {
            assert_eq!(
                interval.counts.author as usize,
                interval.change_numbers.author.len()
            );
            assert_eq!(
                interval.counts.community as usize,
                interval.change_numbers.community.len()
            );
            assert_eq!(
                interval.counts.maintainer as usize,
                interval.change_numbers.maintainer.len()
            );
        }
    }

    #[test]
    fn owner_time_report_filters_by_project_and_owner() {
        let changes = fixture_changes();
        let filters = ReportFilters {
            projects: vec!["openbmc/phosphor-dbus-interfaces".to_string()],
            owners: vec!["alice".to_string()],
            include_company_changes: true,
            company_only: false,
        };
        let report = build_owner_time_report(
            &changes,
            &filters,
            "2026-01-01T00:00:00+00:00".to_string(),
        );
        assert_eq!(report.totals.community, 1);
        assert_eq!(report.totals.maintainer, 0);
        assert_eq!(report.totals.author, 0);
        assert_eq!(report.filters, filters);
    }

    #[test]
    fn repo_report_is_sorted_by_project() {
        let changes = fixture_changes();
        let report = build_repo_report(
            &changes,
            &RepoReportFilters::default(),
            "2026-01-01T00:00:00+00:00".to_string(),
        );
        assert_eq!(report.repos.len(), 2);
        assert_eq!(report.repos[0].project, "openbmc/bmcweb");
        assert_eq!(report.repos[0].counts.author, 2);
        assert_eq!(report.repos[1].project, "openbmc/phosphor-dbus-interfaces");
        assert_eq!(report.repos[1].counts.community, 1);
        assert_eq!(report.repos[1].counts.maintainer, 1);
    }

    #[test]
    fn change_filter_sorts_updated_desc_then_number() {
        let changes = fixture_changes();
        let filter = ChangeFilter {
            projects: Vec::new(),
            owners: vec!["alice".to_string()],
            next_step_owners: Vec::new(),
            review_states: Vec::new(),
            time_intervals: Vec::new(),
            include_company_changes: true,
            company_only: false,
            limit: DEFAULT_LIMIT,
            offset: 0,
        };
        let filtered = filter_changes(&changes, &filter);
        let numbers: Vec<u64> =
            filtered.iter().map(|c| c.change.id_number).collect();
        // 101 (12h ago) is more recent than 103 (48h ago).
        assert_eq!(numbers, [101, 103]);
    }

    /// A company-specific change: `openbmc/google-*` matches the
    /// rejected-project regex, so the HTML pages tag it
    /// `company-change` and hide it behind the 🏢 toggle.
    fn company_change() -> TrackedChange {
        tracked_change(
            105,
            "openbmc/google-internal",
            "erin",
            ReviewState::CommunityReview,
            6,
        )
    }

    fn numbers(changes: &[TrackedChange]) -> Vec<u64> {
        changes.iter().map(|c| c.change.id_number).collect()
    }

    fn filter_from(pairs: &[(&str, &str)]) -> ChangeFilter {
        let mut query: QueryParams = HashMap::new();
        for (key, value) in pairs {
            query
                .entry(key.to_string())
                .or_default()
                .push(value.to_string());
        }
        parse_change_filter(&query).unwrap()
    }

    #[test]
    fn change_filter_company_changes() {
        let mut changes = fixture_changes();
        changes.push(company_change());

        // Default includes company changes (like the HTML tables).
        let filter = filter_from(&[]);
        assert_eq!(filter_changes(&changes, &filter).len(), 5);

        // include_company_changes=false is the 🏢-toggle-off view:
        // exactly the visible cards on the HTML report pages.
        let filter = filter_from(&[("include_company_changes", "false")]);
        assert!(!numbers(&filter_changes(&changes, &filter)).contains(&105));

        // company_only keeps only company-specific changes.
        let filter = filter_from(&[("company_only", "true")]);
        assert_eq!(numbers(&filter_changes(&changes, &filter)), [105]);

        // The contradictory combination is a 400.
        let mut query: QueryParams = HashMap::new();
        query.insert(
            "include_company_changes".to_string(),
            vec!["false".to_string()],
        );
        query.insert("company_only".to_string(), vec!["true".to_string()]);
        assert!(parse_change_filter(&query).is_err());
    }

    #[test]
    fn change_filter_time_interval() {
        let mut changes = fixture_changes();
        changes.push(company_change());
        let filter = filter_from(&[("time_interval", "under_24_hours")]);
        // 105 (6h ago) then 101 (12h ago); sorted by updated desc.
        assert_eq!(numbers(&filter_changes(&changes, &filter)), [105, 101]);
    }

    #[test]
    fn reports_honor_company_filter() {
        let mut changes = fixture_changes();
        changes.push(company_change());

        let only_company = ReportFilters {
            company_only: true,
            ..ReportFilters::default()
        };
        let report = build_owner_time_report(
            &changes,
            &only_company,
            "2026-01-01T00:00:00+00:00".to_string(),
        );
        assert_eq!(report.totals.community, 1);
        assert_eq!(report.totals.author, 0);
        assert_eq!(report.totals.maintainer, 0);

        let no_company = ReportFilters {
            include_company_changes: false,
            ..ReportFilters::default()
        };
        let report = build_owner_time_report(
            &changes,
            &no_company,
            "2026-01-01T00:00:00+00:00".to_string(),
        );
        assert_eq!(
            report.totals,
            OwnerCounts {
                author: 2,
                community: 1,
                maintainer: 1,
            }
        );

        let repo_report = build_repo_report(
            &changes,
            &RepoReportFilters {
                company_only: true,
                ..RepoReportFilters::default()
            },
            "2026-01-01T00:00:00+00:00".to_string(),
        );
        assert_eq!(repo_report.repos.len(), 1);
        assert_eq!(repo_report.repos[0].project, "openbmc/google-internal");
    }

    #[test]
    fn company_change_dto_is_flagged() {
        let dto = ChangeDto::from(&company_change());
        let value = serde_json::to_value(&dto).unwrap();
        assert_eq!(value["is_company_change"], true);
    }

    #[test]
    fn change_dto_serializes_review_state_detail() {
        let tracked = tracked_change(
            103,
            "openbmc/bmcweb",
            "alice",
            ReviewState::PendingFeedback("carol".to_string()),
            48,
        );
        let dto = ChangeDto::from(&tracked);
        let value = serde_json::to_value(&dto).unwrap();
        assert_eq!(value["number"], 103);
        assert_eq!(value["status"], "new");
        assert_eq!(value["next_step_owner"], "author");
        assert_eq!(value["is_company_change"], false);
        assert_eq!(
            value["gerrit_url"],
            "https://gerrit.openbmc.org/c/openbmc/bmcweb/+/103"
        );
        assert_eq!(value["review_state"]["kind"], "pending_feedback");
        assert_eq!(value["review_state"]["pending_feedback_from"], "carol");
        assert_eq!(
            value["review_state"]["pending_comment_count"],
            serde_json::Value::Null
        );
        assert!(
            value["review_state"]["label"]
                .as_str()
                .unwrap()
                .contains("carol")
        );
        // Timestamps are RFC 3339 strings.
        assert!(value["updated"].as_str().unwrap().ends_with("+00:00"));
    }

    #[tokio::test]
    async fn http_health_and_openapi() {
        let (status, body) = get_json(app(vec![]), "/bot/api/v1/health").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "ok");

        let (status, spec) =
            get_json(app(vec![]), "/bot/api/v1/openapi.json").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(spec["openapi"], "3.1.0");
        for path in [
            "/bot/api/v1/health",
            "/bot/api/v1/changes",
            "/bot/api/v1/changes/{id}",
            "/bot/api/v1/review-status/{id}",
            "/bot/api/v1/report",
            "/bot/api/v1/report-by-repo",
        ] {
            assert!(spec["paths"].get(path).is_some(), "missing {path}");
        }
        for schema in ["Change", "ChangeListResponse", "ErrorResponse"] {
            assert!(
                spec["components"]["schemas"].get(schema).is_some(),
                "missing schema {schema}"
            );
        }
    }

    #[tokio::test]
    async fn http_list_get_and_review_status() {
        let (status, body) = get_json(
            app(fixture_changes()),
            "/bot/api/v1/changes?owner=alice&limit=1",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["total"], 2);
        assert_eq!(body["limit"], 1);
        assert_eq!(body["changes"].as_array().unwrap().len(), 1);
        assert_eq!(body["changes"][0]["number"], 101);

        let (status, body) =
            get_json(app(fixture_changes()), "/bot/api/v1/changes/102").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["owner"]["username"], "bob");
        assert_eq!(body["review_state"]["kind"], "maintainer_review");
        assert_eq!(body["next_step_owner"], "maintainer");

        let (status, body) =
            get_json(app(fixture_changes()), "/bot/api/v1/review-status/104")
                .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["requested_id"], "104");
        assert_eq!(body["review_state"]["kind"], "pending_comment_resolution");
        assert_eq!(body["review_state"]["pending_comment_count"], 3);
    }

    #[tokio::test]
    async fn http_errors_are_json() {
        let (status, body) =
            get_json(app(vec![]), "/bot/api/v1/changes/999").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"]["code"], "not_found");
        assert!(body["error"]["message"].as_str().unwrap().contains("999"));

        let (status, body) =
            get_json(app(vec![]), "/bot/api/v1/changes?limit=0").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "invalid_parameter");

        let (status, body) = get_json(app(vec![]), "/bot/api/v1/bogus").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"]["code"], "not_found");
    }

    #[tokio::test]
    async fn http_report_endpoints() {
        let (status, body) =
            get_json(app(fixture_changes()), "/bot/api/v1/report").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["totals"]["author"], 2);
        assert_eq!(body["intervals"][0]["interval"], "under_24_hours");

        let (status, body) = get_json(
            app(fixture_changes()),
            "/bot/api/v1/report-by-repo?owner=alice",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["repos"].as_array().unwrap().len(), 2);
        assert_eq!(body["filters"]["owners"][0], "alice");
    }

    #[tokio::test]
    async fn http_company_filters() {
        let mut changes = fixture_changes();
        changes.push(company_change());

        let (status, body) = get_json(
            app(changes.clone()),
            "/bot/api/v1/changes?company_only=true",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["total"], 1);
        assert_eq!(body["changes"][0]["number"], 105);
        assert_eq!(body["changes"][0]["is_company_change"], true);

        let (status, body) = get_json(
            app(changes.clone()),
            "/bot/api/v1/changes?include_company_changes=false&\
             time_interval=under_24_hours",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["total"], 1);
        assert_eq!(body["changes"][0]["number"], 101);

        // Contradictory company parameters are a JSON 400.
        let (status, body) = get_json(
            app(changes),
            "/bot/api/v1/report?company_only=true&\
             include_company_changes=false",
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "invalid_parameter");
    }

    #[tokio::test]
    async fn html_routes_still_served() {
        let response = app(vec![])
            .oneshot(
                Request::builder()
                    .uri("/bot/report")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
}
