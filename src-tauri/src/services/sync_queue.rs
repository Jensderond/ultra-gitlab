//! Sync queue persistence service.
//!
//! Manages the local queue of actions pending synchronization to GitLab.
//! Actions are stored in SQLite and processed by the sync processor.

use crate::db::pool::DbPool;
use crate::error::AppError;
use crate::models::sync_action::{ActionType, SyncAction};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use std::time::{SystemTime, UNIX_EPOCH};

/// Payload for an approval action.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalPayload {
    pub project_id: i64,
    pub mr_iid: i64,
}

/// Payload for a comment action.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommentPayload {
    pub project_id: i64,
    pub mr_iid: i64,
    pub body: String,
    /// For inline comments
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_line: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_line: Option<i64>,
}

/// Payload for a reply action.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplyPayload {
    pub project_id: i64,
    pub mr_iid: i64,
    pub discussion_id: String,
    pub body: String,
}

/// Payload for a delete comment action.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteCommentPayload {
    pub project_id: i64,
    pub mr_iid: i64,
    pub note_id: i64,
}

/// Payload for an edit comment action.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditCommentPayload {
    pub project_id: i64,
    pub mr_iid: i64,
    pub note_id: i64,
    pub body: String,
}

/// Payload for resolve/unresolve actions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvePayload {
    pub project_id: i64,
    pub mr_iid: i64,
    pub discussion_id: String,
}

/// Input for enqueuing a new action.
#[derive(Debug, Clone)]
pub struct EnqueueInput {
    pub mr_id: i64,
    pub action_type: ActionType,
    pub payload: String,
    pub local_reference_id: Option<i64>,
}

/// Get the current Unix timestamp.
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Add a new action to the sync queue.
///
/// # Arguments
/// * `executor` - Connection pool, or a transaction the enqueue is part of
/// * `input` - Action input with type, payload, and optional local reference
///
/// # Returns
/// The created SyncAction with its ID
pub async fn enqueue_action<'e, E>(executor: E, input: EnqueueInput) -> Result<SyncAction, AppError>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let action_type_str = input.action_type.to_string();
    let created_at = now();

    let result = sqlx::query(
        r#"
        INSERT INTO sync_queue (mr_id, action_type, payload, local_reference_id, status, retry_count, created_at)
        VALUES (?, ?, ?, ?, 'pending', 0, ?)
        RETURNING id, mr_id, action_type, payload, local_reference_id, status, retry_count, last_error, created_at, synced_at
        "#,
    )
    .bind(input.mr_id)
    .bind(&action_type_str)
    .bind(&input.payload)
    .bind(input.local_reference_id)
    .bind(created_at)
    .fetch_one(executor)
    .await?;

    Ok(SyncAction {
        id: result.get("id"),
        mr_id: result.get("mr_id"),
        action_type: result.get("action_type"),
        payload: result.get("payload"),
        local_reference_id: result.get("local_reference_id"),
        status: result.get("status"),
        retry_count: result.get("retry_count"),
        last_error: result.get("last_error"),
        created_at: result.get("created_at"),
        synced_at: result.get("synced_at"),
    })
}

/// Get all pending actions from the queue, ordered by creation time.
///
/// # Arguments
/// * `pool` - Database connection pool
///
/// # Returns
/// List of pending actions (status = 'pending')
pub async fn get_pending_actions(pool: &DbPool) -> Result<Vec<SyncAction>, AppError> {
    let actions = sqlx::query_as::<_, SyncAction>(
        r#"
        SELECT id, mr_id, action_type, payload, local_reference_id, status, retry_count, last_error, created_at, synced_at
        FROM sync_queue
        WHERE status = 'pending'
        ORDER BY created_at ASC, id ASC
        "#,
    )
    .fetch_all(pool)
    .await?;

    Ok(actions)
}

/// Get pending actions filtered by action type.
///
/// # Arguments
/// * `pool` - Database connection pool
/// * `action_type` - Action type to filter by (e.g., `ActionType::Approve`)
///
/// # Returns
/// List of pending actions matching the given type, ordered by creation time
pub async fn get_pending_actions_by_type(
    pool: &DbPool,
    action_type: ActionType,
) -> Result<Vec<SyncAction>, AppError> {
    let actions = sqlx::query_as::<_, SyncAction>(
        r#"
        SELECT id, mr_id, action_type, payload, local_reference_id, status, retry_count, last_error, created_at, synced_at
        FROM sync_queue
        WHERE status = 'pending' AND action_type = ?
        ORDER BY created_at ASC, id ASC
        "#,
    )
    .bind(action_type.to_string())
    .fetch_all(pool)
    .await?;

    Ok(actions)
}

/// Get all failed actions that can be retried.
///
/// # Arguments
/// * `pool` - Database connection pool
///
/// # Returns
/// List of failed actions with retry_count < MAX_RETRIES
pub async fn get_retryable_actions(pool: &DbPool) -> Result<Vec<SyncAction>, AppError> {
    let actions = sqlx::query_as::<_, SyncAction>(
        r#"
        SELECT id, mr_id, action_type, payload, local_reference_id, status, retry_count, last_error, created_at, synced_at
        FROM sync_queue
        WHERE status = 'failed' AND retry_count < ?
        ORDER BY created_at ASC, id ASC
        "#,
    )
    .bind(SyncAction::MAX_RETRIES)
    .fetch_all(pool)
    .await?;

    Ok(actions)
}

/// Get all actions for a specific MR.
///
/// # Arguments
/// * `pool` - Database connection pool
/// * `mr_id` - Merge request ID
///
/// # Returns
/// List of all actions for the MR
pub async fn get_actions_for_mr(pool: &DbPool, mr_id: i64) -> Result<Vec<SyncAction>, AppError> {
    let actions = sqlx::query_as::<_, SyncAction>(
        r#"
        SELECT id, mr_id, action_type, payload, local_reference_id, status, retry_count, last_error, created_at, synced_at
        FROM sync_queue
        WHERE mr_id = ?
        ORDER BY created_at ASC, id ASC
        "#,
    )
    .bind(mr_id)
    .fetch_all(pool)
    .await?;

    Ok(actions)
}

/// Claim a pending action: move it to 'syncing' and return it as it is now.
///
/// The caller's copy may be stale (a command can rewrite or remove a queued
/// action at any time), so only the returned action may be sent.
///
/// # Arguments
/// * `pool` - Database connection pool
/// * `action_id` - Action ID to claim
///
/// # Returns
/// The claimed action, or `None` if it is no longer pending
pub async fn claim_action(pool: &DbPool, action_id: i64) -> Result<Option<SyncAction>, AppError> {
    let action = sqlx::query_as::<_, SyncAction>(
        r#"
        UPDATE sync_queue SET status = 'syncing'
        WHERE id = ? AND status = 'pending'
        RETURNING id, mr_id, action_type, payload, local_reference_id, status, retry_count, last_error, created_at, synced_at
        "#,
    )
    .bind(action_id)
    .fetch_optional(pool)
    .await?;

    Ok(action)
}

/// Drop unsent actions that must not reach GitLab (anymore):
/// - an older approve/unapprove, resolve/unresolve or edit of something the
///   user has changed again since: sending it late would undo the newer one;
/// - the creation of a comment that was deleted while it was being sent.
///
/// The newer action counts whatever its status, since it is what the app shows.
///
/// # Arguments
/// * `pool` - Database connection pool
///
/// # Returns
/// Number of dropped actions
pub async fn drop_obsolete_actions(pool: &DbPool) -> Result<u64, AppError> {
    let result = sqlx::query(
        r#"
        DELETE FROM sync_queue AS old
        WHERE status IN ('pending', 'failed', 'discarded')
          AND (
            (action_type IN ('comment', 'reply') AND json_extract(payload, '$.deleted'))
            OR EXISTS (
              SELECT 1 FROM sync_queue AS newer
              WHERE newer.id > old.id AND newer.mr_id = old.mr_id
                AND (
                  (old.action_type = 'approve' AND newer.action_type = 'approve')
                  OR (old.action_type IN ('resolve', 'unresolve')
                      AND newer.action_type IN ('resolve', 'unresolve')
                      AND json_extract(newer.payload, '$.discussion_id') = json_extract(old.payload, '$.discussion_id'))
                  OR (old.action_type = 'editcomment'
                      AND newer.action_type IN ('editcomment', 'deletecomment')
                      AND json_extract(newer.payload, '$.note_id') = json_extract(old.payload, '$.note_id'))
                )
            )
          )
        "#,
    )
    .execute(pool)
    .await?;

    let count = result.rows_affected();
    if count > 0 {
        log::info!("[sync] Dropped {} obsolete action(s)", count);
    }

    Ok(count)
}

/// Check whether an action is still in the queue.
pub async fn action_exists(pool: &DbPool, action_id: i64) -> Result<bool, AppError> {
    let found: Option<i64> = sqlx::query_scalar("SELECT id FROM sync_queue WHERE id = ?")
        .bind(action_id)
        .fetch_optional(pool)
        .await?;

    Ok(found.is_some())
}

/// Mark action as successfully synced.
///
/// # Arguments
/// * `pool` - Database connection pool
/// * `action_id` - Action ID to update
pub async fn mark_synced(pool: &DbPool, action_id: i64) -> Result<(), AppError> {
    let synced_at = now();

    sqlx::query("UPDATE sync_queue SET status = 'synced', synced_at = ? WHERE id = ?")
        .bind(synced_at)
        .bind(action_id)
        .execute(pool)
        .await?;

    Ok(())
}

/// Mark a comment/reply creation as synced, remembering the note it became.
///
/// The note id lets later edits and deletes of the local comment reach GitLab
/// (see `commands::comments`). One made while the creation was in flight is
/// still only on this row; it is queued here.
///
/// # Arguments
/// * `pool` - Database connection pool
/// * `sent` - The action as it was sent
/// * `note_id` - Id of the created note, if GitLab returned one
pub async fn mark_create_synced(
    pool: &DbPool,
    sent: &SyncAction,
    note_id: Option<i64>,
) -> Result<(), AppError> {
    // Starts with a write, so a command either runs before this (and is seen
    // here) or after it (and finds the note id).
    let mut tx = pool.begin().await?;
    let payload: Option<String> = sqlx::query_scalar(
        r#"
        UPDATE sync_queue
        SET status = 'synced', synced_at = ?, payload = json_set(payload, '$.note_id', ?)
        WHERE id = ?
        RETURNING payload
        "#,
    )
    .bind(now())
    .bind(note_id)
    .bind(sent.id)
    .fetch_optional(&mut *tx)
    .await?;

    if let (Some(payload), Some(note_id)) = (payload, note_id) {
        let create: CreatePayload = serde_json::from_str(&payload)?;
        let sent_payload: CreatePayload = serde_json::from_str(&sent.payload)?;
        let CreatePayload { project_id, mr_iid, body, deleted } = create;

        let follow_up = if deleted {
            Some(delete_comment_input(sent.mr_id, project_id, mr_iid, note_id)?)
        } else if body != sent_payload.body {
            Some(edit_comment_input(sent.mr_id, project_id, mr_iid, note_id, &body)?)
        } else {
            None
        };
        if let Some(input) = follow_up {
            enqueue_action(&mut *tx, input).await?;
        }
    }

    tx.commit().await?;
    Ok(())
}

/// What a comment and a reply creation have in common.
#[derive(Debug, Deserialize)]
struct CreatePayload {
    project_id: i64,
    mr_iid: i64,
    body: String,
    /// The comment was deleted while this was being sent.
    #[serde(default)]
    deleted: bool,
}

/// Build the action that changes the body of a note on GitLab.
pub fn edit_comment_input(
    mr_id: i64,
    project_id: i64,
    mr_iid: i64,
    note_id: i64,
    body: &str,
) -> Result<EnqueueInput, AppError> {
    Ok(EnqueueInput {
        mr_id,
        action_type: ActionType::EditComment,
        payload: serde_json::to_string(&EditCommentPayload {
            project_id,
            mr_iid,
            note_id,
            body: body.to_string(),
        })?,
        local_reference_id: None,
    })
}

/// Build the action that deletes a note on GitLab.
pub fn delete_comment_input(
    mr_id: i64,
    project_id: i64,
    mr_iid: i64,
    note_id: i64,
) -> Result<EnqueueInput, AppError> {
    Ok(EnqueueInput {
        mr_id,
        action_type: ActionType::DeleteComment,
        payload: serde_json::to_string(&DeleteCommentPayload {
            project_id,
            mr_iid,
            note_id,
        })?,
        local_reference_id: None,
    })
}

/// Mark action as failed with error message.
///
/// Increments retry count and marks as permanently failed if max retries reached.
///
/// # Arguments
/// * `pool` - Database connection pool
/// * `action_id` - Action ID to update
/// * `error` - Error message
pub async fn mark_failed(pool: &DbPool, action_id: i64, error: &str) -> Result<(), AppError> {
    // First get current retry count
    let row = sqlx::query("SELECT retry_count FROM sync_queue WHERE id = ?")
        .bind(action_id)
        .fetch_optional(pool)
        .await?;

    let Some(row) = row else {
        return Err(AppError::not_found_with_id(
            "SyncAction",
            action_id.to_string(),
        ));
    };

    let retry_count: i64 = row.get("retry_count");
    let new_retry_count = retry_count + 1;

    // If max retries reached, mark as permanently failed
    // Otherwise, reset to pending for retry
    let new_status = if new_retry_count >= SyncAction::MAX_RETRIES {
        "failed"
    } else {
        "pending"
    };

    sqlx::query("UPDATE sync_queue SET status = ?, retry_count = ?, last_error = ? WHERE id = ?")
        .bind(new_status)
        .bind(new_retry_count)
        .bind(error)
        .bind(action_id)
        .execute(pool)
        .await?;

    Ok(())
}

/// Reset a failed action to pending for retry.
///
/// # Arguments
/// * `pool` - Database connection pool
/// * `action_id` - Action ID to retry
pub async fn retry_action(pool: &DbPool, action_id: i64) -> Result<(), AppError> {
    let result = sqlx::query(
        "UPDATE sync_queue SET status = 'pending', last_error = NULL WHERE id = ? AND status = 'failed'",
    )
    .bind(action_id)
    .execute(pool)
    .await?;

    if result.rows_affected() == 0 {
        return Err(AppError::not_found_with_id(
            "SyncAction",
            action_id.to_string(),
        ));
    }

    Ok(())
}

/// Delete an action from the queue.
///
/// Typically used for discarding failed actions.
///
/// # Arguments
/// * `pool` - Database connection pool
/// * `action_id` - Action ID to delete
pub async fn delete_action(pool: &DbPool, action_id: i64) -> Result<(), AppError> {
    let result = sqlx::query("DELETE FROM sync_queue WHERE id = ?")
        .bind(action_id)
        .execute(pool)
        .await?;

    if result.rows_affected() == 0 {
        return Err(AppError::not_found_with_id(
            "SyncAction",
            action_id.to_string(),
        ));
    }

    Ok(())
}

/// Mark action as discarded because the MR is no longer actionable.
///
/// This is used when the MR has been merged, closed, or deleted on GitLab
/// while local actions were pending.
///
/// # Arguments
/// * `pool` - Database connection pool
/// * `action_id` - Action ID to update
/// * `reason` - Reason for discarding (e.g., "MR was merged", "MR not found")
pub async fn mark_discarded(pool: &DbPool, action_id: i64, reason: &str) -> Result<(), AppError> {
    sqlx::query("UPDATE sync_queue SET status = 'discarded', last_error = ? WHERE id = ?")
        .bind(reason)
        .bind(action_id)
        .execute(pool)
        .await?;

    Ok(())
}

/// Get counts of actions by status.
///
/// # Arguments
/// * `pool` - Database connection pool
///
/// # Returns
/// Tuple of (pending_count, failed_count)
pub async fn get_action_counts(pool: &DbPool) -> Result<(i64, i64), AppError> {
    let row = sqlx::query(
        r#"
        SELECT
            COUNT(CASE WHEN status = 'pending' OR status = 'syncing' THEN 1 END) as pending,
            COUNT(CASE WHEN status = 'failed' THEN 1 END) as failed
        FROM sync_queue
        "#,
    )
    .fetch_one(pool)
    .await?;

    Ok((row.get("pending"), row.get("failed")))
}

/// Recover actions stuck in 'syncing' state after a crash.
///
/// On app startup, any actions left in 'syncing' state were mid-flight when
/// the app crashed. Reset them to 'pending' so they will be retried.
///
/// # Returns
/// Number of recovered actions
pub async fn recover_stale_syncing_actions(pool: &DbPool) -> Result<u64, AppError> {
    let result =
        sqlx::query("UPDATE sync_queue SET status = 'pending' WHERE status = 'syncing'")
            .execute(pool)
            .await?;

    let count = result.rows_affected();
    if count > 0 {
        log::info!("[sync] Recovered {} actions stuck in 'syncing' state", count);
    }

    Ok(count)
}

/// Delete synced actions (cleanup).
///
/// A synced action whose local comment still exists is kept: the sync engine
/// removes that local comment in `upsert_discussions` once the GitLab version
/// has been fetched, and it finds it through this row. Deleting the row first
/// would orphan the local comment next to its GitLab copy.
///
/// # Arguments
/// * `pool` - Database connection pool
///
/// # Returns
/// Number of deleted actions
pub async fn cleanup_synced(pool: &DbPool) -> Result<u64, AppError> {
    let result = sqlx::query(
        r#"
        DELETE FROM sync_queue
        WHERE status = 'synced'
          AND NOT EXISTS (
            SELECT 1 FROM comments
            WHERE comments.id = sync_queue.local_reference_id AND comments.is_local = 1
          )
        "#,
    )
    .execute(pool)
    .await?;

    Ok(result.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    async fn setup_test_db() -> DbPool {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        // Keep the dir alive by leaking it (for test purposes)
        std::mem::forget(dir);

        let pool = crate::db::initialize(&db_path).await.unwrap();

        // Insert a test gitlab instance and MR for foreign key constraints
        sqlx::query(
            "INSERT INTO gitlab_instances (id, url, name, created_at) VALUES (1, 'https://gitlab.com', 'GitLab', 0)"
        )
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            r#"INSERT INTO merge_requests
            (id, instance_id, iid, project_id, title, author_username, source_branch, target_branch, state, web_url, created_at, updated_at, cached_at)
            VALUES (1, 1, 1, 1, 'Test MR', 'user', 'feature', 'main', 'opened', 'https://gitlab.com/mr/1', 0, 0, 0)"#
        )
        .execute(&pool)
        .await
        .unwrap();

        pool
    }

    #[tokio::test]
    async fn test_enqueue_action() {
        let pool = setup_test_db().await;

        let payload = serde_json::to_string(&ApprovalPayload {
            project_id: 1,
            mr_iid: 1,
        })
        .unwrap();

        let action = enqueue_action(
            &pool,
            EnqueueInput {
                mr_id: 1,
                action_type: ActionType::Approve,
                payload,
                local_reference_id: None,
            },
        )
        .await
        .unwrap();

        assert_eq!(action.mr_id, 1);
        assert_eq!(action.action_type, "approve");
        assert_eq!(action.status, "pending");
        assert_eq!(action.retry_count, 0);
    }

    #[tokio::test]
    async fn test_get_pending_actions() {
        let pool = setup_test_db().await;

        // Enqueue two actions
        enqueue_action(
            &pool,
            EnqueueInput {
                mr_id: 1,
                action_type: ActionType::Approve,
                payload: "{}".to_string(),
                local_reference_id: None,
            },
        )
        .await
        .unwrap();

        enqueue_action(
            &pool,
            EnqueueInput {
                mr_id: 1,
                action_type: ActionType::Comment,
                payload: "{}".to_string(),
                local_reference_id: Some(100),
            },
        )
        .await
        .unwrap();

        let pending = get_pending_actions(&pool).await.unwrap();
        assert_eq!(pending.len(), 2);
    }

    #[tokio::test]
    async fn test_mark_synced() {
        let pool = setup_test_db().await;

        let action = enqueue_action(
            &pool,
            EnqueueInput {
                mr_id: 1,
                action_type: ActionType::Approve,
                payload: "{}".to_string(),
                local_reference_id: None,
            },
        )
        .await
        .unwrap();

        claim_action(&pool, action.id).await.unwrap();
        mark_synced(&pool, action.id).await.unwrap();

        let pending = get_pending_actions(&pool).await.unwrap();
        assert_eq!(pending.len(), 0);
    }

    #[tokio::test]
    async fn test_mark_failed_with_retry() {
        let pool = setup_test_db().await;

        let action = enqueue_action(
            &pool,
            EnqueueInput {
                mr_id: 1,
                action_type: ActionType::Comment,
                payload: "{}".to_string(),
                local_reference_id: None,
            },
        )
        .await
        .unwrap();

        // First failure should set back to pending
        mark_failed(&pool, action.id, "Network error")
            .await
            .unwrap();

        let pending = get_pending_actions(&pool).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].retry_count, 1);
        assert_eq!(pending[0].last_error, Some("Network error".to_string()));
    }

    #[tokio::test]
    async fn test_mark_failed_max_retries() {
        let pool = setup_test_db().await;

        let action = enqueue_action(
            &pool,
            EnqueueInput {
                mr_id: 1,
                action_type: ActionType::Comment,
                payload: "{}".to_string(),
                local_reference_id: None,
            },
        )
        .await
        .unwrap();

        // Fail MAX_RETRIES times
        for i in 0..SyncAction::MAX_RETRIES {
            mark_failed(&pool, action.id, &format!("Error {}", i))
                .await
                .unwrap();
        }

        // Should now be permanently failed
        let pending = get_pending_actions(&pool).await.unwrap();
        assert_eq!(pending.len(), 0);

        let failed = get_retryable_actions(&pool).await.unwrap();
        assert_eq!(failed.len(), 0); // Not retryable anymore
    }

    #[tokio::test]
    async fn test_action_counts() {
        let pool = setup_test_db().await;

        // Enqueue some actions
        let action1 = enqueue_action(
            &pool,
            EnqueueInput {
                mr_id: 1,
                action_type: ActionType::Approve,
                payload: "{}".to_string(),
                local_reference_id: None,
            },
        )
        .await
        .unwrap();

        enqueue_action(
            &pool,
            EnqueueInput {
                mr_id: 1,
                action_type: ActionType::Comment,
                payload: "{}".to_string(),
                local_reference_id: None,
            },
        )
        .await
        .unwrap();

        // Mark one as failed (permanently)
        for _ in 0..SyncAction::MAX_RETRIES {
            mark_failed(&pool, action1.id, "Error").await.unwrap();
        }

        let (pending, failed) = get_action_counts(&pool).await.unwrap();
        assert_eq!(pending, 1);
        assert_eq!(failed, 1);
    }

    #[tokio::test]
    async fn test_delete_action() {
        let pool = setup_test_db().await;

        let action = enqueue_action(
            &pool,
            EnqueueInput {
                mr_id: 1,
                action_type: ActionType::Resolve,
                payload: "{}".to_string(),
                local_reference_id: None,
            },
        )
        .await
        .unwrap();

        delete_action(&pool, action.id).await.unwrap();

        let pending = get_pending_actions(&pool).await.unwrap();
        assert_eq!(pending.len(), 0);
    }

    #[tokio::test]
    async fn test_retry_action() {
        let pool = setup_test_db().await;

        let action = enqueue_action(
            &pool,
            EnqueueInput {
                mr_id: 1,
                action_type: ActionType::Comment,
                payload: "{}".to_string(),
                local_reference_id: None,
            },
        )
        .await
        .unwrap();

        // Fail it permanently
        for _ in 0..SyncAction::MAX_RETRIES {
            mark_failed(&pool, action.id, "Error").await.unwrap();
        }

        // Retry it
        retry_action(&pool, action.id).await.unwrap();

        let pending = get_pending_actions(&pool).await.unwrap();
        assert_eq!(pending.len(), 1);
    }

    #[tokio::test]
    async fn test_mark_discarded() {
        let pool = setup_test_db().await;

        let action = enqueue_action(
            &pool,
            EnqueueInput {
                mr_id: 1,
                action_type: ActionType::Approve,
                payload: "{}".to_string(),
                local_reference_id: None,
            },
        )
        .await
        .unwrap();

        // Discard the action
        mark_discarded(&pool, action.id, "MR was merged")
            .await
            .unwrap();

        // Should not appear in pending actions
        let pending = get_pending_actions(&pool).await.unwrap();
        assert_eq!(pending.len(), 0);

        // Should not appear in retryable actions
        let retryable = get_retryable_actions(&pool).await.unwrap();
        assert_eq!(retryable.len(), 0);

        // Should have the correct status and error message in the database
        let row = sqlx::query("SELECT status, last_error FROM sync_queue WHERE id = ?")
            .bind(action.id)
            .fetch_one(&pool)
            .await
            .unwrap();

        let status: String = row.get("status");
        let last_error: String = row.get("last_error");

        assert_eq!(status, "discarded");
        assert_eq!(last_error, "MR was merged");
    }

    #[tokio::test]
    async fn test_action_counts_excludes_discarded() {
        let pool = setup_test_db().await;

        // Create one pending and one discarded action
        let action1 = enqueue_action(
            &pool,
            EnqueueInput {
                mr_id: 1,
                action_type: ActionType::Comment,
                payload: "{}".to_string(),
                local_reference_id: None,
            },
        )
        .await
        .unwrap();

        enqueue_action(
            &pool,
            EnqueueInput {
                mr_id: 1,
                action_type: ActionType::Approve,
                payload: "{}".to_string(),
                local_reference_id: None,
            },
        )
        .await
        .unwrap();

        // Discard the first action
        mark_discarded(&pool, action1.id, "MR was closed")
            .await
            .unwrap();

        // Only the pending action should be counted
        let (pending, failed) = get_action_counts(&pool).await.unwrap();
        assert_eq!(pending, 1);
        assert_eq!(failed, 0);
    }

    #[tokio::test]
    async fn test_get_pending_actions_by_type() {
        let pool = setup_test_db().await;

        // Enqueue one Approve and two Comment actions
        enqueue_action(
            &pool,
            EnqueueInput {
                mr_id: 1,
                action_type: ActionType::Approve,
                payload: "{}".to_string(),
                local_reference_id: None,
            },
        )
        .await
        .unwrap();

        enqueue_action(
            &pool,
            EnqueueInput {
                mr_id: 1,
                action_type: ActionType::Comment,
                payload: "{}".to_string(),
                local_reference_id: None,
            },
        )
        .await
        .unwrap();

        enqueue_action(
            &pool,
            EnqueueInput {
                mr_id: 1,
                action_type: ActionType::Comment,
                payload: "{}".to_string(),
                local_reference_id: None,
            },
        )
        .await
        .unwrap();

        // Filter by Approve — should return only 1
        let approvals = get_pending_actions_by_type(&pool, ActionType::Approve)
            .await
            .unwrap();
        assert_eq!(approvals.len(), 1);
        assert_eq!(approvals[0].action_type, "approve");

        // Filter by Comment — should return 2
        let comments = get_pending_actions_by_type(&pool, ActionType::Comment)
            .await
            .unwrap();
        assert_eq!(comments.len(), 2);

        // Filter by Resolve — should return 0 (empty vec, not error)
        let resolves = get_pending_actions_by_type(&pool, ActionType::Resolve)
            .await
            .unwrap();
        assert_eq!(resolves.len(), 0);
    }

    #[tokio::test]
    async fn test_recover_stale_syncing_actions() {
        let pool = setup_test_db().await;

        // Create 3 actions: one pending, one syncing, one failed
        let pending_action = enqueue_action(
            &pool,
            EnqueueInput {
                mr_id: 1,
                action_type: ActionType::Approve,
                payload: "{}".to_string(),
                local_reference_id: None,
            },
        )
        .await
        .unwrap();

        let syncing_action = enqueue_action(
            &pool,
            EnqueueInput {
                mr_id: 1,
                action_type: ActionType::Comment,
                payload: "{}".to_string(),
                local_reference_id: None,
            },
        )
        .await
        .unwrap();

        let failed_action = enqueue_action(
            &pool,
            EnqueueInput {
                mr_id: 1,
                action_type: ActionType::Resolve,
                payload: "{}".to_string(),
                local_reference_id: None,
            },
        )
        .await
        .unwrap();

        // Set one to syncing, one to failed
        claim_action(&pool, syncing_action.id).await.unwrap();
        for _ in 0..SyncAction::MAX_RETRIES {
            mark_failed(&pool, failed_action.id, "Error").await.unwrap();
        }

        // Verify initial states
        let row = sqlx::query("SELECT status FROM sync_queue WHERE id = ?")
            .bind(syncing_action.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row.get::<String, _>("status"), "syncing");

        // Run recovery
        let recovered = recover_stale_syncing_actions(&pool).await.unwrap();
        assert_eq!(recovered, 1);

        // Verify only the syncing action was reset to pending
        let row = sqlx::query("SELECT status FROM sync_queue WHERE id = ?")
            .bind(syncing_action.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row.get::<String, _>("status"), "pending");

        // Pending action should still be pending
        let row = sqlx::query("SELECT status FROM sync_queue WHERE id = ?")
            .bind(pending_action.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row.get::<String, _>("status"), "pending");

        // Failed action should still be failed
        let row = sqlx::query("SELECT status FROM sync_queue WHERE id = ?")
            .bind(failed_action.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row.get::<String, _>("status"), "failed");
    }

    #[tokio::test]
    async fn test_cleanup_synced_keeps_rows_until_local_comment_is_replaced() {
        let pool = setup_test_db().await;

        // A local (optimistic) comment and its synced comment action, plus an
        // unrelated synced approval.
        sqlx::query(
            r#"INSERT INTO comments (id, mr_id, author_username, body, resolved, resolvable,
                                     system, created_at, updated_at, cached_at, is_local)
            VALUES (-42, 1, 'user', 'hello', 0, 1, 0, 0, 0, 0, 1)"#,
        )
        .execute(&pool)
        .await
        .unwrap();

        let comment_action = enqueue_action(
            &pool,
            EnqueueInput {
                mr_id: 1,
                action_type: ActionType::Comment,
                payload: "{}".to_string(),
                local_reference_id: Some(-42),
            },
        )
        .await
        .unwrap();
        let approve_action = enqueue_action(
            &pool,
            EnqueueInput {
                mr_id: 1,
                action_type: ActionType::Approve,
                payload: "{}".to_string(),
                local_reference_id: None,
            },
        )
        .await
        .unwrap();
        mark_synced(&pool, comment_action.id).await.unwrap();
        mark_synced(&pool, approve_action.id).await.unwrap();

        // The local comment still exists, so its synced row must survive:
        // upsert_discussions needs it to recognise the local duplicate once
        // the GitLab version is fetched.
        assert_eq!(cleanup_synced(&pool).await.unwrap(), 1);
        let remaining: Vec<i64> = sqlx::query_scalar("SELECT id FROM sync_queue")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(remaining, vec![comment_action.id]);

        // Once the local comment is replaced, the row can go.
        sqlx::query("DELETE FROM comments WHERE id = -42")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(cleanup_synced(&pool).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn test_drop_obsolete_actions() {
        const THREAD: &str = r#"{"discussion_id":"a"}"#;
        const NOTE: &str = r#"{"note_id":7,"body":"x"}"#;
        // (older, newer, is the older one dropped)
        let cases = [
            ((ActionType::Approve, "{}"), (ActionType::Approve, r#"{"action":"unapprove"}"#), true),
            ((ActionType::Resolve, THREAD), (ActionType::Unresolve, THREAD), true),
            ((ActionType::Resolve, THREAD), (ActionType::Unresolve, r#"{"discussion_id":"b"}"#), false),
            ((ActionType::EditComment, NOTE), (ActionType::EditComment, NOTE), true),
            ((ActionType::EditComment, NOTE), (ActionType::DeleteComment, r#"{"note_id":7}"#), true),
            ((ActionType::EditComment, NOTE), (ActionType::DeleteComment, r#"{"note_id":8}"#), false),
            ((ActionType::DeleteComment, r#"{"note_id":7}"#), (ActionType::EditComment, NOTE), false),
            ((ActionType::Comment, NOTE), (ActionType::Comment, NOTE), false),
            ((ActionType::Reply, THREAD), (ActionType::Reply, THREAD), false),
        ];
        for (older, newer, dropped) in cases {
            // Whatever became of the newer one
            for newer_status in ["pending", "syncing", "synced", "failed"] {
                let pool = setup_test_db().await;
                let mut ids = Vec::new();
                for (action_type, payload) in [older, newer] {
                    let input = EnqueueInput {
                        mr_id: 1,
                        action_type,
                        payload: payload.to_string(),
                        local_reference_id: None,
                    };
                    ids.push(enqueue_action(&pool, input).await.unwrap().id);
                }
                sqlx::query("UPDATE sync_queue SET status = ? WHERE id = ?")
                    .bind(newer_status)
                    .bind(ids[1])
                    .execute(&pool)
                    .await
                    .unwrap();

                drop_obsolete_actions(&pool).await.unwrap();
                let case = format!("{older:?} {newer:?} {newer_status}");
                assert_eq!(action_exists(&pool, ids[0]).await.unwrap(), !dropped, "{case}");
                assert!(action_exists(&pool, ids[1]).await.unwrap(), "{case}");
            }
        }
    }
}
