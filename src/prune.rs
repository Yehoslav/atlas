//! Pruning superseded rendition generations and unconfigured formats.
//!
//! Atlas keeps every superseded generation, so an old `?g=N` URL keeps its
//! bytes, and every format later removed from `rendition_formats`, so an
//! explicit `?format=` URL keeps working. Only the consumer knows whether it
//! still holds those URLs, so nothing here runs on its own: the caller names
//! what to prune, sees it in a dry run, and applies it as a job.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    sync::atomic::Ordering,
};

use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use tokio::fs;

use crate::{
    AppState, api,
    error::{ApiError, ErrorResponse},
    ident::AssetId,
    model::{AssetState, Kind, RenditionFormat},
    store::{JobKind, JobState, NewPruneJob, PruneInventory, PruneKey, PruneRow},
};

/// How many explicit images a dry run may report on in one request.
const MAX_DRY_RUN_IDS: usize = 100;
/// How many explicit images one apply job may cover.
const MAX_APPLY_IDS: usize = 1000;
/// How many images one page of a walk covers, at most and by default.
const MAX_LIMIT: i64 = 100;
/// How many generations one request may name.
const MAX_GENERATIONS: usize = 1000;

/// The body of `POST /api/v1/images/prune-renditions`.
#[derive(Default, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PruneRequest {
    /// Explicit images: at most 100 in a dry run, 1000 when applying.
    ids: Option<Vec<String>>,
    /// The `next` token of the previous page; absent to start a walk.
    after: Option<String>,
    /// Images per page of a walk, 1 to 100; 100 when absent.
    limit: Option<i64>,
    /// Superseded generations to remove whole.
    #[serde(default)]
    generations: Vec<u32>,
    /// Remove stored formats absent from the current `rendition_formats`,
    /// in the current generation and every retained one.
    #[serde(default)]
    prune_unconfigured_formats: bool,
    /// Report without changing anything. `true` unless sent as `false`.
    dry_run: Option<bool>,
}

/// What every selected asset is pruned of.
struct Target {
    kind: Kind,
    generations: Vec<u32>,
    /// Configured formats captured for this request or job; `None` means
    /// `prune_unconfigured_formats` was not requested.
    rendition_formats: Vec<RenditionFormat>,
    prune_unconfigured_formats: bool,
}

enum Selection {
    Ids(Vec<AssetId>),
    Walk { after: Option<AssetId>, limit: i64 },
}

/// The answer to a dry run.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct PruneDryRunResponse {
    /// Always `true`: nothing was changed.
    dry_run: bool,
    /// Files applying this page would delete.
    files: u64,
    /// Bytes applying this page would free.
    bytes: u64,
    results: Vec<PruneResult>,
    /// Where the next page of a walk starts; `null` once it is done, and
    /// for explicit ids.
    next: Option<String>,
    /// Live images after this page, not yet visited by this walk.
    remaining: i64,
}

/// The answer to starting an apply job.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct PruneStartResponse {
    job_id: String,
    /// Where the next page of a walk starts; `null` once it is done, and
    /// for explicit ids.
    next: Option<String>,
}

/// One image's result, in a dry run and in a job alike.
#[derive(Clone, Debug, Deserialize, Serialize, utoipa::ToSchema)]
pub(crate) struct PruneResult {
    id: String,
    /// `would_prune` (dry run), `pruned`, `unchanged`, `skipped`, `failed`,
    /// or `pending` while a job has not reached the image.
    outcome: String,
    /// Superseded generations removed whole.
    generations: Vec<u32>,
    /// Unconfigured formats removed from a generation that is kept.
    formats: Vec<PrunedFormat>,
    /// Unconfigured renditions kept because they are the only ones stored at
    /// their width, so removing them would change what the width serves.
    kept: Vec<KeptRendition>,
    /// Requested generations that had nothing to remove.
    skipped_generations: Vec<SkippedGeneration>,
    /// Files deleted, or that applying would delete.
    files: u64,
    /// Bytes freed, or that applying would free.
    bytes: u64,
    /// Why the image was skipped or failed.
    error: Option<PruneError>,
}

#[derive(
    Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize, utoipa::ToSchema,
)]
struct PrunedFormat {
    generation: u32,
    format: String,
}

#[derive(
    Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize, utoipa::ToSchema,
)]
struct KeptRendition {
    generation: u32,
    max_width: u32,
    format: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, utoipa::ToSchema)]
struct SkippedGeneration {
    generation: u32,
    /// `already_pruned`, or `not_found` for a generation the image never had.
    reason: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, utoipa::ToSchema)]
struct PruneError {
    code: String,
    message: String,
}

impl PruneResult {
    fn new(id: &AssetId, outcome: &str) -> Self {
        Self {
            id: id.to_string(),
            outcome: outcome.to_owned(),
            generations: Vec::new(),
            formats: Vec::new(),
            kept: Vec::new(),
            skipped_generations: Vec::new(),
            files: 0,
            bytes: 0,
            error: None,
        }
    }

    fn with_error(id: &AssetId, outcome: &str, error: &ApiError) -> Self {
        Self {
            error: Some(PruneError {
                code: error.code().to_owned(),
                message: error.detail().to_owned(),
            }),
            ..Self::new(id, outcome)
        }
    }
}

/// A job's lifecycle, progress, and per-image results.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct PruneJobResponse {
    job_id: String,
    kind: &'static str,
    /// `queued`, `running`, `completed`, `failed` or `cancelled`.
    state: String,
    created_at: i64,
    updated_at: i64,
    /// A job-level failure, set only in the `failed` state.
    error: Option<api::JobErrorResponse>,
    generations: Vec<u32>,
    prune_unconfigured_formats: bool,
    progress: PruneJobProgress,
    results: Vec<PruneResult>,
}

#[derive(Serialize, utoipa::ToSchema)]
struct PruneJobProgress {
    /// Images the job selected, frozen at creation.
    total: usize,
    /// Images no longer `pending`.
    processed: usize,
    pruned: usize,
    unchanged: usize,
    skipped: usize,
    failed: usize,
    files: u64,
    bytes: u64,
}

/// What pruning one image removes, decided from one snapshot.
#[derive(Debug, Default)]
struct Plan {
    generations: Vec<u32>,
    formats: Vec<PrunedFormat>,
    kept: Vec<KeptRendition>,
    skipped_generations: Vec<SkippedGeneration>,
    rows: Vec<PruneKey>,
    files: Vec<String>,
    bytes: u64,
}

impl Plan {
    fn into_result(self, id: &AssetId, outcome: &str) -> PruneResult {
        PruneResult {
            generations: self.generations,
            formats: self.formats,
            kept: self.kept,
            skipped_generations: self.skipped_generations,
            files: self.files.len() as u64,
            bytes: self.bytes,
            ..PruneResult::new(id, outcome)
        }
    }
}

/// Report what pruning would remove, or start a job that removes it.
///
/// A dry run is the default and answers synchronously with each image's
/// result. Deleting needs `"dry_run": false` and runs as a detached job: the
/// answer is `202` with a `job_id` to poll. Pruning only frees space, so the
/// free-space floor does not apply.
#[utoipa::path(
    post,
    path = "/api/v1/images/prune-renditions",
    request_body = PruneRequest,
    responses((status = 200, description = "The dry run: what applying would remove.", body = PruneDryRunResponse),
        (status = 202, description = "An apply job was started.", body = PruneStartResponse,
            headers(("Location" = String, description = "Status route for the job."), ("Retry-After" = String, description = "Suggested poll delay in seconds."), ("Cache-Control" = String, description = "Always no-store."))),
        (status = 400, description = "Invalid selection or target.", body = ErrorResponse),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse),
        (status = 503, description = "Too many apply jobs are waiting.", body = ErrorResponse,
            headers(("Retry-After" = String, description = "Suggested retry delay in seconds."))))
)]
pub(crate) async fn prune_renditions(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    prune_kind(state, headers, body, Kind::Image).await
}

/// Report or start removing renditions of selected animations.
///
/// Poster rows are never selected by unconfigured-format pruning: a poster is
/// JPEG or PNG whatever `rendition_formats` says. Whole generations still
/// remove their poster rows along with the rest of that generation.
#[utoipa::path(
    post,
    path = "/api/v1/animations/prune-renditions",
    request_body = PruneRequest,
    responses((status = 200, description = "The dry run: what applying would remove.", body = PruneDryRunResponse),
        (status = 202, description = "An apply job was started.", body = PruneStartResponse,
            headers(("Location" = String, description = "Status route for the job."), ("Retry-After" = String, description = "Suggested poll delay in seconds."), ("Cache-Control" = String, description = "Always no-store."))),
        (status = 400, description = "Invalid selection or target.", body = ErrorResponse),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse),
        (status = 503, description = "Too many apply jobs are waiting.", body = ErrorResponse,
            headers(("Retry-After" = String, description = "Suggested retry delay in seconds."))))
)]
pub(crate) async fn prune_animation_renditions(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    prune_kind(state, headers, body, Kind::Animation).await
}

async fn prune_kind(
    state: AppState,
    headers: HeaderMap,
    body: Bytes,
    kind: Kind,
) -> Result<Response, ApiError> {
    api::authorize(&state, &headers).await?;
    let request: PruneRequest = api::optional_json(&body)?;
    let dry_run = request.dry_run.unwrap_or(true);
    // Snapshot the configured formats once for this request. A dry run keeps
    // them for every asset in the page; an apply job persists them with the
    // selected items so a later settings change cannot alter its target.
    let config = state.config();
    let (selection, target) = validate(request, dry_run, config.rendition_formats.clone(), kind)?;
    let (ids, next, remaining) = select(&state, selection, kind).await?;

    if dry_run {
        let mut results = Vec::with_capacity(ids.len());
        for id in &ids {
            results.push(match inspect(&state, id, &target).await {
                Ok((_, plan)) if plan.rows.is_empty() => plan.into_result(id, "unchanged"),
                Ok((_, plan)) => plan.into_result(id, "would_prune"),
                Err(result) => result,
            });
        }
        return Ok(Json(PruneDryRunResponse {
            dry_run: true,
            files: results.iter().map(|result| result.files).sum(),
            bytes: results.iter().map(|result| result.bytes).sum(),
            results,
            next,
            remaining,
        })
        .into_response());
    }

    if state
        .store
        .active_prune_job_count()
        .await
        .map_err(ApiError::internal)?
        >= state.max_pending_render_jobs
    {
        return Err(api::job_queue_full());
    }
    let job_id = AssetId::generate(state.config().id_length)
        .map_err(ApiError::internal)?
        .to_string();
    let now = crate::unix_now().map_err(ApiError::internal)?;
    let generations = serde_json::to_string(&target.generations).map_err(ApiError::internal)?;
    let rendition_formats =
        serialize_rendition_formats(&target.rendition_formats).map_err(ApiError::internal)?;
    state
        .store
        .create_prune_job(&NewPruneJob {
            id: &job_id,
            created_at: now,
            kind,
            generations: &generations,
            rendition_formats: &rendition_formats,
            prune_unconfigured_formats: target.prune_unconfigured_formats,
            items: &ids,
        })
        .await
        .map_err(ApiError::internal)?;
    delete_old_prune_jobs(&state, now).await;
    tracing::info!(job = %job_id, items = ids.len(), "started a rendition prune job");
    tokio::spawn(run_prune_job(state.clone(), job_id.clone()));
    Ok(api::job_accepted(
        format!("/api/v1/{}/prune-renditions/{job_id}", kind.slug()),
        PruneStartResponse { job_id, next },
    ))
}

/// Check a request before anything is read or stored.
fn validate(
    request: PruneRequest,
    dry_run: bool,
    rendition_formats: Vec<RenditionFormat>,
    kind: Kind,
) -> Result<(Selection, Target), ApiError> {
    if request.generations.is_empty() && !request.prune_unconfigured_formats {
        return Err(ApiError::bad_request(
            "invalid_target",
            "Name the generations to prune, set prune_unconfigured_formats, or both.",
        ));
    }
    if request.generations.len() > MAX_GENERATIONS {
        return Err(ApiError::bad_request(
            "invalid_generation",
            format!("generations may contain at most {MAX_GENERATIONS} items."),
        ));
    }
    let mut generations = request.generations;
    if generations.contains(&0) {
        return Err(ApiError::bad_request(
            "invalid_generation",
            "generations must contain positive integers.",
        ));
    }
    generations.sort_unstable();
    if generations.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(ApiError::bad_request(
            "invalid_generation",
            "generations must not contain duplicates.",
        ));
    }
    let target = Target {
        kind,
        generations,
        rendition_formats,
        prune_unconfigured_formats: request.prune_unconfigured_formats,
    };

    let selection = if let Some(ids) = request.ids {
        if request.after.is_some() || request.limit.is_some() {
            return Err(ApiError::bad_request(
                "conflicting_prune_modes",
                "ids cannot be combined with after or limit.",
            ));
        }
        let max = if dry_run {
            MAX_DRY_RUN_IDS
        } else {
            MAX_APPLY_IDS
        };
        if ids.len() > max {
            return Err(ApiError::bad_request(
                "too_many_ids",
                format!("ids may contain at most {max} items."),
            ));
        }
        let mut seen = HashSet::with_capacity(ids.len());
        let ids = ids
            .iter()
            .map(|id| {
                let id = AssetId::parse(id).map_err(|_| {
                    ApiError::bad_request("invalid_asset_id", "ids must contain valid asset IDs.")
                })?;
                if !seen.insert(id.to_string()) {
                    return Err(ApiError::bad_request(
                        "duplicate_id",
                        "ids must not contain duplicates.",
                    ));
                }
                Ok(id)
            })
            .collect::<Result<Vec<_>, _>>()?;
        Selection::Ids(ids)
    } else {
        let limit = request.limit.unwrap_or(MAX_LIMIT);
        if !(1..=MAX_LIMIT).contains(&limit) {
            return Err(ApiError::bad_request(
                "invalid_limit",
                format!("limit must be between 1 and {MAX_LIMIT}."),
            ));
        }
        let after = request
            .after
            .as_deref()
            .map(api::decode_re_render_cursor)
            .transpose()?;
        Selection::Walk { after, limit }
    };
    Ok((selection, target))
}

/// The assets a request covers, and where a walk continues.
async fn select(
    state: &AppState,
    selection: Selection,
    kind: Kind,
) -> Result<(Vec<AssetId>, Option<String>, i64), ApiError> {
    match selection {
        Selection::Ids(ids) => Ok((ids, None, 0)),
        Selection::Walk { after, limit } => {
            let (ids, remaining) = state
                .store
                .live_assets_after(kind, after.as_ref(), limit)
                .await
                .map_err(ApiError::internal)?;
            let next = if remaining > 0 {
                ids.last()
                    .map(|id| api::encode_re_render_cursor(id.as_str()))
            } else {
                None
            };
            Ok((ids, next, remaining))
        }
    }
}

/// Read one image and plan its prune, or say why it is not pruned.
async fn inspect(
    state: &AppState,
    id: &AssetId,
    target: &Target,
) -> Result<(u32, Plan), PruneResult> {
    let inventory = match state.store.prune_inventory(id).await {
        Ok(Some(inventory)) if inventory.kind == Some(target.kind) => inventory,
        Ok(_) => {
            return Err(PruneResult::with_error(
                id,
                "failed",
                &ApiError::not_found(),
            ));
        }
        Err(error) => {
            return Err(PruneResult::with_error(
                id,
                "failed",
                &ApiError::internal(error),
            ));
        }
    };
    if inventory.state != AssetState::Active {
        return Err(PruneResult::with_error(
            id,
            "skipped",
            &ApiError::conflict(
                "asset_retired",
                "The asset is in the trash or purged; it is not pruned.",
            ),
        ));
    }
    let plan = plan(
        &inventory,
        &target.generations,
        target.prune_unconfigured_formats,
        &target.rendition_formats,
    )
    .map_err(|error| PruneResult::with_error(id, "failed", &error))?;
    Ok((inventory.generation, plan))
}

/// Decide what one image loses. Pure, so a dry run and an apply that read
/// the same snapshot plan exactly the same rows and files.
///
/// `generations` must be sorted and unique. A format is pruned at a width
/// only while a configured format stays stored at that width: otherwise the
/// width's URL would fall back to another width and serve other bytes, which
/// a generation URL promises never to do.
fn plan(
    inventory: &PruneInventory,
    generations: &[u32],
    prune_unconfigured_formats: bool,
    configured: &[RenditionFormat],
) -> Result<Plan, ApiError> {
    let current = inventory.generation;
    if generations.contains(&current) {
        return Err(ApiError::conflict(
            "current_generation",
            format!(
                "Generation {current} is the asset's current generation; only superseded generations can be pruned."
            ),
        ));
    }

    let mut retained: BTreeMap<u32, Vec<&PruneRow>> = BTreeMap::new();
    retained.insert(current, inventory.current.iter().collect());
    for row in &inventory.superseded {
        retained.entry(row.generation).or_default().push(row);
    }

    let mut plan = Plan::default();
    let mut removed: Vec<&PruneRow> = Vec::new();
    for &generation in generations {
        match retained.remove(&generation) {
            Some(rows) => {
                plan.generations.push(generation);
                removed.extend(rows);
            }
            None => plan.skipped_generations.push(SkippedGeneration {
                generation,
                reason: if inventory.pruned_generations.contains(&generation) {
                    "already_pruned"
                } else {
                    "not_found"
                }
                .to_owned(),
            }),
        }
    }

    if prune_unconfigured_formats {
        // A format this build cannot read is neither configured nor
        // something it can judge, so it is left alone. An animation's poster
        // rows are always JPEG or PNG, whatever `rendition_formats` says, so
        // they never take part in unconfigured-format pruning.
        let is_configured = |format: &str| {
            RenditionFormat::from_database(format).map(|format| configured.contains(&format))
        };
        let is_poster = |format: &str| {
            inventory.kind == Some(Kind::Animation)
                && RenditionFormat::from_database(format)
                    .is_some_and(|format| !format.is_animated())
        };
        for (&generation, rows) in &retained {
            let covered: HashSet<u32> = rows
                .iter()
                .filter(|row| !is_poster(&row.format))
                .filter(|row| is_configured(&row.format) == Some(true))
                .map(|row| row.max_width)
                .collect();
            let mut formats = BTreeSet::new();
            for &row in rows {
                if is_poster(&row.format) || is_configured(&row.format) != Some(false) {
                    continue;
                }
                if covered.contains(&row.max_width) {
                    formats.insert(row.format.clone());
                    removed.push(row);
                } else {
                    plan.kept.push(KeptRendition {
                        generation,
                        max_width: row.max_width,
                        format: row.format.clone(),
                    });
                }
            }
            plan.formats.extend(
                formats
                    .into_iter()
                    .map(|format| PrunedFormat { generation, format }),
            );
        }
        plan.kept.sort();
    }

    // Profiles that share an actual width share its files, so a file is
    // freed only once no remaining row names it.
    let removed_keys: HashSet<(u32, u32, &str)> = removed
        .iter()
        .map(|row| (row.generation, row.max_width, row.format.as_str()))
        .collect();
    let remaining: HashSet<&str> = inventory
        .current
        .iter()
        .chain(&inventory.superseded)
        .filter(|row| !removed_keys.contains(&(row.generation, row.max_width, row.format.as_str())))
        .filter_map(|row| row.file_name.as_deref())
        .collect();
    let mut freed: BTreeMap<&str, u64> = BTreeMap::new();
    for row in removed {
        let file_name = row.file_name.as_deref().ok_or_else(|| {
            ApiError::internal(format!(
                "rendition row of generation {} has no file name",
                row.generation
            ))
        })?;
        plan.rows.push(PruneKey {
            generation: row.generation,
            max_width: row.max_width,
            width: row.width,
            format: row.format.clone(),
            file_name: file_name.to_owned(),
        });
        if !remaining.contains(file_name) {
            freed.insert(file_name, row.bytes);
        }
    }
    plan.files = freed.keys().map(|name| (*name).to_owned()).collect();
    plan.bytes = freed.values().sum();
    Ok(plan)
}

/// Prune one image: plan, commit, then unlink.
async fn apply(state: &AppState, id: &AssetId, target: &Target) -> PruneResult {
    // Re-encodes, repairs and deletes of this image take the same guard, so
    // the plan cannot go stale before the unlinks, and a re-encode can never
    // leave a row without its file or a file without its row.
    let _asset_guard = state.lock_asset_conversion(id).await;
    let (generation, plan) = match inspect(state, id, target).await {
        Ok(planned) => planned,
        Err(result) => return result,
    };
    if plan.rows.is_empty() {
        return plan.into_result(id, "unchanged");
    }
    // A backup snapshots the database and then copies the files. Holding its
    // lock keeps a prune from removing a file a snapshot still names.
    let _backup_guard = state.backup_lock.lock().await;
    let now = match crate::unix_now() {
        Ok(now) => now,
        Err(error) => return PruneResult::with_error(id, "failed", &ApiError::internal(error)),
    };
    let files = match state
        .store
        .prune_renditions(id, generation, &plan.rows, now)
        .await
    {
        Ok(Some(files)) => files,
        Ok(None) => {
            return PruneResult::with_error(
                id,
                "failed",
                &ApiError::conflict(
                    "asset_changed",
                    "The asset changed while it was being pruned; nothing was removed.",
                ),
            );
        }
        Err(error) => return PruneResult::with_error(id, "failed", &ApiError::internal(error)),
    };
    let directory = state.asset_dir(id);
    for name in files {
        if !is_rendition_file_name(&name) {
            tracing::error!(asset = %id, file = %name, "pruned rendition has an unsafe file name; leaving it");
            continue;
        }
        match fs::remove_file(directory.join(&name)).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            // The rows are gone and the tombstone names the file, so the
            // next startup removes it.
            Err(error) => {
                tracing::error!(asset = %id, file = %name, %error, "could not remove a pruned rendition file");
            }
        }
    }
    plan.into_result(id, "pruned")
}

/// Whether a stored name is a plain rendition file, `w640.webp` or
/// `w640-g2.webp`.
///
/// The names come from the database, which a restore can bring in from an
/// uploaded bundle. Only a name of this shape is ever unlinked, so a
/// tampered row can neither leave the asset's directory nor name its
/// original.
pub(crate) fn is_rendition_file_name(name: &str) -> bool {
    let digits = |value: &str| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit());
    let Some(rest) = name.strip_prefix('w') else {
        return false;
    };
    let Some((stem, extension)) = rest.split_once('.') else {
        return false;
    };
    let width_ok = match stem.split_once("-g") {
        Some((width, generation)) => digits(width) && digits(generation),
        None => digits(stem),
    };
    width_ok
        && !extension.is_empty()
        && extension
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
}

/// Process one job to completion, detached from every connection.
///
/// Images are pruned one at a time: each holds the backup lock across its
/// commit and unlinks, so running them side by side would only queue them
/// there. Each result is recorded as it finishes; a restart resumes the
/// pending images, and an image whose prune committed before the crash
/// reports `unchanged` on the second pass.
async fn run_prune_job(state: AppState, job_id: String) {
    // A restore replaces the rows this job was selected from; work started
    // before it must stop rather than write into the restored database.
    let epoch = state.restore_epoch.load(Ordering::Acquire);
    let replaced = |state: &AppState| state.restore_epoch.load(Ordering::Acquire) != epoch;
    let now = match crate::unix_now() {
        Ok(now) => now,
        Err(error) => {
            tracing::error!(job = %job_id, %error, "cannot timestamp the prune job claim");
            return;
        }
    };
    let gate = state.restore_gate.read().await;
    if replaced(&state) {
        return;
    }
    let claimed = state.store.mark_prune_job_running(&job_id, now).await;
    let job = match claimed {
        Ok(0) => {
            tracing::debug!(job = %job_id, "prune job is not runnable; not starting it");
            return;
        }
        Ok(_) => state.store.prune_job(&job_id).await,
        Err(error) => {
            tracing::error!(job = %job_id, %error, "could not claim the prune job");
            return;
        }
    };
    drop(gate);

    let (job, items) = match job {
        Ok(Some(job)) => job,
        Ok(None) => {
            tracing::warn!(job = %job_id, "prune job disappeared before it ran");
            return;
        }
        Err(error) => {
            fail_prune_job(
                &state,
                &job_id,
                &format!("could not read the job: {error}"),
                epoch,
            )
            .await;
            return;
        }
    };
    let generations = match serde_json::from_str::<Vec<u32>>(&job.generations) {
        Ok(generations) => generations,
        Err(error) => {
            fail_prune_job(
                &state,
                &job_id,
                &format!("job generations are unreadable: {error}"),
                epoch,
            )
            .await;
            return;
        }
    };
    let rendition_formats =
        match resolve_rendition_formats(&state, &job_id, job.rendition_formats.as_deref()).await {
            Ok(formats) => formats,
            Err(error) => {
                fail_prune_job(&state, &job_id, &error, epoch).await;
                return;
            }
        };
    let target = Target {
        kind: job.kind,
        generations,
        rendition_formats,
        prune_unconfigured_formats: job.prune_unconfigured_formats,
    };
    let pending = match items
        .into_iter()
        .filter(|item| item.outcome == "pending")
        .map(|item| {
            AssetId::parse(&item.id)
                .map(|id| (item.position, id))
                .map_err(|error| format!("job item has invalid asset id {:?}: {error}", item.id))
        })
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(pending) => pending,
        Err(error) => {
            fail_prune_job(&state, &job_id, &error, epoch).await;
            return;
        }
    };

    tracing::info!(job = %job_id, pending = pending.len(), "prune job running");
    for (position, id) in pending {
        let recorded: Result<bool, String> = {
            let _gate = state.restore_gate.read().await;
            if replaced(&state) {
                tracing::info!(job = %job_id, "stopping a prune job replaced by a restore");
                return;
            }
            match state.store.prune_job_active(&job_id).await {
                Ok(true) => {}
                Ok(false) => {
                    tracing::info!(job = %job_id, "stopping a cancelled prune job");
                    return;
                }
                Err(error) => {
                    fail_prune_job(
                        &state,
                        &job_id,
                        &format!("could not check job state: {error}"),
                        epoch,
                    )
                    .await;
                    return;
                }
            }
            let result = apply(&state, &id, &target).await;
            match result.outcome.as_str() {
                "failed" => {
                    tracing::error!(job = %job_id, asset = %id, error = ?result.error, "job item failed")
                }
                outcome => {
                    tracing::info!(job = %job_id, asset = %id, outcome, files = result.files, bytes = result.bytes, "job item done")
                }
            }
            match (serde_json::to_string(&result), crate::unix_now()) {
                (Ok(json), Ok(now)) => state
                    .store
                    .update_prune_job_item(&job_id, position, now, &result.outcome, &json)
                    .await
                    .map_err(|error| error.to_string()),
                (Err(error), _) => Err(error.to_string()),
                (_, Err(error)) => Err(error.to_string()),
            }
        };
        // A result that cannot be recorded stops the job: going on would
        // prune images whose results nobody can see. A cancellation does not
        // make this fail — the item was already in flight and must keep its
        // record — so `false` means the item was no longer pending.
        match recorded {
            Ok(true) => {}
            Ok(false) => {
                tracing::info!(job = %job_id, "stopping prune job: item is no longer pending");
                return;
            }
            Err(error) => {
                fail_prune_job(
                    &state,
                    &job_id,
                    &format!("could not record an item result: {error}"),
                    epoch,
                )
                .await;
                return;
            }
        }
    }

    let now = match crate::unix_now() {
        Ok(now) => now,
        Err(error) => {
            tracing::error!(job = %job_id, %error, "cannot timestamp the prune job finish");
            return;
        }
    };
    let _gate = state.restore_gate.read().await;
    if replaced(&state) {
        return;
    }
    match state
        .store
        .finish_prune_job(&job_id, now, JobState::Completed, None, None)
        .await
    {
        Ok(true) => tracing::info!(job = %job_id, "prune job completed"),
        Ok(false) => tracing::info!(job = %job_id, "prune job became terminal before finishing"),
        Err(error) => tracing::error!(job = %job_id, %error, "could not finish the prune job"),
    }
}

/// Resolve the configured formats a prune job must use.
///
/// Jobs created before the column existed have no snapshot. Capture one and
/// persist it before processing any item, so an interrupted resume cannot
/// switch formats after a later settings change. If the conditional update
/// loses to another runner, re-read and use the persisted value.
async fn resolve_rendition_formats(
    state: &AppState,
    job_id: &str,
    stored: Option<&str>,
) -> Result<Vec<RenditionFormat>, String> {
    if let Some(value) = stored {
        return parse_rendition_formats(value);
    }
    let formats = state.config().rendition_formats.clone();
    let value = serialize_rendition_formats(&formats).map_err(|error| {
        format!("could not serialize the prune job's rendition formats: {error}")
    })?;
    let wrote = state
        .store
        .set_prune_job_rendition_formats(job_id, &value)
        .await
        .map_err(|error| format!("could not persist the prune job's rendition formats: {error}"))?;
    if wrote {
        return Ok(formats);
    }
    let (job, _) = state
        .store
        .prune_job(job_id)
        .await
        .map_err(|error| format!("could not re-read the prune job's rendition formats: {error}"))?
        .ok_or_else(|| format!("prune job {job_id} disappeared while resolving its formats"))?;
    match job.rendition_formats.as_deref() {
        Some(value) => parse_rendition_formats(value),
        None => Err(
            "prune job's rendition formats remained unset after a conditional update".to_owned(),
        ),
    }
}

/// Serialize the configured format keys snapshotted with a prune job.
fn serialize_rendition_formats(formats: &[RenditionFormat]) -> Result<String, serde_json::Error> {
    serde_json::to_string(
        &formats
            .iter()
            .map(|format| format.key())
            .collect::<Vec<_>>(),
    )
}

/// Parse the configured format keys snapshotted with a prune job.
fn parse_rendition_formats(value: &str) -> Result<Vec<RenditionFormat>, String> {
    let keys = serde_json::from_str::<Vec<String>>(value)
        .map_err(|error| format!("job rendition formats are unreadable: {error}"))?;
    keys.iter()
        .map(|key| {
            RenditionFormat::from_database(key)
                .ok_or_else(|| format!("job has an unknown rendition format {key:?}"))
        })
        .collect()
}

/// Record a job-level failure. Best effort: if even this cannot be written,
/// the job stays `running` and a restart re-claims it.
async fn fail_prune_job(state: &AppState, job_id: &str, message: &str, epoch: u64) {
    let _gate = state.restore_gate.read().await;
    if state.restore_epoch.load(Ordering::Acquire) != epoch {
        return;
    }
    tracing::error!(job = %job_id, error = %message, "prune job failed");
    let now = match crate::unix_now() {
        Ok(now) => now,
        Err(error) => {
            tracing::error!(job = %job_id, %error, "cannot timestamp the prune job failure");
            return;
        }
    };
    if let Err(error) = state
        .store
        .finish_prune_job(
            job_id,
            now,
            JobState::Failed,
            Some("internal_error"),
            Some(message),
        )
        .await
    {
        tracing::error!(job = %job_id, %error, "could not record the prune job failure");
    }
}

/// Keep finished jobs for the trash-retention window, like re-render jobs.
async fn delete_old_prune_jobs(state: &AppState, now: i64) {
    let retention = i64::from(state.config().trash_retention_days) * 86_400;
    match state.store.delete_old_prune_jobs(now - retention).await {
        Ok(0) => {}
        Ok(deleted) => tracing::info!(deleted, "deleted old prune jobs"),
        Err(error) => tracing::error!(%error, "deleting old prune jobs failed"),
    }
}

/// Claim the prune jobs the previous process left queued or running. Called
/// at startup and after a restore, like the re-render resume.
pub(crate) async fn resume_prune_jobs(state: AppState) {
    if let Ok(now) = crate::unix_now() {
        delete_old_prune_jobs(&state, now).await;
    }
    match state.store.resumable_prune_jobs().await {
        Ok(ids) => {
            for id in ids {
                tracing::info!(job = %id, "resuming prune job");
                tokio::spawn(run_prune_job(state.clone(), id));
            }
        }
        Err(error) => tracing::error!(%error, "could not list prune jobs to resume"),
    }
}

/// Progress and per-image results for one prune job, by id.
#[utoipa::path(
    get,
    path = "/api/v1/images/prune-renditions/{job_id}",
    params(("job_id" = String, Path)),
    responses((status = 200, description = "The job and its results.", body = PruneJobResponse,
            headers(("Cache-Control" = String, description = "Always no-store."))),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse),
        (status = 404, description = "No such job.", body = ErrorResponse))
)]
pub(crate) async fn get_prune_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
) -> Result<Response, ApiError> {
    get_prune_job_kind(state, headers, job_id, Kind::Image).await
}

/// Progress and per-asset results for one animation prune job, by id.
#[utoipa::path(
    get,
    path = "/api/v1/animations/prune-renditions/{job_id}",
    params(("job_id" = String, Path)),
    responses((status = 200, description = "The job and its results.", body = PruneJobResponse,
            headers(("Cache-Control" = String, description = "Always no-store."))),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse),
        (status = 404, description = "No such job.", body = ErrorResponse))
)]
pub(crate) async fn get_animation_prune_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
) -> Result<Response, ApiError> {
    get_prune_job_kind(state, headers, job_id, Kind::Animation).await
}

async fn get_prune_job_kind(
    state: AppState,
    headers: HeaderMap,
    job_id: String,
    kind: Kind,
) -> Result<Response, ApiError> {
    api::authorize(&state, &headers).await?;
    let not_found = || {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "job_not_found",
            "The prune job was not found.",
        )
    };
    let id = AssetId::parse(&job_id).map_err(|_| not_found())?;
    let (job, items) = state
        .store
        .prune_job(id.as_str())
        .await
        .map_err(ApiError::internal)?
        .filter(|(job, _)| job.kind == kind)
        .ok_or_else(not_found)?;
    let generations =
        serde_json::from_str::<Vec<u32>>(&job.generations).map_err(ApiError::internal)?;
    let results = items
        .into_iter()
        .map(|item| match item.result {
            Some(result) => {
                serde_json::from_str::<PruneResult>(&result).map_err(ApiError::internal)
            }
            None => AssetId::parse(&item.id)
                .map(|asset| PruneResult::new(&asset, &item.outcome))
                .map_err(ApiError::internal),
        })
        .collect::<Result<Vec<_>, _>>()?;

    let count = |outcome: &str| {
        results
            .iter()
            .filter(|result| result.outcome == outcome)
            .count()
    };
    let progress = PruneJobProgress {
        total: results.len(),
        processed: results.len() - count("pending"),
        pruned: count("pruned"),
        unchanged: count("unchanged"),
        skipped: count("skipped"),
        failed: count("failed"),
        files: results.iter().map(|result| result.files).sum(),
        bytes: results.iter().map(|result| result.bytes).sum(),
    };
    Ok(api::no_store(Json(PruneJobResponse {
        job_id: job.id,
        kind: JobKind::Prune.key(),
        state: job.state.key().to_owned(),
        created_at: job.created_at,
        updated_at: job.updated_at,
        error: api::job_error_from_parts(job.error_code, job.error),
        generations,
        prune_unconfigured_formats: job.prune_unconfigured_formats,
        progress,
        results,
    })))
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, path::PathBuf, process::Command, time::Duration};

    use axum::{
        Router,
        body::{Body, to_bytes},
        http::{HeaderMap, Request, StatusCode},
    };
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use super::{is_rendition_file_name, plan};
    use crate::{
        AppState, Config, app,
        ident::AssetId,
        model::{AssetState, Kind, RenditionFormat},
        store::{NewPruneJob, PruneInventory, PruneKey, PruneRow},
    };

    const PRUNE: &str = "/api/v1/images/prune-renditions";
    const ANIMATION_PRUNE: &str = "/api/v1/animations/prune-renditions";

    fn test_config(data_dir: PathBuf) -> Config {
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
            variant_widths: vec![320],
            rendition_formats: vec![RenditionFormat::Png, RenditionFormat::Webp],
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

    fn with_formats(data_dir: &std::path::Path, formats: &[RenditionFormat]) -> Config {
        let mut config = test_config(data_dir.to_owned());
        config.rendition_formats = formats.to_vec();
        config
    }

    fn request(method: &str, uri: &str, body: Option<&Value>) -> Request<Body> {
        let builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", "Bearer prototype-test-token");
        match body {
            Some(body) => builder
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(body).unwrap()))
                .unwrap(),
            None => builder.body(Body::empty()).unwrap(),
        }
    }

    async fn send(router: &Router, request: Request<Body>) -> (StatusCode, Value) {
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let value = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).unwrap()
        };
        (status, value)
    }

    async fn prune(router: &Router, body: Value) -> (StatusCode, Value) {
        prune_at(router, PRUNE, body).await
    }

    async fn prune_at(router: &Router, uri: &str, body: Value) -> (StatusCode, Value) {
        send(router, request("POST", uri, Some(&body))).await
    }

    async fn fetch(router: &Router, uri: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
        let response = router
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        (status, headers, body.to_vec())
    }

    fn png(directory: &std::path::Path, size: &str) -> Vec<u8> {
        let path = directory.join(format!("{size}.png"));
        let output = Command::new("magick")
            .args(["-size", size, "xc:red"])
            .arg(format!("PNG:{}", path.display()))
            .output()
            .unwrap();
        assert!(output.status.success(), "could not generate a {size} PNG");
        std::fs::read(path).unwrap()
    }

    fn gif(directory: &std::path::Path) -> Option<Vec<u8>> {
        let path = directory.join("animation.gif");
        let output = match Command::new("magick")
            .args(["-size", "320x200", "-delay", "10", "xc:red", "xc:blue"])
            .args(["-loop", "0"])
            .arg(format!("GIF:{}", path.display()))
            .output()
        {
            Ok(output) => output,
            Err(error) => {
                eprintln!("skipping animation prune fixture: could not run magick: {error}");
                return None;
            }
        };
        if !output.status.success() {
            eprintln!(
                "skipping animation prune fixture: magick exited {}\nstderr: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            return None;
        }
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                eprintln!(
                    "skipping animation prune fixture: magick reported success but {path} was not written: {error}",
                    path = path.display()
                );
                return None;
            }
        };
        if crate::media::detect_multiframe(crate::model::SourceFormat::Gif, &bytes).is_none() {
            eprintln!("skipping animation prune fixture: ImageMagick produced a single-frame file");
            return None;
        }
        Some(bytes)
    }

    async fn upload_gif(router: &Router, bytes: Vec<u8>) -> String {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/animations")
                    .header("authorization", "Bearer prototype-test-token")
                    .header("content-type", "image/gif")
                    .body(Body::from(bytes))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        value["id"].as_str().unwrap().to_owned()
    }

    async fn upload(router: &Router, content_type: &str, bytes: Vec<u8>) -> String {
        let collection = if content_type.starts_with("image/") {
            "images"
        } else {
            "documents"
        };
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/v1/{collection}"))
                    .header("authorization", "Bearer prototype-test-token")
                    .header("content-type", content_type)
                    .body(Body::from(bytes))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        value["id"].as_str().unwrap().to_owned()
    }

    async fn re_encode(router: &Router, id: &str) {
        let (status, body) = send(
            router,
            request(
                "POST",
                &format!("/api/v1/images/{id}/renditions"),
                Some(&json!({"re_encode": true})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    async fn wait_for_job(router: &Router, job_id: &str) -> Value {
        wait_for_job_at(router, PRUNE, job_id).await
    }

    async fn wait_for_job_at(router: &Router, uri: &str, job_id: &str) -> Value {
        for _ in 0..600 {
            let (status, job) =
                send(router, request("GET", &format!("{uri}/{job_id}"), None)).await;
            assert_eq!(status, StatusCode::OK, "{job}");
            if matches!(job["state"].as_str(), Some("completed" | "failed")) {
                return job;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("prune job {job_id} did not finish in 30s");
    }

    /// Apply a target and wait for its job.
    async fn apply(router: &Router, body: Value) -> Value {
        apply_at(router, PRUNE, body).await
    }

    async fn apply_at(router: &Router, uri: &str, mut body: Value) -> Value {
        body["dry_run"] = json!(false);
        let (status, started) = prune_at(router, uri, body).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{started}");
        let job = wait_for_job_at(router, uri, started["job_id"].as_str().unwrap()).await;
        assert_eq!(job["state"], "completed", "{job}");
        job
    }

    fn files_in(directory: &std::path::Path) -> BTreeSet<String> {
        std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    fn row(generation: u32, max_width: u32, format: &str, file_name: &str) -> PruneRow {
        PruneRow {
            generation,
            max_width,
            width: max_width,
            format: format.to_owned(),
            bytes: 100,
            file_name: Some(file_name.to_owned()),
        }
    }

    fn inventory(generation: u32, rows: Vec<PruneRow>) -> PruneInventory {
        let (current, superseded): (Vec<_>, Vec<_>) = rows
            .into_iter()
            .partition(|row| row.generation == generation);
        PruneInventory {
            kind: Some(Kind::Image),
            state: AssetState::Active,
            generation,
            current,
            superseded,
            pruned_generations: Vec::new(),
        }
    }

    #[test]
    fn only_plain_rendition_names_can_be_unlinked() {
        for name in ["w640.webp", "w640-g2.webp", "w1.jpg", "w320-g12.jxl"] {
            assert!(is_rendition_file_name(name), "{name}");
        }
        for name in [
            "original.png",
            "../w640.webp",
            "w640.webp/..",
            "sub/w640.webp",
            "w640",
            "w.webp",
            "w640-g.webp",
            "w640-gx.webp",
            "wabc.webp",
            "w640.",
            "w640.WEBP",
            "w640.we/bp",
            "",
        ] {
            assert!(!is_rendition_file_name(name), "{name}");
        }
    }

    #[test]
    fn the_current_generation_cannot_be_pruned() {
        let inventory = inventory(2, vec![row(2, 320, "webp", "w320-g2.webp")]);
        let error = plan(&inventory, &[1, 2], false, &[RenditionFormat::Webp]).unwrap_err();
        assert_eq!(error.code(), "current_generation");
    }

    #[test]
    fn a_generation_without_rows_is_skipped_with_its_reason() {
        let mut inventory = inventory(
            3,
            vec![
                row(3, 320, "webp", "w320-g3.webp"),
                row(2, 320, "webp", "w320-g2.webp"),
            ],
        );
        inventory.pruned_generations.push(1);
        let plan = plan(&inventory, &[1, 2, 9], false, &[RenditionFormat::Webp]).unwrap();
        assert_eq!(plan.generations, vec![2]);
        assert_eq!(
            plan.skipped_generations
                .iter()
                .map(|skipped| (skipped.generation, skipped.reason.as_str()))
                .collect::<Vec<_>>(),
            vec![(1, "already_pruned"), (9, "not_found")]
        );
        assert_eq!(plan.files, vec!["w320-g2.webp".to_owned()]);
        assert_eq!(plan.bytes, 100);
    }

    /// A width whose only renditions are unconfigured keeps them: pruning
    /// them would make its URL fall back to another width's bytes.
    #[test]
    fn unconfigured_formats_are_pruned_only_where_a_configured_one_stays() {
        let inventory = inventory(
            1,
            vec![
                row(1, 320, "png", "w320.png"),
                row(1, 320, "webp", "w320.webp"),
                row(1, 640, "png", "w640.png"),
            ],
        );
        let plan = plan(&inventory, &[], true, &[RenditionFormat::Webp]).unwrap();
        assert_eq!(
            plan.rows,
            vec![PruneKey {
                generation: 1,
                max_width: 320,
                width: 320,
                format: "png".to_owned(),
                file_name: "w320.png".to_owned(),
            }]
        );
        assert_eq!(plan.kept.len(), 1);
        assert_eq!(plan.kept[0].max_width, 640);
        assert_eq!(plan.formats.len(), 1);
    }

    /// An animation's JPEG/PNG poster rows are never selected by
    /// unconfigured-format pruning, and they do not count as configured
    /// coverage for the animated renditions at the same width.
    #[test]
    fn animation_posters_stay_out_of_unconfigured_format_pruning() {
        let mut animated = inventory(
            1,
            vec![
                row(1, 320, "webp", "w320.webp"),
                row(1, 320, "avif", "w320.avif"),
                row(1, 320, "png", "w320.png"),
            ],
        );
        animated.kind = Some(Kind::Animation);
        let first_plan = plan(&animated, &[], true, &[RenditionFormat::Webp]).unwrap();
        assert_eq!(
            first_plan.rows,
            vec![PruneKey {
                generation: 1,
                max_width: 320,
                width: 320,
                format: "avif".to_owned(),
                file_name: "w320.avif".to_owned(),
            }]
        );
        assert_eq!(
            first_plan.formats,
            vec![super::PrunedFormat {
                generation: 1,
                format: "avif".to_owned(),
            }]
        );
        assert!(first_plan.kept.is_empty());

        // Even with no configured animated format left at the width, the
        // poster does not make the width look covered.
        let mut only_unconfigured = inventory(
            1,
            vec![
                row(1, 320, "avif", "w320.avif"),
                row(1, 320, "png", "w320.png"),
            ],
        );
        only_unconfigured.kind = Some(Kind::Animation);
        let plan = plan(&only_unconfigured, &[], true, &[RenditionFormat::Webp]).unwrap();
        assert!(plan.rows.is_empty());
        assert_eq!(plan.kept.len(), 1);
        assert_eq!(plan.kept[0].format, "avif");
    }

    /// Profiles that share an actual width share a file: removing one row
    /// frees nothing while another still names the file, and a file freed
    /// by several rows is counted once.
    #[test]
    fn a_shared_file_is_freed_only_with_its_last_row() {
        let inventory = inventory(
            2,
            vec![
                row(2, 320, "webp", "w320-g2.webp"),
                row(1, 320, "png", "w300.png"),
                row(1, 640, "png", "w300.png"),
                row(1, 320, "webp", "w300.webp"),
                row(1, 640, "webp", "w300.webp"),
            ],
        );
        let pruned = plan(&inventory, &[], true, &[RenditionFormat::Webp]).unwrap();
        assert_eq!(pruned.rows.len(), 2);
        assert_eq!(pruned.files, vec!["w300.png".to_owned()]);
        assert_eq!(pruned.bytes, 100);

        let mut shared = inventory;
        shared.superseded.push(row(1, 960, "jxl", "w300.png"));
        let pruned = plan(
            &shared,
            &[],
            true,
            &[RenditionFormat::Webp, RenditionFormat::Jxl],
        )
        .unwrap();
        assert_eq!(pruned.rows.len(), 2);
        assert!(pruned.files.is_empty(), "the jxl row still names the file");
    }

    #[tokio::test]
    async fn invalid_requests_are_refused_before_anything_runs() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());
        let id = AssetId::generate(18).unwrap().to_string();
        let many = |count: usize| {
            (0..count)
                .map(|_| AssetId::generate(18).unwrap().to_string())
                .collect::<Vec<_>>()
        };
        for (body, code) in [
            (json!({}), "invalid_target"),
            (json!({"generations": []}), "invalid_target"),
            (json!({"generations": [0]}), "invalid_generation"),
            (json!({"generations": [2, 2]}), "invalid_generation"),
            (json!({"generations": [-1]}), "invalid_request_body"),
            (
                json!({"generations": [1], "colour": true}),
                "invalid_request_body",
            ),
            (
                json!({"generations": [1], "ids": [id], "limit": 5}),
                "conflicting_prune_modes",
            ),
            (
                json!({"generations": [1], "ids": [id], "after": "v1_00"}),
                "conflicting_prune_modes",
            ),
            (json!({"generations": [1], "limit": 0}), "invalid_limit"),
            (json!({"generations": [1], "limit": 101}), "invalid_limit"),
            (
                json!({"generations": [1], "after": "nope"}),
                "invalid_cursor",
            ),
            (
                json!({"generations": [1], "ids": ["../x"]}),
                "invalid_asset_id",
            ),
            (json!({"generations": [1], "ids": [id, id]}), "duplicate_id"),
            (
                json!({"generations": [1], "ids": many(101)}),
                "too_many_ids",
            ),
            (
                json!({"generations": [1], "ids": many(1001), "dry_run": false}),
                "too_many_ids",
            ),
        ] {
            let (status, error) = prune(&router, body.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body} {error}");
            assert_eq!(error["error"]["code"], code, "{body}");
        }

        // An apply may name more images than a dry run may.
        let (status, _) = prune(
            &router,
            json!({"generations": [1], "ids": many(101), "dry_run": false}),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(PRUNE)
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"generations":[1]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let (status, error) =
            send(&router, request("GET", &format!("{PRUNE}/not-a-job"), None)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(error["error"]["code"], "job_not_found");
    }

    /// The whole lifecycle: a dry run changes nothing, the apply removes
    /// exactly what it reported, a second apply removes nothing, and the
    /// pruned URLs answer `410` while the current ones keep their bytes.
    #[tokio::test]
    async fn a_dry_run_reports_what_the_apply_then_removes() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let router = app(AppState::new(test_config(data_dir.clone())).await.unwrap());
        let id = upload(&router, "image/png", png(directory.path(), "640x480")).await;
        re_encode(&router, &id).await;
        re_encode(&router, &id).await;

        // WebP only from now on: the PNGs are unconfigured.
        let router = app(
            AppState::new(with_formats(&data_dir, &[RenditionFormat::Webp]))
                .await
                .unwrap(),
        );
        let asset_dir = data_dir.join("assets").join(&id);
        let before = files_in(&asset_dir);
        let (status, _, current) = fetch(&router, &format!("/media/{id}/w320")).await;
        assert_eq!(status, StatusCode::OK);

        let (_, refused) = prune(&router, json!({"ids": [id], "generations": [1, 3]})).await;
        assert_eq!(refused["results"][0]["outcome"], "failed");
        assert_eq!(refused["results"][0]["error"]["code"], "current_generation");

        let target =
            json!({"ids": [id], "generations": [1, 7], "prune_unconfigured_formats": true});
        let (status, dry) = prune(&router, target.clone()).await;
        assert_eq!(status, StatusCode::OK, "{dry}");
        assert_eq!(dry["dry_run"], true);
        let reported = &dry["results"][0];
        assert_eq!(reported["outcome"], "would_prune");
        assert_eq!(reported["generations"], json!([1]));
        assert_eq!(
            reported["formats"],
            json!([{"generation": 2, "format": "png"}, {"generation": 3, "format": "png"}])
        );
        assert_eq!(
            reported["skipped_generations"],
            json!([{"generation": 7, "reason": "not_found"}])
        );
        assert_eq!(reported["files"], 4);
        let expected_bytes: u64 = ["w320.png", "w320.webp", "w320-g2.png", "w320-g3.png"]
            .iter()
            .map(|name| std::fs::metadata(asset_dir.join(name)).unwrap().len())
            .sum();
        assert_eq!(reported["bytes"], expected_bytes);
        assert_eq!(dry["bytes"], expected_bytes);
        assert_eq!(files_in(&asset_dir), before, "a dry run changes nothing");
        let (status, _, _) = fetch(&router, &format!("/media/{id}/w320?g=1")).await;
        assert_eq!(status, StatusCode::OK);

        let job = apply(&router, target.clone()).await;
        let result = &job["results"][0];
        assert_eq!(result["outcome"], "pruned");
        for field in [
            "generations",
            "formats",
            "skipped_generations",
            "files",
            "bytes",
        ] {
            assert_eq!(result[field], reported[field], "{field}");
        }
        assert_eq!(job["progress"]["pruned"], 1);
        assert_eq!(job["progress"]["bytes"], expected_bytes);
        assert_eq!(
            files_in(&asset_dir),
            before
                .iter()
                .filter(
                    |name| !["w320.png", "w320.webp", "w320-g2.png", "w320-g3.png"]
                        .contains(&name.as_str())
                )
                .cloned()
                .collect::<BTreeSet<_>>(),
            "exactly the reported files are gone"
        );

        // The current generation's bytes are untouched.
        let (status, _, after) = fetch(&router, &format!("/media/{id}/w320")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(after, current);

        let (status, headers, body) = fetch(&router, &format!("/media/{id}/w320?g=1")).await;
        assert_eq!(status, StatusCode::GONE);
        assert_eq!(headers["cache-control"], "no-store");
        let error: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(error["error"]["code"], "generation_pruned");
        let details = &error["error"]["details"];
        assert!(details["pruned_at"].as_i64().unwrap() > 0);
        assert_eq!(details["current_generation"], 3);
        assert_eq!(details["available_generations"], json!([2, 3]));
        assert_eq!(details["current_url"], format!("/media/{id}/w320?g=3"));

        // `current_url` is resolved like the URL it stands in for, so it
        // works: the format only where that width still stores it, and
        // `null` where the current generation has nothing that narrow.
        for (uri, expected) in [
            (
                format!("/media/{id}/w320?g=1&format=webp"),
                json!(format!("/media/{id}/w320?g=3&format=webp")),
            ),
            (
                format!("/media/{id}/w320?g=1&format=png"),
                json!(format!("/media/{id}/w320?g=3")),
            ),
            (format!("/media/{id}/w16?g=1"), Value::Null),
        ] {
            let (status, _, body) = fetch(&router, &uri).await;
            assert_eq!(status, StatusCode::GONE, "{uri}");
            let error: Value = serde_json::from_slice(&body).unwrap();
            let current_url = &error["error"]["details"]["current_url"];
            assert_eq!(current_url, &expected, "{uri}");
            if let Some(url) = current_url.as_str() {
                let (status, _, _) = fetch(&router, url).await;
                assert_eq!(status, StatusCode::OK, "{url}");
            }
        }

        for uri in [
            format!("/media/{id}/w320?g=2&format=png"),
            format!("/media/{id}/w320?g=3&format=png"),
            format!("/media/{id}/w320?format=png"),
        ] {
            let (status, headers, body) = fetch(&router, &uri).await;
            assert_eq!(status, StatusCode::GONE, "{uri}");
            assert_eq!(headers["cache-control"], "no-store");
            let error: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(error["error"]["code"], "rendition_pruned", "{uri}");
            assert_eq!(error["error"]["details"]["stored_formats"], json!(["webp"]));
            assert_eq!(
                error["error"]["details"]["configured_formats"],
                json!(["webp"])
            );
        }

        // What never existed is still a 404, and what is kept still serves.
        let (status, _, body) = fetch(&router, &format!("/media/{id}/w320?g=9")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let error: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(error["error"]["code"], "generation_not_found");
        assert!(error["error"].get("details").is_none());
        let (status, _, body) = fetch(&router, &format!("/media/{id}/w320?g=2&format=avif")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let error: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(error["error"]["code"], "rendition_format_not_found");
        let (status, _, _) = fetch(&router, &format!("/media/{id}/w320?g=2&format=webp")).await;
        assert_eq!(status, StatusCode::OK);

        // Both modes are idempotent.
        let again = apply(&router, target.clone()).await;
        let result = &again["results"][0];
        assert_eq!(result["outcome"], "unchanged");
        assert_eq!(result["files"], 0);
        assert_eq!(
            result["skipped_generations"],
            json!([
                {"generation": 1, "reason": "already_pruned"},
                {"generation": 7, "reason": "not_found"}
            ])
        );
        let (_, dry) = prune(&router, target).await;
        assert_eq!(dry["results"][0]["outcome"], "unchanged");
        assert_eq!(dry["bytes"], 0);
    }

    /// A trashed image is skipped, a document or an unknown id fails, and
    /// a pinned image is pruned like any other.
    #[tokio::test]
    async fn retired_and_foreign_assets_are_reported_not_pruned() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let router = app(AppState::new(test_config(data_dir.clone())).await.unwrap());
        let trashed = upload(&router, "image/png", png(directory.path(), "400x300")).await;
        let pinned = upload(&router, "image/png", png(directory.path(), "500x300")).await;
        let document = upload(&router, "application/pdf", b"%PDF-1.7\n".to_vec()).await;
        let unknown = AssetId::generate(18).unwrap().to_string();
        for id in [&trashed, &pinned] {
            re_encode(&router, id).await;
        }
        let (status, _) = send(
            &router,
            request("DELETE", &format!("/api/v1/images/{trashed}"), None),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = send(
            &router,
            request(
                "PUT",
                &format!("/api/v1/images/{pinned}/pin"),
                Some(&json!({"pinned": true})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let job = apply(
            &router,
            json!({"ids": [trashed, pinned, document, unknown], "generations": [1]}),
        )
        .await;
        let outcome = |id: &str| {
            job["results"]
                .as_array()
                .unwrap()
                .iter()
                .find(|result| result["id"] == id)
                .unwrap()
                .clone()
        };
        assert_eq!(outcome(&trashed)["outcome"], "skipped");
        assert_eq!(outcome(&trashed)["error"]["code"], "asset_retired");
        assert_eq!(outcome(&pinned)["outcome"], "pruned");
        assert_eq!(outcome(&document)["outcome"], "failed");
        assert_eq!(outcome(&document)["error"]["code"], "asset_not_found");
        assert_eq!(outcome(&unknown)["error"]["code"], "asset_not_found");
        assert!(
            data_dir
                .join("trash")
                .join(&trashed)
                .join("w320.png")
                .exists()
        );
        assert_eq!(
            job["progress"],
            json!({"total": 4, "processed": 4, "pruned": 1, "unchanged": 0, "skipped": 1,
                   "failed": 2, "files": 2, "bytes": job["progress"]["bytes"]})
        );
    }

    /// Animation renditions prune through the animation route; poster rows
    /// survive unconfigured-format pruning and go only with their generation.
    #[tokio::test]
    async fn animation_renditions_prune_without_touching_posters() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let config = with_formats(&data_dir, &[RenditionFormat::Webp, RenditionFormat::Avif]);
        let router = app(AppState::new(config).await.unwrap());
        let Some(gif) = gif(directory.path()) else {
            return;
        };
        let id = upload_gif(&router, gif).await;
        let (status, headers, _) = fetch(&router, &format!("/media/{id}/poster/w320")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["content-type"], "image/jpeg");

        // Narrow the configured formats to WebP only.
        let router = app(
            AppState::new(with_formats(&data_dir, &[RenditionFormat::Webp]))
                .await
                .unwrap(),
        );
        let (_, refused) = prune(
            &router,
            json!({"ids": [id], "prune_unconfigured_formats": true}),
        )
        .await;
        assert_eq!(refused["results"][0]["outcome"], "failed");
        assert_eq!(refused["results"][0]["error"]["code"], "asset_not_found");

        let body = json!({"ids": [id], "prune_unconfigured_formats": true});
        let (status, dry) = prune_at(&router, ANIMATION_PRUNE, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{dry}");
        assert_eq!(dry["results"][0]["outcome"], "would_prune");
        let formats = dry["results"][0]["formats"].as_array().unwrap();
        assert!(
            formats.iter().any(|format| format["format"] == "avif"),
            "{dry}"
        );
        assert!(
            !formats
                .iter()
                .any(|format| matches!(format["format"].as_str(), Some("jpeg" | "png"))),
            "poster rows are not unconfigured formats: {dry}"
        );

        let job = apply_at(&router, ANIMATION_PRUNE, body).await;
        let formats = job["results"][0]["formats"].as_array().unwrap();
        assert!(formats.iter().any(|format| format["format"] == "avif"));
        assert!(
            !formats
                .iter()
                .any(|format| matches!(format["format"].as_str(), Some("jpeg" | "png"))),
            "{job}"
        );
        let (status, headers, _) = fetch(&router, &format!("/media/{id}/poster/w320")).await;
        assert_eq!(status, StatusCode::OK, "the poster survives");
        assert_eq!(headers["content-type"], "image/jpeg");
        let (status, _, _) = fetch(&router, &format!("/media/{id}/w320?format=webp")).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, _) = fetch(&router, &format!("/media/{id}/w320?format=avif")).await;
        assert_eq!(
            status,
            StatusCode::GONE,
            "the pruned animated format answers 410"
        );

        let (status, refreshed) = send(
            &router,
            request(
                "POST",
                &format!("/api/v1/animations/{id}/renditions"),
                Some(&json!({"re_encode": true})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{refreshed}");
        let job = apply_at(
            &router,
            ANIMATION_PRUNE,
            json!({"ids": [id], "generations": [1]}),
        )
        .await;
        assert_eq!(job["results"][0]["generations"], json!([1]));
        let (status, _, _) = fetch(&router, &format!("/media/{id}/poster/w320?g=1")).await;
        assert_eq!(
            status,
            StatusCode::GONE,
            "an old generation's poster is pruned"
        );
        let (status, _, _) = fetch(&router, &format!("/media/{id}/poster/w320?g=2")).await;
        assert_eq!(status, StatusCode::OK, "the current poster remains");
    }

    /// A prune job snapshots the configured formats at creation, so a
    /// settings change during the job cannot change which formats later
    /// items treat as unconfigured.
    #[tokio::test]
    async fn a_prune_job_uses_the_formats_snapshotted_at_creation() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let state = AppState::new(test_config(data_dir.clone())).await.unwrap();
        let router = app(state.clone());
        let id = upload(&router, "image/png", png(directory.path(), "640x480")).await;

        let started = apply(
            &router,
            json!({"ids": [id], "prune_unconfigured_formats": true}),
        )
        .await;
        let job_id = started["job_id"].as_str().unwrap();
        let (job, _) = state.store.prune_job(job_id).await.unwrap().unwrap();
        assert_eq!(
            job.rendition_formats.as_deref(),
            Some(r#"["png","webp"]"#),
            "the created job carries the formats in force at creation"
        );
        let _ = wait_for_job(&router, job_id).await;
        drop(router);
        drop(state);

        // Live settings now configure only WebP. A job whose snapshot still
        // contains PNG and WebP must keep the PNG rendition.
        let state = AppState::new(with_formats(&data_dir, &[RenditionFormat::Webp]))
            .await
            .unwrap();
        let job_id = AssetId::generate(18).unwrap().to_string();
        state
            .store
            .create_prune_job(&NewPruneJob {
                id: &job_id,
                created_at: crate::unix_now().unwrap(),
                kind: Kind::Image,
                generations: "[]",
                rendition_formats: r#"["png","webp"]"#,
                prune_unconfigured_formats: true,
                items: &[AssetId::parse(&id).unwrap()],
            })
            .await
            .unwrap();
        super::run_prune_job(state.clone(), job_id.clone()).await;
        let (job, items) = state.store.prune_job(&job_id).await.unwrap().unwrap();
        assert_eq!(job.state, crate::store::JobState::Completed);
        let result: Value = serde_json::from_str(items[0].result.as_deref().unwrap()).unwrap();
        assert_eq!(result["outcome"], "unchanged", "{result}");
        assert!(
            !result["formats"]
                .as_array()
                .unwrap()
                .iter()
                .any(|format| format["format"] == "png"),
            "{result}"
        );
        assert!(data_dir.join("assets").join(&id).join("w320.png").exists());
    }

    /// If a legacy job's first conditional snapshot write loses to another
    /// runner, the resume re-reads and uses the persisted formats.
    #[tokio::test]
    async fn a_legacy_resume_uses_the_formats_persisted_by_another_runner() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let state = AppState::new(with_formats(&data_dir, &[RenditionFormat::Jxl]))
            .await
            .unwrap();
        let job_id = AssetId::generate(18).unwrap().to_string();
        state
            .store
            .create_prune_job(&NewPruneJob {
                id: &job_id,
                created_at: 1,
                kind: Kind::Image,
                generations: "[]",
                rendition_formats: r#"["png","webp"]"#,
                prune_unconfigured_formats: true,
                items: &[AssetId::generate(18).unwrap()],
            })
            .await
            .unwrap();

        // `None` is the stale view a legacy runner read before another
        // runner persisted the snapshot. The conditional update loses and
        // the runner must adopt PNG/WebP rather than its live JXL config.
        let formats = super::resolve_rendition_formats(&state, &job_id, None)
            .await
            .unwrap();
        assert_eq!(formats, vec![RenditionFormat::Png, RenditionFormat::Webp]);
    }

    /// A width whose only renditions are in an unconfigured format keeps
    /// them, and says so, instead of falling back to another width.
    #[tokio::test]
    async fn a_width_stored_only_in_an_unconfigured_format_is_kept() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let mut config = with_formats(&data_dir, &[RenditionFormat::Png]);
        config.variant_widths = vec![320, 640];
        let router = app(AppState::new(config).await.unwrap());
        let id = upload(&router, "image/png", png(directory.path(), "800x600")).await;

        // WebP is added at 320 only, because 640 is no longer configured.
        let router = app(AppState::new(test_config(data_dir.clone())).await.unwrap());
        let (status, _) = send(
            &router,
            request("POST", &format!("/api/v1/images/{id}/renditions"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let router = app(
            AppState::new(with_formats(&data_dir, &[RenditionFormat::Webp]))
                .await
                .unwrap(),
        );
        let (_, before, w640) = fetch(&router, &format!("/media/{id}/w640")).await;
        assert_eq!(before["content-type"], "image/png");
        let job = apply(
            &router,
            json!({"ids": [id], "prune_unconfigured_formats": true}),
        )
        .await;
        let result = &job["results"][0];
        assert_eq!(
            result["formats"],
            json!([{"generation": 1, "format": "png"}])
        );
        assert_eq!(
            result["kept"],
            json!([{"generation": 1, "max_width": 640, "format": "png"}])
        );
        let (status, _, after) = fetch(&router, &format!("/media/{id}/w640")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(after, w640, "the bare URL is unaffected");
        let (status, _, _) = fetch(&router, &format!("/media/{id}/w320?format=png")).await;
        assert_eq!(status, StatusCode::GONE);
    }

    /// A crash between the commit and the unlinks leaves files only a
    /// tombstone names; startup removes them, and leaves a file a live row
    /// names again alone.
    #[tokio::test]
    async fn startup_finishes_an_interrupted_prune() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let router = app(AppState::new(test_config(data_dir.clone())).await.unwrap());
        let id = upload(&router, "image/png", png(directory.path(), "640x480")).await;
        re_encode(&router, &id).await;
        let asset_dir = data_dir.join("assets").join(&id);

        // The commit of a generation prune, without its unlinks.
        let state = AppState::new(test_config(data_dir.clone())).await.unwrap();
        let asset = AssetId::parse(&id).unwrap();
        let rows: Vec<PruneKey> = ["png", "webp"]
            .iter()
            .map(|format| PruneKey {
                generation: 1,
                max_width: 320,
                width: 320,
                format: (*format).to_owned(),
                file_name: format!("w320.{format}"),
            })
            .collect();
        let files = state
            .store
            .prune_renditions(&asset, 2, &rows, 1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(files, vec!["w320.png".to_owned(), "w320.webp".to_owned()]);
        assert!(asset_dir.join("w320.png").exists());
        drop(state);

        let state = AppState::new(test_config(data_dir.clone())).await.unwrap();
        assert!(!asset_dir.join("w320.png").exists());
        assert!(!asset_dir.join("w320.webp").exists());
        assert!(asset_dir.join("w320-g2.png").exists());
        let original = files_in(&asset_dir)
            .into_iter()
            .find(|name| name.starts_with("original."))
            .unwrap();
        assert!(asset_dir.join(original).exists());

        // A format pruned from the current generation, configured again and
        // repaired, names the same file as its tombstone.
        let router = app(
            AppState::new(with_formats(&data_dir, &[RenditionFormat::Webp]))
                .await
                .unwrap(),
        );
        apply(
            &router,
            json!({"ids": [id], "prune_unconfigured_formats": true}),
        )
        .await;
        assert!(!asset_dir.join("w320-g2.png").exists());
        let router = app(AppState::new(test_config(data_dir.clone())).await.unwrap());
        let (status, _) = send(
            &router,
            request("POST", &format!("/api/v1/images/{id}/renditions"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, _) = fetch(&router, &format!("/media/{id}/w320?format=png")).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "a stored rendition wins over its tombstone"
        );
        drop(state);
        let _state = AppState::new(test_config(data_dir.clone())).await.unwrap();
        assert!(asset_dir.join("w320-g2.png").exists());
    }

    /// Re-encodes and prunes of one image interleave without leaving a row
    /// without its file or a file without its row.
    #[tokio::test]
    async fn concurrent_re_encodes_and_prunes_stay_consistent() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let state = AppState::new(test_config(data_dir.clone())).await.unwrap();
        let router = app(state.clone());
        let id = upload(&router, "image/png", png(directory.path(), "640x480")).await;
        re_encode(&router, &id).await;

        tokio::join!(
            async {
                for _ in 0..3 {
                    re_encode(&router, &id).await;
                }
            },
            async {
                for generations in [json!([1]), json!([2]), json!([3])] {
                    apply(&router, json!({"ids": [id], "generations": generations})).await;
                }
            }
        );

        let inventory = state
            .store
            .prune_inventory(&AssetId::parse(&id).unwrap())
            .await
            .unwrap()
            .unwrap();
        let named: BTreeSet<String> = inventory
            .current
            .iter()
            .chain(&inventory.superseded)
            .map(|row| row.file_name.clone().unwrap())
            .collect();
        let stored: BTreeSet<String> = files_in(&data_dir.join("assets").join(&id))
            .into_iter()
            .filter(|name| !name.starts_with("original."))
            .collect();
        assert_eq!(named, stored);
    }

    /// A walk visits every live image once, page by page, in dry runs and
    /// applies alike, and skips trashed images and documents.
    #[tokio::test]
    async fn a_walk_pages_through_every_live_image_once() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());
        let mut live = BTreeSet::new();
        for size in ["300x200", "310x200", "320x200"] {
            live.insert(upload(&router, "image/png", png(directory.path(), size)).await);
        }
        let trashed = upload(&router, "image/png", png(directory.path(), "330x200")).await;
        send(
            &router,
            request("DELETE", &format!("/api/v1/images/{trashed}"), None),
        )
        .await;
        upload(&router, "application/pdf", b"%PDF-1.7\n".to_vec()).await;

        let mut seen = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let mut body = json!({"generations": [1], "limit": 1});
            if let Some(after) = &after {
                body["after"] = json!(after);
            }
            let (status, page) = prune(&router, body).await;
            assert_eq!(status, StatusCode::OK, "{page}");
            for result in page["results"].as_array().unwrap() {
                assert_eq!(result["outcome"], "failed");
                assert_eq!(result["error"]["code"], "current_generation");
                seen.push(result["id"].as_str().unwrap().to_owned());
            }
            match page["next"].as_str() {
                Some(next) => after = Some(next.to_owned()),
                None => {
                    assert_eq!(page["remaining"], 0);
                    break;
                }
            }
        }
        assert_eq!(seen, live.iter().cloned().collect::<Vec<_>>());

        let (status, started) = prune(
            &router,
            json!({"prune_unconfigured_formats": true, "limit": 2, "dry_run": false}),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let next = started["next"].as_str().unwrap().to_owned();
        let job = wait_for_job(&router, started["job_id"].as_str().unwrap()).await;
        assert_eq!(job["progress"]["total"], 2);
        let (_, started) = prune(
            &router,
            json!({"prune_unconfigured_formats": true, "after": next, "dry_run": false}),
        )
        .await;
        assert!(started["next"].is_null());
        let job = wait_for_job(&router, started["job_id"].as_str().unwrap()).await;
        assert_eq!(job["progress"]["total"], 1);
        assert_eq!(job["progress"]["unchanged"], 1);
    }

    /// Purging an asset takes its tombstones with it.
    #[tokio::test]
    async fn a_purge_removes_the_tombstones() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let state = AppState::new(test_config(data_dir.clone())).await.unwrap();
        let router = app(state.clone());
        let id = upload(&router, "image/png", png(directory.path(), "640x480")).await;
        re_encode(&router, &id).await;
        apply(&router, json!({"ids": [id], "generations": [1]})).await;
        let asset = AssetId::parse(&id).unwrap();
        let tombstones = |state: AppState| {
            let asset = asset.clone();
            async move {
                state
                    .store
                    .prune_inventory(&asset)
                    .await
                    .unwrap()
                    .unwrap()
                    .pruned_generations
                    .len()
            }
        };
        assert_eq!(tombstones(state.clone()).await, 1);

        send(
            &router,
            request("DELETE", &format!("/api/v1/images/{id}"), None),
        )
        .await;
        let long_ago = crate::unix_now().unwrap() - 40 * 24 * 60 * 60;
        state.store.backdate_deletion(&asset, long_ago).await;
        drop(router);
        drop(state);
        let state = AppState::new(test_config(data_dir)).await.unwrap();
        assert_eq!(tombstones(state).await, 0);
    }

    /// A started prune job carries the unified poll headers and job kind.
    #[tokio::test]
    async fn a_prune_job_uses_the_shared_job_contract() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());
        let id = upload(&router, "image/png", png(directory.path(), "640x480")).await;
        re_encode(&router, &id).await;
        let body = json!({"ids": [id], "generations": [1], "dry_run": false});
        let response = router
            .clone()
            .oneshot(request("POST", PRUNE, Some(&body)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let headers = response.headers().clone();
        let started: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap())
                .unwrap();
        let job_id = started["job_id"].as_str().unwrap();
        assert_eq!(
            headers["location"],
            format!("/api/v1/images/prune-renditions/{job_id}")
        );
        assert_eq!(headers["retry-after"], "1");
        assert_eq!(headers["cache-control"], "no-store");

        let job = wait_for_job(&router, job_id).await;
        assert_eq!(job["kind"], "prune");
        assert_eq!(job["state"], "completed");
        assert!(job["error"].is_null());

        let status_response = router
            .clone()
            .oneshot(request("GET", &format!("{PRUNE}/{job_id}"), None))
            .await
            .unwrap();
        assert_eq!(status_response.headers()["cache-control"], "no-store");
    }

    /// A job the previous process left queued runs after a restart.
    #[tokio::test]
    async fn a_queued_job_resumes_after_a_restart() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let state = AppState::new(test_config(data_dir.clone())).await.unwrap();
        let router = app(state.clone());
        let id = upload(&router, "image/png", png(directory.path(), "640x480")).await;
        re_encode(&router, &id).await;
        let job_id = AssetId::generate(18).unwrap().to_string();
        state
            .store
            .create_prune_job(&NewPruneJob {
                id: &job_id,
                created_at: 1,
                kind: Kind::Image,
                generations: "[1]",
                rendition_formats: r#"["png","webp"]"#,
                prune_unconfigured_formats: false,
                items: &[AssetId::parse(&id).unwrap()],
            })
            .await
            .unwrap();
        drop(router);
        drop(state);

        let router = app(AppState::new(test_config(data_dir.clone())).await.unwrap());
        let job = wait_for_job(&router, &job_id).await;
        assert_eq!(job["state"], "completed");
        assert_eq!(job["results"][0]["outcome"], "pruned");
        assert!(!data_dir.join("assets").join(&id).join("w320.png").exists());
    }

    /// Atlas never upscales: a small original gets renditions no wider than
    /// itself, so there is nothing larger to prune.
    #[tokio::test]
    async fn a_small_original_produces_no_upscaled_renditions() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let mut config = test_config(data_dir.clone());
        config.variant_widths = vec![320, 640, 1280];
        let router = app(AppState::new(config).await.unwrap());
        let id = upload(&router, "image/png", png(directory.path(), "200x150")).await;
        let (status, asset) = send(
            &router,
            request("GET", &format!("/api/v1/images/{id}"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        for rendition in asset["renditions"].as_array().unwrap() {
            assert_eq!(rendition["width"], 200, "{rendition}");
        }
        let files = files_in(&data_dir.join("assets").join(&id));
        assert_eq!(
            files
                .iter()
                .filter(|name| !name.starts_with("original."))
                .cloned()
                .collect::<Vec<_>>(),
            vec!["w200.png".to_owned(), "w200.webp".to_owned()]
        );
    }
}
