//! Backup bundles and restore validation.
//!
//! A bundle pairs a `VACUUM INTO` snapshot of the metadata database with the
//! `assets/` and `trash/` bytes. The two are useless separately: a database
//! restored beside a different set of asset directories names files that are
//! not there. The archive is a plain, uncompressed tar — the media bytes are
//! already compressed, and a streamable format with a manifest is easier to
//! verify than a compressed one.
//!
//! Restore uploads are untrusted input, exactly like media uploads: they are
//! streamed to a staging file under a byte limit, extracted with an allowlist
//! and path checks, and validated before anything live is touched.

mod apply;
mod bundles;
mod restore;

pub(crate) use apply::{__path_apply_restore, apply_restore, recover_interrupted_restore};
pub(crate) use bundles::{
    __path_create_backup, __path_delete_backup, __path_download_backup, __path_list_backups,
    create_backup, delete_backup, download_backup, list_backups,
};
pub(crate) use restore::{__path_upload_restore, spawn_restore_cleanup, upload_restore};

use std::{
    fs,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::http::StatusCode;
use serde::{Deserialize, Serialize};

use crate::{error::ApiError, ident::AssetId};

/// The only bundle format this build writes or accepts.
const FORMAT_VERSION: u32 = 1;
const MANIFEST_MEMBER: &str = "manifest.json";
const DATABASE_MEMBER: &str = "atlas.sqlite3";
/// Kept in the data directory root, not under `staging/`, because startup must
/// see it before it opens a database or sweeps staging.
const RESTORE_JOURNAL: &str = "restore.journal";
const ASSETS_MEMBER: &str = "assets";
const TRASH_MEMBER: &str = "trash";

/// A backup costs roughly the data directory, and both backing up and
/// restoring write a second copy. A library with many renditions can easily
/// exceed 200,000 files (10,000 images at four widths and five formats is
/// already 200,000 before generations), so the cap is high enough for a real
/// small site while still bounding what a hostile archive can make Atlas
/// allocate. Backup creation enforces the same cap, so it cannot ship a bundle
/// that restore will refuse.
const MAX_ARCHIVE_MEMBERS: usize = 1_000_000;
/// How often a streamed restore upload asks the filesystem for free space.
const RESTORE_SPACE_CHECK_INTERVAL: u64 = 8 * 1024 * 1024;
/// A validated restore that is never applied is discarded after this long.
const RESTORE_UPLOAD_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// How long an apply waits for in-flight reads before giving up. Without a
/// bound, a slow download or upload keeps a fair writer queued and every new
/// request queues behind it.
const RESTORE_GATE_TIMEOUT: Duration = Duration::from_secs(30);
/// The manifest is a small fixed description, not a place for arbitrary data.
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;

const BACKUP_CACHE_POLICY: &str = "private, no-store";

/// The manifest stored as the first-class description of a bundle.
#[derive(Clone, Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub(crate) struct BackupManifest {
    pub format_version: u32,
    /// Unix seconds at the `VACUUM INTO` cut.
    pub created_at: i64,
    /// The newest applied migration in the snapshot.
    pub schema_version: i64,
    pub counts: BackupCounts,
    /// SHA-256 of `atlas.sqlite3` inside the archive.
    pub database_sha256: String,
    /// Informational facts about the instance that made the bundle.
    pub instance: InstanceFacts,
    /// A shallow bundle carries the database snapshot and originals, but no
    /// renditions. Restore leaves the assets without renditions until they are
    /// regenerated.
    #[serde(default)]
    pub shallow: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub(crate) struct BackupCounts {
    pub assets: i64,
    pub renditions: i64,
    pub superseded_renditions: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub(crate) struct InstanceFacts {
    pub id_length: u32,
    pub rendition_widths: Vec<u32>,
    pub accepted_formats: Vec<String>,
}

/// One stored bundle.
#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
pub(crate) struct BackupInfo {
    pub id: String,
    pub bytes: u64,
    pub created_at: i64,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct BackupsResponse {
    pub backups: Vec<BackupInfo>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct CreatedBackup {
    pub id: String,
    pub bytes: u64,
    pub created_at: i64,
    pub manifest: BackupManifest,
}

/// What validation learned, and the warning an operator must see before
/// applying. This is also written beside the extracted tree, so apply does not
/// trust the connection that uploaded it.
#[derive(Clone, Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub(crate) struct RestoreReport {
    pub upload_id: String,
    pub created_at: i64,
    pub schema_version: i64,
    pub counts: BackupCounts,
    pub database_sha256: String,
    pub manifest: BackupManifest,
    /// Where this instance differs from the instance that made the bundle.
    /// Informational: the restore still applies.
    pub configuration_differences: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct AppliedRestore {
    pub upload_id: String,
    pub counts: BackupCounts,
    pub warnings: Vec<String>,
}

/// Every directory the database names must be present on the side its state
/// says: a live row in `assets/`, a trashed (not purged) row in `trash/`.
/// Extra directories are fine: startup recovery sweeps them.
fn verify_directories(
    tree: &Path,
    live_ids: &[String],
    trashed_ids: &[String],
) -> Result<(), ApiError> {
    let mut missing = Vec::new();
    for (location, ids) in [(ASSETS_MEMBER, live_ids), (TRASH_MEMBER, trashed_ids)] {
        for raw in ids {
            let Ok(id) = AssetId::parse(raw) else {
                return Err(invalid_backup(format!(
                    "The database names an invalid asset id: {raw}."
                )));
            };
            let directory = tree.join(location).join(id.as_str());
            match fs::metadata(&directory) {
                Ok(metadata) if metadata.is_dir() => {}
                _ => missing.push(format!("{location}/{raw}")),
            }
        }
    }
    if !missing.is_empty() {
        let shown = missing
            .iter()
            .take(5)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        return Err(invalid_backup(format!(
            "The bundle is missing {} asset director{} the database names: {shown}{}.",
            missing.len(),
            if missing.len() == 1 { "y" } else { "ies" },
            if missing.len() > 5 { ", …" } else { "" }
        )));
    }
    Ok(())
}

fn not_enough_space(free_bytes: u64, needed: u64) -> ApiError {
    ApiError::new(
        StatusCode::INSUFFICIENT_STORAGE,
        "insufficient_storage",
        format!(
            "The data directory has {free_bytes} bytes free; this operation needs at least {needed} and keeps the configured floor in reserve."
        ),
    )
}

fn restore_in_progress() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "restore_in_progress",
        "A restore is applying; retry when it finishes.",
    )
}

fn invalid_backup(detail: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid_backup", detail)
}

fn backup_not_found() -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "backup_not_found",
        "No backup with that id exists.",
    )
}

fn restore_not_found() -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "restore_not_found",
        "No validated restore upload with that id exists; upload the bundle first.",
    )
}

fn parse_backup_id(value: &str) -> Result<String, ApiError> {
    if is_short_id(value) {
        Ok(value.to_owned())
    } else {
        Err(backup_not_found())
    }
}

fn parse_upload_id(value: &str) -> Result<String, ApiError> {
    if is_short_id(value) {
        Ok(value.to_owned())
    } else {
        Err(restore_not_found())
    }
}

/// Backup and upload ids are random 16-character lowercase hex, which cannot
/// carry a path separator or a parent component.
fn is_short_id(value: &str) -> bool {
    value.len() == 16
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn random_id() -> Result<String, crate::ident::IdentError> {
    let mut bytes = [0_u8; 8];
    getrandom::fill(&mut bytes).map_err(|_| crate::ident::IdentError::Entropy)?;
    Ok(hex::encode(bytes))
}

fn unix_seconds(time: Option<SystemTime>) -> i64 {
    time.and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

/// Format Unix seconds as the UTC stamp used in a download name.
fn utc_stamp(timestamp: i64) -> String {
    let days = timestamp.div_euclid(86_400);
    let seconds = timestamp.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = seconds / 3_600;
    let minute = (seconds % 3_600) / 60;
    let second = seconds % 60;
    format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z")
}

/// Days since 1970-01-01 to a civil date. Howard Hinnant's `civil_from_days`,
/// with the era shifted so negative timestamps work too.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d)
}

#[cfg(test)]
mod tests {
    use std::{
        fs::FileTimes,
        io::Write,
        path::Path,
        sync::atomic::Ordering,
        time::{Duration, SystemTime},
    };

    use axum::{
        Router,
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use tar::{Builder, EntryType, Header};
    use tower::ServiceExt;

    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    use super::{
        InstanceFacts, MAX_ARCHIVE_MEMBERS,
        apply::{journal_path, write_journal},
        bundles::add_member,
        civil_from_days,
        restore::{
            cleanup_expired_restores, configuration_differences, extract_bundle, safe_member_path,
        },
        utc_stamp, verify_directories,
    };
    use crate::{AppState, Config, app, model::SourceFormat, store::Store};

    #[test]
    fn utc_stamps_are_the_download_name_shape() {
        assert_eq!(utc_stamp(0), "19700101T000000Z");
        assert_eq!(utc_stamp(1_767_225_600), "20260101T000000Z");
    }

    #[test]
    fn civil_dates_handle_the_epoch_and_a_leap_day() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
    }

    /// A bundle from before a width change reports the difference but leaves
    /// the target instance's live settings alone.
    #[tokio::test]
    async fn restore_reports_an_instance_width_change_without_applying_it() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        let instance = InstanceFacts {
            id_length: state.config().id_length as u32,
            rendition_widths: vec![320],
            accepted_formats: SourceFormat::ALL
                .iter()
                .map(|format| format.mime_type().to_owned())
                .collect(),
        };

        let differences = configuration_differences(&instance, &state);
        assert!(
            differences
                .iter()
                .any(|difference| difference.starts_with("rendition_widths:")),
            "{differences:?}"
        );
        assert_eq!(
            state.config().variant_widths,
            vec![320, 640],
            "reporting a difference must not rewrite the live settings"
        );
    }

    #[test]
    fn member_paths_are_relative_and_allowlisted() {
        assert_eq!(
            safe_member_path(Path::new("assets/abcdefghijklmnop/w320.jpg")).unwrap(),
            Path::new("assets/abcdefghijklmnop/w320.jpg")
        );
        assert!(safe_member_path(Path::new("manifest.json")).is_ok());
        assert!(safe_member_path(Path::new("atlas.sqlite3")).is_ok());
        assert!(safe_member_path(Path::new("../atlas.sqlite3")).is_err());
        assert!(safe_member_path(Path::new("/etc/passwd")).is_err());
        assert!(safe_member_path(Path::new("staging/backups/x.tar")).is_err());
        assert!(safe_member_path(Path::new("assets/not-an-id/w320.jpg")).is_err());
        assert!(safe_member_path(Path::new("assets/abcdefghijklmnop/../../x")).is_err());
    }

    fn test_config(data_dir: std::path::PathBuf) -> Config {
        Config {
            listen_addr: "127.0.0.1:0".to_owned(),
            data_dir,
            api_token: Some("prototype-test-token".to_owned()),
            api_exposed: false,
            id_length: 18,
            max_image_bytes: 1024 * 1024,
            max_document_bytes: 1024,
            max_video_bytes: 8 * 1024 * 1024,
            max_consumer_data_bytes: 1024,
            backup_upload_max_bytes: 16 * 1024 * 1024,
            min_free_bytes: 0,
            max_image_pixels: 40_000_000,
            max_image_dimension: 12_000,
            variant_widths: vec![320, 640],
            rendition_formats: crate::model::RenditionFormat::ALL.to_vec(),
            magick_bin: "magick".to_owned(),
            magick_timeout: Duration::from_secs(45),
            image_processing_timeout: Duration::from_secs(120),
            max_animation_frames: 300,
            max_animation_pixels: 24_000_000,
            animation_processing_timeout: Duration::from_secs(120),
            conversion_concurrency: 1,
            trash_retention_days: 30,
        }
    }

    fn request(method: &str, uri: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", "Bearer prototype-test-token")
            .body(Body::empty())
            .unwrap()
    }

    fn upload_request(content_type: &str, body: Vec<u8>) -> Request<Body> {
        let collection = if content_type.starts_with("image/") {
            "images"
        } else {
            "documents"
        };
        Request::builder()
            .method("POST")
            .uri(format!("/api/v1/{collection}"))
            .header("authorization", "Bearer prototype-test-token")
            .header("content-type", content_type)
            .body(Body::from(body))
            .unwrap()
    }

    async fn send(router: &Router, request: Request<Body>) -> (StatusCode, serde_json::Value) {
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let value = if body.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&body).unwrap()
        };
        (status, value)
    }

    async fn upload_document(router: &Router, body: &[u8]) -> String {
        let (status, value) = send(router, upload_request("application/pdf", body.to_vec())).await;
        assert_eq!(status, StatusCode::CREATED, "{value}");
        value["id"].as_str().unwrap().to_owned()
    }

    fn generated_png() -> Request<Body> {
        let output = std::process::Command::new("magick")
            .args(["-size", "12x12", "xc:red", "png:-"])
            .output()
            .unwrap();
        assert!(output.status.success(), "could not generate a test PNG");
        upload_request("image/png", output.stdout)
    }

    async fn download(router: &Router, uri: &str) -> (StatusCode, Vec<u8>) {
        let (status, _, body) = download_headers(router, uri).await;
        (status, body)
    }

    async fn download_headers(
        router: &Router,
        uri: &str,
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let response = router.clone().oneshot(request("GET", uri)).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = to_bytes(response.into_body(), 64 * 1024 * 1024)
            .await
            .unwrap();
        (status, headers, body.to_vec())
    }

    fn write_tar(path: &Path, members: &[(&str, &[u8], EntryType)]) {
        let file = std::fs::File::create(path).unwrap();
        let mut builder = Builder::new(file);
        for (name, bytes, entry_type) in members {
            let mut header = Header::new_gnu();
            header.set_path(name).unwrap();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o600);
            header.set_entry_type(*entry_type);
            header.set_cksum();
            builder.append(&header, *bytes).unwrap();
        }
        builder.finish().unwrap();
    }

    #[test]
    fn extraction_refuses_traversal_symlinks_and_unexpected_members() {
        let directory = tempfile::tempdir().unwrap();
        let cases: Vec<(&str, &[u8], EntryType)> = vec![
            ("assets/abcdefghijklmnop/link", b"", EntryType::Symlink),
            ("staging/backups/old.tar", b"x", EntryType::Regular),
            ("assets/not-an-id/file", b"x", EntryType::Regular),
        ];
        for (index, (name, bytes, entry_type)) in cases.into_iter().enumerate() {
            let tar = directory.path().join(format!("bad-{index}.tar"));
            write_tar(
                &tar,
                &[
                    ("manifest.json", b"{}", EntryType::Regular),
                    (name, bytes, entry_type),
                ],
            );
            let tree = directory.path().join(format!("tree-{index}"));
            let result = extract_bundle(&tar, &tree, std::fs::metadata(&tar).unwrap().len());
            assert!(result.is_err(), "accepted archive member {name}");
        }
    }

    #[test]
    fn extraction_refuses_a_parent_path_in_a_raw_header() {
        let directory = tempfile::tempdir().unwrap();
        let tar = directory.path().join("traversal.tar");
        let mut header = Header::new_gnu();
        header.set_size(1);
        header.set_mode(0o600);
        header.set_entry_type(EntryType::Regular);
        // The tar crate refuses to *write* `..` through `set_path`, which is
        // exactly what an attacker would not use.
        header.as_mut_bytes()[..11].copy_from_slice(b"../escape\0\0");
        header.set_cksum();
        let mut file = std::fs::File::create(&tar).unwrap();
        file.write_all(header.as_bytes()).unwrap();
        file.write_all(b"x").unwrap();
        file.write_all(&[0_u8; 511]).unwrap();
        file.write_all(&[0_u8; 1024]).unwrap();
        drop(file);

        let tree = directory.path().join("tree");
        assert!(extract_bundle(&tar, &tree, std::fs::metadata(&tar).unwrap().len()).is_err());
    }

    #[test]
    fn a_truncated_archive_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let tar = directory.path().join("truncated.tar");
        write_tar(
            &tar,
            &[
                ("manifest.json", b"{}", EntryType::Regular),
                (
                    "assets/abcdefghijklmnop/file",
                    b"0123456789",
                    EntryType::Regular,
                ),
            ],
        );
        let size = std::fs::metadata(&tar).unwrap().len();
        let file = std::fs::OpenOptions::new().write(true).open(&tar).unwrap();
        file.set_len(size - 4).unwrap();
        let tree = directory.path().join("tree");
        assert!(extract_bundle(&tar, &tree, size).is_err());
    }

    #[tokio::test]
    async fn a_backup_can_be_restored_and_replaces_the_live_instance() {
        let directory = tempfile::tempdir().unwrap();
        let config = test_config(directory.path().join("atlas"));
        let state = AppState::new(config).await.unwrap();
        let router = app(state.clone());

        let kept = upload_document(&router, b"%PDF-1.4\nkept").await;
        let trashed = upload_document(&router, b"%PDF-1.4\ntrashed").await;
        let pinned = upload_document(&router, b"%PDF-1.4\npinned").await;
        let purged = upload_document(&router, b"%PDF-1.4\npurged").await;

        for id in [&trashed, &purged] {
            let (status, _) = send(
                &router,
                request("DELETE", &format!("/api/v1/documents/{id}")),
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT);
        }
        let (status, image) = send(&router, generated_png()).await;
        assert_eq!(status, StatusCode::CREATED, "{image}");
        let image = image["id"].as_str().unwrap().to_owned();
        let re_encode = Request::builder()
            .method("POST")
            .uri(format!("/api/v1/images/{image}/renditions"))
            .header("authorization", "Bearer prototype-test-token")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"re_encode":true}"#))
            .unwrap();
        let (status, refreshed) = send(&router, re_encode).await;
        assert_eq!(status, StatusCode::OK, "{refreshed}");
        assert_eq!(refreshed["generation"], 2);

        let pin = Request::builder()
            .method("PUT")
            .uri(format!("/api/v1/documents/{pinned}/pin"))
            .header("authorization", "Bearer prototype-test-token")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"pinned":true}"#))
            .unwrap();
        let (status, _) = send(&router, pin).await;
        assert_eq!(status, StatusCode::OK);

        // Make the purged asset old enough for retention and sweep it, so the
        // bundle carries a tombstone with no directory.
        let purged_id = crate::ident::AssetId::parse(&purged).unwrap();
        state
            .store
            .backdate_deletion(&purged_id, crate::unix_now().unwrap() - 40 * 86_400)
            .await;
        *state.last_purge.lock().await = None;
        state.purge_expired_trash().await.unwrap();

        let (status, backup) = send(&router, request("POST", "/api/v1/backups")).await;
        assert_eq!(status, StatusCode::CREATED, "{backup}");
        let backup_id = backup["id"].as_str().unwrap().to_owned();

        // A credential created after the snapshot must survive the restore;
        // credentials belong to the running instance, not to the bundle.
        let create_token = Request::builder()
            .method("POST")
            .uri("/api/v1/tokens")
            .header("authorization", "Bearer prototype-test-token")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"name":"runtime"}"#))
            .unwrap();
        let (status, created_token) = send(&router, create_token).await;
        assert_eq!(status, StatusCode::CREATED, "{created_token}");
        let runtime_secret = created_token["token"].as_str().unwrap().to_owned();

        let (status, list) = send(&router, request("GET", "/api/v1/backups")).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(list["backups"][0]["id"], backup_id);
        assert!(list["backups"][0]["bytes"].as_u64().unwrap() > 0);

        let (status, archive) =
            download(&router, &format!("/api/v1/backups/{backup_id}/archive")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!archive.is_empty());

        // Change the live instance: add an asset and trash the one in the
        // snapshot. A restore must undo both.
        let _newer = upload_document(&router, b"%PDF-1.4\nnewer").await;
        let (status, _) = send(
            &router,
            request("DELETE", &format!("/api/v1/documents/{kept}")),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let restore = Request::builder()
            .method("POST")
            .uri("/api/v1/backups/restore")
            .header("authorization", "Bearer prototype-test-token")
            .header("content-type", "application/x-tar")
            .body(Body::from(archive))
            .unwrap();
        let (status, report) = send(&router, restore).await;
        assert_eq!(status, StatusCode::OK, "{report}");
        let upload_id = report["upload_id"].as_str().unwrap().to_owned();
        assert!(report["warnings"].as_array().is_some());
        assert!(report["created_at"].as_i64().is_some());

        let (status, applied) = send(
            &router,
            request(
                "POST",
                &format!("/api/v1/backups/restore/{upload_id}/apply"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{applied}");

        let runtime_tokens = Request::builder()
            .method("GET")
            .uri("/api/v1/tokens")
            .header("authorization", format!("Bearer {runtime_secret}"))
            .body(Body::empty())
            .unwrap();
        let (status, tokens) = send(&router, runtime_tokens).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "a token created after the snapshot must survive the restore: {tokens}"
        );
        assert!(
            tokens["tokens"]
                .as_array()
                .unwrap()
                .iter()
                .any(|token| token["name"] == "runtime"),
            "{tokens}"
        );

        let (status, listing) = send(&router, request("GET", "/api/v1/documents?limit=10")).await;
        assert_eq!(status, StatusCode::OK, "{listing}");
        assert_eq!(listing["total"], 2, "{listing}");
        let active: Vec<&str> = listing["assets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|asset| asset["id"].as_str().unwrap())
            .collect();
        assert!(active.contains(&kept.as_str()));
        assert!(active.contains(&pinned.as_str()));

        let (status, pinned_asset) = send(
            &router,
            request("GET", &format!("/api/v1/documents/{pinned}")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(pinned_asset["pinned"], true);
        assert_eq!(pinned_asset["state"], "active");

        let (status, trash) = send(&router, request("GET", "/api/v1/trash?limit=10")).await;
        assert_eq!(status, StatusCode::OK, "{trash}");
        let states: Vec<(&str, &str)> = trash["assets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|asset| {
                (
                    asset["id"].as_str().unwrap(),
                    asset["state"].as_str().unwrap(),
                )
            })
            .collect();
        assert!(states.contains(&(trashed.as_str(), "deleted")));
        assert!(states.contains(&(purged.as_str(), "purged")));

        let (status, _) = send(
            &router,
            request("GET", &format!("/api/v1/documents/{kept}")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, restored_image) =
            send(&router, request("GET", &format!("/api/v1/images/{image}"))).await;
        assert_eq!(status, StatusCode::OK, "{restored_image}");
        assert_eq!(restored_image["generation"], 2);
        let (status, _, bytes) =
            download_headers(&router, &format!("/media/{image}/w320?g=2")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!bytes.is_empty());

        let (status, _) = send(
            &router,
            request("DELETE", &format!("/api/v1/backups/{backup_id}")),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, list) = send(&router, request("GET", "/api/v1/backups")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list["backups"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn an_interrupted_swap_is_rolled_back_from_every_step() {
        let id = "abcdefghijklmnop";
        for stage in 0..=4 {
            let directory = tempfile::tempdir().unwrap();
            let data = directory.path().join("atlas");
            std::fs::create_dir_all(data.join("assets").join(id)).unwrap();
            std::fs::create_dir_all(data.join("trash").join(id)).unwrap();
            std::fs::write(data.join("atlas.sqlite3"), b"old-db").unwrap();
            std::fs::write(data.join("assets").join(id).join("file"), b"old-asset").unwrap();
            std::fs::write(data.join("trash").join(id).join("file"), b"old-trash").unwrap();

            let upload_id = "abcdefabcdefabcd";
            write_journal(&data, upload_id).await.unwrap();
            let rollback = data
                .join("staging/restores")
                .join(upload_id)
                .join("rollback");
            std::fs::create_dir_all(&rollback).unwrap();

            if stage >= 1 {
                std::fs::rename(data.join("assets"), rollback.join("assets")).unwrap();
                std::fs::rename(data.join("trash"), rollback.join("trash")).unwrap();
            }
            if stage >= 2 {
                std::fs::create_dir_all(data.join("assets").join(id)).unwrap();
                std::fs::create_dir_all(data.join("trash").join(id)).unwrap();
                std::fs::write(data.join("assets").join(id).join("file"), b"new-asset").unwrap();
                std::fs::write(data.join("trash").join(id).join("file"), b"new-trash").unwrap();
            }
            if stage >= 3 {
                std::fs::rename(data.join("atlas.sqlite3"), rollback.join("atlas.sqlite3"))
                    .unwrap();
            }
            if stage >= 4 {
                std::fs::write(data.join("atlas.sqlite3"), b"new-db").unwrap();
            }

            super::recover_interrupted_restore(&data)
                .await
                .unwrap_or_else(|error| panic!("stage {stage} failed: {error}"));
            assert_eq!(
                std::fs::read(data.join("atlas.sqlite3")).unwrap(),
                b"old-db",
                "stage {stage} did not restore the database"
            );
            assert_eq!(
                std::fs::read(data.join("assets").join(id).join("file")).unwrap(),
                b"old-asset",
                "stage {stage} did not restore the live directory"
            );
            assert_eq!(
                std::fs::read(data.join("trash").join(id).join("file")).unwrap(),
                b"old-trash",
                "stage {stage} did not restore the trashed directory"
            );
            assert!(!journal_path(&data).exists());
        }
    }

    #[tokio::test]
    async fn a_shallow_backup_restores_originals_without_renditions() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        let router = app(state);

        let (status, image) = send(&router, generated_png()).await;
        assert_eq!(status, StatusCode::CREATED, "{image}");
        let id = image["id"].as_str().unwrap().to_owned();
        assert!(!image["renditions"].as_array().unwrap().is_empty());

        let (status, backup) = send(&router, request("POST", "/api/v1/backups?shallow=true")).await;
        assert_eq!(status, StatusCode::CREATED, "{backup}");
        assert_eq!(backup["manifest"]["shallow"], true);
        assert_eq!(backup["manifest"]["counts"]["renditions"], 0);
        let backup_id = backup["id"].as_str().unwrap().to_owned();

        let (status, archive) =
            download(&router, &format!("/api/v1/backups/{backup_id}/archive")).await;
        assert_eq!(status, StatusCode::OK);
        let restore = Request::builder()
            .method("POST")
            .uri("/api/v1/backups/restore")
            .header("authorization", "Bearer prototype-test-token")
            .header("content-type", "application/x-tar")
            .body(Body::from(archive))
            .unwrap();
        let (status, report) = send(&router, restore).await;
        assert_eq!(status, StatusCode::OK, "{report}");
        assert_eq!(report["manifest"]["shallow"], true);
        assert!(
            report["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|warning| {
                    let warning = warning.as_str().unwrap();
                    warning.contains("shallow")
                        && warning.contains("POST /api/v1/animations/re-render")
                })
        );
        let upload_id = report["upload_id"].as_str().unwrap().to_owned();
        let (status, applied) = send(
            &router,
            request(
                "POST",
                &format!("/api/v1/backups/restore/{upload_id}/apply"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{applied}");

        let (status, restored) =
            send(&router, request("GET", &format!("/api/v1/images/{id}"))).await;
        assert_eq!(status, StatusCode::OK, "{restored}");
        assert_eq!(restored["renditions"].as_array().unwrap().len(), 0);
        let (status, body) = download(&router, &format!("/media/{id}/original")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.is_empty());
    }

    #[tokio::test]
    async fn restoring_marks_in_flight_uploads_failed() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        let asset_id = crate::ident::AssetId::generate(18).unwrap();
        let job_id = "uploadjob000000001";
        let now = crate::unix_now().unwrap();
        let created = state
            .store
            .create_upload_job(
                &crate::store::NewUploadJob {
                    id: job_id,
                    asset_id: &asset_id,
                    created_at: now,
                    kind: crate::model::Kind::Image,
                    source_format: crate::model::SourceFormat::Png,
                    bytes: 10,
                    sha256: "abc",
                    original_name: None,
                },
                10,
            )
            .await
            .unwrap();
        assert_eq!(created, crate::store::CreateUploadJob::Created);

        crate::api::fail_restored_upload_jobs(&state).await;
        let job = state.store.upload_job(job_id).await.unwrap().unwrap();
        assert_eq!(job.state, crate::store::JobState::Failed);
        assert_eq!(job.error_code.as_deref(), Some("restore_dropped_upload"));
    }

    #[tokio::test]
    async fn a_crash_mid_swap_is_rolled_back_before_the_database_opens() {
        let directory = tempfile::tempdir().unwrap();
        let config = test_config(directory.path().join("atlas"));
        let state = AppState::new(config.clone()).await.unwrap();
        let router = app(state.clone());
        let kept = upload_document(&router, b"%PDF-1.4\ncrashed").await;
        state.store.close_pool().await;

        let data_dir = config.data_dir.clone();
        let upload_id = "abcdefabcdefabcd";
        write_journal(&data_dir, upload_id).await.unwrap();

        // Simulate a crash after the old directories and database were moved
        // aside, but before the staged database became live.
        let rollback = data_dir
            .join("staging/restores")
            .join(upload_id)
            .join("rollback");
        std::fs::create_dir_all(&rollback).unwrap();
        std::fs::rename(data_dir.join("assets"), rollback.join("assets")).unwrap();
        std::fs::create_dir_all(data_dir.join("assets")).unwrap();
        std::fs::rename(data_dir.join("trash"), rollback.join("trash")).unwrap();
        std::fs::create_dir_all(data_dir.join("trash")).unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let live = data_dir.join(format!("atlas.sqlite3{suffix}"));
            if live.exists() {
                std::fs::rename(&live, rollback.join(format!("atlas.sqlite3{suffix}"))).unwrap();
            }
        }
        assert!(!data_dir.join("atlas.sqlite3").exists());
        drop(router);
        drop(state);

        // Starting Atlas must undo the swap before opening a database that
        // `create_if_missing` would otherwise recreate empty.
        let state = AppState::new(config).await.unwrap();
        assert!(!journal_path(&data_dir).exists());
        let id = crate::ident::AssetId::parse(&kept).unwrap();
        assert!(state.store.get_asset(&id).await.unwrap().is_some());
        assert!(
            data_dir
                .join("assets")
                .join(&kept)
                .join("original.pdf")
                .exists()
        );
    }

    #[tokio::test]
    async fn a_newer_schema_is_reported_so_validation_can_refuse_it() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("newer.sqlite3");
        let pool = SqlitePoolOptions::new()
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&path)
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let newer = crate::store::latest_schema_version() + 1;
        sqlx::query(
            "INSERT INTO _sqlx_migrations
                (version, description, success, checksum, execution_time)
             VALUES (?, 'from a newer Atlas', 1, X'00', 0)",
        )
        .bind(newer)
        .execute(&pool)
        .await
        .unwrap();
        drop(pool);

        let inspection = Store::inspect_snapshot(&path).await.unwrap();
        assert_eq!(inspection.schema_version, newer);
    }

    #[tokio::test]
    async fn a_file_that_is_not_a_database_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("junk.sqlite3");
        std::fs::write(&path, b"this is not sqlite").unwrap();
        assert!(Store::inspect_snapshot(&path).await.is_err());
    }

    #[test]
    fn a_snapshot_naming_a_missing_asset_directory_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let tree = directory.path().join("tree");
        std::fs::create_dir_all(tree.join("assets/abcdefghijklmnop")).unwrap();
        let ids = vec!["abcdefghijklmnop".to_owned()];
        assert!(verify_directories(&tree, &ids, &[]).is_ok());
        std::fs::remove_dir(tree.join("assets/abcdefghijklmnop")).unwrap();
        assert!(verify_directories(&tree, &ids, &[]).is_err());
        std::fs::create_dir_all(tree.join("trash/abcdefghijklmnop")).unwrap();
        assert!(verify_directories(&tree, &[], &ids).is_ok());
        std::fs::remove_dir(tree.join("trash/abcdefghijklmnop")).unwrap();
        assert!(verify_directories(&tree, &[], &ids).is_err());
    }

    #[tokio::test]
    async fn a_backup_refuses_to_start_while_one_is_running() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        let router = app(state.clone());
        let _running = state.backup_lock.lock().await;
        let (status, error) = send(&router, request("POST", "/api/v1/backups")).await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["error"]["code"], "backup_in_progress");
    }

    #[tokio::test]
    async fn a_backup_is_refused_when_the_volume_cannot_hold_another_copy() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        config.min_free_bytes = u64::MAX;
        let router = app(AppState::new(config).await.unwrap());
        let (status, error) = send(&router, request("POST", "/api/v1/backups")).await;
        assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE, "{error}");
        assert_eq!(error["error"]["code"], "insufficient_storage");
    }

    #[test]
    fn backup_enforces_the_same_member_cap_as_restore() {
        let mut members = MAX_ARCHIVE_MEMBERS - 1;
        assert!(add_member(&mut members).is_ok());
        assert!(add_member(&mut members).is_err());
    }

    #[tokio::test]
    async fn apply_pending_fails_fast_but_health_stays_available() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        let router = app(state.clone());

        state.restore_pending.store(true, Ordering::Release);
        let (status, health) = send(&router, request("GET", "/healthz")).await;
        assert_eq!(status, StatusCode::OK, "{health}");
        let (status, error) = send(&router, request("GET", "/api/v1/summary")).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{error}");
        assert_eq!(error["error"]["code"], "restore_in_progress");
        state.restore_pending.store(false, Ordering::Release);
    }

    #[tokio::test]
    async fn a_chunked_restore_upload_is_checked_against_free_space() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        config.min_free_bytes = u64::MAX;
        let router = app(AppState::new(config).await.unwrap());
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/backups/restore")
                    .header("authorization", "Bearer prototype-test-token")
                    .header("content-type", "application/x-tar")
                    .body(Body::from(vec![0_u8; 512]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INSUFFICIENT_STORAGE);
    }

    #[tokio::test]
    async fn unapplied_restores_expire() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        let root = state.config().data_dir.join("staging/restores");
        let old = root.join("aaaaaaaaaaaaaaaa");
        let fresh = root.join("bbbbbbbbbbbbbbbb");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&fresh).unwrap();
        std::fs::write(old.join("report.json"), b"{}").unwrap();
        std::fs::File::open(&old)
            .unwrap()
            .set_times(
                FileTimes::new().set_modified(SystemTime::now() - super::RESTORE_UPLOAD_TTL * 2),
            )
            .unwrap();
        std::fs::write(fresh.join("report.json"), b"{}").unwrap();

        cleanup_expired_restores(&state).await;
        assert!(!old.exists(), "an expired staged restore should be removed");
        assert!(fresh.exists(), "a fresh staged restore should be kept");
    }

    #[tokio::test]
    async fn restore_upload_enforces_its_own_byte_limit() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        config.backup_upload_max_bytes = 64;
        let router = app(AppState::new(config).await.unwrap());
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/backups/restore")
                    .header("authorization", "Bearer prototype-test-token")
                    .header("content-type", "application/x-tar")
                    .body(Body::from(vec![0_u8; 512]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }
}
