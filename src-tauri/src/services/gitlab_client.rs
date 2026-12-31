//! GitLab API client.
//!
//! Provides HTTP client for GitLab API v4 with authentication and pagination.

use crate::error::AppError;
use reqwest::{header, Client, Response, StatusCode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// GitLab API client configuration.
#[derive(Debug, Clone)]
pub struct GitLabClientConfig {
    /// Base URL of the GitLab instance (e.g., `https://gitlab.com`).
    pub base_url: String,

    /// Personal access token for authentication.
    pub token: String,

    /// Request timeout in seconds.
    pub timeout_secs: u64,
}

impl Default for GitLabClientConfig {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            token: String::new(),
            timeout_secs: 30,
        }
    }
}

/// GitLab API client.
#[derive(Debug, Clone)]
pub struct GitLabClient {
    client: Client,
    config: GitLabClientConfig,
    /// Shared API call counter for metrics instrumentation.
    api_call_count: Arc<AtomicU64>,
}

/// Pagination information from GitLab API response headers.
#[derive(Debug, Clone, Default)]
pub struct PaginationInfo {
    /// Current page number.
    pub page: u32,

    /// Number of items per page.
    pub per_page: u32,

    /// Total number of pages.
    pub total_pages: u32,

    /// Total number of items.
    pub total: u32,

    /// Next page number (if any).
    pub next_page: Option<u32>,

    /// Previous page number (if any).
    pub prev_page: Option<u32>,
}

/// Paginated response from GitLab API.
#[derive(Debug)]
pub struct PaginatedResponse<T> {
    /// The response data.
    pub data: Vec<T>,

    /// Pagination information.
    pub pagination: PaginationInfo,
}

/// Query parameters for listing merge requests.
#[derive(Debug, Clone, Default, Serialize)]
pub struct MergeRequestsQuery {
    /// Filter by state: `opened`, `merged`, `closed`, `all`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,

    /// Filter by scope: `created_by_me`, `assigned_to_me`, `all`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,

    /// Filter by author username.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_username: Option<String>,

    /// Filter by assignee username.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignee_username: Option<String>,

    /// Filter by reviewer username.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewer_username: Option<String>,

    /// Return MRs updated after this date (ISO 8601).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_after: Option<String>,

    /// Page number for pagination.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,

    /// Number of items per page (max 100).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub per_page: Option<u32>,

    /// Filter WIP/Draft MRs: `yes` or `no`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "wip")]
    pub draft: Option<String>,

    /// Exclude MRs by author username (negative filter).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "not[author_username]")]
    pub not_author_username: Option<String>,

    /// Exclude MRs approved by usernames (negative filter).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "not[approved_by_usernames][]")]
    pub not_approved_by_usernames: Option<String>,

    /// Filter by labels (comma-separated names, AND-semantics).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub labels: Option<String>,
}

impl MergeRequestsQuery {
    /// Query for the user-defined custom filter scope (issue #28): all open
    /// MRs visible on the instance, narrowed by the filter's optional params.
    pub fn from_custom_filter(filter: &crate::models::CustomMrFilter) -> Self {
        MergeRequestsQuery {
            state: Some("opened".to_string()),
            scope: Some("all".to_string()),
            per_page: Some(100),
            draft: filter.draft.clone(),
            author_username: filter.author_username.clone(),
            not_author_username: filter.not_author_username.clone(),
            labels: filter.labels.clone(),
            ..Default::default()
        }
    }
}

/// Nested head_pipeline object from GitLab MR API.
#[derive(Debug, Clone, Deserialize)]
pub struct GitLabHeadPipeline {
    pub status: String,
}

/// GitLab merge request from API.
#[derive(Debug, Clone, Deserialize)]
pub struct GitLabMergeRequest {
    pub id: i64,
    pub iid: i64,
    pub project_id: i64,
    pub title: String,
    pub description: Option<String>,
    pub state: String,
    pub web_url: String,
    pub source_branch: String,
    pub target_branch: String,
    pub created_at: String,
    pub updated_at: String,
    pub merged_at: Option<String>,
    pub author: GitLabUser,
    pub labels: Vec<String>,
    pub reviewers: Option<Vec<GitLabUser>>,
    pub assignees: Option<Vec<GitLabUser>>,
    pub detailed_merge_status: Option<String>,
    pub head_pipeline: Option<GitLabHeadPipeline>,
    /// Only returned by the single-MR endpoint, which `get_merge_request`
    /// asks for it.
    #[serde(default)]
    pub rebase_in_progress: Option<bool>,
}

/// GitLab user from API.
#[derive(Debug, Clone, Deserialize)]
pub struct GitLabUser {
    pub id: i64,
    pub username: String,
    pub name: String,
    pub avatar_url: Option<String>,
}

/// GitLab diff from API (version endpoint).
///
/// Empty MRs (state "empty", no commits) return `null` for the base/start SHAs,
/// so those fields tolerate null by deserializing to an empty string.
#[derive(Debug, Clone, Deserialize)]
pub struct GitLabDiffVersion {
    pub id: i64,
    #[serde(default, deserialize_with = "null_to_empty_string")]
    pub head_commit_sha: String,
    #[serde(default, deserialize_with = "null_to_empty_string")]
    pub base_commit_sha: String,
    #[serde(default, deserialize_with = "null_to_empty_string")]
    pub start_commit_sha: String,
    #[serde(default)]
    pub diffs: Vec<GitLabFileDiff>,
}

/// Deserialize a possibly-null JSON string into an owned `String`, mapping
/// `null` (or a missing key) to an empty string.
fn null_to_empty_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

/// GitLab file diff from API.
#[derive(Debug, Clone, Deserialize)]
pub struct GitLabFileDiff {
    pub old_path: String,
    pub new_path: String,
    pub new_file: bool,
    pub renamed_file: bool,
    pub deleted_file: bool,
    pub diff: String,
}

/// Response shape of `GET /projects/:id/merge_requests/:iid/changes`.
///
/// Unlike the `/versions/:id` endpoint (flat `*_commit_sha` fields plus a
/// `diffs` array), `/changes` nests the commit SHAs under `diff_refs` and
/// names the file array `changes`. It returns the MR's *latest* diff (the
/// current head), which is exactly what `get_merge_request_diff` wants, in a
/// single request. Extra fields on each change entry (a_mode, collapsed, …)
/// are ignored. This endpoint is marked deprecated in newer GitLab docs but
/// is still served by current releases; `get_merge_request_diff` falls back to
/// the two-call `/versions` path if an instance no longer supports it.
#[derive(Debug, Deserialize)]
struct GitLabChangesResponse {
    #[serde(default)]
    diff_refs: Option<GitLabDiffRefs>,
    #[serde(default)]
    changes: Vec<GitLabFileDiff>,
}

/// Commit SHAs of a diff, as returned nested under `diff_refs` by `/changes`.
///
/// Empty MRs report `null` here, so each field tolerates null via
/// `null_to_empty_string`, matching `GitLabDiffVersion`'s behavior.
#[derive(Debug, Default, Deserialize)]
struct GitLabDiffRefs {
    #[serde(default, deserialize_with = "null_to_empty_string")]
    base_sha: String,
    #[serde(default, deserialize_with = "null_to_empty_string")]
    head_sha: String,
    #[serde(default, deserialize_with = "null_to_empty_string")]
    start_sha: String,
}

impl GitLabChangesResponse {
    /// Map the `/changes` response into the shared `GitLabDiffVersion` shape.
    ///
    /// `id` is set to 0: `/changes` does not expose a diff-version id, and no
    /// caller of `get_merge_request_diff` reads that field (it exists only to
    /// mirror the `/versions/:id` payload).
    fn into_diff_version(self) -> GitLabDiffVersion {
        let refs = self.diff_refs.unwrap_or_default();
        GitLabDiffVersion {
            id: 0,
            head_commit_sha: refs.head_sha,
            base_commit_sha: refs.base_sha,
            start_commit_sha: refs.start_sha,
            diffs: self.changes,
        }
    }
}

/// GitLab note/comment from API.
#[derive(Debug, Clone, Deserialize)]
pub struct GitLabNote {
    pub id: i64,
    pub body: String,
    pub author: GitLabUser,
    pub created_at: String,
    pub updated_at: String,
    pub system: bool,
    pub resolvable: bool,
    pub resolved: Option<bool>,
}

/// GitLab discussion from API.
#[derive(Debug, Clone, Deserialize)]
pub struct GitLabDiscussion {
    pub id: String,
    pub notes: Vec<GitLabDiscussionNote>,
}

/// GitLab discussion note from API.
#[derive(Debug, Clone, Deserialize)]
pub struct GitLabDiscussionNote {
    pub id: i64,
    pub body: String,
    pub author: GitLabUser,
    pub created_at: String,
    pub updated_at: String,
    pub system: bool,
    pub resolvable: bool,
    pub resolved: Option<bool>,
    pub position: Option<GitLabNotePosition>,
}

/// Response from the MR approvals endpoint.
#[derive(Debug, Clone, Deserialize)]
pub struct MergeRequestApprovals {
    pub approved: bool,
    pub approvals_required: i64,
    pub approvals_left: i64,
    pub approved_by: Vec<ApprovedBy>,
    /// Whether the token's user approved (REST only).
    #[serde(default)]
    pub user_has_approved: Option<bool>,
}

/// User who approved an MR.
#[derive(Debug, Clone, Deserialize)]
pub struct ApprovedBy {
    pub user: GitLabUser,
}

/// Per-MR approval + pipeline state fetched in bulk via GraphQL.
///
/// Replaces the per-MR REST calls to `/approvals` and the MR detail endpoint
/// during sync. One GraphQL query covers every MR of an instance.
#[derive(Debug, Clone)]
pub struct BatchedMrState {
    pub approvals: MergeRequestApprovals,
    /// Head pipeline status in REST casing (e.g. "success", "running").
    pub head_pipeline_status: Option<String>,
}

/// Position information for inline comments.
#[derive(Debug, Clone, Deserialize)]
pub struct GitLabNotePosition {
    pub old_path: Option<String>,
    pub new_path: Option<String>,
    pub old_line: Option<i64>,
    pub new_line: Option<i64>,
    pub position_type: String,
}

/// GitLab project from API.
#[derive(Debug, Clone, Deserialize)]
pub struct GitLabProject {
    pub id: i64,
    pub name: String,
    pub name_with_namespace: String,
    pub path_with_namespace: String,
    pub web_url: String,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
}

/// GitLab pipeline from API (GET /projects/:id/pipelines).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitLabPipeline {
    pub id: i64,
    pub project_id: i64,
    pub status: String,
    #[serde(rename = "ref")]
    pub ref_name: String,
    pub sha: String,
    pub web_url: String,
    pub created_at: String,
    pub updated_at: Option<String>,
    pub duration: Option<i64>,
}

/// GitLab pipeline job from API (GET /projects/:id/pipelines/:pipeline_id/jobs).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitLabJob {
    pub id: i64,
    pub name: String,
    pub stage: String,
    pub status: String,
    #[serde(rename = "ref")]
    pub ref_name: Option<String>,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub duration: Option<f64>,
    pub queued_duration: Option<f64>,
    pub web_url: String,
    pub allow_failure: bool,
    pub pipeline: Option<GitLabJobPipeline>,
    pub runner: Option<GitLabJobRunner>,
    /// Pipeline triggered by this job. Only present on bridge (trigger) jobs
    /// from the bridges endpoint; null there when downstream creation failed.
    #[serde(default)]
    pub downstream_pipeline: Option<GitLabDownstreamPipeline>,
    /// Set by core::pipelines when the job came from the bridges endpoint;
    /// never present in API responses.
    #[serde(default)]
    pub is_bridge: bool,
    /// True when the job is `when: manual`. Not provided by the REST jobs API;
    /// populated best-effort from GraphQL in `core::pipelines::pipeline_jobs`.
    /// Defaults to false so REST-only deserialization is unaffected.
    #[serde(default)]
    pub manual: bool,
}

/// Nested pipeline ref inside a job response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitLabJobPipeline {
    pub id: i64,
    pub status: String,
}

/// Downstream (child or multi-project) pipeline triggered by a bridge job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitLabDownstreamPipeline {
    pub id: i64,
    /// Omitted by older GitLab versions.
    pub project_id: Option<i64>,
    pub status: String,
    #[serde(rename = "ref")]
    pub ref_name: Option<String>,
    pub web_url: String,
}

/// Runner info attached to a job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitLabJobRunner {
    pub id: i64,
    pub description: Option<String>,
}

/// GitLab issue from API.
#[derive(Debug, Clone, Deserialize)]
pub struct GitLabIssue {
    pub id: i64,
    pub iid: i64,
    pub project_id: i64,
    pub title: String,
    pub description: Option<String>,
    pub state: String,
    pub web_url: String,
    pub created_at: String,
    pub updated_at: String,
    pub closed_at: Option<String>,
    pub due_date: Option<String>,
    pub confidential: Option<bool>,
    pub user_notes_count: Option<i64>,
    pub author: GitLabUser,
    pub assignees: Option<Vec<GitLabUser>>,
    pub labels: Vec<String>,
}

/// Query parameters for listing issues.
#[derive(Debug, Clone, Default, Serialize)]
pub struct IssuesQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignee_username: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_username: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub search: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub per_page: Option<u32>,
}

/// Body for PUT /projects/:id/issues/:iid when editing assignees, state, or description.
#[derive(Debug, Clone, Default, Serialize)]
pub struct IssueUpdate {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignee_ids: Option<Vec<i64>>,

    /// `"close"` or `"reopen"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_event: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Personal access token info from GET /personal_access_tokens/self.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersonalAccessTokenInfo {
    /// Token expiration date (ISO 8601 date string), or None if no expiration.
    pub expires_at: Option<String>,

    /// Token display name.
    pub name: String,

    /// Token scopes (e.g., ["api", "read_user"]).
    pub scopes: Vec<String>,

    /// Whether the token is currently active.
    pub active: bool,
}

/// Resolve an error message from an HTTP response status and parsed body.
/// Extracted from `handle_response` for testability.
fn resolve_error_message(
    status: StatusCode,
    body_message: &Option<String>,
    status_code: u16,
    raw_body: &str,
) -> String {
    match (status, body_message) {
        (StatusCode::FORBIDDEN, Some(msg)) => msg.clone(),
        (StatusCode::FORBIDDEN, None) => "Access denied".to_string(),
        (StatusCode::NOT_FOUND, _) => "Resource not found".to_string(),
        (StatusCode::TOO_MANY_REQUESTS, _) => "Rate limit exceeded".to_string(),
        (_, Some(msg)) => msg.clone(),
        _ => format!("Request failed ({}): {}", status_code, raw_body),
    }
}

/// Maximum number of retries for 429 (rate limit) responses.
const MAX_429_RETRIES: u32 = 3;

/// User-Agent sent with every request to a GitLab instance, so server admins
/// can tell this app's traffic apart in GitLab's logs (e.g. production_json.log).
pub const USER_AGENT: &str = concat!("ultra-gitlab/", env!("CARGO_PKG_VERSION"));

impl GitLabClient {
    /// Create a new GitLab client.
    pub fn new(config: GitLabClientConfig) -> Result<Self, AppError> {
        let mut headers = header::HeaderMap::new();

        // Add the private token header for authentication
        let token_value = header::HeaderValue::from_str(&config.token)
            .map_err(|_| AppError::authentication("Invalid token format"))?;
        headers.insert("PRIVATE-TOKEN", token_value);

        // Build the HTTP client
        let client = Client::builder()
            .default_headers(headers)
            .user_agent(USER_AGENT)
            .timeout(std::time::Duration::from_secs(config.timeout_secs))
            .build()
            .map_err(|e| AppError::internal(format!("Failed to build HTTP client: {}", e)))?;

        Ok(Self {
            client,
            config,
            api_call_count: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Get the base URL for API requests.
    fn api_url(&self, path: &str) -> String {
        format!(
            "{}/api/v4{}",
            self.config.base_url.trim_end_matches('/'),
            path
        )
    }

    /// Send an HTTP request with automatic retry on 429 (rate limit) responses.
    ///
    /// Retries up to [`MAX_429_RETRIES`] times with exponential backoff (1s, 2s, 4s).
    /// Respects the `Retry-After` header from GitLab when present.
    async fn send_with_retry(
        &self,
        request_builder: reqwest::RequestBuilder,
    ) -> Result<Response, AppError> {
        let request = request_builder
            .build()
            .map_err(|e| AppError::internal(format!("Failed to build request: {}", e)))?;

        for attempt in 0..=MAX_429_RETRIES {
            let req = request.try_clone().ok_or_else(|| {
                AppError::internal("Request cannot be cloned for retry")
            })?;

            let response = self.client.execute(req).await?;

            self.api_call_count.fetch_add(1, Ordering::Relaxed);

            if response.status() == StatusCode::TOO_MANY_REQUESTS && attempt < MAX_429_RETRIES {
                let delay_secs = response
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(1u64 << attempt) // 1s, 2s, 4s
                    .min(60); // Clamp to 60s max

                log::warn!(
                    "Rate limited (429), retry {}/{} after {}s",
                    attempt + 1,
                    MAX_429_RETRIES,
                    delay_secs
                );
                tokio::time::sleep(std::time::Duration::from_secs(delay_secs)).await;
                continue;
            }

            return Ok(response);
        }

        Err(AppError::internal("Rate limit retries exhausted"))
    }

    /// Return the total number of API calls made by this client (and its clones).
    pub fn call_count(&self) -> u64 {
        self.api_call_count.load(Ordering::Relaxed)
    }

    /// Reset the API call counter to zero.
    pub fn reset_call_count(&self) {
        self.api_call_count.store(0, Ordering::Relaxed);
    }

    /// Parse pagination headers from response.
    fn parse_pagination(response: &Response) -> PaginationInfo {
        let headers = response.headers();

        let get_header = |name: &str| -> Option<u32> {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse().ok())
        };

        PaginationInfo {
            page: get_header("x-page").unwrap_or(1),
            per_page: get_header("x-per-page").unwrap_or(20),
            total_pages: get_header("x-total-pages").unwrap_or(1),
            total: get_header("x-total").unwrap_or(0),
            next_page: get_header("x-next-page"),
            prev_page: get_header("x-prev-page"),
        }
    }

    /// Handle API response errors.
    async fn handle_response<T: DeserializeOwned>(
        &self,
        response: Response,
        endpoint: &str,
    ) -> Result<T, AppError> {
        let status = response.status();

        if status.is_success() {
            response
                .json::<T>()
                .await
                .map_err(|e| AppError::internal(format!("Failed to parse response: {}", e)))
        } else if status == StatusCode::UNAUTHORIZED {
            // 401 Unauthorized - token is expired or revoked
            Err(AppError::authentication_expired(
                "GitLab token expired or revoked. Please re-authenticate.",
            ))
        } else {
            let status_code = status.as_u16();
            let body = response.text().await.unwrap_or_default();
            let body_message = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| {
                    // GitLab returns errors as {"message": "..."} or {"error": "..."}
                    v.get("message")
                        .or_else(|| v.get("error"))
                        .and_then(|m| {
                            if let Some(s) = m.as_str() {
                                Some(s.to_string())
                            } else {
                                // Sometimes "message" is an object like {"base":["msg"]}
                                Some(m.to_string())
                            }
                        })
                });

            let message =
                resolve_error_message(status, &body_message, status_code, &body);

            Err(AppError::gitlab_api_full(
                &message,
                status_code,
                endpoint,
            ))
        }
    }

    /// Make a GET request with pagination support.
    async fn get_paginated<T: DeserializeOwned>(
        &self,
        endpoint: &str,
        query: Option<&impl Serialize>,
    ) -> Result<PaginatedResponse<T>, AppError> {
        let url = self.api_url(endpoint);

        let mut request = self.client.get(&url);
        if let Some(q) = query {
            request = request.query(q);
        }

        let response = self.send_with_retry(request).await?;
        let pagination = Self::parse_pagination(&response);
        let data = self.handle_response::<Vec<T>>(response, endpoint).await?;

        Ok(PaginatedResponse { data, pagination })
    }

    /// Fetch all pages of a paginated endpoint.
    pub async fn get_all_pages<T: DeserializeOwned>(
        &self,
        endpoint: &str,
        query: Option<&impl Serialize>,
    ) -> Result<Vec<T>, AppError> {
        let mut all_data = Vec::new();
        let mut page = 1u32;

        loop {
            let url = self.api_url(endpoint);
            let mut request = self.client.get(&url);

            // Add original query params
            if let Some(q) = query {
                request = request.query(q);
            }

            // Add pagination params
            request = request.query(&[("page", page.to_string()), ("per_page", "100".to_string())]);

            let response = self.send_with_retry(request).await?;
            let pagination = Self::parse_pagination(&response);
            let data = self.handle_response::<Vec<T>>(response, endpoint).await?;

            all_data.extend(data);

            match pagination.next_page {
                Some(next) => page = next,
                None => break,
            }
        }

        Ok(all_data)
    }

    /// Validate the token by fetching the current user.
    pub async fn validate_token(&self) -> Result<GitLabUser, AppError> {
        let url = self.api_url("/user");
        let response = self.send_with_retry(self.client.get(&url)).await?;
        self.handle_response(response, "/user").await
    }

    /// Fetch the current personal access token's info (expiration, scopes, etc.).
    pub async fn get_token_info(&self) -> Result<PersonalAccessTokenInfo, AppError> {
        let endpoint = "/personal_access_tokens/self";
        let url = self.api_url(endpoint);
        let response = self.send_with_retry(self.client.get(&url)).await?;
        self.handle_response(response, endpoint).await
    }

    /// Get a single project by ID.
    pub async fn get_project(&self, project_id: i64) -> Result<GitLabProject, AppError> {
        let endpoint = format!("/projects/{}", project_id);
        let url = self.api_url(&endpoint);
        let response = self.send_with_retry(self.client.get(&url)).await?;
        self.handle_response(response, &endpoint).await
    }

    /// Get a single project by URL-encoded path (e.g. "group%2Fproject").
    pub async fn get_project_by_path(&self, path: &str) -> Result<GitLabProject, AppError> {
        let encoded = urlencoding::encode(path);
        let endpoint = format!("/projects/{}", encoded);
        let url = self.api_url(&endpoint);
        let response = self.send_with_retry(self.client.get(&url)).await?;
        self.handle_response(response, &endpoint).await
    }

    /// Search for projects by name.
    pub async fn search_projects(
        &self,
        query: &str,
        per_page: u32,
    ) -> Result<Vec<GitLabProject>, AppError> {
        let endpoint = "/projects";
        let url = self.api_url(endpoint);
        let response = self
            .send_with_retry(
                self.client
                    .get(&url)
                    .query(&[("search", query), ("per_page", &per_page.to_string())]),
            )
            .await?;
        self.handle_response(response, endpoint).await
    }

    /// Get the latest pipeline for a project.
    pub async fn get_latest_pipeline(
        &self,
        project_id: i64,
    ) -> Result<Option<GitLabPipeline>, AppError> {
        let endpoint = format!("/projects/{}/pipelines", project_id);
        let url = self.api_url(&endpoint);
        let response = self
            .send_with_retry(self.client.get(&url).query(&[("per_page", "1")]))
            .await?;
        let pipelines: Vec<GitLabPipeline> = self.handle_response(response, &endpoint).await?;
        Ok(pipelines.into_iter().next())
    }

    /// Get a single pipeline by id.
    pub async fn get_pipeline(
        &self,
        project_id: i64,
        pipeline_id: i64,
    ) -> Result<GitLabPipeline, AppError> {
        let endpoint = format!("/projects/{}/pipelines/{}", project_id, pipeline_id);
        let url = self.api_url(&endpoint);
        let response = self.send_with_retry(self.client.get(&url)).await?;
        self.handle_response(response, &endpoint).await
    }

    /// Get pipelines associated with a merge request.
    ///
    /// Returns both MR-context pipelines and source-branch pipelines that
    /// GitLab attaches to this MR, newest first.
    pub async fn get_mr_pipelines(
        &self,
        project_id: i64,
        mr_iid: i64,
    ) -> Result<Vec<GitLabPipeline>, AppError> {
        let endpoint = format!(
            "/projects/{}/merge_requests/{}/pipelines",
            project_id, mr_iid
        );
        let url = self.api_url(&endpoint);
        let response = self.send_with_retry(self.client.get(&url)).await?;
        self.handle_response(response, &endpoint).await
    }

    /// Get recent pipelines for a project (up to `limit`).
    pub async fn get_project_pipelines(
        &self,
        project_id: i64,
        limit: u32,
    ) -> Result<Vec<GitLabPipeline>, AppError> {
        let endpoint = format!("/projects/{}/pipelines", project_id);
        let url = self.api_url(&endpoint);
        let response = self
            .send_with_retry(self.client.get(&url).query(&[("per_page", &limit.to_string())]))
            .await?;
        self.handle_response(response, &endpoint).await
    }

    /// Get jobs for a specific pipeline.
    pub async fn get_pipeline_jobs(
        &self,
        project_id: i64,
        pipeline_id: i64,
    ) -> Result<Vec<GitLabJob>, AppError> {
        let endpoint = format!("/projects/{}/pipelines/{}/jobs", project_id, pipeline_id);
        self.get_all_pages(&endpoint, None::<&()>).await
    }

    /// Get bridge (downstream/child pipeline trigger) jobs for a pipeline.
    pub async fn get_pipeline_bridges(
        &self,
        project_id: i64,
        pipeline_id: i64,
    ) -> Result<Vec<GitLabJob>, AppError> {
        let endpoint = format!("/projects/{}/pipelines/{}/bridges", project_id, pipeline_id);
        // Bridges may not exist on all pipelines, treat 404 as empty
        match self.get_all_pages(&endpoint, None::<&()>).await {
            Ok(bridges) => Ok(bridges),
            Err(_) => Ok(Vec::new()),
        }
    }

    /// Play (trigger) a manual job.
    pub async fn play_job(&self, project_id: i64, job_id: i64) -> Result<GitLabJob, AppError> {
        let endpoint = format!("/projects/{}/jobs/{}/play", project_id, job_id);
        let url = self.api_url(&endpoint);
        let response = self.send_with_retry(self.client.post(&url)).await?;
        self.handle_response(response, &endpoint).await
    }

    /// Retry a failed or canceled job.
    pub async fn retry_job(&self, project_id: i64, job_id: i64) -> Result<GitLabJob, AppError> {
        let endpoint = format!("/projects/{}/jobs/{}/retry", project_id, job_id);
        let url = self.api_url(&endpoint);
        let response = self.send_with_retry(self.client.post(&url)).await?;
        self.handle_response(response, &endpoint).await
    }

    /// Cancel a running or pending job.
    pub async fn cancel_job(&self, project_id: i64, job_id: i64) -> Result<GitLabJob, AppError> {
        let endpoint = format!("/projects/{}/jobs/{}/cancel", project_id, job_id);
        let url = self.api_url(&endpoint);
        let response = self.send_with_retry(self.client.post(&url)).await?;
        self.handle_response(response, &endpoint).await
    }

    /// Cancel a running or pending pipeline.
    pub async fn cancel_pipeline(&self, project_id: i64, pipeline_id: i64) -> Result<GitLabPipeline, AppError> {
        let endpoint = format!("/projects/{}/pipelines/{}/cancel", project_id, pipeline_id);
        let url = self.api_url(&endpoint);
        let response = self.send_with_retry(self.client.post(&url)).await?;
        self.handle_response(response, &endpoint).await
    }

    /// List merge requests.
    pub async fn list_merge_requests(
        &self,
        query: &MergeRequestsQuery,
    ) -> Result<PaginatedResponse<GitLabMergeRequest>, AppError> {
        self.get_paginated("/merge_requests", Some(query)).await
    }

    /// List issues across all projects visible to the current user.
    ///
    /// Uses the `/issues` top-level endpoint; combined with a `scope=assigned_to_me`
    /// filter this is how the "my issues" view is populated.
    pub async fn list_issues(&self, query: &IssuesQuery) -> Result<Vec<GitLabIssue>, AppError> {
        self.get_all_pages("/issues", Some(query)).await
    }

    /// List issues inside a specific project.
    pub async fn list_project_issues(
        &self,
        project_id: i64,
        query: &IssuesQuery,
    ) -> Result<Vec<GitLabIssue>, AppError> {
        let endpoint = format!("/projects/{}/issues", project_id);
        self.get_all_pages(&endpoint, Some(query)).await
    }

    /// Get a single issue by project and IID.
    pub async fn get_issue(
        &self,
        project_id: i64,
        issue_iid: i64,
    ) -> Result<GitLabIssue, AppError> {
        let endpoint = format!("/projects/{}/issues/{}", project_id, issue_iid);
        let url = self.api_url(&endpoint);
        let response = self.send_with_retry(self.client.get(&url)).await?;
        self.handle_response(response, &endpoint).await
    }

    /// List notes (comments) on an issue, oldest first.
    pub async fn list_issue_notes(
        &self,
        project_id: i64,
        issue_iid: i64,
    ) -> Result<Vec<GitLabNote>, AppError> {
        let endpoint = format!("/projects/{}/issues/{}/notes", project_id, issue_iid);
        #[derive(Serialize)]
        struct NotesQuery {
            sort: &'static str,
            order_by: &'static str,
        }
        let query = NotesQuery {
            sort: "asc",
            order_by: "created_at",
        };
        self.get_all_pages(&endpoint, Some(&query)).await
    }

    /// Add a note (comment) to an issue.
    pub async fn add_issue_note(
        &self,
        project_id: i64,
        issue_iid: i64,
        body: &str,
    ) -> Result<GitLabNote, AppError> {
        let endpoint = format!("/projects/{}/issues/{}/notes", project_id, issue_iid);
        let url = self.api_url(&endpoint);
        let response = self
            .send_with_retry(
                self.client
                    .post(&url)
                    .json(&serde_json::json!({ "body": body })),
            )
            .await?;
        self.handle_response(response, &endpoint).await
    }

    /// Update an issue's assignees and/or state.
    pub async fn update_issue(
        &self,
        project_id: i64,
        issue_iid: i64,
        body: &IssueUpdate,
    ) -> Result<GitLabIssue, AppError> {
        let endpoint = format!("/projects/{}/issues/{}", project_id, issue_iid);
        let url = self.api_url(&endpoint);
        let response = self
            .send_with_retry(self.client.put(&url).json(body))
            .await?;
        self.handle_response(response, &endpoint).await
    }

    /// List all members of a project (direct + inherited) for an assignee picker.
    pub async fn list_project_members(
        &self,
        project_id: i64,
    ) -> Result<Vec<GitLabUser>, AppError> {
        let endpoint = format!("/projects/{}/members/all", project_id);
        #[derive(Serialize)]
        struct MembersQuery {
            per_page: u32,
        }
        let query = MembersQuery { per_page: 100 };
        self.get_all_pages(&endpoint, Some(&query)).await
    }

    /// Get a single merge request by project and IID.
    pub async fn get_merge_request(
        &self,
        project_id: i64,
        mr_iid: i64,
    ) -> Result<GitLabMergeRequest, AppError> {
        let endpoint = format!("/projects/{}/merge_requests/{}", project_id, mr_iid);
        let url = self.api_url(&endpoint);
        let response = self
            .send_with_retry(
                self.client
                    .get(&url)
                    .query(&[("include_rebase_in_progress", "true")]),
            )
            .await?;
        self.handle_response(response, &endpoint).await
    }

    /// Get a single merge request by project path (URL-encoded) and IID.
    pub async fn get_merge_request_by_path(
        &self,
        project_path: &str,
        mr_iid: i64,
    ) -> Result<GitLabMergeRequest, AppError> {
        let encoded = urlencoding::encode(project_path);
        let endpoint = format!("/projects/{}/merge_requests/{}", encoded, mr_iid);
        let url = self.api_url(&endpoint);
        let response = self.send_with_retry(self.client.get(&url)).await?;
        self.handle_response(response, &endpoint).await
    }

    /// Get the latest diff for a merge request.
    ///
    /// Prefers a single call to `/changes`, which returns the latest diff's
    /// commit SHAs (`diff_refs`) and per-file diffs together. If an instance
    /// no longer serves `/changes` (HTTP 404/405 — e.g. a future GitLab that
    /// fully removes the deprecated endpoint), transparently falls back to the
    /// legacy two-call `/versions` path so sync never breaks.
    pub async fn get_merge_request_diff(
        &self,
        project_id: i64,
        mr_iid: i64,
    ) -> Result<GitLabDiffVersion, AppError> {
        if let Some(diff) = self
            .get_merge_request_diff_via_changes(project_id, mr_iid)
            .await?
        {
            return Ok(diff);
        }

        log::warn!(
            "MR !{} (project {}): /changes unavailable, falling back to /versions",
            mr_iid,
            project_id
        );
        self.get_merge_request_diff_via_versions(project_id, mr_iid)
            .await
    }

    /// Single-call diff fetch via `GET .../changes`.
    ///
    /// Returns `Ok(None)` when the endpoint is not available on this instance
    /// (HTTP 404/405), signalling the caller to fall back to `/versions`.
    /// Other non-success statuses (401, 5xx, …) propagate as errors.
    async fn get_merge_request_diff_via_changes(
        &self,
        project_id: i64,
        mr_iid: i64,
    ) -> Result<Option<GitLabDiffVersion>, AppError> {
        let endpoint = format!(
            "/projects/{}/merge_requests/{}/changes",
            project_id, mr_iid
        );
        let url = self.api_url(&endpoint);
        let response = self.send_with_retry(self.client.get(&url)).await?;

        if matches!(
            response.status(),
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
        ) {
            return Ok(None);
        }

        let changes: GitLabChangesResponse = self.handle_response(response, &endpoint).await?;
        Ok(Some(changes.into_diff_version()))
    }

    /// Legacy two-call diff fetch: list versions, then fetch the newest one.
    ///
    /// Kept as a fallback for instances that no longer serve `/changes`.
    async fn get_merge_request_diff_via_versions(
        &self,
        project_id: i64,
        mr_iid: i64,
    ) -> Result<GitLabDiffVersion, AppError> {
        // First, get the list of versions
        let versions_endpoint = format!(
            "/projects/{}/merge_requests/{}/versions",
            project_id, mr_iid
        );
        let url = self.api_url(&versions_endpoint);
        let response = self.send_with_retry(self.client.get(&url)).await?;

        let versions: Vec<serde_json::Value> =
            self.handle_response(response, &versions_endpoint).await?;

        // Get the latest version (first in list)
        let version_id = versions
            .first()
            .and_then(|v| v.get("id"))
            .and_then(|id| id.as_i64())
            .ok_or_else(|| AppError::not_found("No diff versions found"))?;

        // Fetch the full version with diffs
        let version_endpoint = format!(
            "/projects/{}/merge_requests/{}/versions/{}",
            project_id, mr_iid, version_id
        );
        let url = self.api_url(&version_endpoint);
        let response = self.send_with_retry(self.client.get(&url)).await?;
        self.handle_response(response, &version_endpoint).await
    }

    /// List discussions on a merge request.
    pub async fn list_discussions(
        &self,
        project_id: i64,
        mr_iid: i64,
    ) -> Result<Vec<GitLabDiscussion>, AppError> {
        let endpoint = format!(
            "/projects/{}/merge_requests/{}/discussions",
            project_id, mr_iid
        );
        self.get_all_pages(&endpoint, None::<&()>).await
    }

    /// Read an error response body and return an appropriate AppError.
    ///
    /// Attempts to parse the response body as JSON to extract a `message` or `error` field.
    /// Falls back to a generic "Request failed (STATUS)" message.
    async fn error_from_response(
        &self,
        response: Response,
        endpoint: &str,
    ) -> AppError {
        let status_code = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        let message = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| {
                v.get("message")
                    .or_else(|| v.get("error"))
                    .and_then(|m| {
                        if let Some(s) = m.as_str() {
                            Some(s.to_string())
                        } else {
                            Some(m.to_string())
                        }
                    })
            })
            .unwrap_or_else(|| format!("Request failed ({})", status_code));

        AppError::gitlab_api_full(&message, status_code, endpoint)
    }

    /// Send a POST request to an endpoint, expecting only a success status.
    async fn post_empty(&self, endpoint: &str) -> Result<(), AppError> {
        let url = self.api_url(endpoint);
        let response = self.send_with_retry(self.client.post(&url)).await?;

        if response.status().is_success() {
            Ok(())
        } else {
            Err(self.error_from_response(response, endpoint).await)
        }
    }

    /// Approve a merge request.
    pub async fn approve_merge_request(
        &self,
        project_id: i64,
        mr_iid: i64,
    ) -> Result<(), AppError> {
        self.post_empty(&format!(
            "/projects/{}/merge_requests/{}/approve",
            project_id, mr_iid
        ))
        .await
    }

    /// Unapprove a merge request.
    pub async fn unapprove_merge_request(
        &self,
        project_id: i64,
        mr_iid: i64,
    ) -> Result<(), AppError> {
        self.post_empty(&format!(
            "/projects/{}/merge_requests/{}/unapprove",
            project_id, mr_iid
        ))
        .await
    }

    /// Merge a merge request.
    pub async fn merge_merge_request(&self, project_id: i64, mr_iid: i64) -> Result<(), AppError> {
        let endpoint = format!("/projects/{}/merge_requests/{}/merge", project_id, mr_iid);
        let url = self.api_url(&endpoint);
        let response = self.send_with_retry(self.client.put(&url)).await?;

        if response.status().is_success() {
            Ok(())
        } else {
            let status = response.status();
            // Read the body for a more descriptive error
            let body = response.text().await.unwrap_or_default();
            let message = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("message")?.as_str().map(String::from))
                .unwrap_or_else(|| match status.as_u16() {
                    401 => "Not authorized to merge".into(),
                    405 => "MR cannot be merged (check conflicts or pipeline)".into(),
                    406 => "Branch cannot be merged".into(),
                    409 => "SHA mismatch — the MR has been updated".into(),
                    _ => format!("Merge failed ({})", status),
                });

            Err(AppError::gitlab_api_full(
                &message,
                status.as_u16(),
                &endpoint,
            ))
        }
    }

    /// Rebase a merge request's source branch.
    pub async fn rebase_merge_request(&self, project_id: i64, mr_iid: i64) -> Result<(), AppError> {
        let endpoint = format!("/projects/{}/merge_requests/{}/rebase", project_id, mr_iid);
        let url = self.api_url(&endpoint);
        let response = self.send_with_retry(self.client.put(&url)).await?;

        if response.status().is_success() {
            Ok(())
        } else {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            let message = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("message")?.as_str().map(String::from))
                .unwrap_or_else(|| format!("Rebase failed ({})", status));

            Err(AppError::gitlab_api_full(
                &message,
                status.as_u16(),
                &endpoint,
            ))
        }
    }

    /// Mark a merge request as ready by setting its title (removes the Draft: prefix).
    ///
    /// GitLab has no dedicated "undraft" write attribute that is stable across
    /// versions; the web UI's "Mark as ready" simply edits the title. We do the
    /// same by PUTting a title with the draft prefix already stripped.
    pub async fn mark_merge_request_ready(
        &self,
        project_id: i64,
        mr_iid: i64,
        new_title: &str,
    ) -> Result<(), AppError> {
        let endpoint = format!("/projects/{}/merge_requests/{}", project_id, mr_iid);
        let url = self.api_url(&endpoint);
        let response = self
            .send_with_retry(
                self.client
                    .put(&url)
                    .json(&serde_json::json!({ "title": new_title })),
            )
            .await?;

        if response.status().is_success() {
            Ok(())
        } else {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            let message = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("message")?.as_str().map(String::from))
                .unwrap_or_else(|| format!("Failed to mark ready ({})", status));

            Err(AppError::gitlab_api_full(&message, status.as_u16(), &endpoint))
        }
    }

    /// Close or reopen a merge request. `state_event` is `"close"` or `"reopen"`.
    pub async fn set_merge_request_state(
        &self,
        project_id: i64,
        mr_iid: i64,
        state_event: &str,
    ) -> Result<(), AppError> {
        let endpoint = format!("/projects/{}/merge_requests/{}", project_id, mr_iid);
        let url = self.api_url(&endpoint);
        let response = self
            .send_with_retry(
                self.client
                    .put(&url)
                    .json(&serde_json::json!({ "state_event": state_event })),
            )
            .await?;

        if response.status().is_success() {
            Ok(())
        } else {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            let message = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("message")?.as_str().map(String::from))
                .unwrap_or_else(|| match status.as_u16() {
                    401 | 403 => format!("Not allowed to {} this merge request", state_event),
                    _ => format!("Failed to {} merge request ({})", state_event, status),
                });

            Err(AppError::gitlab_api_full(&message, status.as_u16(), &endpoint))
        }
    }

    /// Add a general comment to a merge request.
    pub async fn add_comment(
        &self,
        project_id: i64,
        mr_iid: i64,
        body: &str,
    ) -> Result<GitLabNote, AppError> {
        let endpoint = format!("/projects/{}/merge_requests/{}/notes", project_id, mr_iid);
        let url = self.api_url(&endpoint);

        let response = self
            .send_with_retry(
                self.client
                    .post(&url)
                    .json(&serde_json::json!({ "body": body })),
            )
            .await?;

        self.handle_response(response, &endpoint).await
    }

    /// Add an inline comment to a merge request at a specific line.
    ///
    /// This creates a new discussion thread at the specified position.
    pub async fn add_inline_comment(
        &self,
        project_id: i64,
        mr_iid: i64,
        body: &str,
        file_path: &str,
        old_line: Option<i64>,
        new_line: Option<i64>,
        base_sha: &str,
        head_sha: &str,
        start_sha: &str,
        line_range: Option<&serde_json::Value>,
    ) -> Result<GitLabDiscussion, AppError> {
        let endpoint = format!(
            "/projects/{}/merge_requests/{}/discussions",
            project_id, mr_iid
        );
        let url = self.api_url(&endpoint);

        #[derive(Serialize)]
        struct Position<'a> {
            base_sha: &'a str,
            head_sha: &'a str,
            start_sha: &'a str,
            position_type: &'a str,
            old_path: &'a str,
            new_path: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            old_line: Option<i64>,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_line: Option<i64>,
            /// Multi-line comments: where the range starts and ends.
            #[serde(skip_serializing_if = "Option::is_none")]
            line_range: Option<&'a serde_json::Value>,
        }

        #[derive(Serialize)]
        struct Body<'a> {
            body: &'a str,
            position: Position<'a>,
        }

        let request_body = Body {
            body,
            position: Position {
                base_sha,
                head_sha,
                start_sha,
                position_type: "text",
                old_path: file_path,
                new_path: file_path,
                old_line,
                new_line,
                line_range,
            },
        };

        let response = self
            .send_with_retry(self.client.post(&url).json(&request_body))
            .await?;

        self.handle_response(response, &endpoint).await
    }

    /// Reply to a discussion.
    pub async fn reply_to_discussion(
        &self,
        project_id: i64,
        mr_iid: i64,
        discussion_id: &str,
        body: &str,
    ) -> Result<GitLabNote, AppError> {
        let endpoint = format!(
            "/projects/{}/merge_requests/{}/discussions/{}/notes",
            project_id, mr_iid, discussion_id
        );
        let url = self.api_url(&endpoint);

        let response = self
            .send_with_retry(
                self.client
                    .post(&url)
                    .json(&serde_json::json!({ "body": body })),
            )
            .await?;

        self.handle_response(response, &endpoint).await
    }

    /// Get approval status for a merge request.
    pub async fn get_mr_approvals(
        &self,
        project_id: i64,
        mr_iid: i64,
    ) -> Result<MergeRequestApprovals, AppError> {
        let endpoint = format!(
            "/projects/{}/merge_requests/{}/approvals",
            project_id, mr_iid
        );
        let url = self.api_url(&endpoint);
        let response = self.send_with_retry(self.client.get(&url)).await?;
        self.handle_response(response, &endpoint).await
    }

    /// Execute a GraphQL query against the instance's `/api/graphql` endpoint.
    ///
    /// Returns the `data` payload. GraphQL-level errors are mapped to `AppError`.
    async fn graphql(&self, query: &str) -> Result<serde_json::Value, AppError> {
        let url = format!(
            "{}/api/graphql",
            self.config.base_url.trim_end_matches('/')
        );
        let response = self
            .send_with_retry(
                self.client
                    .post(&url)
                    .json(&serde_json::json!({ "query": query })),
            )
            .await?;
        let body: serde_json::Value = self.handle_response(response, "/api/graphql").await?;

        if let Some(errors) = body.get("errors").and_then(|e| e.as_array()) {
            if !errors.is_empty() {
                return Err(AppError::internal(format!(
                    "GraphQL errors: {}",
                    serde_json::Value::Array(errors.clone())
                )));
            }
        }

        body.get("data")
            .cloned()
            .ok_or_else(|| AppError::internal("GraphQL response missing 'data'"))
    }

    /// Maximum MRs per batched GraphQL request, keeping query complexity
    /// well under GitLab's default limit.
    const GRAPHQL_BATCH_SIZE: usize = 25;

    /// Fetch approval + head-pipeline state for many MRs in O(1) GraphQL queries
    /// instead of 2 REST calls per MR.
    ///
    /// `groups` maps a project's full path (e.g. "group/project") to the MR iids
    /// to fetch for it. Returns a map keyed by (project_full_path, iid). MRs
    /// missing from the result (permissions, not found) should fall back to REST.
    pub async fn batch_fetch_mr_states(
        &self,
        groups: &[(String, Vec<i64>)],
    ) -> Result<std::collections::HashMap<(String, i64), BatchedMrState>, AppError> {
        let mut result = std::collections::HashMap::new();

        // Flatten into (path, iid) pairs so chunking can split large projects too.
        let pairs: Vec<(&str, i64)> = groups
            .iter()
            .flat_map(|(path, iids)| iids.iter().map(move |iid| (path.as_str(), *iid)))
            .collect();

        for chunk in pairs.chunks(Self::GRAPHQL_BATCH_SIZE) {
            // Re-group the chunk by project path, preserving one alias per project.
            let mut chunk_groups: Vec<(&str, Vec<i64>)> = Vec::new();
            for (path, iid) in chunk {
                match chunk_groups.iter_mut().find(|(p, _)| p == path) {
                    Some((_, iids)) => iids.push(*iid),
                    None => chunk_groups.push((path, vec![*iid])),
                }
            }

            let query = build_mr_states_query(&chunk_groups);
            let data = self.graphql(&query).await?;

            for (idx, (path, _)) in chunk_groups.iter().enumerate() {
                let nodes = data
                    .get(format!("p{}", idx))
                    .and_then(|p| p.get("mergeRequests"))
                    .and_then(|m| m.get("nodes"))
                    .and_then(|n| n.as_array());
                let Some(nodes) = nodes else { continue };

                for node in nodes {
                    if let Some((iid, state)) = parse_mr_state_node(node) {
                        result.insert((path.to_string(), iid), state);
                    }
                }
            }
        }

        Ok(result)
    }

    /// Batch-fetch raw text file contents for many paths at a single ref in one
    /// (or a few, batch-size-limited) GraphQL round trip(s), instead of one REST
    /// call per file.
    ///
    /// Returns a map of `path -> content` for every path that came back with a
    /// non-null `rawTextBlob` whose byte length matches the blob's reported
    /// `size`. Paths that are **missing** from the response, have a **null**
    /// `rawTextBlob` (binary blobs), or whose returned content length does **not**
    /// match `size` (a possible silent truncation) are deliberately omitted from
    /// the map — the caller MUST fall back to the per-file REST path for those so
    /// no file is ever cached with wrong or partial content.
    ///
    /// Returns `Err` only for a hard failure (project not accessible, GraphQL
    /// field unsupported by the instance, transport error), signalling the caller
    /// to fall back to REST for the whole set.
    pub async fn batch_fetch_file_contents(
        &self,
        project_full_path: &str,
        ref_sha: &str,
        paths: &[String],
    ) -> Result<std::collections::HashMap<String, String>, AppError> {
        let mut result = std::collections::HashMap::new();

        for chunk in paths.chunks(Self::GRAPHQL_BATCH_SIZE) {
            let query = build_blobs_query(project_full_path, ref_sha, chunk);
            let data = self.graphql(&query).await?;

            let project = data.get("project");
            if project.map(|p| p.is_null()).unwrap_or(true) {
                return Err(AppError::internal(format!(
                    "GraphQL blobs response has null project '{}'",
                    project_full_path
                )));
            }

            let nodes = project
                .and_then(|p| p.get("repository"))
                .filter(|r| !r.is_null())
                .and_then(|r| r.get("blobs"))
                .and_then(|b| b.get("nodes"))
                .and_then(|n| n.as_array())
                .ok_or_else(|| {
                    AppError::internal(format!(
                        "GraphQL blobs response missing nodes for project '{}'",
                        project_full_path
                    ))
                })?;

            for node in nodes {
                let Some((path, outcome)) = parse_blob_node(node) else {
                    continue;
                };

                match outcome {
                    BlobNodeResult::Content(content) => {
                        result.insert(path, content);
                    }
                    // Binary blobs return `rawTextBlob: null` — skip so the
                    // caller fetches them via REST (matching pre-existing
                    // behaviour).
                    BlobNodeResult::Binary => {}
                    BlobNodeResult::SizeMismatch { reported, actual } => {
                        log::warn!(
                            "GraphQL blob for '{}' @ {} has content length {} != reported size {}; \
                             skipping (REST fallback)",
                            path,
                            ref_sha,
                            actual,
                            reported
                        );
                    }
                    BlobNodeResult::UnparseableSize => {
                        // No usable size to verify against — don't risk caching
                        // possibly-truncated content; let REST handle it.
                        log::warn!(
                            "GraphQL blob for '{}' @ {} has no parseable size; skipping (REST fallback)",
                            path,
                            ref_sha
                        );
                    }
                }
            }
        }

        Ok(result)
    }

    /// Fetch which jobs in a pipeline are `when: manual`, keyed by REST job id.
    ///
    /// GitLab's REST jobs API does not expose a manual indicator, so this uses
    /// GraphQL `CiJob.manualJob` (config-derived, status-independent). Callers
    /// treat this as best-effort: on error, fall back to an empty map.
    pub async fn fetch_pipeline_manual_flags(
        &self,
        project_full_path: &str,
        pipeline_id: i64,
    ) -> Result<std::collections::HashMap<i64, bool>, AppError> {
        let query = build_manual_flags_query(project_full_path, pipeline_id);
        let data = self.graphql(&query).await?;
        Ok(parse_manual_flags(&data))
    }

    /// Delete a note (comment) from a merge request.
    ///
    /// GitLab API: DELETE /projects/:id/merge_requests/:iid/notes/:note_id
    /// Returns 204 No Content on success.
    pub async fn delete_note(
        &self,
        project_id: i64,
        mr_iid: i64,
        note_id: i64,
    ) -> Result<(), AppError> {
        let endpoint = format!(
            "/projects/{}/merge_requests/{}/notes/{}",
            project_id, mr_iid, note_id
        );
        let url = self.api_url(&endpoint);

        let response = self.send_with_retry(self.client.delete(&url)).await?;

        if response.status().is_success() {
            Ok(())
        } else {
            Err(self.error_from_response(response, &endpoint).await)
        }
    }

    /// Update the body of a note (comment) on a merge request.
    ///
    /// GitLab API: PUT /projects/:id/merge_requests/:iid/notes/:note_id
    pub async fn update_note(
        &self,
        project_id: i64,
        mr_iid: i64,
        note_id: i64,
        body: &str,
    ) -> Result<(), AppError> {
        let endpoint = format!(
            "/projects/{}/merge_requests/{}/notes/{}",
            project_id, mr_iid, note_id
        );
        let url = self.api_url(&endpoint);

        let response = self
            .send_with_retry(
                self.client
                    .put(&url)
                    .json(&serde_json::json!({ "body": body })),
            )
            .await?;

        if response.status().is_success() {
            Ok(())
        } else {
            Err(self.error_from_response(response, &endpoint).await)
        }
    }

    /// Resolve or unresolve a discussion.
    pub async fn resolve_discussion(
        &self,
        project_id: i64,
        mr_iid: i64,
        discussion_id: &str,
        resolved: bool,
    ) -> Result<(), AppError> {
        let endpoint = format!(
            "/projects/{}/merge_requests/{}/discussions/{}",
            project_id, mr_iid, discussion_id
        );
        let url = self.api_url(&endpoint);

        let response = self
            .send_with_retry(
                self.client
                    .put(&url)
                    .json(&serde_json::json!({ "resolved": resolved })),
            )
            .await?;

        if response.status().is_success() {
            Ok(())
        } else {
            Err(self.error_from_response(response, &endpoint).await)
        }
    }

    /// Fetch raw file from GitLab repository at a specific SHA.
    ///
    /// Internal helper that handles the API request and error handling.
    async fn fetch_raw_file(
        &self,
        project_id: i64,
        file_path: &str,
        sha: &str,
    ) -> Result<Response, AppError> {
        let encoded_path = urlencoding::encode(file_path);
        let endpoint = format!(
            "/projects/{}/repository/files/{}/raw",
            project_id, encoded_path
        );
        let url = self.api_url(&endpoint);

        let response = self
            .send_with_retry(self.client.get(&url).query(&[("ref", sha)]))
            .await?;

        let status = response.status();

        if status.is_success() || status == StatusCode::NOT_FOUND {
            Ok(response)
        } else if status == StatusCode::UNAUTHORIZED {
            Err(AppError::authentication_expired(
                "GitLab token expired or revoked. Please re-authenticate.",
            ))
        } else {
            Err(AppError::gitlab_api_full(
                "Failed to fetch file content",
                status.as_u16(),
                &endpoint,
            ))
        }
    }

    /// Get raw file content at a specific SHA.
    ///
    /// This fetches the raw file content from the repository at a specific commit.
    /// Used by Monaco editor to display the original and modified file content.
    ///
    /// # Returns
    /// The raw file content as a string, or empty string if file doesn't exist (404).
    pub async fn get_file_content(
        &self,
        project_id: i64,
        file_path: &str,
        sha: &str,
    ) -> Result<String, AppError> {
        let response = self.fetch_raw_file(project_id, file_path, sha).await?;

        if response.status() == StatusCode::NOT_FOUND {
            return Ok(String::new());
        }

        response
            .text()
            .await
            .map_err(|e| AppError::internal(format!("Failed to read file content: {}", e)))
    }

    /// Get the raw log (trace) output for a job.
    ///
    /// Calls `GET /projects/:id/jobs/:job_id/trace` and returns the plain-text log.
    /// Returns an empty string when the job has no trace (404).
    pub async fn get_job_trace(&self, project_id: i64, job_id: i64) -> Result<String, AppError> {
        let endpoint = format!("/projects/{}/jobs/{}/trace", project_id, job_id);
        let url = self.api_url(&endpoint);
        let response = self.send_with_retry(self.client.get(&url)).await?;

        let status = response.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(String::new());
        }
        if status == StatusCode::UNAUTHORIZED {
            return Err(AppError::authentication_expired(
                "GitLab token expired or revoked. Please re-authenticate.",
            ));
        }
        if !status.is_success() {
            return Err(AppError::gitlab_api_full(
                "Failed to fetch job trace",
                status.as_u16(),
                &endpoint,
            ));
        }

        response
            .text()
            .await
            .map_err(|e| AppError::internal(format!("Failed to read job trace: {}", e)))
    }

    /// Get raw file content as bytes at a specific SHA.
    ///
    /// This fetches binary file content from the repository at a specific commit.
    /// Used for images and other binary files.
    ///
    /// # Returns
    /// The raw file content as bytes, or empty Vec if file doesn't exist (404).
    pub async fn get_file_content_bytes(
        &self,
        project_id: i64,
        file_path: &str,
        sha: &str,
    ) -> Result<Vec<u8>, AppError> {
        let response = self.fetch_raw_file(project_id, file_path, sha).await?;

        if response.status() == StatusCode::NOT_FOUND {
            return Ok(Vec::new());
        }

        response
            .bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|e| AppError::internal(format!("Failed to read file bytes: {}", e)))
    }
}

/// Build a GraphQL query fetching raw text content for several blobs at a
/// single ref in one request.
///
/// `size` is requested alongside `rawTextBlob` so the caller can verify the
/// returned content was not silently truncated. `size` is a GraphQL `String`
/// scalar (byte count).
fn build_blobs_query(project_full_path: &str, ref_sha: &str, paths: &[String]) -> String {
    let path_literal = serde_json::to_string(project_full_path)
        .unwrap_or_else(|_| format!("\"{}\"", project_full_path));
    let ref_literal =
        serde_json::to_string(ref_sha).unwrap_or_else(|_| format!("\"{}\"", ref_sha));
    let paths_list = paths
        .iter()
        .map(|p| serde_json::to_string(p).unwrap_or_else(|_| format!("\"{}\"", p)))
        .collect::<Vec<_>>()
        .join(", ");

    format!(
        "query {{ project(fullPath: {path}) {{ repository {{ \
         blobs(paths: [{paths}], ref: {ref_}) {{ \
         nodes {{ path size rawTextBlob }} }} }} }} }}",
        path = path_literal,
        paths = paths_list,
        ref_ = ref_literal,
    )
}

/// Outcome of parsing one `blobs` node from the batched file-content query.
#[derive(Debug, PartialEq)]
enum BlobNodeResult {
    /// `rawTextBlob` was present and its byte length matched the reported
    /// `size` — safe to cache.
    Content(String),
    /// `rawTextBlob` was null — a binary blob. Caller should fall back to REST.
    Binary,
    /// Content length didn't match the reported `size` — possible silent
    /// truncation. Caller should fall back to REST rather than trust it.
    SizeMismatch { reported: usize, actual: usize },
    /// `size` was missing or not parseable as an integer, so there's nothing
    /// to verify the content against. Caller should fall back to REST.
    UnparseableSize,
}

/// Parse one `nodes` entry of the batched file-content query into its path
/// and a verified-or-rejected outcome. Returns `None` only when the node has
/// no `path` field at all (never expected in practice).
fn parse_blob_node(node: &serde_json::Value) -> Option<(String, BlobNodeResult)> {
    let path = node.get("path")?.as_str()?.to_string();

    // Binary blobs return `rawTextBlob: null`.
    let Some(content) = node.get("rawTextBlob").and_then(|c| c.as_str()) else {
        return Some((path, BlobNodeResult::Binary));
    };

    // `size` is a String scalar (byte size). Guard against silent truncation:
    // only trust content whose UTF-8 byte length exactly matches the blob's
    // reported byte size. `String::len()` is the byte length in Rust, so this
    // is a direct comparison.
    let reported_size = node
        .get("size")
        .and_then(|s| s.as_str())
        .and_then(|s| s.parse::<usize>().ok());

    let outcome = match reported_size {
        Some(size) if content.len() == size => BlobNodeResult::Content(content.to_string()),
        Some(size) => BlobNodeResult::SizeMismatch {
            reported: size,
            actual: content.len(),
        },
        None => BlobNodeResult::UnparseableSize,
    };

    Some((path, outcome))
}

/// Build the aliased GraphQL query fetching approval + pipeline state for
/// several projects' MRs at once.
fn build_mr_states_query(groups: &[(&str, Vec<i64>)]) -> String {
    use std::fmt::Write;

    let mut query = String::from("query {\n");
    for (idx, (path, iids)) in groups.iter().enumerate() {
        let iids_list = iids
            .iter()
            .map(|iid| format!("\"{}\"", iid))
            .collect::<Vec<_>>()
            .join(", ");
        // serde_json::to_string produces a quoted, escaped GraphQL string literal
        let path_literal =
            serde_json::to_string(path).unwrap_or_else(|_| format!("\"{}\"", path));
        let _ = write!(
            query,
            "  p{idx}: project(fullPath: {path_literal}) {{\n\
             \x20   mergeRequests(iids: [{iids_list}], first: {count}) {{\n\
             \x20     nodes {{\n\
             \x20       iid\n\
             \x20       approved\n\
             \x20       approvalsRequired\n\
             \x20       approvalsLeft\n\
             \x20       approvedBy(first: 50) {{ nodes {{ id username name avatarUrl }} }}\n\
             \x20       headPipeline {{ status }}\n\
             \x20     }}\n\
             \x20   }}\n\
             \x20 }}\n",
            idx = idx,
            path_literal = path_literal,
            iids_list = iids_list,
            count = iids.len(),
        );
    }
    query.push('}');
    query
}

/// Parse one `nodes` entry of the batched MR-state query into (iid, state).
/// Returns None when required fields are missing or malformed.
fn parse_mr_state_node(node: &serde_json::Value) -> Option<(i64, BatchedMrState)> {
    let iid: i64 = node.get("iid")?.as_str()?.parse().ok()?;

    let approved_by: Vec<ApprovedBy> = node
        .get("approvedBy")
        .and_then(|a| a.get("nodes"))
        .and_then(|n| n.as_array())
        .map(|nodes| {
            nodes
                .iter()
                .filter_map(|u| {
                    Some(ApprovedBy {
                        user: GitLabUser {
                            id: parse_graphql_user_id(u.get("id")?.as_str()?)?,
                            username: u.get("username")?.as_str()?.to_string(),
                            name: u
                                .get("name")
                                .and_then(|n| n.as_str())
                                .unwrap_or_default()
                                .to_string(),
                            avatar_url: u
                                .get("avatarUrl")
                                .and_then(|a| a.as_str())
                                .map(String::from),
                        },
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let approvals_required = node
        .get("approvalsRequired")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let approvals_left = node
        .get("approvalsLeft")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let approved = node
        .get("approved")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // GraphQL pipeline statuses are uppercase enums; REST uses lowercase.
    let head_pipeline_status = node
        .get("headPipeline")
        .and_then(|p| p.get("status"))
        .and_then(|s| s.as_str())
        .map(|s| s.to_lowercase());

    Some((
        iid,
        BatchedMrState {
            approvals: MergeRequestApprovals {
                approved,
                approvals_required,
                approvals_left,
                approved_by,
                user_has_approved: None,
            },
            head_pipeline_status,
        },
    ))
}

/// Parse a GraphQL global user id ("gid://gitlab/User/123") into the numeric id.
fn parse_graphql_user_id(gid: &str) -> Option<i64> {
    gid.rsplit('/').next()?.parse().ok()
}

/// Build the GraphQL query fetching `{ id, manualJob }` for every job in one
/// pipeline. `pipeline_id` is the REST/database pipeline id; GitLab accepts it
/// as a `CiPipelineID` global id.
fn build_manual_flags_query(project_full_path: &str, pipeline_id: i64) -> String {
    // serde_json::to_string produces a quoted, escaped GraphQL string literal.
    let path_literal = serde_json::to_string(project_full_path)
        .unwrap_or_else(|_| format!("\"{}\"", project_full_path));
    format!(
        "query {{ project(fullPath: {path}) {{ \
           pipeline(id: \"gid://gitlab/Ci::Pipeline/{pid}\") {{ \
             jobs(first: 100) {{ nodes {{ id manualJob }} }} \
           }} }} }}",
        path = path_literal,
        pid = pipeline_id,
    )
}

/// Parse the manual-flags GraphQL `data` payload into a map of job id -> manual.
/// Missing/malformed fields are skipped; result is empty when the pipeline or
/// jobs are absent.
fn parse_manual_flags(data: &serde_json::Value) -> std::collections::HashMap<i64, bool> {
    let mut map = std::collections::HashMap::new();
    let nodes = data
        .get("project")
        .and_then(|p| p.get("pipeline"))
        .and_then(|p| p.get("jobs"))
        .and_then(|j| j.get("nodes"))
        .and_then(|n| n.as_array());
    if let Some(nodes) = nodes {
        for node in nodes {
            if let Some(id) = node.get("id").and_then(|i| i.as_str()).and_then(parse_ci_build_id) {
                let manual = node.get("manualJob").and_then(|m| m.as_bool()).unwrap_or(false);
                map.insert(id, manual);
            }
        }
    }
    map
}

/// Extract the trailing numeric id from a CI job global id
/// (`gid://gitlab/Ci::Build/<n>`). Returns None if the tail isn't a number.
fn parse_ci_build_id(gid: &str) -> Option<i64> {
    gid.rsplit('/').next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_api_url_construction() {
        let config = GitLabClientConfig {
            base_url: "https://gitlab.com/".to_string(),
            token: "test-token".to_string(),
            timeout_secs: 30,
        };

        // We can't easily test the client without mocking, but we can verify URL construction logic
        let base = config.base_url.trim_end_matches('/');
        let url = format!("{}/api/v4/user", base);
        assert_eq!(url, "https://gitlab.com/api/v4/user");
    }

    #[test]
    fn test_403_with_body_message_preserves_message() {
        let body_message = Some("Cannot approve: MR is already merged".to_string());
        let message = resolve_error_message(StatusCode::FORBIDDEN, &body_message, 403, "");
        assert!(
            message.contains("merged"),
            "Expected message to contain 'merged', got: {}",
            message
        );
        assert_ne!(message, "Access denied");
    }

    #[test]
    fn test_403_without_body_message_falls_back_to_access_denied() {
        let body_message: Option<String> = None;
        let message = resolve_error_message(StatusCode::FORBIDDEN, &body_message, 403, "");
        assert_eq!(message, "Access denied");
    }

    #[test]
    fn test_merge_requests_query_serialization() {
        let query = MergeRequestsQuery {
            state: Some("opened".to_string()),
            scope: Some("assigned_to_me".to_string()),
            per_page: Some(50),
            ..Default::default()
        };

        let json = serde_json::to_string(&query).unwrap();
        assert!(json.contains("\"state\":\"opened\""));
        assert!(json.contains("\"scope\":\"assigned_to_me\""));
        assert!(json.contains("\"per_page\":50"));
        // author_username should not be present (None)
        assert!(!json.contains("author_username"));
    }

    #[test]
    fn test_bridge_job_deserializes_downstream_pipeline() {
        // Trimmed-down bridges endpoint payload (GET /pipelines/:id/bridges).
        let json = r#"{
            "id": 7100,
            "name": "Life",
            "stage": "triggers",
            "status": "success",
            "ref": "master",
            "created_at": "2026-06-11T10:00:00Z",
            "started_at": "2026-06-11T10:00:05Z",
            "finished_at": "2026-06-11T10:05:00Z",
            "duration": 295.0,
            "queued_duration": 2.0,
            "web_url": "https://gitlab.example.com/customers/life/webshop/-/jobs/7100",
            "allow_failure": false,
            "pipeline": { "id": 323692, "status": "success" },
            "downstream_pipeline": {
                "id": 323693,
                "project_id": 42,
                "status": "running",
                "ref": "master",
                "sha": "abc123",
                "web_url": "https://gitlab.example.com/customers/life/webshop/-/pipelines/323693"
            }
        }"#;
        let job: GitLabJob = serde_json::from_str(json).unwrap();
        assert!(!job.is_bridge, "is_bridge is set by core, not the API");
        let ds = job.downstream_pipeline.expect("downstream pipeline parsed");
        assert_eq!(ds.id, 323693);
        assert_eq!(ds.project_id, Some(42));
        assert_eq!(ds.status, "running");
        assert_eq!(ds.ref_name.as_deref(), Some("master"));
    }

    #[test]
    fn test_regular_job_deserializes_without_downstream_fields() {
        let json = r#"{
            "id": 7001,
            "name": "lint",
            "stage": "test",
            "status": "success",
            "created_at": "2026-06-11T10:00:00Z",
            "web_url": "https://gitlab.example.com/p/-/jobs/7001",
            "allow_failure": false
        }"#;
        let job: GitLabJob = serde_json::from_str(json).unwrap();
        assert!(!job.is_bridge);
        assert!(job.downstream_pipeline.is_none());
    }

    #[test]
    fn test_bridge_job_with_null_downstream_pipeline() {
        // Downstream creation can fail; the bridge still exists with null downstream.
        let json = r#"{
            "id": 7101,
            "name": "Docs",
            "stage": "triggers",
            "status": "failed",
            "created_at": "2026-06-11T10:00:00Z",
            "web_url": "https://gitlab.example.com/p/-/jobs/7101",
            "allow_failure": false,
            "downstream_pipeline": null
        }"#;
        let job: GitLabJob = serde_json::from_str(json).unwrap();
        assert!(job.downstream_pipeline.is_none());
    }

    #[test]
    fn test_build_mr_states_query_aliases_projects() {
        let groups = vec![
            ("group/proj-a", vec![12, 34]),
            ("group/sub/proj-b", vec![5]),
        ];
        let query = build_mr_states_query(&groups);

        assert!(query.contains("p0: project(fullPath: \"group/proj-a\")"));
        assert!(query.contains("iids: [\"12\", \"34\"]"));
        assert!(query.contains("p1: project(fullPath: \"group/sub/proj-b\")"));
        assert!(query.contains("iids: [\"5\"]"));
        assert!(query.contains("headPipeline { status }"));
    }

    #[test]
    fn test_build_blobs_query() {
        let paths = vec![
            "src/main.rs".to_string(),
            "path/with \"quotes\".txt".to_string(),
        ];
        let query = build_blobs_query("group/sub/proj", "abc123def", &paths);

        assert!(query.contains("project(fullPath: \"group/sub/proj\")"));
        assert!(query.contains("ref: \"abc123def\""));
        // Paths are JSON-escaped string literals.
        assert!(query.contains("\"src/main.rs\""));
        assert!(query.contains("\"path/with \\\"quotes\\\".txt\""));
        // Requests fields needed for the truncation guard.
        assert!(query.contains("path size rawTextBlob"));
    }

    #[test]
    fn parse_blob_node_returns_content_when_size_matches() {
        let node = serde_json::json!({"path": "a.txt", "size": "5", "rawTextBlob": "hello"});
        let (path, outcome) = parse_blob_node(&node).unwrap();
        assert_eq!(path, "a.txt");
        assert_eq!(outcome, BlobNodeResult::Content("hello".to_string()));
    }

    #[test]
    fn parse_blob_node_flags_binary_blobs() {
        let node = serde_json::json!({"path": "image.png", "size": "1024", "rawTextBlob": null});
        let (path, outcome) = parse_blob_node(&node).unwrap();
        assert_eq!(path, "image.png");
        assert_eq!(outcome, BlobNodeResult::Binary);
    }

    #[test]
    fn parse_blob_node_flags_size_mismatch() {
        // Simulates silent truncation: reported size doesn't match what came back.
        let node = serde_json::json!({"path": "a.txt", "size": "10", "rawTextBlob": "hello"});
        let (path, outcome) = parse_blob_node(&node).unwrap();
        assert_eq!(path, "a.txt");
        assert_eq!(
            outcome,
            BlobNodeResult::SizeMismatch {
                reported: 10,
                actual: 5
            }
        );
    }

    #[test]
    fn parse_blob_node_flags_unparseable_size() {
        let non_numeric = serde_json::json!({"path": "a.txt", "size": "not-a-number", "rawTextBlob": "hello"});
        let (_, outcome) = parse_blob_node(&non_numeric).unwrap();
        assert_eq!(outcome, BlobNodeResult::UnparseableSize);

        let missing = serde_json::json!({"path": "a.txt", "rawTextBlob": "hello"});
        let (_, outcome) = parse_blob_node(&missing).unwrap();
        assert_eq!(outcome, BlobNodeResult::UnparseableSize);
    }

    #[test]
    fn parse_blob_node_returns_none_without_path() {
        let node = serde_json::json!({"size": "5", "rawTextBlob": "hello"});
        assert!(parse_blob_node(&node).is_none());
    }

    #[test]
    fn test_parse_mr_state_node() {
        let node = serde_json::json!({
            "iid": "42",
            "approved": true,
            "approvalsRequired": 2,
            "approvalsLeft": 0,
            "approvedBy": { "nodes": [
                { "id": "gid://gitlab/User/7", "username": "alice", "name": "Alice", "avatarUrl": "/uploads/a.png" }
            ]},
            "headPipeline": { "status": "SUCCESS" }
        });

        let (iid, state) = parse_mr_state_node(&node).unwrap();
        assert_eq!(iid, 42);
        assert!(state.approvals.approved);
        assert_eq!(state.approvals.approvals_required, 2);
        assert_eq!(state.approvals.approvals_left, 0);
        assert_eq!(state.approvals.approved_by.len(), 1);
        assert_eq!(state.approvals.approved_by[0].user.id, 7);
        assert_eq!(state.approvals.approved_by[0].user.username, "alice");
        assert_eq!(state.head_pipeline_status.as_deref(), Some("success"));
    }

    #[test]
    fn test_parse_mr_state_node_nulls() {
        // CE instances and MRs without pipelines return nulls for these fields.
        let node = serde_json::json!({
            "iid": "9",
            "approved": false,
            "approvalsRequired": null,
            "approvalsLeft": null,
            "approvedBy": { "nodes": [] },
            "headPipeline": null
        });

        let (iid, state) = parse_mr_state_node(&node).unwrap();
        assert_eq!(iid, 9);
        assert!(!state.approvals.approved);
        assert_eq!(state.approvals.approvals_required, 0);
        assert!(state.approvals.approved_by.is_empty());
        assert!(state.head_pipeline_status.is_none());
    }

    #[test]
    fn changes_response_maps_nested_diff_refs_to_flat_version() {
        // `/changes` nests SHAs under `diff_refs` and names the file array
        // `changes`; verify it maps onto the flat `GitLabDiffVersion` shape.
        let body = serde_json::json!({
            "diff_refs": {
                "base_sha": "aaa",
                "head_sha": "bbb",
                "start_sha": "ccc"
            },
            "changes": [
                {
                    "old_path": "a.txt",
                    "new_path": "a.txt",
                    "new_file": false,
                    "renamed_file": false,
                    "deleted_file": false,
                    "diff": "@@ -1 +1 @@\n-x\n+y\n",
                    "a_mode": "100644",
                    "collapsed": false
                }
            ]
        });

        let resp: GitLabChangesResponse = serde_json::from_value(body).unwrap();
        let version = resp.into_diff_version();
        assert_eq!(version.base_commit_sha, "aaa");
        assert_eq!(version.head_commit_sha, "bbb");
        assert_eq!(version.start_commit_sha, "ccc");
        assert_eq!(version.diffs.len(), 1);
        assert_eq!(version.diffs[0].new_path, "a.txt");
    }

    #[test]
    fn changes_response_tolerates_null_diff_refs_for_empty_mr() {
        // Empty MRs (no commits) return `diff_refs: null` and no changes.
        let body = serde_json::json!({ "diff_refs": null });
        let resp: GitLabChangesResponse = serde_json::from_value(body).unwrap();
        let version = resp.into_diff_version();
        assert_eq!(version.base_commit_sha, "");
        assert_eq!(version.head_commit_sha, "");
        assert_eq!(version.start_commit_sha, "");
        assert!(version.diffs.is_empty());
    }

    #[test]
    fn parse_ci_build_id_extracts_trailing_number() {
        assert_eq!(parse_ci_build_id("gid://gitlab/Ci::Build/808382"), Some(808382));
        assert_eq!(parse_ci_build_id("gid://gitlab/CommitStatus/42"), Some(42));
        assert_eq!(parse_ci_build_id("not-a-gid"), None);
        assert_eq!(parse_ci_build_id("gid://gitlab/Ci::Build/"), None);
    }

    #[test]
    fn build_manual_flags_query_embeds_path_and_pipeline_gid() {
        let q = build_manual_flags_query("customers/normec/website", 324844);
        assert!(q.contains("project(fullPath: \"customers/normec/website\")"));
        assert!(q.contains("pipeline(id: \"gid://gitlab/Ci::Pipeline/324844\")"));
        assert!(q.contains("manualJob"));
    }

    #[test]
    fn parse_manual_flags_maps_job_id_to_manual_flag() {
        let data = serde_json::json!({
            "project": { "pipeline": { "jobs": { "nodes": [
                { "id": "gid://gitlab/Ci::Build/808382", "manualJob": true },
                { "id": "gid://gitlab/Ci::Build/808381", "manualJob": false }
            ]}}}
        });
        let flags = parse_manual_flags(&data);
        assert_eq!(flags.get(&808382), Some(&true));
        assert_eq!(flags.get(&808381), Some(&false));
        assert_eq!(flags.len(), 2);
    }

    #[test]
    fn parse_manual_flags_empty_on_missing_pipeline() {
        let data = serde_json::json!({ "project": { "pipeline": null } });
        assert!(parse_manual_flags(&data).is_empty());
    }

    #[cfg(test)]
    mod custom_filter_query_tests {
        use super::*;
        use crate::models::CustomMrFilter;

        fn filter() -> CustomMrFilter {
            CustomMrFilter {
                instance_id: 1,
                enabled: true,
                draft: Some("no".to_string()),
                author_username: None,
                not_author_username: Some("renovate-bot".to_string()),
                labels: Some("magento,backend".to_string()),
                updated_at: 0,
            }
        }

        #[test]
        fn from_custom_filter_maps_all_knobs() {
            let q = MergeRequestsQuery::from_custom_filter(&filter());
            assert_eq!(q.state.as_deref(), Some("opened"), "state is fixed to opened");
            assert_eq!(q.scope.as_deref(), Some("all"), "scope is fixed to all");
            assert_eq!(q.per_page, Some(100));
            assert_eq!(q.draft.as_deref(), Some("no"));
            assert_eq!(q.author_username, None);
            assert_eq!(q.not_author_username.as_deref(), Some("renovate-bot"));
            assert_eq!(q.labels.as_deref(), Some("magento,backend"));
            assert_eq!(q.reviewer_username, None, "custom scope must not be reviewer-bound");
        }

        #[test]
        fn from_custom_filter_omits_unset_knobs() {
            let mut f = filter();
            f.draft = None;
            f.not_author_username = None;
            f.labels = None;
            let q = MergeRequestsQuery::from_custom_filter(&f);
            assert_eq!(q.draft, None);
            assert_eq!(q.not_author_username, None);
            assert_eq!(q.labels, None);
        }

        #[test]
        fn labels_param_serializes_without_rename() {
            let q = MergeRequestsQuery {
                labels: Some("magento".to_string()),
                ..Default::default()
            };
            let json = serde_json::to_string(&q).unwrap();
            assert!(json.contains("\"labels\":\"magento\""), "got: {json}");
        }
    }
}
