/* @ts-self-types="./index.d.ts" */

export { AtlasClient, isUploadAccepted } from "./client.js";
export { AtlasError } from "./errors.js";
export { ATLAS_API, MIN_ATLAS_VERSION, assertCompatible } from "./compatibility.js";

/**
 * @typedef {import("./types.js").Animation} Animation
 * @typedef {import("./types.js").Asset} Asset
 * @typedef {import("./types.js").AssetKind} AssetKind
 * @typedef {import("./types.js").AssetStateName} AssetStateName
 * @typedef {import("./types.js").AtlasErrorCode} AtlasErrorCode
 * @typedef {import("./types.js").AtlasClientOptions} AtlasClientOptions
 * @typedef {import("./types.js").AssetErrorCode} AssetErrorCode
 * @typedef {import("./types.js").AcceptedFormats} AcceptedFormats
 * @typedef {import("./types.js").ActionsResponse} ActionsResponse
 * @typedef {import("./types.js").ActionResult} ActionResult
 * @typedef {import("./types.js").AssetState} AssetState
 * @typedef {import("./types.js").AppliedRestore} AppliedRestore
 * @typedef {import("./types.js").BackupCounts} BackupCounts
 * @typedef {import("./types.js").BackupInfo} BackupInfo
 * @typedef {import("./types.js").BackupManifest} BackupManifest
 * @typedef {import("./types.js").BackupsResponse} BackupsResponse
 * @typedef {import("./types.js").CreateBackupOptions} CreateBackupOptions
 * @typedef {import("./types.js").CreatedBackup} CreatedBackup
 * @typedef {import("./types.js").InstanceFacts} InstanceFacts
 * @typedef {import("./types.js").RestoreReport} RestoreReport
 * @typedef {import("./types.js").ByHashResponse} ByHashResponse
 * @typedef {import("./types.js").BulkAction} BulkAction
 * @typedef {import("./types.js").CreateTokenOptions} CreateTokenOptions
 * @typedef {import("./types.js").ConvertibleKind} ConvertibleKind
 * @typedef {import("./types.js").CreatedToken} CreatedToken
 * @typedef {import("./types.js").ErrorDetail} ErrorDetail
 * @typedef {import("./types.js").ErrorEnvelope} ErrorEnvelope
 * @typedef {import("./types.js").FormatsResponse} FormatsResponse
 * @typedef {import("./types.js").HashEntry} HashEntry
 * @typedef {import("./types.js").HealthResponse} HealthResponse
 * @typedef {import("./types.js").HashMatch} HashMatch
 * @typedef {import("./types.js").ListOptions} ListOptions
 * @typedef {import("./types.js").ListResponse} ListResponse
 * @typedef {import("./types.js").JobErrorCode} JobErrorCode
 * @typedef {import("./types.js").JobKind} JobKind
 * @typedef {import("./types.js").JobListOptions} JobListOptions
 * @typedef {import("./types.js").JobListResponse} JobListResponse
 * @typedef {import("./types.js").JobState} JobState
 * @typedef {import("./types.js").JobStateCounts} JobStateCounts
 * @typedef {import("./types.js").JobSummary} JobSummary
 * @typedef {import("./types.js").InvalidRequestErrorCode} InvalidRequestErrorCode
 * @typedef {import("./types.js").KnownAtlasErrorCode} KnownAtlasErrorCode
 * @typedef {import("./types.js").MediaApiErrorCode} MediaApiErrorCode
 * @typedef {import("./types.js").OpenApiDocument} OpenApiDocument
 * @typedef {import("./types.js").OpenApiInfo} OpenApiInfo
 * @typedef {import("./types.js").Original} Original
 * @typedef {import("./types.js").PruneDryRun} PruneDryRun
 * @typedef {import("./types.js").PruneJob} PruneJob
 * @typedef {import("./types.js").PruneOptions} PruneOptions
 * @typedef {import("./types.js").PruneResult} PruneResult
 * @typedef {import("./types.js").PruneStarted} PruneStarted
 * @typedef {import("./types.js").ReadyResponse} ReadyResponse
 * @typedef {import("./types.js").Rendition} Rendition
 * @typedef {import("./types.js").RenditionFormat} RenditionFormat
 * @typedef {import("./types.js").RenditionRefresh} RenditionRefresh
 * @typedef {import("./types.js").ReRenderJob} ReRenderJob
 * @typedef {import("./types.js").ReRenderOptions} ReRenderOptions
 * @typedef {import("./types.js").ReRenderResult} ReRenderResult
 * @typedef {import("./types.js").ReRenderStarted} ReRenderStarted
 * @typedef {import("./types.js").RequestOptions} RequestOptions
 * @typedef {import("./types.js").SettingsPatch} SettingsPatch
 * @typedef {import("./types.js").SettingsResponse} SettingsResponse
 * @typedef {import("./types.js").SettingsValues} SettingsValues
 * @typedef {import("./types.js").StateResponse} StateResponse
 * @typedef {import("./types.js").SrcsetEntry} SrcsetEntry
 * @typedef {import("./types.js").SummaryCollection} SummaryCollection
 * @typedef {import("./types.js").SummaryResponse} SummaryResponse
 * @typedef {import("./types.js").TokenInfo} TokenInfo
 * @typedef {import("./types.js").TokenListResponse} TokenListResponse
 * @typedef {import("./types.js").TransportErrorCode} TransportErrorCode
 * @typedef {import("./types.js").TrashEntry} TrashEntry
 * @typedef {import("./types.js").TrashResponse} TrashResponse
 * @typedef {import("./types.js").UploadAccepted} UploadAccepted
 * @typedef {import("./types.js").UploadJob} UploadJob
 * @typedef {import("./types.js").UploadPauseReason} UploadPauseReason
 * @typedef {import("./types.js").UploadPaused} UploadPaused
 */
