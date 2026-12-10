use super::*;

use std::{
    collections::HashSet,
    fs::{self, File},
    io,
    path::Path,
    sync::atomic::Ordering,
};

use axum::{
    Json,
    extract::{Path as AxumPath, Query, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde::Deserialize;
use tar::{Builder, EntryType, Header, HeaderMode};
use tokio::fs as async_fs;

use crate::{AppState, api, disk, error::ApiError, media::sha256_file};

/// Whether a new bundle may omit rendition files.
#[derive(Deserialize, utoipa::IntoParams)]
pub(crate) struct CreateBackupQuery {
    /// Bundle only the database snapshot and originals. Restored assets have
    /// no renditions until they are regenerated.
    shallow: Option<bool>,
}

/// `POST /api/v1/backups`.
#[utoipa::path(
    post,
    path = "/api/v1/backups",
    params(CreateBackupQuery),
    responses((status = 201, description = "A consistent bundle was written.", body = CreatedBackup),
        (status = 401, description = "Missing or invalid token.", body = crate::error::ErrorResponse),
        (status = 409, description = "Another backup is already running.", body = crate::error::ErrorResponse),
        (status = 507, description = "The data volume is below the free-space floor.", body = crate::error::ErrorResponse))
)]
pub(crate) async fn create_backup(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CreateBackupQuery>,
) -> Result<(StatusCode, Json<CreatedBackup>), ApiError> {
    api::authorize(&state, &headers).await?;
    let shallow = query.shallow.unwrap_or(false);
    // Detach the work from this connection. A client that disconnects must not
    // drop the backup or restore gate while the copy is still running.
    tokio::spawn(async move {
        if state.restore_pending.load(Ordering::Acquire) {
            return Err(restore_in_progress());
        }
        let Ok(_gate) = state.restore_gate.try_read() else {
            return Err(restore_in_progress());
        };
        create(&state, shallow).await
    })
    .await
    .map_err(ApiError::internal)?
}

async fn create(
    state: &AppState,
    shallow: bool,
) -> Result<(StatusCode, Json<CreatedBackup>), ApiError> {
    // A second backup would double the disk cost and race the purge pause.
    let _backup_guard = state.backup_lock.clone().try_lock_owned().map_err(|_| {
        ApiError::conflict(
            "backup_in_progress",
            "A backup, trash purge or rendition prune is already running; wait for it to finish.",
        )
    })?;

    // Keep delete and restore-from-trash out of the snapshot-and-copy window.
    let _lifecycle = state.lifecycle_lock.write().await;

    ensure_backup_space(state, shallow).await?;

    let created_at = crate::unix_now().map_err(ApiError::internal)?;
    let id = random_id().map_err(ApiError::internal)?;
    let staging = state.backup_staging_dir();
    async_fs::create_dir_all(&staging)
        .await
        .map_err(ApiError::internal)?;

    let snapshot = staging.join(format!("{id}.sqlite3"));
    let tar_path = staging.join(format!("{id}.tar"));
    let result = create_inner(state, &id, created_at, shallow, &snapshot, &tar_path).await;
    if result.is_err() {
        let _ = async_fs::remove_file(&snapshot).await;
        let _ = async_fs::remove_file(&tar_path).await;
    }
    let created = result?;

    let final_path = state.backup_path(&id);
    async_fs::rename(&tar_path, &final_path)
        .await
        .map_err(ApiError::internal)?;
    Ok((StatusCode::CREATED, Json(created)))
}

async fn create_inner(
    state: &AppState,
    id: &str,
    created_at: i64,
    shallow: bool,
    snapshot: &Path,
    tar_path: &Path,
) -> Result<CreatedBackup, ApiError> {
    let _ = async_fs::remove_file(snapshot).await;
    // The snapshot defines the backup's time cut and comes first, as the
    // runbook requires: files copied afterwards may be newer, which is
    // harmless, but never newer than the database in a way that loses one it
    // names.
    state
        .store
        .snapshot_to(snapshot)
        .await
        .map_err(ApiError::internal)?;
    if shallow {
        crate::store::Store::strip_renditions(snapshot)
            .await
            .map_err(ApiError::internal)?;
    }
    let inspection = crate::store::Store::inspect_snapshot(snapshot)
        .await
        .map_err(ApiError::internal)?;
    let database_sha256 = sha256_file(snapshot).await.map_err(ApiError::internal)?;

    let manifest = BackupManifest {
        format_version: FORMAT_VERSION,
        created_at,
        schema_version: inspection.schema_version,
        counts: BackupCounts {
            assets: inspection.assets,
            renditions: inspection.renditions,
            superseded_renditions: inspection.superseded_renditions,
        },
        database_sha256: database_sha256.clone(),
        instance: InstanceFacts {
            id_length: state.config().id_length as u32,
            rendition_widths: state.config().variant_widths.clone(),
            accepted_formats: crate::model::SourceFormat::ALL
                .iter()
                .map(|format| format.mime_type().to_owned())
                .collect(),
        },
        shallow,
    };

    let data_dir = state.config().data_dir.clone();
    let snapshot_for_tar = snapshot.to_owned();
    let tar_path = tar_path.to_owned();
    let live_ids = inspection.live_asset_ids.clone();
    let trashed_ids = inspection.trashed_asset_ids.clone();
    let manifest_for_tar = manifest.clone();
    let bytes = tokio::task::spawn_blocking(move || {
        write_bundle(
            &data_dir,
            &snapshot_for_tar,
            &tar_path,
            &manifest_for_tar,
            &live_ids,
            &trashed_ids,
            shallow,
        )
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(ApiError::internal)?;

    let _ = async_fs::remove_file(&snapshot).await;
    Ok(CreatedBackup {
        id: id.to_owned(),
        bytes,
        created_at,
        manifest,
    })
}

/// `GET /api/v1/backups`.
#[utoipa::path(
    get,
    path = "/api/v1/backups",
    responses((status = 200, description = "Stored bundles.", body = BackupsResponse),
        (status = 401, description = "Missing or invalid token.", body = crate::error::ErrorResponse))
)]
pub(crate) async fn list_backups(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<BackupsResponse>, ApiError> {
    api::authorize(&state, &headers).await?;
    let mut backups = Vec::new();
    let mut entries = async_fs::read_dir(state.backups_dir())
        .await
        .map_err(ApiError::internal)?;
    while let Some(entry) = entries.next_entry().await.map_err(ApiError::internal)? {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(id) = name.strip_suffix(".tar").filter(|id| is_short_id(id)) else {
            continue;
        };
        let metadata = match entry.metadata().await {
            Ok(metadata) if metadata.is_file() => metadata,
            _ => continue,
        };
        backups.push(BackupInfo {
            id: id.to_owned(),
            bytes: metadata.len(),
            created_at: unix_seconds(metadata.modified().ok()),
        });
    }
    backups.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| right.id.cmp(&left.id))
    });
    Ok(Json(BackupsResponse { backups }))
}

/// `GET /api/v1/backups/{id}/archive`.
#[utoipa::path(
    get,
    path = "/api/v1/backups/{id}/archive",
    params(("id" = String, Path, description = "The backup id.")),
    responses((status = 200, description = "The bundle, streamed from disk.", content_type = "application/x-tar"),
        (status = 401, description = "Missing or invalid token.", body = crate::error::ErrorResponse),
        (status = 404, description = "No such backup.", body = crate::error::ErrorResponse))
)]
pub(crate) async fn download_backup(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Result<Response, ApiError> {
    api::authorize(&state, &headers).await?;
    let id = parse_backup_id(&id)?;
    let path = state.backup_path(&id);
    let metadata = async_fs::metadata(&path).await.map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            backup_not_found()
        } else {
            ApiError::internal(error)
        }
    })?;
    if !metadata.is_file() {
        return Err(backup_not_found());
    }
    let created_at = unix_seconds(metadata.modified().ok());
    let filename = format!("atlas-backup-{}.tar", utc_stamp(created_at));
    let etag = format!("\"{}-{created_at}\"", metadata.len());
    api::serve_file(
        &headers,
        &path,
        metadata.len(),
        &etag,
        Some(&filename),
        "application/x-tar",
        "attachment",
        false,
        BACKUP_CACHE_POLICY,
    )
    .await
}

/// `DELETE /api/v1/backups/{id}`.
#[utoipa::path(
    delete,
    path = "/api/v1/backups/{id}",
    params(("id" = String, Path, description = "The backup id.")),
    responses((status = 204, description = "The bundle was removed."),
        (status = 401, description = "Missing or invalid token.", body = crate::error::ErrorResponse),
        (status = 404, description = "No such backup.", body = crate::error::ErrorResponse))
)]
pub(crate) async fn delete_backup(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Result<StatusCode, ApiError> {
    api::authorize(&state, &headers).await?;
    let id = parse_backup_id(&id)?;
    async_fs::remove_file(state.backup_path(&id))
        .await
        .map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                backup_not_found()
            } else {
                ApiError::internal(error)
            }
        })?;
    Ok(StatusCode::NO_CONTENT)
}

async fn ensure_backup_space(state: &AppState, shallow: bool) -> Result<(), ApiError> {
    let data_dir = state.config().data_dir.clone();
    let (media, database) = tokio::task::spawn_blocking(move || {
        let media = bundle_size(&data_dir, shallow)?;
        let database = fs::metadata(data_dir.join(DATABASE_MEMBER))
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        Ok::<_, io::Error>((media, database))
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(ApiError::internal)?;
    let floor = state.config().min_free_bytes;
    let space = disk::space(&state.config().data_dir).map_err(ApiError::internal)?;
    // The tar is one copy of the media, and the snapshot is one database-sized
    // file beside it. Nothing else is written, so the floor is the only other
    // reservation.
    let needed = media
        .saturating_add(database.saturating_mul(2))
        .saturating_add(floor);
    if space.free_bytes < needed {
        return Err(not_enough_space(space.free_bytes, needed));
    }
    Ok(())
}

/// Bytes of the media directories only. The database is counted separately
/// because backup creation writes a second database-sized snapshot.
fn bundle_size(data_dir: &Path, shallow: bool) -> io::Result<u64> {
    let mut total = 0_u64;
    for name in [ASSETS_MEMBER, TRASH_MEMBER] {
        total = total.saturating_add(directory_size(&data_dir.join(name), shallow)?);
    }
    Ok(total)
}

fn directory_size(path: &Path, shallow: bool) -> io::Result<u64> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    if !metadata.is_dir() {
        return Ok(0);
    }
    let mut total = 0_u64;
    for entry in fs::read_dir(path)? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if file_type.is_dir() {
            total = total.saturating_add(directory_size(&entry.path(), shallow)?);
        } else if file_type.is_file() {
            if shallow
                && !entry
                    .file_name()
                    .to_str()
                    .is_none_or(|name| name.starts_with("original."))
            {
                continue;
            }
            match entry.metadata() {
                Ok(metadata) => total = total.saturating_add(metadata.len()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            }
        }
    }
    Ok(total)
}

/// Write the bundle. Runs on a blocking thread: the walk and the tar are pure
/// file I/O and a large library would otherwise occupy an async worker.
fn write_bundle(
    data_dir: &Path,
    snapshot: &Path,
    tar_path: &Path,
    manifest: &BackupManifest,
    live_ids: &[String],
    trashed_ids: &[String],
    shallow: bool,
) -> io::Result<u64> {
    let file = File::create(tar_path)?;
    let mut builder = Builder::new(file);
    builder.mode(HeaderMode::Deterministic);
    builder.follow_symlinks(false);

    let mut members = 0_usize;
    append_file(&mut builder, snapshot, DATABASE_MEMBER, &mut members)?;
    let mut added_assets = HashSet::new();
    let mut added_trash = HashSet::new();
    append_tree(
        &mut builder,
        &data_dir.join(ASSETS_MEMBER),
        ASSETS_MEMBER,
        Some(&mut added_assets),
        &mut members,
        shallow,
    )?;
    append_tree(
        &mut builder,
        &data_dir.join(TRASH_MEMBER),
        TRASH_MEMBER,
        Some(&mut added_trash),
        &mut members,
        shallow,
    )?;

    for (label, expected, added) in [
        ("live", live_ids, &added_assets),
        ("trashed", trashed_ids, &added_trash),
    ] {
        let missing: Vec<&str> = expected
            .iter()
            .map(String::as_str)
            .filter(|id| !added.contains(*id))
            .collect();
        if !missing.is_empty() {
            return Err(io::Error::other(format!(
                "the snapshot names {} {label} asset director{} that are not on disk: {}",
                missing.len(),
                if missing.len() == 1 { "y" } else { "ies" },
                missing
                    .iter()
                    .take(5)
                    .copied()
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
    }

    let manifest_json = serde_json::to_vec_pretty(manifest)
        .map_err(|error| io::Error::other(format!("cannot serialize manifest: {error}")))?;
    append_bytes(
        &mut builder,
        MANIFEST_MEMBER,
        &manifest_json,
        manifest.created_at,
        &mut members,
    )?;

    let mut file = builder.into_inner()?;
    use std::io::Write;
    file.flush()?;
    file.sync_all()?;
    Ok(file.metadata()?.len())
}

pub(super) fn add_member(members: &mut usize) -> io::Result<()> {
    *members += 1;
    if *members > MAX_ARCHIVE_MEMBERS {
        return Err(io::Error::other(format!(
            "the backup would have more than {MAX_ARCHIVE_MEMBERS} members"
        )));
    }
    Ok(())
}

fn append_file(
    builder: &mut Builder<File>,
    source: &Path,
    name: &str,
    members: &mut usize,
) -> io::Result<()> {
    let metadata = fs::symlink_metadata(source)?;
    if !metadata.file_type().is_file() {
        return Err(io::Error::other(format!(
            "{} is not a regular file",
            source.display()
        )));
    }
    add_member(members)?;
    let mut file = File::open(source)?;
    let mut header = Header::new_gnu();
    header.set_metadata(&metadata);
    header.set_path(name)?;
    header.set_size(metadata.len());
    header.set_cksum();
    builder.append(&header, &mut file)?;
    Ok(())
}

fn append_bytes(
    builder: &mut Builder<File>,
    name: &str,
    bytes: &[u8],
    mtime: i64,
    members: &mut usize,
) -> io::Result<()> {
    add_member(members)?;
    let mut header = Header::new_gnu();
    header.set_path(name)?;
    header.set_size(bytes.len() as u64);
    header.set_mode(0o600);
    header.set_mtime(mtime.max(0) as u64);
    header.set_cksum();
    builder.append(&header, bytes)?;
    Ok(())
}

fn append_dir(
    builder: &mut Builder<File>,
    source: &Path,
    name: &str,
    members: &mut usize,
) -> io::Result<()> {
    let metadata = fs::symlink_metadata(source)?;
    add_member(members)?;
    let mut header = Header::new_gnu();
    header.set_metadata(&metadata);
    header.set_entry_type(EntryType::Directory);
    header.set_size(0);
    header.set_path(name)?;
    header.set_cksum();
    builder.append(&header, io::empty())?;
    Ok(())
}

fn append_tree(
    builder: &mut Builder<File>,
    root: &Path,
    member: &str,
    mut asset_ids: Option<&mut HashSet<String>>,
    members: &mut usize,
    shallow: bool,
) -> io::Result<()> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            // An upload, delete or purge can remove an entry between
            // `read_dir` and the walk. It is not in the snapshot the file copy
            // is reconciling against, so skip it rather than abort the whole
            // backup.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Err(io::Error::other(format!(
                "storage entry {} is not valid UTF-8",
                entry.path().display()
            )));
        };
        let child_member = format!("{member}/{name}");
        // Only the top-level directory name is an asset id; nested files are
        // recorded under it, but must not be mistaken for ids themselves.
        if member == ASSETS_MEMBER || member == TRASH_MEMBER {
            if !file_type.is_dir() || AssetId::parse(name).is_err() {
                return Err(io::Error::other(format!(
                    "{} is not an asset directory",
                    entry.path().display()
                )));
            }
            if let Some(ids) = asset_ids.as_deref_mut() {
                ids.insert(name.to_owned());
            }
        }
        if file_type.is_dir() {
            match append_dir(builder, &entry.path(), &child_member, members) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            }
            append_tree(
                builder,
                &entry.path(),
                &child_member,
                asset_ids.as_deref_mut(),
                members,
                shallow,
            )?;
        } else if file_type.is_file() {
            if shallow && !name.starts_with("original.") {
                continue;
            }
            match append_file(builder, &entry.path(), &child_member, members) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            }
        } else {
            return Err(io::Error::other(format!(
                "storage entry {} is a symlink or special file; Atlas storage must contain regular files and directories",
                entry.path().display()
            )));
        }
    }
    Ok(())
}
