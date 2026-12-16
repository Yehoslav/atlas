export type AssetKind = "image" | "document" | "animation";
export type ConvertibleKind = "image" | "animation";
export type AssetStateName = "active" | "deleted" | "purged" | "missing";
export type RenditionFormat = "jxl" | "avif" | "webp" | "jpeg" | "png";
export type BulkAction = "pin" | "unpin" | "delete" | "restore";
export type AssetErrorCode = "asset_changed" | "asset_not_found" | "asset_purged" | "asset_retired" | "data_too_large" | "duplicate_id" | "empty_upload" | "insufficient_storage" | "unreadable_asset";
export type JobErrorCode = "async_not_supported" | "backup_in_progress" | "backup_not_found" | "backup_schema_too_new" | "conflicting_prune_modes" | "conflicting_re_render_modes" | "current_generation" | "job_not_cancellable" | "job_not_found" | "job_queue_full" | "limit_in_async_mode" | "restore_busy" | "restore_dropped_upload" | "restore_in_progress" | "restore_not_found";
export type InvalidRequestErrorCode = "environment_override" | "internal_error" | "invalid_asset_id" | "invalid_asset_ids" | "invalid_backup" | "invalid_content_length" | "invalid_cursor" | "invalid_filename" | "invalid_format" | "invalid_generation" | "invalid_kind" | "invalid_limit" | "invalid_media" | "invalid_mime" | "invalid_order" | "invalid_query" | "invalid_request_body" | "invalid_settings" | "invalid_sha256" | "invalid_sort" | "invalid_state" | "invalid_target" | "invalid_token_expiry" | "invalid_token_name" | "invalid_widths" | "last_permanent_token" | "last_token" | "permanent_token_required" | "token_limit" | "token_not_found";
export type MediaApiErrorCode = "animation_limit_exceeded" | "image_too_large" | "multi_frame_unsupported" | "not_acceptable" | "not_animated" | "poster_not_found" | "processing_timeout" | "processor_unavailable" | "rendition_format_not_found" | "rendition_not_found" | "generation_not_found" | "generation_pruned" | "rendition_pruned" | "too_many_hashes" | "too_many_ids" | "unauthorized" | "unknown_action" | "unknown_asset";
export type TransportErrorCode = "api_not_exposed" | "upload_processing_paused" | "upload_capacity" | "upload_queue_full" | "upload_too_large" | "unsupported_media_type" | "network_error" | "invalid_response" | "missing_token";
export type KnownAtlasErrorCode = AssetErrorCode | JobErrorCode | InvalidRequestErrorCode | MediaApiErrorCode | TransportErrorCode;
export type AtlasErrorCode = KnownAtlasErrorCode | (string & {});
export type ErrorDetail = {
    code: AtlasErrorCode;
    message: string;
    details?: Record<string, unknown> | undefined;
};
export type ErrorEnvelope = {
    error: ErrorDetail;
};
export type HealthResponse = {
    status: "ok";
};
export type OpenApiInfo = {
    title: string;
    version?: string | undefined;
    description?: string | undefined;
};
export type OpenApiDocument = Record<string, unknown> & {
    openapi: string;
    info: OpenApiInfo;
    paths: Record<string, Record<string, Record<string, unknown>>>;
    components?: Record<string, unknown>;
    tags?: Record<string, unknown>[];
    servers?: Record<string, unknown>[];
};
export type ReadyResponse = {
    ok: boolean;
    version: string;
    api: number;
    rendition_widths?: number[] | undefined;
    formats?: string[] | undefined;
    writable?: boolean | undefined;
    free_bytes?: number | undefined;
    reason?: string | undefined;
};
export type Original = {
    url: string;
    filename?: string | null | undefined;
    content_type: string;
    bytes: number;
    sha256: string;
    width: number | null;
    height: number | null;
};
export type Rendition = {
    max_width: number;
    width: number;
    height: number;
    url: string;
    formats: RenditionFormat[];
    bytes?: Partial<Record<RenditionFormat, number>> | undefined;
};
export type Animation = {
    frame_count: number | null;
    duration_ms: number | null;
    posters: Rendition[];
};
export type Asset = {
    id: string;
    deduplicated?: boolean | undefined;
    data?: string | undefined;
    created_at: number;
    kind: AssetKind;
    state: Exclude<AssetStateName, "missing">;
    deleted_at: number | null;
    purged_at: number | null;
    pinned: boolean;
    generation: number;
    original: Original;
    renditions: Rendition[];
    /**
     * Present only for an animation.
     */
    animation?: Animation | undefined;
};
export type UploadAccepted = {
    id: string;
    job_id: string;
};
export type FormatsResponse = {
    images: AcceptedFormats;
    documents: AcceptedFormats;
    animations: AcceptedFormats;
};
export type AcceptedFormats = {
    formats: string[];
    media_types: string[];
    groups: string[];
    generates_renditions: boolean;
};
export type SummaryCollection = {
    count: number;
    bytes: number;
};
export type JobStateCounts = {
    queued: number;
    running: number;
    completed: number;
    failed: number;
    cancelled: number;
};
export type JobSummary = {
    job_id: string;
    kind: JobKind;
    state: JobState;
    created_at: number;
    updated_at: number;
    error: ErrorDetail | null;
};
export type JobListOptions = {
    kind?: JobKind | undefined;
    state?: JobState | undefined;
    limit?: number | undefined;
    offset?: number | undefined;
};
export type JobListResponse = {
    jobs: JobSummary[];
    total: number;
    limit: number;
    offset: number;
};
export type SummaryResponse = {
    images: SummaryCollection;
    documents: SummaryCollection;
    animations: SummaryCollection;
    total: SummaryCollection;
    rendition_widths: number[];
    data_dir_free_bytes: number | null;
    data_dir_total_bytes: number | null;
    min_free_bytes: number;
    jobs: {
        upload: JobStateCounts;
        re_render: JobStateCounts;
        prune: JobStateCounts;
        stale: number;
        stale_after_secs: number;
        upload_paused: UploadPaused | null;
    };
};
export type SettingsValues = {
    max_image_bytes: number;
    max_document_bytes: number;
    max_video_bytes: number;
    max_consumer_data_bytes: number;
    backup_upload_max_bytes: number;
    min_free_bytes: number;
    max_image_pixels: number;
    max_image_dimension: number;
    variant_widths: number[];
    rendition_formats: RenditionFormat[];
    magick_timeout_secs: number;
    image_processing_timeout_secs: number;
    max_animation_frames: number;
    max_animation_pixels: number;
    animation_processing_timeout_secs: number;
    conversion_concurrency: number;
    trash_retention_days: number;
};
export type SettingsResponse = {
    settings: SettingsValues;
    managed: string[];
    environment_overrides: string[];
};
export type SettingsPatch = {
    max_image_bytes?: number | undefined;
    max_document_bytes?: number | undefined;
    max_video_bytes?: number | undefined;
    max_consumer_data_bytes?: number | undefined;
    backup_upload_max_bytes?: number | undefined;
    min_free_bytes?: number | undefined;
    max_image_pixels?: number | undefined;
    max_image_dimension?: number | undefined;
    variant_widths?: number[] | undefined;
    rendition_formats?: RenditionFormat[] | undefined;
    magick_timeout_secs?: number | undefined;
    image_processing_timeout_secs?: number | undefined;
    max_animation_frames?: number | undefined;
    max_animation_pixels?: number | undefined;
    animation_processing_timeout_secs?: number | undefined;
    conversion_concurrency?: number | undefined;
    trash_retention_days?: number | undefined;
};
export type CreateTokenOptions = {
    name?: string | undefined;
    expiresInDays?: number | undefined;
};
export type CreatedToken = {
    id: string;
    token: string;
    name: string | null;
    created_at: number;
    expires_at: number | null;
};
export type TokenInfo = {
    id: string;
    name: string | null;
    created_at: number;
    last_used_at: number | null;
    expires_at: number | null;
    revoked_at: number | null;
    active: boolean;
};
export type TokenListResponse = {
    tokens: TokenInfo[];
};
export type AssetState = {
    id: string;
    state: AssetStateName;
    pinned: boolean;
    kind?: AssetKind | null | undefined;
};
export type StateResponse = {
    assets: AssetState[];
};
export type HashMatch = {
    id: string;
    kind: AssetKind;
    state: Exclude<AssetStateName, "missing">;
};
export type HashEntry = {
    sha256: string;
    matches: HashMatch[];
    error?: ErrorDetail | undefined;
};
export type ByHashResponse = {
    hashes: HashEntry[];
};
export type ActionResult = {
    id: string;
    status: "deleted" | "restored" | "pinned" | "unpinned" | "error";
    error: string | null;
};
export type ActionsResponse = {
    results: ActionResult[];
};
export type ListResponse = {
    assets: Asset[];
    total: number;
    limit: number;
    offset: number;
};
export type TrashEntry = {
    id: string;
    kind: AssetKind;
    state: Exclude<AssetStateName, "missing">;
    created_at: number;
    deleted_at: number | null;
    purged_at: number | null;
    pinned: boolean;
    bytes: number;
    content_type: string;
    width: number | null;
    height: number | null;
};
export type TrashResponse = {
    assets: TrashEntry[];
    total: number;
    limit: number;
    offset: number;
};
export type JobKind = "upload" | "re-render" | "prune";
export type JobState = "queued" | "running" | "completed" | "failed" | "cancelled";
export type UploadPauseReason = "storage_full" | "store_unavailable" | "processor_unavailable" | "conversion_io";
export type UploadPaused = {
    reason: UploadPauseReason;
};
export type UploadJob = {
    job_id: string;
    kind: "upload";
    id: string;
    state: JobState;
    created_at: number;
    updated_at: number;
    error: ErrorDetail | null;
    asset: Asset | null;
};
export type SrcsetEntry = {
    width: number;
    url: string;
};
export type RenditionRefresh = {
    id: string;
    generation: number;
    widths: number[];
    added: number[];
    renditions: Rendition[];
    /**
     * Present for an animation.
     */
    animation?: Animation | undefined;
};
export type ReRenderItem = {
    id: string;
    expectGeneration?: number | undefined;
};
export type ReRenderOptions = {
    /**
     * Collection to re-render; defaults to "image".
     */
    kind?: ConvertibleKind | undefined;
    ids?: ReRenderItem[] | undefined;
    limit?: number | undefined;
    after?: string | undefined;
};
export type ReRenderResult = {
    count: number;
    re_encoded: {
        id: string;
        generation: number;
    }[];
    skipped: {
        id: string;
        generation: number;
    }[];
    failures: {
        id: string;
        error: ErrorDetail;
    }[];
    next: string | null;
    remaining: number;
};
export type ReRenderStarted = {
    job_id: string;
    next: string | null;
};
export type ReRenderJob = {
    job_id: string;
    kind: "re-render";
    state: JobState;
    created_at: number;
    updated_at: number;
    error: ErrorDetail | null;
    progress: {
        total: number;
        processed: number;
        re_encoded: number;
        skipped: number;
        failed: number;
    };
    results: {
        id: string;
        outcome: "pending" | "re_encoded" | "skipped" | "failed";
        generation?: number;
        error?: ErrorDetail;
    }[];
};
export type PruneOptions = {
    /**
     * Collection to prune; defaults to "image".
     */
    kind?: ConvertibleKind | undefined;
    ids?: string[] | undefined;
    after?: string | undefined;
    limit?: number | undefined;
    generations?: number[] | undefined;
    pruneUnconfiguredFormats?: boolean | undefined;
};
export type PruneResult = {
    id: string;
    outcome: "would_prune" | "pruned" | "unchanged" | "skipped" | "failed" | "pending";
    generations: number[];
    formats: {
        generation: number;
        format: string;
    }[];
    kept: {
        generation: number;
        max_width: number;
        format: string;
    }[];
    skipped_generations: {
        generation: number;
        reason: "already_pruned" | "not_found";
    }[];
    files: number;
    bytes: number;
    error: ErrorDetail | null;
};
export type PruneDryRun = {
    dry_run: true;
    files: number;
    bytes: number;
    results: PruneResult[];
    next: string | null;
    remaining: number;
};
export type PruneStarted = {
    job_id: string;
    next: string | null;
};
export type PruneJob = {
    job_id: string;
    kind: "prune";
    state: JobState;
    created_at: number;
    updated_at: number;
    error: ErrorDetail | null;
    generations: number[];
    prune_unconfigured_formats: boolean;
    progress: {
        total: number;
        processed: number;
        pruned: number;
        unchanged: number;
        skipped: number;
        failed: number;
        files: number;
        bytes: number;
    };
    results: PruneResult[];
};
export type BackupCounts = {
    assets: number;
    renditions: number;
    superseded_renditions: number;
};
export type InstanceFacts = {
    id_length: number;
    rendition_widths: number[];
    accepted_formats: string[];
};
export type BackupManifest = {
    format_version: number;
    created_at: number;
    schema_version: number;
    counts: BackupCounts;
    database_sha256: string;
    instance: InstanceFacts;
    shallow: boolean;
};
export type BackupInfo = {
    id: string;
    bytes: number;
    created_at: number;
};
export type BackupsResponse = {
    backups: BackupInfo[];
};
export type CreatedBackup = {
    id: string;
    bytes: number;
    created_at: number;
    manifest: BackupManifest;
};
export type RestoreReport = {
    upload_id: string;
    created_at: number;
    schema_version: number;
    counts: BackupCounts;
    database_sha256: string;
    manifest: BackupManifest;
    configuration_differences: string[];
    warnings: string[];
};
export type AppliedRestore = {
    upload_id: string;
    counts: BackupCounts;
    warnings: string[];
};
export type CreateBackupOptions = {
    shallow?: boolean | undefined;
};
export type ListOptions = {
    state?: string | undefined;
    q?: string | undefined;
    mime?: string | undefined;
    createdAfter?: number | undefined;
    createdBefore?: number | undefined;
    bytesMin?: number | undefined;
    bytesMax?: number | undefined;
    widthMin?: number | undefined;
    heightMin?: number | undefined;
    sort?: "created_at" | "bytes" | "width" | "filename" | undefined;
    order?: "asc" | "desc" | undefined;
    limit?: number | undefined;
    offset?: number | undefined;
};
export type AtlasBody = Exclude<RequestInit["body"], null | undefined>;
export type AtlasHeaders = Headers | Record<string, string> | [string, string][];
export type RequestOptions = {
    method?: string | undefined;
    headers?: AtlasHeaders | undefined;
    body?: AtlasBody | undefined;
    signal?: AbortSignal | undefined;
    authenticated?: boolean | undefined;
    allowStatuses?: number[] | undefined;
};
export type AtlasClientOptions = {
    baseUrl: string | URL;
    token?: string | (() => string | Promise<string>) | undefined;
    /**
     * Omit for the API base (including any
     * path prefix); use an empty string for root-relative media URLs.
     */
    mediaBaseUrl?: string | URL | undefined;
    fetch?: typeof fetch | undefined;
    api?: number | undefined;
    minAtlasVersion?: string | undefined;
};
