//! Sync processor for pushing local actions to GitLab.
//!
//! Takes actions from the sync queue and executes them against the GitLab API.
//! Handles retries, error logging, and status updates.
//!
//! # Conflict Handling
//!
//! When an MR is merged, closed, or deleted on GitLab while local actions are pending,
//! the sync processor detects these conflicts and discards the stale actions instead
//! of retrying them indefinitely.

use crate::db::pool::DbPool;
use crate::error::AppError;
use crate::models::sync_action::{ActionType, SyncAction};
use crate::services::gitlab_client::GitLabClient;
use crate::services::sync_queue::{
    self, DeleteCommentPayload, EditCommentPayload, ReplyPayload, ResolvePayload,
};
use serde::Deserialize;
use std::time::{SystemTime, UNIX_EPOCH};

/// Extended comment payload with SHA information for inline comments.
#[derive(Debug, Clone, Deserialize)]
pub struct CommentPayloadWithSha {
    pub project_id: i64,
    pub mr_iid: i64,
    pub body: String,
    #[serde(default)]
    pub file_path: Option<String>,
    #[serde(default)]
    pub old_line: Option<i64>,
    #[serde(default)]
    pub new_line: Option<i64>,
    /// Base SHA for inline comments
    #[serde(default)]
    pub base_sha: Option<String>,
    /// Head SHA for inline comments
    #[serde(default)]
    pub head_sha: Option<String>,
    /// Start SHA for inline comments
    #[serde(default)]
    pub start_sha: Option<String>,
    /// GitLab `position[line_range]` for multi-line comments.
    #[serde(default)]
    pub line_range: Option<serde_json::Value>,
}

/// Result of processing a single action.
#[derive(Debug)]
pub struct ProcessResult {
    /// The action that was processed.
    pub action: SyncAction,
    /// Whether the action was successfully synced.
    pub success: bool,
    /// Error message if failed.
    pub error: Option<String>,
    /// Duration of the operation in milliseconds.
    pub duration_ms: i64,
    /// Whether the action was discarded due to MR conflict.
    pub discarded: bool,
}

/// Reason for discarding an action.
#[derive(Debug, Clone)]
pub enum DiscardReason {
    /// MR was not found (deleted)
    MrNotFound,
    /// MR is merged/closed and action is not allowed
    MrNotActionable,
    /// Comment position no longer exists (line deleted)
    PositionInvalid,
}

impl DiscardReason {
    /// Get a human-readable description of the discard reason.
    pub fn message(&self) -> &'static str {
        match self {
            Self::MrNotFound => "MR was deleted or not accessible",
            Self::MrNotActionable => "MR was merged or closed",
            Self::PositionInvalid => "Comment position no longer exists (line was deleted)",
        }
    }
}

/// Check if an error indicates the MR is stale/not actionable.
///
/// Returns Some(DiscardReason) if the action should be discarded, None if it should be retried.
fn check_stale_mr_error(error: &AppError) -> Option<DiscardReason> {
    match error {
        AppError::GitLabApi {
            status_code: Some(status),
            message,
            ..
        } => {
            match *status {
                // 404 Not Found - MR was deleted
                404 => Some(DiscardReason::MrNotFound),
                // 405 Method Not Allowed - MR is in a state that doesn't allow the action
                // GitLab returns 405 when trying to approve a merged/closed MR
                405 => Some(DiscardReason::MrNotActionable),
                // 403 Forbidden with specific messages can indicate stale state
                403 => {
                    let msg_lower = message.to_lowercase();
                    if msg_lower.contains("merged") || msg_lower.contains("closed") {
                        Some(DiscardReason::MrNotActionable)
                    } else {
                        None // Could be a permissions issue, should retry
                    }
                }
                // 400 Bad Request for inline comments can indicate position is invalid
                400 => {
                    let msg_lower = message.to_lowercase();
                    if msg_lower.contains("position")
                        || msg_lower.contains("line")
                        || msg_lower.contains("outdated")
                    {
                        Some(DiscardReason::PositionInvalid)
                    } else {
                        None
                    }
                }
                _ => None,
            }
        }
        AppError::NotFound { .. } => Some(DiscardReason::MrNotFound),
        _ => None,
    }
}

/// Get the current Unix timestamp.
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Process a single sync action.
///
/// # Arguments
/// * `client` - GitLab API client
/// * `pool` - Database connection pool
/// * `action_id` - The pending action to process
///
/// # Returns
/// ProcessResult with success status, error details, and discard status, or
/// `None` when there is nothing to report: the action was overtaken by a newer
/// one for the same thing, or its comment was deleted
///
/// # Conflict Handling
///
/// When the GitLab API returns errors indicating the MR is stale (merged, closed,
/// deleted, or comment position no longer exists), the action is discarded instead
/// of being marked for retry. This prevents endless retry loops for actions that
/// can never succeed.
pub async fn process_action(
    client: &GitLabClient,
    pool: &DbPool,
    action_id: i64,
) -> Option<ProcessResult> {
    if let Err(e) = sync_queue::drop_obsolete_actions(pool).await {
        log::warn!("Failed to drop obsolete actions: {}", e);
        return None; // Still pending: better late than undoing something newer
    }

    // Mark as syncing
    let action = match sync_queue::claim_action(pool, action_id).await {
        Ok(action) => action?,
        Err(e) => {
            log::warn!("Failed to mark action {} as syncing: {}", action_id, e);
            return None; // Still pending
        }
    };

    let result = send_action(client, pool, &action).await;

    // Something newer may have come in while this one was failing
    if !result.success
        && sync_queue::drop_obsolete_actions(pool).await.is_ok()
        && matches!(sync_queue::action_exists(pool, action_id).await, Ok(false))
    {
        return None;
    }

    Some(result)
}

/// Send a claimed action to GitLab and record the outcome.
async fn send_action(client: &GitLabClient, pool: &DbPool, action: &SyncAction) -> ProcessResult {
    let start = now();

    // Execute the action. Creating a comment gives the id of the new note.
    let result = match action.action_type_enum() {
        ActionType::Approve => process_approval(client, action).await.map(|()| None),
        ActionType::Comment => process_comment(client, action).await,
        ActionType::Reply => process_reply(client, action).await,
        ActionType::Resolve => process_resolve(client, action, true).await.map(|()| None),
        ActionType::Unresolve => process_resolve(client, action, false).await.map(|()| None),
        ActionType::DeleteComment => process_delete_comment(client, action).await.map(|()| None),
        ActionType::EditComment => process_edit_comment(client, action).await.map(|()| None),
    };

    let duration_ms = now() - start;

    match result {
        Ok(note_id) => {
            // Mark as synced
            let marked = match action.action_type_enum() {
                ActionType::Comment | ActionType::Reply => {
                    sync_queue::mark_create_synced(pool, action, note_id).await
                }
                _ => sync_queue::mark_synced(pool, action.id).await,
            };
            if let Err(e) = marked {
                return ProcessResult {
                    action: action.clone(),
                    success: false,
                    error: Some(format!(
                        "Action succeeded but failed to mark as synced: {}",
                        e
                    )),
                    duration_ms,
                    discarded: false,
                };
            }
            ProcessResult {
                action: action.clone(),
                success: true,
                error: None,
                duration_ms,
                discarded: false,
            }
        }
        Err(e) => {
            // Check if this error indicates a stale MR that should be discarded
            if let Some(discard_reason) = check_stale_mr_error(&e) {
                let reason_msg = discard_reason.message();
                log::info!(
                    "Discarding action {} (type: {}) for MR {}: {}",
                    action.id,
                    action.action_type,
                    action.mr_id,
                    reason_msg
                );

                // Mark as discarded instead of failed
                if let Err(mark_err) = sync_queue::mark_discarded(pool, action.id, reason_msg).await
                {
                    return ProcessResult {
                        action: action.clone(),
                        success: false,
                        error: Some(format!(
                            "Action should be discarded ({}) but failed to update status: {}",
                            reason_msg, mark_err
                        )),
                        duration_ms,
                        discarded: false,
                    };
                }

                return ProcessResult {
                    action: action.clone(),
                    success: false,
                    error: Some(reason_msg.to_string()),
                    duration_ms,
                    discarded: true,
                };
            }

            // Regular failure - mark as failed for retry
            let error_msg = e.to_string();
            if let Err(mark_err) = sync_queue::mark_failed(pool, action.id, &error_msg).await {
                return ProcessResult {
                    action: action.clone(),
                    success: false,
                    error: Some(format!(
                        "Action failed ({}) and failed to update status: {}",
                        error_msg, mark_err
                    )),
                    duration_ms,
                    discarded: false,
                };
            }
            ProcessResult {
                action: action.clone(),
                success: false,
                error: Some(error_msg),
                duration_ms,
                discarded: false,
            }
        }
    }
}

/// Extended approval payload that can include action type.
#[derive(Debug, Clone, Deserialize)]
struct ApprovalPayloadExt {
    pub project_id: i64,
    pub mr_iid: i64,
    #[serde(default)]
    pub action: Option<String>,
}

/// Process an approval action (approve or unapprove).
async fn process_approval(client: &GitLabClient, action: &SyncAction) -> Result<(), AppError> {
    let payload: ApprovalPayloadExt = serde_json::from_str(&action.payload)?;
    let approve = payload.action.as_deref() != Some("unapprove");

    let result = if approve {
        client
            .approve_merge_request(payload.project_id, payload.mr_iid)
            .await
    } else {
        client
            .unapprove_merge_request(payload.project_id, payload.mr_iid)
            .await
    };

    // GitLab answers 401 when you already approved and 404 when you hadn't,
    // which happens when the opposite action in between was dropped as obsolete.
    if let Err(AppError::GitLabApi { status_code: Some(401 | 404), .. }) = &result {
        let approvals = client.get_mr_approvals(payload.project_id, payload.mr_iid).await;
        if approvals.is_ok_and(|a| a.user_has_approved == Some(approve)) {
            return Ok(());
        }
    }

    result
}

/// Process a comment action (general or inline). Returns the id of the created note.
async fn process_comment(
    client: &GitLabClient,
    action: &SyncAction,
) -> Result<Option<i64>, AppError> {
    // Try parsing as extended payload first (with SHA info for inline comments)
    let payload: CommentPayloadWithSha = serde_json::from_str(&action.payload)?;

    if let Some(file_path) = &payload.file_path {
        // Inline comment - requires SHA info
        let base_sha = payload
            .base_sha
            .as_ref()
            .ok_or_else(|| AppError::invalid_input("Inline comment requires base_sha"))?;
        let head_sha = payload
            .head_sha
            .as_ref()
            .ok_or_else(|| AppError::invalid_input("Inline comment requires head_sha"))?;
        let start_sha = payload
            .start_sha
            .as_ref()
            .ok_or_else(|| AppError::invalid_input("Inline comment requires start_sha"))?;

        let discussion = client
            .add_inline_comment(
                payload.project_id,
                payload.mr_iid,
                &payload.body,
                file_path,
                payload.old_line,
                payload.new_line,
                base_sha,
                head_sha,
                start_sha,
                payload.line_range.as_ref(),
            )
            .await?;
        Ok(discussion.notes.first().map(|note| note.id))
    } else {
        // General comment
        let note = client
            .add_comment(payload.project_id, payload.mr_iid, &payload.body)
            .await?;
        Ok(Some(note.id))
    }
}

/// Process a reply action. Returns the id of the created note.
async fn process_reply(
    client: &GitLabClient,
    action: &SyncAction,
) -> Result<Option<i64>, AppError> {
    let payload: ReplyPayload = serde_json::from_str(&action.payload)?;

    let note = client
        .reply_to_discussion(
            payload.project_id,
            payload.mr_iid,
            &payload.discussion_id,
            &payload.body,
        )
        .await?;

    Ok(Some(note.id))
}

/// Process a resolve/unresolve action.
async fn process_resolve(
    client: &GitLabClient,
    action: &SyncAction,
    resolved: bool,
) -> Result<(), AppError> {
    let payload: ResolvePayload = serde_json::from_str(&action.payload)?;

    client
        .resolve_discussion(
            payload.project_id,
            payload.mr_iid,
            &payload.discussion_id,
            resolved,
        )
        .await
}

/// Process a delete comment action.
async fn process_delete_comment(
    client: &GitLabClient,
    action: &SyncAction,
) -> Result<(), AppError> {
    let payload: DeleteCommentPayload = serde_json::from_str(&action.payload)?;

    client
        .delete_note(payload.project_id, payload.mr_iid, payload.note_id)
        .await
}

/// Process an edit comment action.
async fn process_edit_comment(
    client: &GitLabClient,
    action: &SyncAction,
) -> Result<(), AppError> {
    let payload: EditCommentPayload = serde_json::from_str(&action.payload)?;

    client
        .update_note(payload.project_id, payload.mr_iid, payload.note_id, &payload.body)
        .await
}

/// Process all pending actions from the queue.
///
/// # Arguments
/// * `client` - GitLab API client
/// * `pool` - Database connection pool
///
/// # Returns
/// Vector of results for each processed action
pub async fn process_pending_actions(
    client: &GitLabClient,
    pool: &DbPool,
) -> Result<Vec<ProcessResult>, AppError> {
    let pending = sync_queue::get_pending_actions(pool).await?;
    let mut results = Vec::with_capacity(pending.len());

    for action in &pending {
        results.extend(process_action(client, pool, action.id).await);
    }

    Ok(results)
}

/// Process all retryable failed actions.
///
/// # Arguments
/// * `client` - GitLab API client
/// * `pool` - Database connection pool
///
/// # Returns
/// Vector of results for each retried action
pub async fn retry_failed_actions(
    client: &GitLabClient,
    pool: &DbPool,
) -> Result<Vec<ProcessResult>, AppError> {
    let retryable = sync_queue::get_retryable_actions(pool).await?;
    let mut results = Vec::with_capacity(retryable.len());

    for action in &retryable {
        // Reset to pending first
        if let Err(e) = sync_queue::retry_action(pool, action.id).await {
            log::warn!("Failed to reset action {} for retry: {}", action.id, e);
            continue;
        }

        // Then process
        results.extend(process_action(client, pool, action.id).await);
    }

    Ok(results)
}

/// A GitLab that answers one request at a time, so tests can do things while a
/// request is in flight.
#[cfg(test)]
pub(crate) mod test_gitlab {
    use crate::db::pool::DbPool;
    use crate::services::gitlab_client::{GitLabClient, GitLabClientConfig};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    pub struct TestGitLab(TcpListener);

    impl TestGitLab {
        pub async fn start() -> (Self, GitLabClient) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = GitLabClient::new(GitLabClientConfig {
                base_url: format!("http://{}", listener.local_addr().unwrap()),
                token: "t".to_string(),
                timeout_secs: 5,
            })
            .unwrap();
            (Self(listener), client)
        }

        /// Wait for a request; returns its raw text and where to reply.
        pub async fn receive(&self) -> (String, TcpStream) {
            let (mut stream, _) = self.0.accept().await.unwrap();
            let mut raw = Vec::new();
            loop {
                let mut chunk = [0; 4096];
                let n = stream.read(&mut chunk).await.unwrap();
                raw.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&raw).to_string();
                let Some((head, body)) = text.split_once("\r\n\r\n") else { continue };
                let length = head
                    .lines()
                    .find_map(|l| l.to_lowercase().strip_prefix("content-length: ")?.parse().ok())
                    .unwrap_or(0);
                if n == 0 || body.len() >= length {
                    return (text, stream);
                }
            }
        }

        pub async fn reply(mut stream: TcpStream, status: u16, body: &str) {
            let response = format!(
                "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    }

    pub fn note_json(id: i64) -> String {
        serde_json::json!({
            "id": id, "body": "", "author": { "id": 1, "username": "me", "name": "me" },
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
            "system": false, "resolvable": true,
        })
        .to_string()
    }

    /// A database with MR 1 (project 1, iid 1) in it.
    pub async fn db_with_mr() -> (tempfile::TempDir, DbPool) {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::initialize(&dir.path().join("test.db")).await.unwrap();
        for sql in [
            "INSERT INTO gitlab_instances (id, url, name, created_at) VALUES (1, 'https://gitlab.com', 'GitLab', 0)",
            "INSERT INTO merge_requests (id, instance_id, iid, project_id, title, author_username, source_branch, target_branch, state, web_url, created_at, updated_at, cached_at)
             VALUES (1, 1, 1, 1, 't', 'x', 'f', 'm', 'opened', 'u', 0, 0, 0)",
        ] {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }
        (dir, pool)
    }
}

#[cfg(test)]
mod tests {
    use super::test_gitlab::{db_with_mr, note_json, TestGitLab};
    use super::*;
    use crate::services::sync_queue::EnqueueInput;
    use crate::services::sync_queue::{ApprovalPayload, CommentPayload};

    #[test]
    fn test_parse_approval_payload() {
        let json = r#"{"project_id": 1, "mr_iid": 42}"#;
        let payload: ApprovalPayload = serde_json::from_str(json).unwrap();
        assert_eq!(payload.project_id, 1);
        assert_eq!(payload.mr_iid, 42);
    }

    #[test]
    fn test_parse_comment_payload() {
        let json = r#"{"project_id": 1, "mr_iid": 42, "body": "LGTM"}"#;
        let payload: CommentPayload = serde_json::from_str(json).unwrap();
        assert_eq!(payload.project_id, 1);
        assert_eq!(payload.mr_iid, 42);
        assert_eq!(payload.body, "LGTM");
        assert!(payload.file_path.is_none());
    }

    #[test]
    fn test_parse_inline_comment_payload() {
        let json = r#"{
            "project_id": 1,
            "mr_iid": 42,
            "body": "Consider refactoring this",
            "file_path": "src/main.rs",
            "new_line": 10,
            "base_sha": "abc123",
            "head_sha": "def456",
            "start_sha": "ghi789"
        }"#;
        let payload: CommentPayloadWithSha = serde_json::from_str(json).unwrap();
        assert_eq!(payload.project_id, 1);
        assert_eq!(payload.file_path, Some("src/main.rs".to_string()));
        assert_eq!(payload.new_line, Some(10));
        assert_eq!(payload.base_sha, Some("abc123".to_string()));
    }

    #[test]
    fn test_parse_reply_payload() {
        let json = r#"{
            "project_id": 1,
            "mr_iid": 42,
            "discussion_id": "abc123",
            "body": "Thanks for the feedback"
        }"#;
        let payload: ReplyPayload = serde_json::from_str(json).unwrap();
        assert_eq!(payload.discussion_id, "abc123");
        assert_eq!(payload.body, "Thanks for the feedback");
    }

    #[test]
    fn test_parse_resolve_payload() {
        let json = r#"{
            "project_id": 1,
            "mr_iid": 42,
            "discussion_id": "abc123"
        }"#;
        let payload: ResolvePayload = serde_json::from_str(json).unwrap();
        assert_eq!(payload.discussion_id, "abc123");
    }

    // Tests for conflict detection

    #[test]
    fn test_check_stale_mr_error_404_not_found() {
        let error =
            AppError::gitlab_api_full("Resource not found", 404, "/api/v4/merge_requests/1");
        let result = check_stale_mr_error(&error);
        assert!(result.is_some());
        assert!(matches!(result.unwrap(), DiscardReason::MrNotFound));
    }

    #[test]
    fn test_check_stale_mr_error_405_method_not_allowed() {
        let error = AppError::gitlab_api_full(
            "Method not allowed",
            405,
            "/api/v4/merge_requests/1/approve",
        );
        let result = check_stale_mr_error(&error);
        assert!(result.is_some());
        assert!(matches!(result.unwrap(), DiscardReason::MrNotActionable));
    }

    #[test]
    fn test_check_stale_mr_error_403_merged() {
        let error = AppError::gitlab_api_full(
            "Cannot approve: MR is already merged",
            403,
            "/api/v4/merge_requests/1/approve",
        );
        let result = check_stale_mr_error(&error);
        assert!(result.is_some());
        assert!(matches!(result.unwrap(), DiscardReason::MrNotActionable));
    }

    #[test]
    fn test_check_stale_mr_error_403_closed() {
        let error = AppError::gitlab_api_full(
            "Cannot approve: MR is closed",
            403,
            "/api/v4/merge_requests/1/approve",
        );
        let result = check_stale_mr_error(&error);
        assert!(result.is_some());
        assert!(matches!(result.unwrap(), DiscardReason::MrNotActionable));
    }

    #[test]
    fn test_check_stale_mr_error_403_permission_denied() {
        // Regular permission denied should not be discarded - could be a temporary issue
        let error = AppError::gitlab_api_full("Access denied", 403, "/api/v4/merge_requests/1");
        let result = check_stale_mr_error(&error);
        assert!(result.is_none());
    }

    #[test]
    fn test_check_stale_mr_error_400_position_invalid() {
        let error = AppError::gitlab_api_full(
            "Position is outdated",
            400,
            "/api/v4/merge_requests/1/discussions",
        );
        let result = check_stale_mr_error(&error);
        assert!(result.is_some());
        assert!(matches!(result.unwrap(), DiscardReason::PositionInvalid));
    }

    #[test]
    fn test_check_stale_mr_error_400_line_deleted() {
        let error = AppError::gitlab_api_full(
            "Line no longer exists",
            400,
            "/api/v4/merge_requests/1/discussions",
        );
        let result = check_stale_mr_error(&error);
        assert!(result.is_some());
        assert!(matches!(result.unwrap(), DiscardReason::PositionInvalid));
    }

    #[test]
    fn test_check_stale_mr_error_400_other() {
        // Regular 400 error without position/line keywords should be retried
        let error = AppError::gitlab_api_full("Invalid request", 400, "/api/v4/merge_requests/1");
        let result = check_stale_mr_error(&error);
        assert!(result.is_none());
    }

    #[test]
    fn test_check_stale_mr_error_network_error() {
        // Network errors should be retried
        let error = AppError::network("Connection refused");
        let result = check_stale_mr_error(&error);
        assert!(result.is_none());
    }

    #[test]
    fn test_check_stale_mr_error_500() {
        // Server errors should be retried
        let error =
            AppError::gitlab_api_full("Internal server error", 500, "/api/v4/merge_requests/1");
        let result = check_stale_mr_error(&error);
        assert!(result.is_none());
    }

    #[test]
    fn test_check_stale_mr_error_not_found_variant() {
        let error = AppError::not_found("MergeRequest");
        let result = check_stale_mr_error(&error);
        assert!(result.is_some());
        assert!(matches!(result.unwrap(), DiscardReason::MrNotFound));
    }

    #[test]
    fn test_discard_reason_messages() {
        assert!(!DiscardReason::MrNotFound.message().is_empty());
        assert!(!DiscardReason::MrNotActionable.message().is_empty());
        assert!(!DiscardReason::PositionInvalid.message().is_empty());
    }

    async fn enqueue(pool: &DbPool, action_type: ActionType, payload: serde_json::Value) -> i64 {
        let input = EnqueueInput {
            mr_id: 1,
            action_type,
            payload: payload.to_string(),
            local_reference_id: None,
        };
        sync_queue::enqueue_action(pool, input).await.unwrap().id
    }

    #[tokio::test]
    async fn test_failure_is_not_reported_once_overtaken() {
        let (_dir, pool) = db_with_mr().await;
        let (gitlab, client) = TestGitLab::start().await;
        let thread = serde_json::json!({ "project_id": 1, "mr_iid": 1, "discussion_id": "d" });
        let resolve = enqueue(&pool, ActionType::Resolve, thread.clone()).await;

        // The thread is reopened while resolving it fails.
        let (result, unresolve) = tokio::join!(process_action(&client, &pool, resolve), async {
            let (_, stream) = gitlab.receive().await;
            let unresolve = enqueue(&pool, ActionType::Unresolve, thread).await;
            TestGitLab::reply(stream, 500, "{}").await;
            unresolve
        });
        assert!(result.is_none(), "{result:?}");

        let pending = sync_queue::get_pending_actions(&pool).await.unwrap();
        assert_eq!(pending.iter().map(|a| a.id).collect::<Vec<_>>(), [unresolve]);
    }

    #[tokio::test]
    async fn test_approving_twice_succeeds() {
        // (what GitLab says about the user's approval, does the action succeed)
        for (approved, success) in [(true, true), (false, false)] {
            let (_dir, pool) = db_with_mr().await;
            let (gitlab, client) = TestGitLab::start().await;
            let ids = serde_json::json!({ "project_id": 1, "mr_iid": 1 });
            let approve = enqueue(&pool, ActionType::Approve, ids).await;

            let (result, ()) = tokio::join!(process_action(&client, &pool, approve), async {
                let (_, stream) = gitlab.receive().await;
                TestGitLab::reply(stream, 401, r#"{"message":"401 Unauthorized"}"#).await;
                let (request, stream) = gitlab.receive().await;
                assert!(request.starts_with("GET /api/v4/projects/1/merge_requests/1/approvals"));
                let approvals = serde_json::json!({
                    "approved": true, "approvals_required": 0, "approvals_left": 0,
                    "approved_by": [], "user_has_approved": approved,
                });
                TestGitLab::reply(stream, 200, &approvals.to_string()).await;
            });
            assert_eq!(result.unwrap().success, success);
        }
    }

    #[tokio::test]
    async fn test_inline_comment_remembers_its_note() {
        let (_dir, pool) = db_with_mr().await;
        let (gitlab, client) = TestGitLab::start().await;
        let payload = serde_json::json!({
            "project_id": 1, "mr_iid": 1, "body": "b", "file_path": "f", "new_line": 1,
            "base_sha": "a", "head_sha": "b", "start_sha": "c",
        });
        let create = enqueue(&pool, ActionType::Comment, payload).await;

        let (result, ()) = tokio::join!(process_action(&client, &pool, create), async {
            let (_, stream) = gitlab.receive().await;
            let discussion = format!(r#"{{"id":"d","notes":[{}]}}"#, note_json(500));
            TestGitLab::reply(stream, 201, &discussion).await;
        });
        assert!(result.unwrap().success);

        let note_id: i64 = sqlx::query_scalar("SELECT json_extract(payload, '$.note_id') FROM sync_queue")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(note_id, 500);
    }
}
