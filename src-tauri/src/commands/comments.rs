//! Comment commands for reading and creating comments.
//!
//! These commands handle both cached comments and local (pending sync) comments.
//! New comments are inserted optimistically into the local database and queued for sync.

use crate::db::pool::DbPool;
use crate::error::AppError;
use crate::models::sync_action::ActionType;
use crate::models::Comment;
use crate::services::sync_engine::SyncHandle;
use crate::services::sync_queue::{
    self, delete_comment_input, edit_comment_input, EnqueueInput, ReplyPayload, ResolvePayload,
};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::State;

/// Response for get_comments command.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommentResponse {
    pub id: i64,
    pub mr_id: i64,
    pub discussion_id: Option<String>,
    pub parent_id: Option<i64>,
    pub author_username: String,
    pub body: String,
    pub file_path: Option<String>,
    pub old_line: Option<i64>,
    pub new_line: Option<i64>,
    pub line_type: Option<String>,
    pub resolved: bool,
    pub resolvable: bool,
    pub system: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub is_local: bool,
    /// Sync status: 'synced', 'pending', or 'failed'
    pub sync_status: String,
}

/// Get the current Unix timestamp.
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Convert a list of Comments to CommentResponses, resolving sync status for local comments.
async fn to_comment_responses(
    pool: &DbPool,
    comments: Vec<Comment>,
) -> Result<Vec<CommentResponse>, AppError> {
    let mut responses = Vec::with_capacity(comments.len());
    for comment in comments {
        let sync_status = if comment.is_local {
            get_comment_sync_status(pool, comment.id).await?
        } else {
            "synced".to_string()
        };

        responses.push(CommentResponse {
            id: comment.id,
            mr_id: comment.mr_id,
            discussion_id: comment.discussion_id,
            parent_id: comment.parent_id,
            author_username: comment.author_username,
            body: comment.body,
            file_path: comment.file_path,
            old_line: comment.old_line,
            new_line: comment.new_line,
            line_type: comment.line_type,
            resolved: comment.resolved,
            resolvable: comment.resolvable,
            system: comment.system,
            created_at: comment.created_at,
            updated_at: comment.updated_at,
            is_local: comment.is_local,
            sync_status,
        });
    }
    Ok(responses)
}

/// Atomic counter to guarantee uniqueness even within the same millisecond.
static LOCAL_ID_COUNTER: AtomicI64 = AtomicI64::new(0);

/// Generate a unique negative ID for local comments (to avoid conflicts with GitLab IDs).
///
/// Uses millisecond-precision timestamp combined with an atomic counter to prevent
/// collisions when multiple comments are created rapidly within the same millisecond.
fn generate_local_id() -> i64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let seq = LOCAL_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    // Combine: shift millis left by 16 bits to leave room for the counter.
    // This gives ~65k unique IDs per millisecond before any risk of overlap,
    // and the result stays well within i64 range for decades.
    -(millis * 65536 + (seq & 0xFFFF))
}

/// Get all comments for a merge request.
///
/// Returns both cached GitLab comments and local (pending sync) comments.
/// Comments are ordered by creation time.
///
/// # Arguments
/// * `mr_id` - Merge request ID
///
/// # Returns
/// Array of comments with sync status
#[tauri::command]
pub async fn get_comments(
    pool: State<'_, DbPool>,
    mr_id: i64,
) -> Result<Vec<CommentResponse>, AppError> {
    let comments = sqlx::query_as::<_, Comment>(
        r#"
        SELECT id, mr_id, discussion_id, parent_id, author_username, body,
               file_path, old_line, new_line, line_type, resolved, resolvable,
               system, created_at, updated_at, cached_at, is_local
        FROM comments
        WHERE mr_id = ?
        ORDER BY created_at ASC
        "#,
    )
    .bind(mr_id)
    .fetch_all(pool.inner())
    .await?;

    to_comment_responses(pool.inner(), comments).await
}

/// Get sync status for a local comment from the sync queue.
async fn get_comment_sync_status(pool: &DbPool, comment_id: i64) -> Result<String, AppError> {
    let row = sqlx::query(
        "SELECT status FROM sync_queue WHERE local_reference_id = ? ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(comment_id)
    .fetch_optional(pool)
    .await?;

    Ok(row
        .map(|r| {
            let status: String = r.get("status");
            status
        })
        .unwrap_or_else(|| "pending".to_string()))
}

/// MR info needed for comment operations, looked up from DB.
struct MrInfo {
    project_id: i64,
    iid: i64,
    instance_id: i64,
}

/// Look up project_id, iid, and instance_id for a merge request.
async fn get_mr_info(pool: &DbPool, mr_id: i64) -> Result<MrInfo, AppError> {
    let row = sqlx::query("SELECT project_id, iid, instance_id FROM merge_requests WHERE id = ?")
        .bind(mr_id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| AppError::not_found_with_id("MergeRequest", mr_id.to_string()))?;

    Ok(MrInfo {
        project_id: row.get("project_id"),
        iid: row.get("iid"),
        instance_id: row.get("instance_id"),
    })
}

/// Look up the other side's line number for a context line comment.
async fn resolve_context_line_numbers(
    pool: &DbPool,
    mr_id: i64,
    file_path: &str,
    known_line: i64,
    is_old_side: bool,
) -> Result<(i64, i64), AppError> {
    let row = sqlx::query(
        "SELECT diff_content FROM diff_files WHERE mr_id = ? AND new_path = ?",
    )
    .bind(mr_id)
    .bind(file_path)
    .fetch_optional(pool)
    .await?;

    if let Some(row) = row {
        let diff_content: Option<String> = row.get("diff_content");
        if let Some(diff) = diff_content {
            if let Some(pair) = crate::core::comments::resolve_context_lines(&diff, known_line, is_old_side) {
                return Ok(pair);
            }
        }
    }

    // Fallback: use the same line for both (may fail for files with many changes)
    Ok((known_line, known_line))
}

/// Look up diff refs (base_sha, head_sha, start_sha) for a merge request.
async fn get_diff_shas(pool: &DbPool, mr_id: i64) -> Result<(String, String, String), AppError> {
    let row = sqlx::query("SELECT base_sha, head_sha, start_sha FROM diffs WHERE mr_id = ?")
        .bind(mr_id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| AppError::not_found_with_id("Diff", mr_id.to_string()))?;

    Ok((
        row.get("base_sha"),
        row.get("head_sha"),
        row.get("start_sha"),
    ))
}

/// Get the authenticated username for the instance associated with an MR.
async fn get_authenticated_username(pool: &DbPool, instance_id: i64) -> Result<String, AppError> {
    let row = sqlx::query("SELECT authenticated_username FROM gitlab_instances WHERE id = ?")
        .bind(instance_id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| AppError::not_found_with_id("GitLabInstance", instance_id.to_string()))?;

    let username: Option<String> = row.get("authenticated_username");
    Ok(username.unwrap_or_else(|| "You".to_string()))
}

/// Input for add_comment command.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddCommentInput {
    /// Merge request ID (local database ID).
    pub mr_id: i64,
    /// Comment body.
    pub body: String,
    /// File path for inline comments.
    pub file_path: Option<String>,
    /// Line in old version.
    pub old_line: Option<i64>,
    /// Line in new version.
    pub new_line: Option<i64>,
    /// When true, this is an unchanged (context) line — resolve the other side's
    /// line number from the stored diff.
    #[serde(default)]
    pub is_context_line: bool,
    /// First line of a multi-line comment; the comment itself sits on
    /// `old_line`/`new_line`, the last line of the range.
    #[serde(default)]
    pub line_range_start: Option<LineRangeStartInput>,
}

/// Where a multi-line comment starts.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LineRangeStartInput {
    /// `"old"` or `"new"`.
    pub side: String,
    pub line: i64,
}

/// Build GitLab's `line_range` from the cached diff. `None` (a single-line
/// comment on the end line) when the diff or either line can't be found.
async fn resolve_line_range(
    pool: &DbPool,
    mr_id: i64,
    file_path: &str,
    start: &LineRangeStartInput,
    end: (i64, bool),
) -> Result<Option<serde_json::Value>, AppError> {
    let diff: Option<String> = sqlx::query_scalar(
        "SELECT diff_content FROM diff_files WHERE mr_id = ? AND new_path = ?",
    )
    .bind(mr_id)
    .bind(file_path)
    .fetch_optional(pool)
    .await?
    .flatten();
    Ok(diff.and_then(|diff| {
        crate::core::comments::build_line_range(
            &diff,
            file_path,
            (start.line, start.side == "old"),
            end,
        )
    }))
}

/// Add a new comment to a merge request.
///
/// The comment is inserted immediately into the local database (optimistic update)
/// and queued for synchronization to GitLab. MR details (project_id, iid, SHAs)
/// are looked up from the database automatically.
///
/// # Arguments
/// * `input` - Comment details (mr_id, body, optional position)
///
/// # Returns
/// The created comment with pending sync status
#[tauri::command]
pub async fn add_comment(
    pool: State<'_, DbPool>,
    sync_handle: State<'_, SyncHandle>,
    input: AddCommentInput,
) -> Result<CommentResponse, AppError> {
    // Look up MR info from database
    let mr_info = get_mr_info(pool.inner(), input.mr_id).await?;

    // Look up diff SHAs for inline comments
    let (base_sha, head_sha, start_sha) = if input.file_path.is_some() {
        let shas = get_diff_shas(pool.inner(), input.mr_id).await?;
        (Some(shas.0), Some(shas.1), Some(shas.2))
    } else {
        (None, None, None)
    };

    // Get the authenticated username for optimistic display
    let author_username = get_authenticated_username(pool.inner(), mr_info.instance_id).await?;

    // For context lines, resolve both old and new line numbers from the diff
    let (old_line, new_line) = if input.is_context_line {
        if let Some(file_path) = &input.file_path {
            let known_line = input.new_line.or(input.old_line).unwrap_or(1);
            let is_old_side = input.old_line.is_some() && input.new_line.is_none();
            let (old, new) = resolve_context_line_numbers(
                pool.inner(),
                input.mr_id,
                file_path,
                known_line,
                is_old_side,
            )
            .await?;
            (Some(old), Some(new))
        } else {
            (input.old_line, input.new_line)
        }
    } else {
        (input.old_line, input.new_line)
    };

    // The end of a range is the line the comment is anchored to.
    let line_range = match (&input.file_path, &input.line_range_start) {
        (Some(file_path), Some(start)) => {
            let end = match (input.new_line, input.old_line) {
                (Some(new), _) => Some((new, false)),
                (None, Some(old)) => Some((old, true)),
                (None, None) => None,
            };
            match end {
                Some(end) => resolve_line_range(pool.inner(), input.mr_id, file_path, start, end).await?,
                None => None,
            }
        }
        _ => None,
    };

    let timestamp = now();
    let local_id = generate_local_id();

    // Insert comment optimistically
    sqlx::query(
        r#"
        INSERT INTO comments (id, mr_id, discussion_id, parent_id, author_username, body,
                              file_path, old_line, new_line, line_type, resolved, resolvable,
                              system, created_at, updated_at, cached_at, is_local)
        VALUES (?, ?, NULL, NULL, ?, ?, ?, ?, ?, NULL, 0, 1, 0, ?, ?, ?, 1)
        "#,
    )
    .bind(local_id)
    .bind(input.mr_id)
    .bind(&author_username)
    .bind(&input.body)
    .bind(&input.file_path)
    .bind(old_line)
    .bind(new_line)
    .bind(timestamp)
    .bind(timestamp)
    .bind(timestamp)
    .execute(pool.inner())
    .await?;

    // Build payload for sync queue (includes SHA info for inline comments)
    let payload = serde_json::to_string(&serde_json::json!({
        "project_id": mr_info.project_id,
        "mr_iid": mr_info.iid,
        "body": input.body,
        "file_path": input.file_path,
        "old_line": old_line,
        "new_line": new_line,
        "base_sha": base_sha,
        "head_sha": head_sha,
        "start_sha": start_sha,
        "line_range": line_range,
    }))?;

    // Queue for sync
    sync_queue::enqueue_action(
        pool.inner(),
        EnqueueInput {
            mr_id: input.mr_id,
            action_type: ActionType::Comment,
            payload,
            local_reference_id: Some(local_id),
        },
    )
    .await?;

    // Fire-and-forget: flush comment actions immediately
    if let Err(e) = sync_handle.flush_comments().await {
        eprintln!("[comment] Failed to send flush signal: {}", e);
    }

    Ok(CommentResponse {
        id: local_id,
        mr_id: input.mr_id,
        discussion_id: None,
        parent_id: None,
        author_username,
        body: input.body,
        file_path: input.file_path,
        old_line,
        new_line,
        line_type: None,
        resolved: false,
        resolvable: true,
        system: false,
        created_at: timestamp,
        updated_at: timestamp,
        is_local: true,
        sync_status: "pending".to_string(),
    })
}

/// Input for reply_to_comment command.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplyInput {
    /// Merge request ID (local database ID).
    pub mr_id: i64,
    /// Discussion ID to reply to.
    pub discussion_id: String,
    /// Parent comment ID.
    pub parent_id: i64,
    /// Reply body.
    pub body: String,
}

/// Reply to an existing discussion thread.
///
/// The reply is inserted immediately into the local database (optimistic update)
/// and queued for synchronization to GitLab. MR details are looked up from the database.
///
/// # Arguments
/// * `input` - Reply details
///
/// # Returns
/// The created reply with pending sync status
#[tauri::command]
pub async fn reply_to_comment(
    pool: State<'_, DbPool>,
    sync_handle: State<'_, SyncHandle>,
    input: ReplyInput,
) -> Result<CommentResponse, AppError> {
    let mr_info = get_mr_info(pool.inner(), input.mr_id).await?;
    let author_username = get_authenticated_username(pool.inner(), mr_info.instance_id).await?;

    let timestamp = now();
    let local_id = generate_local_id();

    // Get the parent comment to inherit file_path and line info
    let parent = sqlx::query_as::<_, Comment>(
        r#"
        SELECT id, mr_id, discussion_id, parent_id, author_username, body,
               file_path, old_line, new_line, line_type, resolved, resolvable,
               system, created_at, updated_at, cached_at, is_local
        FROM comments
        WHERE id = ?
        "#,
    )
    .bind(input.parent_id)
    .fetch_optional(pool.inner())
    .await?
    .ok_or_else(|| AppError::not_found_with_id("Comment", input.parent_id.to_string()))?;

    // Insert reply optimistically
    sqlx::query(
        r#"
        INSERT INTO comments (id, mr_id, discussion_id, parent_id, author_username, body,
                              file_path, old_line, new_line, line_type, resolved, resolvable,
                              system, created_at, updated_at, cached_at, is_local)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, 0, 0, ?, ?, ?, 1)
        "#,
    )
    .bind(local_id)
    .bind(input.mr_id)
    .bind(&input.discussion_id)
    .bind(input.parent_id)
    .bind(&author_username)
    .bind(&input.body)
    .bind(&parent.file_path)
    .bind(parent.old_line)
    .bind(parent.new_line)
    .bind(&parent.line_type)
    .bind(timestamp)
    .bind(timestamp)
    .bind(timestamp)
    .execute(pool.inner())
    .await?;

    // Build payload for sync queue
    let payload = serde_json::to_string(&ReplyPayload {
        project_id: mr_info.project_id,
        mr_iid: mr_info.iid,
        discussion_id: input.discussion_id.clone(),
        body: input.body.clone(),
    })?;

    // Queue for sync
    sync_queue::enqueue_action(
        pool.inner(),
        EnqueueInput {
            mr_id: input.mr_id,
            action_type: ActionType::Reply,
            payload,
            local_reference_id: Some(local_id),
        },
    )
    .await?;

    // Fire-and-forget: flush comment actions immediately
    if let Err(e) = sync_handle.flush_comments().await {
        eprintln!("[comment] Failed to send flush signal: {}", e);
    }

    Ok(CommentResponse {
        id: local_id,
        mr_id: input.mr_id,
        discussion_id: Some(input.discussion_id),
        parent_id: Some(input.parent_id),
        author_username,
        body: input.body,
        file_path: parent.file_path,
        old_line: parent.old_line,
        new_line: parent.new_line,
        line_type: parent.line_type,
        resolved: false,
        resolvable: false,
        system: false,
        created_at: timestamp,
        updated_at: timestamp,
        is_local: true,
        sync_status: "pending".to_string(),
    })
}

/// Input for resolve_discussion command.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolveInput {
    /// Merge request ID (local database ID).
    pub mr_id: i64,
    /// Discussion ID to resolve.
    pub discussion_id: String,
    /// Whether to resolve (true) or unresolve (false).
    pub resolved: bool,
}

/// Resolve or unresolve a discussion thread.
///
/// Updates the resolved status optimistically and queues for sync.
/// MR details are looked up from the database.
///
/// # Arguments
/// * `input` - Resolve details
///
/// # Returns
/// Success or error
#[tauri::command]
pub async fn resolve_discussion(
    pool: State<'_, DbPool>,
    sync_handle: State<'_, SyncHandle>,
    input: ResolveInput,
) -> Result<(), AppError> {
    let mr_info = get_mr_info(pool.inner(), input.mr_id).await?;

    // Update all comments in the discussion optimistically
    sqlx::query("UPDATE comments SET resolved = ? WHERE discussion_id = ?")
        .bind(input.resolved)
        .bind(&input.discussion_id)
        .execute(pool.inner())
        .await?;

    // Build payload for sync queue
    let payload = serde_json::to_string(&ResolvePayload {
        project_id: mr_info.project_id,
        mr_iid: mr_info.iid,
        discussion_id: input.discussion_id,
    })?;

    // Queue for sync
    let action_type = if input.resolved {
        ActionType::Resolve
    } else {
        ActionType::Unresolve
    };

    sync_queue::enqueue_action(
        pool.inner(),
        EnqueueInput {
            mr_id: input.mr_id,
            action_type,
            payload,
            local_reference_id: None,
        },
    )
    .await?;

    // Fire-and-forget: flush comment actions immediately
    if let Err(e) = sync_handle.flush_comments().await {
        eprintln!("[comment] Failed to send flush signal: {}", e);
    }

    Ok(())
}

/// Get comments for a specific file and line.
///
/// Useful for showing inline comments in the diff viewer.
///
/// # Arguments
/// * `mr_id` - Merge request ID
/// * `file_path` - Path of the file
///
/// # Returns
/// Array of inline comments for the file
#[tauri::command]
pub async fn get_file_comments(
    pool: State<'_, DbPool>,
    mr_id: i64,
    file_path: String,
) -> Result<Vec<CommentResponse>, AppError> {
    let comments = sqlx::query_as::<_, Comment>(
        r#"
        SELECT id, mr_id, discussion_id, parent_id, author_username, body,
               file_path, old_line, new_line, line_type, resolved, resolvable,
               system, created_at, updated_at, cached_at, is_local
        FROM comments
        WHERE mr_id = ? AND file_path = ?
        ORDER BY COALESCE(new_line, old_line), created_at ASC
        "#,
    )
    .bind(mr_id)
    .bind(&file_path)
    .fetch_all(pool.inner())
    .await?;

    to_comment_responses(pool.inner(), comments).await
}

/// The queued creation of a local comment, as an edit or delete finds it.
#[derive(Debug, sqlx::FromRow)]
struct LocalCreate {
    id: i64,
    status: String,
    note_id: Option<i64>,
}

impl LocalCreate {
    /// The GitLab note this became, `None` when it hasn't been posted (yet).
    fn posted_note(&self) -> Result<Option<i64>, AppError> {
        if self.status != "synced" {
            return Ok(None);
        }
        // Creations posted by an older app version didn't record the note.
        self.note_id.map(Some).ok_or_else(|| {
            AppError::sync("This comment was just posted, try again after the next sync")
        })
    }
}

/// Update a comment's body locally and get the new body to GitLab.
///
/// The transactions here and in `delete_and_queue` start with a write: from
/// then on the sync engine can't change a queue row until the commit.
async fn edit_and_queue(
    pool: &DbPool,
    mr_id: i64,
    comment_id: i64,
    body: &str,
) -> Result<(), AppError> {
    let mr_info = get_mr_info(pool, mr_id).await?;
    let mut tx = pool.begin().await?;

    let note_id = if comment_id < 0 {
        // Not on GitLab yet: create it with the new body (again, if it failed
        // to send). When it is in flight, mark_create_synced queues the edit.
        let create: Option<LocalCreate> = sqlx::query_as(
            r#"
            UPDATE sync_queue
            SET payload = json_set(payload, '$.body', ?),
                retry_count = CASE WHEN status IN ('failed', 'discarded') THEN 0 ELSE retry_count END,
                last_error = CASE WHEN status IN ('failed', 'discarded') THEN NULL ELSE last_error END,
                status = CASE WHEN status IN ('failed', 'discarded') THEN 'pending' ELSE status END
            WHERE mr_id = ? AND local_reference_id = ? AND action_type IN ('comment', 'reply')
            RETURNING id, status, json_extract(payload, '$.note_id') AS note_id
            "#,
        )
        .bind(body)
        .bind(mr_id)
        .bind(comment_id)
        .fetch_optional(&mut *tx)
        .await?;

        create
            .ok_or_else(|| AppError::not_found_with_id("Comment", comment_id.to_string()))?
            .posted_note()?
    } else {
        Some(comment_id)
    };

    // The GitLab copy of a local comment may already have been fetched.
    sqlx::query("UPDATE comments SET body = ?, updated_at = ? WHERE id IN (?, ?) AND mr_id = ?")
        .bind(body)
        .bind(now())
        .bind(comment_id)
        .bind(note_id)
        .bind(mr_id)
        .execute(&mut *tx)
        .await?;

    if let Some(note_id) = note_id {
        let input = edit_comment_input(mr_id, mr_info.project_id, mr_info.iid, note_id, body)?;
        sync_queue::enqueue_action(&mut *tx, input).await?;
    }

    tx.commit().await?;
    Ok(())
}

/// Delete a comment locally and get it off GitLab, or keep it from getting there.
async fn delete_and_queue(pool: &DbPool, mr_id: i64, comment_id: i64) -> Result<(), AppError> {
    let mr_info = get_mr_info(pool, mr_id).await?;
    let mut tx = pool.begin().await?;

    let deleted = sqlx::query("DELETE FROM comments WHERE id = ? AND mr_id = ?")
        .bind(comment_id)
        .bind(mr_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();

    let note_id = if comment_id < 0 {
        // The flag is for a creation in flight: mark_create_synced follows up
        // on it, and drop_obsolete_actions drops it if it didn't get through.
        let create: Option<LocalCreate> = sqlx::query_as(
            r#"
            UPDATE sync_queue
            SET payload = json_set(payload, '$.deleted', json('true'))
            WHERE mr_id = ? AND local_reference_id = ? AND action_type IN ('comment', 'reply')
            RETURNING id, status, json_extract(payload, '$.note_id') AS note_id
            "#,
        )
        .bind(mr_id)
        .bind(comment_id)
        .fetch_optional(&mut *tx)
        .await?;

        match create {
            Some(create) => {
                if create.status != "syncing" && create.status != "synced" {
                    sqlx::query("DELETE FROM sync_queue WHERE id = ?")
                        .bind(create.id)
                        .execute(&mut *tx)
                        .await?;
                }
                create.posted_note()?
            }
            None if deleted > 0 => None,
            // Already replaced by its GitLab copy, which the caller should delete.
            None => return Err(AppError::not_found_with_id("Comment", comment_id.to_string())),
        }
    } else {
        Some(comment_id)
    };

    if let Some(note_id) = note_id {
        // The GitLab copy of a local comment may already have been fetched.
        sqlx::query("DELETE FROM comments WHERE id = ? AND mr_id = ?")
            .bind(note_id)
            .bind(mr_id)
            .execute(&mut *tx)
            .await?;

        let input = delete_comment_input(mr_id, mr_info.project_id, mr_info.iid, note_id)?;
        sync_queue::enqueue_action(&mut *tx, input).await?;
    }

    tx.commit().await?;
    Ok(())
}

/// Input for delete_comment command.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteCommentInput {
    /// Merge request ID (local database ID).
    pub mr_id: i64,
    /// Comment ID to delete.
    pub comment_id: i64,
}

/// Delete a comment from a merge request.
///
/// The comment is deleted from the local DB optimistically. If it is on GitLab, a DeleteComment
/// action is enqueued; a local comment (negative ID) that wasn't posted yet never will be.
///
/// # Arguments
/// * `input` - Delete details (mr_id, comment_id)
#[tauri::command]
pub async fn delete_comment(
    pool: State<'_, DbPool>,
    sync_handle: State<'_, SyncHandle>,
    input: DeleteCommentInput,
) -> Result<(), AppError> {
    delete_and_queue(pool.inner(), input.mr_id, input.comment_id).await?;

    // Fire-and-forget: flush comment actions immediately. Also for a comment
    // that is being posted right now: the flush runs once that is done.
    if let Err(e) = sync_handle.flush_comments().await {
        eprintln!("[comment] Failed to send flush signal: {}", e);
    }

    Ok(())
}

/// Input for edit_comment command.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditCommentInput {
    /// Merge request ID (local database ID).
    pub mr_id: i64,
    /// Comment ID to edit.
    pub comment_id: i64,
    /// The new comment body.
    pub body: String,
}

/// Edit the body of a comment on a merge request.
///
/// The local DB is updated optimistically. If the comment is on GitLab, an EditComment action is
/// enqueued; a local comment (negative ID) that wasn't posted yet is posted with the new body.
///
/// # Arguments
/// * `input` - Edit details (mr_id, comment_id, body)
#[tauri::command]
pub async fn edit_comment(
    pool: State<'_, DbPool>,
    sync_handle: State<'_, SyncHandle>,
    input: EditCommentInput,
) -> Result<(), AppError> {
    let body = input.body.trim();
    if body.is_empty() {
        return Err(AppError::invalid_input("Comment body cannot be empty"));
    }

    edit_and_queue(pool.inner(), input.mr_id, input.comment_id, body).await?;

    // Fire-and-forget: flush comment actions immediately (see delete_comment)
    if let Err(e) = sync_handle.flush_comments().await {
        eprintln!("[comment] Failed to send flush signal: {}", e);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::sync_processor::process_action;
    use crate::services::sync_processor::test_gitlab::{db_with_mr, note_json, TestGitLab};
    use std::collections::HashSet;

    #[test]
    fn test_generate_local_id_is_negative() {
        let id = generate_local_id();
        assert!(id < 0, "Local ID should be negative");
    }

    #[test]
    fn test_generate_local_id_unique_in_tight_loop() {
        let mut ids = HashSet::new();
        for _ in 0..100 {
            let id = generate_local_id();
            assert!(id < 0, "Local ID should be negative, got {}", id);
            assert!(ids.insert(id), "Duplicate local ID detected: {}", id);
        }
        assert_eq!(ids.len(), 100);
    }

    #[test]
    fn test_generate_local_id_unique_across_threads() {
        use std::thread;

        let mut handles = vec![];

        for _ in 0..2 {
            handles.push(thread::spawn(move || {
                let mut local_ids = Vec::with_capacity(10);
                for _ in 0..10 {
                    local_ids.push(generate_local_id());
                }
                local_ids
            }));
        }

        let mut all_ids = HashSet::new();
        for handle in handles {
            let thread_ids = handle.join().unwrap();
            for id in thread_ids {
                assert!(id < 0, "Local ID should be negative, got {}", id);
                assert!(all_ids.insert(id), "Duplicate local ID across threads: {}", id);
            }
        }
        assert_eq!(all_ids.len(), 20);
    }

    const LOCAL: i64 = -42;
    const NOTE: i64 = 500;

    /// A just added local comment "old"; returns its queued creation.
    async fn add_local(pool: &DbPool) -> i64 {
        sqlx::query(
            "INSERT INTO comments (id, mr_id, author_username, body, created_at, updated_at, is_local)
             VALUES (?, 1, 'me', 'old', 0, 0, 1)",
        )
        .bind(LOCAL)
        .execute(pool)
        .await
        .unwrap();
        let input = EnqueueInput {
            mr_id: 1,
            action_type: ActionType::Comment,
            payload: r#"{"project_id":1,"mr_iid":1,"body":"old"}"#.to_string(),
            local_reference_id: Some(LOCAL),
        };
        sync_queue::enqueue_action(pool, input).await.unwrap().id
    }

    async fn set_status(pool: &DbPool, status: &str) {
        sqlx::query("UPDATE sync_queue SET status = ?, retry_count = 5")
            .bind(status)
            .execute(pool)
            .await
            .unwrap();
    }

    /// `(type, note id, body)` of what is still to be sent.
    async fn to_send(pool: &DbPool) -> Vec<(String, Option<i64>, Option<String>)> {
        sqlx::query_as(
            "SELECT action_type, json_extract(payload, '$.note_id'), json_extract(payload, '$.body')
             FROM sync_queue WHERE status = 'pending' ORDER BY id",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    async fn shown(pool: &DbPool) -> Vec<(i64, String)> {
        sqlx::query_as("SELECT id, body FROM comments ORDER BY id").fetch_all(pool).await.unwrap()
    }

    fn create_of(body: &str) -> (String, Option<i64>, Option<String>) {
        ("comment".into(), None, Some(body.into()))
    }
    fn edit_of(body: &str) -> (String, Option<i64>, Option<String>) {
        ("editcomment".into(), Some(NOTE), Some(body.into()))
    }
    fn delete_of() -> (String, Option<i64>, Option<String>) {
        ("deletecomment".into(), Some(NOTE), None)
    }

    #[tokio::test]
    async fn test_edit_and_delete_of_unposted_comment_change_the_creation() {
        for status in ["pending", "failed", "discarded"] {
            let (_dir, pool) = db_with_mr().await;
            add_local(&pool).await;
            set_status(&pool, status).await;

            edit_and_queue(&pool, 1, LOCAL, "new").await.unwrap();
            assert_eq!(to_send(&pool).await, [create_of("new")], "{status}");
            assert_eq!(shown(&pool).await, [(LOCAL, "new".to_string())]);

            set_status(&pool, status).await;
            delete_and_queue(&pool, 1, LOCAL).await.unwrap();
            let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM sync_queue").fetch_one(&pool).await.unwrap();
            assert_eq!(rows, 0, "{status}");
            assert_eq!(shown(&pool).await, []);
        }
    }

    #[tokio::test]
    async fn test_edit_and_delete_of_posted_comment_reach_its_note() {
        let (_dir, pool) = db_with_mr().await;
        let create = add_local(&pool).await;
        let sent = sync_queue::claim_action(&pool, create).await.unwrap().unwrap();
        sync_queue::mark_create_synced(&pool, &sent, Some(NOTE)).await.unwrap();
        assert_eq!(to_send(&pool).await, []);

        edit_and_queue(&pool, 1, LOCAL, "new").await.unwrap();
        assert_eq!(to_send(&pool).await, [edit_of("new")]);

        delete_and_queue(&pool, 1, LOCAL).await.unwrap();
        assert_eq!(to_send(&pool).await, [edit_of("new"), delete_of()]);
        sync_queue::drop_obsolete_actions(&pool).await.unwrap();
        assert_eq!(to_send(&pool).await, [delete_of()]);
    }

    /// Post the local comment and run `command` while GitLab is working on it.
    async fn post_during<F: std::future::Future>(pool: &DbPool, status: u16, command: F) {
        let create = add_local(pool).await;
        let (gitlab, client) = TestGitLab::start().await;
        tokio::join!(process_action(&client, pool, create), async {
            let (request, stream) = gitlab.receive().await;
            assert!(request.contains("old"));
            command.await;
            TestGitLab::reply(stream, status, &note_json(NOTE)).await;
        });
    }

    #[tokio::test]
    async fn test_edit_while_posting() {
        let (_dir, pool) = db_with_mr().await;
        post_during(&pool, 201, async {
            edit_and_queue(&pool, 1, LOCAL, "new").await.unwrap();
        })
        .await;
        assert_eq!(to_send(&pool).await, [edit_of("new")]);

        // It didn't get through: post the new body next time.
        let (_dir, pool) = db_with_mr().await;
        post_during(&pool, 500, async {
            edit_and_queue(&pool, 1, LOCAL, "new").await.unwrap();
        })
        .await;
        assert_eq!(to_send(&pool).await, [create_of("new")]);
    }

    #[tokio::test]
    async fn test_delete_while_posting() {
        let (_dir, pool) = db_with_mr().await;
        post_during(&pool, 201, async {
            edit_and_queue(&pool, 1, LOCAL, "new").await.unwrap();
            delete_and_queue(&pool, 1, LOCAL).await.unwrap();
        })
        .await;
        assert_eq!(to_send(&pool).await, [delete_of()]);

        // It didn't get through: nothing left to do.
        let (_dir, pool) = db_with_mr().await;
        post_during(&pool, 500, async {
            delete_and_queue(&pool, 1, LOCAL).await.unwrap();
        })
        .await;
        assert_eq!(to_send(&pool).await, []);
    }

    #[tokio::test]
    async fn test_posted_comment_without_known_note_is_left_alone() {
        let (_dir, pool) = db_with_mr().await;
        add_local(&pool).await;
        set_status(&pool, "synced").await;

        assert!(edit_and_queue(&pool, 1, LOCAL, "new").await.is_err());
        assert!(delete_and_queue(&pool, 1, LOCAL).await.is_err());
        assert_eq!(shown(&pool).await, [(LOCAL, "old".to_string())]);
        assert_eq!(to_send(&pool).await, []);
    }
}
