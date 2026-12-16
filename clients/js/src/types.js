/**
 * @typedef {"image" | "document" | "animation"} AssetKind
 * @typedef {"image" | "animation"} ConvertibleKind
 * @typedef {"active" | "deleted" | "purged" | "missing"} AssetStateName
 * @typedef {"jxl" | "avif" | "webp" | "jpeg" | "png"} RenditionFormat
 * @typedef {"pin" | "unpin" | "delete" | "restore"} BulkAction
 * @typedef {"asset_changed" | "asset_not_found" | "asset_purged" | "asset_retired" | "data_too_large" | "duplicate_id" | "empty_upload" | "insufficient_storage" | "unreadable_asset"} AssetErrorCode
 * @typedef {"async_not_supported" | "backup_in_progress" | "backup_not_found" | "backup_schema_too_new" | "conflicting_prune_modes" | "conflicting_re_render_modes" | "current_generation" | "job_not_cancellable" | "job_not_found" | "job_queue_full" | "limit_in_async_mode" | "restore_busy" | "restore_dropped_upload" | "restore_in_progress" | "restore_not_found"} JobErrorCode
 * @typedef {"environment_override" | "internal_error" | "invalid_asset_id" | "invalid_asset_ids" | "invalid_backup" | "invalid_content_length" | "invalid_cursor" | "invalid_filename" | "invalid_format" | "invalid_generation" | "invalid_kind" | "invalid_limit" | "invalid_media" | "invalid_mime" | "invalid_order" | "invalid_query" | "invalid_request_body" | "invalid_settings" | "invalid_sha256" | "invalid_sort" | "invalid_state" | "invalid_target" | "invalid_token_expiry" | "invalid_token_name" | "invalid_widths" | "last_permanent_token" | "last_token" | "permanent_token_required" | "token_limit" | "token_not_found"} InvalidRequestErrorCode
 * @typedef {"animation_limit_exceeded" | "image_too_large" | "multi_frame_unsupported" | "not_acceptable" | "not_animated" | "poster_not_found" | "processing_timeout" | "processor_unavailable" | "rendition_format_not_found" | "rendition_not_found" | "generation_not_found" | "generation_pruned" | "rendition_pruned" | "too_many_hashes" | "too_many_ids" | "unauthorized" | "unknown_action" | "unknown_asset"} MediaApiErrorCode
 * @typedef {"api_not_exposed" | "upload_processing_paused" | "upload_capacity" | "upload_queue_full" | "upload_too_large" | "unsupported_media_type" | "network_error" | "invalid_response" | "missing_token"} TransportErrorCode
 * @typedef {AssetErrorCode | JobErrorCode | InvalidRequestErrorCode | MediaApiErrorCode | TransportErrorCode} KnownAtlasErrorCode
 * @typedef {KnownAtlasErrorCode | (string & {})} AtlasErrorCode
 *
 * @typedef {Object} ErrorDetail
 * @property {AtlasErrorCode} code
 * @property {string} message
 * @property {Record<string, unknown>} [details]
 *
 * @typedef {Object} ErrorEnvelope
 * @property {ErrorDetail} error
 *
 * @typedef {Object} HealthResponse
 * @property {"ok"} status
 *
 * @typedef {Object} OpenApiInfo
 * @property {string} title
 * @property {string} [version]
 * @property {string} [description]
 *
 * @typedef {Record<string, unknown> & {openapi: string, info: OpenApiInfo, paths: Record<string, Record<string, Record<string, unknown>>>, components?: Record<string, unknown>, tags?: Record<string, unknown>[], servers?: Record<string, unknown>[]}} OpenApiDocument
 *
 * @typedef {Object} ReadyResponse
 * @property {boolean} ok
 * @property {string} version
 * @property {number} api
 * @property {number[]} [rendition_widths]
 * @property {string[]} [formats]
 * @property {boolean} [writable]
 * @property {number} [free_bytes]
 * @property {string} [reason]
 *
 * @typedef {Object} Original
 * @property {string} url
 * @property {string | null} [filename]
 * @property {string} content_type
 * @property {number} bytes
 * @property {string} sha256
 * @property {number | null} width
 * @property {number | null} height
 *
 * @typedef {Object} Rendition
 * @property {number} max_width
 * @property {number} width
 * @property {number} height
 * @property {string} url
 * @property {RenditionFormat[]} formats
 * @property {Partial<Record<RenditionFormat, number>>} [bytes]
 *
 * @typedef {Object} Animation
 * @property {number | null} frame_count
 * @property {number | null} duration_ms
 * @property {Rendition[]} posters
 *
 * @typedef {Object} Asset
 * @property {string} id
 * @property {boolean} [deduplicated]
 * @property {string} [data]
 * @property {number} created_at
 * @property {AssetKind} kind
 * @property {Exclude<AssetStateName, "missing">} state
 * @property {number | null} deleted_at
 * @property {number | null} purged_at
 * @property {boolean} pinned
 * @property {number} generation
 * @property {Original} original
 * @property {Rendition[]} renditions
 * @property {Animation} [animation] Present only for an animation.
 *
 * @typedef {Object} UploadAccepted
 * @property {string} id
 * @property {string} job_id
 *
 * @typedef {Object} FormatsResponse
 * @property {AcceptedFormats} images
 * @property {AcceptedFormats} documents
 * @property {AcceptedFormats} animations
 *
 * @typedef {Object} AcceptedFormats
 * @property {string[]} formats
 * @property {string[]} media_types
 * @property {string[]} groups
 * @property {boolean} generates_renditions
 *
 * @typedef {Object} SummaryCollection
 * @property {number} count
 * @property {number} bytes
 *
 * @typedef {Object} JobStateCounts
 * @property {number} queued
 * @property {number} running
 * @property {number} completed
 * @property {number} failed
 * @property {number} cancelled
 *
 * @typedef {Object} JobSummary
 * @property {string} job_id
 * @property {JobKind} kind
 * @property {JobState} state
 * @property {number} created_at
 * @property {number} updated_at
 * @property {ErrorDetail | null} error
 *
 * @typedef {Object} JobListOptions
 * @property {JobKind} [kind]
 * @property {JobState} [state]
 * @property {number} [limit]
 * @property {number} [offset]
 *
 * @typedef {Object} JobListResponse
 * @property {JobSummary[]} jobs
 * @property {number} total
 * @property {number} limit
 * @property {number} offset
 *
 * @typedef {Object} SummaryResponse
 * @property {SummaryCollection} images
 * @property {SummaryCollection} documents
 * @property {SummaryCollection} animations
 * @property {SummaryCollection} total
 * @property {number[]} rendition_widths
 * @property {number | null} data_dir_free_bytes
 * @property {number | null} data_dir_total_bytes
 * @property {number} min_free_bytes
 * @property {{upload: JobStateCounts, re_render: JobStateCounts, prune: JobStateCounts, stale: number, stale_after_secs: number, upload_paused: UploadPaused | null}} jobs
 *
 * @typedef {Object} SettingsValues
 * @property {number} max_image_bytes
 * @property {number} max_document_bytes
 * @property {number} max_video_bytes
 * @property {number} max_consumer_data_bytes
 * @property {number} backup_upload_max_bytes
 * @property {number} min_free_bytes
 * @property {number} max_image_pixels
 * @property {number} max_image_dimension
 * @property {number[]} variant_widths
 * @property {RenditionFormat[]} rendition_formats
 * @property {number} magick_timeout_secs
 * @property {number} image_processing_timeout_secs
 * @property {number} max_animation_frames
 * @property {number} max_animation_pixels
 * @property {number} animation_processing_timeout_secs
 * @property {number} conversion_concurrency
 * @property {number} trash_retention_days
 *
 * @typedef {Object} SettingsResponse
 * @property {SettingsValues} settings
 * @property {string[]} managed
 * @property {string[]} environment_overrides
 *
 * @typedef {Object} SettingsPatch
 * @property {number} [max_image_bytes]
 * @property {number} [max_document_bytes]
 * @property {number} [max_video_bytes]
 * @property {number} [max_consumer_data_bytes]
 * @property {number} [backup_upload_max_bytes]
 * @property {number} [min_free_bytes]
 * @property {number} [max_image_pixels]
 * @property {number} [max_image_dimension]
 * @property {number[]} [variant_widths]
 * @property {RenditionFormat[]} [rendition_formats]
 * @property {number} [magick_timeout_secs]
 * @property {number} [image_processing_timeout_secs]
 * @property {number} [max_animation_frames]
 * @property {number} [max_animation_pixels]
 * @property {number} [animation_processing_timeout_secs]
 * @property {number} [conversion_concurrency]
 * @property {number} [trash_retention_days]
 *
 * @typedef {Object} CreateTokenOptions
 * @property {string} [name]
 * @property {number} [expiresInDays]
 *
 * @typedef {Object} CreatedToken
 * @property {string} id
 * @property {string} token
 * @property {string | null} name
 * @property {number} created_at
 * @property {number | null} expires_at
 *
 * @typedef {Object} TokenInfo
 * @property {string} id
 * @property {string | null} name
 * @property {number} created_at
 * @property {number | null} last_used_at
 * @property {number | null} expires_at
 * @property {number | null} revoked_at
 * @property {boolean} active
 *
 * @typedef {Object} TokenListResponse
 * @property {TokenInfo[]} tokens
 *
 * @typedef {Object} AssetState
 * @property {string} id
 * @property {AssetStateName} state
 * @property {boolean} pinned
 * @property {AssetKind | null} [kind]
 *
 * @typedef {Object} StateResponse
 * @property {AssetState[]} assets
 *
 * @typedef {Object} HashMatch
 * @property {string} id
 * @property {AssetKind} kind
 * @property {Exclude<AssetStateName, "missing">} state
 *
 * @typedef {Object} HashEntry
 * @property {string} sha256
 * @property {HashMatch[]} matches
 * @property {ErrorDetail} [error]
 *
 * @typedef {Object} ByHashResponse
 * @property {HashEntry[]} hashes
 *
 * @typedef {Object} ActionResult
 * @property {string} id
 * @property {"deleted" | "restored" | "pinned" | "unpinned" | "error"} status
 * @property {string | null} error
 *
 * @typedef {Object} ActionsResponse
 * @property {ActionResult[]} results
 *
 * @typedef {Object} ListResponse
 * @property {Asset[]} assets
 * @property {number} total
 * @property {number} limit
 * @property {number} offset
 *
 * @typedef {Object} TrashEntry
 * @property {string} id
 * @property {AssetKind} kind
 * @property {Exclude<AssetStateName, "missing">} state
 * @property {number} created_at
 * @property {number | null} deleted_at
 * @property {number | null} purged_at
 * @property {boolean} pinned
 * @property {number} bytes
 * @property {string} content_type
 * @property {number | null} width
 * @property {number | null} height
 *
 * @typedef {Object} TrashResponse
 * @property {TrashEntry[]} assets
 * @property {number} total
 * @property {number} limit
 * @property {number} offset
 *
 * @typedef {"upload" | "re-render" | "prune"} JobKind
 * @typedef {"queued" | "running" | "completed" | "failed" | "cancelled"} JobState
 * @typedef {"storage_full" | "store_unavailable" | "processor_unavailable" | "conversion_io"} UploadPauseReason
 *
 * @typedef {Object} UploadPaused
 * @property {UploadPauseReason} reason
 *
 * @typedef {Object} UploadJob
 * @property {string} job_id
 * @property {"upload"} kind
 * @property {string} id
 * @property {JobState} state
 * @property {number} created_at
 * @property {number} updated_at
 * @property {ErrorDetail | null} error
 * @property {Asset | null} asset
 *
 * @typedef {Object} SrcsetEntry
 * @property {number} width
 * @property {string} url
 *
 * @typedef {Object} RenditionRefresh
 * @property {string} id
 * @property {number} generation
 * @property {number[]} widths
 * @property {number[]} added
 * @property {Rendition[]} renditions
 * @property {Animation} [animation] Present for an animation.
 *
 * @typedef {Object} ReRenderItem
 * @property {string} id
 * @property {number} [expectGeneration]
 *
 * @typedef {Object} ReRenderOptions
 * @property {ConvertibleKind} [kind] Collection to re-render; defaults to "image".
 * @property {ReRenderItem[]} [ids]
 * @property {number} [limit]
 * @property {string} [after]
 *
 * @typedef {Object} ReRenderResult
 * @property {number} count
 * @property {{id: string, generation: number}[]} re_encoded
 * @property {{id: string, generation: number}[]} skipped
 * @property {{id: string, error: ErrorDetail}[]} failures
 * @property {string | null} next
 * @property {number} remaining
 *
 * @typedef {Object} ReRenderStarted
 * @property {string} job_id
 * @property {string | null} next
 *
 * @typedef {Object} ReRenderJob
 * @property {string} job_id
 * @property {"re-render"} kind
 * @property {JobState} state
 * @property {number} created_at
 * @property {number} updated_at
 * @property {ErrorDetail | null} error
 * @property {{total: number, processed: number, re_encoded: number, skipped: number, failed: number}} progress
 * @property {{id: string, outcome: "pending" | "re_encoded" | "skipped" | "failed", generation?: number, error?: ErrorDetail}[]} results
 *
 * @typedef {Object} PruneOptions
 * @property {ConvertibleKind} [kind] Collection to prune; defaults to "image".
 * @property {string[]} [ids]
 * @property {string} [after]
 * @property {number} [limit]
 * @property {number[]} [generations]
 * @property {boolean} [pruneUnconfiguredFormats]
 *
 * @typedef {Object} PruneResult
 * @property {string} id
 * @property {"would_prune" | "pruned" | "unchanged" | "skipped" | "failed" | "pending"} outcome
 * @property {number[]} generations
 * @property {{generation: number, format: string}[]} formats
 * @property {{generation: number, max_width: number, format: string}[]} kept
 * @property {{generation: number, reason: "already_pruned" | "not_found"}[]} skipped_generations
 * @property {number} files
 * @property {number} bytes
 * @property {ErrorDetail | null} error
 *
 * @typedef {Object} PruneDryRun
 * @property {true} dry_run
 * @property {number} files
 * @property {number} bytes
 * @property {PruneResult[]} results
 * @property {string | null} next
 * @property {number} remaining
 *
 * @typedef {Object} PruneStarted
 * @property {string} job_id
 * @property {string | null} next
 *
 * @typedef {Object} PruneJob
 * @property {string} job_id
 * @property {"prune"} kind
 * @property {JobState} state
 * @property {number} created_at
 * @property {number} updated_at
 * @property {ErrorDetail | null} error
 * @property {number[]} generations
 * @property {boolean} prune_unconfigured_formats
 * @property {{total: number, processed: number, pruned: number, unchanged: number, skipped: number, failed: number, files: number, bytes: number}} progress
 * @property {PruneResult[]} results
 *
 * @typedef {Object} BackupCounts
 * @property {number} assets
 * @property {number} renditions
 * @property {number} superseded_renditions
 *
 * @typedef {Object} InstanceFacts
 * @property {number} id_length
 * @property {number[]} rendition_widths
 * @property {string[]} accepted_formats
 *
 * @typedef {Object} BackupManifest
 * @property {number} format_version
 * @property {number} created_at
 * @property {number} schema_version
 * @property {BackupCounts} counts
 * @property {string} database_sha256
 * @property {InstanceFacts} instance
 * @property {boolean} shallow
 *
 * @typedef {Object} BackupInfo
 * @property {string} id
 * @property {number} bytes
 * @property {number} created_at
 *
 * @typedef {Object} BackupsResponse
 * @property {BackupInfo[]} backups
 *
 * @typedef {Object} CreatedBackup
 * @property {string} id
 * @property {number} bytes
 * @property {number} created_at
 * @property {BackupManifest} manifest
 *
 * @typedef {Object} RestoreReport
 * @property {string} upload_id
 * @property {number} created_at
 * @property {number} schema_version
 * @property {BackupCounts} counts
 * @property {string} database_sha256
 * @property {BackupManifest} manifest
 * @property {string[]} configuration_differences
 * @property {string[]} warnings
 *
 * @typedef {Object} AppliedRestore
 * @property {string} upload_id
 * @property {BackupCounts} counts
 * @property {string[]} warnings
 *
 * @typedef {Object} CreateBackupOptions
 * @property {boolean} [shallow]
 *
 * @typedef {Object} ListOptions
 * @property {string} [state]
 * @property {string} [q]
 * @property {string} [mime]
 * @property {number} [createdAfter]
 * @property {number} [createdBefore]
 * @property {number} [bytesMin]
 * @property {number} [bytesMax]
 * @property {number} [widthMin]
 * @property {number} [heightMin]
 * @property {"created_at" | "bytes" | "width" | "filename"} [sort]
 * @property {"asc" | "desc"} [order]
 * @property {number} [limit]
 * @property {number} [offset]
 *
 * @typedef {Exclude<RequestInit["body"], null | undefined>} AtlasBody
 * @typedef {Headers | Record<string, string> | [string, string][]} AtlasHeaders
 *
 * @typedef {Object} RequestOptions
 * @property {string} [method]
 * @property {AtlasHeaders} [headers]
 * @property {AtlasBody} [body]
 * @property {AbortSignal} [signal]
 * @property {boolean} [authenticated]
 * @property {number[]} [allowStatuses]
 *
 * @typedef {Object} AtlasClientOptions
 * @property {string | URL} baseUrl
 * @property {string | (() => string | Promise<string>)} [token]
 * @property {string | URL} [mediaBaseUrl] Omit for the API base (including any
 * path prefix); use an empty string for root-relative media URLs.
 * @property {typeof fetch} [fetch]
 * @property {number} [api]
 * @property {string} [minAtlasVersion]
 */
export {};
