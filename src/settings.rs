//! Live, persisted deployment settings.
//!
//! The operator's `atlas.toml` is never rewritten. Managed settings live in a
//! private `settings.toml` inside the data directory, are written atomically,
//! and are applied to the running process immediately. Environment variables
//! still win over the managed file, so an API change to a field the environment
//! overrides is refused rather than silently ignored.

use std::{
    env,
    path::{Path, PathBuf},
};

use axum::{
    Json,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use serde::Serialize;
use tokio::sync::Semaphore;

use crate::{
    AppState, Config, ConversionSnapshot, api,
    config::{SettingsFile, environment_overrides, environment_variable},
    error::ApiError,
    media::ImageProcessor,
};

/// The effective settings the API reports.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub(crate) struct SettingsValues {
    max_image_bytes: u64,
    max_document_bytes: u64,
    max_video_bytes: u64,
    max_consumer_data_bytes: u64,
    backup_upload_max_bytes: u64,
    min_free_bytes: u64,
    max_image_pixels: u64,
    max_image_dimension: u32,
    variant_widths: Vec<u32>,
    rendition_formats: Vec<&'static str>,
    magick_timeout_secs: u64,
    image_processing_timeout_secs: u64,
    max_animation_frames: u32,
    max_animation_pixels: u64,
    animation_processing_timeout_secs: u64,
    conversion_concurrency: usize,
    trash_retention_days: u32,
}

impl SettingsValues {
    fn from_config(config: &Config) -> Self {
        Self {
            max_image_bytes: config.max_image_bytes,
            max_document_bytes: config.max_document_bytes,
            max_video_bytes: config.max_video_bytes,
            max_consumer_data_bytes: config.max_consumer_data_bytes,
            backup_upload_max_bytes: config.backup_upload_max_bytes,
            min_free_bytes: config.min_free_bytes,
            max_image_pixels: config.max_image_pixels,
            max_image_dimension: config.max_image_dimension,
            variant_widths: config.variant_widths.clone(),
            rendition_formats: config
                .rendition_formats
                .iter()
                .map(|format| format.key())
                .collect(),
            magick_timeout_secs: config.magick_timeout.as_secs(),
            image_processing_timeout_secs: config.image_processing_timeout.as_secs(),
            max_animation_frames: config.max_animation_frames,
            max_animation_pixels: config.max_animation_pixels,
            animation_processing_timeout_secs: config.animation_processing_timeout.as_secs(),
            conversion_concurrency: config.conversion_concurrency,
            trash_retention_days: config.trash_retention_days,
        }
    }
}

#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct SettingsResponse {
    /// The values in force right now, after every configuration layer.
    settings: SettingsValues,
    /// Fields the API has persisted in the managed settings file.
    managed: Vec<&'static str>,
    /// Fields an environment variable currently overrides. A PATCH naming one
    /// of these is refused.
    environment_overrides: Vec<&'static str>,
}

#[utoipa::path(
    get,
    path = "/api/v1/settings",
    responses((status = 200, description = "The effective and API-managed settings.", body = SettingsResponse),
        (status = 401, description = "Missing or invalid token.", body = crate::error::ErrorResponse))
)]
pub(crate) async fn get_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<SettingsResponse>, ApiError> {
    api::authorize(&state, &headers).await?;
    Ok(Json(current(&state).await?))
}

/// Update one or more settings and apply them immediately.
///
/// Only fields present in the body change; a field managed earlier stays
/// managed unless it is patched again. Startup-only shape and secrets are not
/// part of this schema.
///
/// This is operator-equivalent authority: a caller may lower the disk-space
/// floor, decompression guards, byte limits, timeouts, and conversion
/// concurrency. The token that authenticates uploads is therefore enough to
/// change every safety limit the deployment has.
#[utoipa::path(
    patch,
    path = "/api/v1/settings",
    request_body = SettingsFile,
    responses((status = 200, description = "The settings now in force.", body = SettingsResponse),
        (status = 400, description = "Invalid settings body.", body = crate::error::ErrorResponse),
        (status = 401, description = "Missing or invalid token.", body = crate::error::ErrorResponse),
        (status = 409, description = "An environment variable overrides a requested field.", body = crate::error::ErrorResponse),
        (status = 422, description = "The settings failed validation or the image processor cannot honour them.", body = crate::error::ErrorResponse))
)]
pub(crate) async fn update_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<SettingsResponse>, ApiError> {
    api::authorize(&state, &headers).await?;
    let patch: SettingsFile = api::optional_json(&body)?;

    let _guard = state.settings_lock.clone().lock_owned().await;
    let data_dir = state.config().data_dir.clone();
    let path = SettingsFile::path(&data_dir);
    let old_contents = read_optional(&path).await?;

    let overridden: Vec<&str> = patch
        .managed_field_names()
        .into_iter()
        .filter(|field| {
            environment_variable(field).is_some_and(|variable| env::var_os(variable).is_some())
        })
        .collect();
    if !overridden.is_empty() {
        return Err(ApiError::conflict(
            "environment_override",
            format!(
                "The environment overrides {}; unset the variable before changing it through the API.",
                overridden.join(", ")
            ),
        ));
    }

    let mut managed = read_managed(&data_dir).await?;
    managed.apply(&patch);
    let body = toml::to_string(&managed).map_err(ApiError::internal)?;
    write_bytes(path.clone(), body.into_bytes()).await?;

    if let Err(error) = apply(&state).await {
        if let Err(rollback) = restore(path, old_contents).await {
            tracing::error!(?rollback, "could not roll back the managed settings file");
        }
        return Err(error);
    }

    tracing::info!(fields = ?patch.managed_field_names(), "applied live settings");
    Ok(Json(current(&state).await?))
}

/// Drop every API-managed setting and return to the operator file and
/// environment layers.
#[utoipa::path(
    delete,
    path = "/api/v1/settings",
    responses((status = 200, description = "The settings now in force.", body = SettingsResponse),
        (status = 401, description = "Missing or invalid token.", body = crate::error::ErrorResponse),
        (status = 422, description = "The operator configuration cannot be applied.", body = crate::error::ErrorResponse))
)]
pub(crate) async fn delete_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<SettingsResponse>, ApiError> {
    api::authorize(&state, &headers).await?;

    let _guard = state.settings_lock.clone().lock_owned().await;
    let path = SettingsFile::path(&state.config().data_dir);
    let old_contents = read_optional(&path).await?;
    match tokio::fs::remove_file(&path).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(ApiError::internal(error)),
    }

    if let Err(error) = apply(&state).await {
        if let Err(rollback) = restore(path, old_contents).await {
            tracing::error!(?rollback, "could not restore the managed settings file");
        }
        return Err(error);
    }

    tracing::info!("cleared API-managed settings");
    Ok(Json(current(&state).await?))
}

async fn current(state: &AppState) -> Result<SettingsResponse, ApiError> {
    let data_dir = state.config().data_dir.clone();
    let managed = read_managed(&data_dir).await?;
    let config = state.config();
    Ok(SettingsResponse {
        settings: SettingsValues::from_config(&config),
        managed: managed.managed_field_names(),
        environment_overrides: environment_overrides(),
    })
}

/// Bring the running process in line with the managed file.
async fn apply(state: &AppState) -> Result<(), ApiError> {
    let next = state.config().reload().map_err(invalid_settings)?;

    // Verify before swapping: a settings change that the image processor
    // cannot honour must leave the current configuration running.
    let processor = ImageProcessor::new(
        next.magick_bin.clone(),
        next.data_dir.join("sRGB.icc"),
        next.max_image_pixels,
        next.max_image_dimension,
        next.magick_timeout,
    )
    .with_processor_failure_streak(state.processor_failure_streak());
    processor
        .verify_formats(&next.rendition_formats)
        .await
        .map_err(invalid_settings)?;
    processor
        .verify_colour_management()
        .await
        .map_err(invalid_settings)?;
    // The probe answers from its cache: the executable is startup-only, so
    // the build it proved is the build still running. A probe whose runs
    // failed was not cached, and runs again here.
    let animation_support = processor
        .probe_animation(&next.data_dir.join("staging"))
        .await;
    let processor = processor
        .with_animation_limits(crate::animation_limits(&next))
        .with_animation_support(animation_support);

    let concurrency = next.conversion_concurrency;
    let processor = std::sync::Arc::new(processor);
    state
        .conversion
        .store(std::sync::Arc::new(ConversionSnapshot {
            config: next.clone(),
            processor: processor.clone(),
        }));
    state.config.store(std::sync::Arc::new(next));
    state.image_processor.store(processor);
    state
        .conversion_slots
        .store(std::sync::Arc::new(std::sync::Arc::new(Semaphore::new(
            concurrency,
        ))));
    state
        .upload_job_slots
        .store(std::sync::Arc::new(std::sync::Arc::new(Semaphore::new(
            concurrency,
        ))));

    // `/readyz` and the OpenAPI example must not describe the configuration
    // that was running a moment ago.
    if let Some(document) = state.openapi.load_full() {
        let mut document = (*document).clone();
        crate::add_live_examples(&mut document, state);
        state.openapi.store(Some(std::sync::Arc::new(document)));
    }
    Ok(())
}

fn invalid_settings(error: impl std::fmt::Display) -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_settings",
        error.to_string(),
    )
}

async fn read_managed(data_dir: &Path) -> Result<SettingsFile, ApiError> {
    let path = SettingsFile::path(data_dir);
    match tokio::fs::read_to_string(&path).await {
        Ok(contents) => toml::from_str(&contents).map_err(ApiError::internal),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(SettingsFile::default()),
        Err(error) => Err(ApiError::internal(error)),
    }
}

async fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, ApiError> {
    match tokio::fs::read(path).await {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(ApiError::internal(error)),
    }
}

async fn write_bytes(path: PathBuf, bytes: Vec<u8>) -> Result<(), ApiError> {
    tokio::task::spawn_blocking(move || write_atomic(&path, &bytes))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::internal)
}

async fn restore(path: PathBuf, contents: Option<Vec<u8>>) -> Result<(), ApiError> {
    match contents {
        Some(bytes) => write_bytes(path, bytes).await,
        None => match tokio::fs::remove_file(path).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(ApiError::internal(error)),
        },
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    let temporary = path.with_extension("toml.tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary, path)?;
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    // The environment lock is process-global and deliberately held across the
    // test's awaits, so the test cannot race a configuration reload.
    #![allow(clippy::await_holding_lock)]

    use std::{path::PathBuf, process::Command, time::Duration};

    use axum::{
        Router,
        body::{Body, to_bytes},
        http::{HeaderMap, Request, StatusCode, header::ACCEPT, header::AUTHORIZATION},
    };
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use super::SettingsFile;
    use crate::{
        AppState, Config, app,
        model::RenditionFormat,
        test_env::{lock as env_lock, remove_var, set_var},
    };

    /// Remove an environment variable even when an assertion fails.
    struct RemoveEnvOnDrop(&'static str);

    impl Drop for RemoveEnvOnDrop {
        fn drop(&mut self) {
            remove_var(self.0);
        }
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

    fn clear_environment(data_dir: &std::path::Path) {
        remove_var("ATLAS_CONFIG");
        for (_, variable) in crate::config::SETTINGS_FIELDS {
            remove_var(variable);
        }
        set_var("ATLAS_API_TOKEN", "prototype-test-token");
        set_var("ATLAS_DATA_DIR", &data_dir.display().to_string());
    }

    fn request(method: &str, uri: &str, body: Option<Value>) -> Request<Body> {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(AUTHORIZATION, "Bearer prototype-test-token");
        match body {
            Some(body) => request
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
            None => request.body(Body::empty()).unwrap(),
        }
    }

    async fn send(router: &Router, request: Request<Body>) -> (StatusCode, Value) {
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    fn upload_request(content_type: &str, body: Vec<u8>) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri("/api/v1/images")
            .header(AUTHORIZATION, "Bearer prototype-test-token")
            .header("content-type", content_type)
            .body(Body::from(body))
            .unwrap()
    }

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
        let body = to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec();
        (status, headers, body)
    }

    fn write_test_image(path: &std::path::Path) -> Vec<u8> {
        let generated = Command::new("magick")
            .args(["-size", "640x480", "xc:red"])
            .arg(format!("PNG:{}", path.display()))
            .output()
            .unwrap();
        assert!(
            generated.status.success(),
            "could not generate the test image"
        );
        std::fs::read(path).unwrap()
    }

    #[tokio::test]
    async fn the_settings_api_applies_persists_and_reports_a_change() {
        let _guard = env_lock();
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        clear_environment(&data_dir);
        let state = AppState::new(test_config(data_dir.clone())).await.unwrap();
        let router = app(state.clone());

        let (status, initial) = send(&router, request("GET", "/api/v1/settings", None)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(initial["managed"], json!([]));
        assert_eq!(
            initial["settings"]["rendition_formats"],
            json!(["jpeg", "png", "webp", "avif", "jxl"])
        );

        let (status, changed) = send(
            &router,
            request(
                "PATCH",
                "/api/v1/settings",
                Some(json!({
                    "rendition_formats": ["webp"],
                    "variant_widths": [320],
                    "max_image_bytes": 1234,
                    "conversion_concurrency": 3
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{changed}");
        assert_eq!(changed["settings"]["rendition_formats"], json!(["webp"]));
        assert_eq!(changed["settings"]["variant_widths"], json!([320]));
        assert_eq!(changed["settings"]["max_image_bytes"], json!(1234));
        assert_eq!(changed["settings"]["conversion_concurrency"], json!(3));
        assert_eq!(
            changed["managed"],
            json!([
                "max_image_bytes",
                "variant_widths",
                "rendition_formats",
                "conversion_concurrency"
            ]),
            "the API says which fields it owns"
        );
        assert_eq!(state.config().max_image_bytes, 1234);
        assert_eq!(
            state.conversion_slots().available_permits(),
            3,
            "the live conversion semaphore was replaced"
        );
        let conversion = state.conversion_snapshot();
        assert_eq!(
            conversion.config.rendition_formats,
            vec![RenditionFormat::Webp]
        );
        assert_eq!(conversion.config.variant_widths, vec![320]);

        let settings_path = SettingsFile::path(&data_dir);
        let contents = std::fs::read_to_string(&settings_path).unwrap();
        assert!(contents.contains("rendition_formats"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&settings_path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600,
                "the managed file is private"
            );
        }

        let (status, ready) = send(&router, request("GET", "/readyz", None)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ready["formats"], json!(["webp"]));
        assert_eq!(ready["rendition_widths"], json!([320]));

        let (status, openapi) = send(&router, request("GET", "/api/v1/openapi.json", None)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            openapi["paths"]["/readyz"]["get"]["responses"]["200"]["content"]["application/json"]["example"]
                ["formats"],
            json!(["webp"])
        );

        // A restart goes through the same file: the effective configuration
        // loads it without the API having to stay alive.
        let reloaded = Config::from_env().unwrap();
        assert_eq!(reloaded.rendition_formats, vec![RenditionFormat::Webp]);
        assert_eq!(reloaded.variant_widths, vec![320]);
        assert_eq!(reloaded.max_image_bytes, 1234);
        assert_eq!(reloaded.conversion_concurrency, 3);
    }

    #[tokio::test]
    async fn invalid_settings_are_refused_and_the_file_is_rolled_back() {
        let _guard = env_lock();
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        clear_environment(&data_dir);
        let router = app(AppState::new(test_config(data_dir.clone())).await.unwrap());

        let (status, error) = send(
            &router,
            request(
                "PATCH",
                "/api/v1/settings",
                Some(json!({"rendition_formats": ["webp"], "variant_widths": [0]})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{error}");
        assert_eq!(error["error"]["code"], "invalid_settings");

        assert!(
            !SettingsFile::path(&data_dir).exists(),
            "a refused change must not leave a managed file behind"
        );
        let (status, current) = send(&router, request("GET", "/api/v1/settings", None)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            current["settings"]["rendition_formats"],
            json!(["jpeg", "png", "webp", "avif", "jxl"]),
            "the running configuration did not change"
        );
        assert_eq!(current["managed"], json!([]));
    }

    #[tokio::test]
    async fn deleting_managed_settings_returns_to_the_operator_configuration() {
        let _guard = env_lock();
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        clear_environment(&data_dir);
        let router = app(AppState::new(test_config(data_dir.clone())).await.unwrap());

        let (status, _) = send(
            &router,
            request(
                "PATCH",
                "/api/v1/settings",
                Some(json!({"rendition_formats": ["webp"]})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, cleared) = send(&router, request("DELETE", "/api/v1/settings", None)).await;
        assert_eq!(status, StatusCode::OK, "{cleared}");
        assert_eq!(cleared["managed"], json!([]));
        assert_eq!(
            cleared["settings"]["rendition_formats"],
            json!(["jpeg", "png", "webp", "avif", "jxl"])
        );
        assert!(!SettingsFile::path(&data_dir).exists());
    }

    #[tokio::test]
    async fn startup_only_fields_survive_a_settings_reload() {
        let _guard = env_lock();
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        clear_environment(&data_dir);
        let atlas = directory.path().join("atlas.toml");
        std::fs::write(
            &atlas,
            "id_length = 20\nlisten_addr = \"0.0.0.0:9999\"\nmagick_bin = \"not-magick\"\n",
        )
        .unwrap();
        let _cleanup = RemoveEnvOnDrop("ATLAS_CONFIG");
        set_var("ATLAS_CONFIG", &atlas.display().to_string());

        let state = AppState::new(test_config(data_dir)).await.unwrap();
        let router = app(state.clone());

        let (status, _) = send(
            &router,
            request(
                "PATCH",
                "/api/v1/settings",
                Some(json!({"rendition_formats": ["webp"]})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        assert_eq!(
            state.config().id_length,
            18,
            "an unrelated PATCH must not pick up a startup-only config edit"
        );
        assert_eq!(state.config().listen_addr, "127.0.0.1:0");
        assert_eq!(state.config().magick_bin, "magick");
    }

    #[tokio::test]
    async fn corrupt_managed_settings_can_be_cleared() {
        let _guard = env_lock();
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        clear_environment(&data_dir);
        let router = app(AppState::new(test_config(data_dir.clone())).await.unwrap());
        std::fs::write(SettingsFile::path(&data_dir), "this is not = [valid toml\n").unwrap();

        let (status, _) = send(&router, request("GET", "/api/v1/settings", None)).await;
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "a corrupt managed file has no readable effective values"
        );
        let (status, _) = send(
            &router,
            request(
                "PATCH",
                "/api/v1/settings",
                Some(json!({"rendition_formats": ["webp"]})),
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "PATCH cannot preserve fields it cannot parse"
        );

        let (status, cleared) = send(&router, request("DELETE", "/api/v1/settings", None)).await;
        assert_eq!(status, StatusCode::OK, "{cleared}");
        assert!(!SettingsFile::path(&data_dir).exists());

        let (status, current) = send(&router, request("GET", "/api/v1/settings", None)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(current["managed"], json!([]));
    }

    #[tokio::test]
    async fn delete_restores_the_managed_file_when_apply_fails() {
        let _guard = env_lock();
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        clear_environment(&data_dir);
        let router = app(AppState::new(test_config(data_dir.clone())).await.unwrap());
        let managed_path = SettingsFile::path(&data_dir);
        let managed = "rendition_formats = [\"webp\"]\n";
        std::fs::write(&managed_path, managed).unwrap();

        let atlas = directory.path().join("atlas.toml");
        std::fs::write(&atlas, "variant_widths = [0]\n").unwrap();
        let _cleanup = RemoveEnvOnDrop("ATLAS_CONFIG");
        set_var("ATLAS_CONFIG", &atlas.display().to_string());

        let (status, error) = send(&router, request("DELETE", "/api/v1/settings", None)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{error}");
        assert_eq!(error["error"]["code"], "invalid_settings");
        assert_eq!(
            std::fs::read_to_string(&managed_path).unwrap(),
            managed,
            "the file is restored when the operator configuration cannot be applied"
        );
    }

    #[tokio::test]
    async fn a_removed_format_stays_available_by_name_but_not_negotiation() {
        let _guard = env_lock();
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        clear_environment(&data_dir);
        let mut config = test_config(data_dir.clone());
        config.variant_widths = vec![320];
        config.rendition_formats = vec![RenditionFormat::Png, RenditionFormat::Webp];
        let router = app(AppState::new(config).await.unwrap());

        let image = write_test_image(&directory.path().join("source.png"));
        let (status, uploaded) = send(&router, upload_request("image/png", image)).await;
        assert_eq!(status, StatusCode::CREATED);
        let id = uploaded["id"].as_str().unwrap();

        let (status, _) = send(
            &router,
            request(
                "PATCH",
                "/api/v1/settings",
                Some(json!({"rendition_formats": ["webp"]})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, headers, _) =
            fetch_with(&router, &format!("/media/{id}/w320?format=png"), None).await;
        assert_eq!(status, StatusCode::OK, "an explicit format keeps working");
        assert_eq!(headers["content-type"], "image/png");

        let (status, _, _) =
            fetch_with(&router, &format!("/media/{id}/w320"), Some("image/png")).await;
        assert_eq!(
            status,
            StatusCode::NOT_ACCEPTABLE,
            "negotiation only considers the configured formats"
        );

        let (status, headers, _) =
            fetch_with(&router, &format!("/media/{id}/w320"), Some("*/*")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["content-type"], "image/webp");
    }

    #[tokio::test]
    async fn a_field_overridden_by_the_environment_is_refused() {
        let _guard = env_lock();
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("atlas");
        clear_environment(&data_dir);
        let _cleanup = RemoveEnvOnDrop("ATLAS_RENDITION_FORMATS");
        set_var("ATLAS_RENDITION_FORMATS", "png");
        let router = app(AppState::new(test_config(data_dir)).await.unwrap());

        let (status, error) = send(
            &router,
            request(
                "PATCH",
                "/api/v1/settings",
                Some(json!({"rendition_formats": ["webp"]})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{error}");
        assert_eq!(error["error"]["code"], "environment_override");
        assert!(
            error["error"]["message"]
                .as_str()
                .unwrap()
                .contains("rendition_formats")
        );

        let (status, current) = send(&router, request("GET", "/api/v1/settings", None)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            current["environment_overrides"],
            json!(["rendition_formats"])
        );
    }
}
