use axum::{Json, http::StatusCode, response::IntoResponse};
use serde::Serialize;

/// What kind of failure an error represents, shared by logging and async job
/// orchestration. Client input problems are job-local; transient failures
/// warrant a retry; job-local internal failures fail only their own job; and
/// global failures indicate a host or process-wide dependency problem. Only
/// global failures with a named pause reason stop new async uploads.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FailureClass {
    Input,
    Transient,
    JobLocal,
    Global,
}

/// Why async upload processing was paused. The category is safe to show to
/// clients; the concrete cause stays in logs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UploadPauseReason {
    StorageFull,
    StoreUnavailable,
    ProcessorUnavailable,
    ConversionIo,
}

impl UploadPauseReason {
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::StorageFull => "storage_full",
            Self::StoreUnavailable => "store_unavailable",
            Self::ProcessorUnavailable => "processor_unavailable",
            Self::ConversionIo => "conversion_io",
        }
    }

    pub(crate) fn description(self) -> &'static str {
        match self {
            Self::StorageFull => "the data volume is full (storage_full)",
            Self::StoreUnavailable => "the metadata store cannot accept writes (store_unavailable)",
            Self::ProcessorUnavailable => {
                "the image processor is unavailable (processor_unavailable)"
            }
            Self::ConversionIo => "a conversion I/O error occurred (conversion_io)",
        }
    }
}

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    detail: String,
    details: Option<serde_json::Value>,
    retry_after: Option<u32>,
    class: FailureClass,
    cause: Option<String>,
    pause_reason: Option<UploadPauseReason>,
    no_store: bool,
    logged: bool,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct ErrorResponse {
    error: ErrorDetail,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct ErrorDetail {
    code: &'static str,
    message: String,
    /// Machine-readable facts about the error, present only for codes that
    /// document them, such as `generation_pruned` and `rendition_pruned`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Object>)]
    details: Option<serde_json::Value>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, detail: impl Into<String>) -> Self {
        let class = if status.is_client_error() {
            FailureClass::Input
        } else if matches!(
            status,
            StatusCode::SERVICE_UNAVAILABLE | StatusCode::GATEWAY_TIMEOUT
        ) {
            FailureClass::Transient
        } else {
            FailureClass::Global
        };
        Self {
            status,
            code,
            detail: detail.into(),
            details: None,
            retry_after: None,
            class,
            cause: None,
            pause_reason: None,
            no_store: false,
            logged: false,
        }
    }

    pub(crate) fn with_class(mut self, class: FailureClass) -> Self {
        self.class = class;
        self
    }

    pub(crate) fn with_cause(mut self, cause: impl Into<String>) -> Self {
        self.cause = Some(cause.into());
        self
    }

    pub(crate) fn with_pause_reason(mut self, reason: UploadPauseReason) -> Self {
        self.pause_reason = Some(reason);
        self
    }

    pub(crate) fn with_no_store(mut self) -> Self {
        self.no_store = true;
        self
    }

    pub(crate) fn failure_class(&self) -> FailureClass {
        self.class
    }

    pub(crate) fn pause_reason(&self) -> Option<UploadPauseReason> {
        self.pause_reason
    }

    pub(crate) fn cause(&self) -> Option<&str> {
        self.cause.as_deref()
    }

    /// Attach machine-readable facts to the error body.
    pub fn with_details(mut self, details: serde_json::Value) -> Self {
        self.details = Some(details);
        self
    }

    /// Tell the caller how long to wait before retrying.
    pub fn with_retry_after(mut self, seconds: u32) -> Self {
        self.retry_after = Some(seconds);
        self
    }

    pub fn bad_request(code: &'static str, detail: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, detail)
    }

    pub fn unauthorized() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "A valid bearer token is required.",
        )
    }

    pub fn not_found() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "asset_not_found",
            "The asset was not found.",
        )
    }

    /// The asset exists, but it holds no rendition at or below the requested
    /// width. This is deliberately a different code from a missing asset: the
    /// upload succeeded, the caller simply asked for something too small.
    pub fn rendition_not_found(max_width: u32, available: &[u32]) -> Self {
        let detail = if available.is_empty() {
            "The asset has no renditions.".to_owned()
        } else {
            format!(
                "The asset has no rendition at or below {max_width} pixels; stored widths are {}.",
                available
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        Self::new(StatusCode::NOT_FOUND, "rendition_not_found", detail)
    }

    pub fn not_acceptable() -> Self {
        Self::new(
            StatusCode::NOT_ACCEPTABLE,
            "not_acceptable",
            "No available representation matches the Accept header.",
        )
    }

    /// The asset has a rendition at that width, but not in the format the
    /// caller asked for.
    ///
    /// A `404` rather than a fallback to the negotiation: the caller named a
    /// format, and answering with a different one would hand a marketplace a
    /// picture it cannot use, in a response that says it succeeded.
    pub fn format_not_found(
        format: crate::model::RenditionFormat,
        available: &[&crate::model::RenditionRecord],
    ) -> Self {
        let mut formats: Vec<&str> = available
            .iter()
            .map(|rendition| rendition.format.key())
            .collect();
        formats.sort_unstable();
        formats.dedup();
        let detail = if formats.is_empty() {
            format!("The asset has no rendition in the {} format.", format.key())
        } else {
            format!(
                "The asset has no rendition in the {} format at this width; it has {}.",
                format.key(),
                formats.join(", ")
            )
        };
        Self::new(StatusCode::NOT_FOUND, "rendition_format_not_found", detail)
    }

    /// The URL names a generation the asset never had.
    ///
    /// Not a fallback to the current one: a generation URL promises fixed
    /// bytes, and serving others under it would break that promise for the
    /// one cache that asked.
    pub fn generation_not_found(requested: u32, current: u32) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "generation_not_found",
            format!(
                "The asset has no rendition generation {requested}; its current generation is {current}."
            ),
        )
    }

    /// The URL names a generation the asset had, until a caller pruned it.
    ///
    /// `410` rather than `404`: the bytes existed and were removed on
    /// purpose, and a cache or a crawler should drop the URL instead of
    /// retrying it.
    pub fn generation_pruned(requested: u32, current: u32) -> Self {
        Self::new(
            StatusCode::GONE,
            "generation_pruned",
            format!(
                "Rendition generation {requested} was pruned; the current generation is {current}."
            ),
        )
    }

    /// The URL names a format the generation had, until a caller pruned it.
    pub fn rendition_pruned(format: crate::model::RenditionFormat, generation: u32) -> Self {
        Self::new(
            StatusCode::GONE,
            "rendition_pruned",
            format!(
                "The {} renditions of generation {generation} were pruned; ask for a stored format instead.",
                format.key()
            ),
        )
    }

    pub fn conflict(code: &'static str, detail: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code, detail)
    }

    pub fn too_large() -> Self {
        Self::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "upload_too_large",
            "The upload exceeds the configured byte limit.",
        )
    }

    /// The decoded image is larger than the configured dimension or pixel
    /// limits. Distinct from [`Self::too_large`], which is about the uploaded
    /// bytes: telling a caller to shrink a file that is only too large after
    /// decoding sends them in the wrong direction.
    pub fn image_too_large() -> Self {
        Self::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "image_too_large",
            "The image's decoded dimensions or pixel count exceed the configured limits.",
        )
    }

    pub fn unsupported(detail: impl Into<String>) -> Self {
        Self::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            detail,
        )
    }

    /// The image processor could not be started. One spawn failure is
    /// transient; repeated failures pause async processing in orchestration.
    pub fn unavailable(detail: impl Into<String>) -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "processor_unavailable",
            detail,
        )
        .with_class(FailureClass::Transient)
    }

    /// The data volume is below the configured free-space floor.
    ///
    /// `507` rather than `503`: the service is running and the request is
    /// well-formed, but the storage it needs is full. A caller can tell this
    /// apart from "too many uploads at once" and retry after freeing space
    /// instead of backing off.
    pub fn insufficient_storage(free_bytes: u64, min_free_bytes: u64) -> Self {
        Self::new(
            StatusCode::INSUFFICIENT_STORAGE,
            "insufficient_storage",
            format!(
                "The data directory has {free_bytes} bytes free, below the configured minimum of {min_free_bytes}; free up space and retry."
            ),
        )
        .with_class(FailureClass::Global)
        .with_pause_reason(UploadPauseReason::StorageFull)
    }

    pub fn invalid(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid_media", detail)
    }

    /// A temporal, multi-frame upload: an animation or a sequence.
    ///
    /// Its own status and code rather than a reuse of `invalid_media`: the
    /// file is not broken, and "these frames have no kind that owns them" is
    /// a different refusal than "these bytes are not an image". Flattening
    /// instead would confirm a `201` while delivering something other than
    /// what was uploaded.
    pub fn multi_frame(detail: impl Into<String>) -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "multi_frame_unsupported",
            detail,
        )
    }

    /// A single frame uploaded as an animation.
    ///
    /// The mirror image of `multi_frame_unsupported`: the collection is the
    /// caller's choice, and the bytes are checked against it in both
    /// directions, so a still is not quietly stored as a one-frame
    /// animation.
    pub fn not_animated(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, "not_animated", detail)
    }

    /// An animation past one of its caps: frames, decoded pixels, or the
    /// size of a frame. The detail names the cap, because each one is a
    /// separate setting.
    pub fn animation_limit(detail: impl Into<String>) -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "animation_limit_exceeded",
            detail,
        )
    }

    /// The asset exists but has no poster: only animations have one.
    pub fn poster_not_found() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "poster_not_found",
            "Only animations have a poster.",
        )
    }

    /// The message a client may safely be shown.
    pub fn detail(&self) -> &str {
        &self.detail
    }

    pub fn code(&self) -> &'static str {
        self.code
    }

    /// An unclassified internal error. It logs at error level when
    /// constructed so errors that never become HTTP responses are not
    /// silent, but it does not pause async uploads: only the named
    /// process-wide causes do.
    pub fn internal(error: impl std::fmt::Display) -> Self {
        let cause = error.to_string();
        tracing::error!(error = %cause, "request failed");
        let mut api = Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "The request could not be completed.",
        )
        .with_class(FailureClass::Global)
        .with_cause(cause);
        api.logged = true;
        api
    }

    /// An internal error raised while touching storage during conversion.
    /// Disk-full, quota and read-only failures are process-wide and pause
    /// async uploads; other I/O errors fail only the individual job. The
    /// client still sees a generic `500 internal_error`.
    pub(crate) fn conversion_io(error: std::io::Error) -> Self {
        let cause = error.to_string();
        let process_wide = matches!(
            error.kind(),
            std::io::ErrorKind::StorageFull
                | std::io::ErrorKind::QuotaExceeded
                | std::io::ErrorKind::ReadOnlyFilesystem
        );
        tracing::error!(error = %cause, "conversion I/O failed");
        let mut api = Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "The request could not be completed.",
        )
        .with_class(if process_wide {
            FailureClass::Global
        } else {
            FailureClass::JobLocal
        })
        .with_cause(cause);
        if process_wide {
            api.pause_reason = Some(UploadPauseReason::ConversionIo);
        }
        api.logged = true;
        api
    }

    /// A job-local conversion failure that did not come from an I/O error,
    /// such as a job whose kept original disappeared before it converted.
    pub(crate) fn conversion_local(error: impl std::fmt::Display) -> Self {
        let cause = error.to_string();
        tracing::error!(error = %cause, "conversion failed");
        let mut api = Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "The request could not be completed.",
        )
        .with_class(FailureClass::JobLocal)
        .with_cause(cause);
        api.logged = true;
        api
    }

    /// An internal error coming from the metadata store. Its SQLite kind
    /// decides whether retrying could help or the whole process must pause.
    pub(crate) fn store(error: crate::store::StoreError) -> Self {
        let class = error.failure_class();
        let pause_reason = if class == FailureClass::Global {
            Some(if error.is_storage_full() {
                UploadPauseReason::StorageFull
            } else {
                UploadPauseReason::StoreUnavailable
            })
        } else {
            None
        };
        let mut api = Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "The request could not be completed.",
        )
        .with_class(class)
        .with_cause(error.to_string());
        api.pause_reason = pause_reason;
        api
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> axum::response::Response {
        let status = self.status;
        let code = self.code;
        let detail = self.detail;
        let details = self.details;
        let retry_after = self.retry_after;
        let class = self.class;
        let cause = self.cause;
        let no_store = self.no_store;
        let logged = self.logged;
        if !logged {
            match class {
                FailureClass::Input => {
                    tracing::warn!(%status, code, %detail, ?cause, "API request rejected")
                }
                FailureClass::Transient => {
                    tracing::warn!(%status, code, %detail, ?cause, "API request failed transiently")
                }
                FailureClass::JobLocal | FailureClass::Global => {
                    tracing::error!(%status, code, %detail, ?cause, "API request failed")
                }
            }
        }
        let response = ErrorResponse {
            error: ErrorDetail {
                code,
                message: detail,
                details,
            },
        };
        let mut response = (status, Json(response)).into_response();
        if let Some(seconds) = retry_after {
            response.headers_mut().insert(
                axum::http::header::RETRY_AFTER,
                axum::http::HeaderValue::from_str(&seconds.to_string())
                    .expect("a u32 is a valid Retry-After value"),
            );
        }
        match status {
            StatusCode::UNAUTHORIZED => {
                response.headers_mut().insert(
                    axum::http::header::WWW_AUTHENTICATE,
                    axum::http::HeaderValue::from_static("Bearer"),
                );
            }
            StatusCode::NOT_ACCEPTABLE => {
                response.headers_mut().insert(
                    axum::http::header::VARY,
                    axum::http::HeaderValue::from_static("Accept"),
                );
            }
            // A pruned URL can come back: restoring an older backup restores
            // its bytes. No cache may hold the refusal.
            StatusCode::GONE => {
                response.headers_mut().insert(
                    axum::http::header::CACHE_CONTROL,
                    axum::http::HeaderValue::from_static("no-store"),
                );
            }
            _ => {}
        }
        if no_store {
            response.headers_mut().insert(
                axum::http::header::CACHE_CONTROL,
                axum::http::HeaderValue::from_static("no-store"),
            );
        }
        response
    }
}
