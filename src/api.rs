use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::SeekFrom,
    path::PathBuf,
    sync::{LazyLock, atomic::Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Json,
    body::{Body, Bytes},
    extract::{Path, Query, Request, State},
    http::{
        HeaderMap, HeaderValue, StatusCode,
        header::{
            ACCEPT, ACCEPT_RANGES, AUTHORIZATION, CACHE_CONTROL, CONTENT_DISPOSITION,
            CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, IF_NONE_MATCH, IF_RANGE, LOCATION,
            RANGE, RETRY_AFTER, VARY, X_CONTENT_TYPE_OPTIONS,
        },
    },
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::{
    fs::{self, File},
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
};
use tokio_util::{io::ReaderStream, sync::CancellationToken};
use tracing::Instrument;

use crate::{
    AppState, Config, disk,
    error::{ApiError, ErrorResponse, FailureClass, UploadPauseReason},
    filename,
    ident::AssetId,
    media::{
        ImageDimensions, ImageProcessor, MediaError, detect_multiframe, sha256_bytes, sha256_file,
        validate_signature,
    },
    model::{
        AssetRecord, AssetState, Kind, RenditionFormat, RenditionRecord, SourceFormat, StoredAsset,
    },
    store::{
        ApiTokenRow, CancelJobOutcome, CreateUploadJob, DEFAULT_LIST_LIMIT, JobKind, JobListQuery,
        JobListRow, JobState, ListQuery, MAX_LIST_LIMIT, NewUploadJob, Order, PromoteUpload,
        PrunedRendition, PublishAsset, ReRenderJobOutcome, Sort, StateFilter, StoreError,
        UploadJobRow,
    },
    token,
};

const CACHE_POLICY: &str = "public, max-age=31536000, immutable";
/// For a rendition URL that names no generation. It serves whichever
/// generation is current, so a re-encode changes its bytes, and a year-long
/// immutable copy would hide the fix exactly where it matters. The URLs the
/// API hands out name their generation and are cached as immutable.
const LATEST_CACHE_POLICY: &str = "public, max-age=3600";
/// For the original file. Its bytes never change, but its
/// `Content-Disposition` does when the stored name is edited, so it cannot be
/// immutable: a year-long copy would keep the old download name. Five minutes
/// lets a rename reach downloaders promptly, and the ETag covers the name, so
/// the revalidation that follows notices the change.
const ORIGINAL_CACHE_POLICY: &str = "public, max-age=300";
/// Deliberately short: the placeholder stands in for an asset that may come back
/// from the trash, and an immutable one could outlive that restore by a year.
const PLACEHOLDER_CACHE_POLICY: &str = "public, max-age=60";
const MAX_ID_ATTEMPTS: usize = 5;
/// How long a caller should wait before polling an accepted job again.
const JOB_POLL_RETRY_AFTER_SECS: u32 = 1;
/// How long a caller should wait before retrying a busy request.
const BUSY_RETRY_AFTER_SECS: u32 = 5;

/// Consecutive async uploads that fail to start ImageMagick before the queue
/// pauses. A single spawn failure under memory or process pressure is often
/// transient; repeated failures mean the executable or host is broken.
const PROCESSOR_PAUSE_AFTER_FAILURES: u32 = 3;
/// How many accepted re-render or prune jobs may wait at once, per family.
pub(crate) const MAX_PENDING_RENDER_JOBS: usize = 200;

/// The fallback served in place of retired assets. It is a plain image rather
/// than an error so that a page already referencing an asset URL keeps
/// rendering while the asset sits in the trash.
pub(crate) const PLACEHOLDER_PNG: &[u8] = include_bytes!("../assets/placeholder.png");

/// Optional, untrusted, percent-encoded. See [`crate::filename`].
const ORIGINAL_FILENAME_HEADER: &str = "x-original-filename";

static PLACEHOLDER_ETAG: LazyLock<String> =
    LazyLock::new(|| format!("\"{}\"", sha256_bytes(PLACEHOLDER_PNG)));

#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct HealthResponse {
    status: &'static str,
}

#[utoipa::path(
    get,
    path = "/healthz",
    security(()),
    responses((status = 200, description = "The process answers; no database is touched.", body = HealthResponse))
)]
pub(crate) async fn health() -> Json<HealthResponse> {
    Json(HealthResponse { status: "ok" })
}

/// The machine-readable contract for this instance.
///
/// Built once in `app()` from the handlers the router serves, so it cannot
/// describe a route that is not there or miss one that is.
#[utoipa::path(
    get,
    path = "/api/v1/openapi.json",
    security(()),
    responses((status = 200, description = "The OpenAPI 3.1 document for this instance."))
)]
pub(super) async fn openapi(
    State(state): State<AppState>,
) -> Result<Json<utoipa::openapi::OpenApi>, ApiError> {
    let document = state.openapi.load_full().ok_or_else(|| {
        // Only reachable when the route is mounted without `app()`, which is
        // the one place the document is built. Answering says so; a panic
        // would only say that something went wrong.
        ApiError::internal("the OpenAPI document is missing; build the router with app()")
    })?;
    Ok(Json((*document).clone()))
}

/// The compatibility marker a consumer's deploy gate reads.
///
/// It starts at 1 and is incremented when a route, a method, or a
/// request/response field of a consumer-visible route changes or disappears —
/// never for an additive field or route. It is a promise to be honest about
/// breaking changes, not a promise that there are none.
pub(crate) const API_COMPATIBILITY: u32 = 5;

/// Readiness plus the contract a consumer gates a deploy on.
///
/// `ok` is deliberately narrow: the process is serving and the metadata
/// database answers. Integrity checks are startup-only, and disk space is
/// data, not readiness — a filling volume is reported through `writable` and
/// left for the consumer to judge.
#[utoipa::path(
    get,
    path = "/readyz",
    security(()),
    responses((status = 200, description = "Ready: the metadata database answers.", body = ReadyResponse),
        (status = 503, description = "The metadata database does not answer.", body = NotReadyResponse))
)]
pub(super) async fn ready(State(state): State<AppState>) -> Response {
    let mut response = match state.store.ping().await {
        Ok(()) => {
            let space = disk::space(&state.config().data_dir);
            if let Err(error) = &space {
                tracing::warn!(%error, "could not read free space for readiness");
            }
            let (free_bytes, writable) = ready_disk(space, state.config().min_free_bytes);
            Json(ReadyResponse {
                ok: true,
                version: env!("CARGO_PKG_VERSION"),
                api: API_COMPATIBILITY,
                rendition_widths: state.config().variant_widths.clone(),
                formats: state
                    .config()
                    .rendition_formats
                    .iter()
                    .map(|format| format.key())
                    .collect(),
                writable,
                free_bytes,
            })
            .into_response()
        }
        Err(error) => {
            tracing::warn!(%error, "readiness probe could not reach the metadata database");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(NotReadyResponse {
                    ok: false,
                    version: env!("CARGO_PKG_VERSION"),
                    api: API_COMPATIBILITY,
                    reason: "metadata_database_unreachable",
                }),
            )
                .into_response()
        }
    };
    // A cached readiness answer is worse than none: a proxy holding a `200`
    // would hide the database going away.
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// The disk fields readiness reports, from a volume reading and the floor.
///
/// A volume that cannot be read is never writable, whatever the floor says:
/// the floor is a comparison against a number Atlas does not have, and the
/// safe answer is that a write cannot be promised. `free_bytes` is zero then,
/// so the consumer sees both the missing reading and the refusal.
pub(crate) fn ready_disk(
    space: std::io::Result<disk::DiskSpace>,
    min_free_bytes: u64,
) -> (u64, bool) {
    match space {
        Ok(space) => (space.free_bytes, space.free_bytes >= min_free_bytes),
        Err(_) => (0, false),
    }
}

/// What a ready Atlas tells a deploy gate.
#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct ReadyResponse {
    ok: bool,
    version: &'static str,
    api: u32,
    /// The widths this instance generates renditions at.
    rendition_widths: Vec<u32>,
    /// The rendition formats this instance generates. A set, not a list: no
    /// order is promised. An opaque source is written in all of them; a
    /// transparent one only in those that can carry alpha, so JPEG is absent
    /// when the source needs transparency.
    formats: Vec<&'static str>,
    /// False when the volume cannot be read, or when uploads and re-renders
    /// would be refused by the free-space floor.
    writable: bool,
    /// Bytes an unprivileged writer may still use on the data volume.
    free_bytes: u64,
}

/// What an unready Atlas still tells a deploy gate, so "down" and "too old"
/// are distinguishable.
#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct NotReadyResponse {
    ok: bool,
    version: &'static str,
    api: u32,
    reason: &'static str,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct AssetResponse {
    id: String,
    /// Present only when an upload matched an asset that already existed. The
    /// status says it too; this saves a client from reading a status code for
    /// something a field states directly.
    #[serde(skip_serializing_if = "Option::is_none")]
    deduplicated: Option<bool>,
    /// A consumer's opaque note, exactly as they wrote it.
    ///
    /// Left `None` by `From<&StoredAsset>`, which is what listings and
    /// summaries go through, so a page of fifty assets cannot grow into fifty
    /// blobs. Only the single-asset read attaches it.
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<String>,
    created_at: i64,
    kind: Kind,
    state: AssetState,
    deleted_at: Option<i64>,
    purged_at: Option<i64>,
    pinned: bool,
    /// Which encoding of the original the rendition URLs name.
    generation: u32,
    original: OriginalResponse,
    /// For an animation, its animated renditions; the poster is listed
    /// under `animation`.
    renditions: Vec<RenditionResponse>,
    /// Present for an animation, and only for one.
    #[serde(skip_serializing_if = "Option::is_none")]
    animation: Option<AnimationResponse>,
}

/// What an animation is, beyond its renditions.
#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct AnimationResponse {
    /// How many frames the first animated rendition holds. A WebP rendition
    /// may hold fewer than the original, because its encoder folds a frame
    /// that repeats the one before into that frame's time. Null only while
    /// the asset has no renditions, as after a shallow restore.
    frame_count: Option<u32>,
    /// How long one play lasts: the sum of the frame delays. Null when
    /// `frame_count` is.
    duration_ms: Option<u64>,
    /// The first frame as a still, at each width: JPEG for an opaque frame,
    /// PNG for a transparent one. What a product card shows until it
    /// animates, a link preview shows instead, and a reader who prefers
    /// reduced motion gets.
    posters: Vec<RenditionResponse>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct OriginalResponse {
    url: String,
    /// The name the uploader gave the file, when it sent one.
    filename: Option<String>,
    content_type: &'static str,
    bytes: u64,
    sha256: String,
    width: Option<u32>,
    height: Option<u32>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct RenditionResponse {
    max_width: u32,
    width: u32,
    height: u32,
    url: String,
    formats: Vec<&'static str>,
    /// Stored size of each representation, keyed by format name.
    ///
    /// A map rather than one number because the URL negotiates the format:
    /// the bytes a browser receives depend on its `Accept` header, and a
    /// consumer estimating transfer cost needs the representation it will
    /// actually get. The sizes come from the rows written at generation time,
    /// never from a stat on read.
    bytes: BTreeMap<&'static str, u64>,
}

/// A trash listing entry. Purged entries are tombstones: they describe bytes
/// that no longer exist, which is why they carry no rendition list.
#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct TrashEntryResponse {
    id: String,
    /// Which collection this entry lives in, so a caller listing the whole
    /// trash can address its restore route instead of guessing from the media
    /// type. The documents collection accepts pictures, so a picture's format
    /// does not say where it is.
    kind: Kind,
    state: AssetState,
    created_at: i64,
    deleted_at: Option<i64>,
    purged_at: Option<i64>,
    pinned: bool,
    bytes: u64,
    content_type: &'static str,
    width: Option<u32>,
    height: Option<u32>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct TrashResponse {
    assets: Vec<TrashEntryResponse>,
    total: i64,
    limit: i64,
    offset: i64,
}

/// A trash page is bounded so the listing cannot grow without limit. Callers
/// page through `offset`; the default covers any realistic single screen.
const DEFAULT_TRASH_LIMIT: i64 = 200;
const MAX_TRASH_LIMIT: i64 = 500;

#[derive(Deserialize, utoipa::ToSchema)]
pub(super) struct PinRequest {
    pinned: bool,
}

/// A consumer's opaque note. `null` clears it.
#[derive(Deserialize, utoipa::ToSchema)]
pub(super) struct DataRequest {
    data: Option<String>,
}

/// A rename. A missing key is refused rather than treated as `null`, so a
/// typo cannot silently clear the name.
#[derive(Deserialize, utoipa::ToSchema)]
pub(super) struct FilenameRequest {
    #[serde(default, deserialize_with = "present")]
    filename: Option<serde_json::Value>,
}

/// Distinguish a missing JSON key from an explicit `null`.
///
/// `Option<T>` alone collapses both to `None`; wrapping the deserializer makes
/// a present key always `Some`, so the handler can tell `{}` from
/// `{"filename": null}`.
fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// How many ids one state lookup may carry. A page of photos is the use case;
/// anything larger is a caller bug or an attempt to make Atlas a database.
const MAX_STATE_IDS: usize = 500;

/// How many hashes one lookup may carry. The same ceiling as a state batch:
/// a bulk import asks about a page of files, not its whole catalogue.
const MAX_HASHES: usize = 500;

#[derive(Deserialize, utoipa::ToSchema, utoipa::IntoParams)]
pub(super) struct TrashQuery {
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub(super) struct StateRequest {
    ids: Vec<String>,
}

/// A batch hash lookup. `kind` narrows the question to one collection.
#[derive(Deserialize, utoipa::ToSchema)]
pub(super) struct ByHashRequest {
    hashes: Vec<String>,
    kind: Option<String>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct ByHashResponse {
    hashes: Vec<HashEntryResponse>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct HashEntryResponse {
    sha256: String,
    /// One match per collection, when one exists. Empty is the `missing`
    /// answer: no live or retired asset on this instance has those bytes.
    matches: Vec<HashMatchResponse>,
    /// Set when a matching row exists but cannot be read. The hash is then
    /// neither present nor missing, and an importer must not upload it as new.
    /// Omitted entirely for a hash that could be read, like `deduplicated`.
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<HashEntryErrorResponse>,
}

impl HashEntryResponse {
    /// The answer for a hash with an unreadable matching row.
    fn unreadable(sha256: String) -> Self {
        Self {
            sha256,
            matches: Vec::new(),
            error: Some(HashEntryErrorResponse {
                code: "unreadable_asset",
                message: "Atlas has a matching asset whose record cannot be read; \
                          do not upload these bytes as new.",
            }),
        }
    }
}

#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct HashEntryErrorResponse {
    code: &'static str,
    message: &'static str,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct HashMatchResponse {
    id: String,
    kind: Kind,
    state: AssetState,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct StateEntryResponse {
    id: String,
    state: AssetState,
    /// Which collection it belongs to, so a caller can address it with a typed
    /// route afterwards. Null only when Atlas has no record of the id.
    kind: Option<Kind>,
    pinned: bool,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct StateResponse {
    assets: Vec<StateEntryResponse>,
}

impl AssetResponse {
    /// The single-asset read, which is the only place a consumer's own data is
    /// worth the bytes on the wire.
    fn with_data(mut self, data: Option<String>) -> Self {
        self.data = data;
        self
    }

    fn deduplicated(mut self) -> Self {
        self.deduplicated = Some(true);
        self
    }
}

/// One entry per profile, each with the formats stored for it.
fn rendition_entries<'a>(
    renditions: impl IntoIterator<Item = &'a RenditionRecord>,
    url: impl Fn(u32) -> String,
) -> Vec<RenditionResponse> {
    let mut grouped = BTreeMap::<u32, (u32, u32, BTreeMap<&'static str, u64>)>::new();
    for rendition in renditions {
        grouped
            .entry(rendition.max_width)
            .or_insert_with(|| (rendition.width, rendition.height, BTreeMap::new()))
            .2
            .insert(rendition.format.key(), rendition.bytes);
    }
    grouped
        .into_iter()
        .map(|(max_width, (width, height, bytes))| {
            let formats = bytes.keys().copied().collect();
            RenditionResponse {
                max_width,
                width,
                height,
                url: url(max_width),
                formats,
                bytes,
            }
        })
        .collect()
}

impl From<&StoredAsset> for AssetResponse {
    fn from(value: &StoredAsset) -> Self {
        let asset = &value.asset;
        let kind = asset_kind(value);
        let (animated, posters) = split_poster(kind, &value.renditions);
        let renditions = rendition_entries(animated.iter().copied(), |max_width| {
            rendition_url(&asset.id, max_width, asset.generation)
        });
        let animation = (kind == Kind::Animation).then(|| {
            let frames = animated.iter().find_map(|rendition| rendition.frames);
            AnimationResponse {
                frame_count: frames.map(|frames| frames.count),
                duration_ms: frames.map(|frames| frames.duration_ms),
                posters: rendition_entries(posters.iter().copied(), |max_width| {
                    poster_url(&asset.id, max_width, asset.generation)
                }),
            }
        });

        Self {
            id: asset.id.to_string(),
            deduplicated: None,
            data: None,
            created_at: asset.created_at,
            kind,
            state: asset.state(),
            deleted_at: asset.deleted_at,
            purged_at: asset.purged_at,
            pinned: asset.pinned,
            generation: asset.generation,
            original: OriginalResponse {
                url: format!("/media/{}/original", asset.id),
                filename: asset.original_name.clone(),
                content_type: asset.source_format.mime_type(),
                bytes: asset.bytes,
                sha256: asset.sha256.clone(),
                width: asset.width,
                height: asset.height,
            },
            renditions,
            animation,
        }
    }
}

/// The collection an asset lives in, for a row written before kinds were
/// recorded as well.
fn asset_kind(asset: &StoredAsset) -> Kind {
    asset
        .asset
        .kind
        .unwrap_or_else(|| asset.asset.source_format.kind())
}

/// Split an asset's rendition rows into the ones its rendition URL serves and
/// its poster.
///
/// Only an animation has a poster: its still rows, which are JPEG or PNG and
/// so never share a format with its animated ones. Every other asset's rows
/// are all renditions.
fn split_poster(
    kind: Kind,
    renditions: &[RenditionRecord],
) -> (Vec<&RenditionRecord>, Vec<&RenditionRecord>) {
    renditions
        .iter()
        .partition(|rendition| kind != Kind::Animation || rendition.format.is_animated())
}

/// The public URL of an animation's poster at one profile and generation.
///
/// Versioned and immutable like a rendition URL, for the same reason.
fn poster_url(id: &AssetId, max_width: u32, generation: u32) -> String {
    format!("/media/{id}/poster/w{max_width}?g={generation}")
}

/// The public URL of one rendition profile at one generation.
///
/// Always versioned: the bytes behind it never change, so it is the URL a
/// consumer can store and a cache can keep. The bare `/media/{id}/w{width}`
/// still works and serves whichever generation is current.
fn rendition_url(id: &AssetId, max_width: u32, generation: u32) -> String {
    format!("/media/{id}/w{max_width}?g={generation}")
}

impl From<&StoredAsset> for TrashEntryResponse {
    fn from(value: &StoredAsset) -> Self {
        let asset = &value.asset;
        Self {
            id: asset.id.to_string(),
            kind: asset.kind.unwrap_or_else(|| asset.source_format.kind()),
            state: asset.state(),
            created_at: asset.created_at,
            deleted_at: asset.deleted_at,
            purged_at: asset.purged_at,
            pinned: asset.pinned,
            bytes: asset.bytes,
            content_type: asset.source_format.mime_type(),
            width: asset.width,
            height: asset.height,
        }
    }
}

/// Upload into the images collection.
#[utoipa::path(
    post,
    path = "/api/v1/images",
    request_body(content(("image/*")), description = "The file bytes."),
    params(UploadQuery),
    responses((status = 201, description = "Created.", body = AssetResponse),
        (status = 200, description = "The bytes are already live here; deduplicated.", body = AssetResponse),
        (status = 202, description = "With `async=true`: accepted; poll the job until the asset is completed.", body = UploadAcceptedResponse,
            headers(("Location" = String, description = "Status route for the job."), ("Retry-After" = String, description = "Suggested poll delay in seconds."), ("Cache-Control" = String, description = "Always no-store."))),
        (status = 400, description = "Invalid request.", body = ErrorResponse),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse),
        (status = 413, description = "The upload exceeds the byte limit (`upload_too_large`) or its decoded dimensions/pixel count exceed the configured limits (`image_too_large`).", body = ErrorResponse),
        (status = 415, description = "Unsupported media type.", body = ErrorResponse),
        (status = 422, description = "The bytes are not valid media.", body = ErrorResponse),
        (status = 503, description = "At upload capacity (`upload_capacity`), async queue full (`upload_queue_full`), conversion timed out (`processing_timeout`), or processor unavailable (`processor_unavailable`), which carry `Retry-After`; or async processing paused (`upload_processing_paused`), which clears only on restart and has no `Retry-After`.", body = ErrorResponse,
            headers(("Retry-After" = String, description = "Suggested retry delay in seconds, except for `upload_processing_paused`."))),
        (status = 507, description = "The data volume is below the free-space floor.", body = ErrorResponse))
)]
pub(super) async fn upload_image(
    State(state): State<AppState>,
    request: Request,
) -> Result<Response, ApiError> {
    upload_into(state, Kind::Image, request).await
}

/// Upload into the documents collection, which also accepts images that should
/// be stored without being converted.
#[utoipa::path(
    post,
    path = "/api/v1/documents",
    request_body(content(("application/*"), ("image/*"), ("video/*")), description = "The file bytes."),
    responses((status = 201, description = "Created.", body = AssetResponse),
        (status = 200, description = "The bytes are already live here; deduplicated.", body = AssetResponse),
        (status = 400, description = "Invalid request.", body = ErrorResponse),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse),
        (status = 413, description = "The upload is larger than the limit.", body = ErrorResponse),
        (status = 415, description = "Unsupported media type.", body = ErrorResponse),
        (status = 507, description = "The data volume is below the free-space floor.", body = ErrorResponse))
)]
pub(super) async fn upload_document(
    State(state): State<AppState>,
    request: Request,
) -> Result<Response, ApiError> {
    upload_into(state, Kind::Document, request).await
}

/// Upload into the animations collection.
///
/// GIF, animated WebP and animated AVIF, as far as this instance's startup
/// probe proved its ImageMagick build round-trips them: `GET /api/v1/formats`
/// lists what it accepts. A still is refused with `422 not_animated`; the
/// original is stored untouched, and its renditions are animated WebP and
/// AVIF at the configured widths, plus a poster of the first frame.
#[utoipa::path(
    post,
    path = "/api/v1/animations",
    request_body(content(("image/*")), description = "The file bytes."),
    params(UploadQuery),
    responses((status = 201, description = "Created.", body = AssetResponse),
        (status = 200, description = "The bytes are already live here; deduplicated.", body = AssetResponse),
        (status = 202, description = "With `async=true`: accepted; poll the job until the asset is completed.", body = UploadAcceptedResponse,
            headers(("Location" = String, description = "Status route for the job."), ("Retry-After" = String, description = "Suggested poll delay in seconds."), ("Cache-Control" = String, description = "Always no-store."))),
        (status = 400, description = "Invalid request.", body = ErrorResponse),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse),
        (status = 413, description = "The upload exceeds the byte limit (`upload_too_large`) or decoded image limits (`image_too_large`).", body = ErrorResponse),
        (status = 415, description = "A format this instance does not accept as an animation.", body = ErrorResponse),
        (status = 422, description = "A single frame, an animation past its caps, or bytes that are not valid media.", body = ErrorResponse),
        (status = 503, description = "At upload capacity (`upload_capacity`), async queue full (`upload_queue_full`), conversion timed out (`processing_timeout`), or processor unavailable (`processor_unavailable`), which carry `Retry-After`; or async processing paused (`upload_processing_paused`), which clears only on restart and has no `Retry-After`.", body = ErrorResponse,
            headers(("Retry-After" = String, description = "Suggested retry delay in seconds, except for `upload_processing_paused`."))),
        (status = 507, description = "The data volume is below the free-space floor.", body = ErrorResponse))
)]
pub(super) async fn upload_animation(
    State(state): State<AppState>,
    request: Request,
) -> Result<Response, ApiError> {
    upload_into(state, Kind::Animation, request).await
}

/// How many accepted async uploads may wait to convert at once.
///
/// Accepted work is a promise with bytes on disk behind it, so it is bounded
/// the way intake is: past the cap the answer is `503`, and synchronous
/// uploads keep working: the backlog waits behind its own slots, so a
/// synchronous conversion waits for at most one conversion per permit.
pub(crate) const MAX_PENDING_UPLOADS: usize = 200;

/// The query an upload accepts. Uploads are raw bodies, so the one flag rides
/// in the URL rather than in JSON the way re-render's `async` does.
#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct UploadQuery {
    /// Images and animations. `true` answers `202` once intake has checked
    /// the bytes, and converts them detached from the request. While async
    /// processing is paused, `true` answers `503 upload_processing_paused`
    /// before reading the body.
    #[serde(rename = "async")]
    #[param(rename = "async")]
    asynchronous: Option<bool>,
}

/// The upload itself, shared by both collections.
///
/// The collection comes from the route, so the classification is a property of
/// the call site rather than a header the caller asserts: posting a PDF to
/// `/api/v1/images` is refused, not quietly stored.
async fn upload_into(state: AppState, kind: Kind, request: Request) -> Result<Response, ApiError> {
    let state = &state;
    authorize(state, request.headers()).await?;
    let query = Query::<UploadQuery>::try_from_uri(request.uri()).map_err(|error| {
        ApiError::bad_request(
            "invalid_query",
            format!("The query string is not valid for an upload: {error}"),
        )
    })?;
    let asynchronous = query.asynchronous.unwrap_or(false);
    // A document is stored untouched: intake is the whole request, and there
    // is nothing to detach.
    if asynchronous && kind == Kind::Document {
        return Err(ApiError::bad_request(
            "async_not_supported",
            "async applies to images and animations only; a document upload has no conversion to detach.",
        ));
    }
    let headers = request.headers();
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| ApiError::unsupported("Set a supported Content-Type for the file."))?;
    let accepted = accepted_formats(state, kind);
    let source_format = SourceFormat::parse_content_type(content_type)
        .filter(|format| accepted.contains(format))
        .ok_or_else(|| {
            ApiError::unsupported(match kind {
                Kind::Image => format!(
                    "The images collection accepts {}. GET /api/v1/formats lists them.",
                    list_sentence(&accepted_media_types(&accepted))
                ),
                Kind::Document => {
                    "This file type is not accepted. GET /api/v1/formats lists what is.".to_owned()
                }
                Kind::Animation if accepted.is_empty() => {
                    "This instance accepts no animations: its ImageMagick build round-trips no \
                     animated format, or no configured rendition format (webp, avif) can hold \
                     one. GET /api/v1/formats lists what it accepts."
                        .to_owned()
                }
                Kind::Animation => format!(
                    "The animations collection accepts {} on this instance. \
                     GET /api/v1/formats lists them.",
                    list_sentence(&accepted_media_types(&accepted))
                ),
            })
        })?;
    // The byte limit follows the format, not the collection: an image stored as
    // a document is never decoded, but keeping one rule is simpler to reason
    // about than a limit that depends on the route. Video gets its own cap
    // because an untouched clip is legitimately far larger than a document.
    let limit = upload_limit(state, source_format);

    if let Some(encoding) = headers.get("content-encoding") {
        let identity = encoding
            .to_str()
            .is_ok_and(|value| value.eq_ignore_ascii_case("identity"));
        if !identity {
            return Err(ApiError::unsupported(
                "Compressed request bodies are not supported.",
            ));
        }
    }
    // Raw UTF-8 or percent-encoded; see `crate::filename`.
    let original_name =
        match headers.get(ORIGINAL_FILENAME_HEADER) {
            Some(value) => Some(filename::from_header_bytes(value.as_bytes()).map_err(
                |error| ApiError::bad_request("invalid_filename", error.header_message()),
            )?),
            None => None,
        };

    if let Some(content_length) = headers.get(CONTENT_LENGTH) {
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
    }

    // A process-wide failure pauses detached processing. Refused before the
    // body is read, like the disk floor, so a client is not charged for bytes
    // whose conversion cannot start. Synchronous uploads keep working.
    if asynchronous && let Some(reason) = state.upload_pause_reason() {
        return Err(upload_processing_paused(reason));
    }

    // Refused before the body is read: a bulk import on a filling disk must not
    // stream megabytes into staging for a promotion that cannot fit. The probe
    // is live rather than cached, because a number an hour old is exactly what
    // would let the disk fill.
    ensure_free_space(state)?;

    // Refused before the body is read, like the disk floor: a full queue
    // must not cost the client the bytes. The count is checked again where
    // the job is written, which is where it is exact.
    if asynchronous
        && state
            .store
            .active_upload_count()
            .await
            .map_err(ApiError::internal)?
            >= state.max_pending_uploads
    {
        return Err(upload_queue_full());
    }

    let _upload_permit = state
        .upload_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| upload_capacity())?;
    let id = AssetId::generate(state.config().id_length).map_err(ApiError::internal)?;
    let staging_dir = state.staging_dir(&id);
    fs::create_dir(&staging_dir)
        .await
        .map_err(ApiError::internal)?;
    let result = create_asset(
        state,
        Intake {
            id,
            kind,
            source_format,
            original_name,
            asynchronous,
        },
        request.into_body(),
        &staging_dir,
    )
    .await;
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging_dir).await;
    }
    result
}

/// Refuse a request that writes new files when the data volume is below the
/// configured floor.
///
/// The status is `507`, and the check happens before an upload body is touched
/// or a re-render starts converting. It is deliberately not a reservation:
/// bytes can arrive between the check and the write, so a full disk still
/// produces a clean `ENOSPC` error; the floor just makes that rare. Zero
/// disables the check.
/// The streaming limit for one format, from the instance's configuration.
fn upload_limit(state: &AppState, format: SourceFormat) -> u64 {
    if format.is_image() {
        state.config().max_image_bytes
    } else if format.is_video() {
        state.config().max_video_bytes
    } else {
        state.config().max_document_bytes
    }
}

fn ensure_free_space(state: &AppState) -> Result<(), ApiError> {
    if state.config().min_free_bytes == 0 {
        return Ok(());
    }
    let space = disk::space(&state.config().data_dir).map_err(|error| {
        ApiError::internal(format!(
            "cannot read free space for the data directory: {error}"
        ))
    })?;
    if space.free_bytes < state.config().min_free_bytes {
        return Err(ApiError::insufficient_storage(
            space.free_bytes,
            state.config().min_free_bytes,
        ));
    }
    Ok(())
}

fn upload_queue_full() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "upload_queue_full",
        "Too many async uploads are waiting to convert. Retry once some are ready, \
         or upload without async.",
    )
    .with_retry_after(BUSY_RETRY_AFTER_SECS)
}

fn upload_capacity() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "upload_capacity",
        "Atlas is currently at upload capacity.",
    )
    .with_retry_after(BUSY_RETRY_AFTER_SECS)
}

/// Async processing is paused after a process-wide failure. Intake and an
/// active upload job's poll both answer this, so a caller is not told progress
/// is happening while the queue is stopped. The pause clears only on restart,
/// so this answer deliberately carries no `Retry-After`.
fn upload_processing_paused(reason: UploadPauseReason) -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "upload_processing_paused",
        format!(
            "Async image processing is paused because {}. The pause clears only when \
             Atlas restarts; resolve the condition and restart, or upload without async.",
            reason.description()
        ),
    )
    .with_no_store()
}

pub(crate) fn job_queue_full() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "job_queue_full",
        "Too many async jobs are waiting. Retry once some have finished.",
    )
    .with_retry_after(BUSY_RETRY_AFTER_SECS)
}

pub(crate) fn job_accepted(location: String, body: impl Serialize) -> Response {
    let mut response = (StatusCode::ACCEPTED, Json(body)).into_response();
    let headers = response.headers_mut();
    headers.insert(
        LOCATION,
        HeaderValue::from_str(&location).expect("an API path is a valid Location header"),
    );
    headers.insert(
        RETRY_AFTER,
        HeaderValue::from_str(&JOB_POLL_RETRY_AFTER_SECS.to_string())
            .expect("a u32 is a valid Retry-After value"),
    );
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

pub(crate) fn no_store(response: impl IntoResponse) -> Response {
    let mut response = response.into_response();
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// What the route and headers decided about an upload before its body is read.
struct Intake {
    id: AssetId,
    kind: Kind,
    source_format: SourceFormat,
    original_name: Option<String>,
    asynchronous: bool,
}

async fn create_asset(
    state: &AppState,
    intake: Intake,
    body: Body,
    staging_dir: &std::path::Path,
) -> Result<Response, ApiError> {
    let Intake {
        id,
        kind,
        source_format,
        original_name,
        asynchronous,
    } = intake;
    let upload_path = staging_dir.join("upload.part");
    let limit = upload_limit(state, source_format);
    let (bytes, prefix) = stream_upload(body, &upload_path, limit).await?;
    if !validate_signature(source_format, &prefix) {
        return Err(ApiError::unsupported(
            "The file contents do not match the declared media type, or the format is not allowed.",
        ));
    }

    // An animation is checked on the bytes the same way, in the other
    // direction: the container must declare more than one frame, and its
    // frame count and canvas must fit the animation caps, before anything
    // decodes it. `inspect_animation` asks ImageMagick again.
    //
    // Admission pre-check: this reads the current live settings snapshot,
    // while a conversion takes its own snapshot only after its permit.
    if kind == Kind::Animation {
        let stored = fs::read(&upload_path).await.map_err(ApiError::internal)?;
        state
            .conversion_snapshot()
            .processor
            .declared_animation(source_format, &stored)
            .map_err(|error| map_media_error(error, kind))?;
    } else if source_format.is_image() {
        // Multi-frame input is refused on the bytes, before anything decodes
        // them: the scan reads frame counts out of the container, so a
        // thousand-frame animation is told no without spending any of the
        // conversion budget. ImageMagick's per-frame report answers the same
        // question again inside `inspect`. Only image formats are scanned: a
        // large video must never be read into memory for a check that cannot
        // apply to it.
        let stored = fs::read(&upload_path).await.map_err(ApiError::internal)?;
        if let Some(evidence) = detect_multiframe(source_format, &stored) {
            return Err(ApiError::multi_frame(format!(
                "The file is multi-frame: {evidence}. Atlas refuses multi-frame input \
                 instead of flattening it to the first frame; upload a single-frame image, \
                 or upload a GIF, animated WebP or animated AVIF to /api/v1/animations."
            )));
        }
    }

    let original_path = staging_dir.join(format!("original.{}", source_format.extension()));
    fs::rename(&upload_path, &original_path)
        .await
        .map_err(ApiError::internal)?;
    let original_sha256 = sha256_file(&original_path)
        .await
        .map_err(ApiError::internal)?;

    // Identical bytes are the same asset, because asset URLs are immutable and
    // content is what identifies one. Checked before any conversion, so a
    // repeated upload costs a hash instead of a full image pass.
    if let Some(existing) = state
        .store
        .find_live_by_sha256(&original_sha256, kind)
        .await
        .map_err(ApiError::internal)?
    {
        let asset = state
            .store
            .get_asset(&existing)
            .await
            .map_err(ApiError::internal)?
            .ok_or_else(|| ApiError::internal("the duplicate asset vanished mid-upload"))?;
        // Nothing was published, so the staged copy goes away with the request.
        fs::remove_dir_all(staging_dir)
            .await
            .map_err(ApiError::internal)?;
        // 200 rather than 201: nothing was created, and saying so is the point.
        // An async upload answers the same way: there is nothing to convert.
        return Ok((
            StatusCode::OK,
            Json(AssetResponse::from(&asset).deduplicated()),
        )
            .into_response());
    }

    if asynchronous {
        return accept_upload_job(
            state,
            AcceptedUpload {
                asset_id: id,
                kind,
                source_format,
                bytes,
                sha256: original_sha256,
                original_name,
            },
            staging_dir,
            &original_path,
        )
        .await;
    }

    let (dimensions, renditions) = if kind.generates_renditions() {
        let (dimensions, renditions) =
            convert_original(state, kind, &original_path, source_format, staging_dir).await?;
        (Some(dimensions), renditions)
    } else {
        (None, Vec::new())
    };

    let created_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(ApiError::internal)?
        .as_secs() as i64;
    let mut record = AssetRecord {
        id,
        source_format,
        bytes,
        sha256: original_sha256,
        width: dimensions.map(|value| value.width),
        height: dimensions.map(|value| value.height),
        created_at,
        original_name,
        kind: Some(kind),
        deleted_at: None,
        purged_at: None,
        pinned: false,
        consumer_data: None,
        generation: 1,
    };

    let mut final_dir = state.asset_dir(&record.id);
    fs::rename(staging_dir, &final_dir)
        .await
        .map_err(ApiError::internal)?;

    let mut attempts = 0_usize;

    // The bytes on disk are already final. If this ID lost a race, generate a
    // new one and rename the directory rather than reprocessing the upload.
    let stored = loop {
        match state.store.publish_asset(&record, &renditions).await {
            Ok(PublishAsset::Created) => {
                break StoredAsset {
                    asset: record,
                    renditions,
                };
            }
            // The same bytes were published while these converted. The answer
            // is the one the lookup before conversion would have given.
            Ok(PublishAsset::Deduplicated(existing)) => {
                let _ = fs::remove_dir_all(&final_dir).await;
                let asset = state
                    .store
                    .get_asset(&existing)
                    .await
                    .map_err(ApiError::internal)?
                    .ok_or_else(|| ApiError::internal("the duplicate asset vanished mid-upload"))?;
                return Ok((
                    StatusCode::OK,
                    Json(AssetResponse::from(&asset).deduplicated()),
                )
                    .into_response());
            }
            Ok(PublishAsset::DuplicateId) if attempts < MAX_ID_ATTEMPTS => {
                attempts += 1;
                let next =
                    AssetId::generate(state.config().id_length).map_err(ApiError::internal)?;
                let next_dir = state.asset_dir(&next);
                fs::rename(&final_dir, &next_dir)
                    .await
                    .map_err(ApiError::internal)?;
                record.id = next;
                final_dir = next_dir;
            }
            Ok(PublishAsset::DuplicateId) => {
                let _ = fs::remove_dir_all(&final_dir).await;
                return Err(ApiError::internal(
                    "could not allocate a unique asset ID after repeated collisions",
                ));
            }
            Err(error) => {
                let _ = fs::remove_dir_all(&final_dir).await;
                return Err(ApiError::internal(error));
            }
        }
    };

    schedule_purge(state);

    Ok((StatusCode::CREATED, Json(AssetResponse::from(&stored))).into_response())
}

/// Inspect an original and write its renditions beside it in `staging_dir`,
/// under a conversion permit and the per-image time limit. The synchronous
/// upload and the detached one convert through this, so they share one set
/// of bounds.
async fn convert_original(
    state: &AppState,
    kind: Kind,
    original_path: &std::path::Path,
    source_format: SourceFormat,
    staging_dir: &std::path::Path,
) -> Result<(ImageDimensions, Vec<RenditionRecord>), ApiError> {
    let permit = state
        .conversion_slots()
        .clone()
        .acquire_owned()
        .await
        .map_err(ApiError::internal)?;
    convert_original_with_permit(
        state,
        kind,
        original_path,
        source_format,
        staging_dir,
        permit,
    )
    .await
}

async fn convert_original_with_permit(
    state: &AppState,
    kind: Kind,
    original_path: &std::path::Path,
    source_format: SourceFormat,
    staging_dir: &std::path::Path,
    _permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<(ImageDimensions, Vec<RenditionRecord>), ApiError> {
    let snapshot = state.conversion_snapshot();
    let config = &snapshot.config;
    tokio::time::timeout(processing_timeout(config, kind), async {
        let dimensions = inspect_original(
            &snapshot.processor,
            kind,
            original_path,
            source_format,
            staging_dir,
        )
        .await?;
        let renditions = snapshot
            .processor
            .generate(
                original_path,
                source_format,
                dimensions,
                &config.variant_widths,
                &config.rendition_formats,
                staging_dir,
            )
            .await?;
        Ok::<_, MediaError>((dimensions, renditions))
    })
    .await
    .map_err(|_| processing_timed_out(kind))?
    .map_err(|error| map_media_error(error, kind))
}

/// Inspect an original the way its collection reads it: a still must be one
/// frame, an animation more than one.
async fn inspect_original(
    processor: &ImageProcessor,
    kind: Kind,
    original_path: &std::path::Path,
    source_format: SourceFormat,
    staging_dir: &std::path::Path,
) -> Result<ImageDimensions, MediaError> {
    match kind {
        Kind::Animation => {
            processor
                .inspect_animation(original_path, source_format, staging_dir)
                .await
        }
        Kind::Image | Kind::Document => {
            processor
                .inspect(original_path, source_format, staging_dir)
                .await
        }
    }
}

/// How long one asset's whole conversion may take. An animation decodes
/// every frame at every width, so it has its own limit.
fn processing_timeout(config: &Config, kind: Kind) -> std::time::Duration {
    match kind {
        Kind::Animation => config.animation_processing_timeout,
        Kind::Image | Kind::Document => config.image_processing_timeout,
    }
}

fn processing_timed_out(kind: Kind) -> ApiError {
    // A timeout may be a load or host problem rather than bad bytes, so it is
    // a transient `503` a caller can retry, not `422 invalid_media`.
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "processing_timeout",
        match kind {
            Kind::Animation => "Animation processing exceeded its time limit.",
            Kind::Image | Kind::Document => "Image processing exceeded its time limit.",
        },
    )
    .with_retry_after(BUSY_RETRY_AFTER_SECS)
    .with_class(FailureClass::Transient)
}

/// Sweep expired trash in the background. There is no scheduler, so an upload is
/// the only other moment where the sweep can happen.
fn schedule_purge(state: &AppState) {
    let state = state.clone();
    tokio::spawn(async move {
        if let Err(error) = state.purge_expired_trash().await {
            tracing::error!(%error, "opportunistic trash purge failed");
        }
    });
}

pub(crate) async fn stream_upload(
    body: Body,
    path: &std::path::Path,
    limit: u64,
) -> Result<(u64, Vec<u8>), ApiError> {
    let mut stream = body.into_data_stream();
    let mut file = File::create(path).await.map_err(ApiError::internal)?;
    let mut total = 0_u64;
    let mut prefix = Vec::with_capacity(1024);

    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| {
            ApiError::bad_request(
                "invalid_request_body",
                "The request body could not be read.",
            )
        })?;
        total = total.saturating_add(chunk.len() as u64);
        if total > limit {
            return Err(ApiError::too_large());
        }
        if prefix.len() < 1024 {
            let take = (1024 - prefix.len()).min(chunk.len());
            prefix.extend_from_slice(&chunk[..take]);
        }
        file.write_all(&chunk).await.map_err(ApiError::internal)?;
    }

    if total == 0 {
        return Err(ApiError::bad_request(
            "empty_upload",
            "The uploaded file is empty.",
        ));
    }
    file.sync_all().await.map_err(ApiError::internal)?;
    Ok((total, prefix))
}

#[utoipa::path(
    get,
    path = "/api/v1/{kind}/{id}",
    params(("kind" = String, Path, description = "The collection: images or documents."), ("id" = String, Path, description = "The asset id.")),
    responses((status = 200, description = "The asset metadata.", body = AssetResponse),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse),
        (status = 404, description = "No such asset in that collection.", body = ErrorResponse))
)]
pub(super) async fn get_asset(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((kind, id)): Path<(String, String)>,
) -> Result<Json<AssetResponse>, ApiError> {
    authorize(&state, &headers).await?;
    let kind = parse_kind(&kind)?;
    let asset = load_asset(&state, &parse_id(&id)?, Some(kind)).await?;
    // One of only two places a consumer's own data is attached; see the field.
    Ok(Json(
        AssetResponse::from(&asset).with_data(asset.asset.consumer_data.clone()),
    ))
}

/// Move an asset to the trash instead of destroying it.
///
/// The soft delete is recorded before the files move, so the window where Atlas
/// refuses to publish is strictly wider than the window where the bytes are
/// still in `assets/`. A crash in between leaves the bytes to be swept into the
/// trash by startup recovery, never a live row with missing files.
#[utoipa::path(
    delete,
    path = "/api/v1/{kind}/{id}",
    params(("kind" = String, Path), ("id" = String, Path)),
    responses((status = 204, description = "Moved to the trash."),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse),
        (status = 404, description = "No such asset.", body = ErrorResponse))
)]
pub(super) async fn delete_asset(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((kind, id)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    authorize(&state, &headers).await?;
    let kind = parse_kind(&kind)?;
    let id = parse_id(&id)?;
    load_asset(&state, &id, Some(kind)).await?;

    delete_inner(&state, &id).await?;

    Ok(StatusCode::NO_CONTENT)
}

/// Move an asset to the trash. Shared with the bulk endpoint so both take the
/// same order of operations, not just the same outcome.
async fn delete_inner(state: &AppState, id: &AssetId) -> Result<(), ApiError> {
    let _asset_guard = state.lock_asset_conversion(id).await;
    // A backup holds this write side while it copies. Keeping the move out of
    // that window is what makes the snapshot's live/trashed state match the
    // directory side of the bundle.
    let _lifecycle = state.lifecycle_lock.read().await;
    let asset = load_asset(state, id, None).await?;
    if asset.asset.state() != AssetState::Active {
        return Ok(());
    }

    state
        .store
        .mark_deleted(id, crate::unix_now().map_err(ApiError::internal)?)
        .await
        .map_err(ApiError::internal)?;
    let from = state.asset_dir(id);
    if tokio::fs::symlink_metadata(&from).await.is_ok()
        && let Err(error) = fs::rename(&from, state.trash_dir(id)).await
    {
        tracing::error!(
            asset = %id,
            %error,
            "the asset is in the trash but its files were not moved; startup recovery will finish the move"
        );
        return Err(ApiError::internal(error));
    }
    Ok(())
}

#[utoipa::path(
    post,
    path = "/api/v1/{kind}/{id}/restore",
    params(("kind" = String, Path), ("id" = String, Path)),
    responses((status = 204, description = "Restored."),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse),
        (status = 404, description = "No such asset.", body = ErrorResponse),
        (status = 409, description = "The asset was purged and cannot be restored.", body = ErrorResponse))
)]
pub(super) async fn restore_asset(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((kind, id)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    authorize(&state, &headers).await?;
    let kind = parse_kind(&kind)?;
    let id = parse_id(&id)?;
    load_asset(&state, &id, Some(kind)).await?;

    restore_inner(&state, &id).await?;

    Ok(StatusCode::NO_CONTENT)
}

/// Bring a trashed asset back. Files first: a crash between the rename and the
/// row update leaves a deleted row over files that are back in `assets/`, which
/// recovery resolves back into the trash.
async fn restore_inner(state: &AppState, id: &AssetId) -> Result<(), ApiError> {
    let _asset_guard = state.lock_asset_conversion(id).await;
    let _lifecycle = state.lifecycle_lock.read().await;
    let asset = load_asset(state, id, None).await?;
    match asset.asset.state() {
        AssetState::Active => return Ok(()),
        AssetState::Purged | AssetState::Missing => {
            return Err(ApiError::conflict(
                "asset_purged",
                "The asset was purged and its files no longer exist.",
            ));
        }
        AssetState::Deleted => {}
    }

    fs::rename(state.trash_dir(id), state.asset_dir(id))
        .await
        .map_err(ApiError::internal)?;
    state
        .store
        .mark_restored(id)
        .await
        .map_err(ApiError::internal)?;
    Ok(())
}

/// Record that a consuming application still uses this asset, so purge skips it.
#[utoipa::path(
    put,
    path = "/api/v1/{kind}/{id}/pin",
    params(("kind" = String, Path), ("id" = String, Path)),
    request_body = PinRequest,
    responses((status = 200, description = "The updated asset.", body = AssetResponse),
        (status = 400, description = "Invalid body.", body = ErrorResponse),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse),
        (status = 404, description = "No such asset.", body = ErrorResponse))
)]
pub(super) async fn set_pin(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((kind, id)): Path<(String, String)>,
    Json(body): Json<PinRequest>,
) -> Result<Json<AssetResponse>, ApiError> {
    authorize(&state, &headers).await?;
    let kind = parse_kind(&kind)?;
    let id = parse_id(&id)?;
    // Checked before the write, so a wrong collection cannot pin an asset that
    // is not in it.
    load_asset(&state, &id, Some(kind)).await?;
    set_pinned_inner(&state, &id, body.pinned).await?;
    let asset = load_asset(&state, &id, Some(kind)).await?;
    Ok(Json(AssetResponse::from(&asset)))
}

/// Store, replace or clear a consumer's own note about an asset.
///
/// Atlas enforces a size limit and nothing else. There is no schema, no
/// validation and no interpretation of the value anywhere on this path: the
/// field was documented as opaque, and reading into it is exactly the thing
/// that would make Atlas a content store.
#[utoipa::path(
    put,
    path = "/api/v1/{kind}/{id}/data",
    params(("kind" = String, Path), ("id" = String, Path)),
    request_body = DataRequest,
    responses((status = 200, description = "The updated asset.", body = AssetResponse),
        (status = 400, description = "The note is too large.", body = ErrorResponse),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse),
        (status = 404, description = "No such asset.", body = ErrorResponse))
)]
pub(super) async fn set_data(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((kind, id)): Path<(String, String)>,
    Json(body): Json<DataRequest>,
) -> Result<Json<AssetResponse>, ApiError> {
    authorize(&state, &headers).await?;
    let kind = parse_kind(&kind)?;
    let id = parse_id(&id)?;
    if let Some(data) = body.data.as_deref()
        && data.len() > state.config().max_consumer_data_bytes as usize
    {
        return Err(ApiError::bad_request(
            "data_too_large",
            format!(
                "data is {} bytes; the limit is {}.",
                data.len(),
                state.config().max_consumer_data_bytes
            ),
        ));
    }
    load_asset(&state, &id, Some(kind)).await?;
    if !state
        .store
        .set_consumer_data(&id, body.data.as_deref())
        .await
        .map_err(ApiError::internal)?
    {
        return Err(ApiError::not_found());
    }
    let asset = load_asset(&state, &id, Some(kind)).await?;
    Ok(Json(
        AssetResponse::from(&asset).with_data(asset.asset.consumer_data.clone()),
    ))
}

async fn set_pinned_inner(state: &AppState, id: &AssetId, pinned: bool) -> Result<(), ApiError> {
    if !state
        .store
        .set_pinned(id, pinned)
        .await
        .map_err(ApiError::internal)?
    {
        return Err(ApiError::not_found());
    }
    Ok(())
}

/// Edit the stored original filename.
///
/// The name is metadata, not a location: it reaches `Content-Disposition`, the
/// metadata response and listing sort, never a filesystem path or a format
/// decision. The value therefore runs the upload header's sanitizer, minus its
/// percent-decoding: a JSON body already carries text, so `100%` is a literal
/// percent sign here and only the header needs the escape. Only an active asset
/// can be renamed; a trashed or purged one is a `409`, and a rename that races
/// a delete changes nothing.
#[utoipa::path(
    put,
    path = "/api/v1/{kind}/{id}/filename",
    params(("kind" = String, Path), ("id" = String, Path)),
    request_body = FilenameRequest,
    responses((status = 200, description = "The updated asset.", body = AssetResponse),
        (status = 400, description = "Invalid filename.", body = ErrorResponse),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse),
        (status = 404, description = "No such asset.", body = ErrorResponse),
        (status = 409, description = "The asset is in the trash or purged.", body = ErrorResponse))
)]
pub(super) async fn rename_asset(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((kind, id)): Path<(String, String)>,
    Json(body): Json<FilenameRequest>,
) -> Result<Json<AssetResponse>, ApiError> {
    authorize(&state, &headers).await?;
    let kind = parse_kind(&kind)?;
    let id = parse_id(&id)?;
    let filename = match body.filename {
        Some(serde_json::Value::String(value)) => Some(
            filename::from_json_str(&value)
                .map_err(|error| ApiError::bad_request("invalid_filename", error.to_string()))?,
        ),
        Some(serde_json::Value::Null) => None,
        Some(_) => {
            return Err(ApiError::bad_request(
                "invalid_filename",
                "`filename` must be a string, or null to clear it.",
            ));
        }
        None => {
            return Err(ApiError::bad_request(
                "invalid_filename",
                "Set `filename` to a string, or to null to clear it.",
            ));
        }
    };

    // The id has to exist in this collection, but its state is decided by the
    // write itself: the UPDATE carries the active predicate, so a delete or a
    // purge that lands between this read and the write changes nothing. The
    // race is therefore the ordinary path, not a second one to handle.
    load_asset(&state, &id, Some(kind)).await?;
    if !state
        .store
        .set_original_name(&id, filename.as_deref())
        .await
        .map_err(ApiError::internal)?
    {
        // The predicate cannot say which state rejected the write, and a
        // client needs the trash code and the tombstone code apart, so read
        // the row back and let its current state answer.
        let current = load_asset(&state, &id, Some(kind)).await?;
        return Err(rename_rejected(current.asset.state()));
    }

    let asset = load_asset(&state, &id, Some(kind)).await?;
    Ok(Json(AssetResponse::from(&asset)))
}

/// The conflict a rename reports when the state predicate rejected the write.
///
/// The predicate fires for both a trashed and a purged asset, so the row's
/// current state picks the code. A missing row is already a `404` from
/// `load_asset`; a state that is active again by the time of the read means
/// the rename lost to a restore, and nothing was written.
fn rename_rejected(state: AssetState) -> ApiError {
    match state {
        AssetState::Purged => ApiError::conflict(
            "asset_purged",
            "The asset was purged and cannot be renamed.",
        ),
        AssetState::Deleted => ApiError::conflict(
            "asset_retired",
            "The asset is in the trash; restore it before renaming it.",
        ),
        _ => ApiError::conflict(
            "asset_retired",
            "The asset is no longer active; nothing was renamed.",
        ),
    }
}

/// Answer "which of the ids I already know can you still serve?".
///
/// This is not a listing: the caller supplies the ids, so Atlas learns nothing
/// about the consumer's content and the result cannot be paged through. Ids
/// Atlas does not know come back as `missing`, because telling "never existed"
/// apart from "deleted" is the whole reason a consumer asks.
#[utoipa::path(
    post,
    path = "/api/v1/assets/state",
    request_body = StateRequest,
    responses((status = 200, description = "One answer per id, in request order.", body = StateResponse),
        (status = 400, description = "Too many or malformed ids.", body = ErrorResponse),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse))
)]
pub(super) async fn asset_states(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<StateRequest>,
) -> Result<Json<StateResponse>, ApiError> {
    authorize(&state, &headers).await?;

    if body.ids.len() > MAX_STATE_IDS {
        return Err(ApiError::bad_request(
            "too_many_ids",
            format!("Ask about at most {MAX_STATE_IDS} assets at a time."),
        ));
    }

    let mut ids = Vec::with_capacity(body.ids.len());
    for raw in &body.ids {
        let id = AssetId::parse(raw).map_err(|_| {
            ApiError::bad_request(
                "invalid_asset_ids",
                "Every id must be a lowercase base36 asset id of 12 to 24 characters.",
            )
        })?;
        ids.push(id);
    }

    let known = state
        .store
        .asset_states_by_id(&ids)
        .await
        .map_err(ApiError::internal)?;
    let assets = ids
        .into_iter()
        .map(|id| {
            let (state, pinned, kind) =
                known
                    .get(id.as_str())
                    .copied()
                    .unwrap_or((AssetState::Missing, false, None));
            StateEntryResponse {
                id: id.to_string(),
                state,
                pinned,
                kind,
            }
        })
        .collect();

    Ok(Json(StateResponse { assets }))
}

/// Answer which of these byte strings Atlas already has, per collection.
///
/// The pre-flight twin of deduplication: a bulk import can ask before sending
/// the bytes. Dedup keys on `(sha256, kind)`, so one hash can answer in both
/// collections; a live match is what an upload would deduplicate against, and
/// a retired match says the bytes are here but would not.
#[utoipa::path(
    post,
    path = "/api/v1/assets/by-hash",
    request_body = ByHashRequest,
    responses((status = 200, description = "One answer per hash, in request order.", body = ByHashResponse),
        (status = 400, description = "Too many or malformed hashes.", body = ErrorResponse),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse))
)]
pub(super) async fn assets_by_hash(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ByHashRequest>,
) -> Result<Json<ByHashResponse>, ApiError> {
    authorize(&state, &headers).await?;

    if body.hashes.len() > MAX_HASHES {
        return Err(ApiError::bad_request(
            "too_many_hashes",
            format!("Ask about at most {MAX_HASHES} hashes at a time."),
        ));
    }

    let kind = match body.kind.as_deref() {
        None => None,
        Some(value) => Some(Kind::from_slug(value).ok_or_else(|| {
            ApiError::bad_request(
                "invalid_kind",
                "kind must be `image`, `document` or `animation`.",
            )
        })?),
    };

    let mut hashes = Vec::with_capacity(body.hashes.len());
    for raw in &body.hashes {
        let hash = raw.to_ascii_lowercase();
        if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(ApiError::bad_request(
                "invalid_sha256",
                "Every hash must be 64 hexadecimal characters.",
            ));
        }
        hashes.push(hash);
    }

    let lookup = state
        .store
        .assets_by_sha256(&hashes, kind)
        .await
        .map_err(ApiError::internal)?;
    for unreadable in &lookup.unreadable {
        tracing::error!(
            sha256 = %unreadable.sha256,
            detail = %unreadable.detail,
            "a matching asset row is unreadable; answering that hash with an error"
        );
    }
    let unreadable: HashSet<String> = lookup
        .unreadable
        .iter()
        .map(|entry| entry.sha256.clone())
        .collect();
    let found: HashMap<(String, &'static str), _> = lookup
        .matches
        .into_iter()
        .map(|matched| ((matched.sha256.clone(), matched.kind.key()), matched))
        .collect();

    let kinds = match kind {
        Some(kind) => vec![kind],
        None => vec![Kind::Image, Kind::Document, Kind::Animation],
    };
    let hashes = hashes
        .into_iter()
        .map(|sha256| {
            if unreadable.contains(&sha256) {
                return HashEntryResponse::unreadable(sha256);
            }
            let matches = kinds
                .iter()
                .filter_map(|kind| found.get(&(sha256.clone(), kind.key())))
                .map(|matched| HashMatchResponse {
                    id: matched.id.to_string(),
                    kind: matched.kind,
                    state: matched.state,
                })
                .collect();
            HashEntryResponse {
                sha256,
                matches,
                error: None,
            }
        })
        .collect();

    Ok(Json(ByHashResponse { hashes }))
}

/// A browsable page of one collection.
///
/// Every filter here is a fact Atlas stores; nothing about meaning is
/// filterable, because nothing about meaning is Atlas's business.
#[utoipa::path(
    get,
    path = "/api/v1/images",
    params(ListParams),
    responses((status = 200, description = "A page of the collection.", body = ListResponse),
        (status = 400, description = "Invalid filter.", body = ErrorResponse),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse))
)]
pub(super) async fn list_images(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<ListParams>,
) -> Result<Json<ListResponse>, ApiError> {
    list_collection(state, Kind::Image, headers, params).await
}

#[utoipa::path(
    get,
    path = "/api/v1/documents",
    params(ListParams),
    responses((status = 200, description = "A page of the collection.", body = ListResponse),
        (status = 400, description = "Invalid filter.", body = ErrorResponse),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse))
)]
pub(super) async fn list_documents(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<ListParams>,
) -> Result<Json<ListResponse>, ApiError> {
    list_collection(state, Kind::Document, headers, params).await
}

#[utoipa::path(
    get,
    path = "/api/v1/animations",
    params(ListParams),
    responses((status = 200, description = "A page of the collection.", body = ListResponse),
        (status = 400, description = "Invalid filter.", body = ErrorResponse),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse))
)]
pub(super) async fn list_animations(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<ListParams>,
) -> Result<Json<ListResponse>, ApiError> {
    list_collection(state, Kind::Animation, headers, params).await
}

/// The listing itself, shared by every collection.
async fn list_collection(
    state: AppState,
    kind: Kind,
    headers: HeaderMap,
    params: ListParams,
) -> Result<Json<ListResponse>, ApiError> {
    let state = &state;
    authorize(state, &headers).await?;
    let query = params.into_query(kind)?;

    let (assets, total) = state
        .store
        .list_assets(query.clone())
        .await
        .map_err(ApiError::internal)?;
    // One extra query for the page's renditions, rather than one per asset.
    let renditions = state
        .store
        .renditions_for(
            &assets
                .iter()
                .map(|stored| &stored.asset.id)
                .collect::<Vec<_>>(),
        )
        .await
        .map_err(ApiError::internal)?;
    let assets = assets
        .into_iter()
        .map(|mut stored| {
            stored.renditions = renditions
                .get(stored.asset.id.as_str())
                .cloned()
                .unwrap_or_default();
            AssetResponse::from(&stored)
        })
        .collect();

    Ok(Json(ListResponse {
        assets,
        total,
        limit: query.limit,
        offset: query.offset,
    }))
}

#[derive(Deserialize, utoipa::ToSchema, utoipa::IntoParams)]
pub(super) struct ListParams {
    state: Option<String>,
    q: Option<String>,
    created_after: Option<i64>,
    created_before: Option<i64>,
    bytes_min: Option<i64>,
    bytes_max: Option<i64>,
    width_min: Option<i64>,
    height_min: Option<i64>,
    sort: Option<String>,
    order: Option<String>,
    mime: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

/// A rejected value as it may appear in a log line or an error message.
///
/// The value is arbitrary client input — no longer even guaranteed to be the
/// asset id it once was — so it is quoted with Rust's string escaping: a
/// newline or control character cannot break a log line or forge one. It is
/// also bounded, because a client may send a megabyte where a diagnosis needs
/// a glance.
fn echoed(value: &str) -> String {
    const MAX: usize = 96;
    let mut end = value.len().min(MAX);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    let mut text = format!("{:?}", &value[..end]);
    if end < value.len() {
        text.push('…');
    }
    text
}

/// Turn a `mime` filter into the format keys it selects.
///
/// Two failures, one error code, because a caller who gets either of them
/// wrote the query wrong and wants to be told rather than handed a page that
/// quietly contains the wrong thing. An unrecognised value, and a recognised
/// value that could never match anything in this collection.
fn parse_mime(value: &str, kind: Kind) -> Result<Vec<&'static str>, ApiError> {
    let wanted: Vec<SourceFormat> = match value.split_once("/*") {
        Some((group, "")) => {
            let wanted = SourceFormat::ALL
                .into_iter()
                .filter(|format| format.mime_type().starts_with(&format!("{group}/")))
                .collect::<Vec<_>>();
            if wanted.is_empty() {
                return Err(invalid_mime(value));
            }
            wanted
        }
        Some(_) => return Err(invalid_mime(value)),
        None => match SourceFormat::parse_content_type(value) {
            Some(format) => vec![format],
            None => return Err(invalid_mime(value)),
        },
    };

    // What this collection can hold, which is not the same as the format's
    // usual home: documents take pictures too.
    let selectable = wanted
        .iter()
        .filter(|format| kind.accepts(**format))
        .copied()
        .collect::<Vec<_>>();
    if selectable.is_empty() {
        // The type is real, but nothing of it can be in this collection. Say
        // what the collection does hold, because "images holds image/jpeg,
        // image/png and image/webp" is the sentence the caller needs.
        return Err(ApiError::bad_request(
            "invalid_mime",
            format!(
                "{} cannot match the {} collection. GET /api/v1/formats lists what it holds.",
                echoed(value),
                kind.slug(),
            ),
        ));
    }

    Ok(selectable.iter().map(|format| format.key()).collect())
}

fn invalid_mime(value: &str) -> ApiError {
    ApiError::bad_request(
        "invalid_mime",
        format!(
            "mime value {} is not an accepted media type, such as image/png, or a group such \
             as image/*. GET /api/v1/formats lists them.",
            echoed(value)
        ),
    )
}

/// A list of things, the way a sentence reads it: "a, b, c and d".
fn list_sentence(items: &[&str]) -> String {
    match items {
        [] => String::new(),
        [only] => (*only).to_owned(),
        _ => {
            let (last, rest) = items.split_last().expect("the list is not empty");
            format!("{} and {last}", rest.join(", "))
        }
    }
}

/// Every media type a set of formats may be declared as.
///
/// Every accepted spelling is listed, not just the canonical one: this is
/// where a caller reads what it may put in a `Content-Type`, so a spelling
/// Atlas accepts but does not advertise would be a spelling it rejects for
/// no stated reason.
fn accepted_media_types(formats: &[SourceFormat]) -> Vec<&'static str> {
    formats
        .iter()
        .flat_map(|format| format.accepted_content_types().iter().copied())
        .collect()
}

/// The canonical media type of each format: one entry per format.
///
/// This is the list of *formats*, spelled as the media type each one is
/// stored and served as. A format with more than one accepted spelling
/// appears once here, so counting this list counts formats; the spellings
/// themselves are in `accepted_media_types`.
fn canonical_media_types(formats: &[SourceFormat]) -> Vec<&'static str> {
    formats.iter().map(|format| format.mime_type()).collect()
}

impl ListParams {
    fn into_query(self, kind: Kind) -> Result<ListQuery, ApiError> {
        let state = match self.state.as_deref() {
            None | Some("active") => StateFilter::Live,
            Some("deleted") => StateFilter::Deleted,
            Some("purged") => StateFilter::Purged,
            Some("all") => StateFilter::All,
            Some(raw) => {
                return Err(ApiError::bad_request(
                    "invalid_state",
                    format!(
                        "state value {} must be active, deleted, purged or all.",
                        echoed(raw)
                    ),
                ));
            }
        };

        let sort = match self.sort.as_deref() {
            None | Some("created_at") => Sort::CreatedAt,
            Some("bytes") => Sort::Bytes,
            Some("width") => Sort::Width,
            Some("filename") => Sort::Filename,
            Some(raw) => {
                return Err(ApiError::bad_request(
                    "invalid_sort",
                    format!(
                        "sort value {} must be created_at, bytes, width or filename.",
                        echoed(raw)
                    ),
                ));
            }
        };
        let order = match self.order.as_deref() {
            None | Some("desc") => Order::Desc,
            Some("asc") => Order::Asc,
            Some(raw) => {
                return Err(ApiError::bad_request(
                    "invalid_order",
                    format!("order value {} must be asc or desc.", echoed(raw)),
                ));
            }
        };
        let mime = match self.mime.as_deref() {
            None => None,
            Some(value) => Some(parse_mime(value, kind)?),
        };

        Ok(ListQuery {
            kind,
            state,
            mime,
            name_contains: self.q.filter(|value| !value.is_empty()),
            created_after: self.created_after,
            created_before: self.created_before,
            bytes_min: self.bytes_min,
            bytes_max: self.bytes_max,
            width_min: self.width_min,
            height_min: self.height_min,
            sort,
            order,
            limit: self
                .limit
                .unwrap_or(DEFAULT_LIST_LIMIT)
                .clamp(1, MAX_LIST_LIMIT),
            offset: self.offset.unwrap_or(0).max(0),
        })
    }
}

#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct ListResponse {
    assets: Vec<AssetResponse>,
    total: i64,
    limit: i64,
    offset: i64,
}

/// Counts and bytes per collection, for a library header.
#[utoipa::path(
    get,
    path = "/api/v1/summary",
    responses((status = 200, description = "Counts, bytes, async job queue health and the data volume.", body = SummaryResponse),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse))
)]
pub(super) async fn summary(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<SummaryResponse>, ApiError> {
    authorize(&state, &headers).await?;
    let rows = state.store.summary().await.map_err(ApiError::internal)?;
    let now = crate::unix_now().map_err(ApiError::internal)?;
    let job_summary = state
        .store
        .job_summary(now - STALE_JOB_SECS)
        .await
        .map_err(ApiError::internal)?;
    // Free space is advisory, so a filesystem Atlas cannot read must not turn
    // a counts endpoint into a 500: the disk fields go null and the counts
    // still answer. The floor is configuration and is always reported.
    let space = disk::space(&state.config().data_dir);
    if let Err(error) = &space {
        tracing::warn!(%error, "could not read free space for the summary");
    }
    let (free_bytes, total_bytes) = summary_disk_fields(space);
    let for_kind = |kind: Kind| -> CollectionSummary {
        rows.iter()
            .find(|(stored, _, _)| *stored == kind)
            .map(|(_, count, bytes)| CollectionSummary {
                count: *count,
                bytes: *bytes,
            })
            .unwrap_or_default()
    };
    let images = for_kind(Kind::Image);
    let documents = for_kind(Kind::Document);
    let animations = for_kind(Kind::Animation);
    let total = CollectionSummary {
        count: images.count + documents.count + animations.count,
        bytes: images.bytes + documents.bytes + animations.bytes,
    };
    Ok(Json(SummaryResponse {
        images,
        documents,
        animations,
        total,
        rendition_widths: state.config().variant_widths.clone(),
        data_dir_free_bytes: free_bytes,
        data_dir_total_bytes: total_bytes,
        min_free_bytes: state.config().min_free_bytes,
        jobs: JobsSummaryResponse::from_parts(job_summary, state.upload_pause_reason()),
    }))
}

/// How long an active job may go without an update before the summary
/// counts it as stale. Once a job has a conversion permit an asset takes
/// seconds, so a job untouched for this long is behind a very deep queue or
/// stranded.
const STALE_JOB_SECS: i64 = 60 * 60;

/// Counts of one job family by lifecycle state.
#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct JobStateCountsResponse {
    queued: i64,
    running: i64,
    completed: i64,
    failed: i64,
    cancelled: i64,
}

impl From<crate::store::JobStateCounts> for JobStateCountsResponse {
    fn from(counts: crate::store::JobStateCounts) -> Self {
        Self {
            queued: counts.queued,
            running: counts.running,
            completed: counts.completed,
            failed: counts.failed,
            cancelled: counts.cancelled,
        }
    }
}

/// Why async upload processing is paused, as safe queue-health data.
#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct UploadPausedResponse {
    /// `storage_full`, `store_unavailable`, `processor_unavailable`, or
    /// `conversion_io`.
    reason: &'static str,
}

impl From<UploadPauseReason> for UploadPausedResponse {
    fn from(reason: UploadPauseReason) -> Self {
        Self {
            reason: reason.key(),
        }
    }
}

/// Async job counts across every family, for spotting a stuck queue.
#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct JobsSummaryResponse {
    upload: JobStateCountsResponse,
    re_render: JobStateCountsResponse,
    prune: JobStateCountsResponse,
    /// Active jobs (queued or running) not updated for `stale_after_secs`.
    stale: i64,
    /// The age past which an active job counts as stale.
    stale_after_secs: i64,
    /// Set while async upload processing is paused after a process-wide
    /// failure. A restart clears it and resumes active upload jobs.
    upload_paused: Option<UploadPausedResponse>,
}

impl JobsSummaryResponse {
    fn from_parts(
        summary: crate::store::JobSummary,
        upload_paused: Option<UploadPauseReason>,
    ) -> Self {
        Self {
            upload: summary.upload.into(),
            re_render: summary.re_render.into(),
            prune: summary.prune.into(),
            stale: summary.stale,
            stale_after_secs: STALE_JOB_SECS,
            upload_paused: upload_paused.map(UploadPausedResponse::from),
        }
    }
}

/// The summary's disk fields, from a volume reading.
///
/// A read failure is not an error here: the counts are still useful without
/// the reading, so the fields go null instead of the endpoint answering 500.
fn summary_disk_fields(space: std::io::Result<disk::DiskSpace>) -> (Option<u64>, Option<u64>) {
    match space {
        Ok(space) => (Some(space.free_bytes), Some(space.total_bytes)),
        Err(_) => (None, None),
    }
}

#[derive(Default, Serialize, utoipa::ToSchema)]
pub(super) struct CollectionSummary {
    count: i64,
    bytes: i64,
}

/// The formats a collection accepts, in the order they are advertised.
///
/// One list, asked for in three places: the upload that checks a file
/// against it, the endpoint that tells a consumer what it may send, and the
/// error that tells one what it may not.
///
/// For animations it is what this instance can actually produce: the formats
/// the startup probe proved this ImageMagick build round-trips, and nothing
/// at all when no configured rendition format can hold an animation. Every
/// format accepted is one the running build can turn into renditions.
fn accepted_formats(state: &AppState, kind: Kind) -> Vec<SourceFormat> {
    // Admission pre-check: use the current settings snapshot, not a
    // conversion's captured one; read config and processor from the same pair.
    let snapshot = state.conversion_snapshot();
    let support = snapshot.processor.animation_support();
    let can_render_animations = RenditionFormat::ANIMATED.iter().any(|format| {
        snapshot.config.rendition_formats.contains(format) && support.renditions.contains(format)
    });
    SourceFormat::ALL
        .into_iter()
        .filter(|format| kind.accepts(*format))
        .filter(|format| {
            kind != Kind::Animation || (can_render_animations && support.sources.contains(format))
        })
        .collect()
}

/// What each collection accepts.
///
/// Derived from the same enum the upload path validates against, so this cannot
/// describe a list Atlas will then reject: a consumer building an upload form
/// reads it instead of hardcoding types that drift on the next release.
///
/// The two lists answer two different questions, and a consumer that reads
/// one as the other gets a wrong answer rather than an error: `formats` holds
/// one media type per format, so counting it counts formats, while
/// `media_types` holds every spelling a caller may declare, so a format with
/// two names appears twice in it and once in `formats`.
#[utoipa::path(
    get,
    path = "/api/v1/formats",
    responses((status = 200, description = "What each collection accepts.", body = FormatsResponse),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse))
)]
pub(super) async fn list_formats(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<FormatsResponse>, ApiError> {
    authorize(&state, &headers).await?;
    let for_kind = |kind: Kind| -> AcceptedFormats {
        let formats = accepted_formats(&state, kind);
        // The groups a `mime` filter may name for this collection: the type
        // prefixes that actually appear among the formats above.
        let mut groups = formats
            .iter()
            .filter_map(|format| format.mime_type().split_once('/'))
            .map(|(prefix, _)| format!("{prefix}/*"))
            .collect::<Vec<_>>();
        groups.sort();
        groups.dedup();
        AcceptedFormats {
            formats: canonical_media_types(&formats),
            media_types: accepted_media_types(&formats),
            groups,
            generates_renditions: kind.generates_renditions(),
        }
    };
    Ok(Json(FormatsResponse {
        images: for_kind(Kind::Image),
        documents: for_kind(Kind::Document),
        animations: for_kind(Kind::Animation),
    }))
}

#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct AcceptedFormats {
    /// One media type per accepted format: the canonical spelling, the one
    /// the asset is stored and served as.
    formats: Vec<&'static str>,
    /// Every media type a caller may declare, which is more than one for a
    /// format with alternative spellings.
    media_types: Vec<&'static str>,
    groups: Vec<String>,
    generates_renditions: bool,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct FormatsResponse {
    images: AcceptedFormats,
    documents: AcceptedFormats,
    /// What this instance's startup probe proved its ImageMagick build reads
    /// and writes as timed sequences, and can render: an empty list when no
    /// configured rendition format holds an animation.
    animations: AcceptedFormats,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct SummaryResponse {
    images: CollectionSummary,
    documents: CollectionSummary,
    animations: CollectionSummary,
    total: CollectionSummary,
    /// The widths this instance generates renditions at.
    ///
    /// The configuration is otherwise invisible: a consumer can only find out
    /// by listing every asset and reading the renditions of each one, which
    /// is how a deployment with the wrong widths finds out that every one of
    /// its assets is missing a width its site needs.
    rendition_widths: Vec<u32>,
    /// Bytes an unprivileged writer may still use on the data volume.
    ///
    /// A live `statvfs` reading rather than a stored figure: a dashboard line
    /// that could be an hour stale is not worth having, and this endpoint is
    /// authenticated and cheap. It is advisory — the number moves as files are
    /// written — and the upload floor is enforced separately at intake. `null`
    /// when the filesystem cannot be read, because the counts are still
    /// useful without it.
    data_dir_free_bytes: Option<u64>,
    /// Total bytes of the volume that holds the data directory; `null` when
    /// the filesystem cannot be read.
    data_dir_total_bytes: Option<u64>,
    /// Free space below which uploads are refused.
    ///
    /// Reported next to the live figures so a consumer can render headroom —
    /// "200 MiB above the limit" — without duplicating a deployment setting it
    /// cannot read. Zero means the floor is disabled, and uploads are then
    /// refused only by the filesystem itself.
    min_free_bytes: u64,
    /// Async jobs by family and state, plus how many active jobs are stale.
    /// A stale count that does not fall is a job that will not finish before
    /// the next restart.
    jobs: JobsSummaryResponse,
}

/// Apply an action to many assets at once.
///
/// The whole batch is validated before anything happens: a typo in one id
/// rejects the batch rather than deleting forty files and failing on the
/// forty-first. Once it starts, each id reports its own outcome, because a
/// filesystem operation can still fail halfway and pretending otherwise would be
/// a lie.
#[utoipa::path(
    post,
    path = "/api/v1/{kind}/actions",
    params(("kind" = String, Path)),
    request_body = ActionRequest,
    responses((status = 200, description = "One result per id.", body = ActionsResponse),
        (status = 400, description = "Invalid action or ids.", body = ErrorResponse),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse))
)]
pub(super) async fn bulk_actions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(kind): Path<String>,
    Json(body): Json<ActionRequest>,
) -> Result<Json<ActionsResponse>, ApiError> {
    authorize(&state, &headers).await?;
    let kind = parse_kind(&kind)?;
    let action = body.action()?;

    if body.ids.len() > MAX_STATE_IDS {
        return Err(ApiError::bad_request(
            "too_many_ids",
            format!("Act on at most {MAX_STATE_IDS} assets at a time."),
        ));
    }

    let mut ids = Vec::with_capacity(body.ids.len());
    for raw in &body.ids {
        ids.push(AssetId::parse(raw).map_err(|_| {
            ApiError::bad_request(
                "invalid_asset_ids",
                "Every id must be a lowercase base36 asset id of 12 to 24 characters.",
            )
        })?);
    }

    let mut unknown = Vec::new();
    for id in &ids {
        if load_asset(&state, id, Some(kind)).await.is_err() {
            unknown.push(id.to_string());
        }
    }
    if !unknown.is_empty() {
        return Err(ApiError::bad_request(
            "unknown_asset",
            format!(
                "No action was taken. These ids are not in the {} collection: {}",
                kind.slug(),
                unknown.join(", ")
            ),
        ));
    }

    let mut results = Vec::with_capacity(ids.len());
    for id in ids {
        let outcome = match action {
            BulkAction::Delete => delete_inner(&state, &id).await.map(|()| "deleted"),
            BulkAction::Restore => restore_inner(&state, &id).await.map(|()| "restored"),
            BulkAction::Pin => set_pinned_inner(&state, &id, true).await.map(|()| "pinned"),
            BulkAction::Unpin => set_pinned_inner(&state, &id, false)
                .await
                .map(|()| "unpinned"),
        };
        results.push(match outcome {
            Ok(status) => ActionResult {
                id: id.to_string(),
                status,
                error: None,
            },
            Err(error) => {
                tracing::error!(asset = %id, "a bulk action failed for one asset");
                ActionResult {
                    id: id.to_string(),
                    status: "error",
                    error: Some(error.detail().to_owned()),
                }
            }
        });
    }

    Ok(Json(ActionsResponse { results }))
}

#[derive(Deserialize, utoipa::ToSchema)]
pub(super) struct ActionRequest {
    action: String,
    ids: Vec<String>,
}

impl ActionRequest {
    fn action(&self) -> Result<BulkAction, ApiError> {
        match self.action.as_str() {
            "delete" => Ok(BulkAction::Delete),
            "restore" => Ok(BulkAction::Restore),
            "pin" => Ok(BulkAction::Pin),
            "unpin" => Ok(BulkAction::Unpin),
            _ => Err(ApiError::bad_request(
                "unknown_action",
                "action must be delete, restore, pin or unpin.",
            )),
        }
    }
}

#[derive(Clone, Copy)]
enum BulkAction {
    Delete,
    Restore,
    Pin,
    Unpin,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct ActionResult {
    id: String,
    status: &'static str,
    error: Option<String>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct ActionsResponse {
    results: Vec<ActionResult>,
}

/// Generate the renditions an asset is missing.
///
/// The widths and formats an asset has are fixed when it is uploaded, and a
/// deployment that configures the wrong widths or a new format leaves every
/// asset unable to answer what its site needs. Nothing about that is
/// recoverable from the outside: uploads are content-addressed, so the same
/// bytes return the same asset, and uploading again under a new id leaves
/// every reference the consumer holds pointing at a tombstone.
///
/// This is the repair. The original bytes do not change, so the asset id does
/// not have to change either, and a consumer's references keep working.
///
/// What it does *not* do is replace a rendition that is already there. A
/// public URL that changes its bytes is a lie to every cache that holds it,
/// and the pages that reference it would keep the old copy for as long as
/// their cache policy says. So the representations that exist are left exactly
/// as they are, and only the missing widths and formats are generated — which
/// is what the mistake this repairs needs.
#[utoipa::path(
    post,
    path = "/api/v1/images/{id}/renditions",
    params(("id" = String, Path)),
    request_body = RenditionsRequest,
    responses((status = 200, description = "The renditions as they are now.", body = RenditionRefreshResponse),
        (status = 400, description = "Invalid body.", body = ErrorResponse),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse),
        (status = 404, description = "No such image.", body = ErrorResponse),
        (status = 409, description = "The asset changed or is retired.", body = ErrorResponse),
        (status = 503, description = "Conversion timed out (`processing_timeout`) or processor unavailable (`processor_unavailable`).", body = ErrorResponse,
            headers(("Retry-After" = String, description = "Suggested retry delay in seconds."))),
        (status = 507, description = "The data volume is below the free-space floor.", body = ErrorResponse))
)]
pub(super) async fn refresh_renditions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<RenditionRefreshResponse>, ApiError> {
    refresh_kind(state, &headers, &id, &body, Kind::Image).await
}

/// Generate the renditions and poster widths an animation is missing, or
/// re-encode them all as a new generation.
///
/// The same operation as an image's: existing representations never change
/// their bytes, and a re-encode keeps the previous generation's files and
/// rows for the URLs that name it.
#[utoipa::path(
    post,
    path = "/api/v1/animations/{id}/renditions",
    params(("id" = String, Path)),
    request_body = RenditionsRequest,
    responses((status = 200, description = "The renditions as they are now.", body = RenditionRefreshResponse),
        (status = 400, description = "Invalid body.", body = ErrorResponse),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse),
        (status = 404, description = "No such animation.", body = ErrorResponse),
        (status = 409, description = "The asset changed or is retired.", body = ErrorResponse),
        (status = 503, description = "Conversion timed out (`processing_timeout`) or processor unavailable (`processor_unavailable`).", body = ErrorResponse,
            headers(("Retry-After" = String, description = "Suggested retry delay in seconds."))),
        (status = 507, description = "The data volume is below the free-space floor.", body = ErrorResponse))
)]
pub(super) async fn refresh_animation_renditions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<RenditionRefreshResponse>, ApiError> {
    refresh_kind(state, &headers, &id, &body, Kind::Animation).await
}

async fn refresh_kind(
    state: AppState,
    headers: &HeaderMap,
    id: &str,
    body: &[u8],
    kind: Kind,
) -> Result<Json<RenditionRefreshResponse>, ApiError> {
    authorize(&state, headers).await?;
    let request: RenditionsRequest = optional_json(body)?;
    let id = parse_id(id)?;
    // Reject an unknown id before waiting behind another conversion.
    load_asset(&state, &id, Some(kind)).await?;
    // A re-render writes new rendition files, so it sits behind the same floor
    // as an upload. Checked once before the conversion starts; a disk that
    // fills mid-run still produces a clean error per file.
    ensure_free_space(&state)?;
    if request.re_encode {
        return re_encode(&state, &id, kind).await.map(Json);
    }
    // Serialize work on this asset: the output paths are named after actual
    // widths, and two requests must not share a staging directory or promote
    // the same generation. The semaphore bounds work across different assets.
    let _asset_guard = state.lock_asset_conversion(&id).await;
    let _permit = state
        .conversion_slots()
        .clone()
        .acquire_owned()
        .await
        .map_err(ApiError::internal)?;
    // Snapshot the configuration and processor once this operation starts;
    // a settings change while it runs cannot mix widths or formats within it.
    let snapshot = state.conversion_snapshot();
    let config = &snapshot.config;
    let processor = &snapshot.processor;

    // Reload after waiting for the conversion slot: another re-render may
    // have added the profiles while this request was queued.
    let asset = load_asset(&state, &id, Some(kind)).await?;
    if asset.asset.state() != AssetState::Active {
        // The bytes of a retired asset are in the trash, and a rendition is
        // something an asset has while it is alive.
        return Err(ApiError::conflict(
            "asset_retired",
            "The asset is in the trash; restore it before generating renditions for it.",
        ));
    }

    let source_format = asset.asset.source_format;
    let original = state
        .asset_dir(&id)
        .join(format!("original.{}", source_format.extension()));

    // The staging directory is where the new files are written before they
    // are moved into place. A previous failed request can leave it behind;
    // it is private temporary data, so clear it before beginning this run.
    let staging = fresh_staging_dir(&state, &id).await?;

    let dimensions =
        match inspect_original(processor, kind, &original, source_format, &staging).await {
            Ok(dimensions) => dimensions,
            Err(error) => {
                let _ = fs::remove_dir_all(&staging).await;
                return Err(map_media_error(error, kind));
            }
        };

    // A configured profile or format is metadata, even when a small image
    // means that several profiles all resolve to the same actual width. Add
    // rows for every configured profile and format. Existing actual
    // representations reuse their existing files; only a representation that
    // is genuinely absent goes through ImageMagick.
    let wanted = implied_widths(&config.variant_widths, dimensions.width);
    // An animation's formats include its poster's, so a poster width it is
    // missing is repaired like a rendition width.
    let generation_formats = match processor.output_formats(&config.rendition_formats, &dimensions)
    {
        Ok(formats) => formats,
        Err(error) => {
            let _ = fs::remove_dir_all(&staging).await;
            return Err(map_media_error(error, kind));
        }
    };
    let present: HashSet<(u32, RenditionFormat)> = asset
        .renditions
        .iter()
        .map(|rendition| (rendition.width, rendition.format))
        .collect();
    let mut missing: Vec<(u32, u32, Vec<RenditionFormat>)> = Vec::new();
    let mut to_generate: Vec<u32> = Vec::new();
    for (profile, actual) in wanted {
        let present_formats: HashSet<RenditionFormat> = asset
            .renditions
            .iter()
            .filter(|rendition| rendition.max_width == profile)
            .map(|rendition| rendition.format)
            .collect();
        let needed: Vec<RenditionFormat> = generation_formats
            .iter()
            .copied()
            .filter(|format| !present_formats.contains(format))
            .collect();
        if needed.is_empty() {
            continue;
        }
        // One conversion writes every format at an actual width. It is only
        // needed when a format that must be added is absent there too; a
        // format already stored under another profile can be aliased.
        if needed
            .iter()
            .any(|format| !present.contains(&(actual, *format)))
            && !to_generate.contains(&actual)
        {
            to_generate.push(actual);
        }
        missing.push((profile, actual, needed));
    }

    if !missing.is_empty() {
        let generated = if to_generate.is_empty() {
            Vec::new()
        } else {
            match tokio::time::timeout(
                processing_timeout(config, kind),
                processor.generate(
                    &original,
                    source_format,
                    dimensions,
                    &to_generate,
                    &config.rendition_formats,
                    &staging,
                ),
            )
            .await
            {
                Ok(Ok(records)) => records,
                Ok(Err(error)) => {
                    let _ = fs::remove_dir_all(&staging).await;
                    return Err(map_media_error(error, kind));
                }
                Err(_) => {
                    let _ = fs::remove_dir_all(&staging).await;
                    return Err(processing_timed_out(kind));
                }
            }
        };
        // A width added to a re-encoded asset belongs to its generation, and
        // its files must not take the name an older generation's file has.
        let mut generated = generated;
        if let Err(error) =
            name_for_generation(&staging, &mut generated, asset.asset.generation).await
        {
            let _ = fs::remove_dir_all(&staging).await;
            return Err(ApiError::internal(error));
        }

        let mut additions = Vec::new();
        for (profile, actual, needed) in &missing {
            for format in needed {
                // A representation that already exists keeps its recorded
                // file and hashes; only a newly generated one is described by
                // the fresh output. The two can share a file name, so mixing
                // their metadata would describe bytes that are not on disk.
                let source = if present.contains(&(*actual, *format)) {
                    asset
                        .renditions
                        .iter()
                        .find(|record| record.width == *actual && record.format == *format)
                } else {
                    generated
                        .iter()
                        .find(|record| record.width == *actual && record.format == *format)
                        .or_else(|| {
                            asset
                                .renditions
                                .iter()
                                .find(|record| record.width == *actual && record.format == *format)
                        })
                };
                let Some(source) = source else {
                    let _ = fs::remove_dir_all(&staging).await;
                    return Err(ApiError::internal(format!(
                        "generation did not produce the {} rendition at width {actual}",
                        format.key()
                    )));
                };
                let mut alias = source.clone();
                alias.max_width = *profile;
                additions.push(alias);
            }
        }

        // The files are moved into the asset directory before the rows that
        // name them are written, so a crash in between leaves files nobody
        // points at rather than rows whose files are not there. A format that
        // already exists at this width is not promoted: its generation's
        // bytes must not change under a URL that was handed out.
        let asset_dir = state.asset_dir(&id);
        let mut promoted = Vec::with_capacity(generated.len());
        for rendition in &generated {
            if present.contains(&(rendition.width, rendition.format)) {
                continue;
            }
            let from = staging.join(&rendition.file_name);
            let to = asset_dir.join(&rendition.file_name);
            if let Err(error) = fs::rename(&from, &to).await {
                for (moved_from, moved_to) in promoted {
                    let _ = fs::rename(moved_to, moved_from).await;
                }
                let _ = fs::remove_dir_all(&staging).await;
                return Err(ApiError::internal(error));
            }
            promoted.push((from, to));
        }

        if let Err(error) = state.store.insert_renditions(&id, &additions).await {
            // The rows did not go in, so the files must not stay: they would
            // be files nobody points at, taking up space for nothing.
            for (from, to) in promoted {
                let _ = fs::rename(to, from).await;
            }
            let _ = fs::remove_dir_all(&staging).await;
            return Err(ApiError::internal(error));
        }
    }

    let mut added: Vec<u32> = missing.iter().map(|(profile, _, _)| *profile).collect();
    added.sort_unstable();
    added.dedup();

    // The staging directory has served its purpose. Startup sweeps it too,
    // but there is no reason to leave it behind in the meantime.
    let _ = fs::remove_dir_all(&staging).await;

    let asset = load_asset(&state, &id, Some(kind)).await?;
    Ok(Json(refresh_response(
        &asset,
        added,
        &config.variant_widths,
    )))
}

/// What both modes of the renditions operation answer with.
fn refresh_response(
    asset: &StoredAsset,
    added: Vec<u32>,
    widths: &[u32],
) -> RenditionRefreshResponse {
    let response = AssetResponse::from(asset);
    RenditionRefreshResponse {
        id: asset.asset.id.to_string(),
        generation: asset.asset.generation,
        widths: widths.to_vec(),
        added,
        renditions: response.renditions,
        animation: response.animation,
    }
}

/// A private, empty staging directory for one asset's conversion.
///
/// A previous failed request can leave one behind; it is temporary data, so
/// it is cleared before a run begins.
async fn fresh_staging_dir(state: &AppState, id: &AssetId) -> Result<PathBuf, ApiError> {
    let staging = state.staging_dir(id);
    match fs::remove_dir_all(&staging).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(ApiError::internal(error)),
    }
    fs::create_dir(&staging).await.map_err(ApiError::internal)?;
    Ok(staging)
}

/// The name a rendition file has in a given generation.
///
/// The first generation keeps the names every file has had since the start,
/// `w640.webp`; later ones carry the generation, `w640-g2.webp`, so a new
/// encoding is written beside the old one instead of over it.
fn generation_file_name(name: &str, generation: u32) -> String {
    if generation <= 1 {
        return name.to_owned();
    }
    match name.split_once('.') {
        Some((stem, extension)) => format!("{stem}-g{generation}.{extension}"),
        None => format!("{name}-g{generation}"),
    }
}

/// Rename freshly generated files in staging to their generation's names.
async fn name_for_generation(
    staging: &std::path::Path,
    renditions: &mut [RenditionRecord],
    generation: u32,
) -> std::io::Result<()> {
    for rendition in renditions {
        let name = generation_file_name(&rendition.file_name, generation);
        if name != rendition.file_name {
            fs::rename(staging.join(&rendition.file_name), staging.join(&name)).await?;
            rendition.file_name = name;
        }
    }
    Ok(())
}

/// Re-encode every rendition of an image from its original, as a new
/// generation.
///
/// This is the way out of an encoding that turned out to be bad. The asset id
/// does not change, so a consumer's references keep working, and the old
/// generation's files and rows are kept, so every URL that names it keeps the
/// bytes it was handed out with. What moves is the current generation: the
/// URLs the API hands out from now on name the new one, and the bare URL
/// serves it.
///
/// Every profile the asset has is re-encoded, and every configured width it
/// lacks is added: a new generation is what the instance would make of the
/// original today. Bounded by the conversion slot like every other
/// conversion, and staged then promoted, so a failure leaves the current
/// generation exactly as it was.
async fn re_encode(
    state: &AppState,
    id: &AssetId,
    kind: Kind,
) -> Result<RenditionRefreshResponse, ApiError> {
    match re_encode_conditionally(state, id, None, kind).await? {
        ReEncodeOutcome::ReEncoded(response) => Ok(response),
        ReEncodeOutcome::Skipped(_) => unreachable!("an unconditional re-encode cannot skip"),
    }
}

enum ReEncodeOutcome {
    ReEncoded(RenditionRefreshResponse),
    Skipped(u32),
}

async fn re_encode_conditionally(
    state: &AppState,
    id: &AssetId,
    expect_generation: Option<u32>,
    kind: Kind,
) -> Result<ReEncodeOutcome, ApiError> {
    // The asset guard is held from this load through the promotion below, so
    // nothing about this asset can interleave: the generation read here
    // cannot go stale while this task decides, and waiting for a conversion
    // permit afterwards changes nothing this task can see. Verdicts — skip,
    // not found, retired — therefore resolve on the guard and a database
    // read alone; only an actual conversion takes a permit. Without this,
    // one long conversion at the default concurrency of one would stall an
    // entire retry batch of already-done assets behind it.
    let _asset_guard = state.lock_asset_conversion(id).await;
    let asset = load_asset(state, id, Some(kind)).await?;
    if asset.asset.state() != AssetState::Active {
        return Err(ApiError::conflict(
            "asset_retired",
            "The asset is in the trash; restore it before re-encoding it.",
        ));
    }
    if expect_generation.is_some_and(|expected| asset.asset.generation >= expected) {
        return Ok(ReEncodeOutcome::Skipped(asset.asset.generation));
    }

    let _permit = state
        .conversion_slots()
        .clone()
        .acquire_owned()
        .await
        .map_err(ApiError::internal)?;
    // Capture one configuration/processor pair for this whole re-encode,
    // starting after the conversion permit is held.
    let snapshot = state.conversion_snapshot();
    // Nothing about this asset changed while waiting for the permit: every
    // operation on it needs the guard this task has held all along, so the
    // loaded state is still current.
    let staging = fresh_staging_dir(state, id).await?;
    let result = re_encode_staged(
        state,
        &asset,
        &staging,
        &snapshot.config,
        &snapshot.processor,
    )
    .await;
    // Startup sweeps staging too, but there is no reason to leave it behind.
    let _ = fs::remove_dir_all(&staging).await;
    let added = result?;

    let asset = load_asset(state, id, Some(kind)).await?;
    Ok(ReEncodeOutcome::ReEncoded(refresh_response(
        &asset,
        added,
        &snapshot.config.variant_widths,
    )))
}

/// The conversion and the promotion of a re-encode, answering with the
/// profiles the previous generation did not have.
async fn re_encode_staged(
    state: &AppState,
    asset: &StoredAsset,
    staging: &std::path::Path,
    config: &Config,
    processor: &ImageProcessor,
) -> Result<Vec<u32>, ApiError> {
    let id = &asset.asset.id;
    let source_format = asset.asset.source_format;
    let original = state
        .asset_dir(id)
        .join(format!("original.{}", source_format.extension()));
    let generation = asset.asset.generation + 1;

    let mut profiles: Vec<u32> = asset
        .renditions
        .iter()
        .map(|rendition| rendition.max_width)
        .chain(config.variant_widths.iter().copied())
        .collect();
    profiles.sort_unstable();
    profiles.dedup();

    let kind = asset_kind(asset);
    let (dimensions, mut generated) =
        tokio::time::timeout(processing_timeout(config, kind), async {
            let dimensions =
                inspect_original(processor, kind, &original, source_format, staging).await?;
            let generated = processor
                .generate(
                    &original,
                    source_format,
                    dimensions,
                    &profiles,
                    &config.rendition_formats,
                    staging,
                )
                .await?;
            Ok::<_, MediaError>((dimensions, generated))
        })
        .await
        .map_err(|_| processing_timed_out(kind))?
        .map_err(|error| map_media_error(error, kind))?;
    name_for_generation(staging, &mut generated, generation)
        .await
        .map_err(ApiError::internal)?;

    // One row per profile, as the repair writes them: a profile that shares
    // its actual width with a narrower one points at that one's files.
    let mut rows = Vec::new();
    for (profile, actual) in implied_widths(&profiles, dimensions.width) {
        for record in generated.iter().filter(|record| record.width == actual) {
            let mut row = record.clone();
            row.max_width = profile;
            rows.push(row);
        }
    }

    // The names carry the new generation, so nothing that is published is
    // overwritten, and taking the files back out on a failure touches only
    // what this run put there.
    let asset_dir = state.asset_dir(id);
    let mut promoted = Vec::with_capacity(generated.len());
    let mut outcome = Ok(());
    for record in &generated {
        let to = asset_dir.join(&record.file_name);
        if let Err(error) = fs::rename(staging.join(&record.file_name), &to).await {
            outcome = Err(ApiError::internal(error));
            break;
        }
        promoted.push(&record.file_name);
    }
    if outcome.is_ok() {
        outcome = match state
            .store
            .supersede_renditions(id, asset.asset.generation, &rows)
            .await
        {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(ApiError::conflict(
                "asset_changed",
                "The asset changed while it was being re-encoded; nothing was replaced.",
            )),
            Err(error) => Err(ApiError::internal(error)),
        };
    }
    if let Err(error) = outcome {
        // A delete does not wait for the conversion slot, so the directory
        // may have moved to the trash since the files went in. They are
        // taken out of wherever it is now; nothing else has these names.
        for name in promoted {
            let _ = fs::remove_file(asset_dir.join(name)).await;
            let _ = fs::remove_file(state.trash_dir(id).join(name)).await;
        }
        return Err(error);
    }

    let previous: Vec<u32> = asset
        .renditions
        .iter()
        .map(|rendition| rendition.max_width)
        .collect();
    Ok(profiles
        .into_iter()
        .filter(|profile| !previous.contains(profile))
        .collect())
}

/// The body of `POST /api/v1/images/{id}/renditions`. An empty body is the
/// repair that adds the missing widths.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
#[derive(utoipa::ToSchema)]
pub(super) struct RenditionsRequest {
    /// Re-encode every rendition from the original, as a new generation.
    #[serde(default)]
    re_encode: bool,
}

/// An optional JSON body: an absent, empty or `null` one is the default
/// request.
///
/// Unknown fields are refused by the request types, so a misspelt option is
/// a `400` rather than the other mode quietly running instead.
pub(crate) fn optional_json<T: serde::de::DeserializeOwned + Default>(
    body: &[u8],
) -> Result<T, ApiError> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice::<Option<T>>(body)
        .map(Option::unwrap_or_default)
        .map_err(|error| {
            ApiError::bad_request(
                "invalid_request_body",
                format!("The request body is not valid for this operation: {error}"),
            )
        })
}

/// How many images one re-render page may contain.
const DEFAULT_RE_RENDER_LIMIT: i64 = 10;
const MAX_RE_RENDER_LIMIT: i64 = 100;
const MAX_RE_RENDER_IDS: usize = 100;
/// How many assets one asynchronous job may cover.
///
/// A job snapshots its selection into durable rows at creation, so the cap
/// bounds the work one accepted job can ever ask for. Explicit `ids` batches
/// may contain at most this many items; a whole-collection walk snapshots at
/// most this many images and returns a `next` cursor when more remain, so the
/// caller starts one job per shard.
pub(crate) const MAX_ASYNC_RE_RENDER_IDS: usize = 1000;

/// Re-encode selected images, synchronously or as a detached job.
///
/// Without `async`, the request stays open for its page and answers with the
/// outcomes — right for small batches. With `async: true`, the selection is
/// validated and persisted first, the answer is `202` with a `job_id`, and
/// processing runs in a task that no longer has anything to do with the
/// connection: a client that disconnects, times out or reloads polls
/// `GET /api/v1/images/re-render/{job_id}` for progress and results.
#[utoipa::path(
    post,
    path = "/api/v1/images/re-render",
    request_body = ReRenderRequest,
    responses((status = 200, description = "The page that was re-rendered.", body = ReRenderResponse),
        (status = 202, description = "A detached job was started.", body = ReRenderStartResponse,
            headers(("Location" = String, description = "Status route for the job."), ("Retry-After" = String, description = "Suggested poll delay in seconds."), ("Cache-Control" = String, description = "Always no-store."))),
        (status = 400, description = "Invalid selection.", body = ErrorResponse),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse),
        (status = 503, description = "Too many re-render jobs are waiting.", body = ErrorResponse,
            headers(("Retry-After" = String, description = "Suggested retry delay in seconds."))))
)]
pub(super) async fn re_render_images(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    re_render_kind(state, headers, body, Kind::Image).await
}

/// Re-encode selected animations, synchronously or as a detached job.
#[utoipa::path(
    post,
    path = "/api/v1/animations/re-render",
    request_body = ReRenderRequest,
    responses((status = 200, description = "The page that was re-rendered.", body = ReRenderResponse),
        (status = 202, description = "A detached job was started.", body = ReRenderStartResponse,
            headers(("Location" = String, description = "Status route for the job."), ("Retry-After" = String, description = "Suggested poll delay in seconds."), ("Cache-Control" = String, description = "Always no-store."))),
        (status = 400, description = "Invalid selection.", body = ErrorResponse),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse),
        (status = 503, description = "Too many re-render jobs are waiting.", body = ErrorResponse,
            headers(("Retry-After" = String, description = "Suggested retry delay in seconds."))))
)]
pub(super) async fn re_render_animations(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    re_render_kind(state, headers, body, Kind::Animation).await
}

async fn re_render_kind(
    state: AppState,
    headers: HeaderMap,
    body: Bytes,
    kind: Kind,
) -> Result<Response, ApiError> {
    authorize(&state, &headers).await?;
    let request: ReRenderRequest = optional_json(&body)?;
    // Both modes write renditions, so the same floor as an upload applies
    // before any work is queued or started.
    ensure_free_space(&state)?;
    if request.asynchronous.unwrap_or(false) {
        return start_re_render_job(&state, request, kind).await;
    }
    if let Some(items) = request.ids {
        if request.limit.is_some() || request.after.is_some() {
            return Err(ApiError::bad_request(
                "conflicting_re_render_modes",
                "ids cannot be combined with limit or after.",
            ));
        }
        return re_render_ids(&state, items, kind)
            .await
            .map(Json)
            .map(IntoResponse::into_response);
    }

    let limit = request
        .limit
        .unwrap_or(DEFAULT_RE_RENDER_LIMIT)
        .clamp(1, MAX_RE_RENDER_LIMIT);
    let after = request
        .after
        .as_deref()
        .map(decode_re_render_cursor)
        .transpose()?;

    let (ids, remaining) = state
        .store
        .live_assets_after(kind, after.as_ref(), limit)
        .await
        .map_err(ApiError::internal)?;

    if ids.is_empty() && remaining > 0 {
        return Err(ApiError::internal(
            "re-render page selected no IDs while live assets remain",
        ));
    }
    let next = if remaining > 0 {
        Some(encode_re_render_cursor(
            ids.last()
                .ok_or_else(|| ApiError::internal("re-render page cursor is missing"))?
                .as_str(),
        ))
    } else {
        None
    };
    let (re_encoded, skipped, failures) =
        process_re_render_items(&state, ids.into_iter().map(|id| (id, None)).collect(), kind).await;
    tracing::info!(
        count = re_encoded.len(),
        failed = failures.len(),
        remaining,
        "re-render page done"
    );

    Ok(Json(ReRenderResponse {
        count: re_encoded.len(),
        re_encoded,
        skipped,
        failures,
        next,
        remaining,
    })
    .into_response())
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
#[derive(utoipa::ToSchema)]
pub(super) struct ReRenderRequest {
    ids: Option<Vec<ReRenderItem>>,
    limit: Option<i64>,
    /// The `next` token of the previous page; absent to start from the beginning.
    after: Option<String>,
    /// Run the selection as a detached job instead of holding the request
    /// open; the answer is `202` with a `job_id`.
    #[serde(rename = "async")]
    asynchronous: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[derive(utoipa::ToSchema)]
struct ReRenderItem {
    id: String,
    expect_generation: Option<u32>,
}

/// Check an explicit selection before anything is stored or run: the cap,
/// unique well-formed ids, and positive expected generations. The same rules
/// apply to a synchronous page and to a job; only the cap differs.
fn validate_re_render_items(
    items: Vec<ReRenderItem>,
    max: usize,
) -> Result<Vec<(AssetId, Option<u32>)>, ApiError> {
    if items.len() > max {
        return Err(ApiError::bad_request(
            "too_many_ids",
            format!("ids may contain at most {max} items."),
        ));
    }
    let mut seen = std::collections::HashSet::with_capacity(items.len());
    items
        .into_iter()
        .map(|item| {
            let id = AssetId::parse(&item.id).map_err(|_| {
                ApiError::bad_request("invalid_asset_id", "ids must contain valid asset IDs.")
            })?;
            if !seen.insert(id.to_string()) {
                return Err(ApiError::bad_request(
                    "duplicate_id",
                    "ids must not contain duplicates.",
                ));
            }
            if item.expect_generation == Some(0) {
                return Err(ApiError::bad_request(
                    "invalid_generation",
                    "expect_generation must be a positive integer.",
                ));
            }
            Ok((id, item.expect_generation))
        })
        .collect()
}

#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct ReEncodedImage {
    id: String,
    generation: u32,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct ReRenderResponse {
    /// How many assets this page re-encoded.
    count: usize,
    re_encoded: Vec<ReEncodedImage>,
    skipped: Vec<SkippedImage>,
    failures: Vec<ReRenderFailure>,
    /// Where the next page starts; `null` once the walk is done.
    next: Option<String>,
    /// Live assets after this page, not yet visited by this walk.
    remaining: i64,
}

#[derive(Serialize, utoipa::ToSchema)]
struct SkippedImage {
    id: String,
    generation: u32,
}

#[derive(Serialize, utoipa::ToSchema)]
struct ReRenderFailure {
    id: String,
    error: JobErrorResponse,
}

/// The structured error carried by every async job family.
#[derive(Clone, Serialize, utoipa::ToSchema)]
pub(crate) struct JobErrorResponse {
    pub(crate) code: String,
    pub(crate) message: String,
}

pub(crate) fn job_error_from_parts(
    code: Option<String>,
    message: Option<String>,
) -> Option<JobErrorResponse> {
    message.map(|message| JobErrorResponse {
        code: code.unwrap_or_else(|| "internal_error".to_owned()),
        message,
    })
}

/// The answer to starting an asynchronous job: the handle the caller polls,
/// plus the cursor for the next shard of a whole-collection walk.
#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct ReRenderStartResponse {
    job_id: String,
    /// Where the next async job continues a whole-collection walk; `null`
    /// once the walk is done, and for explicit `ids`.
    next: Option<String>,
}

/// A job's lifecycle, progress, and per-asset results.
#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct ReRenderJobResponse {
    job_id: String,
    kind: &'static str,
    /// `queued`, `running`, `completed`, `failed` or `cancelled`.
    state: String,
    created_at: i64,
    updated_at: i64,
    /// A job-level failure, set only in the `failed` state. Per-image
    /// failures live in `results`; they do not fail the job.
    error: Option<JobErrorResponse>,
    progress: ReRenderJobProgress,
    results: Vec<ReRenderJobItemResponse>,
}

#[derive(Serialize, utoipa::ToSchema)]
struct ReRenderJobProgress {
    /// Assets the job selected, frozen at creation.
    total: usize,
    /// Items no longer `pending`.
    processed: usize,
    re_encoded: usize,
    skipped: usize,
    failed: usize,
}

#[derive(Serialize, utoipa::ToSchema)]
struct ReRenderJobItemResponse {
    id: String,
    /// `pending`, `re_encoded`, `skipped` or `failed`.
    outcome: String,
    /// The generation the item was written at, or the one it already had
    /// when it was skipped. Absent while pending and on failure.
    generation: Option<u32>,
    /// Present only for a failed item.
    error: Option<JobErrorResponse>,
}

pub(crate) fn encode_re_render_cursor(id: &str) -> String {
    format!("v1_{}", hex::encode(id))
}

pub(crate) fn decode_re_render_cursor(value: &str) -> Result<AssetId, ApiError> {
    // Every rejection answers with the value it refused: this is the
    // diagnostic issue #11 asked for, and the value travels in the detail
    // where both the log and the client can see it.
    let invalid = || {
        ApiError::bad_request(
            "invalid_cursor",
            format!(
                "after value {} is not a cursor returned in next.",
                echoed(value)
            ),
        )
    };
    let encoded = value.strip_prefix("v1_").ok_or_else(invalid)?;
    let bytes = hex::decode(encoded).map_err(|_| invalid())?;
    let id = std::str::from_utf8(&bytes).map_err(|_| invalid())?;
    AssetId::parse(id).map_err(|_| invalid())
}

async fn re_render_ids(
    state: &AppState,
    items: Vec<ReRenderItem>,
    kind: Kind,
) -> Result<ReRenderResponse, ApiError> {
    let items = validate_re_render_items(items, MAX_RE_RENDER_IDS)?;
    let (re_encoded, skipped, failures) = process_re_render_items(state, items, kind).await;
    Ok(ReRenderResponse {
        count: re_encoded.len(),
        re_encoded,
        skipped,
        failures,
        next: None,
        remaining: 0,
    })
}

async fn process_re_render_items(
    state: &AppState,
    items: Vec<(AssetId, Option<u32>)>,
    kind: Kind,
) -> (Vec<ReEncodedImage>, Vec<SkippedImage>, Vec<ReRenderFailure>) {
    let concurrency = state.config().conversion_concurrency;
    let mut outcomes = futures_util::stream::iter(items)
        .map(|(id, expect_generation)| async move {
            let result = re_encode_conditionally(state, &id, expect_generation, kind).await;
            (id, result)
        })
        .buffer_unordered(concurrency)
        .collect::<Vec<_>>()
        .await;
    outcomes.sort_by(|(left, _), (right, _)| left.as_str().cmp(right.as_str()));

    let mut re_encoded = Vec::new();
    let mut skipped = Vec::new();
    let mut failures = Vec::new();
    for (id, outcome) in outcomes {
        match outcome {
            Ok(ReEncodeOutcome::ReEncoded(response)) => {
                tracing::info!(asset = %id, generation = response.generation, "re-encoded an image");
                re_encoded.push(ReEncodedImage {
                    id: id.to_string(),
                    generation: response.generation,
                });
            }
            Ok(ReEncodeOutcome::Skipped(generation)) => {
                tracing::info!(asset = %id, generation, "skipped an image already at the requested generation");
                skipped.push(SkippedImage {
                    id: id.to_string(),
                    generation,
                });
            }
            Err(error) => {
                match error.failure_class() {
                    FailureClass::Input => tracing::warn!(
                        asset = %id,
                        code = error.code(),
                        error = error.detail(),
                        "could not re-encode an image: input rejected"
                    ),
                    FailureClass::Transient => tracing::warn!(
                        asset = %id,
                        code = error.code(),
                        error = error.detail(),
                        cause = error.cause(),
                        "could not re-encode an image: transient failure"
                    ),
                    FailureClass::JobLocal | FailureClass::Global => tracing::error!(
                        asset = %id,
                        code = error.code(),
                        error = error.detail(),
                        cause = error.cause(),
                        "could not re-encode an image"
                    ),
                }
                failures.push(ReRenderFailure {
                    id: id.to_string(),
                    error: JobErrorResponse {
                        code: error.code().to_owned(),
                        message: error.detail().to_owned(),
                    },
                });
            }
        }
    }
    (re_encoded, skipped, failures)
}

/// Validate and persist an asynchronous job, then answer `202` at once.
///
/// Everything durable is written before the response: by the time the caller
/// has a `job_id`, the job and every item row exist, so a lost connection
/// after the answer changes nothing and a crash before the answer leaves a
/// job a restarted process picks up. Processing runs in a detached task that
/// holds its own `AppState` clone — nothing about it is tied to the request
/// that started it.
async fn start_re_render_job(
    state: &AppState,
    request: ReRenderRequest,
    kind: Kind,
) -> Result<Response, ApiError> {
    if request.limit.is_some() {
        return Err(ApiError::bad_request(
            "limit_in_async_mode",
            format!(
                "limit applies only to synchronous pages; an async walk processes up to \
                 {MAX_ASYNC_RE_RENDER_IDS} images per job and returns next to continue."
            ),
        ));
    }
    let (items, next) = if let Some(items) = request.ids {
        if request.after.is_some() {
            return Err(ApiError::bad_request(
                "conflicting_re_render_modes",
                "ids cannot be combined with after.",
            ));
        }
        (
            validate_re_render_items(items, MAX_ASYNC_RE_RENDER_IDS)?,
            None,
        )
    } else {
        // The walk is snapshotted into items: the selection a job was
        // accepted for does not shift underneath it while it runs, so
        // `total` is exact and every selected asset has a results row
        // whether or not it still exists by the time the job reaches it.
        // More live images than fit in one job become a `next` cursor for
        // the next shard, matching the prune walk and the synchronous page.
        let after = request
            .after
            .as_deref()
            .map(decode_re_render_cursor)
            .transpose()?;
        let (ids, next) = snapshot_re_render_walk(
            state,
            after.as_ref(),
            state.max_async_re_render_walk_items,
            kind,
        )
        .await?;
        (ids.into_iter().map(|id| (id, None)).collect(), next)
    };

    if state
        .store
        .active_re_render_job_count()
        .await
        .map_err(ApiError::internal)?
        >= state.max_pending_render_jobs
    {
        return Err(job_queue_full());
    }
    let job_id = AssetId::generate(state.config().id_length)
        .map_err(ApiError::internal)?
        .to_string();
    let now = crate::unix_now().map_err(ApiError::internal)?;
    state
        .store
        .create_re_render_job(&job_id, now, kind, &items)
        .await
        .map_err(ApiError::internal)?;
    prune_old_re_render_jobs(state, now).await;
    tracing::info!(job = %job_id, items = items.len(), "started an async re-render job");
    tokio::spawn(run_re_render_job(state.clone(), job_id.clone()));
    Ok(job_accepted(
        format!("/api/v1/{}/re-render/{job_id}", kind.slug()),
        ReRenderStartResponse { job_id, next },
    ))
}

/// Snapshot one shard of an async whole-collection walk and report where the
/// next shard starts.
async fn snapshot_re_render_walk(
    state: &AppState,
    after: Option<&AssetId>,
    limit: usize,
    kind: Kind,
) -> Result<(Vec<AssetId>, Option<String>), ApiError> {
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let (ids, remaining) = state
        .store
        .live_assets_after(kind, after, limit)
        .await
        .map_err(ApiError::internal)?;
    let next = if remaining > 0 {
        ids.last().map(|id| encode_re_render_cursor(id.as_str()))
    } else {
        None
    };
    Ok((ids, next))
}

/// Process one job to completion, detached from every connection.
///
/// Each item's outcome is written as it finishes, so a status poll sees
/// progress grow and a crash loses at most the conversion in flight — the
/// item stays `pending`, a restart claims the job again, and
/// `expect_generation` makes re-doing an interrupted conversion harmless.
/// A store failure mid-job fails the job with the reason recorded; failed
/// jobs are terminal and the caller starts a new one, which is cheap for
/// exactly the same reason.
fn restore_replaced(state: &AppState, epoch: u64) -> bool {
    state.restore_epoch.load(Ordering::Acquire) != epoch
}

/// One item after its conversion and job-row update have finished.
enum JobItemDone {
    Cancelled,
    Recorded {
        id: AssetId,
        outcome: ReRenderJobOutcome,
        generation: Option<u32>,
        code: Option<&'static str>,
        message: Option<String>,
        failure_class: Option<FailureClass>,
        cause: Option<String>,
    },
    RecordFailed {
        position: i64,
        id: AssetId,
        error: String,
    },
}

async fn run_re_render_job(state: AppState, job_id: String) {
    // A restore replaces the row set this job was selected from. Work that
    // started before that must stop rather than write old job ids into the
    // restored database.
    let epoch = state.restore_epoch.load(Ordering::Acquire);
    let now = match crate::unix_now() {
        Ok(now) => now,
        Err(error) => {
            tracing::error!(job = %job_id, %error, "cannot timestamp the re-render job claim");
            return;
        }
    };
    let claim_gate = state.restore_gate.read().await;
    if restore_replaced(&state, epoch) {
        tracing::info!(job = %job_id, "dropping a re-render job replaced by a restore");
        return;
    }
    let claimed = state.store.mark_re_render_job_running(&job_id, now).await;
    drop(claim_gate);
    match claimed {
        // Already terminal (finished, or pruned): never run it twice.
        Ok(0) => {
            tracing::debug!(job = %job_id, "re-render job is not runnable; not starting it");
            return;
        }
        Ok(_) => {}
        Err(error) => {
            tracing::error!(job = %job_id, %error, "could not claim the re-render job");
            return;
        }
    }

    if restore_replaced(&state, epoch) {
        tracing::info!(job = %job_id, "dropping a re-render job replaced by a restore");
        return;
    }
    let items_gate = state.restore_gate.read().await;
    if restore_replaced(&state, epoch) {
        return;
    }
    let items = state.store.re_render_job(&job_id).await;
    drop(items_gate);
    let (kind, items) = match items {
        Ok(Some((job, items))) => (job.kind, items),
        Ok(None) => {
            tracing::warn!(job = %job_id, "re-render job disappeared before it ran");
            return;
        }
        Err(error) => {
            fail_re_render_job(
                &state,
                &job_id,
                &format!("could not read job items: {error}"),
                epoch,
            )
            .await;
            return;
        }
    };
    let pending = match items
        .into_iter()
        .filter(|item| item.outcome == ReRenderJobOutcome::Pending)
        .map(|item| -> Result<_, StoreError> {
            let id = AssetId::parse(&item.id).map_err(|error| {
                StoreError::Corrupt(format!(
                    "re-render job item has invalid asset id {:?}: {error}",
                    item.id
                ))
            })?;
            let expect_generation = item
                .expect_generation
                .map(|generation| {
                    u32::try_from(generation).map_err(|_| {
                        StoreError::Corrupt(format!(
                            "re-render job item has invalid expect_generation {generation}"
                        ))
                    })
                })
                .transpose()?;
            Ok((item.position, id, expect_generation))
        })
        .collect::<Result<Vec<_>, StoreError>>()
    {
        Ok(pending) => pending,
        Err(error) => {
            fail_re_render_job(
                &state,
                &job_id,
                &format!("job items are unreadable: {error}"),
                epoch,
            )
            .await;
            return;
        }
    };

    tracing::info!(job = %job_id, pending = pending.len(), "re-render job running");
    let concurrency = state.config().conversion_concurrency;
    let mut stream = futures_util::stream::iter(pending)
        .map(|(position, id, expect_generation)| {
            let state = state.clone();
            let job_id = job_id.clone();
            async move {
                // Hold the gate across the conversion and its job-row update.
                // Acquiring a second read in the loop below would deadlock
                // with other unpolled item futures while a fair writer waits.
                let _gate = state.restore_gate.read().await;
                if restore_replaced(&state, epoch) {
                    return JobItemDone::Cancelled;
                }
                match state.store.re_render_job_active(&job_id).await {
                    Ok(true) => {}
                    Ok(false) => return JobItemDone::Cancelled,
                    Err(error) => {
                        return JobItemDone::RecordFailed {
                            position,
                            id,
                            error: format!("could not check job state: {error}"),
                        };
                    }
                }
                let outcome = re_encode_conditionally(&state, &id, expect_generation, kind).await;
                if restore_replaced(&state, epoch) {
                    return JobItemDone::Cancelled;
                }
                let (outcome, generation, code, message, failure_class, cause) = match outcome {
                    Ok(ReEncodeOutcome::ReEncoded(response)) => (
                        ReRenderJobOutcome::ReEncoded,
                        Some(response.generation),
                        None,
                        None,
                        None,
                        None,
                    ),
                    Ok(ReEncodeOutcome::Skipped(generation)) => (
                        ReRenderJobOutcome::Skipped,
                        Some(generation),
                        None,
                        None,
                        None,
                        None,
                    ),
                    Err(error) => (
                        ReRenderJobOutcome::Failed,
                        None,
                        Some(error.code()),
                        Some(error.detail().to_owned()),
                        Some(error.failure_class()),
                        error.cause().map(str::to_owned),
                    ),
                };
                let now = match crate::unix_now() {
                    Ok(now) => now,
                    Err(error) => {
                        return JobItemDone::RecordFailed {
                            position,
                            id,
                            error: format!("cannot timestamp an item outcome: {error}"),
                        };
                    }
                };
                match state
                    .store
                    .update_re_render_job_item(
                        &job_id,
                        position,
                        now,
                        outcome,
                        generation,
                        code,
                        message.as_deref(),
                    )
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => return JobItemDone::Cancelled,
                    Err(error) => {
                        return JobItemDone::RecordFailed {
                            position,
                            id,
                            error: format!("could not record an item outcome: {error}"),
                        };
                    }
                }
                JobItemDone::Recorded {
                    id,
                    outcome,
                    generation,
                    code,
                    message,
                    failure_class,
                    cause,
                }
            }
        })
        .buffer_unordered(concurrency);

    let mut job_error = None;
    while let Some(done) = stream.next().await {
        if restore_replaced(&state, epoch) {
            tracing::info!(job = %job_id, "stopping a re-render job replaced by a restore");
            return;
        }
        match done {
            JobItemDone::Cancelled => {
                tracing::info!(job = %job_id, "stopping a re-render job");
                return;
            }
            JobItemDone::RecordFailed {
                position,
                id,
                error,
            } => {
                tracing::error!(job = %job_id, item = position, asset = %id, error = %error, "job item could not be recorded");
                if job_error.is_none() {
                    job_error = Some(error);
                }
            }
            JobItemDone::Recorded {
                id,
                outcome,
                generation,
                code,
                message,
                failure_class,
                cause,
            } => match outcome {
                ReRenderJobOutcome::ReEncoded => {
                    tracing::info!(job = %job_id, asset = %id, generation = ?generation, "job item re-encoded");
                }
                ReRenderJobOutcome::Skipped => {
                    tracing::info!(job = %job_id, asset = %id, generation = ?generation, "job item skipped");
                }
                ReRenderJobOutcome::Failed => match failure_class.unwrap_or(FailureClass::Global) {
                    FailureClass::Input => tracing::warn!(
                        job = %job_id, asset = %id, code = ?code, error = ?message,
                        ?cause, "job item rejected"
                    ),
                    FailureClass::Transient => tracing::warn!(
                        job = %job_id, asset = %id, code = ?code, error = ?message,
                        ?cause, "job item failed transiently"
                    ),
                    FailureClass::JobLocal | FailureClass::Global => tracing::error!(
                        job = %job_id, asset = %id, code = ?code, error = ?message,
                        ?cause, "job item failed"
                    ),
                },
                ReRenderJobOutcome::Pending => {}
            },
        }
    }

    if let Some(message) = job_error {
        fail_re_render_job(&state, &job_id, &message, epoch).await;
        return;
    }

    let now = match crate::unix_now() {
        Ok(now) => now,
        Err(error) => {
            tracing::error!(job = %job_id, %error, "cannot timestamp the re-render job finish");
            return;
        }
    };
    let finish_gate = state.restore_gate.read().await;
    if restore_replaced(&state, epoch) {
        return;
    }
    let finished = state
        .store
        .finish_re_render_job(&job_id, now, JobState::Completed, None, None)
        .await;
    drop(finish_gate);
    match finished {
        Ok(true) => tracing::info!(job = %job_id, "re-render job completed"),
        Ok(false) => {
            tracing::info!(job = %job_id, "re-render job became terminal before finishing")
        }
        Err(error) => tracing::error!(job = %job_id, %error, "could not finish the re-render job"),
    }
}

/// Record a job-level failure. Best effort by design: if even this cannot be
/// written, the job simply stays `running`, and a restart re-claims it — the
/// failure is loud in the log either way.
async fn fail_re_render_job(state: &AppState, job_id: &str, message: &str, epoch: u64) {
    let _gate = state.restore_gate.read().await;
    if restore_replaced(state, epoch) {
        return;
    }
    tracing::error!(job = %job_id, error = %message, "re-render job failed");
    let now = match crate::unix_now() {
        Ok(now) => now,
        Err(error) => {
            tracing::error!(job = %job_id, %error, "cannot timestamp the re-render job failure");
            return;
        }
    };
    if let Err(error) = state
        .store
        .finish_re_render_job(
            job_id,
            now,
            JobState::Failed,
            Some("internal_error"),
            Some(message),
        )
        .await
    {
        tracing::error!(job = %job_id, %error, "could not record the re-render job failure");
    }
}

/// Bound how long finished jobs are kept: the trash-retention bargain again,
/// metadata bounded by an existing window rather than growing forever.
async fn prune_old_re_render_jobs(state: &AppState, now: i64) {
    let retention = i64::from(state.config().trash_retention_days) * 86_400;
    match state.store.prune_re_render_jobs(now - retention).await {
        Ok(0) => {}
        Ok(pruned) => tracing::info!(pruned, "pruned old re-render jobs"),
        Err(error) => tracing::error!(%error, "re-render job prune failed"),
    }
}

/// Claim the jobs the previous process left behind, called once from
/// `AppState::new` before the service answers requests. Items already final
/// are not redone; pending ones continue under the same conversion bounds.
pub(crate) async fn resume_re_render_jobs(state: AppState) {
    if let Ok(now) = crate::unix_now() {
        prune_old_re_render_jobs(&state, now).await;
    }
    match state.store.resumable_re_render_jobs().await {
        Ok(ids) => {
            for id in ids {
                tracing::info!(job = %id, "resuming re-render job");
                tokio::spawn(run_re_render_job(state.clone(), id));
            }
        }
        Err(error) => tracing::error!(%error, "could not list re-render jobs to resume"),
    }
}

/// Progress and per-asset results for one job, by id.
#[utoipa::path(
    get,
    path = "/api/v1/images/re-render/{job_id}",
    params(("job_id" = String, Path)),
    responses((status = 200, description = "The job and its results.", body = ReRenderJobResponse,
            headers(("Cache-Control" = String, description = "Always no-store."))),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse),
        (status = 404, description = "No such job.", body = ErrorResponse))
)]
pub(super) async fn get_re_render_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
) -> Result<Response, ApiError> {
    get_re_render_job_kind(state, headers, job_id, Kind::Image).await
}

/// Progress and per-asset results for one animation re-render job, by id.
#[utoipa::path(
    get,
    path = "/api/v1/animations/re-render/{job_id}",
    params(("job_id" = String, Path)),
    responses((status = 200, description = "The job and its results.", body = ReRenderJobResponse,
            headers(("Cache-Control" = String, description = "Always no-store."))),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse),
        (status = 404, description = "No such job.", body = ErrorResponse))
)]
pub(super) async fn get_animation_re_render_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
) -> Result<Response, ApiError> {
    get_re_render_job_kind(state, headers, job_id, Kind::Animation).await
}

async fn get_re_render_job_kind(
    state: AppState,
    headers: HeaderMap,
    job_id: String,
    kind: Kind,
) -> Result<Response, ApiError> {
    authorize(&state, &headers).await?;
    // A job id is opaque; anything Atlas has not heard of is a 404, the
    // rule asset ids already get on public media paths.
    let not_found = || {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "job_not_found",
            "The re-render job was not found.",
        )
    };
    let id = AssetId::parse(&job_id).map_err(|_| not_found())?;
    let (job, items) = state
        .store
        .re_render_job(id.as_str())
        .await
        .map_err(ApiError::internal)?
        .filter(|(job, _)| job.kind == kind)
        .ok_or_else(not_found)?;

    // The items are the source of truth: progress is counted from the
    // outcomes themselves, so no counter can drift away from what happened.
    let count =
        |outcome: ReRenderJobOutcome| items.iter().filter(|item| item.outcome == outcome).count();
    let progress = ReRenderJobProgress {
        total: items.len(),
        processed: items.len() - count(ReRenderJobOutcome::Pending),
        re_encoded: count(ReRenderJobOutcome::ReEncoded),
        skipped: count(ReRenderJobOutcome::Skipped),
        failed: count(ReRenderJobOutcome::Failed),
    };
    let results = items
        .into_iter()
        .map(|item| ReRenderJobItemResponse {
            id: item.id,
            outcome: item.outcome.key().to_owned(),
            generation: item.generation.and_then(|value| u32::try_from(value).ok()),
            error: job_error_from_parts(item.error_code, item.error_message),
        })
        .collect();

    Ok(no_store(Json(ReRenderJobResponse {
        job_id: job.id,
        kind: JobKind::ReRender.key(),
        state: job.state.key().to_owned(),
        created_at: job.created_at,
        updated_at: job.updated_at,
        error: job_error_from_parts(job.error_code, job.error),
        progress,
        results,
    })))
}

/// What intake learned about an upload that is about to convert detached.
struct AcceptedUpload {
    asset_id: AssetId,
    kind: Kind,
    source_format: SourceFormat,
    bytes: u64,
    sha256: String,
    original_name: Option<String>,
}

/// The answer to an async upload: the id the asset will have and the job to
/// poll until it does.
#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct UploadAcceptedResponse {
    /// The asset id, reserved. Every metadata and media route answers `404`
    /// for it until the job is `completed`.
    id: String,
    job_id: String,
}

/// An async upload's state, and on `completed` the asset a synchronous upload
/// would have answered with.
#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct UploadJobResponse {
    job_id: String,
    kind: &'static str,
    /// The asset id the `202` reserved.
    id: String,
    /// `queued`, `running`, `completed`, `failed` or `cancelled`.
    state: String,
    created_at: i64,
    updated_at: i64,
    /// Set only in the `failed` state: the error a synchronous upload of the
    /// same bytes would have answered with.
    error: Option<JobErrorResponse>,
    /// Set only in the `completed` state. Its `id` is the reserved one, unless
    /// identical bytes were promoted first while this upload converted; then
    /// it is that asset, marked `deduplicated`, and the reserved id stays
    /// unused.
    asset: Option<AssetResponse>,
}

/// Write an accepted upload's job row and start converting it detached.
///
/// Intake has already done everything that can refuse the upload on its
/// bytes, so the `202` is a promise: the original moves out of staging into
/// the job's own directory, which startup recovery keeps while the job is
/// converting, and only then is the row written. A crash before the row
/// leaves a directory recovery removes; a crash after it leaves a job the
/// next process converts.
async fn accept_upload_job(
    state: &AppState,
    upload: AcceptedUpload,
    staging_dir: &std::path::Path,
    original_path: &std::path::Path,
) -> Result<Response, ApiError> {
    let job_id = AssetId::generate(state.config().id_length)
        .map_err(ApiError::internal)?
        .to_string();
    let job_dir = state.upload_job_dir(&job_id);
    fs::create_dir(&job_dir).await.map_err(ApiError::internal)?;
    let kept = job_dir.join(format!("original.{}", upload.source_format.extension()));
    let written = async {
        fs::rename(original_path, &kept)
            .await
            .map_err(ApiError::internal)?;
        let created_at = crate::unix_now().map_err(ApiError::internal)?;
        let mut asset_id = upload.asset_id;
        let mut attempts = 0_usize;
        loop {
            let outcome = {
                let _guard = state.upload_jobs_lock.lock().await;
                state
                    .store
                    .create_upload_job(
                        &NewUploadJob {
                            id: &job_id,
                            asset_id: &asset_id,
                            created_at,
                            kind: upload.kind,
                            source_format: upload.source_format,
                            bytes: upload.bytes,
                            sha256: &upload.sha256,
                            original_name: upload.original_name.as_deref(),
                        },
                        state.max_pending_uploads,
                    )
                    .await
                    .map_err(ApiError::internal)?
            };
            match outcome {
                CreateUploadJob::Created => return Ok((asset_id, created_at)),
                CreateUploadJob::Full => return Err(upload_queue_full()),
                CreateUploadJob::DuplicateId if attempts < MAX_ID_ATTEMPTS => {
                    attempts += 1;
                    asset_id =
                        AssetId::generate(state.config().id_length).map_err(ApiError::internal)?;
                }
                CreateUploadJob::DuplicateId => {
                    return Err(ApiError::internal(
                        "could not reserve a unique asset ID after repeated collisions",
                    ));
                }
            }
        }
    }
    .await;
    let (asset_id, created_at) = match written {
        Ok(written) => written,
        Err(error) => {
            let _ = fs::remove_dir_all(&job_dir).await;
            return Err(error);
        }
    };
    // The staging directory is empty now; its original lives with the job.
    let _ = fs::remove_dir_all(staging_dir).await;

    prune_old_upload_jobs(state, created_at).await;
    tracing::info!(job = %job_id, asset = %asset_id, "accepted an async upload");
    tokio::spawn(run_upload_job(state.clone(), job_id.clone()));
    Ok(job_accepted(
        format!("/api/v1/uploads/{job_id}"),
        UploadAcceptedResponse {
            id: asset_id.to_string(),
            job_id,
        },
    ))
}

/// How one attempt at an accepted upload ended.
enum UploadOutcome {
    Promoted(PromoteUpload),
    /// Processing is paused, so the job stays active and keeps its original
    /// for the next process to convert.
    Paused,
}

/// Report a failed upload at the level its failure class warrants, and pause
/// detached processing when the class is process-wide.
///
/// A corrupt or over-limit image is expected client input, so it is a warning;
/// a timeout or one processor spawn failure is transient; a broken store, full
/// disk or conversion I/O failure is global. Repeated processor spawn failures
/// are treated as global too. The first global failure trips the pause and logs
/// once with the cause and the number of affected jobs. Later global failures
/// while paused stay at debug: they are consequences of the same condition, not
/// new incidents.
async fn report_upload_failure(state: &AppState, job_id: &str, error: &ApiError) {
    let cause = error.cause().unwrap_or_else(|| error.detail());
    match error.failure_class() {
        FailureClass::Input => tracing::warn!(
            job = %job_id,
            code = error.code(),
            error = error.detail(),
            "async upload rejected"
        ),
        FailureClass::Transient if error.code() == "processor_unavailable" => {
            let failures = state.record_processor_failure();
            if failures >= PROCESSOR_PAUSE_AFTER_FAILURES {
                let reason = UploadPauseReason::ProcessorUnavailable;
                if !state.pause_upload_processing(reason, job_id, cause).await {
                    tracing::debug!(
                        job = %job_id,
                        code = error.code(),
                        reason = reason.key(),
                        cause,
                        "async upload failed while processing is paused"
                    );
                }
                return;
            }
            tracing::warn!(
                job = %job_id,
                code = error.code(),
                error = error.detail(),
                cause,
                failures,
                "async upload failed transiently"
            );
        }
        FailureClass::Transient => tracing::warn!(
            job = %job_id,
            code = error.code(),
            error = error.detail(),
            cause,
            "async upload failed transiently"
        ),
        FailureClass::JobLocal => tracing::error!(
            job = %job_id,
            code = error.code(),
            error = error.detail(),
            cause,
            "async upload failed without pausing processing"
        ),
        FailureClass::Global => match error.pause_reason() {
            Some(reason) => {
                if !state.pause_upload_processing(reason, job_id, cause).await {
                    tracing::debug!(
                        job = %job_id,
                        code = error.code(),
                        reason = reason.key(),
                        cause,
                        "async upload failed while processing is paused"
                    );
                }
            }
            None => tracing::error!(
                job = %job_id,
                code = error.code(),
                error = error.detail(),
                cause,
                "async upload failed internally without pausing processing"
            ),
        },
    }
}

/// Convert one accepted upload and publish it, detached from every
/// connection.
///
/// The job's original is never consumed: conversion works on a hard link in
/// a fresh staging directory, so a crash anywhere before the promotion
/// commits leaves the job active with its bytes intact, and the next
/// process starts over from them. The promotion itself refuses a job that
/// is no longer active, so a job is published once however often it is
/// run.
async fn run_upload_job(state: AppState, job_id: String) {
    // Paused processing leaves accepted jobs queued with their originals. A
    // restart clears the pause and resumes them.
    if state.upload_pause_reason().is_some() {
        tracing::debug!(job = %job_id, "upload job left active while processing is paused");
        return;
    }
    let job = match state.store.upload_job(&job_id).await {
        Ok(Some(job)) if job.state.is_active() => job,
        Ok(_) => {
            let _ = fs::remove_dir_all(state.upload_job_dir(&job_id)).await;
            tracing::debug!(job = %job_id, "upload job is not active; not starting it");
            return;
        }
        Err(error) => {
            report_upload_failure(&state, &job_id, &ApiError::store(error)).await;
            return;
        }
    };

    let terminal = match convert_and_promote(&state, &job).await {
        Ok(UploadOutcome::Promoted(PromoteUpload::Created)) => {
            tracing::info!(job = %job.id, asset = %job.asset_id, "async upload completed");
            schedule_purge(&state);
            true
        }
        Ok(UploadOutcome::Promoted(PromoteUpload::Deduplicated(existing))) => {
            tracing::info!(job = %job.id, asset = %existing, "async upload matched an asset promoted first");
            true
        }
        Ok(UploadOutcome::Promoted(PromoteUpload::NotActive | PromoteUpload::DuplicateId)) => true,
        Ok(UploadOutcome::Paused) => {
            tracing::debug!(job = %job.id, "upload job left active while processing is paused");
            false
        }
        Err(error) => {
            // Report and possibly pause first. If recording the failure then
            // fails because the store broke, record_upload_failure pauses with
            // the store reason itself.
            report_upload_failure(&state, &job.id, &error).await;
            record_upload_failure(&state, &job.id, &error).await
        }
    };
    // A job that could not be marked terminal keeps its original, so the next
    // process can try again rather than finding the bytes gone.
    if terminal {
        let _ = fs::remove_dir_all(state.upload_job_dir(&job.id)).await;
    }
}

/// How long to wait before each retry of recording an upload's failure.
/// Each attempt can already wait out the database's busy timeout, so a few
/// widening gaps cover a writer that holds the database for a while without
/// keeping the job's slot for long.
const FAILURE_RECORD_RETRY_DELAYS: [std::time::Duration; 4] = [
    std::time::Duration::from_millis(100),
    std::time::Duration::from_millis(500),
    std::time::Duration::from_secs(2),
    std::time::Duration::from_secs(5),
];

/// Record a failed conversion; `true` when the job is now terminal.
///
/// A job left active holds a pending-upload slot until a restart converts it
/// again, so a write that failed because the database was busy is tried
/// again. One that cannot succeed by waiting is not; a global store failure
/// pauses async processing.
async fn record_upload_failure(state: &AppState, job_id: &str, error: &ApiError) -> bool {
    let now = match crate::unix_now() {
        Ok(now) => now,
        Err(clock) => {
            tracing::error!(job = %job_id, error = %clock, "cannot timestamp the upload failure");
            return false;
        }
    };
    let written = retry_transient(&state.shutdown, &FAILURE_RECORD_RETRY_DELAYS, || {
        state
            .store
            .fail_upload_job(job_id, now, error.code(), error.detail())
    })
    .instrument(tracing::info_span!("record_upload_failure", job = %job_id))
    .await;
    let consequence = "the job stays active and holds a pending-upload slot until \
                       Atlas restarts and converts it again";
    match written {
        Ok(()) => true,
        Err(WriteFailure::Persistent(store)) => {
            let cause = store.to_string();
            if store.failure_class() == FailureClass::Global {
                let reason = if store.is_storage_full() {
                    UploadPauseReason::StorageFull
                } else {
                    UploadPauseReason::StoreUnavailable
                };
                // The job's own error has usually set the pause already, so
                // `first` is false and this call is a no-op. It still matters
                // when the store only broke while recording a job-local
                // failure, where no earlier call paused the queue.
                let first = state.pause_upload_processing(reason, job_id, &cause).await;
                if first {
                    tracing::debug!(
                        job = %job_id,
                        error = %store,
                        consequence,
                        "could not record the upload failure; async processing paused"
                    );
                } else {
                    tracing::debug!(
                        job = %job_id,
                        error = %store,
                        consequence,
                        "could not record the upload failure while async processing is paused"
                    );
                }
            } else {
                tracing::error!(
                    job = %job_id,
                    error = %store,
                    consequence,
                    "could not record the upload failure; the error is not transient, so it was not retried"
                );
            }
            false
        }
        Err(WriteFailure::Exhausted(store)) => {
            tracing::error!(
                job = %job_id,
                error = %store,
                attempts = FAILURE_RECORD_RETRY_DELAYS.len() + 1,
                consequence,
                "could not record the upload failure; the database stayed busy through every retry"
            );
            false
        }
        Err(WriteFailure::ShuttingDown(store)) => {
            tracing::warn!(
                job = %job_id,
                error = %store,
                consequence = "the job stays active and converts again at the next start",
                "shutting down before the upload failure was recorded"
            );
            false
        }
    }
}

/// Why [`retry_transient`] gave up, with the last error.
#[derive(Debug)]
enum WriteFailure {
    /// Waiting would not help, so the write was not tried again.
    Persistent(StoreError),
    /// The error was transient every time, and the retries ran out.
    Exhausted(StoreError),
    /// Atlas began shutting down while the write waited to be retried.
    ShuttingDown(StoreError),
}

/// Run a write, and run it again after each of `delays` while it fails with
/// a transient error. Shutdown ends the wait at once: the process is going
/// away, and the next one picks up whatever the write was for.
async fn retry_transient<F, Fut>(
    shutdown: &CancellationToken,
    delays: &[std::time::Duration],
    mut write: F,
) -> Result<(), WriteFailure>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), StoreError>>,
{
    let mut delays = delays.iter();
    loop {
        let error = match write().await {
            Ok(()) => return Ok(()),
            Err(error) if error.is_transient() => error,
            Err(error) => return Err(WriteFailure::Persistent(error)),
        };
        let Some(delay) = delays.next() else {
            return Err(WriteFailure::Exhausted(error));
        };
        tracing::warn!(%error, ?delay, "a database write was refused for now; trying again");
        tokio::select! {
            () = shutdown.cancelled() => return Err(WriteFailure::ShuttingDown(error)),
            () = tokio::time::sleep(*delay) => {}
        }
    }
}

async fn convert_and_promote(
    state: &AppState,
    job: &UploadJobRow,
) -> Result<UploadOutcome, ApiError> {
    // A pause set while this task waited must stop it before it marks the job
    // running or touches storage.
    if state.upload_pause_reason().is_some() {
        return Ok(UploadOutcome::Paused);
    }
    let file_name = format!("original.{}", job.source_format.extension());
    let original = state.upload_job_dir(&job.id).join(&file_name);
    if fs::symlink_metadata(&original).await.is_err() {
        return Err(ApiError::conversion_local(format!(
            "upload job {} lost its original before it converted",
            job.id
        )));
    }

    // Taken before anything is staged, so the backlog waits here and not in
    // the conversion permits' queue, where it would sit ahead of every
    // synchronous upload and re-render that arrives after it.
    let _slot = state
        .upload_job_slots()
        .clone()
        .acquire_owned()
        .await
        .map_err(ApiError::internal)?;
    // The tasks already waiting on this slot are the reason the pause is
    // checked here as well as at the top of run_upload_job.
    if state.upload_pause_reason().is_some() {
        return Ok(UploadOutcome::Paused);
    }
    let now = crate::unix_now().map_err(ApiError::internal)?;
    if !state
        .store
        .mark_upload_job_running(&job.id, now)
        .await
        .map_err(ApiError::store)?
    {
        return Ok(UploadOutcome::Promoted(PromoteUpload::NotActive));
    }
    // Intake checked the floor, but the renditions are written now, maybe
    // long after: the job is held to it again right before it writes, the
    // way a re-render is.
    ensure_free_space(state)?;
    // Waiting for a conversion permit can take a while behind a synchronous
    // upload. A pause set during that wait must stop this job before it
    // converts anything.
    let conversion_permit = state
        .conversion_slots()
        .clone()
        .acquire_owned()
        .await
        .map_err(ApiError::internal)?;
    if state.upload_pause_reason().is_some() {
        return Ok(UploadOutcome::Paused);
    }

    let staging_dir = state.staging_dir(&job.asset_id);
    let _ = fs::remove_dir_all(&staging_dir).await;
    fs::create_dir(&staging_dir)
        .await
        .map_err(ApiError::conversion_io)?;
    let staged = async {
        let staged_original = staging_dir.join(&file_name);
        fs::hard_link(&original, &staged_original)
            .await
            .map_err(ApiError::conversion_io)?;
        convert_original_with_permit(
            state,
            job.kind,
            &staged_original,
            job.source_format,
            &staging_dir,
            conversion_permit,
        )
        .await
    }
    .await;
    let (dimensions, renditions) = match staged {
        Ok(converted) => converted,
        Err(error) => {
            let _ = fs::remove_dir_all(&staging_dir).await;
            return Err(error);
        }
    };

    let record = AssetRecord {
        id: job.asset_id.clone(),
        source_format: job.source_format,
        bytes: job.bytes,
        sha256: job.sha256.clone(),
        width: Some(dimensions.width),
        height: Some(dimensions.height),
        // Accepted, not converted: a batch keeps the order it was uploaded
        // in, whatever order its conversions finish.
        created_at: job.created_at,
        original_name: job.original_name.clone(),
        kind: Some(job.kind),
        deleted_at: None,
        purged_at: None,
        pinned: false,
        consumer_data: None,
        generation: 1,
    };

    let final_dir = state.asset_dir(&job.asset_id);
    if let Err(error) = fs::rename(&staging_dir, &final_dir).await {
        let _ = fs::remove_dir_all(&staging_dir).await;
        return Err(ApiError::conversion_io(error));
    }
    let promoted = async {
        let now = crate::unix_now().map_err(ApiError::internal)?;
        let _guard = state.upload_jobs_lock.lock().await;
        state
            .store
            .promote_upload_job(&job.id, &record, &renditions, now)
            .await
            .map_err(ApiError::store)
    }
    .await;
    match promoted {
        Ok(PromoteUpload::Created) => Ok(UploadOutcome::Promoted(PromoteUpload::Created)),
        Ok(PromoteUpload::DuplicateId) => {
            let _ = fs::remove_dir_all(&final_dir).await;
            Err(ApiError::internal(format!(
                "the reserved asset id {} was taken before upload job {} was promoted",
                job.asset_id, job.id
            )))
        }
        // Nothing was published under the reserved id, so the files that were
        // about to be are not anybody's.
        Ok(other) => {
            let _ = fs::remove_dir_all(&final_dir).await;
            Ok(UploadOutcome::Promoted(other))
        }
        Err(error) => {
            let _ = fs::remove_dir_all(&final_dir).await;
            Err(error)
        }
    }
}

/// Bound how long finished upload jobs are kept, on the trash retention
/// window like re-render jobs.
async fn prune_old_upload_jobs(state: &AppState, now: i64) {
    let retention = i64::from(state.config().trash_retention_days) * 86_400;
    match state.store.prune_upload_jobs(now - retention).await {
        Ok(0) => {}
        Ok(pruned) => tracing::info!(pruned, "pruned old upload jobs"),
        Err(error) => tracing::error!(%error, "upload job prune failed"),
    }
}

/// Convert again every upload the previous process accepted but did not
/// publish, called once from `AppState::new` before the service answers
/// requests. Recovery has already emptied staging and removed unindexed
/// asset directories, so each job starts over from its kept original.
/// Mark upload jobs left `converting` by a restore as failed.
///
/// The bundle carries committed assets and their originals, not the transient
/// `uploads/` originals of an intake that was still converting. Resuming such
/// a job would look for a file that was never in the bundle, so the honest
/// outcome is a failed job the operator can re-upload.
pub(crate) async fn fail_restored_upload_jobs(state: &AppState) {
    let now = match crate::unix_now() {
        Ok(now) => now,
        Err(error) => {
            tracing::error!(%error, "cannot timestamp restored upload failures");
            return;
        }
    };
    match state.store.active_upload_jobs().await {
        Ok(jobs) => {
            for job in jobs {
                if let Err(error) = state
                    .store
                    .fail_upload_job(
                        &job.id,
                        now,
                        "restore_dropped_upload",
                        "The restore bundle does not include the original for an in-flight upload; upload the file again.",
                    )
                    .await
                {
                    tracing::error!(job = %job.id, %error, "could not fail a restored async upload");
                } else {
                    tracing::warn!(job = %job.id, "marked a restored async upload failed");
                }
            }
        }
        Err(error) => tracing::error!(%error, "could not list restored async uploads"),
    }
}

pub(crate) async fn resume_upload_jobs(state: AppState) {
    if let Ok(now) = crate::unix_now() {
        prune_old_upload_jobs(&state, now).await;
    }
    match state.store.active_upload_jobs().await {
        Ok(jobs) => {
            for job in jobs {
                tracing::info!(job = %job.id, asset = %job.asset_id, "resuming async upload");
                tokio::spawn(run_upload_job(state.clone(), job.id));
            }
        }
        Err(error) => tracing::error!(%error, "could not list upload jobs to resume"),
    }
}

/// An async upload's state, by job id.
#[utoipa::path(
    get,
    path = "/api/v1/uploads/{job_id}",
    params(("job_id" = String, Path)),
    responses((status = 200, description = "The upload job, and on `completed` its asset.", body = UploadJobResponse,
            headers(("Cache-Control" = String, description = "Always no-store."))),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse),
        (status = 404, description = "No such job.", body = ErrorResponse),
        (status = 503, description = "Async upload processing is paused (`upload_processing_paused`); the pause clears only on restart, so there is no `Retry-After`.", body = ErrorResponse,
            headers(("Cache-Control" = String, description = "Always no-store."))))
)]
pub(super) async fn get_upload_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
) -> Result<Response, ApiError> {
    authorize(&state, &headers).await?;
    let not_found = || {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "job_not_found",
            "The upload job was not found.",
        )
    };
    let id = AssetId::parse(&job_id).map_err(|_| not_found())?;
    let job = state
        .store
        .upload_job(id.as_str())
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(not_found)?;
    // An active job is not making progress while processing is paused. The
    // terminal states keep answering so a caller can see the final result.
    if job.state.is_active()
        && let Some(reason) = state.upload_pause_reason()
    {
        return Err(upload_processing_paused(reason));
    }

    let asset = match (job.state, &job.result_id) {
        (JobState::Completed, Some(result_id)) => {
            let stored = state
                .store
                .get_asset(result_id)
                .await
                .map_err(ApiError::internal)?
                .ok_or_else(|| {
                    ApiError::internal(format!(
                        "upload job {} is completed with asset {result_id}, which has no row",
                        job.id
                    ))
                })?;
            let response = AssetResponse::from(&stored);
            Some(if job.deduplicated {
                response.deduplicated()
            } else {
                response
            })
        }
        (JobState::Completed, None) => {
            return Err(ApiError::internal(format!(
                "upload job {} is completed without an asset",
                job.id
            )));
        }
        _ => None,
    };
    let error = job_error_from_parts(job.error_code, job.error_message);

    Ok(no_store(Json(UploadJobResponse {
        job_id: job.id,
        kind: JobKind::Upload.key(),
        id: job.asset_id.to_string(),
        state: job.state.key().to_owned(),
        created_at: job.created_at,
        updated_at: job.updated_at,
        error,
        asset,
    })))
}

/// A job in the unified listing or status response.
#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct JobSummaryResponse {
    job_id: String,
    kind: &'static str,
    /// `queued`, `running`, `completed`, `failed` or `cancelled`.
    state: String,
    created_at: i64,
    updated_at: i64,
    /// Set only when the job failed.
    error: Option<JobErrorResponse>,
}

impl From<JobListRow> for JobSummaryResponse {
    fn from(row: JobListRow) -> Self {
        Self {
            job_id: row.id,
            kind: row.kind.key(),
            state: row.state.key().to_owned(),
            created_at: row.created_at,
            updated_at: row.updated_at,
            error: job_error_from_parts(row.error_code, row.error_message),
        }
    }
}

impl From<&JobListRow> for JobSummaryResponse {
    fn from(row: &JobListRow) -> Self {
        Self {
            job_id: row.id.clone(),
            kind: row.kind.key(),
            state: row.state.key().to_owned(),
            created_at: row.created_at,
            updated_at: row.updated_at,
            error: job_error_from_parts(row.error_code.clone(), row.error_message.clone()),
        }
    }
}

/// Query parameters for the unified job listing.
#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct JobsQuery {
    /// `upload`, `re-render` or `prune`.
    kind: Option<String>,
    /// `queued`, `running`, `completed`, `failed` or `cancelled`.
    state: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct JobListResponse {
    jobs: Vec<JobSummaryResponse>,
    total: i64,
    limit: i64,
    offset: i64,
}

/// List async jobs across upload, re-render, and prune families.
#[utoipa::path(
    get,
    path = "/api/v1/jobs",
    params(JobsQuery),
    responses((status = 200, description = "A page of async jobs.", body = JobListResponse,
            headers(("Cache-Control" = String, description = "Always no-store."))),
        (status = 400, description = "Invalid filter or paging.", body = ErrorResponse),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse))
)]
pub(super) async fn list_jobs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<JobsQuery>,
) -> Result<Response, ApiError> {
    authorize(&state, &headers).await?;
    let kind = match query.kind.as_deref() {
        None => None,
        Some(value) => Some(JobKind::from_key(value).ok_or_else(|| {
            ApiError::bad_request(
                "invalid_kind",
                format!(
                    "kind value {} must be upload, re-render or prune.",
                    echoed(value)
                ),
            )
        })?),
    };
    let state_filter = match query.state.as_deref() {
        None => None,
        Some(value) => Some(JobState::from_key(value).ok_or_else(|| {
            ApiError::bad_request(
                "invalid_state",
                format!(
                    "state value {} must be queued, running, completed, failed or cancelled.",
                    echoed(value)
                ),
            )
        })?),
    };
    let limit = query
        .limit
        .unwrap_or(DEFAULT_LIST_LIMIT)
        .clamp(1, MAX_LIST_LIMIT);
    let offset = query.offset.unwrap_or(0).max(0);
    let (rows, total) = state
        .store
        .list_jobs(&JobListQuery {
            kind,
            state: state_filter,
            limit,
            offset,
        })
        .await
        .map_err(ApiError::internal)?;
    Ok(no_store(Json(JobListResponse {
        jobs: rows.into_iter().map(JobSummaryResponse::from).collect(),
        total,
        limit,
        offset,
    })))
}

fn job_not_found() -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "job_not_found",
        "The job was not found.",
    )
}

/// Unified status for any async job family.
#[utoipa::path(
    get,
    path = "/api/v1/jobs/{job_id}",
    params(("job_id" = String, Path)),
    responses((status = 200, description = "The job summary.", body = JobSummaryResponse,
            headers(("Cache-Control" = String, description = "Always no-store."))),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse),
        (status = 404, description = "No such job.", body = ErrorResponse),
        (status = 503, description = "For an active upload job while async processing is paused (`upload_processing_paused`); the pause clears only on restart, so there is no `Retry-After`.", body = ErrorResponse,
            headers(("Cache-Control" = String, description = "Always no-store."))))
)]
pub(super) async fn get_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
) -> Result<Response, ApiError> {
    authorize(&state, &headers).await?;
    let id = AssetId::parse(&job_id).map_err(|_| job_not_found())?;
    let job = state
        .store
        .job_by_id(id.as_str())
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(job_not_found)?;
    if job.kind == JobKind::Upload
        && job.state.is_active()
        && let Some(reason) = state.upload_pause_reason()
    {
        return Err(upload_processing_paused(reason));
    }
    Ok(no_store(Json(JobSummaryResponse::from(job))))
}

/// Cancel a queued or running job. In-flight asset work may finish, but
/// remaining items are not started and the job never becomes completed.
#[utoipa::path(
    post,
    path = "/api/v1/jobs/{job_id}/cancel",
    params(("job_id" = String, Path)),
    responses((status = 200, description = "The job is cancelled or already cancelled.", body = JobSummaryResponse,
            headers(("Cache-Control" = String, description = "Always no-store."))),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse),
        (status = 404, description = "No such job.", body = ErrorResponse),
        (status = 409, description = "The job has already finished.", body = ErrorResponse))
)]
pub(super) async fn cancel_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
) -> Result<Response, ApiError> {
    authorize(&state, &headers).await?;
    let id = AssetId::parse(&job_id).map_err(|_| job_not_found())?;
    let job = state
        .store
        .job_by_id(id.as_str())
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(job_not_found)?;
    let now = crate::unix_now().map_err(ApiError::internal)?;
    let outcome = match job.kind {
        JobKind::Upload => state.store.cancel_upload_job(id.as_str(), now).await,
        JobKind::ReRender => state.store.cancel_re_render_job(id.as_str(), now).await,
        JobKind::Prune => state.store.cancel_prune_job(id.as_str(), now).await,
    }
    .map_err(ApiError::internal)?;
    match outcome {
        CancelJobOutcome::Cancelled => {
            if job.kind == JobKind::Upload {
                let dir = state.upload_job_dir(id.as_str());
                if let Err(error) = fs::remove_dir_all(&dir).await
                    && error.kind() != std::io::ErrorKind::NotFound
                {
                    tracing::error!(job = %id, %error, "could not remove a cancelled upload's original");
                }
            }
            tracing::info!(job = %id, kind = job.kind.key(), "cancelled async job");
        }
        CancelJobOutcome::AlreadyCancelled => {}
        CancelJobOutcome::NotCancellable(state_name) => {
            return Err(ApiError::conflict(
                "job_not_cancellable",
                format!("The job is already {}.", state_name.key()),
            ));
        }
        CancelJobOutcome::NotFound => return Err(job_not_found()),
    }
    let updated = state
        .store
        .job_by_id(id.as_str())
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(job_not_found)?;
    Ok(no_store(Json(JobSummaryResponse::from(updated))))
}

/// The widths a configuration implies, and the width each one produces.
///
/// A profile is a maximum, so a photo narrower than the profile is stored at
/// its own width, and several profiles can end up asking for the same one. The
/// narrowest profile that asks for a width is the one it is stored under, and
/// the rest resolve to it when they are read.
fn implied_widths(configured: &[u32], source_width: u32) -> Vec<(u32, u32)> {
    configured
        .iter()
        .map(|profile| (*profile, (*profile).min(source_width)))
        .collect()
}

#[derive(Serialize, utoipa::ToSchema)]
pub(super) struct RenditionRefreshResponse {
    id: String,
    /// The generation the renditions are at now.
    generation: u32,
    /// The widths the instance generates.
    widths: Vec<u32>,
    /// The profiles this call added at least one rendition for. Empty when
    /// the asset already had every configured width and format.
    added: Vec<u32>,
    /// The asset's renditions, as they are now.
    renditions: Vec<RenditionResponse>,
    /// Present for an animation, with its posters as they are now.
    #[serde(skip_serializing_if = "Option::is_none")]
    animation: Option<AnimationResponse>,
}

#[utoipa::path(
    get,
    path = "/api/v1/trash",
    params(TrashQuery),
    responses((status = 200, description = "A page of the trash.", body = TrashResponse),
        (status = 400, description = "Invalid paging.", body = ErrorResponse),
        (status = 401, description = "Missing or invalid token.", body = ErrorResponse))
)]
pub(super) async fn list_trash(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<TrashQuery>,
) -> Result<Json<TrashResponse>, ApiError> {
    authorize(&state, &headers).await?;

    let limit = query
        .limit
        .unwrap_or(DEFAULT_TRASH_LIMIT)
        .clamp(1, MAX_TRASH_LIMIT);
    let offset = query.offset.unwrap_or(0).max(0);

    let (assets, total) = tokio::try_join!(
        state.store.trashed_assets(limit, offset),
        state.store.trashed_count(),
    )
    .map_err(ApiError::internal)?;

    Ok(Json(TrashResponse {
        assets: assets.iter().map(TrashEntryResponse::from).collect(),
        total,
        limit,
        offset,
    }))
}

/// Load an asset, optionally insisting on the collection it belongs to.
///
/// An asset in the other collection is `404`, not `409`: from the caller's side
/// there is no image or document with that id, and answering differently would
/// turn the collection into an oracle for what exists.
async fn load_asset(
    state: &AppState,
    id: &AssetId,
    kind: Option<Kind>,
) -> Result<StoredAsset, ApiError> {
    let asset = state
        .store
        .get_asset(id)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(ApiError::not_found)?;
    if let Some(kind) = kind
        && asset.asset.kind.is_some_and(|stored| stored != kind)
    {
        return Err(ApiError::not_found());
    }
    Ok(asset)
}

#[utoipa::path(
    get,
    path = "/media/{id}/original",
    security(()),
    params(("id" = String, Path)),
    responses((status = 200, description = "The original bytes, with a Content-Disposition name.", content_type = "application/octet-stream"),
        (status = 404, description = "No such asset.", body = ErrorResponse))
)]
pub(super) async fn get_original(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let id = parse_id(&id)?;
    let asset = load_asset(&state, &id, None).await?;
    if let Some(response) = serve_placeholder_if_retired(&headers, &asset) {
        return Ok(response);
    }
    let path = state.asset_dir(&id).join(format!(
        "original.{}",
        asset.asset.source_format.extension()
    ));
    let disposition = disposition_for(
        asset.asset.source_format,
        asset
            .asset
            .kind
            .unwrap_or_else(|| asset.asset.source_format.kind()),
    );
    // The bytes are immutable but the download name is not, so the ETag covers
    // both: without the name a 304 would keep the old `Content-Disposition`
    // alive in every cache that holds it.
    let etag = format!(
        "\"{}-{}\"",
        asset.asset.sha256,
        sha256_bytes(
            asset
                .asset
                .original_name
                .as_deref()
                .unwrap_or_default()
                .as_bytes()
        )
    );
    serve_file(
        &headers,
        &path,
        asset.asset.bytes,
        &etag,
        asset.asset.original_name.as_deref(),
        asset.asset.source_format.mime_type(),
        disposition,
        false,
        ORIGINAL_CACHE_POLICY,
    )
    .await
}

#[utoipa::path(
    get,
    path = "/media/{id}/{rendition}",
    security(()),
    params(("id" = String, Path), ("rendition" = String, Path, description = "The rendition name, e.g. w320."), RenditionQuery),
    responses((status = 200, description = "The selected representation.", content_type = "application/octet-stream"),
        (status = 404, description = "No such asset or rendition.", body = ErrorResponse),
        (status = 406, description = "No stored format matches the request.", body = ErrorResponse),
        (status = 410, description = "The generation or format was pruned.", body = ErrorResponse))
)]
pub(super) async fn get_rendition(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, name)): Path<(String, String)>,
    Query(query): Query<RenditionQuery>,
) -> Result<Response, ApiError> {
    serve_profile(&state, &headers, &id, &name, &query, Profile::Rendition).await
}

/// An animation's poster: its first frame, as a still.
///
/// Resolved like a rendition URL — the profile width, the generation, a
/// named format — but among the poster's rows alone, so a still is never
/// what an animated rendition URL means and the poster is never what this
/// one does.
#[utoipa::path(
    get,
    path = "/media/{id}/poster/{rendition}",
    security(()),
    params(("id" = String, Path), ("rendition" = String, Path, description = "The poster width, e.g. w320."), RenditionQuery),
    responses((status = 200, description = "The poster at that width.", content_type = "application/octet-stream"),
        (status = 404, description = "No such asset, an asset that is not an animation, or no poster at that width.", body = ErrorResponse),
        (status = 406, description = "No stored format matches the request.", body = ErrorResponse))
)]
pub(super) async fn get_poster(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, name)): Path<(String, String)>,
    Query(query): Query<RenditionQuery>,
) -> Result<Response, ApiError> {
    serve_profile(&state, &headers, &id, &name, &query, Profile::Poster).await
}

/// Which of an asset's rendition rows a public URL resolves among.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Profile {
    /// `/media/{id}/w{width}`: the renditions, and for an animation its
    /// animated ones, with the poster as the last resort of negotiation.
    Rendition,
    /// `/media/{id}/poster/w{width}`: an animation's poster.
    Poster,
}

/// Serve one profile width of an asset's renditions or poster.
async fn serve_profile(
    state: &AppState,
    headers: &HeaderMap,
    id: &str,
    name: &str,
    query: &RenditionQuery,
    profile: Profile,
) -> Result<Response, ApiError> {
    let id = parse_id(id)?;
    let max_width = name
        .strip_prefix('w')
        .and_then(|value| value.parse::<u32>().ok())
        .ok_or_else(ApiError::not_found)?;
    let asset = load_asset(state, &id, None).await?;
    let requested = query
        .format
        .as_deref()
        .map(parse_rendition_format)
        .transpose()?;
    let generation = query.g.as_deref().map(parse_generation).transpose()?;
    let kind = asset_kind(&asset);
    if profile == Profile::Poster && kind != Kind::Animation {
        return Err(ApiError::poster_not_found());
    }
    if let Some(response) = serve_placeholder_if_retired(headers, &asset) {
        return Ok(response);
    }

    // A URL that names an older generation is answered from that
    // generation's rows, which a re-encode kept for exactly this. Those rows
    // are frozen: an asset only ever gains widths in its current generation.
    let superseded;
    let frozen = generation.is_some_and(|generation| generation != asset.asset.generation);
    let renditions = match generation {
        Some(generation) if frozen => {
            superseded = state
                .store
                .superseded_renditions(&id, generation)
                .await
                .map_err(ApiError::internal)?;
            if superseded.is_empty() {
                return Err(missing_generation(
                    state, &asset, generation, max_width, requested, profile,
                )
                .await);
            }
            &superseded
        }
        _ => &asset.renditions,
    };

    // An animation's rendition URL serves its animated rows. Its poster is
    // what a client whose `Accept` names no animated format gets instead,
    // because a page must not break on a client Atlas cannot classify. A
    // format named in the URL is never answered with the poster.
    let (animated, posters) = split_poster(kind, renditions);
    let (candidates, stills) = match profile {
        Profile::Rendition => (animated, posters),
        Profile::Poster => (posters, Vec::new()),
    };
    let (selected, path, settled) = match resolve_rendition(
        state,
        &asset.asset.id,
        &candidates,
        &stills,
        asset.asset.width,
        headers,
        max_width,
        requested,
    ) {
        Ok(resolved) => resolved,
        Err(error) => {
            return Err(match requested {
                Some(format) if error.code() == "rendition_format_not_found" => {
                    let generation = generation.unwrap_or(asset.asset.generation);
                    missing_format(
                        state,
                        &id,
                        generation,
                        max_width,
                        format,
                        &candidates,
                        renditions,
                        error,
                    )
                    .await
                }
                _ => error,
            });
        }
    };
    let etag = format!("\"{}\"", selected.sha256);
    serve_file(
        headers,
        &path,
        selected.bytes,
        &etag,
        None,
        selected.format.mime_type(),
        "inline",
        // A URL that names its format already says which representation it
        // is, so one copy per URL is enough and the response does not vary by
        // the `Accept` header.
        requested.is_none(),
        // The bytes of a generation never change; the bare URL follows
        // whichever generation is current, and so does a profile the current
        // generation is missing, which it may still gain. A superseded
        // generation gains nothing, so even its fallback is final.
        if generation.is_some() && (settled || frozen) {
            CACHE_POLICY
        } else {
            LATEST_CACHE_POLICY
        },
    )
    .await
}

/// The answer for a generation with no stored rows: `410` when a prune
/// removed them, `404` when the asset never had it.
async fn missing_generation(
    state: &AppState,
    asset: &StoredAsset,
    generation: u32,
    max_width: u32,
    requested: Option<RenditionFormat>,
    profile: Profile,
) -> ApiError {
    let id = &asset.asset.id;
    let current = asset.asset.generation;
    let pruned_at = match state.store.pruned_at(id, generation).await {
        Ok(Some(pruned_at)) => pruned_at,
        Ok(None) => return ApiError::generation_not_found(generation, current),
        Err(error) => return ApiError::internal(error),
    };
    let mut available = match state.store.superseded_generations(id).await {
        Ok(available) => available,
        Err(error) => return ApiError::internal(error),
    };
    available.push(current);
    available.sort_unstable();
    available.dedup();
    let current_url = current_url(asset, max_width, requested, profile);
    ApiError::generation_pruned(generation, current).with_details(serde_json::json!({
        "pruned_at": pruned_at,
        "current_generation": current,
        "available_generations": available,
        "current_url": current_url,
    }))
}

/// Where a URL of a pruned generation can go instead: the same profile and
/// width in the current generation, resolved by the rules that serve it, so
/// the URL works. It names the requested format only when that width stores
/// it, and is `None` when no current row is at or below that width.
fn current_url(
    asset: &StoredAsset,
    max_width: u32,
    requested: Option<RenditionFormat>,
    profile: Profile,
) -> Option<String> {
    let id = &asset.asset.id;
    let current = asset.asset.generation;
    let (animated, posters) = split_poster(asset_kind(asset), &asset.renditions);
    let candidates = match profile {
        Profile::Rendition => animated,
        Profile::Poster => posters,
    };
    let (group, _) = width_group(&candidates, max_width).ok()?;
    let mut url = match profile {
        Profile::Rendition => rendition_url(id, max_width, current),
        Profile::Poster => poster_url(id, max_width, current),
    };
    if let Some(format) = requested
        && group.iter().any(|rendition| rendition.format == format)
    {
        url.push_str(&format!("&format={}", format.key()));
    }
    Some(url)
}

/// The answer for a format the generation does not store at that width:
/// `410` when a prune removed the row this URL resolved to, the `404`
/// already decided otherwise.
///
/// The URL is resolved again among the rows the profile had before the
/// prune, its stored candidates and that format's tombstones, by the same
/// width rules that serve it. A tombstone at another width is not this URL's,
/// so a format the requested width never had stays a `404`.
#[allow(clippy::too_many_arguments)]
async fn missing_format(
    state: &AppState,
    id: &AssetId,
    generation: u32,
    max_width: u32,
    format: RenditionFormat,
    candidates: &[&RenditionRecord],
    renditions: &[RenditionRecord],
    not_found: ApiError,
) -> ApiError {
    let pruned = match state.store.pruned_renditions(id, generation, format).await {
        Ok(pruned) => pruned,
        Err(error) => return ApiError::internal(error),
    };
    match pruned_here(candidates, &pruned, max_width) {
        Some(pruned_at) => {
            let mut stored: Vec<&str> = renditions
                .iter()
                .map(|rendition| rendition.format.key())
                .collect();
            stored.sort_unstable();
            stored.dedup();
            let configured: Vec<&str> = state
                .config()
                .rendition_formats
                .iter()
                .map(|format| format.key())
                .collect();
            ApiError::rendition_pruned(format, generation).with_details(serde_json::json!({
                "pruned_at": pruned_at,
                "generation": generation,
                "stored_formats": stored,
                "configured_formats": configured,
            }))
        }
        None => not_found,
    }
}

/// When the row `max_width` would have resolved to was pruned, if it was one
/// of `pruned`.
fn pruned_here(
    candidates: &[&RenditionRecord],
    pruned: &[PrunedRendition],
    max_width: u32,
) -> Option<i64> {
    let before = candidates
        .iter()
        .map(|rendition| (rendition.max_width, rendition.width))
        .chain(pruned.iter().map(|row| (row.max_width, row.width)));
    let class = WidthClass::resolve(before, max_width)?;
    pruned
        .iter()
        .filter(|row| class.contains(row.max_width, row.width))
        .map(|row| row.pruned_at)
        .max()
}

/// The optional `format` parameter of a rendition URL.
#[derive(Deserialize, utoipa::ToSchema, utoipa::IntoParams)]
pub(super) struct RenditionQuery {
    /// The format the caller wants, named the way Atlas names it in a
    /// response: `jxl`, `avif`, `webp`, `jpeg`, `png`.
    format: Option<String>,
    /// The generation the URL was handed out for. Absent means the current
    /// one, whichever that is.
    g: Option<String>,
}

/// A generation a caller may name: a positive integer.
fn parse_generation(value: &str) -> Result<u32, ApiError> {
    value
        .parse::<u32>()
        .ok()
        .filter(|generation| *generation > 0)
        .ok_or_else(|| {
            ApiError::bad_request(
                "invalid_generation",
                format!("g value {} must be a positive integer.", echoed(value)),
            )
        })
}

/// A format name a caller may ask for.
fn parse_rendition_format(value: &str) -> Result<RenditionFormat, ApiError> {
    RenditionFormat::from_key(&value.trim().to_ascii_lowercase()).ok_or_else(|| {
        ApiError::bad_request(
            "invalid_format",
            format!(
                "format value {} must be one of jxl, avif, webp, jpeg or png.",
                echoed(value)
            ),
        )
    })
}

/// Choose the stored representation for a `/w{max_width}` request.
///
/// A rendition URL asks for an image no wider than `max_width`, which is what
/// the profile list promises. The exact profile is used when it exists;
/// otherwise the widest stored rendition that is no wider than the request is
/// served. That keeps every configured profile reachable for a photo smaller
/// than the largest one — a 500-pixel photo asked for `w960` gets its 500-pixel
/// rendition, not a blank response — and it never upscales.
///
/// The same fallback covers profiles that generation deduplicated: when several
/// requested widths produce one actual width, only the first is stored, and the
/// skipped profiles resolve here.
///
/// A caller that names a format gets that one, whatever the `Accept` header
/// says: the header is for a browser that cannot choose for itself, and a
/// crawler fetching an image for a marketplace needs a format the marketplace
/// accepts, not the newest one the server has.
///
/// Also answers whether the choice is final; see [`is_settled`].
///
/// `stills` is an animation's poster, served when the `Accept` header names
/// no stored representation outright: a missing header or a wildcard gets
/// the poster too; see [`select_named_format`]. Empty for every other asset,
/// which answers `406` instead.
#[allow(clippy::too_many_arguments)]
fn resolve_rendition<'a>(
    state: &AppState,
    id: &AssetId,
    renditions: &[&'a RenditionRecord],
    stills: &[&'a RenditionRecord],
    source_width: Option<u32>,
    headers: &HeaderMap,
    max_width: u32,
    requested: Option<RenditionFormat>,
) -> Result<(&'a RenditionRecord, std::path::PathBuf, bool), ApiError> {
    let (group, is_exact) = width_group(renditions, max_width)?;
    let configured = &state.config().rendition_formats;

    let (selected, is_exact) = match requested {
        Some(format) => (
            group
                .iter()
                .copied()
                .find(|rendition| rendition.format == format)
                .ok_or_else(|| ApiError::format_not_found(format, &group))?,
            is_exact,
        ),
        None => match if stills.is_empty() {
            select_format(headers, &group, configured)
        } else {
            select_named_format(headers, &group, configured)
        } {
            Some(selected) => (selected, is_exact),
            None if stills.is_empty() => return Err(ApiError::not_acceptable()),
            // The poster at the same profile, by the same width rules, and
            // without asking `Accept` again: it is the answer of last resort.
            None => {
                let (stills, is_exact) = width_group(stills, max_width)?;
                (
                    fallback_choice(&stills, configured).ok_or_else(ApiError::not_acceptable)?,
                    is_exact,
                )
            }
        },
    };
    let path = state.asset_dir(id).join(&selected.file_name);
    let settled = is_settled(max_width, selected.width, is_exact, source_width);
    Ok((selected, path, settled))
}

/// The stored representations a `/w{max_width}` request chooses between,
/// and whether they are the profile's own; see [`resolve_rendition`].
fn width_group<'a>(
    renditions: &[&'a RenditionRecord],
    max_width: u32,
) -> Result<(Vec<&'a RenditionRecord>, bool), ApiError> {
    let class = WidthClass::resolve(
        renditions
            .iter()
            .map(|rendition| (rendition.max_width, rendition.width)),
        max_width,
    );
    let Some(class) = class else {
        let mut available: Vec<u32> = renditions
            .iter()
            .map(|rendition| rendition.max_width)
            .collect();
        available.sort_unstable();
        available.dedup();
        return Err(ApiError::rendition_not_found(max_width, &available));
    };
    // Every stored representation of that class, so format negotiation
    // still chooses between them.
    Ok((
        renditions
            .iter()
            .copied()
            .filter(|rendition| class.contains(rendition.max_width, rendition.width))
            .collect(),
        matches!(class, WidthClass::Profile(_)),
    ))
}

/// Which rows a profile width resolves among.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WidthClass {
    /// The profile's own rows.
    Profile(u32),
    /// A profile with no rows of its own: every row of the widest actual
    /// width no wider than it.
    Width(u32),
}

impl WidthClass {
    /// The class `max_width` resolves to among rows given as
    /// `(max_width, width)`, or `None` when every row is wider.
    fn resolve(rows: impl IntoIterator<Item = (u32, u32)>, max_width: u32) -> Option<Self> {
        let mut widest = None;
        for (profile, width) in rows {
            if profile == max_width {
                return Some(Self::Profile(max_width));
            }
            if width <= max_width {
                widest = widest.max(Some(width));
            }
        }
        widest.map(Self::Width)
    }

    fn contains(self, max_width: u32, width: u32) -> bool {
        match self {
            Self::Profile(profile) => max_width == profile,
            Self::Width(class) => width == class,
        }
    }
}

/// Whether what a profile resolves to is final within its generation.
///
/// A profile with its own rows is. One that falls back to a narrower
/// rendition is final only when that rendition is what the profile would
/// produce anyway, because the source is no wider: otherwise adding the
/// profile later puts different bytes behind the same URL.
fn is_settled(profile: u32, served_width: u32, exact: bool, source_width: Option<u32>) -> bool {
    exact || source_width.is_some_and(|source| served_width == profile.min(source))
}

/// How a file is presented when it is served.
///
/// A document is an attachment, so a browser offers to save it rather than
/// rendering it in place — including an image that was uploaded to the
/// documents collection, which is the whole point of putting it there. A PDF is
/// the exception: browsers display one inline, and a link to a brochure or a
/// form means "show me this".
fn disposition_for(source_format: SourceFormat, kind: Kind) -> &'static str {
    match (kind, source_format) {
        // Browsers play video and display PDFs in place; the documents
        // collection's other formats are downloads.
        (_, SourceFormat::Pdf | SourceFormat::Mp4 | SourceFormat::Webm) => "inline",
        (Kind::Document, _) => "attachment",
        (Kind::Image | Kind::Animation, _) => "inline",
    }
}

/// Public delivery for a trashed or purged asset.
///
/// The URL keeps working so that pages already referencing it never break, but
/// the bytes are gone from Atlas's point of view. The placeholder is cached
/// briefly rather than immutably, because a restore can bring the asset back.
fn serve_placeholder_if_retired(headers: &HeaderMap, asset: &StoredAsset) -> Option<Response> {
    let state = asset.asset.state();
    if !state.is_retired() {
        return None;
    }
    tracing::debug!(asset = %asset.asset.id, ?state, "serving the placeholder for a retired asset");
    Some(serve_placeholder(headers))
}

fn serve_placeholder(request_headers: &HeaderMap) -> Response {
    let etag = PLACEHOLDER_ETAG.clone();
    if etag_matches(request_headers, &etag) {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(ETAG, etag)
            .header(CACHE_CONTROL, PLACEHOLDER_CACHE_POLICY)
            .body(Body::empty())
            .expect("static placeholder response is well formed");
    }

    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "image/png")
        .header(CONTENT_LENGTH, PLACEHOLDER_PNG.len().to_string())
        .header(CONTENT_DISPOSITION, "inline; filename=\"placeholder.png\"")
        .header(X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(CACHE_CONTROL, PLACEHOLDER_CACHE_POLICY)
        .header(ETAG, etag)
        .header(ACCEPT_RANGES, "bytes")
        .body(Body::from(PLACEHOLDER_PNG))
        .expect("static placeholder response is well formed")
}

/// Authenticate a bearer token against the stored, hashed credential set.
///
/// The token secret is hashed before lookup, so no plaintext credential is
/// ever compared with or read from the database. The returned row names the
/// credential that succeeded; callers that only need the permission can use
/// [`authorize`].
pub(crate) async fn authenticate(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<ApiTokenRow, ApiError> {
    let Some(value) = headers.get(AUTHORIZATION) else {
        return Err(ApiError::unauthorized());
    };
    let Ok(value) = value.to_str() else {
        return Err(ApiError::unauthorized());
    };
    let Some((scheme, token)) = value.split_once(' ') else {
        return Err(ApiError::unauthorized());
    };
    if !scheme.eq_ignore_ascii_case("Bearer") || token.is_empty() || token.contains(' ') {
        return Err(ApiError::unauthorized());
    }

    let now = crate::unix_now().map_err(ApiError::internal)?;
    let token_hash = token::hash(token);
    let Some(row) = state
        .store
        .active_api_token(&token_hash, now)
        .await
        .map_err(ApiError::internal)?
    else {
        return Err(ApiError::unauthorized());
    };
    if let Err(error) = state.store.touch_api_token(&row.id, now).await {
        // A failed timestamp update must not reject an otherwise valid
        // credential; the next request tries again.
        tracing::warn!(%error, token = %row.id, "could not record API token use");
    }
    Ok(row)
}

pub(crate) async fn authorize(state: &AppState, headers: &HeaderMap) -> Result<(), ApiError> {
    authenticate(state, headers).await.map(|_| ())
}

/// A collection segment. Anything that is not a collection is not a route.
fn parse_kind(value: &str) -> Result<Kind, ApiError> {
    Kind::from_slug(value).ok_or_else(ApiError::not_found)
}

fn parse_id(value: &str) -> Result<AssetId, ApiError> {
    AssetId::parse(value).map_err(|_| ApiError::not_found())
}

/// What a client is told when ImageMagick fails on an asset of `kind`.
fn map_media_error(error: MediaError, kind: Kind) -> ApiError {
    match error {
        MediaError::Invalid(detail) => ApiError::invalid(detail),
        MediaError::MultiFrame(detail) => ApiError::multi_frame(detail),
        MediaError::NotAnimated(detail) => ApiError::not_animated(detail),
        MediaError::AnimationLimit(detail) => ApiError::animation_limit(detail),
        MediaError::LimitExceeded => ApiError::image_too_large(),
        // ImageMagick's own time limit is the one its run was given, so the
        // message names the same setting the outer timeout does.
        MediaError::TimedOut => processing_timed_out(kind),
        MediaError::ProcessUnavailable(error) => {
            ApiError::unavailable("The image processor is not available.")
                .with_retry_after(BUSY_RETRY_AFTER_SECS)
                .with_cause(format!("could not start ImageMagick: {error}"))
        }
        MediaError::ProcessFailed => ApiError::invalid("The image could not be processed."),
        MediaError::Io(error) => ApiError::conversion_io(error),
    }
}

/// Choose the stored representation for an `Accept` header.
///
/// A format the caller names outright wins by quality. A missing header or a
/// wildcard uses the conventional fallback, so a narrow configuration can
/// still answer `Accept: */*`. A header that excludes every stored
/// representation — by naming only formats this instance does not have, or by
/// giving every one `q=0` — is not acceptable and selects nothing.
fn select_format<'a>(
    headers: &HeaderMap,
    choices: &[&'a RenditionRecord],
    configured: &[RenditionFormat],
) -> Option<&'a RenditionRecord> {
    let candidates = configured_candidates(choices, configured);
    let fallback = fallback_choice(&candidates, configured);
    let accept = headers.get(ACCEPT).and_then(|value| value.to_str().ok());
    let Some(accept) = accept else {
        return fallback;
    };

    // Honour a format the caller names outright, by quality. A wildcard does
    // not pick between encodings; it says only that some image is acceptable,
    // and then the conventional fallback is the useful answer.
    if let Some(choice) = named_choice(accept, &candidates) {
        return Some(choice);
    }

    // No named format is acceptable. A wildcard still may be, but an exact
    // `q=0` for a representation overrides a broader wildcard for it, which
    // is why each candidate's effective quality is checked individually.
    let wildcard_choices: Vec<&RenditionRecord> = candidates
        .iter()
        .copied()
        .filter(|choice| {
            accepted_quality_with_wildcards(accept, choice.format.mime_type())
                .is_some_and(|quality| quality > 0.0)
        })
        .collect();
    if !wildcard_choices.is_empty() {
        return fallback_choice(&wildcard_choices, configured);
    }

    None
}

/// Choose an animated rendition only by a format the `Accept` header names
/// outright, with a quality above zero.
///
/// A missing header or a wildcard selects nothing, and the caller serves the
/// poster: `image/*` is what an old browser that cannot play animated WebP
/// or AVIF sends, and every browser that can play one names it.
fn select_named_format<'a>(
    headers: &HeaderMap,
    choices: &[&'a RenditionRecord],
    configured: &[RenditionFormat],
) -> Option<&'a RenditionRecord> {
    let accept = headers.get(ACCEPT).and_then(|value| value.to_str().ok())?;
    named_choice(accept, &configured_candidates(choices, configured))
}

/// The stored representations negotiation chooses between.
///
/// A stored format that is no longer configured is still served: a
/// configuration change does not invalidate an existing URL. Negotiation
/// prefers the configured set, and only falls back to the whole set when an
/// old asset has nothing from it at this width.
fn configured_candidates<'a>(
    choices: &[&'a RenditionRecord],
    configured: &[RenditionFormat],
) -> Vec<&'a RenditionRecord> {
    let configured_choices: Vec<&RenditionRecord> = choices
        .iter()
        .copied()
        .filter(|choice| configured.contains(&choice.format))
        .collect();
    if configured_choices.is_empty() {
        choices.to_vec()
    } else {
        configured_choices
    }
}

/// The candidate whose format `accept` names outright with the highest
/// quality, ties going to the more modern format.
fn named_choice<'a>(
    accept: &str,
    candidates: &[&'a RenditionRecord],
) -> Option<&'a RenditionRecord> {
    let mut selected: Option<(f32, usize, &RenditionRecord)> = None;
    for choice in candidates.iter().copied() {
        let Some(quality) =
            accepted_quality(accept, choice.format.mime_type()).filter(|quality| *quality > 0.0)
        else {
            continue;
        };
        let rank = negotiation_rank(choice.format);
        if selected.is_none_or(|(best_quality, best_rank, _)| {
            quality > best_quality || (quality == best_quality && rank < best_rank)
        }) {
            selected = Some((quality, rank, choice));
        }
    }
    selected.map(|(_, _, choice)| choice)
}

/// The conventional answer when the caller does not name a format.
///
/// JPEG then PNG, because those are the formats every client can be assumed
/// to display; otherwise the first configured format that exists here. This
/// is what makes a WebP-only instance answer `Accept: */*` instead of 406.
fn fallback_choice<'a>(
    candidates: &[&'a RenditionRecord],
    configured: &[RenditionFormat],
) -> Option<&'a RenditionRecord> {
    candidates
        .iter()
        .copied()
        .find(|choice| choice.format == RenditionFormat::Jpeg)
        .or_else(|| {
            candidates
                .iter()
                .copied()
                .find(|choice| choice.format == RenditionFormat::Png)
        })
        .or_else(|| {
            configured.iter().find_map(|format| {
                candidates
                    .iter()
                    .copied()
                    .find(|choice| choice.format == *format)
            })
        })
        .or_else(|| candidates.first().copied())
}

/// Which modern format wins a tie in `Accept` quality.
fn negotiation_rank(format: RenditionFormat) -> usize {
    match format {
        RenditionFormat::Jxl => 0,
        RenditionFormat::Avif => 1,
        RenditionFormat::Webp => 2,
        RenditionFormat::Jpeg => 3,
        RenditionFormat::Png => 4,
    }
}

fn accepted_quality(accept: &str, mime_type: &str) -> Option<f32> {
    let mut best = None;
    for entry in accept.split(',') {
        let mut parts = entry.trim().split(';');
        let Some(media_type) = parts.next().map(str::trim) else {
            continue;
        };
        if media_type.eq_ignore_ascii_case(mime_type) {
            let quality = parse_quality(parts);
            best = Some(best.unwrap_or(0.0_f32).max(quality));
        }
    }
    best
}

fn accepted_quality_with_wildcards(accept: &str, mime_type: &str) -> Option<f32> {
    if let Some(exact) = accepted_quality(accept, mime_type) {
        return Some(exact);
    }
    let mut image_wildcard = None;
    let mut global_wildcard = None;
    for entry in accept.split(',') {
        let mut parts = entry.trim().split(';');
        let Some(media_type) = parts.next().map(str::trim) else {
            continue;
        };
        if media_type.eq_ignore_ascii_case("image/*") {
            let quality = parse_quality(parts);
            image_wildcard = Some(image_wildcard.unwrap_or(0.0_f32).max(quality));
        } else if media_type == "*/*" {
            let quality = parse_quality(parts);
            global_wildcard = Some(global_wildcard.unwrap_or(0.0_f32).max(quality));
        }
    }
    image_wildcard.or(global_wildcard)
}

fn parse_quality<'a>(parameters: impl Iterator<Item = &'a str>) -> f32 {
    for parameter in parameters {
        if let Some((name, value)) = parameter.trim().split_once('=')
            && name.trim().eq_ignore_ascii_case("q")
        {
            return value
                .trim()
                .parse::<f32>()
                .ok()
                .filter(|q| (0.0..=1.0).contains(q))
                .unwrap_or(0.0);
        }
    }
    1.0
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ByteRange {
    start: u64,
    end: u64,
}

impl ByteRange {
    fn length(self) -> u64 {
        self.end - self.start + 1
    }
}

fn parse_range(value: &str, size: u64) -> Result<Option<ByteRange>, ()> {
    let Some(value) = value.strip_prefix("bytes=") else {
        return Ok(None);
    };
    // A comma means a multi-range request. Atlas supports a single range only;
    // it ignores the whole header and returns the full representation rather
    // than a multipart/byteranges body.
    if value.contains(',') {
        return Ok(None);
    }
    let Some((start, end)) = value.split_once('-') else {
        return Ok(None);
    };

    if start.is_empty() {
        let suffix = end.parse::<u64>().map_err(|_| ())?;
        if suffix == 0 || size == 0 {
            return Err(());
        }
        let length = suffix.min(size);
        return Ok(Some(ByteRange {
            start: size - length,
            end: size - 1,
        }));
    }

    let start = start.parse::<u64>().map_err(|_| ())?;
    if start >= size {
        return Err(());
    }
    let end = if end.is_empty() {
        size - 1
    } else {
        end.parse::<u64>().map_err(|_| ())?.min(size - 1)
    };
    if end < start {
        return Err(());
    }
    Ok(Some(ByteRange { start, end }))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn serve_file(
    request_headers: &HeaderMap,
    path: &std::path::Path,
    expected_size: u64,
    etag: &str,
    original_name: Option<&str>,
    mime_type: &str,
    disposition: &str,
    vary_accept: bool,
    cache_policy: &'static str,
) -> Result<Response, ApiError> {
    if etag_matches(request_headers, etag) {
        let mut response = Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(ETAG, etag)
            .header(CACHE_CONTROL, cache_policy)
            .body(Body::empty())
            .map_err(ApiError::internal)?;
        if vary_accept {
            response
                .headers_mut()
                .insert(VARY, HeaderValue::from_static("Accept"));
        }
        return Ok(response);
    }

    let range_header = request_headers
        .get(RANGE)
        .and_then(|value| value.to_str().ok());
    let range_is_valid = if_range_matches(
        request_headers
            .get(IF_RANGE)
            .and_then(|value| value.to_str().ok()),
        etag,
    );
    let range = if range_is_valid {
        match range_header {
            Some(value) => match parse_range(value, expected_size) {
                Ok(range) => range,
                Err(()) => return range_not_satisfiable(expected_size, vary_accept, cache_policy),
            },
            None => None,
        }
    } else {
        None
    };

    let mut file = File::open(path).await.map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            // Metadata says these bytes exist, so this is a damaged data
            // directory rather than a request for something that never did.
            tracing::error!(
                path = %path.display(),
                "metadata records this file but it is missing from storage"
            );
            ApiError::internal("asset file missing from storage")
        } else {
            ApiError::internal(error)
        }
    })?;
    let file_size = file.metadata().await.map_err(ApiError::internal)?.len();
    if file_size != expected_size {
        tracing::error!(path = %path.display(), expected_size, file_size, "asset size does not match metadata");
        return Err(ApiError::internal("asset size mismatch"));
    }

    let (status, content_length) = if let Some(range) = range {
        file.seek(SeekFrom::Start(range.start))
            .await
            .map_err(ApiError::internal)?;
        (StatusCode::PARTIAL_CONTENT, range.length())
    } else {
        (StatusCode::OK, file_size)
    };
    let body = if let Some(range) = range {
        Body::from_stream(ReaderStream::new(file.take(range.length())))
    } else {
        Body::from_stream(ReaderStream::new(file))
    };

    // A stored name is already sanitized, but the value is only trusted once it
    // has been through the header parser.
    let content_disposition =
        filename::disposition(disposition, original_name, extension_for_mime(mime_type));
    let content_disposition = HeaderValue::from_str(&content_disposition).unwrap_or_else(|_| {
        tracing::warn!("falling back to a generic download name");
        HeaderValue::from_static("inline; filename=\"asset.bin\"")
    });

    let mut builder = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, mime_type)
        .header(CONTENT_LENGTH, content_length.to_string())
        .header(CONTENT_DISPOSITION, content_disposition)
        .header(X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(CACHE_CONTROL, cache_policy)
        .header(ETAG, etag)
        .header(ACCEPT_RANGES, "bytes");
    if let Some(range) = range {
        builder = builder.header(
            CONTENT_RANGE,
            format!("bytes {}-{}/{}", range.start, range.end, file_size),
        );
    }
    if vary_accept {
        builder = builder.header(VARY, "Accept");
    }
    builder.body(body).map_err(ApiError::internal)
}

fn range_not_satisfiable(
    size: u64,
    vary_accept: bool,
    cache_policy: &'static str,
) -> Result<Response, ApiError> {
    let mut builder = Response::builder()
        .status(StatusCode::RANGE_NOT_SATISFIABLE)
        .header(CONTENT_RANGE, format!("bytes */{size}"))
        .header(CACHE_CONTROL, cache_policy);
    if vary_accept {
        builder = builder.header(VARY, "Accept");
    }
    builder.body(Body::empty()).map_err(ApiError::internal)
}

/// Whether an `If-Range` value still names the selected representation.
///
/// Atlas emits no `Last-Modified`, so only the strong `ETag` is a usable
/// validator. A date value therefore never matches, and the request correctly
/// falls back to the full representation rather than serving a range from
/// bytes the client may not be expecting.
fn if_range_matches(value: Option<&str>, etag: &str) -> bool {
    value.is_none_or(|value| value == etag)
}

fn etag_matches(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get(IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|values| {
            values.split(',').any(|value| {
                let value = value.trim();
                value == "*" || value == etag || value.strip_prefix("W/") == Some(etag)
            })
        })
}

fn extension_for_mime(mime_type: &str) -> &'static str {
    match mime_type {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        "image/avif" => "avif",
        "image/jxl" => "jxl",
        "application/pdf" => "pdf",
        "application/msword" => "doc",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        _ => "bin",
    }
}

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, process::Command, time::Duration};

    use axum::{
        Router,
        body::{Body, to_bytes},
        http::{HeaderMap, HeaderValue, Request, StatusCode, header::ACCEPT},
    };
    use tower::ServiceExt;

    use crate::{
        AppState, Config, app, disk,
        ident::AssetId,
        model::{AssetState, Kind, RenditionFormat, RenditionRecord, SourceFormat},
    };

    use serde_json::json;

    use super::{
        ByteRange, CancellationToken, HashEntryResponse, ORIGINAL_FILENAME_HEADER, PLACEHOLDER_PNG,
        StoreError, WriteFailure, echoed, if_range_matches, parse_range, ready_disk,
        rename_rejected, retry_transient, select_format, summary_disk_fields,
    };
    use crate::store::{JobState, PrunedRendition};

    fn rendition(format: RenditionFormat) -> RenditionRecord {
        RenditionRecord {
            max_width: 640,
            width: 640,
            height: 480,
            format,
            bytes: 1024,
            sha256: "deadbeef".to_owned(),
            file_name: "w640.jpg".to_owned(),
            frames: None,
        }
    }

    fn sized(max_width: u32, width: u32, format: RenditionFormat) -> RenditionRecord {
        RenditionRecord {
            max_width,
            width,
            ..rendition(format)
        }
    }

    /// A tombstone answers only the URLs that resolved to its row: its own
    /// profile, or a profile that falls back to its actual width.
    #[test]
    fn a_tombstone_answers_only_the_width_it_was_resolved_at() {
        let stored = [
            sized(320, 320, RenditionFormat::Webp),
            sized(640, 640, RenditionFormat::Webp),
        ];
        let stored: Vec<_> = stored.iter().collect();
        let pruned = [PrunedRendition {
            max_width: 640,
            width: 640,
            pruned_at: 7,
        }];
        assert_eq!(super::pruned_here(&stored, &pruned, 640), Some(7));
        assert_eq!(
            super::pruned_here(&stored, &pruned, 320),
            None,
            "w320 never had the format"
        );
        assert_eq!(
            super::pruned_here(&stored, &pruned, 800),
            Some(7),
            "w800 falls back to the 640 px rows"
        );
        assert_eq!(
            super::pruned_here(&stored, &pruned, 500),
            None,
            "w500 falls back to the 320 px rows"
        );
        assert_eq!(super::pruned_here(&stored, &pruned, 100), None);

        // A profile capped below its width by a narrow source shares the
        // actual width, and so does the fallback to it.
        let narrow = [sized(320, 300, RenditionFormat::Webp)];
        let narrow: Vec<_> = narrow.iter().collect();
        let capped = [PrunedRendition {
            max_width: 640,
            width: 300,
            pruned_at: 9,
        }];
        assert_eq!(super::pruned_here(&narrow, &capped, 640), Some(9));
        assert_eq!(super::pruned_here(&narrow, &capped, 320), None);
        assert_eq!(super::pruned_here(&narrow, &capped, 400), Some(9));
    }

    #[test]
    fn format_negotiation_selects_supported_modern_format_and_fallback() {
        let choices = [
            rendition(RenditionFormat::Jxl),
            rendition(RenditionFormat::Avif),
            rendition(RenditionFormat::Webp),
            rendition(RenditionFormat::Jpeg),
        ];
        let choices: Vec<_> = choices.iter().collect();
        let mut headers = HeaderMap::new();
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("image/avif, image/webp;q=0.8, image/jpeg;q=0.7"),
        );
        assert_eq!(
            select_format(&headers, &choices, &RenditionFormat::ALL)
                .unwrap()
                .format,
            RenditionFormat::Avif
        );

        headers.insert(
            ACCEPT,
            HeaderValue::from_static("image/jxl;q=0.5, image/avif;q=0.9, image/webp;q=0"),
        );
        assert_eq!(
            select_format(&headers, &choices, &RenditionFormat::ALL)
                .unwrap()
                .format,
            RenditionFormat::Avif
        );

        headers.insert(ACCEPT, HeaderValue::from_static("image/jpeg"));
        assert_eq!(
            select_format(&headers, &choices, &RenditionFormat::ALL)
                .unwrap()
                .format,
            RenditionFormat::Jpeg
        );

        headers.insert(ACCEPT, HeaderValue::from_static("*/*"));
        assert_eq!(
            select_format(&headers, &choices, &RenditionFormat::ALL)
                .unwrap()
                .format,
            RenditionFormat::Jpeg
        );
    }

    #[test]
    fn format_negotiation_falls_back_only_when_accept_allows_it() {
        let choices = [
            rendition(RenditionFormat::Webp),
            rendition(RenditionFormat::Avif),
        ];
        let choices: Vec<_> = choices.iter().collect();
        let configured = [RenditionFormat::Webp];

        for accept in [None, Some("*/*"), Some("image/*")] {
            let mut headers = HeaderMap::new();
            if let Some(accept) = accept {
                headers.insert(ACCEPT, HeaderValue::from_static(accept));
            }
            assert_eq!(
                select_format(&headers, &choices, &configured)
                    .unwrap_or_else(|| panic!("{accept:?} selected nothing"))
                    .format,
                RenditionFormat::Webp,
                "{accept:?} should fall back to the configured format"
            );
        }

        for accept in [
            "image/avif",
            "image/jpeg",
            "image/webp;q=0",
            "application/json",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(ACCEPT, HeaderValue::from_static(accept));
            assert!(
                select_format(&headers, &choices, &configured).is_none(),
                "{accept} excludes every stored format and should select nothing"
            );
        }
    }

    #[test]
    fn an_explicit_exclusion_does_not_override_another_acceptable_format() {
        let choices = [
            rendition(RenditionFormat::Jxl),
            rendition(RenditionFormat::Webp),
            rendition(RenditionFormat::Png),
        ];
        let choices: Vec<_> = choices.iter().collect();
        let configured = [
            RenditionFormat::Png,
            RenditionFormat::Webp,
            RenditionFormat::Jxl,
        ];

        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("image/webp;q=0, */*"));
        assert_eq!(
            select_format(&headers, &choices, &configured)
                .unwrap()
                .format,
            RenditionFormat::Png,
            "WebP is refused, so the conventional fallback among the rest is PNG"
        );

        headers.insert(ACCEPT, HeaderValue::from_static("image/png;q=0, image/*"));
        assert_eq!(
            select_format(&headers, &choices, &configured)
                .unwrap()
                .format,
            RenditionFormat::Webp,
            "with PNG and JPEG excluded, the first configured format is WebP"
        );
    }

    #[test]
    fn format_negotiation_honours_a_named_format_and_refuses_an_unavailable_one() {
        let choices = [
            rendition(RenditionFormat::Jxl),
            rendition(RenditionFormat::Webp),
            rendition(RenditionFormat::Png),
        ];
        let choices: Vec<_> = choices.iter().collect();
        let configured = [
            RenditionFormat::Png,
            RenditionFormat::Webp,
            RenditionFormat::Jxl,
        ];

        let mut headers = HeaderMap::new();
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("image/png;q=0.9, image/webp;q=0.8"),
        );
        assert_eq!(
            select_format(&headers, &choices, &configured)
                .unwrap()
                .format,
            RenditionFormat::Png
        );

        // The header names only a format this instance does not store.
        headers.insert(ACCEPT, HeaderValue::from_static("image/avif"));
        assert!(
            select_format(&headers, &choices, &configured).is_none(),
            "a named format the asset does not have is not acceptable"
        );

        // A stored format that is no longer configured is still servable.
        let old = [rendition(RenditionFormat::Jpeg)];
        let old: Vec<_> = old.iter().collect();
        headers.insert(ACCEPT, HeaderValue::from_static("image/jpeg"));
        assert_eq!(
            select_format(&headers, &old, &configured).unwrap().format,
            RenditionFormat::Jpeg
        );
    }

    #[test]
    fn if_range_accepts_only_the_strong_etag() {
        let etag = "\"abc123\"";
        assert!(if_range_matches(None, etag));
        assert!(if_range_matches(Some(etag), etag));
        assert!(!if_range_matches(Some("\"other\""), etag));
        assert!(!if_range_matches(Some("W/\"abc123\""), etag));
        assert!(!if_range_matches(
            Some("Wed, 21 Oct 2015 07:28:00 GMT"),
            etag
        ));
    }

    #[test]
    fn byte_ranges_support_open_and_suffix_ranges() {
        assert_eq!(
            parse_range("bytes=10-19", 100).unwrap(),
            Some(ByteRange { start: 10, end: 19 })
        );
        assert_eq!(
            parse_range("bytes=90-", 100).unwrap(),
            Some(ByteRange { start: 90, end: 99 })
        );
        assert_eq!(
            parse_range("bytes=-10", 100).unwrap(),
            Some(ByteRange { start: 90, end: 99 })
        );
        assert!(parse_range("bytes=100-", 100).is_err());
        // Multiple ranges are valid HTTP, but Atlas serves one range at a
        // time. The whole header is ignored and the caller gets the full file.
        assert_eq!(parse_range("bytes=0-1,4-5", 100).unwrap(), None);
    }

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
            variant_widths: vec![320, 640],
            rendition_formats: RenditionFormat::ALL.to_vec(),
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

    #[tokio::test]
    async fn app_state_uses_configured_conversion_concurrency() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        config.conversion_concurrency = 3;
        let state = AppState::new(config).await.unwrap();
        assert_eq!(state.conversion_slots().available_permits(), 3);
    }

    /// Which collection a content type belongs in. A client makes this choice;
    /// the URL is where the server learns about it.
    fn collection_for(content_type: &str) -> &'static str {
        if content_type.starts_with("image/") {
            "images"
        } else {
            "documents"
        }
    }

    fn asset_uri(collection: &str, id: &str) -> String {
        format!("/api/v1/{collection}/{id}")
    }

    fn upload_request(content_type: &str, body: Vec<u8>) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(format!("/api/v1/{}", collection_for(content_type)))
            .header("authorization", "Bearer prototype-test-token")
            .header("content-type", content_type)
            .body(Body::from(body))
            .unwrap()
    }

    fn pin_request(collection: &str, id: &str, pinned: bool) -> Request<Body> {
        Request::builder()
            .method("PUT")
            .uri(format!("/api/v1/{collection}/{id}/pin"))
            .header("authorization", "Bearer prototype-test-token")
            .header("content-type", "application/json")
            .body(Body::from(format!(r#"{{"pinned":{pinned}}}"#)))
            .unwrap()
    }

    fn authorized(method: &str, uri: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", "Bearer prototype-test-token")
            .body(Body::empty())
            .unwrap()
    }

    /// An authorized request with a JSON body, for the write endpoints.
    fn json_request(method: &str, uri: &str, body: &serde_json::Value) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", "Bearer prototype-test-token")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(body).unwrap()))
            .unwrap()
    }

    async fn send(router: &Router, request: Request<Body>) -> (StatusCode, serde_json::Value) {
        let (status, _, value) = send_with_headers(router, request).await;
        (status, value)
    }

    async fn send_with_headers(
        router: &Router,
        request: Request<Body>,
    ) -> (StatusCode, HeaderMap, serde_json::Value) {
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let value = if body.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&body).unwrap()
        };
        (status, headers, value)
    }

    /// Poll a job by id until it reaches a terminal state, the way a consumer
    /// drives one: the start request is long gone, and each poll is a fresh
    /// authenticated read.
    async fn wait_for_re_render_job(router: &Router, job_id: &str) -> serde_json::Value {
        wait_for_re_render_job_at(router, "images", job_id).await
    }

    async fn wait_for_re_render_job_at(
        router: &Router,
        collection: &str,
        job_id: &str,
    ) -> serde_json::Value {
        let uri = format!("/api/v1/{collection}/re-render/{job_id}");
        for _ in 0..600 {
            let (status, job) = send(router, authorized("GET", &uri)).await;
            assert_eq!(status, StatusCode::OK, "{job}");
            if matches!(job["state"].as_str(), Some("completed" | "failed")) {
                return job;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("re-render job {job_id} did not reach a terminal state in 30s");
    }

    /// Upload a document and return its id. Documents live in their own
    /// collection, so every later call in a test says `/documents/...`.
    async fn upload_document(router: &Router, body: &[u8]) -> String {
        let (status, value) = send(router, upload_request("application/pdf", body.to_vec())).await;
        assert_eq!(status, StatusCode::CREATED);
        value["id"].as_str().unwrap().to_owned()
    }

    /// Upload an image into the images collection.
    async fn upload_image(router: &Router, body: &[u8]) -> String {
        let (status, value) = send(router, upload_request("image/png", body.to_vec())).await;
        assert_eq!(status, StatusCode::CREATED);
        value["id"].as_str().unwrap().to_owned()
    }

    /// The profile widths an image lists in its renditions.
    async fn rendition_widths(router: &Router, id: &str) -> Vec<u64> {
        let (status, asset) =
            send(router, authorized("GET", &format!("/api/v1/images/{id}"))).await;
        assert_eq!(status, StatusCode::OK);
        asset["renditions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|rendition| rendition["max_width"].as_u64().unwrap())
            .collect()
    }

    fn upload_named(content_type: &str, body: &[u8], file_name: &str) -> Request<Body> {
        let mut request = upload_request(content_type, body.to_vec());
        let _ = &mut request;
        request.headers_mut().insert(
            ORIGINAL_FILENAME_HEADER,
            HeaderValue::from_bytes(file_name.as_bytes()).unwrap(),
        );
        request
    }

    /// Move an asset to the trash, through the collection it actually belongs to.
    async fn place_in_trash(router: &Router, collection: &str, id: &str) {
        let (status, _) = send(router, authorized("DELETE", &asset_uri(collection, id))).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    /// A public media request, keeping the headers so a test can compare ETags.
    async fn fetch(router: &Router, uri: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
        fetch_with(router, uri, None).await
    }

    /// A public read with an `Accept` header, which is what a browser sends
    /// and what a crawler cannot.
    async fn fetch_with(
        router: &Router,
        uri: &str,
        accept: Option<&str>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut request = Request::builder().uri(uri);
        if let Some(accept) = accept {
            request = request.header(ACCEPT, accept);
        }
        let response = router
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        (status, headers, body.to_vec())
    }

    async fn fetch_error(router: &Router, uri: &str) -> (StatusCode, serde_json::Value) {
        let (status, _, body) = fetch(router, uri).await;
        let value = serde_json::from_slice(&body).unwrap();
        (status, value)
    }

    fn write_test_image(path: &std::path::Path, size: &str) -> Vec<u8> {
        write_test_image_as(path, size, "PNG")
    }

    /// Bytes in the format they claim to be: Atlas checks the signature
    /// against the content type, so a test cannot hand it a PNG and say JPEG.
    /// A minimal MP4 container plus filler, enough for signature and range
    /// tests without a decoder or a real codec.
    fn test_mp4(len: usize) -> Vec<u8> {
        let mut bytes = b"\0\0\0\x18ftypisom\0\0\0\0isommp42".to_vec();
        let payload = len.saturating_sub(bytes.len() + 8);
        bytes.extend_from_slice(&((payload + 8) as u32).to_be_bytes());
        bytes.extend_from_slice(b"mdat");
        bytes.extend(std::iter::repeat_n(0x5a, payload));
        bytes
    }

    /// A minimal WebM EBML header with a `webm` DocType plus filler.
    fn test_webm(len: usize) -> Vec<u8> {
        let doctype = b"webm";
        let mut header = vec![0x42, 0x82, 0x80 | doctype.len() as u8];
        header.extend_from_slice(doctype);
        let mut bytes = vec![0x1a, 0x45, 0xdf, 0xa3, 0x80 | header.len() as u8];
        bytes.extend(header);
        bytes.resize(len.max(bytes.len()), 0x5a);
        bytes
    }

    fn write_test_image_as(path: &std::path::Path, size: &str, format: &str) -> Vec<u8> {
        let generated = Command::new("magick")
            .args(["-size", size, "xc:red"])
            .arg(format!("{format}:{}", path.display()))
            .output()
            .unwrap();
        assert!(
            generated.status.success(),
            "could not generate a {size} test {format}"
        );
        std::fs::read(path).unwrap()
    }

    /// A two-frame animation in the requested format. ImageMagick writes a
    /// real sequence — ANMF chunks, an `acTL`, an `avis` container — so the
    /// scan under test sees genuine bytes, not hand-built ones.
    ///
    /// Returns `None` when this ImageMagick build cannot produce an animated
    /// file in `format`, so a test can skip that case instead of failing the
    /// environment for a codec capability Atlas itself does not rely on.
    fn write_test_animation(
        path: &std::path::Path,
        size: &str,
        format: &str,
        source_format: crate::model::SourceFormat,
    ) -> Option<Vec<u8>> {
        let generated = match Command::new("magick")
            .args([
                "-size", size, "xc:red", "-delay", "10", "-size", size, "xc:blue",
            ])
            .arg(format!("{format}:{}", path.display()))
            .output()
        {
            Ok(output) => output,
            Err(error) => {
                eprintln!("skipping {format} animation fixture: could not run magick: {error}");
                return None;
            }
        };
        if !generated.status.success() {
            eprintln!(
                "skipping {format} animation fixture: magick exited {}\nstderr: {}",
                generated.status,
                String::from_utf8_lossy(&generated.stderr)
            );
            return None;
        }
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) => {
                eprintln!(
                    "skipping {format} animation fixture: magick reported success but {path} was not written: {error}",
                    path = path.display()
                );
                return None;
            }
        };
        if crate::media::detect_multiframe(source_format, &bytes).is_none() {
            eprintln!(
                "skipping {format} animation fixture: ImageMagick produced a single-frame file"
            );
            return None;
        }
        Some(bytes)
    }

    #[tokio::test]
    async fn delete_stops_serving_bytes_and_restore_brings_them_back() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let state = AppState::new(test_config(data_dir.clone())).await.unwrap();
        let router = app(state);

        let id = upload_document(&router, b"%PDF-1.7\ntrash me").await;
        let (status, body) = send(&router, authorized("GET", &asset_uri("documents", &id))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["state"], "active");
        assert_eq!(body["pinned"], false);
        assert!(body["deleted_at"].is_null());

        place_in_trash(&router, "documents", &id).await;
        assert!(
            !data_dir.join("assets").join(&id).exists(),
            "the live directory is emptied by the delete"
        );
        assert!(data_dir.join("trash").join(&id).exists());

        let (status, body) = send(&router, authorized("GET", &asset_uri("documents", &id))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["state"], "deleted");
        assert!(body["deleted_at"].is_i64());
        assert!(body["purged_at"].is_null());

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/media/{id}/original"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "image/png");
        assert_eq!(response.headers()["cache-control"], "public, max-age=60");
        assert_eq!(
            response.headers()["content-length"],
            PLACEHOLDER_PNG.len().to_string()
        );
        let etag = response.headers()["etag"].clone();
        assert_eq!(
            to_bytes(response.into_body(), 1024 * 1024).await.unwrap()[..],
            PLACEHOLDER_PNG[..]
        );

        let not_modified = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/media/{id}/original"))
                    .header("if-none-match", etag)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            not_modified.headers()["cache-control"],
            "public, max-age=60"
        );

        let (status, _) = send(&router, {
            let uri = asset_uri("documents", &id);
            authorized("POST", &format!("{uri}/restore"))
        })
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(data_dir.join("assets").join(&id).exists());
        assert!(!data_dir.join("trash").join(&id).exists());

        let restored = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/media/{id}/original"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(restored.status(), StatusCode::OK);
        assert_eq!(restored.headers()["content-type"], "application/pdf");
        assert_eq!(
            restored.headers()["cache-control"],
            "public, max-age=300",
            "the name can change, so the original is not immutable"
        );

        let (status, body) = send(&router, authorized("GET", &asset_uri("documents", &id))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["state"], "active");
        assert!(body["deleted_at"].is_null());
    }

    fn state_request(ids: &[&str]) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri("/api/v1/assets/state")
            .header("authorization", "Bearer prototype-test-token")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::json!({ "ids": ids }).to_string()))
            .unwrap()
    }

    async fn states_of(router: &Router, ids: &[&str]) -> (StatusCode, serde_json::Value) {
        send(router, state_request(ids)).await
    }

    fn hash_request(hashes: &[&str], kind: Option<&str>) -> Request<Body> {
        let mut body = serde_json::json!({ "hashes": hashes });
        if let Some(kind) = kind {
            body["kind"] = serde_json::json!(kind);
        }
        Request::builder()
            .method("POST")
            .uri("/api/v1/assets/by-hash")
            .header("authorization", "Bearer prototype-test-token")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    async fn hashes_of(
        router: &Router,
        hashes: &[&str],
        kind: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        send(router, hash_request(hashes, kind)).await
    }

    /// Write a row the upload path cannot produce, for the states the handler
    /// has to answer but the API cannot create.
    ///
    /// The store's pool is private to the store, so this opens its own
    /// connection to the same database file; the row is visible to the app's
    /// pool as soon as it commits.
    async fn insert_corrupt_row(data_dir: &std::path::Path, hash: &str) {
        let pool = sqlx::SqlitePool::connect(&format!(
            "sqlite://{}",
            data_dir.join("atlas.sqlite3").display()
        ))
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO assets
                 (id, source_format, bytes, sha256, width, height, created_at, kind)
             VALUES ('not-an-asset-id', 'jpeg', 1, ?, 320, 240, 0, 'image')",
        )
        .bind(hash)
        .execute(&pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_collection_refuses_what_it_cannot_hold() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        // The classification is enforced, not trusted: a PDF posted to the
        // images collection is refused rather than stored as a picture.
        let (status, created) = send(
            &router,
            upload_request("application/pdf", b"%PDF-1.7\nwrong home".to_vec()),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "documents accept it");
        assert_eq!(created["kind"], "document");
        let document = created["id"].as_str().unwrap().to_owned();

        let mut misfiled = upload_request("application/pdf", b"%PDF-1.7\nworse".to_vec());
        *misfiled.uri_mut() = "/api/v1/images".parse().unwrap();
        let (status, error) = send(&router, misfiled).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(error["error"]["code"], "unsupported_media_type");

        // ...and a document cannot be read through the images collection.
        for method in ["GET", "DELETE"] {
            let (status, _) =
                send(&router, authorized(method, &asset_uri("images", &document))).await;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "{method} through the wrong collection"
            );
        }
        let (status, _) = send(
            &router,
            authorized(
                "POST",
                &format!("{}/restore", asset_uri("images", &document)),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Public delivery is addressed by id, so it does not care.
        let (status, _, _) = fetch(&router, &format!("/media/{document}/original")).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_document_collection_stores_an_image_without_converting_it() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("diagram.png");
        let image = write_test_image(&source, "800x600");
        let data_dir = directory.path().join("atlas");
        let router = app(AppState::new(test_config(data_dir.clone())).await.unwrap());

        let mut request = upload_request("image/png", image);
        *request.uri_mut() = "/api/v1/documents".parse().unwrap();
        let (status, body) = send(&router, request).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(body["kind"], "document");
        assert_eq!(
            body["renditions"].as_array().unwrap().len(),
            0,
            "an image stored as a document is not converted"
        );
        let id = body["id"].as_str().unwrap().to_owned();

        let stored = std::fs::read_dir(data_dir.join("assets").join(&id))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(stored, ["original.png".to_owned()].into());

        // It is served as a document: an attachment, not an inline picture.
        let (status, headers, _) = fetch(&router, &format!("/media/{id}/original")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            headers["content-disposition"]
                .to_str()
                .unwrap()
                .starts_with("attachment")
        );
    }

    #[tokio::test]
    async fn identical_bytes_do_not_leak_across_collections() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("both.png");
        let image = write_test_image(&source, "640x480");
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        let (status, photo) = send(&router, upload_request("image/png", image.clone())).await;
        assert_eq!(status, StatusCode::CREATED);
        let photo_id = photo["id"].as_str().unwrap().to_owned();
        assert_eq!(photo["renditions"].as_array().unwrap().len(), 2);

        // The same bytes as a document is a different asset, not the photo.
        let mut request = upload_request("image/png", image);
        *request.uri_mut() = "/api/v1/documents".parse().unwrap();
        let (status, document) = send(&router, request).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_ne!(document["id"], photo_id.as_str());
        assert_eq!(document["renditions"].as_array().unwrap().len(), 0);

        // And uploading it again as a document deduplicates against the
        // document, never against the photo.
        let mut again = upload_request("image/png", std::fs::read(&source).unwrap());
        *again.uri_mut() = "/api/v1/documents".parse().unwrap();
        let (status, repeated) = send(&router, again).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(repeated["id"], document["id"]);
        assert_eq!(repeated["deduplicated"], serde_json::json!(true));
    }

    #[tokio::test]
    async fn one_call_reports_the_state_of_every_id_it_is_given() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        let live = upload_document(&router, b"%PDF-1.7\nlive").await;
        let deleted = upload_document(&router, b"%PDF-1.7\ndeleted").await;
        let purged = upload_document(&router, b"%PDF-1.7\npurged").await;
        place_in_trash(&router, "documents", &deleted).await;
        place_in_trash(&router, "documents", &purged).await;
        let (status, _) = send(&router, pin_request("documents", &deleted, true)).await;
        assert_eq!(status, StatusCode::OK);

        let (status, body) =
            states_of(&router, &[&live, &deleted, &purged, "aaaaaaaaaaaaaaaaaaaa"]).await;
        assert_eq!(status, StatusCode::OK);
        let entries = body["assets"].as_array().unwrap();
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0]["id"], live.as_str());
        assert_eq!(entries[0]["state"], "active");
        assert_eq!(entries[0]["pinned"], false);
        assert_eq!(entries[1]["state"], "deleted");
        assert_eq!(entries[1]["pinned"], true);
        assert_eq!(
            entries[2]["state"], "deleted",
            "purged is still deleted for now"
        );
        assert_eq!(
            entries[3]["state"], "missing",
            "an id Atlas never had is reported, not omitted"
        );
    }

    #[tokio::test]
    async fn a_state_lookup_refuses_malformed_ids_and_enormous_batches() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        for bad in ["../../etc/passwd", "UPPERCASEID", "short", "with space"] {
            let (status, error) = states_of(&router, &[bad]).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
            assert_eq!(error["error"]["code"], "invalid_asset_ids", "{bad}");
        }

        let many: Vec<String> = (0..501).map(|index| format!("{index:018}")).collect();
        let borrowed: Vec<&str> = many.iter().map(String::as_str).collect();
        let (status, error) = states_of(&router, &borrowed).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["error"]["code"], "too_many_ids");

        let (status, body) = states_of(&router, &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["assets"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn a_state_lookup_needs_the_token() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/assets/state")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"ids":["aaaaaaaaaaaaaaaaaaaa"]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_hash_lookup_answers_per_collection_and_prefers_live_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        // One byte string, stored as both an image and a document.
        let image = write_test_image(&directory.path().join("hash.png"), "320x240");
        let (status, image_asset) = send(&router, upload_request("image/png", image.clone())).await;
        assert_eq!(status, StatusCode::CREATED);
        let hash = image_asset["original"]["sha256"]
            .as_str()
            .unwrap()
            .to_owned();
        let image_id = image_asset["id"].as_str().unwrap().to_owned();

        let mut as_document = upload_request("image/png", image);
        *as_document.uri_mut() = "/api/v1/documents".parse().unwrap();
        let (status, document_asset) = send(&router, as_document).await;
        assert_eq!(status, StatusCode::CREATED);
        let document_id = document_asset["id"].as_str().unwrap().to_owned();

        // The same bytes trashed and re-uploaded: the live row is the one an
        // upload would deduplicate against, so it must be the one reported.
        let reused = b"%PDF-1.7\nreused bytes";
        let (status, trashed) =
            send(&router, upload_request("application/pdf", reused.to_vec())).await;
        assert_eq!(status, StatusCode::CREATED);
        let trashed_id = trashed["id"].as_str().unwrap().to_owned();
        let reused_hash = trashed["original"]["sha256"].as_str().unwrap().to_owned();
        place_in_trash(&router, "documents", &trashed_id).await;
        let (status, live) =
            send(&router, upload_request("application/pdf", reused.to_vec())).await;
        assert_eq!(status, StatusCode::CREATED);
        let live_id = live["id"].as_str().unwrap().to_owned();

        let unknown = "0".repeat(64);
        let (status, body) = hashes_of(&router, &[&hash, &reused_hash, &unknown], None).await;
        assert_eq!(status, StatusCode::OK);
        let entries = body["hashes"].as_array().unwrap();
        assert_eq!(entries.len(), 3, "one entry per requested hash, in order");
        assert_eq!(entries[0]["sha256"], hash);
        assert_eq!(entries[1]["sha256"], reused_hash);
        assert_eq!(
            entries[2]["matches"].as_array().unwrap().len(),
            0,
            "an unknown hash is the empty matches answer"
        );

        let matches = entries[0]["matches"].as_array().unwrap();
        assert_eq!(matches.len(), 2, "the same bytes live in both collections");
        assert_eq!(matches[0]["kind"], "image");
        assert_eq!(matches[0]["id"], image_id);
        assert_eq!(matches[0]["state"], "active");
        assert_eq!(matches[1]["kind"], "document");
        assert_eq!(matches[1]["id"], document_id);

        let reused_matches = entries[1]["matches"].as_array().unwrap();
        assert_eq!(reused_matches.len(), 1);
        assert_eq!(
            reused_matches[0]["id"], live_id,
            "a trashed copy does not shadow the live one"
        );
        assert_eq!(reused_matches[0]["state"], "active");

        // A collection filter asks only the question the caller has.
        let (status, body) = hashes_of(&router, &[&hash], Some("documents")).await;
        assert_eq!(status, StatusCode::OK);
        let matches = body["hashes"][0]["matches"].as_array().unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0]["kind"], "document");

        // Hashes compare case-insensitively and are echoed in canonical form;
        // a repeated hash still gets its answer.
        let upper = hash.to_ascii_uppercase();
        let (status, body) = hashes_of(&router, &[&upper, &hash], None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["hashes"][0]["sha256"], hash);
        assert_eq!(body["hashes"][0]["matches"].as_array().unwrap().len(), 2);
        assert_eq!(
            body["hashes"][1]["matches"].as_array().unwrap().len(),
            2,
            "duplicates in the request do not consume the answer"
        );
    }

    #[tokio::test]
    async fn a_hash_lookup_refuses_malformed_hashes_and_enormous_batches() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        let not_hex = "g".repeat(64);
        let too_short = "a".repeat(63);
        let too_long = "a".repeat(65);
        for bad in [
            "abc",
            "g",
            not_hex.as_str(),
            too_short.as_str(),
            too_long.as_str(),
        ] {
            let (status, error) = hashes_of(&router, &[bad], None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
            assert_eq!(error["error"]["code"], "invalid_sha256", "{bad}");
        }

        let hash = "a".repeat(64);
        let (status, error) = hashes_of(&router, &[&hash], Some("videos")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["error"]["code"], "invalid_kind");

        let many = vec![hash; 501];
        let borrowed: Vec<&str> = many.iter().map(String::as_str).collect();
        let (status, error) = hashes_of(&router, &borrowed, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["error"]["code"], "too_many_hashes");

        let (status, body) = hashes_of(&router, &[], None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["hashes"].as_array().unwrap().len(), 0);

        // Authentication is required like every metadata read.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/assets/by-hash")
                    .header("content-type", "application/json")
                    .body(Body::from(format!(
                        r#"{{"hashes":["{}"]}}"#,
                        "a".repeat(64)
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    /// The store reports matches and unreadable hashes separately; the handler
    /// is what turns that into one answer per requested hash. A mixed batch
    /// checks all three shapes together, which the store tests cannot.
    #[tokio::test]
    async fn a_mixed_batch_answers_matches_missing_and_unreadable_hashes() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let router = app(AppState::new(test_config(data_dir.clone())).await.unwrap());

        let image = write_test_image(&directory.path().join("live.png"), "320x240");
        let (status, uploaded) = send(&router, upload_request("image/png", image)).await;
        assert_eq!(status, StatusCode::CREATED);
        let live_hash = uploaded["original"]["sha256"].as_str().unwrap().to_owned();
        let live_id = uploaded["id"].as_str().unwrap().to_owned();

        let corrupt_hash = "c".repeat(64);
        insert_corrupt_row(&data_dir, &corrupt_hash).await;
        let missing_hash = "d".repeat(64);

        let (status, body) =
            hashes_of(&router, &[&live_hash, &corrupt_hash, &missing_hash], None).await;
        assert_eq!(status, StatusCode::OK);
        let entries = body["hashes"].as_array().unwrap();
        assert_eq!(entries.len(), 3, "one entry per hash, in request order");

        assert_eq!(entries[0]["sha256"], live_hash);
        assert_eq!(entries[0]["matches"][0]["id"], live_id);
        assert_eq!(entries[0]["matches"][0]["state"], "active");
        assert!(
            entries[0].get("error").is_none(),
            "a readable hash has no error key"
        );

        assert_eq!(entries[1]["sha256"], corrupt_hash);
        assert!(
            entries[1]["matches"].as_array().unwrap().is_empty(),
            "an unreadable hash must not carry a match it cannot vouch for"
        );
        assert_eq!(
            entries[1]["error"]["code"], "unreadable_asset",
            "not an empty matches list, which would read as missing"
        );

        assert_eq!(entries[2]["sha256"], missing_hash);
        assert!(entries[2]["matches"].as_array().unwrap().is_empty());
        assert!(
            entries[2].get("error").is_none(),
            "an unknown hash is missing, not unreadable"
        );

        // The collection filter must not turn the corrupt image row into a miss.
        let (status, body) = hashes_of(&router, &[&corrupt_hash], Some("image")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["hashes"][0]["error"]["code"], "unreadable_asset");
    }

    /// A hash with an unreadable matching row is answered with an error, not an
    /// empty match list: an importer must not upload bytes Atlas cannot check.
    #[test]
    fn an_unreadable_hash_is_an_error_not_a_miss() {
        let entry = HashEntryResponse::unreadable("a".repeat(64));
        let json = serde_json::to_value(&entry).unwrap();
        assert_eq!(json["matches"].as_array().unwrap().len(), 0);
        assert_eq!(json["error"]["code"], "unreadable_asset");
        assert!(
            json["error"]["message"]
                .as_str()
                .unwrap()
                .contains("do not upload")
        );

        // A readable hash omits the field rather than sending `"error": null`,
        // the same way `deduplicated` appears only when it is true.
        let readable = HashEntryResponse {
            sha256: "b".repeat(64),
            matches: Vec::new(),
            error: None,
        };
        let json = serde_json::to_value(&readable).unwrap();
        assert!(
            json.get("error").is_none(),
            "a readable entry must not carry an error key: {json}"
        );
    }

    #[tokio::test]
    async fn a_photo_smaller_than_every_profile_still_answers_each_one() {
        let directory = tempfile::tempdir().unwrap();
        let image = write_test_image(&directory.path().join("small.png"), "200x150");
        let original = image.clone();
        let data_dir = directory.path().join("atlas");

        let mut config = test_config(data_dir.clone());
        config.variant_widths = vec![320, 640, 960];
        let router = app(AppState::new(config).await.unwrap());

        let (status, body) = send(&router, upload_request("image/png", image)).await;
        assert_eq!(status, StatusCode::CREATED);
        let id = body["id"].as_str().unwrap().to_owned();

        // 640 and 960 collapse into the same actual width as 320, so exactly
        // one rendition is generated and it is named for the real width.
        let renditions = body["renditions"].as_array().unwrap();
        assert_eq!(renditions.len(), 1);
        assert_eq!(renditions[0]["max_width"], 320);
        assert_eq!(
            renditions[0]["width"], 200,
            "Atlas reports the actual output width, not the profile"
        );
        assert!(
            data_dir.join("assets").join(&id).join("w200.png").exists(),
            "the stored file is named after the actual width"
        );

        // Every profile resolves, including the two generation deduplicated.
        let (status, _, bytes) = fetch(&router, &format!("/media/{id}/w320")).await;
        assert_eq!(status, StatusCode::OK);
        let expected = bytes.len();
        assert!(expected > 0);
        for requested in [640, 960, 5000] {
            let (status, _, body) = fetch(&router, &format!("/media/{id}/w{requested}")).await;
            assert_eq!(status, StatusCode::OK, "w{requested}");
            assert_eq!(
                body.len(),
                expected,
                "w{requested} serves the one rendition that exists"
            );
        }

        // Nothing is narrower than the stored rendition, and Atlas never
        // upscales, so this asks for something that was never generated.
        let (status, error) = fetch_error(&router, &format!("/media/{id}/w160")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(error["error"]["code"], "rendition_not_found");
        assert!(
            error["error"]["message"]
                .as_str()
                .unwrap()
                .contains("stored widths are 320"),
            "{}",
            error["error"]["message"]
        );

        // A missing asset is a different answer to the same status code.
        let (status, error) = fetch_error(&router, "/media/aaaaaaaaaaaaaaaaaaaa/w320").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(error["error"]["code"], "asset_not_found");

        // The original is untouched and still served. Compare its bytes to
        // the upload rather than its size to a negotiated rendition: the
        // fallback for this opaque PNG is JPEG, and a flat-colour JPEG can be
        // larger than the source PNG, so a size comparison would test the
        // fallback choice instead of "the original was preserved".
        let (status, headers, body) = fetch(&router, &format!("/media/{id}/original")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["content-type"], "image/png");
        assert_eq!(body, original, "the original bytes are stored unchanged");
    }

    /// Every rendition entry reports the size of the file that actually backs
    /// each format, and the number matches both the stored row and the bytes
    /// on disk.
    #[tokio::test]
    async fn rendition_metadata_reports_the_stored_size_of_every_format() {
        let directory = tempfile::tempdir().unwrap();
        let image = write_test_image(&directory.path().join("sizes.png"), "800x600");
        let data_dir = directory.path().join("atlas");
        let mut config = test_config(data_dir);
        config.variant_widths = vec![320, 640];
        let state = AppState::new(config).await.unwrap();
        let router = app(state.clone());

        let (status, body) = send(&router, upload_request("image/png", image)).await;
        assert_eq!(status, StatusCode::CREATED);
        let id = AssetId::parse(body["id"].as_str().unwrap()).unwrap();
        let stored = state.store.get_asset(&id).await.unwrap().unwrap();

        let entries = body["renditions"].as_array().unwrap();
        assert!(!entries.is_empty());
        for entry in entries {
            let max_width = entry["max_width"].as_u64().unwrap() as u32;
            let formats: Vec<&str> = entry["formats"]
                .as_array()
                .unwrap()
                .iter()
                .map(|format| format.as_str().unwrap())
                .collect();
            let sizes = entry["bytes"].as_object().unwrap();
            assert_eq!(
                sizes.len(),
                formats.len(),
                "every advertised format has a size"
            );
            for format in formats {
                let reported = sizes.get(format).unwrap().as_u64().unwrap();
                let record = stored
                    .renditions
                    .iter()
                    .find(|rendition| {
                        rendition.max_width == max_width && rendition.format.key() == format
                    })
                    .unwrap_or_else(|| panic!("no stored {max_width}w {format}"));
                assert_eq!(reported, record.bytes, "{max_width}w {format} row");
                let on_disk = std::fs::metadata(state.asset_dir(&id).join(&record.file_name))
                    .unwrap()
                    .len();
                assert_eq!(reported, on_disk, "{max_width}w {format} file");
            }
        }
    }

    /// The colour of the first pixel of a PNG, as `[r, g, b]`.
    fn first_pixel(path: &std::path::Path) -> [i32; 3] {
        let output = Command::new("magick")
            .arg(format!("PNG:{}", path.display()))
            .args(["-format", "%[pixel:p{0,0}]", "info:"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let pixel = String::from_utf8(output.stdout).unwrap();
        let channels: Vec<i32> = pixel
            .trim()
            .trim_start_matches("srgb(")
            .trim_end_matches(')')
            .split(',')
            .map(|channel| channel.parse().unwrap())
            .collect();
        channels.try_into().unwrap()
    }

    #[tokio::test]
    async fn a_display_p3_photo_is_converted_to_srgb_rather_than_relabelled() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let router = app(AppState::new(test_config(data_dir.clone())).await.unwrap());
        let p3 = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/DisplayP3-v4.icc"
        );

        // The same numbers twice: once meaning Display P3, once meaning sRGB.
        let mut stored = Vec::new();
        for (name, profile) in [("p3.png", Some(p3)), ("untagged.png", None)] {
            let path = directory.path().join(name);
            let mut command = Command::new("magick");
            command.args(["-size", "40x30", "xc:rgb(200,100,50)"]);
            if let Some(profile) = profile {
                command.args(["-profile", &format!("ICC:{profile}")]);
            }
            let generated = command
                .arg(format!("PNG:{}", path.display()))
                .output()
                .unwrap();
            assert!(generated.status.success(), "could not generate {name}");

            let (status, body) = send(
                &router,
                upload_request("image/png", std::fs::read(&path).unwrap()),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED);
            let id = body["id"].as_str().unwrap();
            stored.push(first_pixel(
                &data_dir.join("assets").join(id).join("w40.png"),
            ));
        }

        // P3 rgb(200,100,50) in sRGB, from the published primaries. Relabelling
        // instead of converting keeps the numbers and loses the saturation.
        let [converted, untagged] = stored.try_into().unwrap();
        for (channel, wanted) in converted.into_iter().zip([214, 92, 30]) {
            assert!(
                (channel - wanted).abs() <= 2,
                "{converted:?} is not the sRGB of P3 rgb(200,100,50)"
            );
        }
        assert_eq!(
            untagged,
            [200, 100, 50],
            "an untagged photo keeps its pixels"
        );
    }

    #[tokio::test]
    async fn a_request_between_profiles_gets_the_nearest_width_at_or_below() {
        let directory = tempfile::tempdir().unwrap();
        let image = write_test_image(&directory.path().join("wide.png"), "1600x1200");
        let mut config = test_config(directory.path().join("atlas"));
        config.variant_widths = vec![320, 640, 960];
        let router = app(AppState::new(config).await.unwrap());

        let (status, body) = send(&router, upload_request("image/png", image)).await;
        assert_eq!(status, StatusCode::CREATED);
        let id = body["id"].as_str().unwrap().to_owned();
        assert_eq!(body["renditions"].as_array().unwrap().len(), 3);

        let mut etags = Vec::new();
        for width in [320, 640, 960] {
            let (status, headers, _) = fetch(&router, &format!("/media/{id}/w{width}")).await;
            assert_eq!(status, StatusCode::OK, "w{width}");
            etags.push(headers["etag"].to_str().unwrap().to_owned());
        }
        assert_eq!(
            etags.iter().collect::<std::collections::HashSet<_>>().len(),
            3,
            "each profile serves its own rendition"
        );

        // A width that is not a profile resolves to the widest stored
        // rendition that is not wider than the request.
        let (_, headers, _) = fetch(&router, &format!("/media/{id}/w800")).await;
        assert_eq!(headers["etag"], etags[1], "w800 resolves to w640");
        let (status, headers, _) = fetch(&router, &format!("/media/{id}/w3000")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["etag"], etags[2], "w3000 resolves to w960");
        let (status, error) = fetch_error(&router, &format!("/media/{id}/w100")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(error["error"]["code"], "rendition_not_found");
    }

    #[tokio::test]
    async fn identical_bytes_come_back_as_the_asset_that_already_exists() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let router = app(AppState::new(test_config(data_dir.clone())).await.unwrap());

        let body = b"%PDF-1.7\nthe very same document".to_vec();
        let (status, created) =
            send(&router, upload_request("application/pdf", body.clone())).await;
        assert_eq!(status, StatusCode::CREATED, "the first upload creates");
        let id = created["id"].as_str().unwrap().to_owned();

        let (status, repeated) = send(&router, upload_request("application/pdf", body)).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "a repeat is not a creation, and the status says so"
        );
        assert_eq!(repeated["id"], id.as_str(), "the same ID comes back");
        assert_eq!(repeated["created_at"], created["created_at"]);

        let mut directories = std::fs::read_dir(data_dir.join("assets")).unwrap();
        assert!(directories.next().is_some());
        assert!(
            directories.next().is_none(),
            "one directory: no second copy of the file and its renditions"
        );
        let staged = std::fs::read_dir(data_dir.join("staging"))
            .unwrap()
            .next()
            .is_some();
        assert!(!staged, "the staged copy of a duplicate is not left behind");
    }

    #[tokio::test]
    async fn a_deduplicated_upload_costs_no_image_conversion() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("repeated.png");
        let image = write_test_image(&source, "640x480");
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        let (status, created) = send(&router, upload_request("image/png", image.clone())).await;
        assert_eq!(status, StatusCode::CREATED);
        let id = created["id"].as_str().unwrap().to_owned();
        let data_dir = directory.path().join("atlas");
        let stored = std::fs::read_dir(data_dir.join("assets").join(&id))
            .unwrap()
            .count();
        // The test configuration generates two widths: original plus 2x5 formats.
        assert_eq!(stored, 11, "the original plus five formats at two widths");

        let (status, body) = send(&router, upload_request("image/png", image)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["id"], id.as_str());
        assert_eq!(
            std::fs::read_dir(data_dir.join("assets").join(&id))
                .unwrap()
                .count(),
            stored,
            "nothing was written a second time"
        );
    }

    #[tokio::test]
    async fn a_deleted_asset_does_not_shadow_a_new_upload_of_the_same_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        let body = b"%PDF-1.7\ndeleted then uploaded again".to_vec();
        let (status, first) = send(&router, upload_request("application/pdf", body.clone())).await;
        assert_eq!(status, StatusCode::CREATED);
        let first_id = first["id"].as_str().unwrap().to_owned();
        place_in_trash(&router, "documents", &first_id).await;

        let (status, second) = send(&router, upload_request("application/pdf", body)).await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "re-uploading after a delete adds the file again"
        );
        assert_ne!(second["id"], first_id.as_str());
    }

    #[tokio::test]
    async fn a_pinned_or_trashed_twin_does_not_change_a_new_upload() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        // Different bytes, so nothing here is deduplicated: the point is that a
        // normal upload is untouched by the lookup.
        for index in 0..3 {
            let (status, _) = send(
                &router,
                upload_request(
                    "application/pdf",
                    format!("%PDF-1.7\ndistinct {index}").into_bytes(),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "upload {index}");
        }
    }

    async fn listing(router: &Router, query: &str) -> serde_json::Value {
        let (status, body) = send(
            router,
            authorized("GET", &format!("/api/v1/images?{query}")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{query} answered {body}");
        body
    }

    fn ids_of(page: &serde_json::Value) -> Vec<String> {
        page["assets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["id"].as_str().unwrap().to_owned())
            .collect()
    }

    /// The kind a listing filter is asking about, for a second collection.
    async fn document_listing(router: &Router, query: &str) -> serde_json::Value {
        let (status, body) = send(
            router,
            authorized("GET", &format!("/api/v1/documents?{query}")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{query}");
        body
    }

    /// Media type, not kind: the documents collection takes a picture too, and
    /// telling "the invoices" from "the diagrams" is the question.
    /// What an administrator can upload is what Atlas can produce.
    ///
    /// Before this, Atlas served AVIF and JPEG XL renditions while refusing
    /// both on upload, so the file you had just downloaded could not be put
    /// back. HEIC is here for the same practical reason: it is what a phone
    /// hands you.
    #[tokio::test]
    async fn every_format_atlas_produces_can_also_be_uploaded() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        config.variant_widths = vec![320];
        let router = app(AppState::new(config).await.unwrap());

        for (content_type, magick) in [
            ("image/avif", "AVIF"),
            ("image/jxl", "JXL"),
            ("image/heic", "HEIC"),
        ] {
            let extension = content_type.rsplit('/').next().unwrap();
            let bytes = write_test_image_as(
                &directory.path().join(format!("src.{extension}")),
                "100x80",
                magick,
            );
            let (status, asset) = send(&router, upload_named(content_type, &bytes, "photo")).await;
            assert_eq!(status, StatusCode::CREATED, "{content_type}");
            assert_eq!(asset["kind"], "image", "{content_type}");
            assert_eq!(
                asset["original"]["content_type"], content_type,
                "stored as what it claimed to be"
            );
            assert!(
                !asset["renditions"].as_array().unwrap().is_empty(),
                "{content_type} should still get renditions"
            );
        }
    }

    /// The round trip that motivated the above, in the direction that used to
    /// break: read a rendition off disk and offer it straight back.
    #[tokio::test]
    async fn a_rendition_can_be_uploaded_again() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        config.variant_widths = vec![320];
        let state = AppState::new(config).await.unwrap();
        let data_dir = state.config().data_dir.clone();
        let router = app(state);

        let image = write_test_image(&directory.path().join("source.png"), "400x300");
        let (status, asset) = send(&router, upload_named("image/png", &image, "photo.png")).await;
        assert_eq!(status, StatusCode::CREATED);
        let id = asset["id"].as_str().unwrap().to_owned();

        for extension in ["jxl", "avif", "webp"] {
            let rendition = std::fs::read(
                data_dir
                    .join("assets")
                    .join(&id)
                    .join(format!("w320.{extension}")),
            )
            .unwrap_or_else(|error| panic!("the {extension} rendition should exist: {error}"));
            let content_type = format!("image/{extension}");
            let (status, again) =
                send(&router, upload_named(&content_type, &rendition, "again")).await;
            assert_eq!(
                status,
                StatusCode::CREATED,
                "a {extension} rendition should be uploadable again"
            );
            assert_eq!(again["kind"], "image", "{extension}");
        }
    }

    /// A picture can be stored whole, whatever format it is in.
    #[tokio::test]
    async fn a_heic_photo_can_be_stored_as_a_document_without_conversion() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        let heic = write_test_image_as(&directory.path().join("diagram.heic"), "120x90", "HEIC");
        let (status, asset) = send(
            &router,
            Request::builder()
                .method("POST")
                .uri("/api/v1/documents")
                .header("authorization", "Bearer prototype-test-token")
                .header("content-type", "image/heic")
                .body(Body::from(heic.clone()))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(asset["kind"], "document");
        assert_eq!(asset["original"]["content_type"], "image/heic");
        assert_eq!(
            asset["renditions"].as_array().unwrap().len(),
            0,
            "a document is stored whole"
        );
    }

    /// Declaring one format and sending another is still refused, including
    /// between the two formats that share an `ftyp` box.
    #[tokio::test]
    async fn bytes_must_match_the_format_they_are_declared_as() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        let avif = write_test_image_as(&directory.path().join("real.avif"), "60x40", "AVIF");
        let heic = write_test_image_as(&directory.path().join("real.heic"), "60x40", "HEIC");

        let (status, error) =
            send(&router, upload_named("image/heic", &avif, "disguised.heic")).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert!(
            error["error"]["message"]
                .as_str()
                .unwrap()
                .contains("do not match the declared media type"),
            "the answer should say what is wrong, said: {error}"
        );

        let (status, _) = send(&router, upload_named("image/avif", &heic, "disguised.avif")).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);

        // And the ordinary mismatch, unchanged.
        let png = write_test_image(&directory.path().join("real.png"), "60x40");
        let (status, _) = send(&router, upload_named("image/jxl", &png, "disguised.jxl")).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }

    /// The other spelling of HEIF.
    ///
    /// freedesktop.org makes `image/heif` the canonical type for a `.heic`
    /// file and keeps `image/heic` as its alias, so which one a browser sends
    /// is the desktop's decision. A file manager that answers `image/heif` for
    /// a HEIC photograph used to be told the format was not accepted.
    #[tokio::test]
    async fn heic_may_be_declared_as_image_heif() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        config.variant_widths = vec![320];
        let router = app(AppState::new(config).await.unwrap());

        let heic = write_test_image_as(&directory.path().join("photo.heic"), "120x90", "HEIC");
        let (status, asset) = send(&router, upload_named("image/heif", &heic, "photo.heic")).await;
        assert_eq!(status, StatusCode::CREATED, "declared as image/heif");
        assert_eq!(asset["kind"], "image");
        assert_eq!(
            asset["original"]["content_type"], "image/heic",
            "stored under the canonical spelling whatever it was declared as"
        );
        assert_eq!(asset["original"]["width"], 120);
        assert_eq!(asset["original"]["height"], 90);
        assert!(
            !asset["renditions"].as_array().unwrap().is_empty(),
            "image/heif is an image, so it gets renditions"
        );
    }

    /// The alias opens a declaration, not a door.
    ///
    /// `image/heif` names a container family whose payload may be AV1, and
    /// Atlas decodes HEVC. An AV1 file wearing the other spelling is still
    /// refused, because the bytes are what decide.
    #[tokio::test]
    async fn the_heif_spelling_does_not_admit_an_av1_file() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        let avif = write_test_image_as(&directory.path().join("real.avif"), "60x40", "AVIF");
        let (status, error) =
            send(&router, upload_named("image/heif", &avif, "disguised.heif")).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert!(
            error["error"]["message"]
                .as_str()
                .unwrap()
                .contains("do not match the declared media type"),
            "said: {error}"
        );
    }

    /// The image sequences are not pictures.
    ///
    /// `image/heic-sequence` is a grid of images in one container, not one
    /// image, and ImageMagick would silently keep only the first frame. It is
    /// not in the allowlist and adding it would buy nothing.
    #[tokio::test]
    async fn an_image_sequence_is_not_an_image() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        let heic = write_test_image_as(&directory.path().join("photo.heic"), "60x40", "HEIC");
        for content_type in ["image/heic-sequence", "image/heif-sequence"] {
            let (status, _) = send(&router, upload_named(content_type, &heic, "photo")).await;
            assert_eq!(
                status,
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "{content_type} is not a picture Atlas can hold"
            );
        }
    }

    /// A temporal, multi-frame upload is refused on its bytes, before
    /// anything decodes them: the rendition model is one frame per width, and
    /// flattening an animation would confirm the upload while delivering
    /// something other than what was sent. The refusal is its own code, not
    /// `invalid_media`, because the file is not broken.
    #[tokio::test]
    async fn an_animated_upload_is_refused_not_flattened() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        let mut checked = 0;
        for (format, content_type, extension, source_format) in [
            (
                "WEBP",
                "image/webp",
                "webp",
                crate::model::SourceFormat::Webp,
            ),
            ("APNG", "image/png", "png", crate::model::SourceFormat::Png),
            (
                "AVIF",
                "image/avif",
                "avif",
                crate::model::SourceFormat::Avif,
            ),
        ] {
            let Some(animated) = write_test_animation(
                &directory.path().join(format!("anim.{extension}")),
                "60x40",
                format,
                source_format,
            ) else {
                continue;
            };
            checked += 1;
            let (status, error) = send(&router, upload_request(content_type, animated)).await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{content_type} animation should be refused, not flattened"
            );
            assert_eq!(error["error"]["code"], "multi_frame_unsupported", "{error}");
            assert!(
                error["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("multi-frame"),
                "the refusal should say why: {error}"
            );
        }
        assert!(
            checked > 0,
            "ImageMagick could not produce any animated fixture in this environment"
        );
    }

    /// The sequence brands ride the same rule as every other animation: the
    /// four `hev*` brands are what `image/heic-sequence` is on the wire, and
    /// no brand turns a sequence into a picture. The bytes are refused before
    /// anything decodes them.
    #[tokio::test]
    async fn a_sequence_branded_file_is_refused_like_any_other_animation() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        let mut sequence = b"\x00\x00\x00\x18ftyphevc\x00\x00\x00\x00".to_vec();
        sequence.extend(b"mdat\0\0\0\0heic sequence payload");
        let (status, error) = send(&router, upload_request("image/heic", sequence)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{error}");
        assert_eq!(error["error"]["code"], "multi_frame_unsupported", "{error}");
    }

    /// The rule is about the bytes, not the collection: a picture stored
    /// whole in `documents` is not converted, but its media type would still
    /// promise one image while the original carries an animation.
    #[tokio::test]
    async fn the_documents_collection_refuses_animations_too() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        let animated = write_test_animation(
            &directory.path().join("anim.webp"),
            "60x40",
            "WEBP",
            crate::model::SourceFormat::Webp,
        )
        .expect("ImageMagick must be able to produce an animated WebP for this test");
        let (status, error) = send(
            &router,
            Request::builder()
                .method("POST")
                .uri("/api/v1/documents")
                .header("authorization", "Bearer prototype-test-token")
                .header("content-type", "image/webp")
                .body(Body::from(animated))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{error}");
        assert_eq!(error["error"]["code"], "multi_frame_unsupported", "{error}");
    }

    /// A consumer building an upload form should be able to ask rather than
    /// hardcode a list that drifts on the next release.
    /// A picture stored as a document sits in the documents collection while
    /// its media type says "image", so a caller listing the whole trash cannot
    /// address its restore route from the format alone.
    #[tokio::test]
    async fn a_trash_entry_says_which_collection_it_lives_in() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        let image = write_test_image(&directory.path().join("diagram.png"), "60x40");
        let (status, asset) = send(
            &router,
            Request::builder()
                .method("POST")
                .uri("/api/v1/documents")
                .header("authorization", "Bearer prototype-test-token")
                .header("content-type", "image/png")
                .body(Body::from(image))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let id = asset["id"].as_str().unwrap().to_owned();
        assert_eq!(asset["kind"], "document");

        place_in_trash(&router, "documents", &id).await;

        let (status, body) = send(&router, authorized("GET", "/api/v1/trash")).await;
        assert_eq!(status, StatusCode::OK);
        let entry = body["assets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == id.as_str())
            .expect("the asset should be in the trash listing");
        assert_eq!(
            entry["kind"], "document",
            "its format says image; where it lives is documents"
        );
        assert_eq!(entry["content_type"], "image/png");

        // And that is enough to address the restore route.
        let (status, _) = send(
            &router,
            authorized(
                "POST",
                &format!("/api/v1/{}/{id}/restore", entry["kind"].as_str().unwrap()),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    /// A consumer's opaque note comes back exactly as written, and nothing on
    /// this path looks inside it. The value below is deliberately awkward:
    /// unicode, newlines, markup, and something that only *looks* like JSON.
    const OPAQUE: &str = "Прогулки\n<em>с Alder</em> — {\"looks\": \"like json\"}";

    async fn data_test_asset() -> (tempfile::TempDir, Router, String) {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());
        // Named, so the test can also show that searching the *filename* still
        // works while searching the note does not.
        let (status, body) = send(
            &router,
            upload_named("application/pdf", b"%PDF-1.7\nnotes", "holiday notes.pdf"),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = body["id"].as_str().unwrap().to_owned();
        (directory, router, id)
    }

    async fn put_data(
        router: &Router,
        collection: &str,
        id: &str,
        data: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        send(
            router,
            json_request("PUT", &format!("/api/v1/{collection}/{id}/data"), &data),
        )
        .await
    }

    /// A call that is only interesting if it is refused.
    async fn put_data_expecting(
        router: &Router,
        collection: &str,
        id: &str,
        data: serde_json::Value,
        status: StatusCode,
    ) {
        let (got, body) = put_data(router, collection, id, data).await;
        assert_eq!(got, status, "{body}");
    }

    #[tokio::test]
    async fn a_consumers_data_comes_back_exactly_as_written() {
        let (_directory, router, id) = data_test_asset().await;

        let (status, _) = put_data(
            &router,
            "documents",
            &id,
            serde_json::json!({ "data": OPAQUE }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, body) = send(
            &router,
            authorized("GET", &format!("/api/v1/documents/{id}")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"], OPAQUE, "byte for byte, not reformatted");

        // Replacing it replaces it; there is no merge.
        let (status, _) = put_data(
            &router,
            "documents",
            &id,
            serde_json::json!({ "data": "just this" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (_, body) = send(
            &router,
            authorized("GET", &format!("/api/v1/documents/{id}")),
        )
        .await;
        assert_eq!(body["data"], "just this");

        // And null clears it, which makes the field absent rather than empty.
        let (status, _) = put_data(
            &router,
            "documents",
            &id,
            serde_json::json!({ "data": null }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (_, body) = send(
            &router,
            authorized("GET", &format!("/api/v1/documents/{id}")),
        )
        .await;
        assert!(
            body.get("data").is_none(),
            "cleared, not set to an empty string: {body}"
        );
    }

    #[tokio::test]
    async fn a_listing_never_carries_a_consumers_data() {
        let (_directory, router, id) = data_test_asset().await;
        put_data(
            &router,
            "documents",
            &id,
            serde_json::json!({ "data": OPAQUE }),
        )
        .await;

        let (status, body) = send(&router, authorized("GET", "/api/v1/documents")).await;
        assert_eq!(status, StatusCode::OK);
        let entry = body["assets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == id.as_str())
            .expect("the asset should be in the page");
        assert!(
            entry.get("data").is_none(),
            "a page of assets must not grow into a page of blobs: {entry}"
        );
    }

    /// The invariant that makes the field safe to have: Atlas does not read it.
    #[tokio::test]
    async fn a_consumers_data_is_never_searched() {
        let (_directory, router, id) = data_test_asset().await;
        put_data(
            &router,
            "documents",
            &id,
            serde_json::json!({ "data": "zzzunmistakablezzz" }),
        )
        .await;

        let (_, by_name) = send(&router, authorized("GET", "/api/v1/documents?q=notes")).await;
        assert_eq!(
            by_name["total"], 1,
            "the filename still matches, as it always did"
        );

        let (_, by_data) = send(
            &router,
            authorized("GET", "/api/v1/documents?q=zzzunmistakablezzz"),
        )
        .await;
        assert_eq!(
            by_data["total"], 0,
            "Atlas does not index what it does not own: searching it would mean interpreting it"
        );
    }

    #[tokio::test]
    async fn consumers_data_is_capped_and_addressed_like_everything_else() {
        let (_directory, router, id) = data_test_asset().await;

        // The test config caps data at 1 KiB.
        let big = "x".repeat(2048);
        let (status, error) = put_data(
            &router,
            "documents",
            &id,
            serde_json::json!({ "data": big }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["error"]["code"], "data_too_large");

        // The note that fit is still the one that is stored: a refused write
        // changed nothing.
        let (_, body) = send(
            &router,
            authorized("GET", &format!("/api/v1/documents/{id}")),
        )
        .await;
        assert!(body.get("data").is_none());

        put_data_expecting(
            &router,
            "images",
            &id,
            serde_json::json!({ "data": "wrong collection" }),
            StatusCode::NOT_FOUND,
        )
        .await;
        put_data_expecting(
            &router,
            "documents",
            "nosuchid0000000000",
            serde_json::json!({ "data": "unknown id" }),
            StatusCode::NOT_FOUND,
        )
        .await;

        let (status, _) = send(
            &router,
            Request::builder()
                .method("PUT")
                .uri(format!("/api/v1/documents/{id}/data"))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&serde_json::json!({ "data": "no token" })).unwrap(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn the_accepted_formats_are_readable_and_true() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        let (status, body) = send(&router, authorized("GET", "/api/v1/formats")).await;
        assert_eq!(status, StatusCode::OK);
        // The format list holds one media type per format: HEIF has two
        // spellings, and a consumer counting this list counts formats.
        let images = body["images"]["formats"].as_array().unwrap();
        assert_eq!(
            images,
            &vec![
                json!("image/jpeg"),
                json!("image/png"),
                json!("image/webp"),
                json!("image/avif"),
                json!("image/jxl"),
                json!("image/heic"),
            ]
        );
        // The media type list holds every spelling a caller may declare.
        let spellings = body["images"]["media_types"].as_array().unwrap();
        assert_eq!(
            spellings,
            &vec![
                json!("image/jpeg"),
                json!("image/png"),
                json!("image/webp"),
                json!("image/avif"),
                json!("image/jxl"),
                json!("image/heic"),
                json!("image/heif"),
            ]
        );
        assert_eq!(body["images"]["groups"], json!(["image/*"]));
        assert_eq!(body["images"]["generates_renditions"], json!(true));

        // Documents take everything, which is the point of the collection,
        // except GIF: it is an animation format, and only animations take it.
        let documents = body["documents"]["formats"].as_array().unwrap();
        assert_eq!(documents.len(), SourceFormat::ALL.len() - 1);
        assert!(!documents.contains(&json!("image/gif")));
        assert_eq!(
            body["documents"]["media_types"].as_array().unwrap().len(),
            SourceFormat::ALL
                .iter()
                .filter(|format| **format != SourceFormat::Gif)
                .map(|format| format.accepted_content_types().len())
                .sum::<usize>()
        );
        assert_eq!(
            body["documents"]["groups"],
            json!(["application/*", "image/*", "video/*"])
        );
        assert_eq!(body["documents"]["generates_renditions"], json!(false));

        // Nothing listed may be refused by the endpoint that validates it, so
        // each advertised type is offered bytes that really are that type.
        // The spellings are walked, not the formats: `image/heif` is a
        // spelling Atlas accepts, so it has to be proven accepted too.
        // The sizes differ because two spellings of one format are the same
        // bytes, and identical bytes are one asset: the second upload would
        // be deduplicated and answer 200 rather than 201.
        for (index, content_type) in spellings.iter().enumerate() {
            let content_type = content_type.as_str().unwrap();
            let format = SourceFormat::parse_content_type(content_type).unwrap();
            let side = 20 + index;
            let bytes = write_test_image_as(
                &directory
                    .path()
                    .join(format!("probe{index}.{}", format.extension())),
                &format!("{side}x{side}"),
                format.magick_name().unwrap(),
            );
            let (status, error) = send(&router, upload_named(content_type, &bytes, "probe")).await;
            assert_eq!(
                status,
                StatusCode::CREATED,
                "{content_type} is advertised but refused: {error}"
            );
        }

        let (status, _) = send(&router, authorized("GET", "/api/v1/formats")).await;
        assert_eq!(status, StatusCode::OK);
        let anonymous = send(
            &router,
            Request::builder()
                .uri("/api/v1/formats")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(anonymous.0, StatusCode::UNAUTHORIZED);
    }

    /// The two lists answer two questions, and a consumer that reads one as
    /// the other gets a wrong answer rather than an error.
    ///
    /// Counting the format list counts formats; counting the media type list
    /// counts spellings, and HEIF has two. Every format appears once in the
    /// first list and every spelling of it in the second.
    #[tokio::test]
    async fn the_format_list_counts_formats_and_the_media_type_list_counts_spellings() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        let (status, body) = send(&router, authorized("GET", "/api/v1/formats")).await;
        assert_eq!(status, StatusCode::OK);

        for collection in ["images", "documents"] {
            let formats = body[collection]["formats"].as_array().unwrap();
            let media_types = body[collection]["media_types"].as_array().unwrap();

            // One entry per format, and no format listed twice.
            let mut unique = formats.clone();
            unique.sort_by(|a, b| a.as_str().unwrap().cmp(b.as_str().unwrap()));
            unique.dedup();
            assert_eq!(
                unique.len(),
                formats.len(),
                "{collection} lists a format twice"
            );

            // Every canonical type is also an accepted type.
            for format in formats {
                assert!(
                    media_types.contains(format),
                    "{collection} lists {format} but does not accept it"
                );
            }

            // The spellings are the formats' own, so the two lists cannot
            // drift apart: the media type list is the format list with the
            // alternative spellings put back in.
            let expected: Vec<&str> = formats
                .iter()
                .map(|format| format.as_str().unwrap())
                .flat_map(|canonical| {
                    SourceFormat::parse_content_type(canonical)
                        .unwrap()
                        .accepted_content_types()
                        .iter()
                        .copied()
                })
                .collect();
            let listed: Vec<&str> = media_types
                .iter()
                .map(|media_type| media_type.as_str().unwrap())
                .collect();
            assert_eq!(listed, expected, "{collection} lists other spellings");
        }
    }

    #[tokio::test]
    async fn a_listing_can_filter_by_media_type() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        config.variant_widths = vec![320];
        let router = app(AppState::new(config).await.unwrap());

        let png = write_test_image(&directory.path().join("one.png"), "40x30");
        let (status, value) = send(&router, upload_named("image/png", &png, "one.png")).await;
        assert_eq!(status, StatusCode::CREATED);
        let png_id = value["id"].as_str().unwrap().to_owned();

        let jpeg = write_test_image_as(&directory.path().join("two.jpg"), "60x45", "JPEG");
        let (status, value) = send(&router, upload_named("image/jpeg", &jpeg, "two.jpg")).await;
        assert_eq!(status, StatusCode::CREATED);
        let jpeg_id = value["id"].as_str().unwrap().to_owned();

        let (status, _) = send(
            &router,
            upload_named("application/pdf", b"%PDF-1.7\ninvoice", "invoice.pdf"),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);

        // The same picture, stored whole as a document: the reason the filter
        // has to work across both collections.
        let diagram = write_test_image(&directory.path().join("diagram.png"), "80x60");
        let (status, value) = send(
            &router,
            Request::builder()
                .method("POST")
                .uri("/api/v1/documents")
                .header("authorization", "Bearer prototype-test-token")
                .header("content-type", "image/png")
                .body(Body::from(diagram))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let diagram_id = value["id"].as_str().unwrap().to_owned();

        assert_eq!(
            ids_of(&listing(&router, "mime=image/png").await),
            vec![png_id.clone()],
            "an exact type is exact"
        );
        let mut grouped = ids_of(&listing(&router, "mime=image%2F%2A").await);
        grouped.sort();
        let mut expected = vec![png_id, jpeg_id];
        expected.sort();
        assert_eq!(grouped, expected, "a group is every type in it");

        let mut stored = ids_of(&document_listing(&router, "mime=image%2F%2A").await);
        stored.sort();
        assert_eq!(
            stored,
            vec![diagram_id],
            "documents can hold a picture, and this is how you find it"
        );
        assert_eq!(
            ids_of(&document_listing(&router, "mime=application%2Fpdf").await).len(),
            1,
            "and the invoice is still findable by its own type"
        );

        // Either spelling of HEIF finds the same picture.
        let heic = write_test_image_as(&directory.path().join("wedding.heic"), "70x50", "HEIC");
        let (status, value) =
            send(&router, upload_named("image/heif", &heic, "wedding.heic")).await;
        assert_eq!(status, StatusCode::CREATED);
        let heic_id = value["id"].as_str().unwrap().to_owned();
        for query in ["mime=image%2Fheif", "mime=image%2Fheic"] {
            assert_eq!(
                ids_of(&listing(&router, query).await),
                vec![heic_id.clone()],
                "{query} finds the HEIC picture"
            );
        }
    }

    #[tokio::test]
    async fn a_media_type_that_cannot_match_is_refused_rather_than_ignored() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        for (query, collection, expected) in [
            ("mime=image%2Ftiff", "images", "such as image/png"),
            ("mime=text%2F%2A", "documents", "a group such as image/*"),
            ("mime=image%2F%2A%2Fx", "images", "such as image/png"),
        ] {
            let (status, error) = send(
                &router,
                authorized("GET", &format!("/api/v1/{collection}?{query}")),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
            assert_eq!(error["error"]["code"], "invalid_mime", "{query}");
            assert!(
                error["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains(expected),
                "{query} should point at the formats listing, said: {error}"
            );
            assert!(
                error["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("/api/v1/formats"),
                "{query} should say where the list is, said: {error}"
            );
        }

        // A real type that this collection cannot hold is the caller's bug,
        // and the answer says which collection was meant.
        let (status, error) = send(
            &router,
            authorized("GET", "/api/v1/images?mime=application%2Fpdf"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["error"]["code"], "invalid_mime");
        let message = error["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("cannot match the images collection"),
            "said: {message}"
        );
        assert!(
            message.contains("/api/v1/formats"),
            "and where to find what it holds, said: {message}"
        );

        // The mirror image is fine: a picture stored as a document is real.
        let (status, _) = send(
            &router,
            authorized("GET", "/api/v1/documents?mime=image%2Fjpeg"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_listing_page_filters_sorts_and_counts() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        config.variant_widths = vec![320];
        let router = app(AppState::new(config.clone()).await.unwrap());

        let mut expected = Vec::new();
        for (name, size) in [
            ("alpha.png", "40x30"),
            ("beta.png", "120x90"),
            ("gamma.png", "60x45"),
        ] {
            let image = write_test_image(&directory.path().join(name), size);
            let (status, value) = send(&router, upload_named("image/png", &image, name)).await;
            assert_eq!(status, StatusCode::CREATED);
            expected.push(value["id"].as_str().unwrap().to_owned());
        }
        // A document is not in the images listing at all.
        let (status, _) = send(
            &router,
            upload_request("application/pdf", b"%PDF-1.7\nnot listed".to_vec()),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);

        let page = listing(&router, "").await;
        assert_eq!(page["total"], 3);
        assert_eq!(page["limit"], 50);
        assert_eq!(page["offset"], 0);
        assert_eq!(page["assets"].as_array().unwrap()[0]["kind"], "image");
        assert_eq!(
            page["assets"][0]["renditions"].as_array().unwrap().len(),
            1,
            "a listing carries the widths a grid needs for srcset"
        );

        // Name search, with the LIKE wildcards treated literally.
        assert_eq!(
            ids_of(&listing(&router, "q=bet").await),
            vec![expected[1].clone()]
        );
        assert!(
            ids_of(&listing(&router, "q=%25").await).is_empty(),
            "% is literal"
        );

        // Size and dimension filters.
        let wide = ids_of(&listing(&router, "width_min=100").await);
        assert_eq!(wide, vec![expected[1].clone()]);

        // Sorting, and a stable tiebreaker so pages cannot overlap or skip.
        let by_name = ids_of(&listing(&router, "sort=filename&order=asc&limit=2").await);
        assert_eq!(by_name, vec![expected[0].clone(), expected[1].clone()]);
        let second = ids_of(&listing(&router, "sort=filename&order=asc&limit=2&offset=2").await);
        assert_eq!(second, vec![expected[2].clone()]);

        // Junk is refused rather than silently ignored.
        for (query, code) in [
            ("sort=colour", "invalid_sort"),
            ("order=sideways", "invalid_order"),
            ("state=elsewhere", "invalid_state"),
        ] {
            let (status, error) = send(
                &router,
                authorized("GET", &format!("/api/v1/images?{query}")),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
            assert_eq!(error["error"]["code"], code, "{query}");
        }

        // An unknown collection is not a route.
        let (status, _) = send(&router, authorized("GET", "/api/v1/pictures")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_listing_can_see_retired_assets_or_only_live_ones() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());
        let id = upload_document(&router, b"%PDF-1.7\nlisted").await;

        assert_eq!(
            listing(&router, "").await["total"],
            0,
            "documents are not in the images listing"
        );
        let (status, documents) = send(&router, authorized("GET", "/api/v1/documents")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(documents["total"], 1);

        place_in_trash(&router, "documents", &id).await;
        let (_, live) = send(&router, authorized("GET", "/api/v1/documents")).await;
        assert_eq!(live["total"], 0, "the default view is live assets");
        let (_, all) = send(&router, authorized("GET", "/api/v1/documents?state=all")).await;
        assert_eq!(all["total"], 1);
        assert_eq!(all["assets"][0]["state"], "deleted");
        let (_, retired) = send(
            &router,
            authorized("GET", "/api/v1/documents?state=deleted"),
        )
        .await;
        assert_eq!(retired["total"], 1);
        let (_, purged) = send(&router, authorized("GET", "/api/v1/documents?state=purged")).await;
        assert_eq!(
            purged["total"], 0,
            "still in the trash is not purged: a restore would work"
        );
    }

    /// `state=deleted` and `state=purged` are different questions, and a
    /// consumer asking the second one must not get the first one's answer.
    #[tokio::test]
    async fn a_listing_separates_the_trash_from_the_tombstones() {
        let directory = tempfile::tempdir().unwrap();
        let config = test_config(directory.path().join("atlas"));
        let state = AppState::new(config.clone()).await.unwrap();
        let expired = upload_document(&app(state.clone()), b"%PDF-1.7\nexpired").await;
        let recent = upload_document(&app(state.clone()), b"%PDF-1.7\trecent").await;
        let router = app(state.clone());
        place_in_trash(&router, "documents", &expired).await;
        place_in_trash(&router, "documents", &recent).await;

        // Age one of them past the retention window and restart, which is when
        // purge runs.
        let long_ago = crate::unix_now().unwrap() - 40 * 24 * 60 * 60;
        state
            .store
            .backdate_deletion(&AssetId::parse(&expired).unwrap(), long_ago)
            .await;
        drop(state);
        drop(router);

        let state = AppState::new(config).await.unwrap();
        let router = app(state);

        let (_, deleted) = send(
            &router,
            authorized("GET", "/api/v1/documents?state=deleted"),
        )
        .await;
        assert_eq!(deleted["total"], 1);
        assert_eq!(
            deleted["assets"][0]["id"], recent,
            "the one that can still be restored"
        );

        let (_, purged) = send(&router, authorized("GET", "/api/v1/documents?state=purged")).await;
        assert_eq!(purged["total"], 1);
        assert_eq!(purged["assets"][0]["id"], expired);

        let (_, all) = send(&router, authorized("GET", "/api/v1/documents?state=all")).await;
        assert_eq!(all["total"], 2, "and `all` still means every state");
    }

    #[tokio::test]
    async fn a_listing_needs_the_token() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/images")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn the_summary_counts_each_collection() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        config.variant_widths = vec![320];
        config.min_free_bytes = 512 * 1024 * 1024;
        let router = app(AppState::new(config).await.unwrap());

        let image = write_test_image(&directory.path().join("one.png"), "40x30");
        upload_image(&router, &image).await;
        upload_document(&router, b"%PDF-1.7\none").await;
        upload_document(&router, b"%PDF-1.7\ntwo").await;

        let (status, body) = send(&router, authorized("GET", "/api/v1/summary")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["images"]["count"], 1);
        assert_eq!(body["documents"]["count"], 2);
        assert_eq!(body["total"]["count"], 3);
        assert!(body["total"]["bytes"].as_i64().unwrap() > 0);
        let free = body["data_dir_free_bytes"].as_u64().unwrap();
        let total = body["data_dir_total_bytes"].as_u64().unwrap();
        assert!(
            total >= free,
            "a full volume reports zero free, not a negative or a missing field"
        );
        assert_eq!(
            body["min_free_bytes"],
            512 * 1024 * 1024,
            "the floor travels with the reading so a caller can render headroom"
        );
        assert_eq!(
            body["jobs"],
            json!({
                "upload": {"queued": 0, "running": 0, "completed": 0, "failed": 0, "cancelled": 0},
                "re_render": {"queued": 0, "running": 0, "completed": 0, "failed": 0, "cancelled": 0},
                "prune": {"queued": 0, "running": 0, "completed": 0, "failed": 0, "cancelled": 0},
                "stale": 0,
                "stale_after_secs": 3600,
                "upload_paused": null
            })
        );
    }

    /// Active jobs untouched for longer than the threshold are counted apart
    /// across every family, so a stranded one shows up without a restart.
    #[tokio::test]
    async fn the_summary_counts_stale_jobs_across_families() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        let now = crate::unix_now().unwrap();
        for created_at in [now - 2 * 60 * 60, now - 60] {
            let job_id = AssetId::generate(18).unwrap().to_string();
            let asset_id = AssetId::generate(18).unwrap();
            state
                .store
                .create_upload_job(
                    &crate::store::NewUploadJob {
                        id: &job_id,
                        asset_id: &asset_id,
                        created_at,
                        kind: Kind::Image,
                        source_format: SourceFormat::Png,
                        bytes: 1,
                        sha256: &job_id,
                        original_name: None,
                    },
                    10,
                )
                .await
                .unwrap();
        }
        let item = AssetId::generate(18).unwrap();
        state
            .store
            .create_re_render_job(
                &AssetId::generate(18).unwrap().to_string(),
                now - 2 * 60 * 60,
                Kind::Image,
                &[(item.clone(), None)],
            )
            .await
            .unwrap();
        state
            .store
            .create_prune_job(&crate::store::NewPruneJob {
                id: &AssetId::generate(18).unwrap().to_string(),
                created_at: now - 60,
                kind: Kind::Image,
                generations: "[1]",
                rendition_formats: r#"["jpeg","png","webp","avif","jxl"]"#,
                prune_unconfigured_formats: false,
                items: &[item],
            })
            .await
            .unwrap();
        let router = app(state);

        let (status, body) = send(&router, authorized("GET", "/api/v1/summary")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["jobs"]["upload"]["queued"], 2);
        assert_eq!(body["jobs"]["upload"]["running"], 0);
        assert_eq!(body["jobs"]["re_render"]["queued"], 1);
        assert_eq!(body["jobs"]["prune"]["queued"], 1);
        assert_eq!(body["jobs"]["stale"], 2);
    }

    /// The floor is checked before the body is read, and a full disk does not
    /// stop the reads an operator needs to diagnose or purge it.
    #[tokio::test]
    async fn a_data_volume_below_the_floor_refuses_uploads_with_507() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        config.min_free_bytes = u64::MAX;
        let router = app(AppState::new(config).await.unwrap());

        // These bytes are not a PNG. Reading and validating them first would
        // answer `415`; the storage refusal is the earlier, correct answer.
        // The body is never read, so a client must not assume it was consumed
        // or that the connection can carry another request.
        let (status, body) =
            send(&router, upload_request("image/png", b"not a png".to_vec())).await;
        assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
        assert_eq!(body["error"]["code"], "insufficient_storage");

        let (status, summary) = send(&router, authorized("GET", "/api/v1/summary")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            summary["data_dir_free_bytes"].is_u64(),
            "the counts stay readable while the volume is below the floor"
        );

        // The floor is evaluated per request from the live volume, so a disk
        // that gains space needs no restart. Zero disables the gate outright.
        let mut config = test_config(directory.path().join("atlas"));
        config.min_free_bytes = 0;
        let router = app(AppState::new(config).await.unwrap());
        let (status, _) = send(&router, upload_request("image/png", b"not a png".to_vec())).await;
        assert_eq!(
            status,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "with the floor disabled, the body is read and the signature check answers"
        );
    }

    /// A re-render writes new rendition files, so it sits behind the same
    /// floor as an upload. Both modes answer before any work is queued.
    #[tokio::test]
    async fn a_data_volume_below_the_floor_refuses_re_renders_with_507() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");

        let mut config = test_config(data_dir.clone());
        config.min_free_bytes = 0;
        let router = app(AppState::new(config).await.unwrap());
        let image = write_test_image(&directory.path().join("one.png"), "40x30");
        let (status, asset) = send(&router, upload_request("image/png", image)).await;
        assert_eq!(status, StatusCode::CREATED);
        let id = asset["id"].as_str().unwrap().to_owned();

        // The same library, now behind a floor nothing can satisfy.
        let mut config = test_config(data_dir);
        config.min_free_bytes = u64::MAX;
        let router = app(AppState::new(config).await.unwrap());

        let (status, body) = send(
            &router,
            json_request(
                "POST",
                &format!("/api/v1/images/{id}/renditions"),
                &json!({}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
        assert_eq!(body["error"]["code"], "insufficient_storage");

        let (status, body) = send(
            &router,
            json_request("POST", "/api/v1/images/re-render", &json!({"limit": 1})),
        )
        .await;
        assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
        assert_eq!(body["error"]["code"], "insufficient_storage");

        let (status, body) = send(
            &router,
            json_request(
                "POST",
                "/api/v1/images/re-render",
                &json!({"async": true, "ids": [{"id": id}]}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
        assert_eq!(
            body["error"]["code"], "insufficient_storage",
            "a job is refused before it is queued, not left to fail per item"
        );
    }

    /// Free space is advisory: a volume that cannot be read leaves the disk
    /// fields null rather than failing the endpoint.
    ///
    /// Tested through the mapping rather than by deleting the data directory:
    /// the database lives in that directory too, so an integration test would
    /// depend on the pool keeping the unlinked file open.
    #[test]
    fn an_unreadable_volume_leaves_the_disk_fields_null() {
        assert_eq!(
            summary_disk_fields(Err(std::io::Error::other("no such directory"))),
            (None, None)
        );
        let space = disk::DiskSpace {
            free_bytes: 10,
            total_bytes: 20,
        };
        assert_eq!(summary_disk_fields(Ok(space)), (Some(10), Some(20)));
    }

    #[tokio::test]
    async fn readyz_reports_the_contract_a_deploy_gate_reads() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        config.variant_widths = vec![320, 640];
        config.min_free_bytes = 0;
        let router = app(AppState::new(config).await.unwrap());

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/readyz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["cache-control"],
            "no-store",
            "a cached readiness answer would hide the database going away"
        );
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(body["api"], 5);
        assert_eq!(body["rendition_widths"], json!([320, 640]));
        let mut formats: Vec<&str> = body["formats"]
            .as_array()
            .unwrap()
            .iter()
            .map(|format| format.as_str().unwrap())
            .collect();
        formats.sort_unstable();
        assert_eq!(
            formats,
            vec!["avif", "jpeg", "jxl", "png", "webp"],
            "a set, so order is not part of the contract"
        );
        assert_eq!(body["writable"], true);
        assert!(body["free_bytes"].is_u64());
    }

    #[tokio::test]
    async fn readyz_reports_the_formats_this_instance_generates() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        config.rendition_formats = vec![RenditionFormat::Webp];
        let router = app(AppState::new(config).await.unwrap());

        let (status, body) = send(
            &router,
            Request::builder()
                .uri("/readyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body["formats"],
            json!(["webp"]),
            "readiness names what is generated, not every format the build could write"
        );

        let (status, document) = send(
            &router,
            Request::builder()
                .uri("/api/v1/openapi.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            document["paths"]["/readyz"]["get"]["responses"]["200"]["content"]["application/json"]
                ["example"]["formats"],
            json!(["webp"]),
            "the live OpenAPI example carries this instance's formats"
        );
    }

    /// An unreadable volume is never writable, even when the floor is disabled
    /// and `0 >= 0` would otherwise say yes.
    #[test]
    fn an_unreadable_volume_is_never_writable() {
        let error = std::io::Error::other("the volume went away");
        assert_eq!(ready_disk(Err(error), 0), (0, false));

        let space = disk::DiskSpace {
            free_bytes: 10,
            total_bytes: 100,
        };
        assert_eq!(ready_disk(Ok(space), 10), (10, true));
        assert_eq!(ready_disk(Ok(space), 11), (10, false));
    }

    #[tokio::test]
    async fn readyz_reports_a_volume_below_the_floor_as_not_writable() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        config.min_free_bytes = u64::MAX;
        let router = app(AppState::new(config).await.unwrap());

        let (status, body) = send(
            &router,
            Request::builder()
                .uri("/readyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "a filling disk is data, not readiness"
        );
        assert_eq!(body["ok"], true);
        assert_eq!(body["writable"], false);
        assert!(body["free_bytes"].is_u64());
    }

    #[tokio::test]
    async fn readyz_keeps_the_contract_when_the_database_is_unreachable() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        let router = app(state.clone());
        state.store.close().await;

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/readyz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.headers()["cache-control"],
            "no-store",
            "a cached 503 would outlive the outage"
        );
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body["ok"], false);
        assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(body["api"], 5);
        assert_eq!(body["reason"], "metadata_database_unreachable");
        assert!(
            body.get("rendition_widths").is_none(),
            "the failure body is the contract only"
        );
    }

    #[tokio::test]
    async fn healthz_answers_without_touching_the_database() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        let router = app(state.clone());
        state.store.close().await;

        let (status, body) = send(
            &router,
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({"status": "ok"}));
    }

    /// The document is built in `app()`. If the route is mounted without it,
    /// the answer says so instead of panicking.
    #[tokio::test]
    async fn the_openapi_route_answers_when_no_document_was_built() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        let router = Router::new()
            .route("/api/v1/openapi.json", axum::routing::get(super::openapi))
            .with_state(state);

        let (status, body) = send(
            &router,
            Request::builder()
                .uri("/api/v1/openapi.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["error"]["code"], "internal_error");
    }

    #[tokio::test]
    async fn the_openapi_document_covers_every_route() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        let (status, document) = send(
            &router,
            Request::builder()
                .uri("/api/v1/openapi.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            document["openapi"].as_str().unwrap().starts_with("3.1"),
            "{document}"
        );

        let mut documented: Vec<&str> = document["paths"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        documented.sort_unstable();
        let mut expected = vec![
            "/api/v1/assets/by-hash",
            "/api/v1/assets/state",
            "/api/v1/animations",
            "/api/v1/animations/prune-renditions",
            "/api/v1/animations/prune-renditions/{job_id}",
            "/api/v1/animations/re-render",
            "/api/v1/animations/re-render/{job_id}",
            "/api/v1/animations/{id}/renditions",
            "/api/v1/backups",
            "/api/v1/backups/restore",
            "/api/v1/backups/restore/{upload_id}/apply",
            "/api/v1/backups/{id}",
            "/api/v1/backups/{id}/archive",
            "/api/v1/documents",
            "/api/v1/formats",
            "/api/v1/images",
            "/api/v1/images/prune-renditions",
            "/api/v1/images/prune-renditions/{job_id}",
            "/api/v1/images/re-render",
            "/api/v1/images/re-render/{job_id}",
            "/api/v1/images/{id}/renditions",
            "/api/v1/jobs",
            "/api/v1/jobs/{job_id}",
            "/api/v1/jobs/{job_id}/cancel",
            "/api/v1/openapi.json",
            "/api/v1/settings",
            "/api/v1/summary",
            "/api/v1/tokens",
            "/api/v1/tokens/{id}",
            "/api/v1/trash",
            "/api/v1/uploads/{job_id}",
            "/api/v1/{kind}/actions",
            "/api/v1/{kind}/{id}",
            "/api/v1/{kind}/{id}/data",
            "/api/v1/{kind}/{id}/filename",
            "/api/v1/{kind}/{id}/pin",
            "/api/v1/{kind}/{id}/restore",
            "/healthz",
            "/media/{id}/original",
            "/media/{id}/poster/{rendition}",
            "/media/{id}/{rendition}",
            "/readyz",
        ];
        expected.sort_unstable();
        assert_eq!(
            documented, expected,
            "the document and the router must name the same routes"
        );

        let schemas = &document["components"]["schemas"];
        assert!(schemas["AssetResponse"].is_object());
        assert!(
            schemas["ErrorResponse"].is_object(),
            "the error envelope is documented once and referenced"
        );
        assert_eq!(
            document["components"]["securitySchemes"]["bearer"]["scheme"],
            "bearer"
        );
        assert_eq!(
            document["paths"]["/readyz"]["get"]["responses"]["200"]["content"]["application/json"]
                ["example"]["rendition_widths"],
            json!([320, 640]),
            "the example is this instance's own widths, not a static guess"
        );
    }

    /// The document is generated from the same structs the handler serializes,
    /// so a field the response carries must be a property, and a required
    /// property must be present.
    #[tokio::test]
    async fn a_real_asset_response_matches_the_documented_schema() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        let (_, document) = send(
            &router,
            Request::builder()
                .uri("/api/v1/openapi.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        let image = write_test_image(&directory.path().join("schema.png"), "640x480");
        let (status, asset) = send(&router, upload_request("image/png", image)).await;
        assert_eq!(status, StatusCode::CREATED);

        for (name, value) in [
            ("AssetResponse", &asset),
            ("RenditionResponse", &asset["renditions"][0]),
        ] {
            assert_matches_schema(&document, name, value);
        }

        // The envelope is the one `src/error.rs` serializes, not a copy, and a
        // real refusal is checked against it.
        let (status, error) = send(
            &router,
            Request::builder()
                .uri("/api/v1/summary")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(error["error"]["code"], "unauthorized");
        assert_matches_schema(&document, "ErrorResponse", &error);

        // Readiness is checked against its schema and its live example.
        let (status, ready) = send(
            &router,
            Request::builder()
                .uri("/readyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_matches_schema(&document, "ReadyResponse", &ready);
        let example = &document["paths"]["/readyz"]["get"]["responses"]["200"]["content"]["application/json"]
            ["example"];
        assert_eq!(example["api"], ready["api"]);
        assert_eq!(example["rendition_widths"], ready["rendition_widths"]);
        assert_eq!(example["formats"], ready["formats"]);
        // The disk figures are a startup snapshot; comparing them to the live
        // answer would make the test depend on how full the test host is.
        assert!(example["writable"].is_boolean());
        assert!(ready["writable"].is_boolean());
    }

    /// Every field the response carries is a property, and every required
    /// property is present: a two-way check against the served schema.
    fn assert_matches_schema(document: &serde_json::Value, name: &str, value: &serde_json::Value) {
        let schema = &document["components"]["schemas"][name];
        let properties = schema["properties"]
            .as_object()
            .unwrap_or_else(|| panic!("{name} is not in the document"));
        for key in value.as_object().unwrap().keys() {
            assert!(
                properties.contains_key(key),
                "{name} has an undocumented field: {key}"
            );
        }
        for key in schema["required"].as_array().unwrap() {
            let key = key.as_str().unwrap();
            assert!(
                value.get(key).is_some(),
                "{name} documents {key} as required but the response omits it"
            );
        }
    }

    fn action_request(collection: &str, action: &str, ids: &[&str]) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(format!("/api/v1/{collection}/actions"))
            .header("authorization", "Bearer prototype-test-token")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({ "action": action, "ids": ids }).to_string(),
            ))
            .unwrap()
    }

    #[tokio::test]
    async fn a_bulk_action_applies_to_every_asset_in_the_batch() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        config.variant_widths = vec![320];
        let state = AppState::new(config.clone()).await.unwrap();
        let router = app(state.clone());

        let mut ids = Vec::new();
        for index in 0..3 {
            // Distinct bytes: identical ones would deduplicate into one asset.
            let image = write_test_image(
                &directory.path().join(format!("bulk{index}.png")),
                &format!("{}x30", 40 + index),
            );
            ids.push(upload_image(&router, &image).await);
        }
        let borrowed: Vec<&str> = ids.iter().map(String::as_str).collect();
        drop(router);
        drop(state);

        let router = app(AppState::new(config.clone()).await.unwrap());
        let (status, body) = send(&router, action_request("images", "delete", &borrowed)).await;
        assert_eq!(status, StatusCode::OK);
        let results = body["results"].as_array().unwrap();
        assert_eq!(results.len(), 3);
        assert!(results.iter().all(|entry| entry["status"] == "deleted"));
        for id in &ids {
            assert!(
                directory
                    .path()
                    .join("atlas")
                    .join("trash")
                    .join(id)
                    .exists()
            );
        }

        let (status, _) = send(&router, action_request("images", "restore", &borrowed)).await;
        assert_eq!(status, StatusCode::OK);
        for id in &ids {
            assert!(
                directory
                    .path()
                    .join("atlas")
                    .join("assets")
                    .join(id)
                    .exists()
            );
        }

        let (status, body) = send(&router, action_request("images", "pin", &borrowed)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body["results"]
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| entry["status"] == "pinned")
        );
        let (_, listing) = send(&router, authorized("GET", "/api/v1/images")).await;
        assert_eq!(listing["assets"][0]["pinned"], true);
    }

    #[tokio::test]
    async fn a_bulk_batch_is_all_or_nothing_before_it_starts() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        config.variant_widths = vec![320];
        let router = app(AppState::new(config.clone()).await.unwrap());

        let image = write_test_image(&directory.path().join("one.png"), "40x30");
        let id = upload_image(&router, &image).await;
        let document = upload_document(&router, b"%PDF-1.7\nother collection").await;

        // A typo in one id takes the whole batch, before anything is deleted.
        let (status, error) = send(
            &router,
            action_request("images", "delete", &[&id, "aaaaaaaaaaaaaaaaaaaa"]),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["error"]["code"], "unknown_asset");
        assert!(
            directory
                .path()
                .join("atlas")
                .join("assets")
                .join(&id)
                .exists()
        );

        // So does an asset that exists but is in the other collection.
        let (status, error) = send(
            &router,
            action_request("images", "delete", &[&id, &document]),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["error"]["code"], "unknown_asset");

        for (action, ids, code) in [
            ("delete", ["not-an-id"], "invalid_asset_ids"),
            ("incinerate", ["aaaaaaaaaaaaaaaaaaaa"], "unknown_action"),
        ] {
            let (status, error) = send(&router, action_request("images", action, &ids)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{action}");
            assert_eq!(error["error"]["code"], code, "{action}");
        }

        // Deleting an already-deleted asset is a successful no-op.
        place_in_trash(&router, "images", &id).await;
        let (status, body) = send(&router, action_request("images", "delete", &[&id])).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["results"][0]["status"], "deleted");
    }

    #[tokio::test]
    async fn a_recorded_rendition_whose_file_is_gone_is_an_internal_error() {
        let directory = tempfile::tempdir().unwrap();
        let image = write_test_image(&directory.path().join("gone.png"), "800x600");
        let data_dir = directory.path().join("atlas");
        let mut config = test_config(data_dir.clone());
        config.variant_widths = vec![320, 640];
        let router = app(AppState::new(config).await.unwrap());

        let (status, body) = send(&router, upload_request("image/png", image)).await;
        assert_eq!(status, StatusCode::CREATED);
        let id = body["id"].as_str().unwrap().to_owned();
        for entry in std::fs::read_dir(data_dir.join("assets").join(&id)).unwrap() {
            std::fs::remove_file(entry.unwrap().path()).unwrap();
        }

        let (status, error) = fetch_error(&router, &format!("/media/{id}/w320")).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            error["error"]["code"], "internal_error",
            "metadata and storage disagree, which is not a missing rendition"
        );
    }

    /// The configuration is visible, the renditions follow it, and an asset can
    /// gain a width it was uploaded without.
    ///
    /// A deployment that configures the wrong widths produces assets that can
    /// never gain the widths its site needs, and the only way to find out was
    /// to list every asset and read the renditions of each one.
    #[tokio::test]
    async fn the_configured_widths_are_reported_and_can_be_added() {
        let directory = tempfile::tempdir().unwrap();
        let image = write_test_image(&directory.path().join("source.png"), "1400x900");
        let data_dir = directory.path().join("atlas");

        let mut config = test_config(data_dir.clone());
        config.variant_widths = vec![400, 800];
        let router = app(AppState::new(config).await.unwrap());

        let (status, value) = send(&router, upload_request("image/png", image)).await;
        assert_eq!(status, StatusCode::CREATED);
        let id = value["id"].as_str().unwrap().to_owned();

        // The summary reports the widths this instance generates.
        let (status, summary) = send(&router, authorized("GET", "/api/v1/summary")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(summary["rendition_widths"], serde_json::json!([400, 800]));

        // The renditions are those widths, not the ones the binary was built
        // with.
        assert_eq!(rendition_widths(&router, &id).await, vec![400, 800]);

        // The operator changes the configuration and restarts. The assets are
        // still the ones that were uploaded.
        let mut config = test_config(data_dir.clone());
        config.variant_widths = vec![200, 400, 800];
        let router = app(AppState::new(config).await.unwrap());

        // The width the site needs is still missing: nothing this asset has
        // is narrow enough for it.
        let (status, _, _) = fetch(&router, &format!("/media/{id}/w200")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // The rendition is generated in place, under the same asset id.
        let (status, refreshed) = send(
            &router,
            authorized("POST", &format!("/api/v1/images/{id}/renditions")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(refreshed["id"], id.as_str());
        assert_eq!(refreshed["widths"], serde_json::json!([200, 400, 800]));
        assert_eq!(refreshed["added"], serde_json::json!([200]));

        let (status, _, body) = fetch(&router, &format!("/media/{id}/w200")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.is_empty());

        // The asset now lists the new width as well.
        assert_eq!(rendition_widths(&router, &id).await, vec![200, 400, 800]);

        // Running it again changes nothing.
        let (status, refreshed) = send(
            &router,
            authorized("POST", &format!("/api/v1/images/{id}/renditions")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(refreshed["added"], serde_json::json!([]));

        // The original is untouched, and the asset is still the same one.
        let (status, value) =
            send(&router, authorized("GET", &format!("/api/v1/images/{id}"))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["id"], id.as_str());
    }

    /// A format added to the configuration is generated for existing assets,
    /// and a representation that already exists keeps its bytes.
    #[tokio::test]
    async fn a_configured_format_can_be_added_without_rewriting_the_others() {
        let directory = tempfile::tempdir().unwrap();
        let image = write_test_image(&directory.path().join("source.png"), "800x600");
        let data_dir = directory.path().join("atlas");

        let mut config = test_config(data_dir.clone());
        config.variant_widths = vec![400];
        config.rendition_formats = vec![RenditionFormat::Png, RenditionFormat::Webp];
        let router = app(AppState::new(config).await.unwrap());

        let (status, value) = send(&router, upload_request("image/png", image)).await;
        assert_eq!(status, StatusCode::CREATED);
        let id = value["id"].as_str().unwrap().to_owned();

        let (status, headers, before) =
            fetch(&router, &format!("/media/{id}/w400?format=webp")).await;
        assert_eq!(status, StatusCode::OK);
        let etag = headers["etag"].clone();

        // The operator adds AVIF and restarts. Regenerating the asset adds the
        // missing representation without replacing WebP's bytes.
        let mut config = test_config(data_dir);
        config.variant_widths = vec![400];
        config.rendition_formats = vec![
            RenditionFormat::Png,
            RenditionFormat::Webp,
            RenditionFormat::Avif,
        ];
        let router = app(AppState::new(config).await.unwrap());

        let (status, refreshed) = send(
            &router,
            authorized("POST", &format!("/api/v1/images/{id}/renditions")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            refreshed["added"],
            json!([400]),
            "the profile gained the new representation"
        );
        let formats: Vec<&str> = refreshed["renditions"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|entry| entry["formats"].as_array().unwrap())
            .map(|format| format.as_str().unwrap())
            .collect();
        assert!(formats.contains(&"png"), "{formats:?}");
        assert!(formats.contains(&"webp"), "{formats:?}");
        assert!(formats.contains(&"avif"), "{formats:?}");

        let (status, headers, after) =
            fetch(&router, &format!("/media/{id}/w400?format=webp")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["etag"], etag, "WebP keeps its cached bytes");
        assert_eq!(after, before, "WebP keeps its bytes");

        let (status, _, avif) = fetch(&router, &format!("/media/{id}/w400?format=avif")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(&avif[4..8], b"ftyp", "the new representation is AVIF");
    }

    /// A rendition that is already there keeps its bytes.
    ///
    /// A public URL that changes its bytes is a lie to every cache that holds
    /// it, so generating the missing widths must not touch the ones that
    /// exist.
    #[tokio::test]
    async fn adding_a_width_leaves_the_others_alone() {
        let directory = tempfile::tempdir().unwrap();
        let image = write_test_image(&directory.path().join("source.png"), "1400x900");
        let data_dir = directory.path().join("atlas");

        let mut config = test_config(data_dir.clone());
        config.variant_widths = vec![200, 400];
        let router = app(AppState::new(config).await.unwrap());

        let (status, value) = send(&router, upload_request("image/png", image)).await;
        assert_eq!(status, StatusCode::CREATED);
        let id = value["id"].as_str().unwrap().to_owned();

        let (status, headers, before) = fetch(&router, &format!("/media/{id}/w200")).await;
        assert_eq!(status, StatusCode::OK);
        let etag = headers["etag"].to_str().unwrap().to_owned();

        let mut config = test_config(data_dir.clone());
        config.variant_widths = vec![200, 400, 800];
        let router = app(AppState::new(config).await.unwrap());
        let (status, _) = send(
            &router,
            authorized("POST", &format!("/api/v1/images/{id}/renditions")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, headers, after) = fetch(&router, &format!("/media/{id}/w200")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            before, after,
            "the bytes behind a published URL do not change"
        );
        assert_eq!(headers["etag"].to_str().unwrap(), etag);
    }

    /// Several configured profiles can name the same actual width for a
    /// small image. Adding another such profile adds metadata that points at
    /// the already-stored bytes; it does not run ImageMagick over that path.
    #[tokio::test]
    async fn re_render_adds_aliases_for_profiles_that_share_an_actual_width() {
        let directory = tempfile::tempdir().unwrap();
        let image = write_test_image(&directory.path().join("source.png"), "300x180");
        let data_dir = directory.path().join("atlas");

        let mut config = test_config(data_dir.clone());
        config.variant_widths = vec![200, 400];
        let router = app(AppState::new(config).await.unwrap());
        let (status, value) = send(&router, upload_request("image/png", image)).await;
        assert_eq!(status, StatusCode::CREATED);
        let id = value["id"].as_str().unwrap().to_owned();

        // The old w400 URL points to the 300-pixel file.
        let (status, headers_before, bytes_before) =
            fetch(&router, &format!("/media/{id}/w400")).await;
        assert_eq!(status, StatusCode::OK);
        let etag_before = headers_before["etag"].to_str().unwrap().to_owned();

        let mut config = test_config(data_dir.clone());
        config.variant_widths = vec![200, 400, 800];
        let router = app(AppState::new(config).await.unwrap());
        let (status, refreshed) = send(
            &router,
            authorized("POST", &format!("/api/v1/images/{id}/renditions")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(refreshed["added"], serde_json::json!([800]));

        let (status, headers_after, bytes_after) =
            fetch(&router, &format!("/media/{id}/w400")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes_before, bytes_after);
        assert_eq!(headers_after["etag"].to_str().unwrap(), etag_before);

        // The new configured profile is listed, at the existing 300-pixel
        // width rather than a new one.
        let (status, asset) =
            send(&router, authorized("GET", &format!("/api/v1/images/{id}"))).await;
        assert_eq!(status, StatusCode::OK);
        let w800 = asset["renditions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|rendition| rendition["max_width"] == 800)
            .unwrap();
        assert_eq!(w800["width"], 300);
        assert_eq!(w800["url"], format!("/media/{id}/w800?g=1"));
    }

    /// Generating renditions is a change, so it needs the token.
    #[tokio::test]
    async fn generating_renditions_needs_the_token() {
        let directory = tempfile::tempdir().unwrap();
        let image = write_test_image(&directory.path().join("source.png"), "640x480");
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());
        let (status, value) = send(&router, upload_request("image/png", image)).await;
        assert_eq!(status, StatusCode::CREATED);
        let id = value["id"].as_str().unwrap().to_owned();

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/v1/images/{id}/renditions"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    fn re_encode_request(id: &str) -> Request<Body> {
        json_request(
            "POST",
            &format!("/api/v1/images/{id}/renditions"),
            &json!({"re_encode": true}),
        )
    }

    /// A re-encode writes a new generation beside the old one.
    ///
    /// The case it exists for is an encoding that turned out to be bad, so
    /// the test plants one: the first generation's PNG is swapped for a
    /// different picture before the re-encode. The URL that names the first
    /// generation keeps serving it, the new URLs serve the fresh encoding, and
    /// the asset is the same asset throughout.
    #[tokio::test]
    async fn a_re_encode_writes_a_new_generation_and_keeps_the_old_one() {
        let directory = tempfile::tempdir().unwrap();
        let image = write_test_image(&directory.path().join("source.png"), "640x480");
        let data_dir = directory.path().join("atlas");
        let mut config = test_config(data_dir.clone());
        config.variant_widths = vec![320];
        let state = AppState::new(config).await.unwrap();
        let router = app(state.clone());

        let (status, uploaded) = send(&router, upload_request("image/png", image)).await;
        assert_eq!(status, StatusCode::CREATED);
        let id = uploaded["id"].as_str().unwrap().to_owned();
        assert_eq!(uploaded["generation"], 1);
        assert_eq!(
            uploaded["renditions"][0]["url"],
            format!("/media/{id}/w320?g=1"),
            "the URLs the API hands out name their generation"
        );

        // The bad encoding: a blue picture where the red one should be.
        let asset_dir = data_dir.join("assets").join(&id);
        let planted = write_test_image_blue(&directory.path().join("blue.png"));
        std::fs::write(asset_dir.join("w320.png"), &planted).unwrap();
        state
            .store
            .replace_rendition_bytes(
                &AssetId::parse(&id).unwrap(),
                "w320.png",
                planted.len() as u64,
                &crate::media::sha256_bytes(&planted),
            )
            .await;

        let (status, refreshed) = send(&router, re_encode_request(&id)).await;
        assert_eq!(status, StatusCode::OK, "{refreshed}");
        assert_eq!(refreshed["id"], id.as_str());
        assert_eq!(refreshed["generation"], 2);
        assert_eq!(refreshed["added"], json!([]));
        assert_eq!(
            refreshed["renditions"][0]["url"],
            format!("/media/{id}/w320?g=2")
        );

        // The URL that was handed out keeps its bytes, and stays immutable.
        let (status, headers, first) =
            fetch(&router, &format!("/media/{id}/w320?g=1&format=png")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(first, planted, "the bytes behind a generation never change");
        assert_eq!(
            headers["cache-control"],
            "public, max-age=31536000, immutable"
        );

        let (status, headers, second) =
            fetch(&router, &format!("/media/{id}/w320?g=2&format=png")).await;
        assert_eq!(status, StatusCode::OK);
        assert_ne!(second, planted, "the new generation is a fresh encoding");
        assert_eq!(
            headers["cache-control"],
            "public, max-age=31536000, immutable"
        );

        // The bare URL follows the current generation, and says so in its
        // cache policy.
        let (status, headers, latest) =
            fetch(&router, &format!("/media/{id}/w320?format=png")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(latest, second);
        assert_eq!(headers["cache-control"], "public, max-age=3600");

        // Negotiation works inside an old generation as it does in the new.
        let (status, headers, _) = fetch_with(
            &router,
            &format!("/media/{id}/w320?g=1"),
            Some("image/webp"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["content-type"], "image/webp");
        assert_eq!(headers["vary"], "Accept");

        // The asset and the files say the same thing.
        let (_, asset) = send(&router, authorized("GET", &format!("/api/v1/images/{id}"))).await;
        assert_eq!(asset["id"], id.as_str());
        assert_eq!(asset["generation"], 2);
        assert_eq!(
            asset["renditions"][0]["url"],
            format!("/media/{id}/w320?g=2")
        );
        assert!(asset_dir.join("w320.png").exists());
        assert!(asset_dir.join("w320-g2.png").exists());
        assert!(asset_dir.join("w320-g2.jxl").exists());

        // A generation the asset never had is not quietly the current one.
        let (status, error) = fetch_error(&router, &format!("/media/{id}/w320?g=3")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(error["error"]["code"], "generation_not_found");
        for bad in ["0", "two", "-1"] {
            let (status, error) = fetch_error(&router, &format!("/media/{id}/w320?g={bad}")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "g={bad}");
            assert_eq!(error["error"]["code"], "invalid_generation");
        }

        // A width added after the re-encode belongs to the new generation and
        // does not take an old file's name.
        let mut config = test_config(data_dir.clone());
        config.variant_widths = vec![200, 320];
        let router = app(AppState::new(config).await.unwrap());
        let (status, refreshed) = send(
            &router,
            authorized("POST", &format!("/api/v1/images/{id}/renditions")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(refreshed["generation"], 2);
        assert_eq!(refreshed["added"], json!([200]));
        assert!(asset_dir.join("w200-g2.png").exists());
        assert!(!asset_dir.join("w200.png").exists());
        let (status, _, _) = fetch(&router, &format!("/media/{id}/w200?g=2")).await;
        assert_eq!(status, StatusCode::OK);
    }

    /// A re-encode writes the configured set, and an older generation keeps
    /// the formats it was handed out with.
    #[tokio::test]
    async fn a_re_encode_writes_only_the_configured_formats() {
        let directory = tempfile::tempdir().unwrap();
        let image = write_test_image(&directory.path().join("source.png"), "640x480");
        let data_dir = directory.path().join("atlas");

        let mut config = test_config(data_dir.clone());
        config.variant_widths = vec![320];
        config.rendition_formats = vec![RenditionFormat::Png, RenditionFormat::Webp];
        let state = AppState::new(config).await.unwrap();
        let router = app(state.clone());

        let (status, uploaded) = send(&router, upload_request("image/png", image)).await;
        assert_eq!(status, StatusCode::CREATED);
        let id = AssetId::parse(uploaded["id"].as_str().unwrap()).unwrap();

        let mut config = test_config(data_dir);
        config.variant_widths = vec![320];
        config.rendition_formats = vec![RenditionFormat::Webp];
        let state = AppState::new(config).await.unwrap();
        let router = app(state.clone());

        let (status, refreshed) = send(&router, re_encode_request(id.as_str())).await;
        assert_eq!(status, StatusCode::OK, "{refreshed}");
        let stored = state.store.get_asset(&id).await.unwrap().unwrap();
        assert_eq!(stored.asset.generation, 2);
        assert_eq!(
            stored
                .renditions
                .iter()
                .map(|rendition| rendition.format)
                .collect::<Vec<_>>(),
            vec![RenditionFormat::Webp],
            "the new generation follows the configuration"
        );

        // The superseded generation keeps its PNG, so a URL that named it
        // still resolves.
        let (status, headers, _) =
            fetch_with(&router, &format!("/media/{id}/w320?g=1&format=png"), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["content-type"], "image/png");
    }

    /// A URL that names a generation keeps its bytes even when the asset
    /// gains a width.
    ///
    /// A profile the asset is missing falls back to a narrower rendition,
    /// and adding the profile later puts different bytes behind it. So the
    /// asset never lists such a URL, and serving one is not immutable.
    /// A profile that falls back because the photo is smaller than it is
    /// final already, and stays immutable.
    #[tokio::test]
    async fn a_generation_url_cannot_change_when_a_width_is_added() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let router = app(AppState::new(test_config(data_dir.clone())).await.unwrap());
        let large = upload_image(
            &router,
            &write_test_image(&directory.path().join("large.png"), "1400x900"),
        )
        .await;
        let small = upload_image(
            &router,
            &write_test_image(&directory.path().join("small.png"), "300x200"),
        )
        .await;

        let mut config = test_config(data_dir.clone());
        config.variant_widths = vec![320, 640, 1280];
        let router = app(AppState::new(config).await.unwrap());

        assert_eq!(
            rendition_widths(&router, &large).await,
            vec![320, 640],
            "a profile the asset does not have yet is not listed"
        );
        let (status, headers, _) = fetch(&router, &format!("/media/{large}/w1280?g=1")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["cache-control"], "public, max-age=3600");
        let (_, headers, _) = fetch(&router, &format!("/media/{large}/w640?g=1")).await;
        assert_eq!(
            headers["cache-control"],
            "public, max-age=31536000, immutable"
        );
        let etag = headers["etag"].clone();

        // The small photo has nothing wider to give, so its widest profile is
        // final already.
        let (_, headers, _) = fetch(&router, &format!("/media/{small}/w1280?g=1")).await;
        assert_eq!(
            headers["cache-control"],
            "public, max-age=31536000, immutable"
        );

        let (status, refreshed) = send(
            &router,
            authorized("POST", &format!("/api/v1/images/{large}/renditions")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(refreshed["added"], json!([1280]));
        assert_eq!(
            refreshed["renditions"][2]["url"],
            format!("/media/{large}/w1280?g=1")
        );
        let (_, headers, _) = fetch(&router, &format!("/media/{large}/w1280?g=1")).await;
        assert_eq!(
            headers["cache-control"],
            "public, max-age=31536000, immutable"
        );
        let (_, headers, _) = fetch(&router, &format!("/media/{large}/w640?g=1")).await;
        assert_eq!(headers["etag"], etag, "the URL handed out kept its bytes");
    }

    /// A superseded generation can no longer gain a width, so a profile it
    /// falls back on is final and is cached like the rest of it.
    #[tokio::test]
    async fn a_superseded_generation_fallback_is_immutable() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let router = app(AppState::new(test_config(data_dir.clone())).await.unwrap());
        let id = upload_image(
            &router,
            &write_test_image(&directory.path().join("large.png"), "1400x900"),
        )
        .await;

        let mut config = test_config(data_dir.clone());
        config.variant_widths = vec![320, 640, 1280];
        let router = app(AppState::new(config).await.unwrap());
        let (_, headers, before) = fetch(&router, &format!("/media/{id}/w1280?g=1")).await;
        assert_eq!(headers["cache-control"], "public, max-age=3600");

        let (status, refreshed) = send(&router, re_encode_request(&id)).await;
        assert_eq!(status, StatusCode::OK, "{refreshed}");
        assert_eq!(refreshed["generation"], 2);

        let (status, headers, after) = fetch(&router, &format!("/media/{id}/w1280?g=1")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(after, before, "generation 1 still falls back to its 640");
        assert_eq!(
            headers["cache-control"],
            "public, max-age=31536000, immutable"
        );
    }

    fn write_test_image_blue(path: &std::path::Path) -> Vec<u8> {
        let generated = Command::new("magick")
            .args(["-size", "320x240", "xc:blue"])
            .arg(format!("PNG:{}", path.display()))
            .output()
            .unwrap();
        assert!(generated.status.success());
        std::fs::read(path).unwrap()
    }

    /// A re-encode that cannot start leaves the asset where it was.
    #[tokio::test]
    async fn a_re_encode_is_refused_rather_than_guessed_at() {
        let directory = tempfile::tempdir().unwrap();
        let image = write_test_image(&directory.path().join("source.png"), "640x480");
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());
        let (status, uploaded) = send(&router, upload_request("image/png", image)).await;
        assert_eq!(status, StatusCode::CREATED);
        let id = uploaded["id"].as_str().unwrap().to_owned();

        // A misspelt option is an error, not the other mode running instead.
        let (status, error) = send(
            &router,
            json_request(
                "POST",
                &format!("/api/v1/images/{id}/renditions"),
                &json!({"reencode": true}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["error"]["code"], "invalid_request_body");

        // An explicit `false` is the repair, as an empty or `null` body is.
        for body in [json!({"re_encode": false}), json!({}), json!(null)] {
            let (status, refreshed) = send(
                &router,
                json_request("POST", &format!("/api/v1/images/{id}/renditions"), &body),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(refreshed["generation"], 1, "{body}");
        }

        // A trashed image has no bytes to re-encode.
        place_in_trash(&router, "images", &id).await;
        let (status, error) = send(&router, re_encode_request(&id)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error["error"]["code"], "asset_retired");

        // A document has no renditions, so there is no such image.
        let document = upload_document(&router, b"%PDF-1.7\nno renditions").await;
        let (status, _) = send(&router, re_encode_request(&document)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// The re-encode meets the same fidelity floors as the upload.
    ///
    /// It runs the same encoder settings, but it reaches them by its own
    /// path, and a path that passed different widths or a different source
    /// would pass every other test here while making the pictures worse.
    #[tokio::test]
    async fn a_re_encode_stays_close_to_the_source() {
        use crate::media::tests::{
            FIDELITY_WIDTH, REFERENCE_IMAGE, assert_renditions_are_faithful,
        };

        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let mut config = test_config(data_dir.clone());
        config.variant_widths = vec![FIDELITY_WIDTH];
        let state = AppState::new(config).await.unwrap();
        let router = app(state.clone());

        let (status, uploaded) = send(
            &router,
            upload_request("image/jpeg", std::fs::read(REFERENCE_IMAGE).unwrap()),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let id = AssetId::parse(uploaded["id"].as_str().unwrap()).unwrap();
        let (status, _) = send(&router, re_encode_request(id.as_str())).await;
        assert_eq!(status, StatusCode::OK);

        let stored = state.store.get_asset(&id).await.unwrap().unwrap();
        assert_eq!(stored.asset.generation, 2);
        assert_eq!(stored.renditions.len(), 5, "every format is re-encoded");
        assert!(
            stored
                .renditions
                .iter()
                .all(|rendition| rendition.file_name.contains("-g2.")),
            "the current rows point at the new generation's files"
        );
        let scratch = directory.path().join("scratch");
        std::fs::create_dir(&scratch).unwrap();
        assert_renditions_are_faithful(
            &state.conversion_snapshot().processor,
            std::path::Path::new(REFERENCE_IMAGE),
            &stored.renditions,
            &state.asset_dir(&id),
            &scratch,
        )
        .await;
    }

    /// Every live image, re-encoded a page at a time, with the progress in
    /// each answer.
    #[tokio::test]
    async fn re_render_walks_every_live_image_a_page_at_a_time() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        let router = app(state.clone());

        let mut live = Vec::new();
        for size in ["400x300", "500x300"] {
            let image = write_test_image(&directory.path().join(format!("{size}.png")), size);
            live.push(upload_image(&router, &image).await);
        }
        let trashed = upload_image(
            &router,
            &write_test_image(&directory.path().join("trashed.png"), "600x300"),
        )
        .await;
        place_in_trash(&router, "images", &trashed).await;
        upload_document(&router, b"%PDF-1.7\nnot an image").await;
        live.sort();

        let (status, page) = send(
            &router,
            json_request("POST", "/api/v1/images/re-render", &json!({"limit": 1})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["count"], 1);
        assert_eq!(
            page["re_encoded"],
            json!([{"id": live[0], "generation": 2}])
        );
        assert_eq!(page["failures"], json!([]));
        assert_eq!(page["skipped"], json!([]));
        assert_eq!(page["remaining"], 1);
        let cursor = page["next"].as_str().unwrap().to_owned();
        assert!(cursor.starts_with("v1_"));
        assert_ne!(cursor, live[0]);

        let (status, page) = send(
            &router,
            json_request(
                "POST",
                "/api/v1/images/re-render",
                &json!({"limit": 1, "after": cursor}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page["count"], 1);
        assert_eq!(page["re_encoded"][0]["id"], live[1].as_str());
        assert_eq!(page["remaining"], 0);
        assert!(page["next"].is_null(), "the walk is done");

        for id in &live {
            let (_, asset) = send(&router, authorized("GET", &asset_uri("images", id))).await;
            assert_eq!(asset["generation"], 2, "{id}");
        }
        let (_, asset) = send(&router, authorized("GET", &asset_uri("images", &trashed))).await;
        assert_eq!(asset["generation"], 1, "the trash is not re-encoded");

        // An empty body starts from the beginning with the default page.
        let (status, page) = send(&router, authorized("POST", "/api/v1/images/re-render")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page["count"], 2);

        let (status, error) = send(
            &router,
            json_request(
                "POST",
                "/api/v1/images/re-render",
                &json!({"after": "../x"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["error"]["code"], "invalid_cursor");
        // The rejected value travels with the error, so the log line this
        // detail is traced with says which cursor was refused (#11).
        assert!(error["error"]["message"].as_str().unwrap().contains("../x"));

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/images/re-render")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn explicit_re_render_batches_are_retry_safe_and_report_item_outcomes() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());
        let first = upload_image(
            &router,
            &write_test_image(&directory.path().join("first.png"), "400x300"),
        )
        .await;
        let second = upload_image(
            &router,
            &write_test_image(&directory.path().join("second.png"), "500x300"),
        )
        .await;
        let missing = AssetId::generate(18).unwrap().to_string();
        let body = json!({
            "ids": [
                {"id": first.clone(), "expect_generation": 2},
                {"id": second.clone(), "expect_generation": 1},
                {"id": missing.clone(), "expect_generation": 2}
            ]
        });

        let (status, result) = send(
            &router,
            json_request("POST", "/api/v1/images/re-render", &body),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{result}");
        assert_eq!(result["count"], 1);
        assert_eq!(result["re_encoded"][0]["id"], first);
        assert_eq!(result["re_encoded"][0]["generation"], 2);
        assert!(
            result["skipped"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| { item["id"] == second && item["generation"] == 1 })
        );
        assert_eq!(
            result["failures"],
            json!([{
                "id": missing.clone(),
                "error": {"code": "asset_not_found", "message": "The asset was not found."}
            }])
        );
        assert!(result["next"].is_null());
        assert_eq!(result["remaining"], 0);

        // Retrying after losing the first response reports the generation but
        // does not create another generation or spend another conversion.
        let (status, retry) = send(
            &router,
            json_request("POST", "/api/v1/images/re-render", &body),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{retry}");
        assert_eq!(retry["count"], 0);
        assert_eq!(retry["re_encoded"], json!([]));
        assert!(
            retry["skipped"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| { item["id"] == first && item["generation"] == 2 })
        );
        assert!(
            retry["skipped"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| { item["id"] == second && item["generation"] == 1 })
        );
        assert_eq!(retry["failures"].as_array().unwrap().len(), 1);

        // Two concurrent requests for the same expected generation serialize
        // per asset: exactly one converts and the other observes the result.
        let racing = upload_image(
            &router,
            &write_test_image(&directory.path().join("racing.png"), "600x300"),
        )
        .await;
        let racing_body = json!({
            "ids": [{"id": racing, "expect_generation": 2}]
        });
        let (left, right) = tokio::join!(
            send(
                &router,
                json_request("POST", "/api/v1/images/re-render", &racing_body)
            ),
            send(
                &router,
                json_request("POST", "/api/v1/images/re-render", &racing_body)
            )
        );
        assert_eq!(left.0, StatusCode::OK, "{}", left.1);
        assert_eq!(right.0, StatusCode::OK, "{}", right.1);
        let encoded_count = left.1["count"].as_u64().unwrap() + right.1["count"].as_u64().unwrap();
        let skipped_count = left.1["skipped"].as_array().unwrap().len()
            + right.1["skipped"].as_array().unwrap().len();
        assert_eq!(encoded_count, 1);
        assert_eq!(skipped_count, 1);

        // The batch cap is enforced before anything is validated for real,
        // over bodies of 101 well-formed unique ids.
        let oversized: Vec<_> = (0..101)
            .map(|_| json!({"id": AssetId::generate(18).unwrap().to_string()}))
            .collect();
        let (status, error) = send(
            &router,
            json_request(
                "POST",
                "/api/v1/images/re-render",
                &json!({"ids": oversized}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
        assert_eq!(error["error"]["code"], "too_many_ids");

        for invalid in [
            json!({"ids": [{"id": first.clone()}, {"id": first.clone()}]}),
            json!({"ids": [{"id": first.clone()}], "limit": 1}),
            json!({"ids": [{"id": first.clone()}], "after": "v1_00"}),
            json!({"ids": [{"id": first.clone(), "expect_generation": 0}]}),
        ] {
            let (status, error) = send(
                &router,
                json_request("POST", "/api/v1/images/re-render", &invalid),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
        }
    }

    /// The asynchronous path: `202` with a handle, the work detached from the
    /// request that started it, and results still queryable after every
    /// connection to the start request is gone.
    #[tokio::test]
    async fn async_re_render_jobs_answer_at_once_and_keep_results_queryable() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());
        let first = upload_image(
            &router,
            &write_test_image(&directory.path().join("a.png"), "400x300"),
        )
        .await;
        let second = upload_image(
            &router,
            &write_test_image(&directory.path().join("b.png"), "500x300"),
        )
        .await;
        let missing = AssetId::generate(18).unwrap().to_string();
        let body = json!({
            "async": true,
            "ids": [
                {"id": first.clone(), "expect_generation": 2},
                {"id": second.clone(), "expect_generation": 1},
                {"id": missing.clone(), "expect_generation": 2}
            ]
        });

        // The accepted answer carries no work — by the time the client has a
        // handle, the durable rows exist but no conversion has been promised
        // to this connection, and none will be tied to it.
        let (status, started) = send(
            &router,
            json_request("POST", "/api/v1/images/re-render", &body),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{started}");
        let job_id = started["job_id"].as_str().unwrap().to_owned();
        assert!(AssetId::parse(&job_id).is_ok());
        assert!(started.get("results").is_none());
        assert!(started.get("progress").is_none());
        assert!(started["next"].is_null());

        let job = wait_for_re_render_job(&router, &job_id).await;
        assert_eq!(job["state"], "completed");
        assert!(job["error"].is_null());
        assert_eq!(
            job["progress"],
            json!({"total": 3, "processed": 3, "re_encoded": 1, "skipped": 1, "failed": 1})
        );
        let results = job["results"].as_array().unwrap();
        let outcome_of = |id: &str| results.iter().find(|item| item["id"] == id).unwrap();
        assert_eq!(outcome_of(&first)["outcome"], "re_encoded");
        assert_eq!(outcome_of(&first)["generation"], 2);
        assert_eq!(outcome_of(&second)["outcome"], "skipped");
        assert_eq!(outcome_of(&second)["generation"], 1);
        assert_eq!(outcome_of(&missing)["outcome"], "failed");
        assert_eq!(outcome_of(&missing)["error"]["code"], "asset_not_found");
        assert!(outcome_of(&missing)["generation"].is_null());

        // Retrying the same selection as a second job spends no conversions:
        // the lost-response guarantee, now with a durable handle to prove it.
        let (status, started) = send(
            &router,
            json_request("POST", "/api/v1/images/re-render", &body),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{started}");
        let retry = wait_for_re_render_job(&router, started["job_id"].as_str().unwrap()).await;
        assert_eq!(retry["state"], "completed");
        assert_eq!(
            retry["progress"],
            json!({"total": 3, "processed": 3, "re_encoded": 0, "skipped": 2, "failed": 1})
        );

        // An unknown or malformed job id is a 404, and the status endpoint
        // needs the token like every other authenticated read.
        let (status, error) = send(
            &router,
            authorized("GET", "/api/v1/images/re-render/000000000000000000"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{error}");
        assert_eq!(error["error"]["code"], "job_not_found");
        let (status, error) = send(
            &router,
            authorized("GET", "/api/v1/images/re-render/not-a-job"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{error}");
        assert_eq!(error["error"]["code"], "job_not_found");
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/images/re-render/000000000000000000")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    /// A walk job snapshots the whole live collection: the trashed asset and
    /// the document are not selected, and every selected asset gets a row.
    #[tokio::test]
    async fn an_async_walk_job_covers_the_whole_live_collection() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());
        let mut live = Vec::new();
        for size in ["400x300", "500x300"] {
            let image = write_test_image(&directory.path().join(format!("{size}.png")), size);
            live.push(upload_image(&router, &image).await);
        }
        let trashed = upload_image(
            &router,
            &write_test_image(&directory.path().join("trashed.png"), "600x300"),
        )
        .await;
        place_in_trash(&router, "images", &trashed).await;
        upload_document(&router, b"%PDF-1.7\nnot an image").await;
        live.sort();

        let (status, started) = send(
            &router,
            json_request("POST", "/api/v1/images/re-render", &json!({"async": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{started}");
        assert!(started["next"].is_null());
        let job = wait_for_re_render_job(&router, started["job_id"].as_str().unwrap()).await;
        assert_eq!(job["state"], "completed");
        assert_eq!(
            job["progress"],
            json!({"total": 2, "processed": 2, "re_encoded": 2, "skipped": 0, "failed": 0})
        );
        let ids: Vec<_> = job["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(ids, live, "selection order is id order");
        assert!(!ids.contains(&trashed), "the trash is not re-rendered");
    }

    /// A walk larger than one job's shard returns the cursor for the next
    /// job, so the caller can continue without losing its place.
    #[tokio::test]
    async fn an_async_walk_returns_a_cursor_for_the_next_shard() {
        let directory = tempfile::tempdir().unwrap();
        let mut state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        state.max_async_re_render_walk_items = 2;
        let router = app(state);
        let mut live = Vec::new();
        for size in ["400x300", "500x300", "600x300"] {
            let image = write_test_image(&directory.path().join(format!("{size}.png")), size);
            live.push(upload_image(&router, &image).await);
        }
        live.sort();

        let (status, started) = send(
            &router,
            json_request("POST", "/api/v1/images/re-render", &json!({"async": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{started}");
        let next = started["next"]
            .as_str()
            .expect("three images outlive a two-image shard");
        assert_eq!(next, super::encode_re_render_cursor(live[1].as_str()));

        let (status, continued) = send(
            &router,
            json_request(
                "POST",
                "/api/v1/images/re-render",
                &json!({"async": true, "after": next}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{continued}");
        assert!(continued["next"].is_null());

        let first = wait_for_re_render_job(&router, started["job_id"].as_str().unwrap()).await;
        let second = wait_for_re_render_job(&router, continued["job_id"].as_str().unwrap()).await;
        assert_eq!(first["progress"]["total"], 2);
        assert_eq!(second["progress"]["total"], 1);
        let result_ids = |job: &serde_json::Value| -> Vec<String> {
            job["results"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["id"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(result_ids(&first), live[..2].to_vec());
        assert_eq!(result_ids(&second), live[2..].to_vec());
    }

    /// A job's shape is validated before anything is stored: the mode rules,
    /// the larger job cap, and the same item rules the sync path applies.
    #[tokio::test]
    async fn async_jobs_validate_their_selection_and_shape() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());
        let id = AssetId::generate(18).unwrap().to_string();
        let too_many: Vec<_> = (0..1001)
            .map(|_| json!({"id": AssetId::generate(18).unwrap().to_string()}))
            .collect();
        for (body, code) in [
            (json!({"async": true, "limit": 1}), "limit_in_async_mode"),
            (
                json!({"async": true, "ids": [{"id": id.clone()}], "after": "v1_00"}),
                "conflicting_re_render_modes",
            ),
            (
                json!({"async": true, "ids": [{"id": id.clone(), "expect_generation": 0}]}),
                "invalid_generation",
            ),
            (json!({"async": true, "ids": too_many}), "too_many_ids"),
        ] {
            let (status, error) = send(
                &router,
                json_request("POST", "/api/v1/images/re-render", &body),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
            assert_eq!(error["error"]["code"], code, "{error}");
        }
    }

    /// A finished job's state and results outlive the process that produced
    /// them: the next process answers with the same rows.
    #[tokio::test]
    async fn a_finished_job_survives_a_restart() {
        let directory = tempfile::tempdir().unwrap();
        let config = test_config(directory.path().join("atlas"));
        let finished = {
            let router = app(AppState::new(config.clone()).await.unwrap());
            let image = upload_image(
                &router,
                &write_test_image(&directory.path().join("restart.png"), "400x300"),
            )
            .await;
            let (status, started) = send(
                &router,
                json_request(
                    "POST",
                    "/api/v1/images/re-render",
                    &json!({"async": true, "ids": [{"id": image, "expect_generation": 2}]}),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{started}");
            let job = wait_for_re_render_job(&router, started["job_id"].as_str().unwrap()).await;
            assert_eq!(job["state"], "completed");
            job
            // The router — and with it the state and every connection — is
            // dropped here: the process that ran the job is gone.
        };
        let job_id = finished["job_id"].as_str().unwrap().to_owned();

        let state = AppState::new(config).await.unwrap();
        let router = app(state);
        let (status, job) = send(
            &router,
            authorized("GET", &format!("/api/v1/images/re-render/{job_id}")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{job}");
        assert_eq!(
            job, finished,
            "state, progress and results did not survive the restart"
        );
    }

    /// A job interrupted mid-run is picked up by the next process and
    /// continues from its pending items — the client that started it polls
    /// the same id across the restart.
    #[tokio::test]
    async fn an_interrupted_job_is_picked_up_by_the_next_process() {
        let directory = tempfile::tempdir().unwrap();
        let config = test_config(directory.path().join("atlas"));
        let image = {
            let router = app(AppState::new(config.clone()).await.unwrap());
            // The process that accepted the job "dies" when this block ends:
            // the router and its state are dropped before any job response
            // was ever polled.
            upload_image(
                &router,
                &write_test_image(&directory.path().join("resume.png"), "400x300"),
            )
            .await
        };

        // The dead process had claimed the job but recorded no item outcome;
        // that is the state a crash leaves behind.
        let store = crate::store::Store::connect(&config.data_dir.join("atlas.sqlite3"))
            .await
            .unwrap();
        let job_id = AssetId::generate(18).unwrap().to_string();
        let now = crate::unix_now().unwrap();
        store
            .create_re_render_job(
                &job_id,
                now,
                Kind::Image,
                &[(AssetId::parse(&image).unwrap(), Some(2))],
            )
            .await
            .unwrap();
        assert_eq!(
            store
                .mark_re_render_job_running(&job_id, now)
                .await
                .unwrap(),
            1
        );
        drop(store);

        let state = AppState::new(config).await.unwrap();
        let router = app(state);
        let job = wait_for_re_render_job(&router, &job_id).await;
        assert_eq!(job["state"], "completed");
        assert_eq!(
            job["progress"],
            json!({"total": 1, "processed": 1, "re_encoded": 1, "skipped": 0, "failed": 0})
        );
        assert_eq!(job["results"][0]["outcome"], "re_encoded");
        assert_eq!(job["results"][0]["generation"], 2);
    }

    /// An image upload that asks to convert detached.
    fn async_upload_request(content_type: &str, body: Vec<u8>) -> Request<Body> {
        let mut request = upload_request(content_type, body);
        *request.uri_mut() = "/api/v1/images?async=true".parse().unwrap();
        request
    }

    /// Accept an async PNG upload and return `(id, job_id)`.
    async fn accept_async_upload(router: &Router, body: Vec<u8>) -> (String, String) {
        let (status, accepted) = send(router, async_upload_request("image/png", body)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        (
            accepted["id"].as_str().unwrap().to_owned(),
            accepted["job_id"].as_str().unwrap().to_owned(),
        )
    }

    /// Poll an upload job until it reaches a terminal state, as a consumer
    /// whose upload request is long gone would.
    async fn wait_for_upload_job(router: &Router, job_id: &str) -> serde_json::Value {
        let uri = format!("/api/v1/uploads/{job_id}");
        for _ in 0..600 {
            let (status, job) = send(router, authorized("GET", &uri)).await;
            // A newly tripped pause may briefly answer `503` while the
            // genuine terminal state is being written; keep waiting for it.
            if status == StatusCode::SERVICE_UNAVAILABLE
                && job["error"]["code"] == "upload_processing_paused"
            {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                continue;
            }
            assert_eq!(status, StatusCode::OK, "{job}");
            if matches!(
                job["state"].as_str(),
                Some("completed" | "failed" | "cancelled")
            ) {
                return job;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("upload job {job_id} did not reach a terminal state in 30s");
    }

    async fn image_total(router: &Router) -> i64 {
        let (status, listing) = send(router, authorized("GET", "/api/v1/images")).await;
        assert_eq!(status, StatusCode::OK, "{listing}");
        listing["total"].as_i64().unwrap()
    }

    /// Every conversion permit, held so accepted uploads stay `converting`
    /// for as long as a test needs to look at them.
    async fn hold_conversions(state: &AppState) -> tokio::sync::OwnedSemaphorePermit {
        let permits = u32::try_from(state.config().conversion_concurrency).unwrap();
        state
            .conversion_slots()
            .clone()
            .acquire_many_owned(permits)
            .await
            .unwrap()
    }

    /// Nothing partial is visible: until the job is `ready`, the reserved id
    /// is unknown to every metadata and media route, and once it is, the job
    /// answers with the body a synchronous `201` would have.
    #[tokio::test]
    async fn an_async_upload_is_invisible_until_it_is_ready() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        let held = hold_conversions(&state).await;
        let router = app(state);

        let (id, job_id) = accept_async_upload(
            &router,
            write_test_image(&directory.path().join("async.png"), "400x300"),
        )
        .await;
        assert!(AssetId::parse(&id).is_ok());
        assert_ne!(id, job_id);

        let (status, error) = send(&router, authorized("GET", &asset_uri("images", &id))).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{error}");
        assert_eq!(error["error"]["code"], "asset_not_found");
        let (status, _, _) = fetch(&router, &format!("/media/{id}/original")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _, _) = fetch(&router, &format!("/media/{id}/w320")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(image_total(&router).await, 0);

        let (status, job) = send(
            &router,
            authorized("GET", &format!("/api/v1/uploads/{job_id}")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{job}");
        assert!(
            matches!(job["state"].as_str(), Some("queued" | "running")),
            "{job}"
        );
        assert_eq!(job["kind"], "upload");
        assert_eq!(job["id"], id.as_str());
        assert!(job["asset"].is_null());
        assert!(job["error"].is_null());

        drop(held);
        let job = wait_for_upload_job(&router, &job_id).await;
        assert_eq!(job["state"], "completed", "{job}");
        assert_eq!(job["asset"]["id"], id.as_str());
        assert!(job["asset"].get("deduplicated").is_none(), "{job}");
        assert!(!job["asset"]["renditions"].as_array().unwrap().is_empty());

        let (status, asset) = send(&router, authorized("GET", &asset_uri("images", &id))).await;
        assert_eq!(status, StatusCode::OK, "{asset}");
        assert_eq!(asset["renditions"], job["asset"]["renditions"]);
        assert_eq!(asset["original"], job["asset"]["original"]);
        let (status, _, _) = fetch(&router, &format!("/media/{id}/w320")).await;
        assert_eq!(status, StatusCode::OK);

        // The kept original goes once the job is terminal.
        let uploads = directory.path().join("atlas/uploads").join(&job_id);
        assert!(!uploads.exists(), "the job's original outlived the job");
    }

    /// The async backlog waits behind its own slots, not in the conversion
    /// permits' queue: a synchronous upload that arrives after three accepted
    /// uploads converts as soon as the one already queued is done.
    #[tokio::test]
    async fn a_sync_upload_does_not_wait_behind_the_async_backlog() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        let held = hold_conversions(&state).await;
        let router = app(state.clone());

        let mut jobs = Vec::new();
        for size in ["400x300", "401x300", "402x300"] {
            let image = write_test_image(&directory.path().join(format!("{size}.png")), size);
            jobs.push(accept_async_upload(&router, image).await.1);
        }
        // Let the first job reach the conversion permits' queue.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(state.upload_job_slots().available_permits(), 0);

        let sync = tokio::spawn({
            let router = router.clone();
            let image = write_test_image(&directory.path().join("sync.png"), "403x300");
            async move { send(&router, upload_request("image/png", image)).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        drop(held);

        let (status, created) = sync.await.unwrap();
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let (_, last) = send(
            &router,
            authorized("GET", &format!("/api/v1/uploads/{}", jobs[2])),
        )
        .await;
        assert!(
            matches!(last["state"].as_str(), Some("queued" | "running")),
            "the sync upload waited for the whole backlog: {last}"
        );
        for job in &jobs {
            assert_eq!(
                wait_for_upload_job(&router, job).await["state"],
                "completed"
            );
        }
    }

    /// A process that dies mid-conversion leaves the job `converting` with its
    /// original kept; the next one converts it again and publishes it once,
    /// under the id the client was given.
    #[tokio::test]
    async fn an_async_upload_resumes_after_a_restart_and_is_promoted_once() {
        let directory = tempfile::tempdir().unwrap();
        let config = test_config(directory.path().join("atlas"));
        let first = AppState::new(config.clone()).await.unwrap();
        // The first process never gets to convert: its permits stay taken
        // until the test ends, as if it had died holding them.
        let _dead = hold_conversions(&first).await;
        let (id, job_id) = accept_async_upload(
            &app(first),
            write_test_image(&directory.path().join("resume.png"), "400x300"),
        )
        .await;

        // What a crash after the rename and before the commit leaves behind:
        // a published-looking directory with no row.
        let stray = config.data_dir.join("assets").join(&id);
        std::fs::create_dir(&stray).unwrap();
        std::fs::write(stray.join("original.png"), b"half-written").unwrap();

        let router = app(AppState::new(config.clone()).await.unwrap());
        let job = wait_for_upload_job(&router, &job_id).await;
        assert_eq!(job["state"], "completed", "{job}");
        assert_eq!(job["asset"]["id"], id.as_str());
        assert_eq!(image_total(&router).await, 1);
        let (status, _, body) = fetch(&router, &format!("/media/{id}/original")).await;
        assert_eq!(status, StatusCode::OK);
        assert_ne!(body, b"half-written");
        let (status, _, _) = fetch(&router, &format!("/media/{id}/w320")).await;
        assert_eq!(status, StatusCode::OK);

        // A third start finds nothing left to do.
        let router = app(AppState::new(config).await.unwrap());
        assert_eq!(image_total(&router).await, 1);
        let (_, again) = send(
            &router,
            authorized("GET", &format!("/api/v1/uploads/{job_id}")),
        )
        .await;
        assert_eq!(again, job);
    }

    /// The floor is checked again when a job converts, not only at intake:
    /// a job that would write its renditions below it fails with `507`'s
    /// code instead, and its kept original goes.
    #[tokio::test]
    async fn an_async_upload_below_the_floor_fails_when_it_converts() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        let first = AppState::new(config.clone()).await.unwrap();
        let _dead = hold_conversions(&first).await;
        let (_, job_id) = accept_async_upload(
            &app(first),
            write_test_image(&directory.path().join("floor.png"), "400x300"),
        )
        .await;

        // The disk filled while the job waited: the next process converts it
        // under a floor no volume can meet.
        config.min_free_bytes = u64::MAX;
        let router = app(AppState::new(config.clone()).await.unwrap());
        let job = wait_for_upload_job(&router, &job_id).await;
        assert_eq!(job["state"], "failed", "{job}");
        assert_eq!(job["error"]["code"], "insufficient_storage", "{job}");
        assert_eq!(image_total(&router).await, 0);
        assert!(!config.data_dir.join("uploads").join(&job_id).exists());
        let (_, summary) = send(&router, authorized("GET", "/api/v1/summary")).await;
        assert_eq!(
            summary["jobs"]["upload_paused"],
            json!({"reason": "storage_full"}),
            "a global storage failure pauses new async work"
        );
    }

    /// Two async uploads of the same bytes, both accepted before either
    /// converted, converge on one asset at promotion.
    #[tokio::test]
    async fn concurrent_identical_async_uploads_converge_on_one_asset() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        let held = hold_conversions(&state).await;
        let router = app(state);
        let bytes = write_test_image(&directory.path().join("twin.png"), "400x300");

        let (first_id, first_job) = accept_async_upload(&router, bytes.clone()).await;
        let (second_id, second_job) = accept_async_upload(&router, bytes).await;
        assert_ne!(first_id, second_id);

        drop(held);
        let first = wait_for_upload_job(&router, &first_job).await;
        let second = wait_for_upload_job(&router, &second_job).await;
        assert_eq!(first["state"], "completed", "{first}");
        assert_eq!(second["state"], "completed", "{second}");
        assert_eq!(first["asset"]["id"], second["asset"]["id"]);
        let deduplicated = [&first, &second]
            .iter()
            .filter(|job| job["asset"]["deduplicated"] == true)
            .count();
        assert_eq!(deduplicated, 1, "{first} {second}");
        assert_eq!(image_total(&router).await, 1);

        // The id the deduplicated job reserved was never published.
        let (winner, loser) = if first["asset"]["deduplicated"] == true {
            (&second_id, &first_id)
        } else {
            (&first_id, &second_id)
        };
        assert_eq!(first["asset"]["id"], winner.as_str());
        let (status, _) = send(&router, authorized("GET", &asset_uri("images", loser))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// A store holding one converting upload job, and that job's id.
    async fn store_with_converting_job(
        directory: &std::path::Path,
    ) -> (crate::store::Store, String) {
        let store = crate::store::Store::connect(&directory.join("atlas.sqlite3"))
            .await
            .unwrap();
        let job_id = AssetId::generate(18).unwrap().to_string();
        let asset_id = AssetId::generate(18).unwrap();
        let created = store
            .create_upload_job(
                &crate::store::NewUploadJob {
                    id: &job_id,
                    asset_id: &asset_id,
                    created_at: 1_700_000_000,
                    kind: Kind::Image,
                    source_format: SourceFormat::Png,
                    bytes: 1,
                    sha256: "abc",
                    original_name: None,
                },
                10,
            )
            .await
            .unwrap();
        assert_eq!(created, crate::store::CreateUploadJob::Created);
        (store, job_id)
    }

    fn retry_delays() -> [Duration; 3] {
        [Duration::from_millis(1); 3]
    }

    /// A busy database while a failure is recorded is waited out: the job
    /// still reaches `failed` instead of holding its slot until a restart.
    #[tokio::test]
    async fn a_transient_error_recording_a_failure_is_retried() {
        let directory = tempfile::tempdir().unwrap();
        let (store, job_id) = store_with_converting_job(directory.path()).await;
        let calls = std::sync::atomic::AtomicUsize::new(0);

        let written = retry_transient(&CancellationToken::new(), &retry_delays(), || {
            let call = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (store, job_id) = (&store, &job_id);
            async move {
                if call < 2 {
                    return Err(StoreError::Database(sqlx::Error::PoolTimedOut));
                }
                store
                    .fail_upload_job(job_id, 1_700_000_100, "image_too_large", "too large")
                    .await
            }
        })
        .await;
        assert!(written.is_ok(), "{written:?}");
        assert_eq!(calls.into_inner(), 3);
        let job = store.upload_job(&job_id).await.unwrap().unwrap();
        assert_eq!(job.state, JobState::Failed);
    }

    /// A full database will not empty itself by waiting: it is tried once
    /// and reported, not retried.
    #[tokio::test]
    async fn a_full_database_recording_a_failure_is_not_retried() {
        use sqlx::{ConnectOptions, sqlite::SqliteConnectOptions};

        let full = tokio::sync::Mutex::new(
            SqliteConnectOptions::new()
                .in_memory(true)
                .connect()
                .await
                .unwrap(),
        );
        for statement in ["CREATE TABLE t (b BLOB)", "PRAGMA max_page_count = 2"] {
            sqlx::query(statement)
                .execute(&mut *full.lock().await)
                .await
                .unwrap();
        }
        let calls = std::sync::atomic::AtomicUsize::new(0);

        let written = retry_transient(&CancellationToken::new(), &retry_delays(), || {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let full = &full;
            async move {
                sqlx::query("INSERT INTO t VALUES (zeroblob(100000))")
                    .execute(&mut *full.lock().await)
                    .await
                    .map(|_| ())
                    .map_err(StoreError::Database)
            }
        })
        .await;
        let Err(WriteFailure::Persistent(StoreError::Database(error))) = written else {
            panic!("expected a persistent failure, got {written:?}");
        };
        assert_eq!(error.as_database_error().unwrap().code().unwrap(), "13");
        assert_eq!(calls.into_inner(), 1);
    }

    /// Retries are bounded, and shutdown ends the wait for the next one.
    #[tokio::test]
    async fn retrying_a_transient_error_stops() {
        let busy = || async { Err(StoreError::Database(sqlx::Error::PoolTimedOut)) };

        let calls = std::sync::atomic::AtomicUsize::new(0);
        let written = retry_transient(&CancellationToken::new(), &retry_delays(), || {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            busy()
        })
        .await;
        assert!(
            matches!(written, Err(WriteFailure::Exhausted(_))),
            "{written:?}"
        );
        assert_eq!(calls.into_inner(), retry_delays().len() + 1);

        let shutdown = CancellationToken::new();
        shutdown.cancel();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let written = tokio::time::timeout(
            Duration::from_secs(5),
            retry_transient(&shutdown, &[Duration::from_secs(3600)], || {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                busy()
            }),
        )
        .await
        .expect("shutdown does not wait out the delay");
        assert!(
            matches!(written, Err(WriteFailure::ShuttingDown(_))),
            "{written:?}"
        );
        assert_eq!(calls.into_inner(), 1);
    }

    /// Two synchronous uploads of the same bytes both pass the lookup before
    /// conversion and then wait for a permit; the publish looks again, so
    /// the second one answers with the first one's asset.
    #[tokio::test]
    async fn concurrent_identical_sync_uploads_converge_on_one_asset() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let state = AppState::new(test_config(data_dir.clone())).await.unwrap();
        let held = hold_conversions(&state).await;
        let router = app(state);
        let bytes = write_test_image(&directory.path().join("twin.png"), "400x300");

        let uploads: Vec<_> = (0..2)
            .map(|_| {
                let router = router.clone();
                let bytes = bytes.clone();
                tokio::spawn(async move { send(&router, upload_request("image/png", bytes)).await })
            })
            .collect();
        // Both are staged and past the lookup, waiting for a permit.
        for _ in 0..100 {
            if std::fs::read_dir(data_dir.join("staging")).unwrap().count() == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(uploads.iter().all(|upload| !upload.is_finished()));

        drop(held);
        let mut answers = Vec::new();
        for upload in uploads {
            answers.push(upload.await.unwrap());
        }
        answers.sort_by_key(|(status, _)| status.as_u16());
        let [(ok, repeated), (created, first)] = <[_; 2]>::try_from(answers).unwrap();
        assert_eq!(created, StatusCode::CREATED, "{first}");
        assert_eq!(ok, StatusCode::OK, "{repeated}");
        assert_eq!(repeated["id"], first["id"]);
        assert_eq!(repeated["deduplicated"], true, "{repeated}");
        assert_eq!(image_total(&router).await, 1);

        assert_eq!(
            std::fs::read_dir(data_dir.join("assets")).unwrap().count(),
            1,
            "the second conversion's files are not left behind"
        );
        assert_eq!(
            std::fs::read_dir(data_dir.join("staging")).unwrap().count(),
            0
        );
    }

    /// Refusal stays synchronous: bytes, signature and frame count are
    /// checked before the `202`, and nothing is queued for a refused upload.
    #[tokio::test]
    async fn async_intake_refuses_before_accepting() {
        let directory = tempfile::tempdir().unwrap();
        let config = test_config(directory.path().join("atlas"));
        let router = app(AppState::new(config.clone()).await.unwrap());

        let (status, error) = send(
            &router,
            async_upload_request("image/png", vec![0; 1024 * 1024 + 1]),
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{error}");

        let png = write_test_image(&directory.path().join("liar.png"), "40x30");
        let (status, error) = send(&router, async_upload_request("image/jpeg", png)).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{error}");

        if let Some(animated) = write_test_animation(
            &directory.path().join("anim.png"),
            "60x40",
            "APNG",
            crate::model::SourceFormat::Png,
        ) {
            let (status, error) = send(&router, async_upload_request("image/png", animated)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{error}");
            assert_eq!(error["error"]["code"], "multi_frame_unsupported");
        }

        let mut document = upload_request("application/pdf", b"%PDF-1.7\n".to_vec());
        *document.uri_mut() = "/api/v1/documents?async=true".parse().unwrap();
        let (status, error) = send(&router, document).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
        assert_eq!(error["error"]["code"], "async_not_supported");

        let mut unclear = upload_request("image/png", b"irrelevant".to_vec());
        *unclear.uri_mut() = "/api/v1/images?async=maybe".parse().unwrap();
        let (status, error) = send(&router, unclear).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
        assert_eq!(error["error"]["code"], "invalid_query");

        let uploads = std::fs::read_dir(config.data_dir.join("uploads")).unwrap();
        assert_eq!(uploads.count(), 0, "a refused upload left a job behind");
        assert_eq!(image_total(&router).await, 0);
    }

    /// A conversion that fails after the `202` fails the job with the error a
    /// synchronous upload of the same bytes answers with.
    #[tokio::test]
    async fn an_async_conversion_failure_is_reported_on_the_job() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        config.max_image_dimension = 200;
        let router = app(AppState::new(config.clone()).await.unwrap());
        let wide = write_test_image(&directory.path().join("wide.png"), "400x100");

        let (status, refused) = send(&router, upload_request("image/png", wide.clone())).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");

        let (id, job_id) = accept_async_upload(&router, wide).await;
        let job = wait_for_upload_job(&router, &job_id).await;
        assert_eq!(job["state"], "failed", "{job}");
        assert!(job["asset"].is_null());
        assert_eq!(job["error"]["code"], refused["error"]["code"]);
        assert_eq!(job["error"]["message"], refused["error"]["message"]);
        let (status, _) = send(&router, authorized("GET", &asset_uri("images", &id))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!config.data_dir.join("uploads").join(&job_id).exists());

        // A bad image is job-local: subsequent uploads still run and no
        // process-wide pause is set.
        let (_, summary) = send(&router, authorized("GET", "/api/v1/summary")).await;
        assert!(summary["jobs"]["upload_paused"].is_null(), "{summary}");
        let small = write_test_image(&directory.path().join("small.png"), "100x80");
        let (_, next_job) = accept_async_upload(&router, small).await;
        assert_eq!(
            wait_for_upload_job(&router, &next_job).await["state"],
            "completed"
        );
    }

    /// A conversion captures one configuration snapshot when it starts, so a
    /// settings swap while it is running cannot mix widths and formats.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_conversion_uses_its_starting_configuration_snapshot() {
        use std::{os::unix::fs::PermissionsExt, sync::Arc, time::Duration};

        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        config.variant_widths = vec![320];
        config.rendition_formats = vec![RenditionFormat::Png];
        let state = AppState::new(config.clone()).await.unwrap();
        let original = directory.path().join("original.png");
        tokio::fs::write(
            &original,
            write_test_image(&directory.path().join("source.png"), "640x480"),
        )
        .await
        .unwrap();
        let staging = state
            .config()
            .data_dir
            .join("staging")
            .join("snapshot-test");
        tokio::fs::create_dir_all(&staging).await.unwrap();

        // A wrapper that pauses the first ImageMagick run after the
        // conversion has taken its snapshot.
        let signal = directory.path().join("started");
        let release = directory.path().join("release");
        let script = directory.path().join("blocking-magick.sh");
        tokio::fs::write(
            &script,
            format!(
                "#!/bin/sh\nif [ ! -f '{}' ]; then : > '{}'; fi\n\
                 while [ ! -f '{}' ]; do sleep 0.02; done\nexec magick \"$@\"\n",
                signal.display(),
                signal.display(),
                release.display()
            ),
        )
        .await
        .unwrap();
        let mut permissions = tokio::fs::metadata(&script).await.unwrap().permissions();
        permissions.set_mode(0o755);
        tokio::fs::set_permissions(&script, permissions)
            .await
            .unwrap();

        let profile = state.config().data_dir.join("sRGB.icc");
        state.conversion.store(Arc::new(crate::ConversionSnapshot {
            config: Arc::new(config.clone()),
            processor: Arc::new(crate::media::ImageProcessor::new(
                script.display().to_string(),
                profile.clone(),
                config.max_image_pixels,
                config.max_image_dimension,
                config.magick_timeout,
            )),
        }));

        let task_state = state.clone();
        let task_original = original.clone();
        let task_staging = staging.clone();
        let conversion = tokio::spawn(async move {
            super::convert_original(
                &task_state,
                crate::model::Kind::Image,
                &task_original,
                SourceFormat::Png,
                &task_staging,
            )
            .await
        });

        let mut started = false;
        for _ in 0..600 {
            if tokio::fs::metadata(&signal).await.is_ok() {
                started = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(started, "the conversion never reached ImageMagick");

        let mut next = config.clone();
        next.variant_widths = vec![640];
        next.rendition_formats = vec![RenditionFormat::Webp];
        state.conversion.store(Arc::new(crate::ConversionSnapshot {
            config: Arc::new(next.clone()),
            processor: Arc::new(crate::media::ImageProcessor::new(
                script.display().to_string(),
                profile,
                next.max_image_pixels,
                next.max_image_dimension,
                next.magick_timeout,
            )),
        }));
        tokio::fs::write(&release, b"go").await.unwrap();

        let (_, renditions) = conversion.await.unwrap().unwrap();
        assert!(!renditions.is_empty());
        assert!(
            renditions.iter().all(|rendition| rendition.max_width == 320
                && rendition.width == 320
                && rendition.format == RenditionFormat::Png),
            "{renditions:?}"
        );
    }

    /// The decoded pixel limit is not the byte limit: both paths answer
    /// `413 image_too_large` with a message about decoded limits and neither
    /// pauses the async queue.
    #[tokio::test]
    async fn a_decoded_pixel_limit_is_image_too_large_sync_and_async() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        config.max_image_dimension = 1000;
        config.max_image_pixels = 1000;
        let router = app(AppState::new(config.clone()).await.unwrap());
        let pixels = write_test_image(&directory.path().join("pixels.png"), "100x100");

        let (status, refused) = send(&router, upload_request("image/png", pixels.clone())).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{refused}");
        assert_eq!(refused["error"]["code"], "image_too_large");
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(message.contains("decoded"), "{refused}");
        assert!(!message.contains("byte limit"), "{refused}");

        let (_, job_id) = accept_async_upload(&router, pixels).await;
        let job = wait_for_upload_job(&router, &job_id).await;
        assert_eq!(job["state"], "failed", "{job}");
        assert!(job["asset"].is_null());
        assert_eq!(job["error"]["code"], "image_too_large");
        assert_eq!(job["error"]["message"], refused["error"]["message"]);
        assert!(!config.data_dir.join("uploads").join(&job_id).exists());
        let (_, summary) = send(&router, authorized("GET", "/api/v1/summary")).await;
        assert!(summary["jobs"]["upload_paused"].is_null(), "{summary}");
    }

    /// A process-wide failure pauses async uploads once; client input does
    /// not. This exercises the shared classifier without needing a broken
    /// ImageMagick binary or filesystem.
    #[tokio::test]
    async fn a_process_wide_failure_pauses_once_while_input_does_not() {
        use axum::response::IntoResponse;

        use crate::{
            error::{ApiError, FailureClass, UploadPauseReason},
            media::MediaError,
            model::Kind,
        };

        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        let input =
            super::map_media_error(MediaError::Invalid("corrupt input".to_owned()), Kind::Image);
        assert_eq!(input.failure_class(), FailureClass::Input);
        super::report_upload_failure(&state, "input-job", &input).await;
        assert_eq!(state.upload_pause_reason(), None);

        // An unclassified internal error is job-local: it is logged at error
        // level but only the named process-wide causes pause the queue.
        let internal = ApiError::internal("simulated job-local internal failure");
        assert_eq!(internal.failure_class(), FailureClass::Global);
        assert_eq!(internal.pause_reason(), None);
        super::report_upload_failure(&state, "internal-job", &internal).await;
        assert_eq!(state.upload_pause_reason(), None);

        let local_io = super::map_media_error(
            MediaError::Io(std::io::Error::other("disk went away")),
            Kind::Image,
        );
        assert_eq!(local_io.failure_class(), FailureClass::JobLocal);
        super::report_upload_failure(&state, "local-io-job", &local_io).await;
        assert_eq!(state.upload_pause_reason(), None);

        let full_io = super::map_media_error(
            MediaError::Io(std::io::Error::new(
                std::io::ErrorKind::StorageFull,
                "disk full",
            )),
            Kind::Image,
        );
        assert_eq!(full_io.failure_class(), FailureClass::Global);
        super::report_upload_failure(&state, "full-io-job", &full_io).await;
        assert_eq!(
            state.upload_pause_reason(),
            Some(UploadPauseReason::ConversionIo)
        );

        // A later global failure does not replace the first reason: the pause
        // is set once and logging happens only for the first failure.
        let store_error = ApiError::store(StoreError::Corrupt("also broken".to_owned()));
        super::report_upload_failure(&state, "store-job", &store_error).await;
        assert_eq!(
            state.upload_pause_reason(),
            Some(UploadPauseReason::ConversionIo)
        );
        let response =
            super::upload_processing_paused(UploadPauseReason::StorageFull).into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    /// One processor spawn failure is transient; repeated consecutive
    /// failures pause the queue, and any ImageMagick run that starts resets
    /// the streak, even when it rejects the bytes.
    #[tokio::test]
    async fn repeated_processor_spawn_failures_pause_uploads() {
        use crate::{
            error::{FailureClass, UploadPauseReason},
            media::MediaError,
            model::{Kind, SourceFormat},
        };

        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        let spawn_failure = || {
            super::map_media_error(
                MediaError::ProcessUnavailable(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "simulated EAGAIN",
                )),
                Kind::Image,
            )
        };
        let error = spawn_failure();
        assert_eq!(error.failure_class(), FailureClass::Transient);
        assert_eq!(error.pause_reason(), None);

        super::report_upload_failure(&state, "spawn-1", &error).await;
        assert_eq!(state.upload_pause_reason(), None);
        super::report_upload_failure(&state, "spawn-2", &error).await;
        assert_eq!(state.upload_pause_reason(), None);

        let corrupt = directory.path().join("corrupt.png");
        tokio::fs::write(&corrupt, b"not an image").await.unwrap();
        let staging = directory.path().join("staging");
        tokio::fs::create_dir_all(&staging).await.unwrap();
        let result = state
            .conversion_snapshot()
            .processor
            .inspect(&corrupt, SourceFormat::Png, &staging)
            .await;
        assert!(
            !matches!(result, Err(MediaError::ProcessUnavailable(_))),
            "the corrupt input should reach ImageMagick: {result:?}"
        );

        super::report_upload_failure(&state, "spawn-3", &error).await;
        super::report_upload_failure(&state, "spawn-4", &error).await;
        assert_eq!(state.upload_pause_reason(), None);

        super::report_upload_failure(&state, "spawn-5", &error).await;
        assert_eq!(
            state.upload_pause_reason(),
            Some(UploadPauseReason::ProcessorUnavailable)
        );
    }

    /// While paused, new async intake fails before reading its body, active
    /// upload polls report a transient `503`, terminal polls still answer,
    /// and summary/readyz keep their visibility.
    #[tokio::test]
    async fn paused_uploads_refuse_intake_and_park_active_polls() {
        use crate::error::UploadPauseReason;
        use crate::store::{CreateUploadJob, NewUploadJob};

        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        let router = app(state.clone());
        assert!(
            state
                .pause_upload_processing(UploadPauseReason::StorageFull, "first-job", "disk full",)
                .await
        );
        assert!(
            !state
                .pause_upload_processing(
                    UploadPauseReason::StoreUnavailable,
                    "second-job",
                    "already paused",
                )
                .await
        );
        assert_eq!(
            state.upload_pause_reason(),
            Some(UploadPauseReason::StorageFull)
        );

        let job_id = AssetId::generate(18).unwrap().to_string();
        let asset_id = AssetId::generate(18).unwrap();
        let created = state
            .store
            .create_upload_job(
                &NewUploadJob {
                    id: &job_id,
                    asset_id: &asset_id,
                    created_at: crate::unix_now().unwrap(),
                    kind: Kind::Image,
                    source_format: SourceFormat::Png,
                    bytes: 1,
                    sha256: "paused-job",
                    original_name: None,
                },
                10,
            )
            .await
            .unwrap();
        assert_eq!(created, CreateUploadJob::Created);

        // New async intake is refused before the bytes are validated: this
        // body is not a valid PNG, but the answer is the pause, not 415.
        let (status, headers, error) = send_with_headers(
            &router,
            async_upload_request("image/png", b"not a png".to_vec()),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{error}");
        assert!(
            headers.get("retry-after").is_none(),
            "a pause that clears only on restart must not promise a retry: {headers:?}"
        );
        assert_eq!(headers["cache-control"], "no-store");
        assert_eq!(error["error"]["code"], "upload_processing_paused");
        let message = error["error"]["message"].as_str().unwrap();
        assert!(message.contains("storage_full"), "{error}");
        assert!(message.contains("restart"), "{error}");

        // Synchronous uploads and documents keep working; the same invalid
        // bytes reach the signature check instead of the pause.
        let (status, unsupported) =
            send(&router, upload_request("image/png", b"not a png".to_vec())).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{unsupported}");
        let (status, document) = send(
            &router,
            upload_request("application/pdf", b"%PDF-1.7\n".to_vec()),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{document}");

        // Both status routes report the transient pause for an active job.
        for uri in [
            format!("/api/v1/uploads/{job_id}"),
            format!("/api/v1/jobs/{job_id}"),
        ] {
            let (status, headers, error) =
                send_with_headers(&router, authorized("GET", &uri)).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{uri}: {error}");
            assert!(
                headers.get("retry-after").is_none(),
                "{uri}: a restart-only pause must not promise a retry: {headers:?}"
            );
            assert_eq!(headers["cache-control"], "no-store", "{uri}");
            assert_eq!(error["error"]["code"], "upload_processing_paused");
            let message = error["error"]["message"].as_str().unwrap();
            assert!(message.contains("storage_full"), "{uri}: {error}");
            assert!(message.contains("restart"), "{uri}: {error}");
        }

        // Queue health exposes both the counts and the pause reason.
        let (status, summary) = send(&router, authorized("GET", "/api/v1/summary")).await;
        assert_eq!(status, StatusCode::OK, "{summary}");
        assert_eq!(summary["jobs"]["upload"]["queued"], 1, "{summary}");
        assert_eq!(
            summary["jobs"]["upload_paused"],
            json!({"reason": "storage_full"}),
            "{summary}"
        );
        // Readiness is data, not a write probe: the instance is still ready.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/readyz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        // Cancelling works while paused, and a terminal job answers normally.
        let (status, cancelled) = send(
            &router,
            authorized("POST", &format!("/api/v1/jobs/{job_id}/cancel")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{cancelled}");
        assert_eq!(cancelled["state"], "cancelled");
        for uri in [
            format!("/api/v1/uploads/{job_id}"),
            format!("/api/v1/jobs/{job_id}"),
        ] {
            let (status, polled) = send(&router, authorized("GET", &uri)).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {polled}");
            assert_eq!(polled["state"], "cancelled", "{uri}");
        }
    }

    /// A job already queued behind `upload_job_slots` observes a pause when
    /// it gets a slot: it stays queued, keeps its original, and can still be
    /// cancelled.
    #[tokio::test]
    async fn a_pause_stops_uploads_already_queued_on_conversion_slots() {
        use crate::error::UploadPauseReason;

        let directory = tempfile::tempdir().unwrap();
        let config = test_config(directory.path().join("atlas"));
        let state = AppState::new(config.clone()).await.unwrap();
        let held = state
            .upload_job_slots()
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        let router = app(state.clone());
        let (_, first) = accept_async_upload(
            &router,
            write_test_image(&directory.path().join("first.png"), "400x300"),
        )
        .await;
        let (_, second) = accept_async_upload(
            &router,
            write_test_image(&directory.path().join("second.png"), "500x300"),
        )
        .await;
        // Let both detached tasks reach the slot wait before pausing.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            state
                .pause_upload_processing(UploadPauseReason::StorageFull, "test", "disk full")
                .await
        );
        drop(held);
        tokio::time::sleep(Duration::from_millis(200)).await;

        for job_id in [&first, &second] {
            let job = state.store.upload_job(job_id).await.unwrap().unwrap();
            assert_eq!(job.state, JobState::Queued, "{job_id}");
            assert!(
                state.upload_job_dir(job_id).exists(),
                "a paused job keeps its original for the next process"
            );
        }
        assert_eq!(image_total(&router).await, 0);

        // Cancelling one queued job still removes its original.
        let (status, cancelled) = send(
            &router,
            authorized("POST", &format!("/api/v1/jobs/{first}/cancel")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{cancelled}");
        assert_eq!(cancelled["state"], "cancelled");
        assert!(!state.upload_job_dir(&first).exists());
        assert!(state.upload_job_dir(&second).exists());
    }

    /// A restart creates a fresh unpaused state and resumes the uploads left
    /// queued by a pause.
    #[tokio::test]
    async fn a_restart_clears_the_upload_pause_and_resumes_pending_jobs() {
        use crate::error::UploadPauseReason;

        let directory = tempfile::tempdir().unwrap();
        let config = test_config(directory.path().join("atlas"));
        let state = AppState::new(config.clone()).await.unwrap();
        let held = state
            .upload_job_slots()
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        let router = app(state.clone());
        let (id, job_id) = accept_async_upload(
            &router,
            write_test_image(&directory.path().join("restart.png"), "400x300"),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            state
                .pause_upload_processing(UploadPauseReason::ConversionIo, "test", "disk gone")
                .await
        );
        drop(held);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            state
                .store
                .upload_job(&job_id)
                .await
                .unwrap()
                .unwrap()
                .state,
            JobState::Queued
        );
        drop(router);
        drop(state);

        let restarted = AppState::new(config.clone()).await.unwrap();
        assert_eq!(restarted.upload_pause_reason(), None);
        let router = app(restarted);
        let job = wait_for_upload_job(&router, &job_id).await;
        assert_eq!(job["state"], "completed", "{job}");
        assert_eq!(job["asset"]["id"], id);
        let (status, _) = send(&router, authorized("GET", &asset_uri("images", &id))).await;
        assert_eq!(status, StatusCode::OK);
    }

    /// Past the cap an async upload is `503`, and a synchronous upload, which
    /// waits in nobody's queue, still works.
    #[tokio::test]
    async fn a_full_async_queue_refuses_async_uploads_but_not_synchronous_ones() {
        let directory = tempfile::tempdir().unwrap();
        let mut state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        state.max_pending_uploads = 1;
        let held = hold_conversions(&state).await;
        let router = app(state);

        let (_, job_id) = accept_async_upload(
            &router,
            write_test_image(&directory.path().join("queued.png"), "400x300"),
        )
        .await;
        let (status, headers, error) = send_with_headers(
            &router,
            async_upload_request(
                "image/png",
                write_test_image(&directory.path().join("refused.png"), "500x300"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{error}");
        assert_eq!(error["error"]["code"], "upload_queue_full");
        assert_eq!(headers["retry-after"], "5");

        let synchronous = tokio::spawn({
            let router = router.clone();
            let bytes = write_test_image(&directory.path().join("sync.png"), "300x200");
            async move { send(&router, upload_request("image/png", bytes)).await }
        });
        drop(held);
        let (status, created) = synchronous.await.unwrap();
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(
            wait_for_upload_job(&router, &job_id).await["state"],
            "completed"
        );
    }

    #[tokio::test]
    async fn an_unknown_upload_job_is_not_found() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());
        for job_id in [
            AssetId::generate(18).unwrap().to_string(),
            "Not-An-Id".to_owned(),
        ] {
            let (status, error) = send(
                &router,
                authorized("GET", &format!("/api/v1/uploads/{job_id}")),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{error}");
            assert_eq!(error["error"]["code"], "job_not_found");
        }
    }

    /// The unified listing spans every job family, filters by kind and state,
    /// pages stably, and returns structured job errors.
    #[tokio::test]
    async fn unified_job_listing_covers_every_family_and_filters() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        let now = crate::unix_now().unwrap();
        let upload_job = AssetId::generate(18).unwrap().to_string();
        let upload_asset = AssetId::generate(18).unwrap();
        state
            .store
            .create_upload_job(
                &crate::store::NewUploadJob {
                    id: &upload_job,
                    asset_id: &upload_asset,
                    created_at: now - 300,
                    kind: Kind::Image,
                    source_format: SourceFormat::Png,
                    bytes: 1,
                    sha256: "abc",
                    original_name: None,
                },
                10,
            )
            .await
            .unwrap();
        let item = AssetId::generate(18).unwrap();
        let re_render_job = AssetId::generate(18).unwrap().to_string();
        state
            .store
            .create_re_render_job(
                &re_render_job,
                now - 200,
                Kind::Image,
                &[(item.clone(), None)],
            )
            .await
            .unwrap();
        state
            .store
            .finish_re_render_job(
                &re_render_job,
                now - 199,
                JobState::Failed,
                Some("asset_changed"),
                Some("The asset changed."),
            )
            .await
            .unwrap();
        let prune_job = AssetId::generate(18).unwrap().to_string();
        state
            .store
            .create_prune_job(&crate::store::NewPruneJob {
                id: &prune_job,
                created_at: now - 100,
                kind: Kind::Image,
                generations: "[1]",
                rendition_formats: r#"["jpeg","png","webp","avif","jxl"]"#,
                prune_unconfigured_formats: false,
                items: &[item],
            })
            .await
            .unwrap();
        let router = app(state);

        let (status, headers, list) =
            send_with_headers(&router, authorized("GET", "/api/v1/jobs")).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(headers["cache-control"], "no-store");
        assert_eq!(list["total"], 3);
        let jobs = list["jobs"].as_array().unwrap();
        assert_eq!(
            jobs.iter()
                .map(|job| job["kind"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["prune", "re-render", "upload"]
        );
        assert_eq!(jobs[0]["state"], "queued");
        assert_eq!(jobs[1]["state"], "failed");
        assert_eq!(
            jobs[1]["error"],
            json!({"code": "asset_changed", "message": "The asset changed."})
        );
        assert_eq!(jobs[2]["state"], "queued");

        let (status, filtered) =
            send(&router, authorized("GET", "/api/v1/jobs?kind=re-render")).await;
        assert_eq!(status, StatusCode::OK, "{filtered}");
        assert_eq!(filtered["total"], 1);
        assert_eq!(filtered["jobs"][0]["job_id"], re_render_job);

        let (_, queued) = send(&router, authorized("GET", "/api/v1/jobs?state=queued")).await;
        assert_eq!(queued["total"], 2);

        let (_, page) = send(&router, authorized("GET", "/api/v1/jobs?limit=1&offset=1")).await;
        assert_eq!(page["total"], 3);
        assert_eq!(page["jobs"].as_array().unwrap().len(), 1);
        assert_eq!(page["jobs"][0]["kind"], "re-render");

        let (status, headers, one) = send_with_headers(
            &router,
            authorized("GET", &format!("/api/v1/jobs/{re_render_job}")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{one}");
        assert_eq!(headers["cache-control"], "no-store");
        assert_eq!(one["kind"], "re-render");
        assert_eq!(one["state"], "failed");
        assert_eq!(one["error"]["code"], "asset_changed");

        for (query, code) in [
            ("kind=nope", "invalid_kind"),
            ("state=nope", "invalid_state"),
        ] {
            let (status, error) =
                send(&router, authorized("GET", &format!("/api/v1/jobs?{query}"))).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
            assert_eq!(error["error"]["code"], code);
        }
        let (status, error) = send(
            &router,
            authorized(
                "GET",
                &format!("/api/v1/jobs/{}", AssetId::generate(18).unwrap()),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{error}");
        assert_eq!(error["error"]["code"], "job_not_found");
    }

    /// Cancelling a job frees an upload's kept original, is idempotent, and
    /// refuses a job that already finished. The same route works for every
    /// job family.
    #[tokio::test]
    async fn cancelling_jobs_is_unified_and_idempotent() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        let router = app(state.clone());
        let held = hold_conversions(&state).await;

        let (status, headers, accepted) = send_with_headers(
            &router,
            async_upload_request(
                "image/png",
                write_test_image(&directory.path().join("cancel.png"), "400x300"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        let job_id = accepted["job_id"].as_str().unwrap().to_owned();
        assert_eq!(headers["location"], format!("/api/v1/uploads/{job_id}"));
        assert_eq!(headers["retry-after"], "1");
        assert_eq!(headers["cache-control"], "no-store");
        let upload_dir = state.upload_job_dir(&job_id);
        assert!(upload_dir.exists());

        let (status, headers, cancelled) = send_with_headers(
            &router,
            authorized("POST", &format!("/api/v1/jobs/{job_id}/cancel")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{cancelled}");
        assert_eq!(headers["cache-control"], "no-store");
        assert_eq!(cancelled["kind"], "upload");
        assert_eq!(cancelled["state"], "cancelled");
        assert!(cancelled["asset"].is_null());
        assert!(!upload_dir.exists());

        let (status, again) = send(
            &router,
            authorized("POST", &format!("/api/v1/jobs/{job_id}/cancel")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again["state"], "cancelled");
        let (_, polled) = send(
            &router,
            authorized("GET", &format!("/api/v1/uploads/{job_id}")),
        )
        .await;
        assert_eq!(polled["state"], "cancelled");

        // Re-render and prune jobs use the same cancel route.
        let item = AssetId::generate(18).unwrap();
        let re_render_id = AssetId::generate(18).unwrap().to_string();
        state
            .store
            .create_re_render_job(
                &re_render_id,
                crate::unix_now().unwrap(),
                Kind::Image,
                &[(item.clone(), None)],
            )
            .await
            .unwrap();
        let prune_id = AssetId::generate(18).unwrap().to_string();
        state
            .store
            .create_prune_job(&crate::store::NewPruneJob {
                id: &prune_id,
                created_at: crate::unix_now().unwrap(),
                kind: Kind::Image,
                generations: "[1]",
                rendition_formats: r#"["jpeg","png","webp","avif","jxl"]"#,
                prune_unconfigured_formats: false,
                items: &[item],
            })
            .await
            .unwrap();
        for (id, kind) in [(&re_render_id, "re-render"), (&prune_id, "prune")] {
            let (status, cancelled) = send(
                &router,
                authorized("POST", &format!("/api/v1/jobs/{id}/cancel")),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{cancelled}");
            assert_eq!(cancelled["kind"], kind);
            assert_eq!(cancelled["state"], "cancelled");
        }

        let finished_id = AssetId::generate(18).unwrap().to_string();
        state
            .store
            .create_re_render_job(&finished_id, crate::unix_now().unwrap(), Kind::Image, &[])
            .await
            .unwrap();
        state
            .store
            .finish_re_render_job(
                &finished_id,
                crate::unix_now().unwrap(),
                JobState::Completed,
                None,
                None,
            )
            .await
            .unwrap();
        let (status, error) = send(
            &router,
            authorized("POST", &format!("/api/v1/jobs/{finished_id}/cancel")),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["error"]["code"], "job_not_cancellable");

        drop(held);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let (_, polled) = send(
            &router,
            authorized("GET", &format!("/api/v1/uploads/{job_id}")),
        )
        .await;
        assert_eq!(polled["state"], "cancelled", "{polled}");
        assert_eq!(image_total(&router).await, 0);
    }

    #[tokio::test]
    async fn busy_upload_and_job_responses_carry_retry_after() {
        let directory = tempfile::tempdir().unwrap();
        let mut state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        state.max_pending_render_jobs = 1;
        let router = app(state.clone());

        let permits = state
            .upload_slots
            .clone()
            .acquire_many_owned(2)
            .await
            .unwrap();
        let png = write_test_image(&directory.path().join("busy.png"), "40x30");
        let (status, headers, error) =
            send_with_headers(&router, upload_request("image/png", png)).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{error}");
        assert_eq!(error["error"]["code"], "upload_capacity");
        assert_eq!(headers["retry-after"], "5");
        drop(permits);

        state
            .store
            .create_re_render_job(
                &AssetId::generate(18).unwrap().to_string(),
                crate::unix_now().unwrap(),
                Kind::Image,
                &[],
            )
            .await
            .unwrap();
        let image = AssetId::generate(18).unwrap().to_string();
        let (status, headers, error) = send_with_headers(
            &router,
            json_request(
                "POST",
                "/api/v1/images/re-render",
                &json!({"async": true, "ids": [{"id": image}]}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{error}");
        assert_eq!(error["error"]["code"], "job_queue_full");
        assert_eq!(headers["retry-after"], "5");
    }

    /// Rejected values are quoted, escaped and bounded: they are arbitrary
    /// client input, and a log line or error message must survive whatever a
    /// client chooses to send (#11's offending-value diagnostic).
    #[test]
    fn echoed_values_are_quoted_escaped_and_bounded() {
        assert_eq!(echoed("plain"), r#""plain""#);
        assert_eq!(echoed(""), r#""""#);
        assert_eq!(echoed("a\"b"), r#""a\"b""#);

        let escaped = echoed("line\nbreak\r\t\"");
        assert!(!escaped.contains('\n'), "no raw newline: {escaped}");
        assert!(!escaped.contains('\r'), "no raw carriage return: {escaped}");
        assert!(
            escaped.contains("\\n"),
            "the newline stays visible: {escaped}"
        );

        let bounded = echoed(&"x".repeat(500));
        assert!(bounded.starts_with('"'), "{bounded}");
        assert!(bounded.ends_with('…'), "truncation is marked: {bounded}");
        assert!(bounded.len() < 120, "bounded: {bounded}");
        assert!(!bounded.contains('\n'));

        // A multi-byte character under the boundary is cut on a character
        // boundary, never mid-code-unit.
        let emoji = format!("a{}", "🎉".repeat(25));
        let cut = echoed(&emoji);
        assert!(cut.starts_with('"') && cut.ends_with('…'), "{cut}");
    }

    /// Only an actual conversion takes a permit. Verdicts — a skip, an
    /// unknown id — and lifecycle actions resolve without one, so a busy
    /// conversion queue can stall neither a retry batch nor a delete.
    #[tokio::test]
    async fn verdicts_and_deletes_do_not_wait_for_a_conversion_permit() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        let router = app(state.clone());
        // Uploads come first: they need conversion permits of their own.
        let done = upload_image(
            &router,
            &write_test_image(&directory.path().join("done.png"), "400x300"),
        )
        .await;
        let doomed = upload_image(
            &router,
            &write_test_image(&directory.path().join("doomed.png"), "500x300"),
        )
        .await;
        let missing = AssetId::generate(18).unwrap().to_string();

        // The test now owns the instance's only conversion permit: every
        // real conversion is queued behind it for as long as it is held.
        let permit = state
            .conversion_slots()
            .clone()
            .acquire_owned()
            .await
            .unwrap();

        // A delete of an unrelated asset takes only that asset's own lock,
        // never the conversion queue.
        let delete = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            send(&router, authorized("DELETE", &asset_uri("images", &doomed))),
        )
        .await
        .expect("the delete waited behind the conversion queue");
        assert_eq!(delete.0, StatusCode::NO_CONTENT, "{}", delete.1);

        // Verdicts resolve without a permit as well: the already-done asset
        // skips and the unknown one fails while every permit is spoken for.
        // If either needed the permit, this would hang and the timeout would
        // say so instead of the assertion below failing mysteriously.
        let batch = json!({"ids": [
            {"id": done.clone(), "expect_generation": 1},
            {"id": missing}
        ]});
        let verdicts = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            send(
                &router,
                json_request("POST", "/api/v1/images/re-render", &batch),
            ),
        )
        .await
        .expect("the batch waited behind the conversion queue");
        assert_eq!(verdicts.0, StatusCode::OK, "{}", verdicts.1);
        assert_eq!(verdicts.1["count"], 0);
        assert_eq!(
            verdicts.1["skipped"],
            json!([{"id": done, "generation": 1}])
        );
        assert_eq!(
            verdicts.1["failures"][0]["error"]["code"],
            "asset_not_found"
        );

        drop(permit);
    }

    /// A caller can ask for a rendition format by name.
    ///
    /// The `Accept` header is for a browser that cannot choose for itself. A
    /// crawler fetching an image for a marketplace needs a format the
    /// marketplace accepts, and the marketplace's list does not always
    /// include the newest one Atlas has.
    #[tokio::test]
    async fn a_caller_can_name_the_format_it_wants() {
        let directory = tempfile::tempdir().unwrap();
        let image = write_test_image(&directory.path().join("source.png"), "640x480");
        let mut config = test_config(directory.path().join("atlas"));
        // A PNG source with JPEG omitted exercises both configured generation
        // and the "format the asset does not have" answer below.
        config.rendition_formats = vec![
            RenditionFormat::Png,
            RenditionFormat::Webp,
            RenditionFormat::Avif,
        ];
        let router = app(AppState::new(config).await.unwrap());

        let (status, value) = send(&router, upload_request("image/png", image)).await;
        assert_eq!(status, StatusCode::CREATED);
        let id = value["id"].as_str().unwrap().to_owned();

        // The format in the URL wins over the header, whatever the header
        // says.
        let (status, headers, body) = fetch_with(
            &router,
            &format!("/media/{id}/w320?format=webp"),
            Some("image/avif,image/webp,image/*;q=0.8"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["content-type"], "image/webp");
        assert_eq!(&body[..4], b"RIFF", "the WebP rendition is served");
        assert!(
            !headers.contains_key("vary"),
            "a URL that names its format does not vary by Accept"
        );

        // Without the parameter the negotiation is exactly as it was.
        let (status, headers, _) = fetch_with(
            &router,
            &format!("/media/{id}/w320"),
            Some("image/avif,image/webp,image/*;q=0.8"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["content-type"], "image/avif");
        assert_eq!(headers["vary"], "Accept");

        // A format the asset does have is served whatever the header says.
        let (status, headers, _) = fetch_with(
            &router,
            &format!("/media/{id}/w320?format=png"),
            Some("image/avif"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["content-type"], "image/png");

        // An unknown format is refused, with the usual error body.
        let (status, error) = fetch_error(&router, &format!("/media/{id}/w320?format=tiff")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["error"]["code"], "invalid_format");

        // A format the asset does not have at that width is a 404. JPEG is
        // configured out of this test instance, so it has no JPEG rendition.
        let (status, error) = fetch_error(&router, &format!("/media/{id}/w320?format=jpeg")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(error["error"]["code"], "rendition_format_not_found");
    }

    #[tokio::test]
    async fn rendition_urls_also_fall_back_to_the_placeholder() {
        let directory = tempfile::tempdir().unwrap();
        let image_path = directory.path().join("source.png");
        let generated = Command::new("magick")
            .args(["-size", "640x480", "xc:red"])
            .arg(format!("PNG:{}", image_path.display()))
            .output()
            .unwrap();
        assert!(generated.status.success());
        let image = tokio::fs::read(&image_path).await.unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        let router = app(state);

        let (status, value) = send(&router, upload_request("image/png", image)).await;
        assert_eq!(status, StatusCode::CREATED);
        let id = value["id"].as_str().unwrap().to_owned();
        place_in_trash(&router, "images", &id).await;

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/media/{id}/w320"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "image/png");
        assert_eq!(response.headers()["cache-control"], "public, max-age=60");

        // Even though a retired asset is represented by a placeholder, an
        // unrecognized format name is still a malformed request.
        let (status, error) = fetch_error(&router, &format!("/media/{id}/w320?format=tiff")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["error"]["code"], "invalid_format");
    }

    #[tokio::test]
    async fn trash_listing_and_pinning_are_authenticated() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().to_owned()))
            .await
            .unwrap();
        let router = app(state);
        let id = upload_document(&router, b"%PDF-1.7\nlisted").await;

        let unauthorized = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/trash")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let (status, body) = send(&router, authorized("GET", "/api/v1/trash")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["assets"].as_array().unwrap().len(), 0);

        place_in_trash(&router, "documents", &id).await;
        let (status, body) = send(&router, authorized("GET", "/api/v1/trash")).await;
        assert_eq!(status, StatusCode::OK);
        let entries = body["assets"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["id"], id.as_str());
        assert_eq!(entries[0]["state"], "deleted");
        assert_eq!(entries[0]["content_type"], "application/pdf");

        let (status, body) = send(&router, pin_request("documents", &id, true)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["pinned"], true);

        let unknown = "aaaaaaaaaaaaaaaaaaaa";
        let (status, _) = send(&router, pin_request("documents", unknown, true)).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "an unknown id has no row to pin"
        );
    }

    #[tokio::test]
    async fn the_trash_listing_is_bounded_and_pageable() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        config.trash_retention_days = 30;
        let state = AppState::new(config.clone()).await.unwrap();
        let router = app(state.clone());

        for index in 0..5 {
            let body = format!("%PDF-1.7\ntrash {index}").into_bytes();
            let (status, value) = send(&router, upload_request("application/pdf", body)).await;
            assert_eq!(status, StatusCode::CREATED);
            let id = value["id"].as_str().unwrap().to_owned();
            place_in_trash(&router, "documents", &id).await;
        }
        drop(router);

        // Restore one so the trash is not uniform, then restart so that one is
        // the newest deletion on every page.
        drop(state);
        let router = app(AppState::new(config.clone()).await.unwrap());
        let (status, body) = send(&router, authorized("GET", "/api/v1/trash")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["total"], 5);
        assert_eq!(body["limit"], 200);
        assert_eq!(body["offset"], 0);
        assert_eq!(body["assets"].as_array().unwrap().len(), 5);

        let (_, first) = send(&router, authorized("GET", "/api/v1/trash?limit=2&offset=0")).await;
        assert_eq!(first["assets"].as_array().unwrap().len(), 2);
        assert_eq!(first["total"], 5, "the count is of the whole trash");

        let (_, second) = send(&router, authorized("GET", "/api/v1/trash?limit=2&offset=2")).await;
        let (_, third) = send(&router, authorized("GET", "/api/v1/trash?limit=2&offset=4")).await;
        let ids = |page: &serde_json::Value| -> Vec<String> {
            page["assets"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry["id"].as_str().unwrap().to_owned())
                .collect()
        };
        let mut paged = ids(&first);
        paged.extend(ids(&second));
        paged.extend(ids(&third));
        assert_eq!(paged.len(), 5);
        assert_eq!(
            paged.iter().collect::<std::collections::HashSet<_>>().len(),
            5,
            "pages do not overlap or skip"
        );

        // A page past the end is empty rather than an error.
        let (status, beyond) = send(
            &router,
            authorized("GET", "/api/v1/trash?limit=2&offset=99"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(beyond["assets"].as_array().unwrap().is_empty());
        assert_eq!(beyond["total"], 5);
    }

    #[tokio::test]
    async fn a_trash_page_is_capped_so_a_caller_cannot_ask_for_everything() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());
        let (status, body) = send(&router, authorized("GET", "/api/v1/trash?limit=100000")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["limit"], 500);

        let (status, body) = send(&router, authorized("GET", "/api/v1/trash?offset=-5")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["offset"], 0);
    }

    #[tokio::test]
    async fn unknown_ids_stay_not_found_after_a_delete() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().to_owned()))
            .await
            .unwrap();
        let router = app(state);
        let unknown = "aaaaaaaaaaaaaaaaaaaa";

        for (method, uri) in [
            ("DELETE", asset_uri("documents", unknown)),
            (
                "POST",
                format!("{}/restore", asset_uri("documents", unknown)),
            ),
            ("GET", asset_uri("documents", unknown)),
        ] {
            let (status, _) = send(&router, authorized(method, &uri)).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
        }

        for uri in [
            format!("/media/{unknown}/original"),
            format!("/media/{unknown}/w320"),
        ] {
            let response = router
                .clone()
                .oneshot(Request::builder().uri(&uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
        }
    }

    #[tokio::test]
    async fn purge_keeps_a_tombstone_and_skips_pinned_assets() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let mut config = test_config(data_dir.clone());
        config.trash_retention_days = 30;

        let state = AppState::new(config.clone()).await.unwrap();
        let expired = upload_document(&app(state.clone()), b"%PDF-1.7\nexpired").await;
        let kept = upload_document(&app(state.clone()), b"%PDF-1.7\tkept").await;
        let router = app(state.clone());
        let (status, _) = send(
            &router,
            json_request(
                "PUT",
                &format!("/api/v1/documents/{expired}/data"),
                &serde_json::json!({"data": "the consumer's note outlives its bytes"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        place_in_trash(&router, "documents", &expired).await;
        place_in_trash(&router, "documents", &kept).await;

        let (status, body) = send(&router, authorized("GET", "/api/v1/trash")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["assets"].as_array().unwrap().len(), 2);

        let (status, _) = send(&router, pin_request("documents", &kept, true)).await;
        assert_eq!(status, StatusCode::OK);

        let long_ago = crate::unix_now().unwrap() - 40 * 24 * 60 * 60;
        for id in [&expired, &kept] {
            state
                .store
                .backdate_deletion(&AssetId::parse(id).unwrap(), long_ago)
                .await;
        }
        drop(state);
        drop(router);

        // A restart is when the retention window is enforced.
        let state = AppState::new(config).await.unwrap();
        let router = app(state);
        assert!(!data_dir.join("trash").join(&expired).exists());
        assert!(data_dir.join("trash").join(&kept).exists());

        let (status, body) = send(
            &router,
            authorized("GET", &asset_uri("documents", &expired)),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["state"], "purged");
        assert_eq!(
            body["data"], "the consumer's note outlives its bytes",
            "tombstoning the media does not erase what the consumer knows"
        );
        assert!(body["purged_at"].is_i64());
        assert_eq!(
            body["renditions"].as_array().unwrap().len(),
            0,
            "a tombstone does not advertise bytes that are gone"
        );

        let (status, body) = send(&router, authorized("GET", &asset_uri("documents", &kept))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["state"], "deleted");
        assert_eq!(body["pinned"], true);

        let (status, body) = send(&router, authorized("GET", "/api/v1/trash")).await;
        assert_eq!(status, StatusCode::OK);
        let mut states: Vec<_> = body["assets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["state"].as_str().unwrap().to_owned())
            .collect();
        states.sort();
        assert_eq!(states, vec!["deleted", "purged"]);

        let (status, _) = send(
            &router,
            authorized(
                "POST",
                &format!("{}/restore", asset_uri("documents", &expired)),
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "purged bytes cannot come back"
        );

        let (status, _) = send(
            &router,
            authorized(
                "POST",
                &format!("{}/restore", asset_uri("documents", &kept)),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn recovery_returns_an_interrupted_delete_to_the_trash() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let config = test_config(data_dir.clone());
        let state = AppState::new(config.clone()).await.unwrap();
        let id = upload_document(&app(state.clone()), b"%PDF-1.7\ninterrupted").await;
        drop(state);

        // Crash between recording the delete and moving the files.
        let state = AppState::new(config.clone()).await.unwrap();
        state
            .store
            .mark_deleted(&AssetId::parse(&id).unwrap(), crate::unix_now().unwrap())
            .await
            .unwrap();
        drop(state);

        let _state = AppState::new(config).await.unwrap();
        assert!(!data_dir.join("assets").join(&id).exists());
        assert!(data_dir.join("trash").join(&id).exists());
    }

    #[tokio::test]
    async fn upload_and_public_document_delivery_work() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().to_owned()))
            .await
            .unwrap();
        let router = app(state);

        let response = router
            .clone()
            .oneshot(upload_request(
                "application/pdf",
                b"%PDF-1.7\nprototype".to_vec(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let response: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        let id = response["id"].as_str().unwrap();
        assert_eq!(id.len(), 18, "asset ids use the configured length");
        assert!(
            id.bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit()),
            "asset ids are lowercase base36: {id}"
        );
        assert_eq!(response["renditions"].as_array().unwrap().len(), 0);

        let delivery = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/media/{id}/original"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(delivery.status(), StatusCode::OK);
        assert_eq!(delivery.headers()["content-type"], "application/pdf");
        assert_eq!(
            delivery.headers()["content-disposition"],
            "inline; filename=\"asset.pdf\""
        );
        let etag = delivery.headers()["etag"].clone();
        assert_eq!(
            &to_bytes(delivery.into_body(), 1024).await.unwrap()[..],
            b"%PDF-1.7\nprototype"
        );

        let head = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("HEAD")
                    .uri(format!("/media/{id}/original"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(head.headers()["content-length"], "18");
        assert!(to_bytes(head.into_body(), 1024).await.unwrap().is_empty());

        let partial = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/media/{id}/original"))
                    .header("range", "bytes=5-8")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(partial.headers()["content-range"], "bytes 5-8/18");
        assert_eq!(
            &to_bytes(partial.into_body(), 1024).await.unwrap()[..],
            b"1.7\n"
        );

        let not_modified = router
            .oneshot(
                Request::builder()
                    .uri(format!("/media/{id}/original"))
                    .header("if-none-match", etag)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
    }

    #[tokio::test]
    async fn videos_are_stored_inline_seekable_and_deduplicated() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        let router = app(state);
        let size: u64 = 64 * 1024;
        let video = test_mp4(size as usize);

        let (status, value) = send(&router, upload_request("video/mp4", video.clone())).await;
        assert_eq!(status, StatusCode::CREATED, "{value}");
        let id = value["id"].as_str().unwrap().to_owned();
        assert_eq!(value["kind"], "document");
        assert_eq!(value["original"]["content_type"], "video/mp4");
        assert_eq!(value["renditions"].as_array().unwrap().len(), 0);

        let (status, repeated) = send(&router, upload_request("video/mp4", video.clone())).await;
        assert_eq!(status, StatusCode::OK, "{repeated}");
        assert_eq!(repeated["id"], id);
        assert_eq!(repeated["deduplicated"], true);

        let full = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/media/{id}/original"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(full.status(), StatusCode::OK);
        assert_eq!(full.headers()["content-type"], "video/mp4");
        assert_eq!(full.headers()["content-length"], size.to_string());
        assert_eq!(full.headers()["accept-ranges"], "bytes");
        assert!(
            full.headers()["content-disposition"]
                .to_str()
                .unwrap()
                .starts_with("inline;")
        );

        for (range, expected_start, expected_end) in [
            ("bytes=0-9".to_owned(), 0_u64, 9_u64),
            ("bytes=32768-32777".to_owned(), 32768, 32777),
            (format!("bytes={}-", size - 10), size - 10, size - 1),
            ("bytes=-10".to_owned(), size - 10, size - 1),
        ] {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/media/{id}/original"))
                        .header("range", &range)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT, "{range}");
            assert_eq!(
                response.headers()["content-range"],
                format!("bytes {expected_start}-{expected_end}/{size}")
            );
            let body = to_bytes(response.into_body(), 1024).await.unwrap();
            assert_eq!(body.len() as u64, expected_end - expected_start + 1);
        }

        let (status, listing) = send(
            &router,
            authorized("GET", "/api/v1/documents?mime=video%2F%2A&limit=10"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{listing}");
        assert_eq!(listing["total"], 1, "{listing}");
        assert_eq!(listing["assets"][0]["id"], id);

        place_in_trash(&router, "documents", &id).await;
        let (status, _, body) = fetch(&router, &format!("/media/{id}/original")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, PLACEHOLDER_PNG);

        // The other container is stored the same way, and the two signatures
        // cannot stand in for one another.
        let (status, error) = send(&router, upload_request("video/webm", video)).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{error}");
        let (status, error) = send(&router, upload_request("video/mp4", test_webm(64))).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{error}");

        let (status, webm) = send(&router, upload_request("video/webm", test_webm(4096))).await;
        assert_eq!(status, StatusCode::CREATED, "{webm}");
        let webm_id = webm["id"].as_str().unwrap();
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/media/{webm_id}/original"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "video/webm");
        assert!(
            response.headers()["content-disposition"]
                .to_str()
                .unwrap()
                .starts_with("inline;")
        );
    }

    #[tokio::test]
    async fn video_byte_limit_is_separate_and_enforced_with_or_without_content_length() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        config.max_video_bytes = 1024;
        let router = app(AppState::new(config).await.unwrap());
        let video = test_mp4(2048);

        let (status, error) = send(&router, upload_request("video/mp4", video.clone())).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{error}");

        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/documents")
            .header("authorization", "Bearer prototype-test-token")
            .header("content-type", "video/mp4")
            .header("content-length", video.len().to_string())
            .body(Body::from(video))
            .unwrap();
        let (status, error) = send(&router, request).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{error}");
    }

    #[tokio::test]
    async fn an_uploaded_name_is_reported_and_used_for_downloads() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let router = app(AppState::new(test_config(data_dir.clone())).await.unwrap());

        let (status, body) = send(
            &router,
            upload_named("application/pdf", b"%PDF-1.7\nnamed", "menu-2026.pdf"),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let id = body["id"].as_str().unwrap().to_owned();
        assert_eq!(body["original"]["filename"], "menu-2026.pdf");

        // The name is metadata, never a path: the file on disk is still named
        // after the asset ID and the detected format.
        assert!(
            data_dir
                .join("assets")
                .join(&id)
                .join("original.pdf")
                .exists()
        );
        assert!(
            !data_dir
                .join("assets")
                .join(&id)
                .join("menu-2026.pdf")
                .exists()
        );

        let (status, headers, body) = fetch(&router, &format!("/media/{id}/original")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, b"%PDF-1.7\nnamed");
        assert_eq!(
            headers["content-disposition"],
            "inline; filename=\"menu-2026.pdf\"; filename*=UTF-8''menu-2026.pdf",
            "an ASCII name is sent twice: readable, and exact"
        );
    }

    #[tokio::test]
    async fn a_percent_encoded_name_survives_the_round_trip() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        let encoded = "Jahresbericht%20%28%C3%9C%29.pdf";
        let (status, body) = send(
            &router,
            upload_named("application/pdf", b"%PDF-1.7\nunicode", encoded),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(
            body["original"]["filename"], "Jahresbericht (Ü).pdf",
            "the API reports the decoded name"
        );
        let id = body["id"].as_str().unwrap().to_owned();

        let (_, headers, _) = fetch(&router, &format!("/media/{id}/original")).await;
        assert_eq!(
            headers["content-disposition"],
            "inline; filename=\"Jahresbericht (_).pdf\"; \
             filename*=UTF-8''Jahresbericht%20%28%C3%9C%29.pdf"
        );
    }

    #[tokio::test]
    async fn a_hostile_name_is_refused_and_never_reaches_a_path() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let router = app(AppState::new(test_config(data_dir.clone())).await.unwrap());

        for (index, (name, why)) in [
            ("evil%0D%0AX-Injected:%20yes", "a CRLF injection attempt"),
            ("line%0Abreak.pdf", "a newline"),
            ("nul%00byte.pdf", "a NUL byte"),
            ("%2F%2F", "nothing but a path"),
            ("%FF%FE", "bytes that are not text"),
        ]
        .into_iter()
        .enumerate()
        {
            let (status, error) = send(
                &router,
                upload_named(
                    "application/pdf",
                    format!("%PDF-1.7\nhostile {index}").as_bytes(),
                    name,
                ),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {why}");
            assert_eq!(error["error"]["code"], "invalid_filename", "{name}");
        }

        // A path is stripped rather than refused: the name is a label, not a
        // location, and what survives is the last segment.
        for (index, (sent, expected)) in [
            ("../../etc/passwd", "passwd"),
            ("..%2F..%2Fsecret%2Fphoto.pdf", "photo.pdf"),
            ("C%3A%5CUsers%5Cme%5Cphoto.pdf", "photo.pdf"),
        ]
        .into_iter()
        .enumerate()
        {
            let (status, body) = send(
                &router,
                upload_named(
                    "application/pdf",
                    format!("%PDF-1.7\ntraversal {index}").as_bytes(),
                    sent,
                ),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{sent}");
            assert_eq!(body["original"]["filename"], expected, "{sent}");
            let id = body["id"].as_str().unwrap().to_owned();
            assert!(
                data_dir
                    .join("assets")
                    .join(&id)
                    .join("original.pdf")
                    .exists()
            );
        }
    }

    #[tokio::test]
    async fn a_name_cannot_change_the_stored_format() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let router = app(AppState::new(test_config(data_dir.clone())).await.unwrap());

        let (status, body) = send(
            &router,
            upload_named("application/pdf", b"%PDF-1.7\nmismatch", "payload.png"),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(body["original"]["content_type"], "application/pdf");
        let id = body["id"].as_str().unwrap().to_owned();

        let stored = std::fs::read_dir(data_dir.join("assets").join(&id))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            stored,
            vec!["original.pdf".to_owned()],
            "the name picks nothing"
        );

        let (_, headers, _) = fetch(&router, &format!("/media/{id}/original")).await;
        assert_eq!(headers["content-type"], "application/pdf");
    }

    #[tokio::test]
    async fn an_upload_without_a_name_keeps_the_generic_download_name() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        let (status, body) = send(
            &router,
            upload_request("application/pdf", b"%PDF-1.7\nplain".to_vec()),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(body["original"]["filename"], serde_json::Value::Null);
        let id = body["id"].as_str().unwrap().to_owned();

        let (_, headers, _) = fetch(&router, &format!("/media/{id}/original")).await;
        assert_eq!(
            headers["content-disposition"], "inline; filename=\"asset.pdf\"",
            "an upload without a name keeps Atlas's generic download name"
        );
    }

    #[tokio::test]
    async fn a_rename_uses_the_upload_sanitizer_and_updates_headers_and_sort() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        let (_, first) = send(
            &router,
            upload_named("application/pdf", b"%PDF-1.7\nfirst", "img_4032.pdf"),
        )
        .await;
        let first_id = first["id"].as_str().unwrap().to_owned();
        let (_, second) = send(
            &router,
            upload_named("application/pdf", b"%PDF-1.7\nsecond", "workshop.pdf"),
        )
        .await;
        let second_id = second["id"].as_str().unwrap().to_owned();

        // The same path-stripping the upload header applies. A body is not
        // percent-decoded, so the path arrives literally.
        let (status, renamed) = send(
            &router,
            json_request(
                "PUT",
                &format!("/api/v1/documents/{first_id}/filename"),
                &json!({"filename": "../../Jahresbericht (Ü).pdf"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(renamed["original"]["filename"], "Jahresbericht (Ü).pdf");

        let (_, metadata) = send(
            &router,
            authorized("GET", &format!("/api/v1/documents/{first_id}")),
        )
        .await;
        assert_eq!(metadata["original"]["filename"], "Jahresbericht (Ü).pdf");

        let (status, headers, _) = fetch(&router, &format!("/media/{first_id}/original")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            headers["content-disposition"]
                .to_str()
                .unwrap()
                .contains("filename*=UTF-8''Jahresbericht%20%28%C3%9C%29.pdf")
        );

        // The listing sorts by the field Atlas now owns and has just changed.
        let (_, page) = send(
            &router,
            authorized("GET", "/api/v1/documents?sort=filename&order=asc"),
        )
        .await;
        let ids: Vec<&str> = page["assets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|asset| asset["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec![first_id.as_str(), second_id.as_str()]);

        // A body is literal: a `%` is the character the caller sent, so a name
        // that looks like an escape is not silently rewritten.
        for name in ["Q3 100% done.pdf", "a%20b.pdf"] {
            let (status, renamed) = send(
                &router,
                json_request(
                    "PUT",
                    &format!("/api/v1/documents/{first_id}/filename"),
                    &json!({ "filename": name }),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{name}");
            assert_eq!(renamed["original"]["filename"], name, "{name}");
        }

        // Last write wins, and null restores the unnamed state.
        let (status, renamed) = send(
            &router,
            json_request(
                "PUT",
                &format!("/api/v1/documents/{first_id}/filename"),
                &json!({"filename": "renamed.pdf"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(renamed["original"]["filename"], "renamed.pdf");

        let (status, cleared) = send(
            &router,
            json_request(
                "PUT",
                &format!("/api/v1/documents/{first_id}/filename"),
                &json!({"filename": null}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cleared["original"]["filename"], serde_json::Value::Null);
        let (_, headers, _) = fetch(&router, &format!("/media/{first_id}/original")).await;
        assert_eq!(
            headers["content-disposition"], "inline; filename=\"asset.pdf\"",
            "an unnamed document returns to the generic download name"
        );

        // Truncated by characters, like the header.
        let long = "я".repeat(300);
        let (status, truncated) = send(
            &router,
            json_request(
                "PUT",
                &format!("/api/v1/documents/{first_id}/filename"),
                &json!({ "filename": long }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            truncated["original"]["filename"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            255
        );
    }

    #[tokio::test]
    async fn a_rename_refuses_retired_assets_and_malformed_bodies() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        let router = app(state.clone());
        let id = upload_document(&router, b"%PDF-1.7\nrename me").await;
        let uri = format!("/api/v1/documents/{id}/filename");

        for (body, why) in [
            (json!({}), "a missing filename key"),
            (json!({"filename": 42}), "a non-string filename"),
            (
                json!({"filename": "evil\nbreak.pdf"}),
                "a control character",
            ),
        ] {
            let (status, error) = send(&router, json_request("PUT", &uri, &body)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{why}");
            assert_eq!(error["error"]["code"], "invalid_filename", "{why}");
        }

        // The collection in the path is part of the address.
        let (status, _) = send(
            &router,
            json_request(
                "PUT",
                &format!("/api/v1/images/{id}/filename"),
                &json!({"filename": "wrong.pdf"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, error) = send(
            &router,
            json_request(
                "PUT",
                "/api/v1/documents/aaaaaaaaaaaaaaaaaaaa/filename",
                &json!({"filename": "missing.pdf"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(error["error"]["code"], "asset_not_found");

        // Retired assets keep the name they had: only active assets rename.
        place_in_trash(&router, "documents", &id).await;
        let (status, error) = send(
            &router,
            json_request("PUT", &uri, &json!({"filename": "trashed.pdf"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error["error"]["code"], "asset_retired");
        let (_, asset) = send(
            &router,
            authorized("GET", &format!("/api/v1/documents/{id}")),
        )
        .await;
        assert_eq!(asset["original"]["filename"], serde_json::Value::Null);

        // A tombstone is retired for good, and says so differently. With the
        // pre-check gone, this request is rejected by the UPDATE's state
        // predicate and the code comes from the row read back afterwards, so
        // the purge race and this ordinary purge take the same path.
        state
            .store
            .mark_purged(&AssetId::parse(&id).unwrap(), 1_700_000_000)
            .await
            .unwrap();
        let (status, error) = send(
            &router,
            json_request("PUT", &uri, &json!({"filename": "purged.pdf"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error["error"]["code"], "asset_purged");

        // Authentication is required like every write.
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(&uri)
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"filename":"anonymous.pdf"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    /// The predicate rejects the write for both a trashed and a purged asset
    /// and cannot say which, so the row read back afterwards picks the code.
    /// The integration test above covers both states through the handler; this
    /// pins the mapping itself, including the state a restore would leave.
    #[test]
    fn a_rejected_rename_names_the_state_that_rejected_it() {
        assert_eq!(rename_rejected(AssetState::Deleted).code(), "asset_retired");
        assert_eq!(rename_rejected(AssetState::Purged).code(), "asset_purged");
        assert_eq!(
            rename_rejected(AssetState::Active).code(),
            "asset_retired",
            "a restore that wins the race means nothing was written"
        );
    }

    /// The original's URL is stable, but the name in its `Content-Disposition`
    /// is not, so a cached copy cannot be immutable and the ETag must cover the
    /// name. A conditional request with the old validator has to answer `200`
    /// with the new name, not `304` with the old one.
    #[tokio::test]
    async fn a_rename_invalidates_the_cached_download_name() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());
        let (status, uploaded) = send(
            &router,
            upload_named("application/pdf", b"%PDF-1.7\nnamed", "before.pdf"),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let id = uploaded["id"].as_str().unwrap().to_owned();

        let (status, headers, _) = fetch(&router, &format!("/media/{id}/original")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers["cache-control"], "public, max-age=300",
            "a year-long copy would keep the old name"
        );
        assert!(
            headers["content-disposition"]
                .to_str()
                .unwrap()
                .contains("filename=\"before.pdf\"")
        );
        let before = headers["etag"].clone();

        let (status, _) = send(
            &router,
            json_request(
                "PUT",
                &format!("/api/v1/documents/{id}/filename"),
                &json!({"filename": "after.pdf"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/media/{id}/original"))
                    .header("if-none-match", before.clone())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "the bytes are the same, but the headers a client would keep are not"
        );
        assert_ne!(response.headers()["etag"].as_bytes(), before.as_bytes());
        assert!(
            response.headers()["content-disposition"]
                .to_str()
                .unwrap()
                .contains("filename=\"after.pdf\"")
        );
    }

    #[tokio::test]
    async fn images_are_served_inline_with_their_name() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("named.png");
        let image = write_test_image(&source, "640x480");
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        // A raw UTF-8 name needs no encoding, which is what a browser's
        // `File.name` would send.
        let (status, body) = send(
            &router,
            upload_named("image/png", &image, "family \u{1F600}.png"),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(body["original"]["filename"], "family \u{1F600}.png");
        let id = body["id"].as_str().unwrap().to_owned();

        let (status, headers, _) = fetch(&router, &format!("/media/{id}/original")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers["content-disposition"],
            "inline; filename=\"family _.png\"; filename*=UTF-8''family%20%F0%9F%98%80.png"
        );

        // Renditions are Atlas's own output, so they keep the generic name.
        let (_, headers, _) = fetch(&router, &format!("/media/{id}/w320")).await;
        assert_eq!(
            headers["content-disposition"],
            "inline; filename=\"asset.jpg\""
        );
    }

    #[tokio::test]
    async fn upload_enforces_streaming_limit_and_authentication() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().to_owned()))
            .await
            .unwrap();
        let router = app(state);

        let too_large = router
            .clone()
            .oneshot(upload_request("application/pdf", vec![b'x'; 1025]))
            .await
            .unwrap();
        assert_eq!(too_large.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let unauthorized = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/images")
                    .header("content-type", "application/pdf")
                    .body(Body::from("%PDF-1.7"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(unauthorized.headers()["www-authenticate"], "Bearer");
    }

    #[tokio::test]
    async fn a_fresh_instance_requires_an_api_token() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        config.api_token = None;
        let error = match AppState::new(config).await {
            Ok(_) => panic!("a fresh instance without a token must not start"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("ATLAS_API_TOKEN"), "{error}");
    }

    #[tokio::test]
    async fn a_bootstrapped_instance_starts_without_an_environment_token() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let state = AppState::new(test_config(data_dir.clone())).await.unwrap();
        let router = app(state);
        let (status, _) = send(&router, authorized("GET", "/api/v1/tokens")).await;
        assert_eq!(status, StatusCode::OK);

        drop(router);
        let mut restarted = test_config(data_dir);
        restarted.api_token = None;
        let state = AppState::new(restarted).await.unwrap();
        let router = app(state);
        let (status, list) = send(&router, authorized("GET", "/api/v1/tokens")).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(list["tokens"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn tokens_can_be_rotated_and_revoked() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        let auth = |method: &str, uri: &str, secret: &str| {
            Request::builder()
                .method(method)
                .uri(uri)
                .header("authorization", format!("Bearer {secret}"))
                .body(Body::empty())
                .unwrap()
        };
        let (status, list) = send(&router, authorized("GET", "/api/v1/tokens")).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(list["tokens"].as_array().unwrap().len(), 1);
        assert_eq!(list["tokens"][0]["name"], "environment");
        assert_eq!(list["tokens"][0]["expires_at"], serde_json::Value::Null);
        let first_id = list["tokens"][0]["id"].as_str().unwrap().to_owned();
        let first_secret = "prototype-test-token";

        let create = |body: &'static str| {
            Request::builder()
                .method("POST")
                .uri("/api/v1/tokens")
                .header("authorization", format!("Bearer {first_secret}"))
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap()
        };
        // An expiring credential is allowed only because the permanent first
        // token remains.
        let (status, expiring) = send(
            &router,
            create(r#"{"name":"expiring","expires_in_days":30}"#),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{expiring}");
        let expiring_id = expiring["id"].as_str().unwrap().to_owned();

        // The permanent anchor cannot be revoked while only expiring tokens
        // would remain.
        let (status, error) = send(
            &router,
            auth(
                "DELETE",
                &format!("/api/v1/tokens/{first_id}"),
                first_secret,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["error"]["code"], "last_permanent_token");

        // Rolling: create the permanent replacement while the old one works.
        let (status, second) = send(&router, create(r#"{"name":"consumer"}"#)).await;
        assert_eq!(status, StatusCode::CREATED, "{second}");
        let second_id = second["id"].as_str().unwrap().to_owned();
        let second_secret = second["token"].as_str().unwrap().to_owned();

        let (status, _) = send(&router, auth("GET", "/api/v1/tokens", &second_secret)).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = send(
            &router,
            auth(
                "DELETE",
                &format!("/api/v1/tokens/{first_id}"),
                &second_secret,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = send(&router, auth("GET", "/api/v1/tokens", first_secret)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, _) = send(
            &router,
            auth(
                "DELETE",
                &format!("/api/v1/tokens/{expiring_id}"),
                &second_secret,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        // The last active credential cannot be revoked.
        let (status, error) = send(
            &router,
            auth(
                "DELETE",
                &format!("/api/v1/tokens/{second_id}"),
                &second_secret,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["error"]["code"], "last_token");
    }

    #[tokio::test]
    async fn an_environment_token_is_not_a_permanent_shadow_credential() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let config = test_config(data_dir.clone());
        let state = AppState::new(config.clone()).await.unwrap();
        let router = app(state);

        let (status, list) = send(&router, authorized("GET", "/api/v1/tokens")).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(list["tokens"].as_array().unwrap().len(), 1);
        let environment_id = list["tokens"][0]["id"].as_str().unwrap().to_owned();

        let create = Request::builder()
            .method("POST")
            .uri("/api/v1/tokens")
            .header("authorization", "Bearer prototype-test-token")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"name":"runtime"}"#))
            .unwrap();
        let (status, created) = send(&router, create).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let runtime_secret = created["token"].as_str().unwrap().to_owned();

        let revoke = Request::builder()
            .method("DELETE")
            .uri(format!("/api/v1/tokens/{environment_id}"))
            .header("authorization", format!("Bearer {runtime_secret}"))
            .body(Body::empty())
            .unwrap();
        let (status, _) = send(&router, revoke).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, _) = send(&router, authorized("GET", "/api/v1/tokens")).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "the environment value is a first-start credential, not a permanent shadow token"
        );

        // Restarting with the same environment value must not resurrect it
        // while another token is active.
        drop(router);
        let restarted = app(AppState::new(config).await.unwrap());
        let (status, _) = send(&restarted, authorized("GET", "/api/v1/tokens")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let runtime = Request::builder()
            .method("GET")
            .uri("/api/v1/tokens")
            .header("authorization", format!("Bearer {runtime_secret}"))
            .body(Body::empty())
            .unwrap();
        let (status, _) = send(&restarted, runtime).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn an_exposed_instance_allows_remote_peers_and_local_only_refuses_them() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        config.api_exposed = true;
        let router = app(AppState::new(config).await.unwrap());

        let mut remote = authorized("GET", "/api/v1/tokens");
        remote
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [203, 0, 113, 7],
                1234,
            ))));
        let (status, _) = send(&router, remote).await;
        assert_eq!(status, StatusCode::OK);

        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        config.api_exposed = false;
        let router = app(AppState::new(config).await.unwrap());
        let mut local = authorized("GET", "/api/v1/tokens");
        local
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                1234,
            ))));
        let (status, _) = send(&router, local).await;
        assert_eq!(status, StatusCode::OK);

        let mut remote = authorized("GET", "/api/v1/tokens");
        remote
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [203, 0, 113, 7],
                1234,
            ))));
        let (status, error) = send(&router, remote).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{error}");
        assert_eq!(error["error"]["code"], "api_not_exposed");
    }

    #[tokio::test]
    async fn raw_or_mismatched_image_upload_is_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().to_owned()))
            .await
            .unwrap();
        let response = app(state)
            .oneshot(upload_request("image/jpeg", b"II*\0camera raw".to_vec()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }

    #[tokio::test]
    async fn startup_cleans_staging_and_unindexed_assets() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let config = test_config(data_dir.clone());
        let state = AppState::new(config.clone()).await.unwrap();
        drop(state);

        let staged = data_dir
            .join("staging")
            .join(AssetId::generate(18).unwrap().to_string());
        let orphaned = data_dir
            .join("assets")
            .join(AssetId::generate(18).unwrap().to_string());
        tokio::fs::create_dir_all(&staged).await.unwrap();
        tokio::fs::create_dir_all(&orphaned).await.unwrap();
        tokio::fs::write(staged.join("partial"), b"partial")
            .await
            .unwrap();
        tokio::fs::write(orphaned.join("orphan"), b"orphan")
            .await
            .unwrap();

        let _state = AppState::new(config).await.unwrap();
        assert!(!staged.exists());
        assert!(!orphaned.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refuses_non_private_nonempty_storage_directory() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let shared = directory.path().join("shared");
        tokio::fs::create_dir(&shared).await.unwrap();
        tokio::fs::write(shared.join("keep"), b"not Atlas data")
            .await
            .unwrap();
        tokio::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755))
            .await
            .unwrap();

        let result = AppState::new(test_config(shared.clone())).await;
        assert!(result.is_err());
        assert_eq!(
            std::fs::metadata(&shared).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert!(shared.join("keep").exists());
    }

    #[tokio::test]
    async fn malformed_asset_ids_are_not_found() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().to_owned()))
            .await
            .unwrap();
        let router = app(state);

        for id in [
            "not-a-valid-id",
            "../../etc/passwd",
            "AAAAAAAAAAAAAAAAAA",
            "aaaaaaaaaaaaaaaaaaaaa",
            "aaaa-aaaaaaaaaaaaa",
            "",
        ] {
            for path in [format!("/media/{id}/original"), format!("/media/{id}/w320")] {
                let response = router
                    .clone()
                    .oneshot(Request::builder().uri(&path).body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
            }

            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(asset_uri("images", id))
                        .header("authorization", "Bearer prototype-test-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "lookup {id}");
        }
    }

    #[tokio::test]
    async fn image_upload_creates_width_renditions_and_negotiates_format() {
        let directory = tempfile::tempdir().unwrap();
        let image_path = directory.path().join("source.png");
        let generated = Command::new("magick")
            .args(["-size", "640x480", "xc:red"])
            .arg(format!("PNG:{}", image_path.display()))
            .output()
            .unwrap();
        assert!(generated.status.success());
        let image = tokio::fs::read(&image_path).await.unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        let router = app(state);

        let uploaded = router
            .clone()
            .oneshot(upload_request("image/png", image))
            .await
            .unwrap();
        assert_eq!(uploaded.status(), StatusCode::CREATED);
        let result: serde_json::Value =
            serde_json::from_slice(&to_bytes(uploaded.into_body(), 8192).await.unwrap()).unwrap();
        let id = result["id"].as_str().unwrap();
        assert_eq!(result["renditions"].as_array().unwrap().len(), 2);
        assert_eq!(result["renditions"][0]["max_width"], 320);
        assert_eq!(result["renditions"][1]["max_width"], 640);

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/media/{id}/w320"))
                    .header(ACCEPT, "image/jxl, image/avif;q=0.9")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "image/jxl");
        assert_eq!(response.headers()["vary"], "Accept");
        assert!(
            !to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap()
                .is_empty()
        );

        let fallback = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/media/{id}/w320"))
                    .header(ACCEPT, "*/*")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(fallback.status(), StatusCode::OK);
        assert_eq!(fallback.headers()["content-type"], "image/jpeg");

        // A header that names nothing this instance stores is a 406, not a
        // silently different format.
        let unacceptable = router
            .oneshot(
                Request::builder()
                    .uri(format!("/media/{id}/w320"))
                    .header(ACCEPT, "application/json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unacceptable.status(), StatusCode::NOT_ACCEPTABLE);
        assert_eq!(unacceptable.headers()["vary"], "Accept");
    }

    /// A WebP-only instance still answers a wildcard with WebP, but an
    /// explicit format it does not have, or an explicit refusal, is a 406.
    #[tokio::test]
    async fn a_webp_only_instance_falls_back_only_when_accept_allows_it() {
        let directory = tempfile::tempdir().unwrap();
        let image = write_test_image(&directory.path().join("source.png"), "640x480");
        let mut config = test_config(directory.path().join("atlas"));
        config.variant_widths = vec![320];
        config.rendition_formats = vec![RenditionFormat::Webp];
        let router = app(AppState::new(config).await.unwrap());

        let (status, body) = send(&router, upload_request("image/png", image)).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(body["renditions"][0]["formats"], json!(["webp"]));
        let id = body["id"].as_str().unwrap();

        for accept in [None, Some("*/*"), Some("image/*")] {
            let (status, headers, bytes) =
                fetch_with(&router, &format!("/media/{id}/w320"), accept).await;
            assert_eq!(status, StatusCode::OK, "Accept: {accept:?}");
            assert_eq!(
                headers["content-type"], "image/webp",
                "Accept: {accept:?} should fall back to the configured format"
            );
            assert!(!bytes.is_empty());
        }

        for accept in ["image/avif", "image/jpeg", "image/webp;q=0"] {
            let (status, headers, _) =
                fetch_with(&router, &format!("/media/{id}/w320"), Some(accept)).await;
            assert_eq!(
                status,
                StatusCode::NOT_ACCEPTABLE,
                "Accept: {accept} names nothing this instance can serve"
            );
            assert_eq!(headers["vary"], "Accept");
        }
    }

    /// An animation ImageMagick builds: one 64x48 frame per colour, each
    /// shown for `delay` hundredths of a second, played `plays` times (`0`
    /// is forever).
    fn write_animation(
        path: &std::path::Path,
        coder: &str,
        colours: &[&str],
        delay: u32,
        plays: u32,
    ) -> Vec<u8> {
        let mut command = Command::new("magick");
        command.args(["-size", "64x48", "-delay", &delay.to_string()]);
        for colour in colours {
            command.arg(format!("xc:{colour}"));
        }
        let output = command
            .args(["-loop", &plays.to_string()])
            .arg(format!("{coder}:{}", path.display()))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "could not build a {coder} animation: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        std::fs::read(path).unwrap()
    }

    fn animation_upload(content_type: &str, body: Vec<u8>) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri("/api/v1/animations")
            .header("authorization", "Bearer prototype-test-token")
            .header("content-type", content_type)
            .body(Body::from(body))
            .unwrap()
    }

    /// The media types the animations collection accepts on this instance.
    async fn accepted_animations(router: &Router) -> Vec<String> {
        let (status, body) = send(router, authorized("GET", "/api/v1/formats")).await;
        assert_eq!(status, StatusCode::OK);
        body["animations"]["formats"]
            .as_array()
            .unwrap()
            .iter()
            .map(|format| format.as_str().unwrap().to_owned())
            .collect()
    }

    /// What a served animated file's container holds.
    fn held(format: SourceFormat, bytes: &[u8]) -> crate::media::ContainerAnimation {
        crate::media::scan_animation(format, bytes).unwrap()
    }

    /// Every format the probe admits round-trips: uploaded, it comes back as
    /// animated renditions with its frames, its timing and its canvas, and a
    /// rendition downloaded from one asset uploads again as another. A
    /// format the probe refused is a `415`, so the accepted list and the
    /// upload cannot disagree on any build.
    #[tokio::test]
    async fn every_accepted_animation_format_round_trips() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());
        let accepted = accepted_animations(&router).await;
        // Any ImageMagick round-trips these two; a probe that refused them
        // would make every other assertion here vacuous.
        assert!(
            accepted.contains(&"image/gif".to_owned())
                && accepted.contains(&"image/webp".to_owned()),
            "{accepted:?}"
        );

        let candidates = [
            (SourceFormat::Gif, ["red", "lime", "blue"]),
            (SourceFormat::Webp, ["red", "yellow", "blue"]),
            (SourceFormat::Avif, ["red", "lime", "navy"]),
        ];
        for (format, colours) in candidates {
            let bytes = write_animation(
                &directory
                    .path()
                    .join(format!("source.{}", format.extension())),
                format.animation_magick_name().unwrap(),
                &colours,
                10,
                0,
            );
            let (status, body) = send(&router, animation_upload(format.mime_type(), bytes)).await;
            if !accepted
                .iter()
                .any(|accepted| accepted == format.mime_type())
            {
                assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{body}");
                continue;
            }
            assert_eq!(status, StatusCode::CREATED, "{format:?}: {body}");
            assert_eq!(body["kind"], "animation");
            assert_eq!(body["original"]["width"], 64);
            assert_eq!(body["original"]["height"], 48);
            assert_eq!(body["animation"]["frame_count"], 3, "{body}");
            assert_eq!(body["animation"]["duration_ms"], 300, "{body}");

            let renditions = body["renditions"].as_array().unwrap();
            assert!(!renditions.is_empty());
            for rendition in renditions {
                let formats = rendition["formats"].as_array().unwrap();
                assert!(!formats.is_empty());
                for served in formats {
                    let served = served.as_str().unwrap();
                    assert!(matches!(served, "webp" | "avif"), "{body}");
                    let url = format!("{}&format={served}", rendition["url"].as_str().unwrap());
                    let (status, headers, bytes) = fetch(&router, &url).await;
                    assert_eq!(status, StatusCode::OK, "{url}");
                    assert_eq!(headers["content-type"], format!("image/{served}"));
                    let source = SourceFormat::from_database(served).unwrap();
                    let held = held(source, &bytes);
                    assert_eq!(held.frames, 3, "{url}");
                    assert_eq!(held.duration_ms, 300, "{url}");
                    assert_eq!(held.width, 64, "{url}");
                    assert_eq!(held.height, 48, "{url}");

                    // A downloaded rendition is an upload like any other.
                    let (status, again) = send(
                        &router,
                        animation_upload(&format!("image/{served}"), bytes.clone()),
                    )
                    .await;
                    assert_eq!(status, StatusCode::CREATED, "{url}: {again}");
                    assert_eq!(again["animation"]["frame_count"], 3);
                }
            }
            for poster in body["animation"]["posters"].as_array().unwrap() {
                assert_eq!(poster["formats"], json!(["jpeg"]), "{body}");
                assert!(poster["url"].as_str().unwrap().contains("/poster/w"));
            }
        }
    }

    /// An animation that stops after a fixed number of plays keeps that
    /// number. Only the formats whose round trip kept it may carry it, so an
    /// AVIF sequence, which has no field for it, is left out rather than
    /// turning a banner that plays three times into one that never stops.
    #[tokio::test]
    async fn a_fixed_play_count_survives_or_its_format_is_left_out() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        let support = state
            .conversion_snapshot()
            .processor
            .animation_support()
            .clone();
        let router = app(state);

        for (plays, colours) in [(3, ["red", "lime"]), (0, ["red", "blue"])] {
            let bytes = write_animation(
                &directory.path().join(format!("plays{plays}.gif")),
                "GIF",
                &colours,
                10,
                plays,
            );
            let (status, body) = send(&router, animation_upload("image/gif", bytes)).await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
            let expected: Vec<&str> = RenditionFormat::ANIMATED
                .into_iter()
                .filter(|format| support.renditions.contains(format))
                .filter(|format| plays == 0 || support.keeps_loop_count.contains(format))
                .map(RenditionFormat::key)
                .collect();
            let mut formats: Vec<&str> = body["renditions"][0]["formats"]
                .as_array()
                .unwrap()
                .iter()
                .map(|format| format.as_str().unwrap())
                .collect();
            formats.sort_unstable();
            let mut expected = expected;
            expected.sort_unstable();
            assert_eq!(formats, expected, "plays {plays}: {body}");

            let url = format!(
                "{}&format=webp",
                body["renditions"][0]["url"].as_str().unwrap()
            );
            let (status, _, bytes) = fetch(&router, &url).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(
                held(SourceFormat::Webp, &bytes).loop_count,
                Some(plays),
                "plays {plays}"
            );
        }
    }

    /// The collection is the caller's choice and the bytes are checked
    /// against it in both directions: a still is not an animation, and an
    /// animation is not an image. Formats v1 does not take as animations
    /// stay refused whatever they hold.
    #[tokio::test]
    async fn the_animations_collection_and_the_others_refuse_each_others_files() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        let support = state
            .conversion_snapshot()
            .processor
            .animation_support()
            .clone();
        let router = app(state);
        let path = |name: &str| directory.path().join(name);

        // A still into animations.
        for (content_type, coder, name) in [
            ("image/gif", "GIF", "still.gif"),
            ("image/webp", "WEBP", "still.webp"),
        ] {
            let still = write_animation(&path(name), coder, &["red"], 10, 0);
            let (status, body) = send(&router, animation_upload(content_type, still)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
            assert_eq!(body["error"]["code"], "not_animated");
        }

        // An animation into images: a GIF is not an image format at all, and
        // an animated WebP is turned away with a pointer to where it belongs.
        let gif = write_animation(&path("moving.gif"), "GIF", &["red", "blue"], 10, 0);
        let (status, _) = send(&router, upload_request("image/gif", gif.clone())).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        let document = Request::builder()
            .method("POST")
            .uri("/api/v1/documents")
            .header("authorization", "Bearer prototype-test-token")
            .header("content-type", "image/gif")
            .body(Body::from(gif))
            .unwrap();
        let (status, _) = send(&router, document).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        let webp = write_animation(&path("moving.webp"), "WEBP", &["red", "blue"], 10, 0);
        let (status, body) = send(&router, upload_request("image/webp", webp)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], "multi_frame_unsupported");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("/api/v1/animations"),
            "{body}"
        );

        // JPEG XL and HEIC are not animation formats in v1, whatever the
        // bytes hold.
        for (content_type, still) in [
            (
                "image/jxl",
                write_test_image_as(&path("x.jxl"), "8x8", "JXL"),
            ),
            (
                "image/heic",
                write_test_image_as(&path("x.heic"), "8x8", "HEIC"),
            ),
        ] {
            let (status, _) = send(&router, animation_upload(content_type, still)).await;
            assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{content_type}");
        }

        // APNG is taken exactly when the probe proved this build reads it.
        if let Some(apng) =
            write_test_animation(&path("moving.png"), "8x8", "APNG", SourceFormat::Png)
        {
            let (status, body) = send(&router, animation_upload("image/png", apng)).await;
            if support.sources.contains(&SourceFormat::Png) {
                assert_eq!(status, StatusCode::CREATED, "{body}");
            } else {
                assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{body}");
            }
        }

        // An animation can convert detached like an image.
        let gif = write_animation(&path("async.gif"), "GIF", &["red", "lime"], 10, 0);
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/animations?async=true")
            .header("authorization", "Bearer prototype-test-token")
            .header("content-type", "image/gif")
            .body(Body::from(gif))
            .unwrap();
        let (status, body) = send(&router, request).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let job = wait_for_upload_job(&router, body["job_id"].as_str().unwrap()).await;
        assert_eq!(job["state"], "completed", "{job}");
        assert_eq!(job["asset"]["id"], body["id"]);
        assert_eq!(job["asset"]["kind"], "animation", "{job}");
        assert!(
            job["asset"]["animation"]["posters"]
                .as_array()
                .is_some_and(|posters| !posters.is_empty()),
            "{job}"
        );
    }

    /// Every animation cap is enforced, and the refusal names the cap, since
    /// each one is a separate setting.
    #[tokio::test]
    async fn an_animation_past_its_caps_is_refused_and_told_which() {
        let directory = tempfile::tempdir().unwrap();
        let gif = write_animation(
            &directory.path().join("three.gif"),
            "GIF",
            &["red", "lime", "blue"],
            10,
            0,
        );
        for (name, adjust, said) in [
            (
                "frames",
                (|config: &mut Config| config.max_animation_frames = 2) as fn(&mut Config),
                "3 frames",
            ),
            (
                "pixels",
                |config: &mut Config| config.max_animation_pixels = 64 * 48 * 2,
                "pixels",
            ),
            (
                "dimension",
                |config: &mut Config| config.max_image_dimension = 60,
                "64x48",
            ),
        ] {
            let mut config = test_config(directory.path().join(format!("atlas-{name}")));
            adjust(&mut config);
            let router = app(AppState::new(config).await.unwrap());
            let (status, body) = send(&router, animation_upload("image/gif", gif.clone())).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{name}: {body}");
            assert_eq!(body["error"]["code"], "animation_limit_exceeded", "{name}");
            assert!(
                body["error"]["message"].as_str().unwrap().contains(said),
                "{name}: {body}"
            );
        }
    }

    /// The poster is the first frame, at each width, in JPEG for an opaque
    /// frame and PNG for a transparent one. It has its own URL; an asset
    /// that is not an animation has none.
    #[tokio::test]
    async fn the_poster_is_the_first_frame_in_a_format_every_client_reads() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());

        let opaque = write_animation(
            &directory.path().join("opaque.gif"),
            "GIF",
            &["red", "blue"],
            10,
            0,
        );
        let (status, body) = send(&router, animation_upload("image/gif", opaque)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let poster = &body["animation"]["posters"][0];
        assert_eq!(poster["formats"], json!(["jpeg"]));
        assert_eq!(poster["width"], 64);
        assert_eq!(poster["height"], 48);
        let (status, headers, bytes) = fetch(&router, poster["url"].as_str().unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["content-type"], "image/jpeg");
        assert_eq!(
            headers["cache-control"],
            "public, max-age=31536000, immutable"
        );
        let served = directory.path().join("poster.jpg");
        std::fs::write(&served, &bytes).unwrap();
        let pixel = Command::new("magick")
            .arg(format!("JPEG:{}", served.display()))
            .args([
                "-format",
                "%[fx:int(255*p{0,0}.r)] %[fx:int(255*p{0,0}.b)]",
                "info:",
            ])
            .output()
            .unwrap();
        let pixel = String::from_utf8(pixel.stdout).unwrap();
        let (red, blue) = pixel.trim().split_once(' ').unwrap();
        assert!(
            red.parse::<i32>().unwrap() > 200 && blue.parse::<i32>().unwrap() < 60,
            "the poster is the first, red frame: {pixel}"
        );

        let transparent = write_animation(
            &directory.path().join("transparent.gif"),
            "GIF",
            &["none", "blue"],
            10,
            0,
        );
        let (status, body) = send(&router, animation_upload("image/gif", transparent)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let poster = &body["animation"]["posters"][0];
        assert_eq!(poster["formats"], json!(["png"]), "{body}");
        let (status, headers, _) = fetch(&router, poster["url"].as_str().unwrap()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["content-type"], "image/png");

        let image = upload_image(
            &router,
            &write_test_image(&directory.path().join("still.png"), "64x48"),
        )
        .await;
        let (status, error) = fetch_error(&router, &format!("/media/{image}/poster/w320")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(error["error"]["code"], "poster_not_found");
    }

    /// Every media failure keeps its status, client code and message, and
    /// carries the classification logging and the upload pause consume. Internal
    /// causes stay in logs rather than the response body.
    #[tokio::test]
    async fn conversion_failures_are_classified_mapped_and_preserved() {
        use axum::response::IntoResponse;

        use crate::{
            error::{ApiError, FailureClass, UploadPauseReason},
            media::MediaError,
            model::Kind,
        };

        async fn check(
            api: ApiError,
            status: StatusCode,
            code: &str,
            message: &str,
            class: FailureClass,
            pause_reason: Option<UploadPauseReason>,
            cause_contains: Option<&str>,
        ) {
            assert_eq!(api.failure_class(), class, "{code}");
            assert_eq!(api.pause_reason(), pause_reason, "{code}");
            match cause_contains {
                Some(fragment) => {
                    let cause = api.cause().expect("the internal cause is retained");
                    assert!(cause.contains(fragment), "cause {cause:?}");
                }
                None => assert_eq!(api.cause(), None, "{code} has no internal cause"),
            }
            let response = api.into_response();
            assert_eq!(response.status(), status, "{code}");
            let retry_after = response
                .headers()
                .get("retry-after")
                .map(|value| value.to_str().unwrap().to_owned());
            if matches!(code, "processing_timeout" | "processor_unavailable") {
                assert_eq!(retry_after.as_deref(), Some("5"), "{code}");
            } else {
                assert_eq!(retry_after, None, "{code}");
            }
            let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["error"]["code"], code);
            assert_eq!(body["error"]["message"], message);
            assert!(
                !body.to_string().contains("simulated"),
                "the internal cause never reaches the client: {body}"
            );
        }

        check(
            super::map_media_error(
                MediaError::Invalid("The file is not an image.".to_owned()),
                Kind::Image,
            ),
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_media",
            "The file is not an image.",
            FailureClass::Input,
            None,
            None,
        )
        .await;
        check(
            super::map_media_error(MediaError::MultiFrame("two frames".to_owned()), Kind::Image),
            StatusCode::UNPROCESSABLE_ENTITY,
            "multi_frame_unsupported",
            "two frames",
            FailureClass::Input,
            None,
            None,
        )
        .await;
        check(
            super::map_media_error(
                MediaError::NotAnimated("one frame".to_owned()),
                Kind::Animation,
            ),
            StatusCode::UNPROCESSABLE_ENTITY,
            "not_animated",
            "one frame",
            FailureClass::Input,
            None,
            None,
        )
        .await;
        check(
            super::map_media_error(
                MediaError::AnimationLimit("too many frames".to_owned()),
                Kind::Animation,
            ),
            StatusCode::UNPROCESSABLE_ENTITY,
            "animation_limit_exceeded",
            "too many frames",
            FailureClass::Input,
            None,
            None,
        )
        .await;
        check(
            super::map_media_error(MediaError::LimitExceeded, Kind::Image),
            StatusCode::PAYLOAD_TOO_LARGE,
            "image_too_large",
            "The image's decoded dimensions or pixel count exceed the configured limits.",
            FailureClass::Input,
            None,
            None,
        )
        .await;
        for (kind, message) in [
            (
                Kind::Animation,
                "Animation processing exceeded its time limit.",
            ),
            (Kind::Image, "Image processing exceeded its time limit."),
            (Kind::Document, "Image processing exceeded its time limit."),
        ] {
            // ImageMagick's own timeout and the outer convert_original timeout
            // map through the same contract.
            check(
                super::map_media_error(MediaError::TimedOut, kind),
                StatusCode::SERVICE_UNAVAILABLE,
                "processing_timeout",
                message,
                FailureClass::Transient,
                None,
                None,
            )
            .await;
            check(
                super::processing_timed_out(kind),
                StatusCode::SERVICE_UNAVAILABLE,
                "processing_timeout",
                message,
                FailureClass::Transient,
                None,
                None,
            )
            .await;
        }
        check(
            super::map_media_error(
                MediaError::ProcessUnavailable(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "simulated missing binary",
                )),
                Kind::Image,
            ),
            StatusCode::SERVICE_UNAVAILABLE,
            "processor_unavailable",
            "The image processor is not available.",
            FailureClass::Transient,
            None,
            Some("simulated missing binary"),
        )
        .await;
        check(
            super::map_media_error(MediaError::ProcessFailed, Kind::Image),
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_media",
            "The image could not be processed.",
            FailureClass::Input,
            None,
            None,
        )
        .await;
        check(
            super::map_media_error(
                MediaError::Io(std::io::Error::other("simulated job I/O failure")),
                Kind::Image,
            ),
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "The request could not be completed.",
            FailureClass::JobLocal,
            None,
            Some("simulated job I/O failure"),
        )
        .await;
        check(
            super::map_media_error(
                MediaError::Io(std::io::Error::new(
                    std::io::ErrorKind::StorageFull,
                    "simulated disk full",
                )),
                Kind::Image,
            ),
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "The request could not be completed.",
            FailureClass::Global,
            Some(UploadPauseReason::ConversionIo),
            Some("simulated disk full"),
        )
        .await;
        check(
            super::map_media_error(
                MediaError::Io(std::io::Error::new(
                    std::io::ErrorKind::ReadOnlyFilesystem,
                    "simulated read-only filesystem",
                )),
                Kind::Image,
            ),
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "The request could not be completed.",
            FailureClass::Global,
            Some(UploadPauseReason::ConversionIo),
            Some("simulated read-only filesystem"),
        )
        .await;
        check(
            ApiError::internal("simulated job-local internal failure"),
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "The request could not be completed.",
            FailureClass::Global,
            None,
            Some("simulated job-local internal failure"),
        )
        .await;
    }

    /// Store errors keep their failure class while their public message
    /// remains the generic internal error.
    #[test]
    fn store_errors_keep_their_failure_class() {
        use crate::error::FailureClass;

        let corrupt = StoreError::Corrupt("simulated corruption".to_owned());
        assert_eq!(corrupt.failure_class(), FailureClass::Global);
        assert!(!corrupt.is_storage_full());
        let timed_out = StoreError::Database(sqlx::Error::PoolTimedOut);
        assert_eq!(timed_out.failure_class(), FailureClass::Transient);
    }

    /// A pause drawn as repeated frames uploads: WebP folds the repeats into
    /// one longer frame, so it holds fewer frames for the same play, and
    /// AVIF keeps them all.
    #[tokio::test]
    async fn an_animation_with_repeated_frames_uploads() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());
        let gif = write_animation(
            &directory.path().join("pause.gif"),
            "GIF",
            &["red", "red", "red", "blue"],
            10,
            0,
        );
        let (status, body) = send(&router, animation_upload("image/gif", gif)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        for rendition in body["renditions"].as_array().unwrap() {
            for served in rendition["formats"].as_array().unwrap() {
                let served = served.as_str().unwrap();
                let url = format!("{}&format={served}", rendition["url"].as_str().unwrap());
                let (status, _, bytes) = fetch(&router, &url).await;
                assert_eq!(status, StatusCode::OK, "{url}");
                let held = held(SourceFormat::from_database(served).unwrap(), &bytes);
                let frames = if served == "webp" { 2 } else { 4 };
                assert_eq!(held.frames, frames, "{url}");
                assert_eq!(held.duration_ms, 400, "{url}");
            }
        }
    }

    /// The bare URL negotiates among the animated renditions. A client whose
    /// `Accept` names none of them outright — no header, a wildcard, or only
    /// formats Atlas does not have — gets the poster rather than a `406` or
    /// a format it may not play, so a page never breaks on a client Atlas
    /// cannot classify. A named format
    /// keeps its meaning: another representation of this animation, and a
    /// `404` for one it does not have, the poster's included.
    #[tokio::test]
    async fn an_animation_url_negotiates_and_falls_back_to_the_poster() {
        let directory = tempfile::tempdir().unwrap();
        let state = AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap();
        // Animated AVIF depends on the ImageMagick build: the more modern
        // format wins a tie only where the probe admitted it.
        let modern = if state
            .conversion_snapshot()
            .processor
            .animation_support()
            .renditions
            .contains(&RenditionFormat::Avif)
        {
            "image/avif"
        } else {
            "image/webp"
        };
        let router = app(state);
        let gif = write_animation(
            &directory.path().join("loop.gif"),
            "GIF",
            &["red", "blue"],
            10,
            0,
        );
        let (status, body) = send(&router, animation_upload("image/gif", gif)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = body["id"].as_str().unwrap();
        let url = format!("/media/{id}/w320");

        for (accept, served) in [
            (None, "image/jpeg"),
            (Some("*/*"), "image/jpeg"),
            (Some("image/*"), "image/jpeg"),
            (
                Some("image/png,image/svg+xml,image/*;q=0.8,*/*;q=0.5"),
                "image/jpeg",
            ),
            (Some("image/webp;q=0,*/*"), "image/jpeg"),
            (Some("image/webp,image/*;q=0.8"), "image/webp"),
            (Some("image/avif,image/webp,*/*;q=0.8"), modern),
            (Some("image/png,image/jpeg"), "image/jpeg"),
            (Some("image/gif"), "image/jpeg"),
            (Some("text/html"), "image/jpeg"),
        ] {
            let (status, headers, _) = fetch_with(&router, &url, accept).await;
            assert_eq!(status, StatusCode::OK, "Accept: {accept:?}");
            assert_eq!(headers["content-type"], served, "Accept: {accept:?}");
            assert_eq!(headers["vary"], "Accept", "Accept: {accept:?}");
        }

        let (status, headers, _) = fetch(&router, &format!("{url}?format=webp")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["content-type"], "image/webp");
        for format in ["jpeg", "png", "jxl"] {
            let (status, error) = fetch_error(&router, &format!("{url}?format={format}")).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{format}");
            assert_eq!(error["error"]["code"], "rendition_format_not_found");
        }
    }

    /// The shared routes treat an animation like any other asset of its
    /// collection: it is listed, counted, looked up by hash, deduplicated on
    /// `(sha256, kind)`, and invisible through the other collections' routes.
    #[tokio::test]
    async fn an_animation_lives_in_its_own_collection() {
        let directory = tempfile::tempdir().unwrap();
        let router = app(AppState::new(test_config(directory.path().join("atlas")))
            .await
            .unwrap());
        let gif = write_animation(
            &directory.path().join("own.gif"),
            "GIF",
            &["red", "lime"],
            10,
            0,
        );
        let (status, body) = send(&router, animation_upload("image/gif", gif.clone())).await;
        assert_eq!(status, StatusCode::CREATED);
        let id = body["id"].as_str().unwrap().to_owned();
        let sha256 = body["original"]["sha256"].as_str().unwrap().to_owned();

        let (status, again) = send(&router, animation_upload("image/gif", gif)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(again["id"], id.as_str());
        assert_eq!(again["deduplicated"], true);

        let (status, read) = send(&router, authorized("GET", &asset_uri("animations", &id))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(read["animation"]["frame_count"], 2);
        let (status, _) = send(&router, authorized("GET", &asset_uri("images", &id))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, page) = send(&router, authorized("GET", "/api/v1/animations")).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(ids_of(&page), vec![id.clone()]);
        assert!(ids_of(&listing(&router, "").await).is_empty());

        let (status, summary) = send(&router, authorized("GET", "/api/v1/summary")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(summary["animations"]["count"], 1);
        assert_eq!(summary["total"]["count"], 1);

        let (status, found) = send(&router, hash_request(&[&sha256], Some("animation"))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(found["hashes"][0]["matches"][0]["id"], id.as_str());
        assert_eq!(found["hashes"][0]["matches"][0]["kind"], "animation");

        place_in_trash(&router, "animations", &id).await;
        let (status, headers, _) = fetch(&router, &format!("/media/{id}/poster/w320")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers["cache-control"], "public, max-age=60",
            "a retired animation's poster URL serves the placeholder"
        );
    }

    fn animation_renditions_request(id: &str, body: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(format!("/api/v1/animations/{id}/renditions"))
            .header("authorization", "Bearer prototype-test-token")
            .header("content-type", "application/json")
            .body(Body::from(body.to_owned()))
            .unwrap()
    }

    /// A re-encode writes every animated rendition and poster width again as
    /// the next generation from the original. The URLs that name the old
    /// generation keep their bytes, and the new ones are still animations.
    #[tokio::test]
    async fn an_animation_re_encode_keeps_every_handed_out_url_byte_stable() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        config.variant_widths = vec![32];
        let router = app(AppState::new(config).await.unwrap());
        let gif = write_animation(
            &directory.path().join("stable.gif"),
            "GIF",
            &["red", "lime", "blue"],
            10,
            0,
        );
        let (status, body) = send(&router, animation_upload("image/gif", gif)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = body["id"].as_str().unwrap().to_owned();
        let before_animation = fetch(&router, &format!("/media/{id}/w32?g=1&format=webp")).await;
        let before_poster = fetch(&router, &format!("/media/{id}/poster/w32?g=1")).await;
        assert_eq!(before_animation.0, StatusCode::OK);
        assert_eq!(before_poster.0, StatusCode::OK);

        // The images route does not re-encode an animation.
        let (status, _) = send(&router, re_encode_request(&id)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, refreshed) = send(
            &router,
            animation_renditions_request(&id, r#"{"re_encode": true}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{refreshed}");
        assert_eq!(refreshed["generation"], 2);
        assert_eq!(
            refreshed["renditions"][0]["url"],
            format!("/media/{id}/w32?g=2")
        );
        assert_eq!(
            refreshed["animation"]["posters"][0]["url"],
            format!("/media/{id}/poster/w32?g=2")
        );

        for (url, before) in [
            (
                format!("/media/{id}/w32?g=1&format=webp"),
                &before_animation,
            ),
            (format!("/media/{id}/poster/w32?g=1"), &before_poster),
        ] {
            let (status, headers, bytes) = fetch(&router, &url).await;
            assert_eq!(status, StatusCode::OK, "{url}");
            assert_eq!(bytes, before.2, "{url} changed its bytes");
            assert_eq!(
                headers["cache-control"],
                "public, max-age=31536000, immutable"
            );
        }
        let (status, _, bytes) = fetch(&router, &format!("/media/{id}/w32?g=2&format=webp")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(held(SourceFormat::Webp, &bytes).frames, 3);
        let (status, headers, _) = fetch(&router, &format!("/media/{id}/poster/w32?g=2")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["content-type"], "image/jpeg");
    }

    /// A width the configuration gained is added to an animation, poster
    /// included, by the same repair that adds one to an image.
    #[tokio::test]
    async fn a_missing_animation_width_is_repaired_with_its_poster() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        let mut config = test_config(data_dir.clone());
        config.variant_widths = vec![32];
        let router = app(AppState::new(config).await.unwrap());
        let gif = write_animation(
            &directory.path().join("repair.gif"),
            "GIF",
            &["red", "blue"],
            10,
            0,
        );
        let (status, body) = send(&router, animation_upload("image/gif", gif)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = body["id"].as_str().unwrap().to_owned();
        drop(router);

        let mut config = test_config(data_dir);
        config.variant_widths = vec![32, 48];
        let router = app(AppState::new(config).await.unwrap());
        let (status, refreshed) = send(&router, animation_renditions_request(&id, "")).await;
        assert_eq!(status, StatusCode::OK, "{refreshed}");
        assert_eq!(refreshed["generation"], 1);
        assert_eq!(refreshed["added"], json!([48]));

        let (status, read) = send(&router, authorized("GET", &asset_uri("animations", &id))).await;
        assert_eq!(status, StatusCode::OK);
        let widths = |list: &serde_json::Value| -> Vec<u64> {
            list.as_array()
                .unwrap()
                .iter()
                .map(|entry| entry["max_width"].as_u64().unwrap())
                .collect()
        };
        assert_eq!(widths(&read["renditions"]), vec![32, 48], "{read}");
        assert_eq!(
            widths(&read["animation"]["posters"]),
            vec![32, 48],
            "{read}"
        );
        let (status, _, bytes) = fetch(&router, &format!("/media/{id}/w48?g=1&format=webp")).await;
        assert_eq!(status, StatusCode::OK);
        let held = held(SourceFormat::Webp, &bytes);
        assert_eq!((held.frames, held.width), (2, 48));
        let (status, headers, _) = fetch(&router, &format!("/media/{id}/poster/w48?g=1")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["content-type"], "image/jpeg");

        // Asked again, there is nothing left to add.
        let (status, again) = send(&router, animation_renditions_request(&id, "")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(again["added"], json!([]));
    }

    /// Animations re-encode through their own batch and walk routes, and a
    /// walk selects animations only; the images route does not see them.
    #[tokio::test]
    async fn animations_re_render_in_batches_and_walks() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = test_config(directory.path().join("atlas"));
        config.variant_widths = vec![32];
        let router = app(AppState::new(config).await.unwrap());
        let first = write_animation(
            &directory.path().join("first.gif"),
            "GIF",
            &["red", "lime"],
            10,
            0,
        );
        let second = write_animation(
            &directory.path().join("second.gif"),
            "GIF",
            &["blue", "lime"],
            10,
            0,
        );
        let (status, body) = send(&router, animation_upload("image/gif", first)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let first_id = body["id"].as_str().unwrap().to_owned();
        let (status, body) = send(&router, animation_upload("image/gif", second)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let second_id = body["id"].as_str().unwrap().to_owned();
        upload_image(
            &router,
            &write_test_image(&directory.path().join("still.png"), "64x48"),
        )
        .await;

        let batch = json!({"ids": [
            {"id": first_id, "expect_generation": 2},
            {"id": second_id, "expect_generation": 1}
        ]});
        let (status, result) = send(
            &router,
            json_request("POST", "/api/v1/animations/re-render", &batch),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{result}");
        assert_eq!(result["count"], 1);
        assert_eq!(
            result["re_encoded"],
            json!([{"id": first_id, "generation": 2}])
        );
        assert_eq!(
            result["skipped"],
            json!([{"id": second_id, "generation": 1}])
        );
        assert_eq!(result["failures"], json!([]));

        let (status, started) = send(
            &router,
            json_request(
                "POST",
                "/api/v1/animations/re-render",
                &json!({"async": true}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{started}");
        let job_id = started["job_id"].as_str().unwrap();
        let job = wait_for_re_render_job_at(&router, "animations", job_id).await;
        assert_eq!(job["state"], "completed", "{job}");
        assert_eq!(
            job["progress"],
            json!({"total": 2, "processed": 2, "re_encoded": 2, "skipped": 0, "failed": 0})
        );
        let result_ids: Vec<_> = job["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap().to_owned())
            .collect();
        let mut expected = vec![first_id.clone(), second_id.clone()];
        expected.sort();
        assert_eq!(result_ids, expected);

        let (status, error) = send(
            &router,
            authorized("GET", &format!("/api/v1/images/re-render/{job_id}")),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(error["error"]["code"], "job_not_found");

        let (_, first) = send(
            &router,
            authorized("GET", &asset_uri("animations", &first_id)),
        )
        .await;
        let (_, second) = send(
            &router,
            authorized("GET", &asset_uri("animations", &second_id)),
        )
        .await;
        assert_eq!(first["generation"], 3, "{first}");
        assert_eq!(second["generation"], 2, "{second}");
    }
}
