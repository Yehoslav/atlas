use super::*;

use std::{
    collections::HashSet,
    fs::{self, File},
    io,
    path::{Component, Path, PathBuf},
    time::SystemTime,
};

use axum::{
    Json,
    body::Body,
    extract::{Request, State},
    http::header::{CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE},
};
use futures_util::StreamExt;
use tar::{Archive, EntryType};
use tokio::{fs as async_fs, io::AsyncWriteExt};

use crate::{AppState, api, disk, error::ApiError, media::sha256_file};

/// `POST /api/v1/backups/restore` — upload and validate, but touch nothing live.
#[utoipa::path(
    post,
    path = "/api/v1/backups/restore",
    request_body(content(("application/x-tar")), description = "A backup bundle."),
    responses((status = 200, description = "The bundle is valid and ready to apply.", body = RestoreReport),
        (status = 400, description = "Invalid request.", body = crate::error::ErrorResponse),
        (status = 401, description = "Missing or invalid token.", body = crate::error::ErrorResponse),
        (status = 413, description = "The upload exceeds the configured limit.", body = crate::error::ErrorResponse),
        (status = 415, description = "Unsupported media type.", body = crate::error::ErrorResponse),
        (status = 422, description = "The bundle is not valid or cannot be restored.", body = crate::error::ErrorResponse),
        (status = 507, description = "The data volume is below the free-space floor.", body = crate::error::ErrorResponse))
)]
pub(crate) async fn upload_restore(
    State(state): State<AppState>,
    request: Request,
) -> Result<Json<RestoreReport>, ApiError> {
    api::authorize(&state, request.headers()).await?;
    let content_type = request
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if content_type
        .split(';')
        .next()
        .is_some_and(|value| !value.trim().eq_ignore_ascii_case("application/x-tar"))
    {
        return Err(ApiError::unsupported(
            "Restore uploads must be application/x-tar.",
        ));
    }
    if let Some(encoding) = request.headers().get(CONTENT_ENCODING)
        && !encoding
            .to_str()
            .is_ok_and(|value| value.eq_ignore_ascii_case("identity"))
    {
        return Err(ApiError::unsupported(
            "Compressed request bodies are not supported.",
        ));
    }

    let limit = state.config().backup_upload_max_bytes;
    if let Some(content_length) = request.headers().get(CONTENT_LENGTH) {
        let declared = content_length
            .to_str()
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or_else(|| {
                ApiError::bad_request("invalid_content_length", "Invalid Content-Length.")
            })?;
        if declared > limit {
            return Err(ApiError::too_large());
        }
        ensure_restore_upload_space(&state, declared)?;
    }

    cleanup_expired_restores(&state).await;

    let upload_id = random_id().map_err(ApiError::internal)?;
    let directory = state.restore_staging_dir(&upload_id);
    async_fs::create_dir_all(&directory)
        .await
        .map_err(ApiError::internal)?;
    let tar_path = directory.join("upload.tar");
    let body = request.into_body();
    let task_state = state.clone();
    let task_upload_id = upload_id.clone();
    let task_directory = directory.clone();
    let task_tar_path = tar_path.clone();
    // Detach the upload from the connection so a disconnect still runs the
    // error path that removes the staging directory.
    let result = tokio::spawn(async move {
        let result = async {
            let bytes = stream_restore_upload(&task_state, body, &task_tar_path, limit).await?;
            ensure_restore_extract_space(&task_state, bytes)?;
            validate(
                &task_state,
                &task_upload_id,
                &task_directory,
                &task_tar_path,
            )
            .await
        }
        .await;
        if result.is_err() {
            let _ = async_fs::remove_dir_all(&task_directory).await;
        }
        result
    })
    .await
    .map_err(ApiError::internal)?;
    Ok(Json(result?))
}

/// Stream a restore body to disk, checking free space as it grows.
///
/// A chunked upload has no trustworthy `Content-Length`, so the only useful
/// check is made while bytes arrive. Keeping `free >= written + floor` at
/// every interval leaves room for the extracted tree that follows the upload.
async fn stream_restore_upload(
    state: &AppState,
    body: Body,
    path: &Path,
    limit: u64,
) -> Result<u64, ApiError> {
    let mut stream = body.into_data_stream();
    let mut file = async_fs::File::create(path)
        .await
        .map_err(ApiError::internal)?;
    let mut total = 0_u64;
    let mut next_check = 0_u64;

    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| {
            ApiError::bad_request(
                "invalid_request_body",
                "The request body could not be read.",
            )
        })?;
        let chunk_len = chunk.len() as u64;
        let next_total = total.saturating_add(chunk_len);
        if next_total > limit {
            return Err(ApiError::too_large());
        }
        if next_total >= next_check {
            // Reserve this chunk as well as a second copy of everything the
            // upload will contain, so the extraction that follows still fits.
            ensure_restore_extract_space(state, next_total.saturating_add(chunk_len))?;
            next_check = next_total.saturating_add(RESTORE_SPACE_CHECK_INTERVAL);
        }
        file.write_all(&chunk).await.map_err(ApiError::internal)?;
        total = next_total;
    }

    if total == 0 {
        return Err(ApiError::bad_request(
            "empty_upload",
            "The uploaded file is empty.",
        ));
    }
    file.sync_all().await.map_err(ApiError::internal)?;
    Ok(total)
}

/// Sweep unapplied restores in the background, so a client that uploads and
/// disappears does not leave a bundle on disk until the next upload arrives.
pub(crate) fn spawn_restore_cleanup(state: AppState) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60 * 60));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = state.shutdown.cancelled() => return,
                _ = interval.tick() => cleanup_expired_restores(&state).await,
            }
        }
    });
}

/// Remove validated restores that were never applied.
pub(super) async fn cleanup_expired_restores(state: &AppState) {
    let root = state.config().data_dir.join("staging").join("restores");
    let mut entries = match async_fs::read_dir(&root).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return,
        Err(error) => {
            tracing::warn!(%error, "could not scan staged restores for expiry");
            return;
        }
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let expired = entry
            .metadata()
            .await
            .ok()
            .and_then(|metadata| metadata.modified().ok())
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|age| age > RESTORE_UPLOAD_TTL);
        if expired && let Err(error) = async_fs::remove_dir_all(entry.path()).await {
            tracing::warn!(path = %entry.path().display(), %error, "could not remove an expired staged restore");
        }
    }
}

async fn validate(
    state: &AppState,
    upload_id: &str,
    directory: &Path,
    tar_path: &Path,
) -> Result<RestoreReport, ApiError> {
    let tree = directory.join("tree");
    if async_fs::symlink_metadata(&tree).await.is_ok() {
        async_fs::remove_dir_all(&tree)
            .await
            .map_err(ApiError::internal)?;
    }

    let tar_path_owned = tar_path.to_owned();
    let tree_owned = tree.clone();
    let tar_size = async_fs::metadata(tar_path)
        .await
        .map_err(ApiError::internal)?
        .len();
    tokio::task::spawn_blocking(move || extract_bundle(&tar_path_owned, &tree_owned, tar_size))
        .await
        .map_err(ApiError::internal)?
        .map_err(|error| {
            invalid_backup(format!("The restore archive is not safe to apply: {error}"))
        })?;

    let manifest_path = tree.join(MANIFEST_MEMBER);
    let manifest_size = async_fs::metadata(&manifest_path)
        .await
        .map_err(|_| invalid_backup("The archive has no manifest.json."))?
        .len();
    if manifest_size > MAX_MANIFEST_BYTES {
        return Err(invalid_backup(format!(
            "manifest.json is {manifest_size} bytes; the limit is {MAX_MANIFEST_BYTES}."
        )));
    }
    let manifest_bytes = async_fs::read(&manifest_path)
        .await
        .map_err(|_| invalid_backup("The archive has no manifest.json."))?;
    let manifest: BackupManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|error| invalid_backup(format!("manifest.json is invalid: {error}")))?;
    if manifest.format_version != FORMAT_VERSION {
        return Err(invalid_backup(format!(
            "The bundle format version is {}; this Atlas reads version {FORMAT_VERSION}.",
            manifest.format_version
        )));
    }

    let database = tree.join(DATABASE_MEMBER);
    let actual_sha256 = sha256_file(&database).await.map_err(ApiError::internal)?;
    if actual_sha256 != manifest.database_sha256 {
        return Err(invalid_backup(
            "The database snapshot does not match the SHA-256 in the manifest.",
        ));
    }

    let inspection = crate::store::Store::inspect_snapshot(&database)
        .await
        .map_err(|error| invalid_backup(format!("The database snapshot is not usable: {error}")))?;
    let latest = crate::store::latest_schema_version();
    if inspection.schema_version > latest {
        return Err(ApiError::conflict(
            "backup_schema_too_new",
            format!(
                "The bundle's schema version {} is newer than this Atlas supports ({latest}); upgrade Atlas before restoring it.",
                inspection.schema_version
            ),
        ));
    }
    if inspection.assets != manifest.counts.assets
        || inspection.renditions != manifest.counts.renditions
        || inspection.superseded_renditions != manifest.counts.superseded_renditions
    {
        return Err(invalid_backup(
            "The database row counts do not match the manifest.",
        ));
    }
    if manifest.shallow && (inspection.renditions != 0 || inspection.superseded_renditions != 0) {
        return Err(invalid_backup(
            "A shallow bundle must not carry rendition rows; its snapshot would name files it does not contain.",
        ));
    }
    verify_directories(
        &tree,
        &inspection.live_asset_ids,
        &inspection.trashed_asset_ids,
    )?;

    let configuration_differences = configuration_differences(&manifest.instance, state);
    let mut warnings = vec![
        "Applying this restore replaces the live database and all asset files; assets and \
         edits created after the bundle's snapshot will be lost."
            .to_owned(),
        "Async uploads that were still converting are not part of the bundle; they will be \
         marked failed and must be uploaded again."
            .to_owned(),
    ];
    if manifest.shallow {
        warnings.push(
            "This is a shallow bundle: renditions were not copied. Restored images and \
             animations have no renditions until they are regenerated. \
             POST /api/v1/images/re-render regenerates the images; it skips animations, \
             and each one is regenerated with POST /api/v1/animations/{id}/renditions."
                .to_owned(),
        );
    }

    let report = RestoreReport {
        upload_id: upload_id.to_owned(),
        created_at: manifest.created_at,
        schema_version: inspection.schema_version,
        counts: manifest.counts.clone(),
        database_sha256: actual_sha256,
        manifest,
        configuration_differences,
        warnings,
    };
    let report_bytes = serde_json::to_vec_pretty(&report).map_err(ApiError::internal)?;
    async_fs::write(directory.join("report.json"), report_bytes)
        .await
        .map_err(ApiError::internal)?;
    // The archive is not needed after extraction. Keep the tree and report,
    // which are what apply uses, and free the duplicate bytes.
    let _ = async_fs::remove_file(tar_path).await;
    Ok(report)
}

pub(super) fn configuration_differences(instance: &InstanceFacts, state: &AppState) -> Vec<String> {
    let mut differences = Vec::new();
    if instance.id_length != state.config().id_length as u32 {
        differences.push(format!(
            "id_length: bundle {}, this instance {}",
            instance.id_length,
            state.config().id_length
        ));
    }
    if instance.rendition_widths != state.config().variant_widths {
        differences.push(format!(
            "rendition_widths: bundle {:?}, this instance {:?}",
            instance.rendition_widths,
            state.config().variant_widths
        ));
    }
    let formats: Vec<String> = crate::model::SourceFormat::ALL
        .iter()
        .map(|format| format.mime_type().to_owned())
        .collect();
    if instance.accepted_formats != formats {
        differences.push(format!(
            "accepted_formats: bundle {:?}, this instance {:?}",
            instance.accepted_formats, formats
        ));
    }
    differences
}

fn ensure_restore_upload_space(state: &AppState, declared: u64) -> Result<(), ApiError> {
    let floor = state.config().min_free_bytes;
    let space = disk::space(&state.config().data_dir).map_err(ApiError::internal)?;
    // Before the upload starts, the peak is the archive plus its extracted
    // copy. A declared length is advisory; the streaming check guards the
    // case where it is missing or wrong.
    let needed = declared.saturating_mul(2).saturating_add(floor);
    if space.free_bytes < needed {
        return Err(not_enough_space(space.free_bytes, needed));
    }
    Ok(())
}

fn ensure_restore_extract_space(state: &AppState, written: u64) -> Result<(), ApiError> {
    let floor = state.config().min_free_bytes;
    let space = disk::space(&state.config().data_dir).map_err(ApiError::internal)?;
    // The archive is already on disk, so only the extraction copy and the
    // floor remain to be reserved.
    let needed = written.saturating_add(floor);
    if space.free_bytes < needed {
        return Err(not_enough_space(space.free_bytes, needed));
    }
    Ok(())
}

/// Extract an archive with the upload rules: only the four member shapes,
/// no absolute or parent paths, no links or device nodes, and bounded member
/// count and unpacked size.
pub(super) fn extract_bundle(tar_path: &Path, tree: &Path, tar_size: u64) -> io::Result<()> {
    fs::create_dir_all(tree)?;
    let file = File::open(tar_path)?;
    let mut archive = Archive::new(file);
    archive.set_preserve_permissions(false);
    archive.set_preserve_mtime(false);

    let mut seen = HashSet::new();
    let mut members = 0_usize;
    let mut unpacked = 0_u64;
    let mut has_manifest = false;
    let mut has_database = false;

    for entry in archive.entries()? {
        let mut entry = entry?;
        members += 1;
        if members > MAX_ARCHIVE_MEMBERS {
            return Err(io::Error::other(format!(
                "the archive has more than {MAX_ARCHIVE_MEMBERS} members"
            )));
        }
        let entry_type = entry.header().entry_type();
        if !(entry_type == EntryType::Regular || entry_type == EntryType::Directory) {
            return Err(io::Error::other(format!(
                "archive member {:?} is not a regular file or directory",
                entry.path().ok()
            )));
        }
        let path = entry.path()?.into_owned();
        let relative = safe_member_path(&path)?;
        if !seen.insert(relative.clone()) {
            return Err(io::Error::other(format!(
                "archive member {} appears more than once",
                relative.display()
            )));
        }
        let name = relative.to_string_lossy().into_owned();
        if name == MANIFEST_MEMBER {
            has_manifest = true;
        } else if name == DATABASE_MEMBER {
            has_database = true;
        }

        let destination = tree.join(&relative);
        if entry_type == EntryType::Directory {
            fs::create_dir_all(&destination)?;
            continue;
        }

        let size = entry.header().size()?;
        unpacked = unpacked.saturating_add(size);
        // A tar cannot legitimately expand past its own size: it is not
        // compressed. This is the archive analogue of the pixel-count cap.
        if unpacked > tar_size {
            return Err(io::Error::other(
                "the archive's unpacked size exceeds the uploaded archive size",
            ));
        }
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut output = File::create(&destination)?;
        let copied = io::copy(&mut entry, &mut output)?;
        if copied != size {
            return Err(io::Error::other(format!(
                "archive member {} is truncated",
                relative.display()
            )));
        }
    }

    if !has_manifest {
        return Err(io::Error::other("the archive has no manifest.json"));
    }
    if !has_database {
        return Err(io::Error::other("the archive has no atlas.sqlite3"));
    }
    // Empty collections still need their directories, so the swap and the
    // startup recovery path see a complete data directory.
    fs::create_dir_all(tree.join(ASSETS_MEMBER))?;
    fs::create_dir_all(tree.join(TRASH_MEMBER))?;
    Ok(())
}

/// Validate one member path and return it relative to the extraction root.
pub(super) fn safe_member_path(path: &Path) -> io::Result<PathBuf> {
    let mut components = path.components();
    let Some(Component::Normal(first)) = components.next() else {
        return Err(io::Error::other(format!(
            "archive member {} is absolute or empty",
            path.display()
        )));
    };
    let first = first.to_str().ok_or_else(|| {
        io::Error::other(format!("archive member {} is not UTF-8", path.display()))
    })?;
    let mut relative = PathBuf::from(first);
    let rest: Vec<&std::ffi::OsStr> = components
        .map(|component| match component {
            Component::Normal(value) => Ok(value),
            _ => Err(io::Error::other(format!(
                "archive member {} contains a parent or root component",
                path.display()
            ))),
        })
        .collect::<Result<_, _>>()?;

    match first {
        MANIFEST_MEMBER | DATABASE_MEMBER => {
            if !rest.is_empty() {
                return Err(io::Error::other(format!(
                    "archive member {} has the wrong shape",
                    path.display()
                )));
            }
        }
        ASSETS_MEMBER | TRASH_MEMBER => {
            let Some(id) = rest.first() else {
                // The directory entry itself is allowed.
                return Ok(relative);
            };
            let id = id.to_str().ok_or_else(|| {
                io::Error::other(format!(
                    "archive member {} has a non-UTF-8 asset id",
                    path.display()
                ))
            })?;
            AssetId::parse(id).map_err(|_| {
                io::Error::other(format!(
                    "archive member {} is not under a valid asset id",
                    path.display()
                ))
            })?;
            relative.push(id);
            for value in rest.iter().skip(1) {
                relative.push(value);
            }
        }
        _ => {
            return Err(io::Error::other(format!(
                "archive member {} is outside the allowed bundle layout",
                path.display()
            )));
        }
    }
    Ok(relative)
}
