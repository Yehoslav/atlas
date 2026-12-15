mod api;
mod backup;
pub mod config;
mod disk;
mod error;
mod filename;
mod ident;
mod media;
mod model;
mod prune;
mod settings;
mod store;
mod token;

use std::{
    collections::HashMap,
    error::Error,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Weak,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use arc_swap::{ArcSwap, ArcSwapOption};
use axum::{
    Router,
    extract::{Request, State},
    http::{Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use error::UploadPauseReason;
use ident::AssetId;
use media::ImageProcessor;
use model::AssetState;
use store::Store;
use tokio::sync::{Mutex, OwnedMutexGuard, Semaphore};
use utoipa::OpenApi;
use utoipa_axum::{router::OpenApiRouter, routes};

include!(concat!(env!("OUT_DIR"), "/migrations.rs"));

pub use config::Config;
pub use ident::AssetId as PublicAssetId;

/// How long the opportunistic purge on upload may be skipped. Purge also runs
/// at startup, so this only bounds how often trash is swept on a busy host.
const PURGE_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// One consistent configuration and processor pair for a conversion.
///
/// A conversion captures this once when it starts, so a live settings change
/// cannot mix widths, formats, limits, or timeouts within one operation.
#[derive(Clone)]
pub(crate) struct ConversionSnapshot {
    pub config: Config,
    pub processor: Arc<ImageProcessor>,
}

/// Shared service state.
///
/// # Locking
///
/// Three locks cover the restore, backup, and lifecycle windows:
///
/// - [`AppState::restore_gate`] is held read for the duration of a request or
///   background operation, and write by a restore apply. `restore_pending`
///   makes new requests fail fast while an apply waits; `/healthz` and
///   `/readyz` bypass it.
/// - `backup_lock` is a mutex held by backup creation, trash purge, and the
///   commit and unlinks of a rendition prune, so those never overlap. It does
///   not itself protect asset moves.
/// - `lifecycle_lock` is held write by backup creation for the snapshot and
///   copy, and read by delete and restore-from-trash across their row update
///   and directory rename.
///
/// A backup therefore takes both locks: `backup_lock` against purge and another
/// backup, then `lifecycle_lock` against asset moves. The acquisition order is
/// `restore_gate` (or the apply's pending flag and write side), then
/// `backup_lock`, then `lifecycle_lock`. Delete and restore-from-trash take the
/// per-asset conversion lock first and then `lifecycle_lock` read. No path
/// holds `lifecycle_lock` while waiting for a conversion permit, so those two
/// orders cannot form a cycle. A rendition prune takes the per-asset
/// conversion lock and then `backup_lock`; backup creation and purge never
/// wait for a per-asset lock, so that order cannot form one either.
///
/// `upload_jobs_lock` is separate: it serializes async upload acceptance and
/// promotion against each other, not against restore, backup, or lifecycle.
#[derive(Clone)]
pub struct AppState {
    /// Swapped whole when the settings API applies a change, so a request
    /// reads one consistent configuration instead of a field-by-field mix.
    config: Arc<ArcSwap<Config>>,
    pub(crate) store: Store,
    /// Rebuilt when image limits, timeouts, or the executable change.
    image_processor: Arc<ArcSwap<ImageProcessor>>,
    /// The paired configuration and processor a conversion starts with.
    conversion: Arc<ArcSwap<ConversionSnapshot>>,
    pub(crate) upload_slots: Arc<Semaphore>,
    /// Replaced when `conversion_concurrency` changes. In-flight conversions
    /// keep the semaphore they acquired from; only new work sees the new one.
    conversion_slots: Arc<ArcSwap<Arc<Semaphore>>>,
    /// How many async uploads may convert or wait for a conversion permit at
    /// once: as many as there are permits. The rest of the backlog waits
    /// here, so a synchronous upload or a re-render queues behind at most
    /// one conversion per permit, not behind every accepted upload.
    upload_job_slots: Arc<ArcSwap<Arc<Semaphore>>>,
    asset_conversion_locks: Arc<Mutex<HashMap<String, Weak<Mutex<()>>>>>,
    /// Serializes async upload acceptance and promotion. See the locking note
    /// on [`AppState`].
    pub(crate) upload_jobs_lock: Arc<Mutex<()>>,
    /// Serializes settings-file writes and the live swap they cause.
    pub(crate) settings_lock: Arc<Mutex<()>>,
    /// How many accepted async uploads may wait to convert at once.
    pub(crate) max_pending_uploads: usize,
    /// How many re-render or prune jobs may be active at once, per family.
    pub(crate) max_pending_render_jobs: usize,
    /// How many live images one async re-render walk job snapshots before
    /// returning a `next` cursor for the next job.
    pub(crate) max_async_re_render_walk_items: usize,
    /// Set once after a process-wide failure, stopping new async upload
    /// conversions until a restart. Deliberately in memory: restarting
    /// clears it and resumes the jobs still active in SQLite.
    upload_pause: Arc<std::sync::RwLock<Option<UploadPauseReason>>>,
    /// Consecutive async uploads that failed to start the processor. A single
    /// resource-pressure spawn failure is transient; repeated ones pause the
    /// queue. In memory like the pause itself.
    processor_failure_streak: Arc<AtomicU32>,
    /// Cancelled when the process begins shutting down, so background work
    /// stops waiting to retry instead of holding up the exit.
    pub(crate) shutdown: tokio_util::sync::CancellationToken,
    pub(crate) last_purge: Arc<Mutex<Option<Instant>>>,
    /// Held by backup creation and trash purge. See the locking note on
    /// [`AppState`].
    pub(crate) backup_lock: Arc<Mutex<()>>,
    /// Held read by normal requests and write by restore apply. See the
    /// locking note on [`AppState`].
    pub(crate) restore_gate: Arc<tokio::sync::RwLock<()>>,
    /// New requests fail fast while an apply waits or swaps. See the locking
    /// note on [`AppState`].
    pub(crate) restore_pending: Arc<AtomicBool>,
    /// Incremented when a restore replaces the database. Background jobs
    /// capture it at start and stop when it changes, so work selected from the
    /// old instance cannot write rows into the restored one.
    pub(crate) restore_epoch: Arc<AtomicU64>,
    /// Held write by backup creation, read by delete and restore-from-trash.
    /// See the locking note on [`AppState`].
    pub(crate) lifecycle_lock: Arc<tokio::sync::RwLock<()>>,
    /// The OpenAPI document, built once in `app()` from the same handlers the
    /// router serves and refreshed when live settings change. Empty until
    /// then, which is why the handler expects it.
    pub(crate) openapi: Arc<ArcSwapOption<utoipa::openapi::OpenApi>>,
}

impl AppState {
    pub async fn new(mut config: Config) -> Result<Self, Box<dyn Error + Send + Sync>> {
        create_private_dir(&config.data_dir, false).await?;
        config.data_dir = tokio::fs::canonicalize(&config.data_dir).await?;
        create_private_dir(&config.data_dir.join("staging"), true).await?;
        create_private_dir(&config.data_dir.join("assets"), true).await?;
        create_private_dir(&config.data_dir.join("trash"), true).await?;
        create_private_dir(&config.data_dir.join("uploads"), true).await?;
        create_private_dir(&config.data_dir.join("backups"), true).await?;

        // A restore that crashed mid-swap leaves a journal. Finish or undo the
        // swap before opening a database, so a missing file cannot become a
        // freshly created empty one and a later recovery cannot delete the
        // asset directories that belong to it.
        backup::recover_interrupted_restore(&config.data_dir).await?;

        let store = Store::connect(&config.data_dir.join("atlas.sqlite3")).await?;
        recover_incomplete_storage(&config.data_dir, &store).await?;
        // `-profile` takes a file, so the embedded profile is written out.
        let srgb_profile = config.data_dir.join("sRGB.icc");
        tokio::fs::write(&srgb_profile, media::SRGB_PROFILE).await?;
        let processor_failure_streak = Arc::new(AtomicU32::new(0));
        let image_processor = ImageProcessor::new(
            config.magick_bin.clone(),
            srgb_profile,
            config.max_image_pixels,
            config.max_image_dimension,
            config.magick_timeout,
        );
        image_processor
            .verify_formats(&config.rendition_formats)
            .await?;
        image_processor.verify_colour_management().await?;
        // Which animated formats this build really round-trips is proven
        // here, not read from its format listing; see `probe_animation`.
        let animation_support = image_processor
            .probe_animation(&config.data_dir.join("staging"))
            .await;
        tracing::info!(
            sources = ?animation_support.sources.iter().map(|format| format.key()).collect::<Vec<_>>(),
            renditions = ?animation_support.renditions.iter().map(|format| format.key()).collect::<Vec<_>>(),
            keeps_loop_count = ?animation_support.keeps_loop_count.iter().map(|format| format.key()).collect::<Vec<_>>(),
            "animated formats this ImageMagick build round-trips"
        );
        let image_processor = image_processor
            .with_animation_limits(animation_limits(&config))
            .with_animation_support(animation_support)
            .with_processor_failure_streak(processor_failure_streak.clone());

        let conversion_concurrency = config.conversion_concurrency;
        let processor = Arc::new(image_processor);
        let conversion = Arc::new(ArcSwap::from_pointee(ConversionSnapshot {
            config: config.clone(),
            processor: processor.clone(),
        }));
        let state = Self {
            config: Arc::new(ArcSwap::from_pointee(config)),
            store,
            image_processor: Arc::new(ArcSwap::from_pointee((*processor).clone())),
            conversion,
            upload_slots: Arc::new(Semaphore::new(2)),
            conversion_slots: Arc::new(ArcSwap::from_pointee(Arc::new(Semaphore::new(
                conversion_concurrency,
            )))),
            upload_job_slots: Arc::new(ArcSwap::from_pointee(Arc::new(Semaphore::new(
                conversion_concurrency,
            )))),
            asset_conversion_locks: Arc::new(Mutex::new(HashMap::new())),
            upload_jobs_lock: Arc::new(Mutex::new(())),
            settings_lock: Arc::new(Mutex::new(())),
            max_pending_uploads: api::MAX_PENDING_UPLOADS,
            max_pending_render_jobs: api::MAX_PENDING_RENDER_JOBS,
            max_async_re_render_walk_items: api::MAX_ASYNC_RE_RENDER_IDS,
            upload_pause: Arc::new(std::sync::RwLock::new(None)),
            processor_failure_streak,
            shutdown: tokio_util::sync::CancellationToken::new(),
            last_purge: Arc::new(Mutex::new(None)),
            backup_lock: Arc::new(Mutex::new(())),
            restore_gate: Arc::new(tokio::sync::RwLock::new(())),
            restore_pending: Arc::new(AtomicBool::new(false)),
            restore_epoch: Arc::new(AtomicU64::new(0)),
            lifecycle_lock: Arc::new(tokio::sync::RwLock::new(())),
            openapi: Arc::new(ArcSwapOption::empty()),
        };

        backup::spawn_restore_cleanup(state.clone());

        if state.store.token_count().await? == 0 && state.config().api_token.is_none() {
            return Err(Box::new(std::io::Error::other(
                "ATLAS_API_TOKEN must be set for the first start; it seeds the first stored token and may be removed afterwards",
            )));
        }
        state.seed_environment_token().await?;
        let now = unix_now()?;
        if state.store.active_token_count(now).await? == 0 {
            tracing::warn!(
                "no API token is active; set ATLAS_API_TOKEN or restore a stored token before expecting authenticated requests"
            );
        } else if state.store.active_permanent_token_count().await? == 0 {
            tracing::warn!(
                "every active API token expires; create a token without an expiry before the last one runs out"
            );
        }

        match state.purge_expired_trash().await {
            Ok(0) => {}
            Ok(purged) => tracing::info!(purged, "purged expired trashed assets at startup"),
            Err(error) => tracing::error!(%error, "startup trash purge failed"),
        }

        // A restart onto a full disk must still start, serve reads, and let the
        // operator purge: warning is the whole response here. Writes refuse
        // themselves when they see the floor, which is the one place refusing
        // is safe.
        match disk::space(&state.config().data_dir) {
            Ok(space) if space.free_bytes < state.config().min_free_bytes => {
                tracing::warn!(
                    free_bytes = space.free_bytes,
                    min_free_bytes = state.config().min_free_bytes,
                    "data directory is below the configured free-space floor; uploads and re-renders will be refused"
                );
            }
            Ok(_) => {}
            Err(error) => {
                tracing::error!(%error, "cannot read free space for the data directory");
            }
        }

        // Jobs the previous process left queued or running continue here,
        // before the service answers requests: the connection that started
        // them is long gone, which is the point of a job.
        api::resume_re_render_jobs(state.clone()).await;
        api::resume_upload_jobs(state.clone()).await;
        prune::resume_prune_jobs(state.clone()).await;

        Ok(state)
    }

    /// Tell background work the process is going away. Jobs interrupted by
    /// it are left as they are, for the next process to resume.
    pub fn begin_shutdown(&self) {
        self.shutdown.cancel();
    }

    pub(crate) fn config(&self) -> Arc<Config> {
        self.config.load_full()
    }

    /// Apply `ATLAS_API_TOKEN` as the first-start or recovery credential when
    /// no stored token is active. It becomes an ordinary hashed row, so it can
    /// be rotated away through the API. A secret that was already stored and
    /// then revoked or expired is not revived by a restart; recovery needs a
    /// new environment value.
    pub(crate) async fn seed_environment_token(&self) -> Result<(), Box<dyn Error + Send + Sync>> {
        let config = self.config();
        let Some(token) = config.api_token.as_deref() else {
            return Ok(());
        };
        let now = unix_now()?;
        let id = token::random_id().map_err(|error| {
            std::io::Error::other(format!("cannot generate a token id: {error}"))
        })?;
        match self
            .store
            .seed_environment_token(&id, &token::hash(token), "environment", now)
            .await
        {
            Ok(true) => tracing::info!(
                "seeded the API token from ATLAS_API_TOKEN; it is now a normal stored token"
            ),
            Ok(false) => {
                tracing::debug!(
                    "ATLAS_API_TOKEN was not applied; a token is active or this secret was already stored and is now revoked or expired"
                )
            }
            Err(error) => return Err(Box::new(error)),
        }
        Ok(())
    }

    pub(crate) fn image_processor(&self) -> Arc<ImageProcessor> {
        self.image_processor.load_full()
    }

    pub(crate) fn conversion_snapshot(&self) -> Arc<ConversionSnapshot> {
        self.conversion.load_full()
    }

    pub(crate) fn processor_failure_streak(&self) -> Arc<AtomicU32> {
        self.processor_failure_streak.clone()
    }

    pub(crate) fn conversion_slots(&self) -> Arc<Semaphore> {
        (*self.conversion_slots.load_full()).clone()
    }

    pub(crate) fn upload_job_slots(&self) -> Arc<Semaphore> {
        (*self.upload_job_slots.load_full()).clone()
    }

    /// Why async upload processing is paused, if it is.
    pub(crate) fn upload_pause_reason(&self) -> Option<UploadPauseReason> {
        match self.upload_pause.read() {
            Ok(pause) => *pause,
            // A panic while setting the pause must not turn every poll and
            // intake into a second panic; the value is a plain Copy enum.
            Err(poisoned) => *poisoned.into_inner(),
        }
    }

    /// Count one more consecutive async upload processor failure.
    pub(crate) fn record_processor_failure(&self) -> u32 {
        self.processor_failure_streak
            .fetch_add(1, Ordering::Relaxed)
            + 1
    }

    /// Stop new async upload conversions after a process-wide failure.
    ///
    /// Returns `true` only for the failure that actually set the pause, so the
    /// caller logs the incident once; later failures are consequences of the
    /// same condition. The affected-job count is best effort because the store
    /// itself may be what broke.
    pub(crate) async fn pause_upload_processing(
        &self,
        reason: UploadPauseReason,
        job_id: &str,
        cause: &str,
    ) -> bool {
        {
            let mut pause = match self.upload_pause.write() {
                Ok(pause) => pause,
                Err(poisoned) => poisoned.into_inner(),
            };
            if pause.is_some() {
                return false;
            }
            *pause = Some(reason);
        }
        match self.store.active_upload_count().await {
            Ok(affected_jobs) => tracing::error!(
                job = %job_id,
                reason = reason.key(),
                cause,
                affected_jobs,
                "pausing async upload processing after a process-wide failure"
            ),
            Err(error) => tracing::error!(
                job = %job_id,
                reason = reason.key(),
                cause,
                %error,
                "pausing async upload processing after a process-wide failure; \
                 could not count affected jobs"
            ),
        }
        true
    }

    pub(crate) fn asset_dir(&self, id: &AssetId) -> PathBuf {
        self.config().data_dir.join("assets").join(id.as_str())
    }

    pub(crate) fn staging_dir(&self, id: &AssetId) -> PathBuf {
        self.config().data_dir.join("staging").join(id.as_str())
    }

    /// Where an accepted async upload keeps its original until the job is
    /// terminal. Outside `staging/`, which startup empties, so a crash
    /// mid-conversion converts the same bytes again.
    pub(crate) fn upload_job_dir(&self, job_id: &str) -> PathBuf {
        self.config().data_dir.join("uploads").join(job_id)
    }

    pub(crate) fn trash_dir(&self, id: &AssetId) -> PathBuf {
        self.config().data_dir.join("trash").join(id.as_str())
    }

    pub(crate) fn backups_dir(&self) -> PathBuf {
        self.config().data_dir.join("backups")
    }

    /// Where an unfinished bundle is written before it is renamed into
    /// `backups/`: an incomplete backup is just another staging artifact.
    pub(crate) fn backup_staging_dir(&self) -> PathBuf {
        self.config().data_dir.join("staging").join("backups")
    }

    pub(crate) fn backup_path(&self, id: &str) -> PathBuf {
        self.backups_dir().join(format!("{id}.tar"))
    }

    /// A restore upload and its extracted tree, under staging so startup
    /// discards an upload that was never applied.
    pub(crate) fn restore_staging_dir(&self, upload_id: &str) -> PathBuf {
        self.config()
            .data_dir
            .join("staging")
            .join("restores")
            .join(upload_id)
    }

    /// Serialize conversions of the same asset while allowing distinct assets
    /// to use the configured global conversion capacity concurrently.
    pub(crate) async fn lock_asset_conversion(&self, id: &AssetId) -> OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.asset_conversion_locks.lock().await;
            locks.retain(|_, lock| lock.strong_count() > 0);
            match locks.get(id.as_str()).and_then(Weak::upgrade) {
                Some(lock) => lock,
                None => {
                    let lock = Arc::new(Mutex::new(()));
                    locks.insert(id.to_string(), Arc::downgrade(&lock));
                    lock
                }
            }
        };
        lock.lock_owned().await
    }

    /// Discard trashed assets that are past the retention window and that no
    /// consumer has pinned. Runs at startup and, throttled, after an upload.
    pub(crate) async fn purge_expired_trash(&self) -> Result<usize, Box<dyn Error + Send + Sync>> {
        if !self.claim_purge_slot().await {
            return Ok(0);
        }

        // A backup copies `trash/` after snapshotting the database, so a purge
        // running in between could remove a directory the snapshot names. The
        // same lock makes backup creation and purging take turns. A purge
        // skips rather than queues if a restore is applying.
        let Ok(_restore_guard) = self.restore_gate.try_read() else {
            return Ok(0);
        };
        let _backup_guard = self.backup_lock.lock().await;

        let now = unix_now()?;
        let retention = i64::from(self.config().trash_retention_days).saturating_mul(24 * 60 * 60);
        let candidates = self.store.purge_candidates(now - retention).await?;
        let mut purged = 0;
        for candidate in candidates {
            let Ok(id) = AssetId::parse(&candidate) else {
                tracing::error!("stored asset id is not a valid identifier: {candidate}");
                continue;
            };

            // Tombstone first: a crash here leaves bytes that startup recovery
            // removes, while the reverse order would publish an asset whose
            // bytes are already gone.
            if !self.store.mark_purged(&id, now).await? {
                continue;
            }
            match tokio::fs::remove_dir_all(self.trash_dir(&id)).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(Box::new(error)),
            }
            purged += 1;
        }

        if purged > 0 {
            tracing::info!(purged, "purged expired trashed assets");
        }
        Ok(purged)
    }

    /// Claim the right to sweep, so concurrent uploads purge at most once per
    /// interval. The timestamp is taken before the work starts.
    async fn claim_purge_slot(&self) -> bool {
        let mut last = self.last_purge.lock().await;
        if last.is_some_and(|previous| previous.elapsed() < PURGE_INTERVAL) {
            return false;
        }
        *last = Some(Instant::now());
        true
    }
}

/// The animation caps a configuration sets for the image processor.
pub(crate) fn animation_limits(config: &Config) -> media::AnimationLimits {
    media::AnimationLimits {
        max_frames: config.max_animation_frames,
        max_pixels: config.max_animation_pixels,
        timeout: config.animation_processing_timeout,
    }
}

pub(crate) fn unix_now() -> Result<i64, Box<dyn Error + Send + Sync>> {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH)?;
    Ok(elapsed.as_secs() as i64)
}

async fn create_private_dir(path: &Path, allow_tighten_existing: bool) -> std::io::Result<()> {
    let existed = match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) => {
            if !metadata.file_type().is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "Atlas storage paths must be real directories, not files or symlinks",
                ));
            }
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error),
    };

    tokio::fs::create_dir_all(path).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let metadata = tokio::fs::symlink_metadata(path).await?;
        let permissions = metadata.permissions().mode();
        if existed && permissions & 0o077 != 0 && !allow_tighten_existing {
            let mut entries = tokio::fs::read_dir(path).await?;
            if entries.next_entry().await?.is_some() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "Atlas storage directory {} has unsafe permissions {:o}; make it private before starting Atlas",
                        path.display(),
                        permissions & 0o777
                    ),
                ));
            }
        }
        if !existed || permissions & 0o077 != 0 {
            tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).await?;
        }
    }
    Ok(())
}

async fn remove_path(path: &Path) -> std::io::Result<()> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.file_type().is_dir() => tokio::fs::remove_dir_all(path).await,
        Ok(_) => tokio::fs::remove_file(path).await,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Bring the stored files back in line with the index after a crash.
///
/// Staging is always discarded, and a directory with no row is un-published
/// work. A rendition file that only a prune tombstone still names is a prune
/// interrupted between its commit and its unlinks, and is removed. An async upload's original survives only while its job is still
/// converting, which is what lets the job resume. Anything else is moved back to where its row says it belongs, so an
/// interrupted delete or restore converges. The trash itself is left alone: a
/// trashed asset is a deliberate state, not a crash artifact, and only the
/// retention sweep discards it.
pub(crate) async fn recover_incomplete_storage(
    data_dir: &Path,
    store: &Store,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let staging_dir = data_dir.join("staging");
    let mut entries = tokio::fs::read_dir(&staging_dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        remove_path(&entry.path()).await?;
    }

    // An upload waiting to convert keeps its original; anything else here is
    // left over from a job that already finished, or from an intake that
    // crashed between moving its bytes and writing its row.
    let active: std::collections::HashSet<String> = store
        .active_upload_jobs()
        .await?
        .into_iter()
        .map(|job| job.id)
        .collect();
    let mut entries = tokio::fs::read_dir(data_dir.join("uploads")).await?;
    while let Some(entry) = entries.next_entry().await? {
        let keep = entry
            .file_name()
            .to_str()
            .is_some_and(|name| active.contains(name));
        if !keep {
            remove_path(&entry.path()).await?;
        }
    }

    let states = store.asset_states().await?;
    let assets_dir = data_dir.join("assets");
    let trash_dir = data_dir.join("trash");

    for directory in [&assets_dir, &trash_dir] {
        let mut entries = tokio::fs::read_dir(directory).await?;
        while let Some(entry) = entries.next_entry().await? {
            let raw = entry.file_name();
            let Some(id) = raw.to_str().and_then(|name| AssetId::parse(name).ok()) else {
                tracing::warn!(entry = %raw.to_string_lossy(), "removing unrecognized entry from Atlas storage");
                remove_path(&entry.path()).await?;
                continue;
            };

            match states.get(id.as_str()) {
                None => remove_path(&entry.path()).await?,
                Some(AssetState::Purged) => remove_path(&entry.path()).await?,
                Some(_) => {}
            }
        }
    }

    for (id, state) in &states {
        let live = assets_dir.join(id);
        let trashed = trash_dir.join(id);
        let live_exists = tokio::fs::symlink_metadata(&live).await.is_ok();
        let trashed_exists = tokio::fs::symlink_metadata(&trashed).await.is_ok();

        match (state.is_retired(), live_exists, trashed_exists) {
            (true, false, true) | (false, true, false) => {}
            (true, true, trashed_exists) => {
                // Renaming onto an existing directory fails, so keep the copy
                // the row already points at.
                if trashed_exists {
                    remove_path(&live).await?;
                } else {
                    tokio::fs::rename(&live, &trashed).await?;
                    tracing::warn!(asset = %id, "completed an interrupted delete during recovery");
                }
            }
            (false, live_exists, true) => {
                if live_exists {
                    remove_path(&trashed).await?;
                } else {
                    tokio::fs::rename(&trashed, &live).await?;
                    tracing::warn!(asset = %id, "completed an interrupted restore during recovery");
                }
            }
            _ => {}
        }
    }

    for (id, file_name) in store.unreferenced_pruned_files().await? {
        // The names come from the database, which a restore can bring in, so
        // only a plain rendition file name inside the asset's own directory
        // is ever unlinked.
        let Ok(id) = AssetId::parse(&id) else {
            tracing::warn!(asset = %id, "pruned rendition names an invalid asset id; leaving it");
            continue;
        };
        if !prune::is_rendition_file_name(&file_name) {
            tracing::warn!(asset = %id, file = %file_name, "pruned rendition has an unsafe file name; leaving it");
            continue;
        }
        for directory in [&assets_dir, &trash_dir] {
            let path = directory.join(id.as_str()).join(&file_name);
            match tokio::fs::remove_file(&path).await {
                Ok(()) => {
                    tracing::warn!(asset = %id, file = %file_name, "completed an interrupted rendition prune during recovery");
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                // Only disk is at stake, so a file that cannot go yet does
                // not keep the service from starting.
                Err(error) => {
                    tracing::error!(asset = %id, file = %file_name, %error, "could not remove a pruned rendition file");
                }
            }
        }
    }

    Ok(())
}

/// The document served at `/api/v1/openapi.json`.
///
/// The paths and schemas come from the handlers registered with
/// `utoipa_axum::routes!`, so a route that is not annotated is not served:
/// the document cannot describe a route the router does not have, and the
/// router cannot have a route the document does not describe.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "Atlas",
        version = env!("CARGO_PKG_VERSION"),
        description = "The HTTP API of an Atlas instance. This contract is pre-1.0: routes and responses may change, and the `api` number on /readyz marks a breaking change."
    ),
    security(("bearer" = [])),
    modifiers(&BearerAuth)
)]
struct ApiDoc;

/// Adds the bearer scheme the routes refer to.
struct BearerAuth;

impl utoipa::Modify for BearerAuth {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        if let Some(components) = openapi.components.as_mut() {
            components.add_security_scheme(
                "bearer",
                utoipa::openapi::security::SecurityScheme::Http(
                    utoipa::openapi::security::HttpBuilder::new()
                        .scheme(utoipa::openapi::security::HttpAuthScheme::Bearer)
                        .build(),
                ),
            );
        }
    }
}

pub fn app(state: AppState) -> Router {
    let (router, mut document) = OpenApiRouter::with_openapi(ApiDoc::openapi())
        // One `routes!` per path: handlers in a single call must share it, and
        // the macro folds their methods into one method router.
        .routes(routes!(api::health))
        .routes(routes!(api::ready))
        .routes(routes!(api::openapi))
        .routes(routes!(api::upload_image, api::list_images))
        .routes(routes!(api::upload_document, api::list_documents))
        .routes(routes!(api::upload_animation, api::list_animations))
        .routes(routes!(api::refresh_animation_renditions))
        .routes(routes!(api::get_asset, api::delete_asset))
        .routes(routes!(api::restore_asset))
        .routes(routes!(api::set_pin))
        .routes(routes!(api::rename_asset))
        .routes(routes!(api::set_data))
        .routes(routes!(api::bulk_actions))
        .routes(routes!(api::refresh_renditions))
        .routes(routes!(api::re_render_images))
        .routes(routes!(api::get_re_render_job))
        .routes(routes!(prune::prune_renditions))
        .routes(routes!(prune::get_prune_job))
        .routes(routes!(api::get_upload_job))
        .routes(routes!(api::list_jobs))
        .routes(routes!(api::get_job))
        .routes(routes!(api::cancel_job))
        .routes(routes!(api::asset_states))
        .routes(routes!(api::assets_by_hash))
        .routes(routes!(api::summary))
        .routes(routes!(api::list_formats))
        .routes(routes!(
            settings::get_settings,
            settings::update_settings,
            settings::delete_settings
        ))
        .routes(routes!(token::create_token, token::list_tokens))
        .routes(routes!(token::revoke_token))
        .routes(routes!(api::list_trash))
        .routes(routes!(api::get_original))
        .routes(routes!(api::get_rendition))
        .routes(routes!(api::get_poster))
        .routes(routes!(backup::create_backup, backup::list_backups))
        .routes(routes!(backup::download_backup, backup::delete_backup))
        .routes(routes!(backup::upload_restore))
        .routes(routes!(backup::apply_restore))
        .split_for_parts();
    add_live_examples(&mut document, &state);
    // The handlers read it back from the state, so a second `app()` on a clone
    // of the same state replaces the first document.
    state.openapi.store(Some(Arc::new(document)));
    let router = router.with_state(state.clone());
    // The access guard is the outer layer, so a request from outside the local
    // trust boundary is refused before it can wait on instance state.
    router
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            hold_restore_gate,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state,
            guard_api_access,
        ))
}

/// Keep a local-only instance from accepting API requests from another host.
///
/// Atlas cannot see the host's port mapping or the reverse proxy's route
/// table, so exposure is inferred from the connection it receives. Loopback is
/// always local; inside a container, a private bridge peer is local too, which
/// is how a port published on the same host reaches Atlas. This is best-effort:
/// a published port or userland proxy can make an outside caller appear as the
/// bridge gateway. Any other peer is refused until the operator sets
/// `ATLAS_API_EXPOSED=true`.
///
/// Public media, `/healthz` and `/readyz` are not part of this guard. Every
/// `/api/v1/` path, including the OpenAPI document, is.
async fn guard_api_access(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let guarded = {
        let path = request.uri().path();
        path == "/api/v1" || path.starts_with("/api/v1/")
    };
    let peer = request
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|axum::extract::ConnectInfo(address)| *address);

    if !guarded || state.config().api_exposed {
        return next.run(request).await;
    }

    // Tests and in-process consumers build the router without connection
    // information. Treat that as local; a real socket served by `main` always
    // carries it.
    let local = peer.is_none_or(|peer| {
        peer.ip().is_loopback() || (is_containerized() && container_peer_is_local(peer.ip()))
    });
    if local {
        return next.run(request).await;
    }

    error::ApiError::new(
        StatusCode::FORBIDDEN,
        "api_not_exposed",
        "This Atlas instance is local-only; set ATLAS_API_EXPOSED=true and ATLAS_API_TOKEN to accept API requests from another host.",
    )
    .into_response()
}

/// A container is the one common case where the API is reached through a
/// private bridge address that is still the same host. A host install gets no
/// such allowance: only loopback is local there, so a consumer on another
/// machine must make the exposure decision explicitly.
fn is_containerized() -> bool {
    static CONTAINERIZED: LazyLock<bool> = LazyLock::new(|| {
        Path::new("/.dockerenv").exists()
            || Path::new("/run/.containerenv").exists()
            || std::env::var_os("KUBERNETES_SERVICE_HOST").is_some()
    });
    *CONTAINERIZED
}

/// Whether a peer is on the container's own private subnet.
///
/// A consumer container arrives from another address on the same network, and
/// a published port on the same host can arrive from the gateway. Both are
/// treated as local, which is best-effort rather than a network boundary: a
/// userland proxy can make an outside caller look like the gateway too. Docker's
/// default networks are `/16`, and the local address is discovered from the
/// route table without sending a packet, so a different machine on another
/// private network is not admitted merely for being private.
fn container_peer_is_local(peer: std::net::IpAddr) -> bool {
    let std::net::IpAddr::V4(peer) = peer else {
        return false;
    };
    if !peer.is_private() && !peer.is_link_local() {
        return false;
    }
    let Some(local) = local_ipv4() else {
        return false;
    };
    let local = local.octets();
    let peer = peer.octets();
    local[0] == peer[0] && local[1] == peer[1]
}

/// The address the host would use for an outbound connection.
fn local_ipv4() -> Option<std::net::Ipv4Addr> {
    static LOCAL: LazyLock<Option<std::net::Ipv4Addr>> = LazyLock::new(|| {
        // TEST-NET-1 is not routable; connecting a UDP socket only asks the
        // kernel to choose a source address and sends no packet.
        let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
        socket.connect("192.0.2.1:9").ok()?;
        match socket.local_addr().ok()? {
            std::net::SocketAddr::V4(address) => Some(*address.ip()),
            std::net::SocketAddr::V6(_) => None,
        }
    });
    *LOCAL
}

/// Keep a restore from swapping files under an in-flight request.
///
/// New requests fail fast with `503 restore_in_progress` while an apply is
/// pending or running, instead of queueing behind a fair writer. `/healthz`
/// and `/readyz` bypass the gate so liveness and readiness stay answerable.
/// The apply route manages the write side itself, and backup creation takes
/// the read side inside its detached task; both are exempt here for the same
/// reason.
async fn hold_restore_gate(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    if path == "/healthz" || path == "/readyz" {
        return next.run(request).await;
    }
    let is_apply = path.starts_with("/api/v1/backups/restore/") && path.ends_with("/apply");
    let is_backup_create = request.method() == Method::POST && path == "/api/v1/backups";
    if is_apply || is_backup_create {
        return next.run(request).await;
    }
    if state.restore_pending.load(Ordering::Acquire) {
        return restore_in_progress();
    }
    let Ok(_guard) = state.restore_gate.try_read() else {
        return restore_in_progress();
    };
    next.run(request).await
}

fn restore_in_progress() -> Response {
    error::ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "restore_in_progress",
        "A restore is applying; retry when it finishes.",
    )
    .into_response()
}

/// Put the instance's own widths and formats into the document as examples.
///
/// The schemas stay static and per-build; only the examples are per-instance,
/// so a generator sees the values this deployment actually uses without the
/// contract becoming a description of one host.
pub(crate) fn add_live_examples(document: &mut utoipa::openapi::OpenApi, state: &AppState) {
    let config = state.config();
    let widths = config.variant_widths.clone();
    let formats: Vec<&'static str> = config
        .rendition_formats
        .iter()
        .map(|format| format.key())
        .collect();
    let (free_bytes, writable) =
        api::ready_disk(disk::space(&config.data_dir), config.min_free_bytes);
    let Some(item) = document.paths.paths.get_mut("/readyz") else {
        return;
    };
    let Some(operation) = item.get.as_mut() else {
        return;
    };
    let Some(utoipa::openapi::RefOr::T(response)) = operation.responses.responses.get_mut("200")
    else {
        return;
    };
    if let Some(utoipa::openapi::RefOr::T(media)) = response.content.get_mut("application/json") {
        media.example = Some(serde_json::json!({
            "ok": true,
            "version": env!("CARGO_PKG_VERSION"),
            "api": api::API_COMPATIBILITY,
            "rendition_widths": widths,
            "formats": formats,
            "writable": writable,
            "free_bytes": free_bytes,
        }));
    }
}

#[cfg(test)]
pub(crate) mod test_env {
    use std::sync::{Mutex, MutexGuard, OnceLock};

    /// Environment variables are process-global, so tests that set them must
    /// not run concurrently with each other or with a settings reload.
    pub(crate) fn lock() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// SAFETY: callers hold [`lock`], so no other test reads or writes these
    /// variables concurrently.
    pub(crate) fn set_var(name: &str, value: &str) {
        unsafe { std::env::set_var(name, value) };
    }

    /// SAFETY: see [`set_var`].
    pub(crate) fn remove_var(name: &str) {
        unsafe { std::env::remove_var(name) };
    }
}

#[cfg(test)]
mod tests {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    use super::api::health;
    use axum::{Router, routing::get};

    #[tokio::test]
    async fn health_endpoint_returns_json_ok() {
        let response = Router::new()
            .route("/healthz", get(health))
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], br#"{"status":"ok"}"#);
    }
}
