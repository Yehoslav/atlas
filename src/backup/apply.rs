use super::*;

use std::{
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use axum::{
    Json,
    extract::{Path as AxumPath, State},
    http::HeaderMap,
};
use tokio::{fs as async_fs, io::AsyncWriteExt};

use crate::{AppState, api, error::ApiError, media::sha256_file};

#[derive(Clone, Debug, Deserialize, Serialize)]
struct RestoreJournal {
    upload_id: String,
}

/// Marks the instance as applying a restore, and clears it however the task
/// ends. New requests use the flag to fail fast instead of queueing.
struct RestorePending {
    flag: std::sync::Arc<AtomicBool>,
}

impl RestorePending {
    fn new(flag: std::sync::Arc<AtomicBool>) -> Self {
        flag.store(true, Ordering::Release);
        Self { flag }
    }
}

impl Drop for RestorePending {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

/// `POST /api/v1/backups/restore/{upload_id}/apply` — the swap.
#[utoipa::path(
    post,
    path = "/api/v1/backups/restore/{upload_id}/apply",
    params(("upload_id" = String, Path, description = "The validated upload id.")),
    responses((status = 200, description = "The bundle was applied.", body = AppliedRestore),
        (status = 401, description = "Missing or invalid token.", body = crate::error::ErrorResponse),
        (status = 404, description = "No validated upload with that id.", body = crate::error::ErrorResponse),
        (status = 422, description = "The staged upload no longer validates.", body = crate::error::ErrorResponse),
        (status = 503, description = "In-flight requests still hold the instance open; retry later.", body = crate::error::ErrorResponse),
        (status = 500, description = "The swap failed; the live instance was restored.", body = crate::error::ErrorResponse))
)]
pub(crate) async fn apply_restore(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(upload_id): AxumPath<String>,
) -> Result<Json<AppliedRestore>, ApiError> {
    api::authorize(&state, &headers).await?;
    let upload_id = parse_upload_id(&upload_id)?;
    // Detach the swap from the connection: a disconnect must not release the
    // write gate or abort the file moves halfway through.
    tokio::spawn(async move {
        // New requests fail fast while this flag is set; the wait below is
        // only for requests already in flight when the apply started.
        let _pending = RestorePending::new(state.restore_pending.clone());
        let _gate = tokio::time::timeout(
            RESTORE_GATE_TIMEOUT,
            state.restore_gate.write(),
        )
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "restore_busy",
                "A request is still holding the instance open; retry the restore when it finishes.",
            )
        })?;
        apply_inner(&state, &upload_id).await
    })
    .await
    .map_err(ApiError::internal)?
}

async fn apply_inner(state: &AppState, upload_id: &str) -> Result<Json<AppliedRestore>, ApiError> {
    let directory = state.restore_staging_dir(upload_id);
    let tree = directory.join("tree");
    let report_path = directory.join("report.json");
    let report_bytes = async_fs::read(&report_path).await.map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            restore_not_found()
        } else {
            ApiError::internal(error)
        }
    })?;
    let report: RestoreReport =
        serde_json::from_slice(&report_bytes).map_err(ApiError::internal)?;

    // Recheck the database and the cross-reference; staging is private, but a
    // restore is the one operation that replaces the whole instance, so the
    // cheap checks run again rather than trusting a file written earlier.
    let database = tree.join(DATABASE_MEMBER);
    let inspection = crate::store::Store::inspect_snapshot(&database)
        .await
        .map_err(|error| invalid_backup(format!("The staged database is invalid: {error}")))?;
    let actual_sha256 = sha256_file(&database).await.map_err(ApiError::internal)?;
    if actual_sha256 != report.database_sha256 {
        return Err(invalid_backup(
            "The staged database no longer matches the validated upload.",
        ));
    }
    verify_directories(
        &tree,
        &inspection.live_asset_ids,
        &inspection.trashed_asset_ids,
    )?;

    let data_dir = state.config().data_dir.clone();
    let live_db = data_dir.join(DATABASE_MEMBER);
    let rollback = directory.join("rollback");
    async_fs::create_dir_all(&rollback)
        .await
        .map_err(ApiError::internal)?;

    // From here on a crash is recoverable only if startup can tell that a
    // swap was in progress. The journal is written and fsynced before any
    // live path moves, and removed only after the new database is open and
    // verified.
    write_journal(&data_dir, upload_id)
        .await
        .map_err(ApiError::internal)?;

    // Stop the pool before moving the database file: an open SQLite handle
    // with a `-wal` beside it would otherwise follow the wrong file.
    //
    // Credentials belong to this instance, not to the media snapshot: keep the
    // current rows so a restore cannot resurrect a token revoked since the
    // bundle was written.
    let current_tokens = state
        .store
        .list_api_tokens()
        .await
        .map_err(ApiError::internal)?;
    state.store.close_pool().await;

    let swapped = swap_in(&data_dir, &tree, &rollback, &live_db).await;
    if let Err(error) = swapped {
        if let Err(rollback_error) =
            rollback_and_reload(state, &data_dir, &rollback, &live_db).await
        {
            tracing::error!(
                ?rollback_error,
                "restore swap failed and rollback also failed; leaving the journal for startup"
            );
            return Err(ApiError::internal(
                "The restore failed mid-swap and the previous files could not be restored; restart Atlas to recover from the journal.",
            ));
        }
        return Err(error);
    }

    if let Err(error) = state.store.reload(&live_db).await {
        tracing::error!(%error, "restored database failed to open; rolling the swap back");
        if let Err(rollback_error) =
            rollback_and_reload(state, &data_dir, &rollback, &live_db).await
        {
            tracing::error!(
                ?rollback_error,
                "restore rollback failed; live instance needs manual recovery"
            );
            return Err(ApiError::internal(
                "The restored database failed and the previous files could not be restored; stop Atlas and recover from the deployment runbook.",
            ));
        }
        return Err(invalid_backup(format!(
            "The restored database could not be opened: {error}"
        )));
    }

    // Credentials are instance-local. Replace the bundle's snapshot with the
    // rows this process had, then let the environment token apply if the
    // instance had no token at all.
    if let Err(error) = state.store.replace_api_tokens(&current_tokens).await {
        tracing::error!(%error, "could not preserve API tokens across restore; rolling back");
        if let Err(rollback_error) =
            rollback_and_reload(state, &data_dir, &rollback, &live_db).await
        {
            tracing::error!(
                ?rollback_error,
                "restore rollback failed; live instance needs manual recovery"
            );
            return Err(ApiError::internal(
                "The restored database failed and the previous files could not be restored; stop Atlas and recover from the deployment runbook.",
            ));
        }
        return Err(ApiError::internal(
            "The restore could not preserve the current API tokens; the previous instance was restored.",
        ));
    }
    if let Err(error) = state.seed_environment_token().await {
        tracing::error!(%error, "could not apply the environment token after restore; rolling back");
        if let Err(rollback_error) =
            rollback_and_reload(state, &data_dir, &rollback, &live_db).await
        {
            tracing::error!(
                ?rollback_error,
                "restore rollback failed; live instance needs manual recovery"
            );
            return Err(ApiError::internal(
                "The restored database failed and the previous files could not be restored; stop Atlas and recover from the deployment runbook.",
            ));
        }
        return Err(ApiError::internal(
            "The restore could not apply the environment token; the previous instance was restored.",
        ));
    }
    tracing::info!(
        tokens = current_tokens.len(),
        "preserved the running API tokens across the restore"
    );

    // The new database opened and passed its checks. Removing the journal is
    // the commit point: from here a restart keeps the restored instance.
    if let Err(error) = remove_journal(&data_dir).await {
        tracing::error!(%error, "could not commit the restore journal; rolling back");
        if let Err(rollback_error) =
            rollback_and_reload(state, &data_dir, &rollback, &live_db).await
        {
            tracing::error!(
                ?rollback_error,
                "restore rollback failed after journal commit error"
            );
            return Err(ApiError::internal(
                "The restore could not be committed and the previous files could not be restored; stop Atlas and recover from the deployment runbook.",
            ));
        }
        return Err(ApiError::internal(
            "The restore could not be committed; the previous instance was restored.",
        ));
    }

    // Stop jobs selected from the replaced database before they write into
    // the restored one, then give the jobs carried by the bundle a chance to
    // resume exactly as a restart would.
    state.restore_epoch.fetch_add(1, Ordering::SeqCst);
    // In-flight upload originals are not in the bundle. Fail those jobs before
    // recovery sweeps their upload directories, then resume the re-render and
    // prune jobs the bundle itself carries.
    crate::api::fail_restored_upload_jobs(state).await;
    if let Err(error) = crate::recover_incomplete_storage(&data_dir, &state.store).await {
        tracing::error!(%error, "post-restore recovery failed; the service is serving the restored snapshot");
    }
    crate::api::resume_re_render_jobs(state.clone()).await;
    crate::prune::resume_prune_jobs(state.clone()).await;

    tracing::info!(
        upload = %upload_id,
        assets = report.counts.assets,
        "applied a restore"
    );
    Ok(Json(AppliedRestore {
        upload_id: upload_id.to_owned(),
        counts: report.counts.clone(),
        warnings: report.warnings,
    }))
}

/// Close the pool, put the previous files back, and reopen the old database.
///
/// A failure here leaves the journal in place and deliberately leaves the
/// store closed: opening a missing `atlas.sqlite3` with `create_if_missing`
/// would publish an empty database, which is worse than refusing requests
/// until a restart runs journal recovery.
async fn rollback_and_reload(
    state: &AppState,
    data_dir: &Path,
    rollback: &Path,
    live_db: &Path,
) -> Result<(), ApiError> {
    state.store.close_pool().await;
    swap_back(data_dir, rollback, live_db).await?;
    state
        .store
        .reload(live_db)
        .await
        .map_err(ApiError::internal)?;
    let _ = remove_journal(data_dir).await;
    Ok(())
}

/// Move the live directories and database aside, then move the staged ones
/// in. The staged database rename is the last step and the commit point; the
/// journal still exists until the new database has been opened and checked, so
/// a crash anywhere in this sequence is rolled back at startup.
async fn swap_in(
    data_dir: &Path,
    tree: &Path,
    rollback: &Path,
    live_db: &Path,
) -> Result<(), ApiError> {
    for name in [ASSETS_MEMBER, TRASH_MEMBER] {
        let live = data_dir.join(name);
        let saved = rollback.join(name);
        if async_fs::symlink_metadata(&live).await.is_ok() {
            async_fs::rename(&live, &saved)
                .await
                .map_err(ApiError::internal)?;
        }
        let staged = tree.join(name);
        if async_fs::symlink_metadata(&staged).await.is_ok() {
            async_fs::rename(&staged, &live)
                .await
                .map_err(ApiError::internal)?;
        } else {
            async_fs::create_dir_all(&live)
                .await
                .map_err(ApiError::internal)?;
        }
    }

    // The old database goes aside after the directories, so if a crash
    // happens before this point the live database is still the old one and
    // the journal can simply restore the directories.
    for suffix in ["", "-wal", "-shm"] {
        let from = PathBuf::from(format!("{}{suffix}", live_db.display()));
        if async_fs::symlink_metadata(&from).await.is_ok() {
            let to = rollback.join(format!("atlas.sqlite3{suffix}"));
            async_fs::rename(&from, &to)
                .await
                .map_err(ApiError::internal)?;
        }
    }
    // Commit point: the database that matches the directories just moved in.
    async_fs::rename(tree.join(DATABASE_MEMBER), live_db)
        .await
        .map_err(ApiError::internal)?;
    Ok(())
}

/// Put the previous database and directories back after a failed swap.
async fn swap_back(data_dir: &Path, rollback: &Path, live_db: &Path) -> Result<(), ApiError> {
    swap_back_io(data_dir, rollback, live_db)
        .await
        .map_err(ApiError::internal)
}

async fn swap_back_io(data_dir: &Path, rollback: &Path, live_db: &Path) -> io::Result<()> {
    // Only touch the live database if the swap actually moved it aside. A
    // failure before that point leaves the old file where it is.
    let saved_main = rollback.join("atlas.sqlite3");
    if async_fs::symlink_metadata(&saved_main).await.is_ok() {
        // Remove whatever database the failed attempt opened, including a WAL
        // the old snapshot did not have; restoring the old `-wal`/`-shm`
        // beside a different main file would be worse than having none.
        for suffix in ["", "-wal", "-shm"] {
            let live = PathBuf::from(format!("{}{suffix}", live_db.display()));
            let _ = async_fs::remove_file(&live).await;
        }
        for suffix in ["", "-wal", "-shm"] {
            let saved = rollback.join(format!("atlas.sqlite3{suffix}"));
            if async_fs::symlink_metadata(&saved).await.is_ok() {
                let live = PathBuf::from(format!("{}{suffix}", live_db.display()));
                async_fs::rename(&saved, &live).await?;
            }
        }
    }
    for name in [ASSETS_MEMBER, TRASH_MEMBER] {
        let live = data_dir.join(name);
        let saved = rollback.join(name);
        if async_fs::symlink_metadata(&saved).await.is_ok() {
            // The staged directory is live; discard it before restoring the
            // previous one under the same name.
            if async_fs::symlink_metadata(&live).await.is_ok() {
                async_fs::remove_dir_all(&live).await?;
            }
            async_fs::rename(&saved, &live).await?;
        }
    }
    Ok(())
}

pub(super) fn journal_path(data_dir: &Path) -> PathBuf {
    data_dir.join(RESTORE_JOURNAL)
}

pub(super) async fn write_journal(data_dir: &Path, upload_id: &str) -> io::Result<()> {
    let bytes = serde_json::to_vec(&RestoreJournal {
        upload_id: upload_id.to_owned(),
    })
    .map_err(io::Error::other)?;
    let path = journal_path(data_dir);
    let mut file = async_fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&path)
        .await?;
    file.write_all(&bytes).await?;
    file.sync_all().await?;
    sync_dir(data_dir).await
}

async fn remove_journal(data_dir: &Path) -> io::Result<()> {
    match async_fs::remove_file(journal_path(data_dir)).await {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    sync_dir(data_dir).await
}

async fn sync_dir(path: &Path) -> io::Result<()> {
    async_fs::File::open(path).await?.sync_all().await
}

/// Finish or undo a swap that was interrupted by a crash, before the database
/// is opened and before staging is swept.
///
/// The journal is written before any live path moves and removed only after
/// the new database has been opened and checked. Its presence therefore means
/// "roll back": the previous database and directories are still under the
/// upload's `rollback/` directory. If nothing was moved, the live files are
/// already correct and only the journal is discarded.
pub(crate) async fn recover_interrupted_restore(
    data_dir: &Path,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let path = journal_path(data_dir);
    let bytes = match async_fs::read(&path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Box::new(error)),
    };
    let journal: RestoreJournal = serde_json::from_slice(&bytes)
        .map_err(|error| format!("restore journal {} is invalid: {error}", path.display()))?;
    if !is_short_id(&journal.upload_id) {
        return Err(format!(
            "restore journal names an invalid upload id: {}",
            journal.upload_id
        )
        .into());
    }

    let rollback = data_dir
        .join("staging")
        .join("restores")
        .join(&journal.upload_id)
        .join("rollback");
    let live_db = data_dir.join(DATABASE_MEMBER);

    tracing::warn!(
        upload = %journal.upload_id,
        "found an unfinished restore; rolling the swap back"
    );
    if async_fs::symlink_metadata(&rollback).await.is_ok() {
        swap_back_io(data_dir, &rollback, &live_db).await?;
    }
    if async_fs::symlink_metadata(&live_db).await.is_err() {
        return Err(
            "an unfinished restore left no live database and no rollback copy; recover from the deployment runbook"
                .into(),
        );
    }
    remove_journal(data_dir).await?;
    tracing::warn!(
        upload = %journal.upload_id,
        "rolled back the unfinished restore"
    );
    Ok(())
}
