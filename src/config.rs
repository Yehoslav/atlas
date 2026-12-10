use std::{
    env, fs,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};

use crate::{
    ident::{DEFAULT_LENGTH, MAX_LENGTH, MIN_LENGTH},
    model::RenditionFormat,
};

/// The private file the settings API writes inside the data directory.
///
/// It is deliberately separate from `atlas.toml`, which belongs to the
/// operator: Atlas can replace this file atomically without destroying
/// comments or fighting a read-only deployment config.
pub(crate) const MANAGED_SETTINGS_FILE: &str = "settings.toml";

/// Every setting the API may manage, paired with the environment variable that
/// overrides it. Startup-only shape (`listen_addr`, `data_dir`, `id_length`,
/// `magick_bin`) and secrets are deliberately absent.
pub(crate) const SETTINGS_FIELDS: &[(&str, &str)] = &[
    ("max_image_bytes", "ATLAS_MAX_IMAGE_BYTES"),
    ("max_document_bytes", "ATLAS_MAX_DOCUMENT_BYTES"),
    ("max_video_bytes", "ATLAS_MAX_VIDEO_BYTES"),
    ("max_consumer_data_bytes", "ATLAS_MAX_CONSUMER_DATA_BYTES"),
    ("backup_upload_max_bytes", "ATLAS_BACKUP_UPLOAD_MAX_BYTES"),
    ("min_free_bytes", "ATLAS_MIN_FREE_BYTES"),
    ("max_image_pixels", "ATLAS_MAX_IMAGE_PIXELS"),
    ("max_image_dimension", "ATLAS_MAX_IMAGE_DIMENSION"),
    ("variant_widths", "ATLAS_VARIANT_WIDTHS"),
    ("rendition_formats", "ATLAS_RENDITION_FORMATS"),
    ("magick_timeout_secs", "ATLAS_MAGICK_TIMEOUT_SECS"),
    (
        "image_processing_timeout_secs",
        "ATLAS_IMAGE_PROCESSING_TIMEOUT_SECS",
    ),
    ("max_animation_frames", "ATLAS_MAX_ANIMATION_FRAMES"),
    ("max_animation_pixels", "ATLAS_MAX_ANIMATION_PIXELS"),
    (
        "animation_processing_timeout_secs",
        "ATLAS_ANIMATION_PROCESSING_TIMEOUT_SECS",
    ),
    ("conversion_concurrency", "ATLAS_CONVERSION_CONCURRENCY"),
    ("trash_retention_days", "ATLAS_TRASH_RETENTION_DAYS"),
];

/// The API-managed layer of the configuration.
///
/// Only fields present here override `atlas.toml`; a missing field leaves the
/// operator's value alone. Environment variables still override this layer, so
/// an operator retains the emergency override.
#[derive(Clone, Debug, Default, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SettingsFile {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) max_image_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) max_document_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) max_video_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) max_consumer_data_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) backup_upload_max_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) min_free_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) max_image_pixels: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) max_image_dimension: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) variant_widths: Option<Vec<u32>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) rendition_formats: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) magick_timeout_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) image_processing_timeout_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) max_animation_frames: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) max_animation_pixels: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) animation_processing_timeout_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) conversion_concurrency: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) trash_retention_days: Option<u64>,
}

impl SettingsFile {
    pub(crate) fn path(data_dir: &Path) -> PathBuf {
        data_dir.join(MANAGED_SETTINGS_FILE)
    }

    pub(crate) fn load_from(data_dir: &Path) -> Result<Self, String> {
        let path = Self::path(data_dir);
        match fs::read_to_string(&path) {
            Ok(contents) => toml::from_str(&contents)
                .map_err(|error| format!("invalid settings file {}: {error}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(format!(
                "cannot read settings file {}: {error}",
                path.display()
            )),
        }
    }

    pub(crate) fn managed_field_names(&self) -> Vec<&'static str> {
        SETTINGS_FIELDS
            .iter()
            .filter(|(name, _)| self.is_set(name))
            .map(|(name, _)| *name)
            .collect()
    }

    fn is_set(&self, name: &str) -> bool {
        match name {
            "max_image_bytes" => self.max_image_bytes.is_some(),
            "max_document_bytes" => self.max_document_bytes.is_some(),
            "max_video_bytes" => self.max_video_bytes.is_some(),
            "max_consumer_data_bytes" => self.max_consumer_data_bytes.is_some(),
            "backup_upload_max_bytes" => self.backup_upload_max_bytes.is_some(),
            "min_free_bytes" => self.min_free_bytes.is_some(),
            "max_image_pixels" => self.max_image_pixels.is_some(),
            "max_image_dimension" => self.max_image_dimension.is_some(),
            "variant_widths" => self.variant_widths.is_some(),
            "rendition_formats" => self.rendition_formats.is_some(),
            "magick_timeout_secs" => self.magick_timeout_secs.is_some(),
            "image_processing_timeout_secs" => self.image_processing_timeout_secs.is_some(),
            "max_animation_frames" => self.max_animation_frames.is_some(),
            "max_animation_pixels" => self.max_animation_pixels.is_some(),
            "animation_processing_timeout_secs" => self.animation_processing_timeout_secs.is_some(),
            "conversion_concurrency" => self.conversion_concurrency.is_some(),
            "trash_retention_days" => self.trash_retention_days.is_some(),
            _ => false,
        }
    }

    /// Apply the fields a PATCH sent; absent fields leave the managed value
    /// alone.
    pub(crate) fn apply(&mut self, patch: &Self) {
        macro_rules! apply {
            ($($field:ident),* $(,)?) => {
                $(
                    if let Some(value) = patch.$field.clone() {
                        self.$field = Some(value);
                    }
                )*
            };
        }
        apply!(
            max_image_bytes,
            max_document_bytes,
            max_video_bytes,
            max_consumer_data_bytes,
            backup_upload_max_bytes,
            min_free_bytes,
            max_image_pixels,
            max_image_dimension,
            variant_widths,
            rendition_formats,
            magick_timeout_secs,
            image_processing_timeout_secs,
            max_animation_frames,
            max_animation_pixels,
            animation_processing_timeout_secs,
            conversion_concurrency,
            trash_retention_days,
        );
    }
}

/// The environment variable that overrides one managed field.
pub(crate) fn environment_variable(name: &str) -> Option<&'static str> {
    SETTINGS_FIELDS
        .iter()
        .find(|(field, _)| *field == name)
        .map(|(_, variable)| *variable)
}

/// Settings that environment variables currently override.
pub(crate) fn environment_overrides() -> Vec<&'static str> {
    SETTINGS_FIELDS
        .iter()
        .filter(|(_, variable)| env::var_os(variable).is_some())
        .map(|(name, _)| *name)
        .collect()
}

#[derive(Clone, Debug)]
pub struct Config {
    pub listen_addr: String,
    pub data_dir: PathBuf,
    /// The token from `ATLAS_API_TOKEN`.
    ///
    /// It is required on a fresh instance and seeds the first hashed token
    /// row. After that the stored tokens are the live credential set, so a
    /// later start may omit the environment value; it is only used again as a
    /// recovery seed when no stored token is active.
    pub api_token: Option<String>,
    /// Explicit acknowledgement that the API may be reached from another
    /// host. Local-only is the default.
    pub api_exposed: bool,
    pub id_length: usize,
    pub max_image_bytes: u64,
    pub max_document_bytes: u64,
    /// Video files are stored untouched, so their cap is separate from the
    /// document default and can be far larger.
    pub max_video_bytes: u64,
    pub max_consumer_data_bytes: u64,
    /// The largest restore archive Atlas will accept, streamed to staging.
    /// Must exceed the source instance's data size; 0 is not allowed.
    pub backup_upload_max_bytes: u64,
    /// Free space the data volume must keep before an upload is refused.
    /// Zero disables the check.
    pub min_free_bytes: u64,
    pub max_image_pixels: u64,
    pub max_image_dimension: u32,
    pub variant_widths: Vec<u32>,
    /// The rendition formats this instance generates. A deployment that only
    /// serves WebP need not store four other encodings of every picture.
    pub rendition_formats: Vec<RenditionFormat>,
    pub magick_bin: String,
    pub magick_timeout: Duration,
    pub image_processing_timeout: Duration,
    /// How many frames one animation may hold. Counted from the container
    /// before anything decodes, and again from ImageMagick's report.
    pub max_animation_frames: u32,
    /// Frames times canvas pixels: what decoding a whole animation costs.
    /// The per-frame limits above apply to every frame as well.
    pub max_animation_pixels: u64,
    /// The whole conversion of one animation, every width included.
    pub animation_processing_timeout: Duration,
    pub conversion_concurrency: usize,
    pub trash_retention_days: u32,
}

impl Config {
    /// Load a local `.env` file, if there is one.
    ///
    /// The file is a convenience for development: its values fill in what the
    /// environment does not already provide, so a real environment variable
    /// always wins. A missing file is not an error — most deployments set
    /// their variables some other way — but a malformed one is reported rather
    /// than silently half-read.
    ///
    /// The path is `ATLAS_ENV_FILE` when set, and `.env` in the working
    /// directory otherwise.
    pub fn load_local_env() -> Result<(), String> {
        let path = match env::var("ATLAS_ENV_FILE") {
            Ok(path) => PathBuf::from(path),
            Err(env::VarError::NotPresent) => PathBuf::from(".env"),
            Err(error) => return Err(format!("cannot read ATLAS_ENV_FILE: {error}")),
        };
        if !path.is_file() {
            return Ok(());
        }
        // `from_path` keeps the value already in the environment and only fills
        // in what is missing, which is the precedence this wants: a real
        // environment variable wins over the file, and the file wins over the
        // defaults.
        dotenvy::from_path(&path)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))
    }

    pub fn from_env() -> Result<Self, String> {
        Self::from_env_with(None)
    }

    fn from_env_with(fallback_api_token: Option<&str>) -> Result<Self, String> {
        // The API token is deliberately excluded from the TOML file: secrets
        // stay in the environment and never live in a file that could be
        // committed. A fresh instance requires it; once a token is stored the
        // environment value may be omitted.
        let api_token = match env::var("ATLAS_API_TOKEN") {
            Ok(value) if value.trim().is_empty() => None,
            Ok(value) => Some(value.trim().to_owned()),
            Err(env::VarError::NotPresent) => {
                fallback_api_token.map(|token| token.trim().to_owned())
            }
            Err(error) => return Err(format!("cannot read ATLAS_API_TOKEN: {error}")),
        };

        let file = match env::var("ATLAS_CONFIG") {
            Ok(path) => FileConfig::load(Path::new(&path))?,
            Err(env::VarError::NotPresent) => FileConfig::default(),
            Err(error) => return Err(format!("cannot read ATLAS_CONFIG: {error}")),
        };

        let api_exposed = setting(&file.api_exposed, "ATLAS_API_EXPOSED", false, parse_bool)?;
        if api_exposed
            && let Some(token) = api_token.as_deref()
            && token.len() < 32
        {
            return Err(
                "ATLAS_API_TOKEN must be at least 32 characters when ATLAS_API_EXPOSED=true"
                    .to_owned(),
            );
        }

        let data_dir = setting(
            &file.data_dir,
            "ATLAS_DATA_DIR",
            PathBuf::from("./data"),
            parse_path,
        )?;
        let managed = SettingsFile::load_from(&data_dir)?;

        let max_image_dimension = setting_with(
            &file.max_image_dimension,
            &managed.max_image_dimension,
            "ATLAS_MAX_IMAGE_DIMENSION",
            12_000,
            parse_u32,
        )?;
        if max_image_dimension == 0 {
            return Err("ATLAS_MAX_IMAGE_DIMENSION must be greater than zero".to_owned());
        }
        let id_length = setting(
            &file.id_length,
            "ATLAS_ID_LENGTH",
            DEFAULT_LENGTH,
            parse_usize,
        )?;
        if !(MIN_LENGTH..=MAX_LENGTH).contains(&id_length) {
            return Err(format!(
                "ATLAS_ID_LENGTH must be between {MIN_LENGTH} and {MAX_LENGTH}"
            ));
        }
        let variant_widths = variant_widths(&file, &managed, max_image_dimension)?;
        let rendition_formats = rendition_formats(&file, &managed)?;

        Ok(Self {
            listen_addr: setting(
                &file.listen_addr,
                "ATLAS_LISTEN_ADDR",
                "127.0.0.1:3000".to_owned(),
                parse_string,
            )?,
            data_dir,
            api_token,
            api_exposed,
            id_length,
            max_image_bytes: positive(
                setting_with(
                    &file.max_image_bytes,
                    &managed.max_image_bytes,
                    "ATLAS_MAX_IMAGE_BYTES",
                    20 * 1024 * 1024,
                    parse_u64,
                )?,
                "ATLAS_MAX_IMAGE_BYTES",
            )?,
            max_document_bytes: positive(
                setting_with(
                    &file.max_document_bytes,
                    &managed.max_document_bytes,
                    "ATLAS_MAX_DOCUMENT_BYTES",
                    50 * 1024 * 1024,
                    parse_u64,
                )?,
                "ATLAS_MAX_DOCUMENT_BYTES",
            )?,
            max_video_bytes: positive(
                setting_with(
                    &file.max_video_bytes,
                    &managed.max_video_bytes,
                    "ATLAS_MAX_VIDEO_BYTES",
                    512 * 1024 * 1024,
                    parse_u64,
                )?,
                "ATLAS_MAX_VIDEO_BYTES",
            )?,
            max_consumer_data_bytes: positive(
                setting_with(
                    &file.max_consumer_data_bytes,
                    &managed.max_consumer_data_bytes,
                    "ATLAS_MAX_CONSUMER_DATA_BYTES",
                    64 * 1024,
                    parse_u64,
                )?,
                "ATLAS_MAX_CONSUMER_DATA_BYTES",
            )?,
            backup_upload_max_bytes: positive(
                setting_with(
                    &file.backup_upload_max_bytes,
                    &managed.backup_upload_max_bytes,
                    "ATLAS_BACKUP_UPLOAD_MAX_BYTES",
                    4 * 1024 * 1024 * 1024,
                    parse_u64,
                )?,
                "ATLAS_BACKUP_UPLOAD_MAX_BYTES",
            )?,
            min_free_bytes: setting_with(
                &file.min_free_bytes,
                &managed.min_free_bytes,
                "ATLAS_MIN_FREE_BYTES",
                1024 * 1024 * 1024,
                parse_u64,
            )?,
            max_image_pixels: positive(
                setting_with(
                    &file.max_image_pixels,
                    &managed.max_image_pixels,
                    "ATLAS_MAX_IMAGE_PIXELS",
                    40_000_000,
                    parse_u64,
                )?,
                "ATLAS_MAX_IMAGE_PIXELS",
            )?,
            max_image_dimension,
            variant_widths,
            rendition_formats,
            magick_bin: setting(
                &file.magick_bin,
                "ATLAS_MAGICK_BIN",
                "magick".to_owned(),
                parse_string,
            )?,
            magick_timeout: Duration::from_secs(positive(
                setting_with(
                    &file.magick_timeout_secs,
                    &managed.magick_timeout_secs,
                    "ATLAS_MAGICK_TIMEOUT_SECS",
                    45,
                    parse_u64,
                )?,
                "ATLAS_MAGICK_TIMEOUT_SECS",
            )?),
            image_processing_timeout: Duration::from_secs(positive(
                setting_with(
                    &file.image_processing_timeout_secs,
                    &managed.image_processing_timeout_secs,
                    "ATLAS_IMAGE_PROCESSING_TIMEOUT_SECS",
                    120,
                    parse_u64,
                )?,
                "ATLAS_IMAGE_PROCESSING_TIMEOUT_SECS",
            )?),
            max_animation_frames: {
                let frames = setting_with(
                    &file.max_animation_frames,
                    &managed.max_animation_frames,
                    "ATLAS_MAX_ANIMATION_FRAMES",
                    300,
                    parse_u32,
                )?;
                if frames == 0 {
                    return Err("ATLAS_MAX_ANIMATION_FRAMES must be greater than zero".to_owned());
                }
                frames
            },
            // Sized to the ImageMagick resource limits every conversion runs
            // under: coalescing keeps the decoded frames and their coalesced
            // copies at once, and past roughly 25 million pixels the pixel
            // cache no longer fits.
            max_animation_pixels: positive(
                setting_with(
                    &file.max_animation_pixels,
                    &managed.max_animation_pixels,
                    "ATLAS_MAX_ANIMATION_PIXELS",
                    24_000_000,
                    parse_u64,
                )?,
                "ATLAS_MAX_ANIMATION_PIXELS",
            )?,
            animation_processing_timeout: Duration::from_secs(positive(
                setting_with(
                    &file.animation_processing_timeout_secs,
                    &managed.animation_processing_timeout_secs,
                    "ATLAS_ANIMATION_PROCESSING_TIMEOUT_SECS",
                    120,
                    parse_u64,
                )?,
                "ATLAS_ANIMATION_PROCESSING_TIMEOUT_SECS",
            )?),
            conversion_concurrency: {
                let concurrency = setting_with(
                    &file.conversion_concurrency,
                    &managed.conversion_concurrency,
                    "ATLAS_CONVERSION_CONCURRENCY",
                    1,
                    parse_usize,
                )?;
                if !(1..=MAX_CONVERSION_CONCURRENCY).contains(&concurrency) {
                    return Err(format!(
                        "ATLAS_CONVERSION_CONCURRENCY must be between 1 and {MAX_CONVERSION_CONCURRENCY}"
                    ));
                }
                concurrency
            },
            trash_retention_days: u32::try_from(positive(
                setting_with(
                    &file.trash_retention_days,
                    &managed.trash_retention_days,
                    "ATLAS_TRASH_RETENTION_DAYS",
                    30,
                    parse_u64,
                )?,
                "ATLAS_TRASH_RETENTION_DAYS",
            )?)
            .map_err(|_| "ATLAS_TRASH_RETENTION_DAYS must fit in 32 bits".to_owned())?,
        })
    }

    /// Reload the live settings while preserving the shape the process was
    /// started with.
    ///
    /// `from_env` re-reads `atlas.toml` and the environment, which is what the
    /// managed layer needs. Startup-only fields are not part of the settings
    /// API, so an unrelated PATCH must not pick up an operator edit to them.
    pub(crate) fn reload(&self) -> Result<Self, String> {
        let mut next = Self::from_env_with(self.api_token.as_deref())?;
        next.listen_addr = self.listen_addr.clone();
        next.data_dir = self.data_dir.clone();
        next.api_token = self.api_token.clone();
        next.api_exposed = self.api_exposed;
        next.id_length = self.id_length;
        next.magick_bin = self.magick_bin.clone();
        Ok(next)
    }
}

#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    listen_addr: Option<String>,
    data_dir: Option<PathBuf>,
    api_exposed: Option<bool>,
    id_length: Option<usize>,
    max_image_bytes: Option<u64>,
    max_document_bytes: Option<u64>,
    max_video_bytes: Option<u64>,
    max_consumer_data_bytes: Option<u64>,
    backup_upload_max_bytes: Option<u64>,
    min_free_bytes: Option<u64>,
    max_image_pixels: Option<u64>,
    max_image_dimension: Option<u32>,
    variant_widths: Option<Vec<u32>>,
    rendition_formats: Option<Vec<String>>,
    magick_bin: Option<String>,
    magick_timeout_secs: Option<u64>,
    image_processing_timeout_secs: Option<u64>,
    max_animation_frames: Option<u32>,
    max_animation_pixels: Option<u64>,
    animation_processing_timeout_secs: Option<u64>,
    conversion_concurrency: Option<usize>,
    trash_retention_days: Option<u64>,
}

const MAX_CONVERSION_CONCURRENCY: usize = 8;

impl FileConfig {
    fn load(path: &Path) -> Result<Self, String> {
        let contents = fs::read_to_string(path)
            .map_err(|error| format!("cannot read config file: {error}"))?;
        toml::from_str(&contents)
            .map_err(|error| format!("invalid config file {}: {error}", path.display()))
    }
}

/// Resolve one setting: the environment variable wins, then the config file,
/// then the built-in default.
fn setting<T: Clone>(
    from_file: &Option<T>,
    variable: &str,
    default: T,
    parse: fn(&str) -> Result<T, String>,
) -> Result<T, String> {
    match env::var(variable) {
        Ok(value) => parse(&value).map_err(|error| format!("{variable} {error}")),
        Err(env::VarError::NotPresent) => Ok(from_file.clone().unwrap_or(default)),
        Err(error) => Err(format!("cannot read {variable}: {error}")),
    }
}

/// Resolve a setting the API may manage: environment, then the managed file,
/// then `atlas.toml`, then the built-in default.
fn setting_with<T: Clone>(
    from_file: &Option<T>,
    from_managed: &Option<T>,
    variable: &str,
    default: T,
    parse: fn(&str) -> Result<T, String>,
) -> Result<T, String> {
    match env::var(variable) {
        Ok(value) => parse(&value).map_err(|error| format!("{variable} {error}")),
        Err(env::VarError::NotPresent) => Ok(from_managed
            .clone()
            .or_else(|| from_file.clone())
            .unwrap_or(default)),
        Err(error) => Err(format!("cannot read {variable}: {error}")),
    }
}

fn variant_widths(
    file: &FileConfig,
    managed: &SettingsFile,
    max_image_dimension: u32,
) -> Result<Vec<u32>, String> {
    let widths = match env::var("ATLAS_VARIANT_WIDTHS") {
        Ok(value) => value
            .split(',')
            .map(|item| item.trim().parse::<u32>())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| {
                "ATLAS_VARIANT_WIDTHS must be a comma-separated list of widths".to_owned()
            })?,
        Err(env::VarError::NotPresent) => {
            match managed
                .variant_widths
                .clone()
                .or_else(|| file.variant_widths.clone())
            {
                Some(widths) => widths,
                None => [320, 640, 960, 1280]
                    .into_iter()
                    .filter(|width| *width <= max_image_dimension)
                    .collect(),
            }
        }
        Err(error) => return Err(format!("cannot read ATLAS_VARIANT_WIDTHS: {error}")),
    };

    let mut widths = widths;
    widths.sort_unstable();
    widths.dedup();
    if widths.is_empty()
        || widths.len() > 8
        || widths
            .iter()
            .any(|width| *width == 0 || *width > max_image_dimension)
    {
        return Err(
            "ATLAS_VARIANT_WIDTHS must contain 1 to 8 positive widths within the image dimension limit"
                .to_owned(),
        );
    }
    Ok(widths)
}

/// The rendition formats this instance generates.
///
/// The default is every format Atlas can write, so an existing deployment
/// behaves exactly as it did before the setting existed. A subset is kept in
/// the canonical [`RenditionFormat::ALL`] order rather than the order it was
/// written in: it is a set, duplicates collapse, and a stable order keeps
/// `/readyz` and the generated OpenAPI example from moving on their own.
fn rendition_formats(
    file: &FileConfig,
    managed: &SettingsFile,
) -> Result<Vec<RenditionFormat>, String> {
    let default = RenditionFormat::ALL
        .iter()
        .map(|format| format.key().to_owned())
        .collect();
    let values = setting_with(
        &file.rendition_formats,
        &managed.rendition_formats,
        "ATLAS_RENDITION_FORMATS",
        default,
        |value| {
            Ok(value
                .split(',')
                .map(|item| item.trim().to_owned())
                .collect())
        },
    )?;
    if values.is_empty() {
        return Err("ATLAS_RENDITION_FORMATS must name at least one format".to_owned());
    }

    let mut configured = Vec::with_capacity(values.len());
    for value in values {
        let Some(format) = RenditionFormat::from_key(&value.to_ascii_lowercase()) else {
            return Err(format!(
                "ATLAS_RENDITION_FORMATS contains unknown format {value:?}; \
                 expected jpeg, png, webp, avif or jxl"
            ));
        };
        configured.push(format);
    }
    Ok(RenditionFormat::ALL
        .into_iter()
        .filter(|format| configured.contains(format))
        .collect())
}

fn parse_string(value: &str) -> Result<String, String> {
    Ok(value.to_owned())
}

fn parse_path(value: &str) -> Result<PathBuf, String> {
    Ok(PathBuf::from(value))
}

fn parse_bool(value: &str) -> Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err("must be true or false".to_owned()),
    }
}

fn positive(value: u64, name: &str) -> Result<u64, String> {
    if value == 0 {
        return Err(format!("{name} must be greater than zero"));
    }
    Ok(value)
}

fn parse_u64(value: &str) -> Result<u64, String> {
    value
        .parse()
        .map_err(|_| "must be an unsigned integer".to_owned())
}

fn parse_u32(value: &str) -> Result<u32, String> {
    let value = parse_u64(value)?;
    u32::try_from(value).map_err(|_| "value is too large".to_owned())
}

fn parse_usize(value: &str) -> Result<usize, String> {
    value
        .parse()
        .map_err(|_| "must be a non-negative integer".to_owned())
}

#[cfg(test)]
mod tests {
    use std::sync::OnceLock;

    use super::Config;
    use crate::{
        model::RenditionFormat,
        test_env::{lock as env_lock, remove_var, set_var},
    };

    /// A local `.env` file supplies values, but never overrules the
    /// environment: an operator who exports a variable means it.
    #[test]
    fn a_local_env_file_supplies_values_without_overriding_the_environment() {
        let _guard = env_lock();
        base_env();
        remove_var("ATLAS_LISTEN_ADDR");
        remove_var("ATLAS_ID_LENGTH");

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(".env");
        std::fs::write(
            &path,
            "ATLAS_LISTEN_ADDR=127.0.0.1:9999\nATLAS_ID_LENGTH=20\n",
        )
        .unwrap();
        set_var("ATLAS_ENV_FILE", &path.display().to_string());

        Config::load_local_env().unwrap();
        assert_eq!(
            std::env::var("ATLAS_LISTEN_ADDR").unwrap(),
            "127.0.0.1:9999",
            "the file fills in what the environment does not"
        );
        assert_eq!(std::env::var("ATLAS_ID_LENGTH").unwrap(), "20");

        // Now the environment has an opinion.
        set_var("ATLAS_LISTEN_ADDR", "127.0.0.1:8888");
        Config::load_local_env().unwrap();
        assert_eq!(
            std::env::var("ATLAS_LISTEN_ADDR").unwrap(),
            "127.0.0.1:8888",
            "the environment wins over the file"
        );

        remove_var("ATLAS_ENV_FILE");
        remove_var("ATLAS_LISTEN_ADDR");
        remove_var("ATLAS_ID_LENGTH");
    }

    #[test]
    fn a_missing_env_file_is_not_an_error() {
        let _guard = env_lock();
        base_env();
        set_var("ATLAS_ENV_FILE", "/nonexistent/atlas/.env");
        assert!(Config::load_local_env().is_ok());
        remove_var("ATLAS_ENV_FILE");
    }

    #[test]
    fn a_malformed_env_file_is_reported_rather_than_half_read() {
        let _guard = env_lock();
        base_env();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(".env");
        std::fs::write(&path, "this line has no equals sign\n").unwrap();
        set_var("ATLAS_ENV_FILE", &path.display().to_string());

        let error = Config::load_local_env().unwrap_err();
        assert!(
            error.contains(".env"),
            "the message should name the file: {error}"
        );
        remove_var("ATLAS_ENV_FILE");
    }

    /// Environment variables are process-global, so tests that set them must
    /// not run concurrently.
    fn write_config(directory: &std::path::Path, contents: &str) -> std::path::PathBuf {
        let path = directory.join("atlas.toml");
        std::fs::write(&path, contents).unwrap();
        path
    }

    fn base_env() {
        set_var("ATLAS_API_TOKEN", "test-token");
        for name in [
            "ATLAS_LISTEN_ADDR",
            "ATLAS_DATA_DIR",
            "ATLAS_ID_LENGTH",
            "ATLAS_MAX_IMAGE_BYTES",
            "ATLAS_MAX_DOCUMENT_BYTES",
            "ATLAS_MAX_VIDEO_BYTES",
            "ATLAS_MAX_CONSUMER_DATA_BYTES",
            "ATLAS_BACKUP_UPLOAD_MAX_BYTES",
            "ATLAS_MIN_FREE_BYTES",
            "ATLAS_MAX_IMAGE_PIXELS",
            "ATLAS_MAX_IMAGE_DIMENSION",
            "ATLAS_VARIANT_WIDTHS",
            "ATLAS_RENDITION_FORMATS",
            "ATLAS_MAGICK_BIN",
            "ATLAS_MAGICK_TIMEOUT_SECS",
            "ATLAS_IMAGE_PROCESSING_TIMEOUT_SECS",
            "ATLAS_MAX_ANIMATION_FRAMES",
            "ATLAS_MAX_ANIMATION_PIXELS",
            "ATLAS_ANIMATION_PROCESSING_TIMEOUT_SECS",
            "ATLAS_CONVERSION_CONCURRENCY",
            "ATLAS_TRASH_RETENTION_DAYS",
        ] {
            remove_var(name);
        }
        remove_var("ATLAS_CONFIG");
        remove_var("ATLAS_API_EXPOSED");
        // Point every test at a private data directory so a developer's real
        // `data/settings.toml` cannot leak into the assertions.
        set_var("ATLAS_DATA_DIR", &isolated_data_dir().display().to_string());
    }

    fn isolated_data_dir() -> std::path::PathBuf {
        static DIRECTORY: OnceLock<tempfile::TempDir> = OnceLock::new();
        DIRECTORY
            .get_or_init(|| tempfile::tempdir().unwrap())
            .path()
            .to_path_buf()
    }

    #[test]
    fn token_parsing_is_optional_but_exposed_tokens_must_be_long() {
        let _guard = env_lock();
        base_env();
        remove_var("ATLAS_API_TOKEN");
        let config = Config::from_env().unwrap();
        assert!(
            config.api_token.is_none(),
            "Config parsing does not know whether the database was bootstrapped"
        );
        assert!(!config.api_exposed);

        set_var("ATLAS_API_EXPOSED", "true");
        assert!(
            Config::from_env().unwrap().api_token.is_none(),
            "the first-start requirement is enforced once the database is open"
        );

        set_var("ATLAS_API_TOKEN", "too-short");
        let error = Config::from_env().unwrap_err();
        assert!(error.contains("32 characters"), "{error}");

        set_var("ATLAS_API_TOKEN", "0123456789abcdef0123456789abcdef");
        let config = Config::from_env().unwrap();
        assert!(config.api_exposed);
        assert_eq!(
            config.api_token.as_deref(),
            Some("0123456789abcdef0123456789abcdef")
        );

        remove_var("ATLAS_API_EXPOSED");
    }

    #[test]
    fn reload_keeps_the_exposed_token_when_the_environment_is_gone() {
        let _guard = env_lock();
        base_env();
        set_var("ATLAS_API_TOKEN", "0123456789abcdef0123456789abcdef");
        set_var("ATLAS_API_EXPOSED", "true");
        let config = Config::from_env().unwrap();

        remove_var("ATLAS_API_TOKEN");
        remove_var("ATLAS_API_EXPOSED");
        let reloaded = config.reload().unwrap();
        assert!(reloaded.api_exposed);
        assert_eq!(
            reloaded.api_token.as_deref(),
            Some("0123456789abcdef0123456789abcdef")
        );
    }

    #[test]
    fn exposed_api_can_come_from_the_config_file() {
        let _guard = env_lock();
        base_env();
        set_var("ATLAS_API_TOKEN", "0123456789abcdef0123456789abcdef");
        let directory = tempfile::tempdir().unwrap();
        let path = write_config(directory.path(), "api_exposed = true\n");
        set_var("ATLAS_CONFIG", &path.display().to_string());

        assert!(Config::from_env().unwrap().api_exposed);

        set_var("ATLAS_API_EXPOSED", "false");
        assert!(
            !Config::from_env().unwrap().api_exposed,
            "the environment wins over the file"
        );
    }

    #[test]
    fn defaults_apply_without_config_file() {
        let _guard = env_lock();
        base_env();
        let config = Config::from_env().unwrap();
        assert_eq!(config.listen_addr, "127.0.0.1:3000");
        assert_eq!(config.id_length, super::DEFAULT_LENGTH);
        assert_eq!(config.max_video_bytes, 512 * 1024 * 1024);
        assert_eq!(config.max_consumer_data_bytes, 64 * 1024);
        assert_eq!(config.backup_upload_max_bytes, 4 * 1024 * 1024 * 1024);
        assert_eq!(config.variant_widths, vec![320, 640, 960, 1280]);
        assert_eq!(config.conversion_concurrency, 1);
    }

    #[test]
    fn config_file_supplies_values() {
        let _guard = env_lock();
        base_env();
        let directory = tempfile::tempdir().unwrap();
        let path = write_config(
            directory.path(),
            r#"
            id_length = 20
            listen_addr = "0.0.0.0:9000"
            variant_widths = [400, 800]
            max_image_bytes = 1234
            max_video_bytes = 5678
            max_consumer_data_bytes = 8192
            backup_upload_max_bytes = 12345
            min_free_bytes = 4096
            conversion_concurrency = 3
            "#,
        );
        set_var("ATLAS_CONFIG", &path.display().to_string());

        let config = Config::from_env().unwrap();
        assert_eq!(config.id_length, 20);
        assert_eq!(config.listen_addr, "0.0.0.0:9000");
        assert_eq!(config.variant_widths, vec![400, 800]);
        assert_eq!(config.max_image_bytes, 1234);
        assert_eq!(config.max_video_bytes, 5678);
        assert_eq!(config.max_consumer_data_bytes, 8192);
        assert_eq!(config.backup_upload_max_bytes, 12345);
        assert_eq!(config.min_free_bytes, 4096);
        assert_eq!(config.conversion_concurrency, 3);
    }

    #[test]
    fn environment_overrides_config_file() {
        let _guard = env_lock();
        base_env();
        let directory = tempfile::tempdir().unwrap();
        let path = write_config(
            directory.path(),
            r#"
            id_length = 20
            listen_addr = "0.0.0.0:9000"
            "#,
        );
        set_var("ATLAS_CONFIG", &path.display().to_string());
        set_var("ATLAS_ID_LENGTH", "14");
        set_var("ATLAS_LISTEN_ADDR", "127.0.0.1:4321");

        let config = Config::from_env().unwrap();
        assert_eq!(config.id_length, 14);
        assert_eq!(config.listen_addr, "127.0.0.1:4321");
    }

    #[test]
    fn unknown_file_keys_are_rejected() {
        let _guard = env_lock();
        base_env();
        let directory = tempfile::tempdir().unwrap();
        let path = write_config(directory.path(), "api_token = \"leaked\"\n");
        set_var("ATLAS_CONFIG", &path.display().to_string());
        assert!(Config::from_env().is_err());
    }

    #[test]
    fn id_length_must_be_in_range() {
        let _guard = env_lock();
        base_env();
        for value in ["4", "64", "-1"] {
            set_var("ATLAS_ID_LENGTH", value);
            assert!(Config::from_env().is_err(), "accepted {value}");
        }
    }

    #[test]
    fn non_positive_limits_are_rejected() {
        let _guard = env_lock();
        base_env();
        set_var("ATLAS_MAX_IMAGE_BYTES", "0");
        assert!(Config::from_env().is_err());
    }

    #[test]
    fn conversion_concurrency_is_bounded_and_environment_overrides_file() {
        let _guard = env_lock();
        base_env();
        let directory = tempfile::tempdir().unwrap();
        let path = write_config(directory.path(), "conversion_concurrency = 3\n");
        set_var("ATLAS_CONFIG", &path.display().to_string());
        set_var("ATLAS_CONVERSION_CONCURRENCY", "2");
        assert_eq!(Config::from_env().unwrap().conversion_concurrency, 2);

        for value in ["0", "9", "many"] {
            set_var("ATLAS_CONVERSION_CONCURRENCY", value);
            assert!(
                Config::from_env().is_err(),
                "accepted invalid concurrency {value}"
            );
        }
    }

    #[test]
    fn malformed_numeric_environment_value_is_rejected() {
        let _guard = env_lock();
        base_env();
        set_var("ATLAS_MAX_IMAGE_PIXELS", "lots");
        let error = Config::from_env().unwrap_err();
        assert!(error.contains("ATLAS_MAX_IMAGE_PIXELS"), "{error}");
    }

    #[test]
    fn data_dir_comes_from_environment_or_file() {
        let _guard = env_lock();
        base_env();
        remove_var("ATLAS_DATA_DIR");
        assert_eq!(
            Config::from_env().unwrap().data_dir,
            std::path::PathBuf::from("./data")
        );

        set_var("ATLAS_DATA_DIR", "/srv/atlas");
        assert_eq!(
            Config::from_env().unwrap().data_dir,
            std::path::PathBuf::from("/srv/atlas")
        );

        let directory = tempfile::tempdir().unwrap();
        let path = write_config(directory.path(), "data_dir = \"/var/lib/atlas\"\n");
        set_var("ATLAS_CONFIG", &path.display().to_string());

        remove_var("ATLAS_DATA_DIR");
        assert_eq!(
            Config::from_env().unwrap().data_dir,
            std::path::PathBuf::from("/var/lib/atlas")
        );

        set_var("ATLAS_DATA_DIR", "/srv/atlas");
        assert_eq!(
            Config::from_env().unwrap().data_dir,
            std::path::PathBuf::from("/srv/atlas")
        );
    }

    #[test]
    fn variant_widths_are_sorted_and_deduplicated() {
        let _guard = env_lock();
        base_env();
        set_var("ATLAS_VARIANT_WIDTHS", "800,400,800");
        let config = Config::from_env().unwrap();
        assert_eq!(config.variant_widths, vec![400, 800]);
    }

    #[test]
    fn rendition_formats_default_to_every_format() {
        let _guard = env_lock();
        base_env();
        let config = Config::from_env().unwrap();
        assert_eq!(config.rendition_formats, RenditionFormat::ALL.to_vec());
    }

    #[test]
    fn rendition_formats_are_case_insensitive_and_deduplicated() {
        let _guard = env_lock();
        base_env();
        set_var("ATLAS_RENDITION_FORMATS", "WEBP,avif,webp");
        let config = Config::from_env().unwrap();
        assert_eq!(
            config.rendition_formats,
            vec![RenditionFormat::Webp, RenditionFormat::Avif],
            "the set is canonicalised, so reporting cannot depend on spelling"
        );
    }

    #[test]
    fn an_empty_or_unknown_rendition_format_is_rejected() {
        let _guard = env_lock();
        base_env();
        for value in ["", "webp,", "gif", "jpeg,,png"] {
            set_var("ATLAS_RENDITION_FORMATS", value);
            assert!(Config::from_env().is_err(), "accepted {value:?}");
        }
    }

    #[test]
    fn rendition_formats_come_from_the_file_and_the_environment_wins() {
        let _guard = env_lock();
        base_env();
        let directory = tempfile::tempdir().unwrap();
        let path = write_config(directory.path(), "rendition_formats = [\"webp\"]\n");
        set_var("ATLAS_CONFIG", &path.display().to_string());
        assert_eq!(
            Config::from_env().unwrap().rendition_formats,
            vec![RenditionFormat::Webp]
        );

        set_var("ATLAS_RENDITION_FORMATS", "png, JXL");
        assert_eq!(
            Config::from_env().unwrap().rendition_formats,
            vec![RenditionFormat::Png, RenditionFormat::Jxl]
        );

        let empty = write_config(directory.path(), "rendition_formats = []\n");
        set_var("ATLAS_CONFIG", &empty.display().to_string());
        remove_var("ATLAS_RENDITION_FORMATS");
        assert!(
            Config::from_env().is_err(),
            "an explicitly empty list must not mean 'all'"
        );
    }

    #[test]
    fn managed_settings_override_the_file_and_environment_wins() {
        let _guard = env_lock();
        base_env();
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("data");
        std::fs::create_dir(&data_dir).unwrap();
        std::fs::write(
            super::SettingsFile::path(&data_dir),
            "variant_widths = [200]\nrendition_formats = [\"webp\"]\n",
        )
        .unwrap();
        set_var("ATLAS_DATA_DIR", &data_dir.display().to_string());

        let config = Config::from_env().unwrap();
        assert_eq!(config.variant_widths, vec![200]);
        assert_eq!(config.rendition_formats, vec![RenditionFormat::Webp]);

        set_var("ATLAS_VARIANT_WIDTHS", "800");
        set_var("ATLAS_RENDITION_FORMATS", "png");
        let config = Config::from_env().unwrap();
        assert_eq!(
            config.variant_widths,
            vec![800],
            "the environment beats the managed file"
        );
        assert_eq!(config.rendition_formats, vec![RenditionFormat::Png]);
    }

    #[test]
    fn a_managed_setting_outside_the_api_schema_is_rejected() {
        let _guard = env_lock();
        base_env();
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("data");
        std::fs::create_dir(&data_dir).unwrap();
        set_var("ATLAS_DATA_DIR", &data_dir.display().to_string());
        let path = super::SettingsFile::path(&data_dir);

        std::fs::write(&path, "listen_addr = \"0.0.0.0:9000\"\n").unwrap();
        let error = Config::from_env().unwrap_err();
        assert!(
            error.contains("settings file"),
            "a startup-only field must not be accepted in the managed file: {error}"
        );

        std::fs::write(&path, "variant_widths = [0]\n").unwrap();
        assert!(Config::from_env().is_err());
    }

    #[test]
    fn corrupt_managed_settings_fail_startup_with_the_path() {
        let _guard = env_lock();
        base_env();
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path().join("data");
        std::fs::create_dir(&data_dir).unwrap();
        set_var("ATLAS_DATA_DIR", &data_dir.display().to_string());
        let path = super::SettingsFile::path(&data_dir);
        std::fs::write(&path, "not = [valid toml\n").unwrap();

        let error = Config::from_env().unwrap_err();
        assert!(
            error.contains("settings file") && error.contains(&path.display().to_string()),
            "the startup error should name the corrupt file: {error}"
        );
    }

    /// The animation caps default to what the ImageMagick resource limits
    /// can hold, can be tuned per instance, and cannot be zero: a zero cap
    /// would refuse every animation while looking like a setting.
    #[test]
    fn animation_caps_default_conservatively_and_refuse_zero() {
        let _guard = env_lock();
        base_env();
        let config = Config::from_env().unwrap();
        assert_eq!(config.max_animation_frames, 300);
        assert_eq!(config.max_animation_pixels, 24_000_000);
        assert_eq!(
            config.animation_processing_timeout,
            std::time::Duration::from_secs(120)
        );

        set_var("ATLAS_MAX_ANIMATION_FRAMES", "60");
        set_var("ATLAS_MAX_ANIMATION_PIXELS", "8000000");
        set_var("ATLAS_ANIMATION_PROCESSING_TIMEOUT_SECS", "30");
        let config = Config::from_env().unwrap();
        assert_eq!(config.max_animation_frames, 60);
        assert_eq!(config.max_animation_pixels, 8_000_000);
        assert_eq!(
            config.animation_processing_timeout,
            std::time::Duration::from_secs(30)
        );

        for name in [
            "ATLAS_MAX_ANIMATION_FRAMES",
            "ATLAS_MAX_ANIMATION_PIXELS",
            "ATLAS_ANIMATION_PROCESSING_TIMEOUT_SECS",
        ] {
            base_env();
            set_var(name, "0");
            let error = Config::from_env().unwrap_err();
            assert!(error.contains(name), "{name}: {error}");
        }
    }

    #[test]
    fn trash_retention_defaults_to_thirty_days() {
        let _guard = env_lock();
        base_env();
        assert_eq!(Config::from_env().unwrap().trash_retention_days, 30);

        set_var("ATLAS_TRASH_RETENTION_DAYS", "7");
        assert_eq!(Config::from_env().unwrap().trash_retention_days, 7);

        set_var("ATLAS_TRASH_RETENTION_DAYS", "0");
        assert!(
            Config::from_env().is_err(),
            "zero days would purge instantly"
        );
    }

    #[test]
    fn min_free_bytes_defaults_to_one_gibibyte_and_zero_disables_the_floor() {
        let _guard = env_lock();
        base_env();
        assert_eq!(
            Config::from_env().unwrap().min_free_bytes,
            1024 * 1024 * 1024
        );

        set_var("ATLAS_MIN_FREE_BYTES", "0");
        assert_eq!(
            Config::from_env().unwrap().min_free_bytes,
            0,
            "zero is the documented way to disable the upload floor"
        );

        set_var("ATLAS_MIN_FREE_BYTES", "2048");
        assert_eq!(Config::from_env().unwrap().min_free_bytes, 2048);

        set_var("ATLAS_MIN_FREE_BYTES", "lots");
        assert!(Config::from_env().is_err());
    }
}
