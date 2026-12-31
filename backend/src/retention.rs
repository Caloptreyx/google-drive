//! Keeping backups within count, age and size limits in Drive and removing duplicates.
//!
//! Runs after every successful push rather than on a timer: a push is the moment new
//! files appear, it already holds a live token and the server's identity, and doing it
//! here means the bounds hold continuously without a second worker. A push that fails
//! never prunes - trimming the copies you have while the new one didn't land is exactly
//! the wrong trade.
//!
//! Selection is by the `appProperties` server tag stamped on every upload (see
//! [`crate::google::list_server_files`]), so it works across flat and per-server folder
//! layouts alike, and files this extension never created are simply invisible to it.
//! Everything pruned goes to Drive's *trash*, recoverable for thirty days.

use std::collections::{HashMap, HashSet};
use shared::State;
use sqlx::Row;

use crate::{
    google::{self, BACKUP_PROPERTY, FileMetadata, SERVER_PROPERTY},
    models::GDriveConnection,
    settings, tokens,
};

const GIB: i64 = 1024 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RetentionLimits {
    /// Keep at most this many copies per server; 0 = unlimited.
    pub keep_copies: i64,
    /// Drop copies older than this many days; 0 = unlimited.
    pub keep_age_days: i64,
    /// Keep at most this many bytes per server; 0 = unlimited.
    pub keep_max_bytes: i64,
}

impl RetentionLimits {
    pub fn from_gb(keep_copies: i64, keep_age_days: i64, keep_max_gb: i64) -> Self {
        Self {
            keep_copies,
            keep_age_days,
            keep_max_bytes: keep_max_gb.max(0).saturating_mul(GIB),
        }
    }
}

/// Newest-first ordering helper used by both per-server and account-wide pruning.
fn newest_first(mut files: Vec<FileMetadata>) -> Vec<FileMetadata> {
    files.sort_by(|a, b| {
        b.created_time
            .cmp(&a.created_time)
            .then_with(|| b.id.cmp(&a.id))
    });
    files
}

/// Decide which of a server's Drive copies are duplicates or over a retention bound.
///
/// `files` must arrive newest-first (as `list_server_files` orders them: `createdTime desc`).
/// Kept for tests that only set a count bound; production code uses [`files_to_prune_with`].
#[cfg(test)]
pub fn files_to_prune(files: &[FileMetadata], keep: i64) -> Vec<String> {
    files_to_prune_with(
        files,
        RetentionLimits {
            keep_copies: keep,
            ..Default::default()
        },
        chrono::Utc::now(),
    )
}

/// Same as [`files_to_prune`] but also enforces an age limit and a byte budget.
///
/// Deduplication rules stay identical: zero-byte files, duplicate backup UUIDs (newest
/// wins) and duplicate untagged names are always pruned. For unique copies the count,
/// age and size bounds are applied in newest-first order, so the freshest copy is kept
/// even when it alone exceeds the size budget.
pub fn files_to_prune_with(
    files: &[FileMetadata],
    limits: RetentionLimits,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<String> {
    let mut to_prune = Vec::new();
    let mut seen_backups = HashSet::new();
    let mut seen_names = HashSet::new();
    let mut kept_count: usize = 0;
    let mut kept_bytes: i64 = 0;
    let mut size_full = false;
    let cutoff = (limits.keep_age_days > 0)
        .then(|| now - chrono::Duration::days(limits.keep_age_days));

    for file in files {
        if file.size == Some(0) {
            to_prune.push(file.id.to_string());
            continue;
        }

        let backup_uuid = file.app_properties.as_ref().and_then(|props| {
            props.get(BACKUP_PROPERTY).map(|s| s.as_str())
        });

        let is_duplicate = match backup_uuid {
            Some(uuid) => !seen_backups.insert(uuid.to_string()),
            None => !seen_names.insert(file.name.to_string()),
        };

        if is_duplicate {
            to_prune.push(file.id.to_string());
            continue;
        }

        if limits.keep_copies > 0 && kept_count >= limits.keep_copies as usize {
            to_prune.push(file.id.to_string());
            continue;
        }

        if let Some(cutoff) = cutoff
            && file.created_time.is_some_and(|created| created < cutoff)
        {
            to_prune.push(file.id.to_string());
            continue;
        }

        let size = file.size.unwrap_or(0).max(0);
        if limits.keep_max_bytes > 0 && kept_count > 0 && (size_full || kept_bytes.saturating_add(size) > limits.keep_max_bytes) {
            size_full = true;
            to_prune.push(file.id.to_string());
            continue;
        }

        kept_count += 1;
        kept_bytes = kept_bytes.saturating_add(size);
    }

    to_prune
}

fn effective_limits(connection: &GDriveConnection, admin: &settings::GDriveSettingsData) -> RetentionLimits {
    RetentionLimits::from_gb(
        connection.keep_copies.unwrap_or(admin.keep_copies),
        connection.keep_age_days.unwrap_or(admin.keep_age_days),
        connection.keep_max_gb.unwrap_or(admin.keep_max_gb),
    )
}

pub async fn enforce_with(
    state: &State,
    user_uuid: uuid::Uuid,
    server_uuid: uuid::Uuid,
    limits: RetentionLimits,
    just_uploaded: &str,
) -> Result<usize, anyhow::Error> {
    let connection = GDriveConnection::by_user_uuid(&state.database, user_uuid)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the Google Drive account is no longer linked"))?;

    let client = tokens::client()?;
    let access_token = tokens::access_token(&client, state, &connection).await?;

    let files = google::list_server_files(&client, &access_token, &server_uuid.to_string()).await?;
    delete_pruned(
        &client,
        &access_token,
        user_uuid,
        Some(server_uuid),
        &files_to_prune_with(&files, limits, chrono::Utc::now()),
        just_uploaded,
    )
    .await
}

async fn delete_pruned(
    client: &reqwest::Client,
    access_token: &str,
    user_uuid: uuid::Uuid,
    server_uuid: Option<uuid::Uuid>,
    prunables: &[String],
    just_uploaded: &str,
) -> Result<usize, anyhow::Error> {
    let mut pruned_count = 0;
    for file_id in prunables {
        if file_id == just_uploaded {
            continue;
        }
        if let Err(err) = google::delete_file(client, access_token, file_id).await {
            tracing::warn!(
                user = %user_uuid,
                server = ?server_uuid,
                file = %file_id,
                "failed to prune old or duplicate file: {err:#}"
            );
        } else {
            pruned_count += 1;
            tracing::info!(
                user = %user_uuid,
                server = ?server_uuid,
                file = %file_id,
                "pruned a duplicate or old google drive copy past retention bound"
            );
        }
    }
    Ok(pruned_count)
}

/// Account-wide cap: whichever server a file came from, only the newest files totalling
/// `max_bytes` survive. Only files carrying this extension's tags participate, so a
/// user's unrelated files (or files in an old layout) are never touched.
pub async fn enforce_user_cap(
    state: &State,
    user_uuid: uuid::Uuid,
    max_user_gb: i64,
    just_uploaded: &str,
) -> Result<usize, anyhow::Error> {
    if max_user_gb <= 0 {
        return Ok(0);
    }
    let cap = max_user_gb.saturating_mul(GIB);

    let connection = GDriveConnection::by_user_uuid(&state.database, user_uuid)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the Google Drive account is no longer linked"))?;
    let client = tokens::client()?;
    let access_token = tokens::access_token(&client, state, &connection).await?;

    let server_rows = sqlx::query("SELECT uuid FROM servers WHERE owner_uuid = $1")
        .bind(user_uuid)
        .fetch_all(state.database.read())
        .await?;

    let mut files: Vec<FileMetadata> = Vec::new();
    for row in server_rows {
        let server_uuid: uuid::Uuid = row.try_get("uuid")?;
        match google::list_server_files(&client, &access_token, &server_uuid.to_string()).await {
            Ok(mut server_files) => files.append(&mut server_files),
            Err(err) => {
                tracing::warn!(user = %user_uuid, server = %server_uuid, "failed to list files for account cap: {err:#}");
            }
        }
    }

    let mut files = newest_first(files);
    // A file can have the same backup uuid once per server; dedupe by id only, and let
    // duplicates still count until the per-server pass removes them.
    let mut seen_ids = HashSet::new();
    files.retain(|file| seen_ids.insert(file.id.to_string()));

    let mut total: i64 = 0;
    let mut prunables = Vec::new();
    for file in files {
        if file.size == Some(0) {
            prunables.push(file.id.to_string());
            continue;
        }
        let size = file.size.unwrap_or(0).max(0);
        if total.saturating_add(size) > cap && total > 0 {
            prunables.push(file.id.to_string());
        } else {
            total = total.saturating_add(size);
        }
    }

    delete_pruned(&client, &access_token, user_uuid, None, &prunables, just_uploaded).await
}

/// Clean up duplicates and enforce retention bounds for all servers belonging to a user.
pub async fn clean_user_backups(
    state: &State,
    user_uuid: uuid::Uuid,
) -> Result<usize, anyhow::Error> {
    let connection = GDriveConnection::by_user_uuid(&state.database, user_uuid)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the Google Drive account is no longer linked"))?;

    let admin = settings::current(state).await?;
    let limits = effective_limits(&connection, &admin);

    let server_rows = sqlx::query("SELECT uuid FROM servers WHERE owner_uuid = $1")
        .bind(user_uuid)
        .fetch_all(state.database.read())
        .await?;

    let mut total_pruned = 0;
    for row in server_rows {
        let server_uuid: uuid::Uuid = row.try_get("uuid")?;
        match enforce_with(state, user_uuid, server_uuid, limits, "").await {
            Ok(count) => total_pruned += count,
            Err(err) => {
                tracing::warn!(
                    user = %user_uuid,
                    server = %server_uuid,
                    "failed to enforce retention for server: {err:#}"
                );
            }
        }
    }

    total_pruned += enforce_user_cap(state, user_uuid, admin.max_user_gb, "").await?;

    Ok(total_pruned)
}

/// Expose per-server effective limits for the upload path without duplicating the
/// admin/connection override rules there.
pub async fn effective_limits_for(
    state: &State,
    user_uuid: uuid::Uuid,
) -> Result<(RetentionLimits, i64), anyhow::Error> {
    let admin = settings::current(state).await?;
    let connection = GDriveConnection::by_user_uuid(&state.database, user_uuid)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the Google Drive account is no longer linked"))?;
    Ok((effective_limits(&connection, &admin), admin.max_user_gb))
}

/// Small helper for tests and diagnostics: map server uuid -> newest file.
#[allow(dead_code)]
pub fn newest_by_server(files: &[FileMetadata]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for file in newest_first(files.to_vec()) {
        if let Some(server) = file
            .app_properties
            .as_ref()
            .and_then(|props| props.get(SERVER_PROPERTY))
        {
            out.entry(server.to_string())
                .or_insert_with(|| file.id.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use compact_str::CompactString;
    use super::*;

    fn at(days_ago: i64) -> Option<chrono::DateTime<chrono::Utc>> {
        Some(chrono::Utc::now() - chrono::Duration::days(days_ago))
    }

    fn file(id: &str) -> FileMetadata {
        FileMetadata {
            id: id.into(),
            name: format!("{id}.tar.gz").into(),
            size: Some(1024),
            created_time: None,
            modified_time: None,
            mime_type: None,
            app_properties: None,
        }
    }

    fn file_with_backup(id: &str, backup_uuid: &str, size: i64) -> FileMetadata {
        let mut props = BTreeMap::new();
        props.insert(CompactString::from(BACKUP_PROPERTY), CompactString::from(backup_uuid));
        FileMetadata {
            id: id.into(),
            name: format!("{backup_uuid}.tar.gz").into(),
            size: Some(size),
            created_time: None,
            modified_time: None,
            mime_type: None,
            app_properties: Some(props),
        }
    }

    #[test]
    fn zero_keep_prunes_nothing_when_unique() {
        let files = vec![file("new"), file("mid"), file("old")];
        assert!(files_to_prune(&files, 0).is_empty());
        assert!(files_to_prune(&files, -1).is_empty());
    }

    #[test]
    fn zero_byte_files_are_pruned() {
        let mut f1 = file("zero1");
        f1.size = Some(0);
        let f2 = file("valid");
        let mut f3 = file("zero2");
        f3.size = Some(0);

        let files = vec![f1, f2, f3];
        assert_eq!(files_to_prune(&files, 0), vec!["zero1", "zero2"]);
    }

    #[test]
    fn duplicate_backup_uuids_pruned_even_with_zero_keep() {
        let f1 = file_with_backup("newest_copy", "backup-1", 100);
        let f2 = file_with_backup("older_copy", "backup-1", 100);
        let f3 = file_with_backup("other_backup", "backup-2", 200);

        let files = vec![f1, f2, f3];
        assert_eq!(files_to_prune(&files, 0), vec!["older_copy"]);
    }

    #[test]
    fn untagged_duplicate_filenames_pruned() {
        let f1 = file("same_name");
        let f2 = file("same_name");
        let f3 = file("other");

        let files = vec![f1, f2, f3];
        assert_eq!(files_to_prune(&files, 0), vec!["same_name"]);
    }

    #[test]
    fn newest_survive_and_oldest_go() {
        let files = vec![file("newest"), file("mid"), file("old"), file("oldest")];
        assert_eq!(files_to_prune(&files, 2), vec!["old", "oldest"]);
    }

    #[test]
    fn keep_at_or_above_the_count_prunes_nothing() {
        let files = vec![file("a"), file("b")];
        assert!(files_to_prune(&files, 2).is_empty());
        assert!(files_to_prune(&files, 99).is_empty());
    }

    #[test]
    fn keep_one_leaves_exactly_the_newest() {
        let files = vec![file("newest"), file("older")];
        assert_eq!(files_to_prune(&files, 1), vec!["older"]);
    }

    #[test]
    fn duplicates_and_retention_combined() {
        let f1 = file_with_backup("b1_new", "backup-1", 100);
        let f2 = file_with_backup("b1_dup", "backup-1", 100);
        let f3 = file_with_backup("b2", "backup-2", 100);
        let f4 = file_with_backup("b3", "backup-3", 100);

        let files = vec![f1, f2, f3, f4];
        assert_eq!(files_to_prune(&files, 2), vec!["b1_dup", "b3"]);
    }

    #[test]
    fn age_limit_drops_old_unique_copies_and_keeps_recent() {
        let mut newest = file("newest");
        newest.created_time = at(1);
        let mut old = file("old");
        old.created_time = at(10);
        let files = vec![newest, old];

        let limits = RetentionLimits {
            keep_age_days: 5,
            ..Default::default()
        };
        assert_eq!(files_to_prune_with(&files, limits, chrono::Utc::now()), vec!["old"]);
    }

    #[test]
    fn size_budget_keeps_newest_then_drops_overflow() {
        let mut a = file("newest");
        a.size = Some(600);
        let mut b = file("mid");
        b.size = Some(600);
        let mut c = file("old");
        c.size = Some(100);
        let files = vec![a, b, c];

        let limits = RetentionLimits {
            keep_max_bytes: 1000,
            ..Default::default()
        };
        assert_eq!(files_to_prune_with(&files, limits, chrono::Utc::now()), vec!["mid", "old"]);
    }

    #[test]
    fn oversized_newest_is_still_kept() {
        let mut a = file("newest");
        a.size = Some(5000);
        let mut b = file("old");
        b.size = Some(10);
        let files = vec![a, b];
        let limits = RetentionLimits {
            keep_max_bytes: 1000,
            ..Default::default()
        };
        assert_eq!(files_to_prune_with(&files, limits, chrono::Utc::now()), vec!["old"]);
    }
}
