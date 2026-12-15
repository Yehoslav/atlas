use std::{
    collections::HashMap,
    fmt,
    path::{Path, PathBuf},
    process::{Output, Stdio},
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use crate::model::{Frames, Kind, RenditionFormat, RenditionRecord, SourceFormat};
use sha2::{Digest, Sha256};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

const IMAGE_MAGICK_MEMORY_LIMIT: &str = "256MiB";
const IMAGE_MAGICK_MAP_LIMIT: &str = "512MiB";
const IMAGE_MAGICK_DISK_LIMIT: &str = "512MiB";

/// The profile every rendition is converted to: the compact sRGB v4 profile
/// from Compact ICC Profiles, released under CC0.
pub(crate) const SRGB_PROFILE: &[u8] = include_bytes!("../assets/sRGB-v4.icc");

#[derive(Debug)]
pub enum MediaError {
    Invalid(String),
    /// The input carries more than one frame. `generate` writes one file per
    /// `-write` target, so converting an animation would silently reduce it
    /// to its first frame while the upload was confirmed with a `201`.
    /// Refusing says so instead.
    MultiFrame(String),
    /// Uploaded as an animation, but the file holds a single frame. The
    /// mirror image of [`MediaError::MultiFrame`]: the bytes decide the
    /// classification in both directions.
    NotAnimated(String),
    /// An animation past one of its own caps: frames, decoded pixels, or
    /// the size of a frame. Says which, because the caps are configurable
    /// and the operator needs to know which one to raise.
    AnimationLimit(String),
    LimitExceeded,
    TimedOut,
    ProcessUnavailable(std::io::Error),
    ProcessFailed,
    Io(std::io::Error),
}

impl fmt::Display for MediaError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) => formatter.write_str(message),
            Self::MultiFrame(detail) | Self::NotAnimated(detail) | Self::AnimationLimit(detail) => {
                formatter.write_str(detail)
            }
            Self::LimitExceeded => formatter
                .write_str("image decoded dimensions or pixel count exceed configured limits"),
            Self::TimedOut => formatter.write_str("ImageMagick exceeded the configured time limit"),
            Self::ProcessUnavailable(error) | Self::Io(error) => error.fmt(formatter),
            Self::ProcessFailed => formatter.write_str("ImageMagick failed to process the image"),
        }
    }
}

impl std::error::Error for MediaError {}

impl From<std::io::Error> for MediaError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

#[derive(Clone)]
pub struct ImageProcessor {
    executable: String,
    srgb_profile: PathBuf,
    max_pixels: u64,
    max_dimension: u32,
    timeout: Duration,
    animation_limits: AnimationLimits,
    animation_support: AnimationSupport,
    /// Shared with [`crate::AppState`]: cleared when a command runs and
    /// returns, even if the image itself ends up rejected.
    processor_failure_streak: Option<Arc<AtomicU32>>,
}

#[derive(Clone, Copy, Debug)]
pub struct ImageDimensions {
    pub width: u32,
    pub height: u32,
    /// For an animation, whether its *first frame* is opaque: that frame is
    /// the poster, and the poster's format follows it.
    pub opaque: bool,
    /// Set when the source is an animation. Its renditions are then
    /// animations too, plus a poster.
    pub animation: Option<SourceAnimation>,
}

/// What an animated source holds, as its conversion needs it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SourceAnimation {
    /// From ImageMagick's per-frame report. An animated rendition holds
    /// this many frames, or fewer in WebP; see [`holds_the_frames`].
    pub frames: u32,
    /// How many times the animation plays, in ImageMagick's terms: `0` is
    /// forever. `None` when the container has no field for it, which
    /// ImageMagick reads as forever as well.
    pub loop_count: Option<u32>,
}

impl SourceAnimation {
    /// Whether the animation stops after a fixed number of plays. Only a
    /// rendition format that keeps that number may carry it.
    fn plays_a_fixed_number_of_times(self) -> bool {
        self.loop_count.is_some_and(|plays| plays > 0)
    }
}

/// The caps an animation has on top of the per-frame limits every image
/// has.
#[derive(Clone, Copy, Debug)]
pub struct AnimationLimits {
    pub max_frames: u32,
    /// Frames times canvas pixels: what decoding the whole animation costs.
    pub max_pixels: u64,
    /// One ImageMagick run on an animation. The whole conversion is bounded
    /// by the caller, with the same number.
    pub timeout: Duration,
}

impl Default for AnimationLimits {
    fn default() -> Self {
        Self {
            max_frames: 300,
            max_pixels: 24_000_000,
            timeout: Duration::from_secs(120),
        }
    }
}

/// Which animated formats this ImageMagick build round-trips, as the
/// startup probe proved them.
///
/// Not read from `magick -list format`: its mode letter promises a sequence
/// for formats whose coder flattens one, or drops its timing, or writes
/// numbered files instead of the path it was given.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AnimationSupport {
    /// The formats an animated original may arrive in.
    pub sources: Vec<SourceFormat>,
    /// The formats an animated rendition may be written in.
    pub renditions: Vec<RenditionFormat>,
    /// The rendition formats whose round trip kept a fixed play count. An
    /// animation that stops after a few plays is written only in these.
    pub keeps_loop_count: Vec<RenditionFormat>,
}

/// Probe results by executable. The build behind a path does not change
/// while the process runs, and a test suite starts hundreds of instances.
static ANIMATION_PROBES: LazyLock<Mutex<HashMap<String, AnimationSupport>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

impl ImageProcessor {
    pub fn new(
        executable: String,
        srgb_profile: PathBuf,
        max_pixels: u64,
        max_dimension: u32,
        timeout: Duration,
    ) -> Self {
        Self {
            executable,
            srgb_profile,
            max_pixels,
            max_dimension,
            timeout,
            animation_limits: AnimationLimits::default(),
            animation_support: AnimationSupport::default(),
            processor_failure_streak: None,
        }
    }

    pub fn with_animation_limits(mut self, limits: AnimationLimits) -> Self {
        self.animation_limits = limits;
        self
    }

    pub fn with_animation_support(mut self, support: AnimationSupport) -> Self {
        self.animation_support = support;
        self
    }

    pub(crate) fn with_processor_failure_streak(mut self, streak: Arc<AtomicU32>) -> Self {
        self.processor_failure_streak = Some(streak);
        self
    }

    /// A run of ImageMagick returned, so the process started successfully
    /// even if it rejected the bytes or exited nonzero.
    fn clear_processor_failures(&self) {
        if let Some(streak) = &self.processor_failure_streak {
            streak.store(0, Ordering::Relaxed);
        }
    }

    pub fn animation_support(&self) -> &AnimationSupport {
        &self.animation_support
    }

    pub async fn inspect(
        &self,
        input_path: &Path,
        input_format: SourceFormat,
        staging_dir: &Path,
    ) -> Result<ImageDimensions, MediaError> {
        let magick_format = input_format
            .magick_name()
            .ok_or_else(|| MediaError::Invalid("The file is not an image.".to_owned()))?;
        let input = format!("{magick_format}:{}", input_path.display());
        let output = self
            .run(
                [
                    input,
                    "-auto-orient".to_owned(),
                    "-format".to_owned(),
                    "%w %h %[opaque]\n".to_owned(),
                    "info:".to_owned(),
                ],
                staging_dir,
            )
            .await?;

        let dimensions = parse_dimensions(&output.stdout)?;
        let pixels = u64::from(dimensions.width)
            .checked_mul(u64::from(dimensions.height))
            .ok_or(MediaError::LimitExceeded)?;

        if dimensions.width > self.max_dimension
            || dimensions.height > self.max_dimension
            || pixels > self.max_pixels
        {
            return Err(MediaError::LimitExceeded);
        }

        Ok(dimensions)
    }

    pub async fn verify_formats(
        &self,
        rendition_formats: &[RenditionFormat],
    ) -> Result<(), MediaError> {
        let mut command = Command::new(&self.executable);
        command
            .args(["-list", "format"])
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let output = timeout(self.timeout, command.output())
            .await
            .map_err(|_| MediaError::TimedOut)?
            .map_err(MediaError::ProcessUnavailable)?;
        self.clear_processor_failures();
        if !output.status.success() {
            return Err(MediaError::ProcessFailed);
        }
        let listing = String::from_utf8_lossy(&output.stdout);
        let writable = read_write_formats(&listing);
        let readable = read_formats(&listing);

        // A configured rendition format must be writable, and readable back:
        // it is the set this instance generates. An upload may arrive in any
        // accepted source image format, so those must be readable even when
        // the instance does not generate that format. A WebP-only deployment
        // therefore does not need a JPEG XL writer just because a JPEG XL
        // file may still be uploaded.
        for format in rendition_formats {
            let required = format.magick_name();
            if !writable.iter().any(|available| available == required) {
                return Err(MediaError::Invalid(format!(
                    "ImageMagick must provide read/write support for {required}."
                )));
            }
        }
        for source in SourceFormat::ALL {
            // An animation format is accepted as far as the animation probe
            // proves it, not required of the build: an instance whose GIF
            // coder fails the round trip still serves every image.
            if source.kind() == Kind::Animation {
                continue;
            }
            let Some(required) = source.magick_name() else {
                continue;
            };
            if !readable.iter().any(|available| available == required) {
                return Err(MediaError::Invalid(format!(
                    "ImageMagick must provide read support for {required}."
                )));
            }
        }
        Ok(())
    }

    /// Without LCMS, `-profile` is a warning on stderr, which is discarded,
    /// and every wide-gamut photo would come out washed out without a word.
    pub async fn verify_colour_management(&self) -> Result<(), MediaError> {
        let mut command = Command::new(&self.executable);
        command
            .args(["-list", "configure"])
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let output = timeout(self.timeout, command.output())
            .await
            .map_err(|_| MediaError::TimedOut)?
            .map_err(MediaError::ProcessUnavailable)?;
        self.clear_processor_failures();
        if !output.status.success() {
            return Err(MediaError::ProcessFailed);
        }
        if !has_delegate(&String::from_utf8_lossy(&output.stdout), "lcms") {
            return Err(MediaError::Invalid(
                "ImageMagick must be built with LCMS to convert colour profiles.".to_owned(),
            ));
        }
        Ok(())
    }

    /// The settings every rendition is written with, up to the point where
    /// the image has been resized.
    ///
    /// The fidelity test builds its reference from this same list, on
    /// purpose: the reference has to be the image the encoder was given, or
    /// the measurement covers the resampling instead of the encoding.
    fn base_args(&self, input: &str, width: u32) -> Vec<String> {
        vec![
            input.to_owned(),
            "-auto-orient".to_owned(),
            // Convert to sRGB before anything is stripped. A photo from a
            // phone is usually Display P3, and `-strip` below drops the
            // profile that says so: without converting first, the P3
            // values would be relabelled as sRGB and the rendition would
            // look washed out. ImageMagick already calls such a photo
            // sRGB, so `-colorspace` alone does nothing to it; only
            // `-profile` converts through the embedded profile. An
            // untagged source is only labelled, its pixels untouched, and
            // `-colorspace` still turns untagged CMYK into RGB.
            "-profile".to_owned(),
            format!("ICC:{}", self.srgb_profile.display()),
            "-colorspace".to_owned(),
            "sRGB".to_owned(),
            "-resize".to_owned(),
            format!("{width}x>"),
            "-strip".to_owned(),
        ]
    }

    /// Where the renditions of one width are written, and what they are
    /// called.
    ///
    /// The formats arrive in generation order. The order is the order they are
    /// written in: JPEG XL first when configured, then WebP, AVIF, and the
    /// conventional formats.
    fn output_paths(
        staging_dir: &Path,
        width: u32,
        formats: &[RenditionFormat],
    ) -> Vec<(RenditionFormat, PathBuf, String)> {
        formats
            .iter()
            .copied()
            .map(|format| {
                let extension = format.extension();
                (
                    format,
                    staging_dir.join(format!("w{width}.{extension}")),
                    format!("w{width}.{extension}"),
                )
            })
            .collect()
    }

    /// The formats to write for one source, in generation order.
    ///
    /// A transparent source is written only in the formats that can carry
    /// alpha. If the configured set cannot carry it at all, generation refuses
    /// instead of flattening the image onto a colour.
    fn generation_formats(configured: &[RenditionFormat], opaque: bool) -> Vec<RenditionFormat> {
        RenditionFormat::generation_order(configured, opaque)
    }

    /// The ImageMagick arguments that write the renditions of one width.
    ///
    /// Split out of [`Self::generate`] so that what the encoders are *told*
    /// can be looked at, not only what comes out. The order of the writes is
    /// part of that: a quality setting applies to every write after it, and
    /// ImageMagick's JPEG XL coder turns one into a libjxl distance.
    fn rendition_args(
        &self,
        input: &str,
        width: u32,
        outputs: &[(RenditionFormat, PathBuf, String)],
    ) -> Vec<String> {
        let mut args = self.base_args(input, width);

        for (format, path, _) in outputs {
            let path = path.display().to_string();
            match format {
                // JPEG XL is written first, and with no quality setting in
                // force.
                //
                // ImageMagick's JPEG XL coder does not take a quality: it
                // turns one into a libjxl *distance*, where a larger distance
                // means more loss, and libjxl's own default is a distance of
                // 1.0. A quality left over from an earlier write therefore
                // decides the distance without saying so — `-quality 55`,
                // which the AVIF write needs, lands in much the same place as
                // `-quality 85`, well past visually lossless. The rendition
                // comes out a third smaller and measurably worse, and nothing
                // in the response says that anything was lost. Writing this
                // format before any quality is set lets libjxl choose.
                RenditionFormat::Jxl => args.extend([
                    "-define".to_owned(),
                    "jxl:effort=3".to_owned(),
                    "-write".to_owned(),
                    format!("{}:{path}", RenditionFormat::Jxl.magick_name()),
                ]),
                RenditionFormat::Webp => args.extend([
                    "-quality".to_owned(),
                    "80".to_owned(),
                    "-define".to_owned(),
                    "webp:method=4".to_owned(),
                    "-write".to_owned(),
                    format!("{}:{path}", RenditionFormat::Webp.magick_name()),
                ]),
                RenditionFormat::Avif => args.extend([
                    "-quality".to_owned(),
                    "55".to_owned(),
                    "-define".to_owned(),
                    "heic:speed=8".to_owned(),
                    "-write".to_owned(),
                    format!("{}:{path}", RenditionFormat::Avif.magick_name()),
                ]),
                RenditionFormat::Jpeg => args.extend([
                    "-quality".to_owned(),
                    "85".to_owned(),
                    "-write".to_owned(),
                    format!("{}:{path}", RenditionFormat::Jpeg.magick_name()),
                ]),
                RenditionFormat::Png => args.extend([
                    "-define".to_owned(),
                    "png:compression-level=8".to_owned(),
                    "-write".to_owned(),
                    format!("{}:{path}", RenditionFormat::Png.magick_name()),
                ]),
            }
        }
        args.push("null:".to_owned());
        args
    }

    pub async fn generate(
        &self,
        input_path: &Path,
        source_format: SourceFormat,
        dimensions: ImageDimensions,
        widths: &[u32],
        formats: &[RenditionFormat],
        staging_dir: &Path,
    ) -> Result<Vec<RenditionRecord>, MediaError> {
        if let Some(animation) = dimensions.animation {
            return self
                .generate_animation(
                    input_path,
                    source_format,
                    dimensions,
                    animation,
                    widths,
                    formats,
                    staging_dir,
                )
                .await;
        }
        let magick_format = source_format
            .magick_name()
            .ok_or_else(|| MediaError::Invalid("The file is not an image.".to_owned()))?;
        let input = format!("{magick_format}:{}", input_path.display());
        let formats = self.output_formats(formats, &dimensions)?;
        let mut records = Vec::new();
        let mut previous_width = 0;

        for max_width in widths.iter().copied() {
            let width = max_width.min(dimensions.width);
            if width == previous_width {
                continue;
            }
            previous_width = width;
            let height = ((u64::from(dimensions.height) * u64::from(width)
                + u64::from(dimensions.width) / 2)
                / u64::from(dimensions.width)) as u32;

            let mut outputs = Self::output_paths(staging_dir, width, &formats);
            let args = self.rendition_args(&input, width, &outputs);

            self.run(args, staging_dir).await?;

            for (format, path, file_name) in outputs.drain(..) {
                let bytes = tokio::fs::metadata(&path).await?.len();
                if bytes == 0 {
                    return Err(MediaError::ProcessFailed);
                }
                let sha256 = sha256_file(&path).await?;
                records.push(RenditionRecord {
                    max_width,
                    width,
                    height,
                    format,
                    bytes,
                    sha256,
                    file_name,
                    frames: None,
                });
            }
        }

        Ok(records)
    }

    async fn run<I>(&self, args: I, staging_dir: &Path) -> Result<Output, MediaError>
    where
        I: IntoIterator<Item = String>,
    {
        self.run_for(args, staging_dir, self.timeout).await
    }

    /// One ImageMagick run, bounded by `time_limit` both inside ImageMagick
    /// and around the process.
    async fn run_for<I>(
        &self,
        args: I,
        staging_dir: &Path,
        time_limit: Duration,
    ) -> Result<Output, MediaError>
    where
        I: IntoIterator<Item = String>,
    {
        let mut command = Command::new(&self.executable);
        command
            .args([
                "-limit",
                "memory",
                IMAGE_MAGICK_MEMORY_LIMIT,
                "-limit",
                "map",
                IMAGE_MAGICK_MAP_LIMIT,
                "-limit",
                "disk",
                IMAGE_MAGICK_DISK_LIMIT,
                "-limit",
                "thread",
                "1",
                "-limit",
                "width",
                &self.max_dimension.to_string(),
                "-limit",
                "height",
                &self.max_dimension.to_string(),
                "-limit",
                "time",
                &time_limit.as_secs().to_string(),
            ])
            .args(args)
            .env("MAGICK_TEMPORARY_PATH", staging_dir)
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let output = timeout(time_limit, command.output())
            .await
            .map_err(|_| MediaError::TimedOut)?
            .map_err(MediaError::ProcessUnavailable)?;
        self.clear_processor_failures();
        if !output.status.success() {
            tracing::warn!(status = %output.status, "ImageMagick rejected or failed to process an upload");
            return Err(MediaError::ProcessFailed);
        }
        Ok(output)
    }
}

/// What an animated original is made of and how it is converted.
impl ImageProcessor {
    /// The formats one source's renditions are written in, in the order the
    /// encoders are invoked.
    ///
    /// A still is written in the configured formats that can hold it. An
    /// animation is written in the configured animated formats this build
    /// round-trips, plus its poster: the first frame, as JPEG when that frame
    /// is opaque and as PNG when it is not, whatever the configuration says.
    /// A poster is what link previews, product cards and reduced-motion
    /// readers display, and those need the formats every client reads.
    ///
    /// An animation that stops after a fixed number of plays is written only
    /// in the formats whose round trip kept that number: an AVIF sequence
    /// has no field for it, and a banner that plays once must not become one
    /// that never stops.
    pub fn output_formats(
        &self,
        configured: &[RenditionFormat],
        dimensions: &ImageDimensions,
    ) -> Result<Vec<RenditionFormat>, MediaError> {
        let Some(animation) = dimensions.animation else {
            let formats = Self::generation_formats(configured, dimensions.opaque);
            if formats.is_empty() {
                return Err(MediaError::Invalid(
                    "The image has transparency, and the configured rendition formats cannot \
                     store it. Configure png, webp, avif or jxl."
                        .to_owned(),
                ));
            }
            return Ok(formats);
        };
        let support = &self.animation_support;
        let animated: Vec<RenditionFormat> = RenditionFormat::ANIMATED
            .into_iter()
            .filter(|format| configured.contains(format) && support.renditions.contains(format))
            .collect();
        if animated.is_empty() {
            return Err(MediaError::Invalid(
                "No configured rendition format can hold an animation on this instance. \
                 Configure webp or avif."
                    .to_owned(),
            ));
        }
        let mut formats: Vec<RenditionFormat> = animated
            .iter()
            .copied()
            .filter(|format| {
                !animation.plays_a_fixed_number_of_times()
                    || support.keeps_loop_count.contains(format)
            })
            .collect();
        if formats.is_empty() {
            return Err(MediaError::Invalid(format!(
                "The animation plays a fixed number of times, and {} cannot keep that number \
                 on this instance. Configure webp.",
                animated
                    .iter()
                    .map(|format| format.key())
                    .collect::<Vec<_>>()
                    .join(" and ")
            )));
        }
        formats.push(if dimensions.opaque {
            RenditionFormat::Jpeg
        } else {
            RenditionFormat::Png
        });
        Ok(formats)
    }

    /// Check what an animated file's container declares against the
    /// animation caps, before anything decodes it.
    ///
    /// A hostile frame count or canvas never buys decoding time: the counts
    /// come straight out of the container. A still is refused here too, the
    /// mirror image of the multi-frame refusal on the other collections.
    /// [`ImageProcessor::inspect_animation`] asks ImageMagick the same
    /// questions again, as the authoritative check.
    pub fn declared_animation(
        &self,
        format: SourceFormat,
        bytes: &[u8],
    ) -> Result<ContainerAnimation, MediaError> {
        let declared = scan_animation(format, bytes)
            .filter(|declared| declared.frames > 1)
            .ok_or_else(|| {
                MediaError::NotAnimated(
                    "The file holds a single frame. Upload a still to the images collection."
                        .to_owned(),
                )
            })?;
        self.check_animation(declared.frames, declared.width, declared.height)?;
        Ok(declared)
    }

    /// The animation caps, for a frame count and a canvas.
    ///
    /// A canvas the container does not state is left to ImageMagick's report,
    /// which states every frame's.
    fn check_animation(&self, frames: u32, width: u32, height: u32) -> Result<(), MediaError> {
        let limits = self.animation_limits;
        if frames > limits.max_frames {
            return Err(MediaError::AnimationLimit(format!(
                "The animation has {frames} frames; this instance accepts at most {}.",
                limits.max_frames
            )));
        }
        if width > self.max_dimension || height > self.max_dimension {
            return Err(MediaError::AnimationLimit(format!(
                "The animation is {width}x{height}; this instance accepts frames at most {} \
                 pixels on a side.",
                self.max_dimension
            )));
        }
        let frame_pixels = u64::from(width) * u64::from(height);
        if frame_pixels > self.max_pixels {
            return Err(MediaError::AnimationLimit(format!(
                "Each frame is {frame_pixels} pixels; this instance accepts at most {}.",
                self.max_pixels
            )));
        }
        let total = frame_pixels.saturating_mul(u64::from(frames));
        if total > limits.max_pixels {
            return Err(MediaError::AnimationLimit(format!(
                "The animation decodes to {total} pixels ({frames} frames of {width}x{height}); \
                 this instance accepts at most {}.",
                limits.max_pixels
            )));
        }
        Ok(())
    }

    /// Inspect an animated original: its canvas, its first frame's opacity,
    /// and its frames, as ImageMagick decodes them.
    ///
    /// The container is checked against the caps first, so a file that lies
    /// about being small is refused before it is decoded. The frames are
    /// coalesced before they are reported, because a GIF frame may cover
    /// only part of the canvas, and what a rendition shows is the canvas.
    pub async fn inspect_animation(
        &self,
        input_path: &Path,
        input_format: SourceFormat,
        staging_dir: &Path,
    ) -> Result<ImageDimensions, MediaError> {
        let magick_format = input_format.animation_magick_name().ok_or_else(|| {
            MediaError::Invalid("The file is not an animation format.".to_owned())
        })?;
        let declared =
            self.declared_animation(input_format, &tokio::fs::read(input_path).await?)?;
        let output = self
            .run_for(
                [
                    format!("{magick_format}:{}", input_path.display()),
                    "-coalesce".to_owned(),
                    "-auto-orient".to_owned(),
                    "-format".to_owned(),
                    "%w %h %[opaque] %T\n".to_owned(),
                    "info:".to_owned(),
                ],
                staging_dir,
                self.animation_limits.timeout,
            )
            .await?;
        let report = parse_animation_report(&output.stdout)?;
        if report.frames < 2 {
            return Err(MediaError::NotAnimated(
                "ImageMagick reads a single frame. Upload a still to the images collection."
                    .to_owned(),
            ));
        }
        self.check_animation(report.frames, report.width, report.height)?;
        Ok(ImageDimensions {
            width: report.width,
            height: report.height,
            opaque: report.first_opaque,
            animation: Some(SourceAnimation {
                frames: report.frames,
                loop_count: declared.loop_count,
            }),
        })
    }

    /// Write an animation's renditions and its poster at each width.
    ///
    /// One ImageMagick run per width, like a still: the frames are
    /// coalesced, converted and resized once, the first of them is written
    /// as the poster, and the whole sequence is written in each animated
    /// format. Every output is then checked where it lies: the exact path
    /// must exist, no numbered sibling may have appeared beside it — a coder
    /// that cannot write a sequence to one file writes `w640-0.png` and
    /// friends instead, exits 0, and leaves the target missing — and every
    /// animated file must hold the source's frames; see [`holds_the_frames`].
    #[allow(clippy::too_many_arguments)]
    async fn generate_animation(
        &self,
        input_path: &Path,
        source_format: SourceFormat,
        dimensions: ImageDimensions,
        animation: SourceAnimation,
        widths: &[u32],
        configured: &[RenditionFormat],
        staging_dir: &Path,
    ) -> Result<Vec<RenditionRecord>, MediaError> {
        let magick_format = source_format.animation_magick_name().ok_or_else(|| {
            MediaError::Invalid("The file is not an animation format.".to_owned())
        })?;
        let input = format!("{magick_format}:{}", input_path.display());
        let formats = self.output_formats(configured, &dimensions)?;
        let mut records = Vec::new();
        let mut previous_width = 0;

        for max_width in widths.iter().copied() {
            let width = max_width.min(dimensions.width);
            if width == previous_width {
                continue;
            }
            previous_width = width;
            let height = ((u64::from(dimensions.height) * u64::from(width)
                + u64::from(dimensions.width) / 2)
                / u64::from(dimensions.width)) as u32;

            let outputs = Self::output_paths(staging_dir, width, &formats);
            let args = self.animation_args(&input, width, animation.loop_count, &outputs);
            self.run_for(args, staging_dir, self.animation_limits.timeout)
                .await?;
            ensure_exact_outputs(staging_dir, width, &outputs).await?;

            for (format, path, file_name) in outputs {
                let bytes = tokio::fs::metadata(&path).await?.len();
                if bytes == 0 {
                    return Err(MediaError::ProcessFailed);
                }
                let frames = if format.is_animated() {
                    let written = tokio::fs::read(&path).await?;
                    let source = written_rendition_source(format);
                    let held = scan_animation(source, &written)
                        .filter(|held| holds_the_frames(format, held.frames, animation.frames))
                        .ok_or_else(|| {
                            tracing::warn!(
                                format = format.key(),
                                expected = animation.frames,
                                "an animated rendition does not hold the source's frames"
                            );
                            MediaError::ProcessFailed
                        })?;
                    Some(Frames {
                        count: held.frames,
                        duration_ms: held.duration_ms,
                    })
                } else {
                    None
                };
                let sha256 = sha256_file(&path).await?;
                records.push(RenditionRecord {
                    max_width,
                    width,
                    height,
                    format,
                    bytes,
                    sha256,
                    file_name,
                    frames,
                });
            }
        }

        Ok(records)
    }

    /// The ImageMagick arguments that write one width of an animation.
    ///
    /// The poster is written from a clone of the first coalesced frame, so
    /// it is the frame a viewer sees first, at the canvas size. A known play
    /// count is set explicitly rather than trusted to survive the pipeline.
    fn animation_args(
        &self,
        input: &str,
        width: u32,
        loop_count: Option<u32>,
        outputs: &[(RenditionFormat, PathBuf, String)],
    ) -> Vec<String> {
        let mut args = vec![
            input.to_owned(),
            "-coalesce".to_owned(),
            "-auto-orient".to_owned(),
            // Converted through the embedded profile before it is stripped,
            // exactly as a still is; see `base_args`.
            "-profile".to_owned(),
            format!("ICC:{}", self.srgb_profile.display()),
            "-colorspace".to_owned(),
            "sRGB".to_owned(),
            "-resize".to_owned(),
            format!("{width}x>"),
            "-strip".to_owned(),
        ];
        if let Some(loop_count) = loop_count {
            args.extend(["-loop".to_owned(), loop_count.to_string()]);
        }
        for (format, path, _) in outputs
            .iter()
            .filter(|(format, _, _)| !format.is_animated())
        {
            let target = format!("{}:{}", format.magick_name(), path.display());
            args.extend(["(".to_owned(), "-clone".to_owned(), "0".to_owned()]);
            match format {
                RenditionFormat::Jpeg => {
                    args.extend(["-quality".to_owned(), "85".to_owned()]);
                }
                _ => args.extend(["-define".to_owned(), "png:compression-level=8".to_owned()]),
            }
            args.extend([
                "-write".to_owned(),
                target,
                "+delete".to_owned(),
                ")".to_owned(),
            ]);
        }
        for (format, path, _) in outputs.iter().filter(|(format, _, _)| format.is_animated()) {
            let target = format!("{}:{}", format.magick_name(), path.display());
            match format {
                RenditionFormat::Webp => args.extend([
                    "-quality".to_owned(),
                    "80".to_owned(),
                    "-define".to_owned(),
                    "webp:method=4".to_owned(),
                ]),
                _ => args.extend([
                    "-quality".to_owned(),
                    "55".to_owned(),
                    "-define".to_owned(),
                    "heic:speed=8".to_owned(),
                ]),
            }
            args.extend(["-write".to_owned(), target]);
        }
        args.push("null:".to_owned());
        args
    }

    /// Prove which animated formats this build reads and writes as timed
    /// sequences.
    ///
    /// Each candidate is written as a tiny two-frame fixture with a fixed
    /// play count, at the exact path asked for, and read back: the frame
    /// count and nonzero delays must survive, and the play count is noted
    /// where it does. A format that fails is refused for animations on this
    /// build, exactly as a build without a JPEG XL writer cannot be
    /// configured to write JPEG XL. The answer is remembered per executable
    /// only when it is definite: a run that failed, timed out or could not
    /// start may have failed for a passing reason — a busy host, a full
    /// disk — so that answer is used once and the next settings apply
    /// probes again.
    pub async fn probe_animation(&self, scratch_dir: &Path) -> AnimationSupport {
        if let Some(known) = ANIMATION_PROBES
            .lock()
            .expect("the probe cache is never poisoned")
            .get(&self.executable)
        {
            return known.clone();
        }
        let directory = scratch_dir.join("animation-probe");
        let _ = tokio::fs::remove_dir_all(&directory).await;
        let mut support = AnimationSupport::default();
        let mut definite = true;
        if let Err(error) = tokio::fs::create_dir_all(&directory).await {
            tracing::error!(%error, "cannot create a directory for the animation probe; no animated format is accepted");
            return support;
        }
        for format in SourceFormat::ALL {
            if !Kind::Animation.accepts(format) {
                continue;
            }
            match self.round_trip(format, &directory).await {
                Ok(keeps_loop_count) => {
                    support.sources.push(format);
                    if let Some(rendition) = RenditionFormat::from_key(format.key())
                        .filter(|rendition| rendition.is_animated())
                    {
                        support.renditions.push(rendition);
                        if keeps_loop_count {
                            support.keeps_loop_count.push(rendition);
                        }
                    }
                }
                Err(ProbeFailure::Definite(reason)) => tracing::info!(
                    format = format.key(),
                    %reason,
                    "this ImageMagick build does not round-trip the format as an animation"
                ),
                Err(ProbeFailure::Passing(reason)) => {
                    definite = false;
                    tracing::warn!(
                        format = format.key(),
                        %reason,
                        "the animation probe could not finish a round trip; the format is \
                         refused until the next settings apply probes again"
                    );
                }
            }
        }
        let _ = tokio::fs::remove_dir_all(&directory).await;
        if definite {
            ANIMATION_PROBES
                .lock()
                .expect("the probe cache is never poisoned")
                .insert(self.executable.clone(), support.clone());
        }
        support
    }

    /// One candidate's round trip: whether the play count survived, or why
    /// the format failed.
    async fn round_trip(
        &self,
        format: SourceFormat,
        directory: &Path,
    ) -> Result<bool, ProbeFailure> {
        const PLAYS: u32 = 2;
        let definite = |reason: &str| ProbeFailure::Definite(reason.to_owned());
        let coder = format
            .animation_magick_name()
            .ok_or_else(|| definite("no animation coder"))?;
        let path = directory.join(format!("probe.{}", format.extension()));
        self.run(
            ["-size", "4x4", "-delay", "10", "xc:red", "xc:blue", "-loop"]
                .map(str::to_owned)
                .into_iter()
                .chain([PLAYS.to_string(), format!("{coder}:{}", path.display())]),
            directory,
        )
        .await
        .map_err(|error| ProbeFailure::Passing(format!("writing failed: {error}")))?;
        let bytes = tokio::fs::read(&path).await.map_err(|error| {
            let reason = format!("the exact path was not written: {error}");
            if error.kind() == std::io::ErrorKind::NotFound {
                ProbeFailure::Definite(reason)
            } else {
                ProbeFailure::Passing(reason)
            }
        })?;
        let report = self
            .run(
                [
                    format!("{coder}:{}", path.display()),
                    "-format".to_owned(),
                    "%T\n".to_owned(),
                    "info:".to_owned(),
                ],
                directory,
            )
            .await
            .map_err(|error| ProbeFailure::Passing(format!("reading failed: {error}")))?;
        let delays: Vec<&str> = std::str::from_utf8(&report.stdout)
            .map_err(|_| definite("unreadable report"))?
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect();
        if delays.len() != 2 {
            return Err(ProbeFailure::Definite(format!(
                "{} frames came back instead of 2",
                delays.len()
            )));
        }
        if !delays
            .iter()
            .all(|delay| delay.trim().parse::<u64>().is_ok_and(|delay| delay > 0))
        {
            return Err(definite("the frame delays did not survive"));
        }
        let held = scan_animation(format, &bytes)
            .ok_or_else(|| definite("the container states no frames"))?;
        if held.frames != 2 {
            return Err(ProbeFailure::Definite(format!(
                "the container states {} frames",
                held.frames
            )));
        }
        Ok(held.loop_count == Some(PLAYS))
    }
}

/// Why one candidate failed the animation probe.
enum ProbeFailure {
    /// The build answered, and the answer is no: a file came back with the
    /// wrong frames or timing, or never reached the exact path.
    Definite(String),
    /// A run failed, timed out or could not start. ImageMagick's own time
    /// limit exits nonzero like a missing coder does, so a failed run is
    /// never taken as the build's answer.
    Passing(String),
}

/// Whether an animated rendition holds the frames its source has.
///
/// AVIF holds exactly the source's frames. WebP may hold fewer: libwebp's
/// animation encoder folds a frame that repeats the one before it, exactly
/// or nearly in a lossy encode, into that frame's time, so a pause drawn as
/// three identical frames is written as one longer frame. It never holds
/// more, and never none.
fn holds_the_frames(format: RenditionFormat, held: u32, source: u32) -> bool {
    match format {
        RenditionFormat::Webp => (1..=source).contains(&held),
        _ => held == source,
    }
}

/// The source format whose container scan reads a rendition format's file.
fn written_rendition_source(format: RenditionFormat) -> SourceFormat {
    match format {
        RenditionFormat::Jpeg => SourceFormat::Jpeg,
        RenditionFormat::Png => SourceFormat::Png,
        RenditionFormat::Webp => SourceFormat::Webp,
        RenditionFormat::Avif => SourceFormat::Avif,
        RenditionFormat::Jxl => SourceFormat::Jxl,
    }
}

/// Make sure one width's run wrote exactly the files it was asked for.
///
/// Writing a sequence to a coder that holds one image exits 0 and writes
/// numbered files — `w640-0.png`, `w640-1.png` — instead of the target. A
/// missing target or a numbered stray means the run did not do what it was
/// told, so the strays are removed and the run fails.
async fn ensure_exact_outputs(
    staging_dir: &Path,
    width: u32,
    outputs: &[(RenditionFormat, PathBuf, String)],
) -> Result<(), MediaError> {
    let mut strays = Vec::new();
    let mut entries = tokio::fs::read_dir(staging_dir).await?;
    let prefix = format!("w{width}-");
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let numbered = name.strip_prefix(&prefix).is_some_and(|rest| {
            rest.split_once('.').is_some_and(|(number, extension)| {
                !number.is_empty()
                    && number.bytes().all(|byte| byte.is_ascii_digit())
                    && outputs
                        .iter()
                        .any(|(format, _, _)| format.extension() == extension)
            })
        });
        if numbered {
            strays.push(entry.path());
        }
    }
    let mut missing = false;
    for (_, path, _) in outputs {
        if tokio::fs::metadata(path).await.is_err() {
            missing = true;
        }
    }
    if strays.is_empty() && !missing {
        return Ok(());
    }
    tracing::warn!(
        width,
        strays = strays.len(),
        missing,
        "ImageMagick did not write the exact rendition paths"
    );
    for stray in strays {
        let _ = tokio::fs::remove_file(stray).await;
    }
    Err(MediaError::ProcessFailed)
}

/// ImageMagick's report on a coalesced animation.
#[derive(Debug, Eq, PartialEq)]
struct AnimationReport {
    frames: u32,
    width: u32,
    height: u32,
    first_opaque: bool,
}

/// Read `-coalesce -format "%w %h %[opaque] %T\n" info:`, one line a frame.
///
/// Coalesced frames all have the canvas size; a frame that does not is a
/// decoder this code does not understand, and is refused rather than
/// guessed at.
fn parse_animation_report(bytes: &[u8]) -> Result<AnimationReport, MediaError> {
    let unreadable = || MediaError::Invalid("The animation's frames could not be read.".to_owned());
    let output = std::str::from_utf8(bytes).map_err(|_| unreadable())?;
    let mut report: Option<AnimationReport> = None;
    for line in output.lines().filter(|line| !line.trim().is_empty()) {
        let mut parts = line.split_whitespace();
        let width: u32 = parts
            .next()
            .and_then(|value| value.parse().ok())
            .ok_or_else(unreadable)?;
        let height: u32 = parts
            .next()
            .and_then(|value| value.parse().ok())
            .ok_or_else(unreadable)?;
        let opaque = match parts.next() {
            Some(value) if value.eq_ignore_ascii_case("true") => true,
            Some(value) if value.eq_ignore_ascii_case("false") => false,
            _ => return Err(unreadable()),
        };
        if width == 0 || height == 0 {
            return Err(MediaError::Invalid(
                "The animation has invalid dimensions.".to_owned(),
            ));
        }
        match &mut report {
            None => {
                report = Some(AnimationReport {
                    frames: 1,
                    width,
                    height,
                    first_opaque: opaque,
                });
            }
            Some(report) => {
                if (width, height) != (report.width, report.height) {
                    return Err(unreadable());
                }
                report.frames = report.frames.saturating_add(1);
            }
        }
    }
    report.ok_or_else(unreadable)
}

/// The formats ImageMagick can read, from `magick -list format`.
fn read_formats(listing: &str) -> Vec<String> {
    formats_with_mode(listing, |mode| mode.contains('r'))
}

/// The formats ImageMagick can both read and write, from `magick -list format`.
///
/// The listing has more than one shape. A build without loadable modules
/// prints the name, the mode and the description:
///
/// ```text
///      JPEG* rw-   Joint Photographic Experts Group JFIF format
/// ```
///
/// A build with them prints the module the format lives in as well, which is
/// how Debian and Ubuntu ship ImageMagick:
///
/// ```text
///      JPEG  JPEG      rw-   Joint Photographic Experts Group JFIF format
/// ```
///
/// The mode is therefore found by what it looks like rather than by where it
/// sits: three letters, the first for reading, the second for writing and the
/// third for holding more than one image. Module names are upper case, so one
/// of them can never be mistaken for a mode.
fn read_write_formats(listing: &str) -> Vec<String> {
    formats_with_mode(listing, |mode| mode.contains('r') && mode.contains('w'))
}

fn formats_with_mode(listing: &str, wanted: impl Fn(&str) -> bool) -> Vec<String> {
    listing
        .lines()
        .filter_map(|line| {
            let mut columns = line.split_whitespace();
            let name = columns.next()?.trim_end_matches('*');
            let mode = columns.find(|column| is_format_mode(column))?;
            wanted(mode).then(|| name.to_ascii_uppercase())
        })
        .collect()
}

/// Whether a column is ImageMagick's mode column.
///
/// `rw+` reads and writes and holds a sequence, `r--` only reads, `-w-` only
/// writes, and `---` neither.
fn is_format_mode(column: &str) -> bool {
    let mut letters = column.chars();
    matches!(letters.next(), Some('r' | '-'))
        && matches!(letters.next(), Some('w' | '-'))
        && matches!(letters.next(), Some('+' | '-'))
        && letters.next().is_none()
}

pub fn validate_signature(format: SourceFormat, prefix: &[u8]) -> bool {
    match format {
        SourceFormat::Jpeg => prefix.starts_with(&[0xff, 0xd8, 0xff]),
        SourceFormat::Png => prefix.starts_with(b"\x89PNG\r\n\x1a\n"),
        SourceFormat::Webp => {
            prefix.len() >= 12 && prefix.starts_with(b"RIFF") && &prefix[8..12] == b"WEBP"
        }
        // JPEG XL has two serialisations and both are in circulation: a bare
        // codestream, which is what ImageMagick writes, and the ISOBMFF
        // container, which is what most other encoders write. Accepting only
        // one would break the round trip in one direction.
        SourceFormat::Jxl => {
            prefix.starts_with(&[0xff, 0x0a])
                || prefix.starts_with(&[
                    0x00, 0x00, 0x00, 0x0c, b'J', b'X', b'L', b' ', 0x0d, 0x0a, 0x87, 0x0a,
                ])
        }
        // AVIF and HEIC are both ISOBMFF and both start with an `ftyp` box, so
        // only the brand inside it tells them apart. Without that, an AVIF
        // renamed to .heic would pass as HEIC and be decoded as whatever its
        // payload actually is.
        SourceFormat::Avif => iso_brand(prefix, &["avif", "avis"]),
        SourceFormat::Heic => iso_brand(
            prefix,
            &[
                "heic", "heix", "heim", "heis", "hevc", "hevx", "hevm", "hevs",
            ],
        ),
        SourceFormat::Gif => prefix.starts_with(b"GIF87a") || prefix.starts_with(b"GIF89a"),
        SourceFormat::Pdf => prefix
            .windows(5)
            .take(1024)
            .any(|window| window == b"%PDF-"),
        SourceFormat::Doc => prefix.starts_with(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1"),
        SourceFormat::Docx => prefix.starts_with(b"PK\x03\x04"),
        SourceFormat::Mp4 => mp4_video(prefix),
        SourceFormat::Webm => webm_video(prefix),
    }
}

/// An ISO base media file whose brands say video, not a still image.
///
/// MP4 and the still-image ISOBMFF formats share the `ftyp` box, so a brand
/// list is the only decoder-free way to tell them apart. The image brands are
/// excluded explicitly: an AVIF or HEIC renamed `.mp4` must not slip into the
/// documents collection.
fn mp4_video(prefix: &[u8]) -> bool {
    const VIDEO_BRANDS: &[&str] = &[
        "isom", "iso2", "iso3", "iso4", "iso5", "iso6", "iso8", "iso9", "mp41", "mp42", "avc1",
        "M4V ", "M4VP", "dash", "mmp4", "MSNV",
    ];
    const IMAGE_BRANDS: &[&str] = &[
        "avif", "avis", "heic", "heix", "heim", "heis", "hevc", "hevx", "hevm", "hevs",
    ];
    iso_brand(prefix, VIDEO_BRANDS) && !iso_brand(prefix, IMAGE_BRANDS)
}

/// A WebM file: the EBML magic plus a `DocType` of exactly `webm`.
///
/// Matroska (`DocType` `matroska`) is refused: it is a general-purpose
/// container, not the web profile browsers play. No codec is inspected.
fn webm_video(prefix: &[u8]) -> bool {
    prefix.starts_with(&[0x1a, 0x45, 0xdf, 0xa3])
        && ebml_doctype(prefix) == Some(b"webm".as_slice())
}

/// The EBML header's `DocType` value, without decoding the document.
fn ebml_doctype(bytes: &[u8]) -> Option<&[u8]> {
    let mut offset = 4;
    let (size, length) = ebml_vint(&bytes[offset..])?;
    let header_end = offset + length + usize::try_from(size).ok()?;
    if header_end > bytes.len() {
        return None;
    }
    offset += length;
    while offset < header_end {
        // EBML element IDs are variable length: a Void or CRC-32 element may
        // sit before DocType and use one byte, where DocType itself uses two.
        let (id, id_length) = ebml_id(&bytes[offset..header_end])?;
        let size_offset = offset + id_length;
        let (size, size_length) = ebml_vint(&bytes[size_offset..header_end])?;
        let start = size_offset + size_length;
        let end = start + usize::try_from(size).ok()?;
        if end > header_end {
            return None;
        }
        if id == 0x4282 {
            return Some(&bytes[start..end]);
        }
        offset = end;
    }
    None
}

/// Decode one EBML element ID: the value including its length marker, and its
/// byte length. IDs are at most four bytes.
fn ebml_id(bytes: &[u8]) -> Option<(u32, usize)> {
    let first = *bytes.first()?;
    let length = first.leading_zeros() as usize + 1;
    if length > 4 || bytes.len() < length {
        return None;
    }
    let mut value = 0_u32;
    for byte in &bytes[..length] {
        value = (value << 8) | u32::from(*byte);
    }
    Some((value, length))
}

/// Decode one EBML variable-length integer: the value and its byte length.
fn ebml_vint(bytes: &[u8]) -> Option<(u64, usize)> {
    let first = *bytes.first()?;
    let length = first.leading_zeros() as usize + 1;
    if length > 8 || bytes.len() < length {
        return None;
    }
    let mask = if length == 8 {
        0
    } else {
        (0xFF_u16 >> length) as u8
    };
    let mut value = u64::from(first & mask);
    for byte in &bytes[1..length] {
        value = (value << 8) | u64::from(*byte);
    }
    Some((value, length))
}

/// Whether the file is an ISO base media file carrying one of `brands`.
///
/// The major brand sits at bytes 8..12, but a file may declare `mif1` as its
/// major brand and list `heic` among its compatible brands instead — real files
/// from phones do exactly that — so the whole brand list is searched, up to
/// the size the `ftyp` box declares for itself.
fn iso_brand(prefix: &[u8], brands: &[&str]) -> bool {
    if prefix.len() < 12 || &prefix[4..8] != b"ftyp" {
        return false;
    }
    let major = &prefix[8..12];
    if brands.iter().any(|wanted| major == wanted.as_bytes()) {
        return true;
    }

    // The `ftyp` body is major brand, minor version, then compatible brands.
    // The minor version is not a brand, so the compatible list starts at 16.
    let declared = u32::from_be_bytes([prefix[0], prefix[1], prefix[2], prefix[3]]) as usize;
    let end = declared.min(prefix.len());
    if end <= 16 {
        return false;
    }
    prefix[16..end]
        .as_chunks::<4>()
        .0
        .iter()
        .any(|brand| brands.iter().any(|wanted| brand == wanted.as_bytes()))
}

/// Whether `bytes` carry more than one frame, with the evidence that says so.
///
/// Multi-frame input is refused, not flattened: [`ImageProcessor::generate`]
/// writes one file per `-write` target, so an animation would be silently
/// reduced to its first frame while the upload was confirmed with a `201`.
/// The frame counts are read straight out of the containers without decoding
/// a pixel — the same pre-decode discipline as [`validate_signature`] — so a
/// thousand-frame animation is told no for the cost of a scan, never the
/// conversion budget.
///
/// The scan is not the last word: [`ImageProcessor::inspect`] reads
/// ImageMagick's per-frame report to the end and refuses again on its
/// authority, which covers anything this container walk cannot see. JPEG has
/// no multi-frame serialisation in scope and JPEG XL's animation lives in a
/// codestream rather than a container, so neither is scanned here and both
/// lean on that report. GIF belongs to the animations collection alone, which
/// asks the opposite question through [`scan_animation`]; it is scanned here
/// too, so a collection that refuses frames cannot be handed any.
pub fn detect_multiframe(format: SourceFormat, bytes: &[u8]) -> Option<String> {
    match format {
        SourceFormat::Gif => gif_frames(bytes)
            .filter(|held| held.frames > 1)
            .map(|held| format!("{} image descriptors make it an animated GIF", held.frames)),
        SourceFormat::Webp => webp_animation(bytes),
        SourceFormat::Png => apng_frames(bytes),
        SourceFormat::Avif | SourceFormat::Heic => isobmff_frames(bytes),
        SourceFormat::Jpeg
        | SourceFormat::Jxl
        | SourceFormat::Pdf
        | SourceFormat::Doc
        | SourceFormat::Docx
        | SourceFormat::Mp4
        | SourceFormat::Webm => None,
    }
}

/// Whether a WebP file carries `ANMF` chunks, the frames of an animation.
///
/// The walk follows the RIFF layout: a four-character id, a little-endian
/// size, the payload, and a pad byte after an odd-sized payload. A truncated
/// or lying size ends the walk; whatever the container hides, ImageMagick's
/// report still sees.
fn webp_animation(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 12 || &bytes[8..12] != b"WEBP" {
        return None;
    }
    let mut offset = 12;
    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let size = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().ok()?) as usize;
        let end = offset.saturating_add(8 + size);
        if end > bytes.len() {
            return None;
        }
        if id == b"ANMF" {
            return Some("an ANMF chunk declares it an animated WebP".to_owned());
        }
        offset = end + (size & 1);
    }
    None
}

/// Whether a PNG file carries an animation.
///
/// The `acTL` chunk is the animation header and declares the frame count;
/// `fcTL` is one frame's header. A single-frame APNG (`num_frames == 1`) is
/// still one picture and is accepted. More than one `fcTL` counts even when
/// the declaration says one, because a lying header is exactly what the scan
/// is for; an `fcTL` without an `acTL` is ignored, as decoders ignore it.
fn apng_frames(bytes: &[u8]) -> Option<String> {
    let mut offset = 8; // past the signature
    let mut declared: Option<u32> = None;
    let mut fctl_chunks = 0_usize;
    while offset + 12 <= bytes.len() {
        let size = u32::from_be_bytes(bytes[offset..offset + 4].try_into().ok()?) as usize;
        let kind = &bytes[offset + 4..offset + 8];
        let end = offset.saturating_add(12 + size); // length, type, payload, CRC
        if end > bytes.len() {
            return None;
        }
        match kind {
            b"acTL" if size >= 8 => {
                declared = Some(u32::from_be_bytes(
                    bytes[offset + 8..offset + 12].try_into().ok()?,
                ));
            }
            b"fcTL" => fctl_chunks += 1,
            b"IEND" => break,
            _ => {}
        }
        offset = end;
    }
    let declared = declared?;
    if declared > 1 {
        return Some(format!(
            "acTL declares {declared} animation frames (an APNG)"
        ));
    }
    (fctl_chunks > 1)
        .then(|| format!("{fctl_chunks} fcTL chunks declare animation frames (an APNG)"))
}

/// Whether an ISOBMFF file (AVIF, HEIC) carries more than one frame.
///
/// The cheapest evidence first: `avis` and the four `hev*` brands are the
/// IANA-registered sequence containers, and a file wearing one has said what
/// it is. Otherwise the movie track decides: a `moov` box holding a picture
/// or video track whose `stsz` box counts more than one sample is a sequence
/// of frames. A still AVIF or HEIC has no movie track at all, and a
/// one-sample track is one frame, so both pass. Items — a grid, a thumbnail,
/// an alpha plane — are pictures, not frames, and are never counted.
fn isobmff_frames(bytes: &[u8]) -> Option<String> {
    for (brands, declared) in [
        (&["avis"][..], "an AVIF sequence"),
        (
            &["hevc", "hevx", "hevm", "hevs"][..],
            "an HEIC image sequence",
        ),
    ] {
        if iso_brand(bytes, brands) {
            return Some(format!("the ftyp brand declares {declared}"));
        }
    }

    let moov = box_range(bytes, 0, bytes.len(), b"moov")?;
    let mut scan = moov.start;
    while let Some(trak) = box_range(bytes, scan, moov.end, b"trak") {
        let next = trak.end;
        if let Some(frames) = track_frames(bytes, trak) {
            return Some(frames);
        }
        scan = next;
    }
    None
}

/// The frame count of one movie track, when that track carries pictures.
fn track_frames(bytes: &[u8], trak: std::ops::Range<usize>) -> Option<String> {
    let mdia = box_range(bytes, trak.start, trak.end, b"mdia")?;
    let minf = box_range(bytes, mdia.start, mdia.end, b"minf")?;
    // Only pictures count: an audio or metadata track is not a frame, and
    // refusing a still image because it carries one would be a lie of our own.
    let hdlr = box_range(bytes, mdia.start, mdia.end, b"hdlr")?;
    // The handler type sits after the version/flags and pre_defined fields.
    if hdlr.end - hdlr.start < 12
        || !matches!(&bytes[hdlr.start + 8..hdlr.start + 12], b"pict" | b"vide")
    {
        return None;
    }
    let stbl = box_range(bytes, minf.start, minf.end, b"stbl")?;
    let stsz = box_range(bytes, stbl.start, stbl.end, b"stsz")?;
    // The count sits after the version/flags and sample_size fields.
    if stsz.end - stsz.start < 12 {
        return None;
    }
    let samples = u32::from_be_bytes(bytes[stsz.start + 8..stsz.start + 12].try_into().ok()?);
    (samples > 1).then(|| format!("the movie track holds {samples} frames"))
}

/// The body of the first box named `wanted` between `start` and `end`.
///
/// Sizes are the 32-bit big-endian kind; a size of 0 (a stream) or 1 (a
/// 64-bit largesize) is not walked, and anything malformed ends the search.
/// Whatever slips past this walk, ImageMagick's report is the check behind
/// it.
fn box_range(
    bytes: &[u8],
    start: usize,
    end: usize,
    wanted: &[u8],
) -> Option<std::ops::Range<usize>> {
    let mut offset = start;
    while offset + 8 <= end {
        let size = u32::from_be_bytes(bytes[offset..offset + 4].try_into().ok()?) as usize;
        if size < 8 || offset + size > end {
            return None;
        }
        if &bytes[offset + 4..offset + 8] == wanted {
            return Some(offset + 8..offset + size);
        }
        offset += size;
    }
    None
}

/// What an animated file's container says about it, read without decoding a
/// pixel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ContainerAnimation {
    /// How many frames the container holds. One for a still.
    pub frames: u32,
    /// The canvas every frame is drawn on, grown in a GIF to cover a frame
    /// that reaches past it. Zero when the container does not state it,
    /// which leaves the canvas to ImageMagick's report.
    pub width: u32,
    pub height: u32,
    /// The sum of the frame delays.
    pub duration_ms: u64,
    /// How many times the animation plays, in ImageMagick's terms: `0` is
    /// forever, and a GIF without a looping extension plays once. `None`
    /// when the container has no field for it.
    pub loop_count: Option<u32>,
}

/// Read an animation's frame count, canvas, timing and play count from its
/// container.
///
/// The same pre-decode discipline as [`detect_multiframe`]: GIF image
/// descriptors, WebP `ANMF` chunks, APNG `acTL` and `fcTL` chunks and the
/// sample table of an AVIF sequence's picture track are counted, not
/// decoded, so a hostile frame count is refused for the cost of a scan.
/// `None` for a format that cannot hold an animation, and for a container
/// too malformed to say anything; a still answers with one frame. A
/// container that stops early answers with what it held up to there, and
/// ImageMagick's report is the check behind it either way.
pub fn scan_animation(format: SourceFormat, bytes: &[u8]) -> Option<ContainerAnimation> {
    match format {
        SourceFormat::Gif => gif_frames(bytes),
        SourceFormat::Webp => webp_frames(bytes),
        SourceFormat::Avif => avif_frames(bytes),
        SourceFormat::Png => png_frames(bytes),
        SourceFormat::Jpeg
        | SourceFormat::Jxl
        | SourceFormat::Heic
        | SourceFormat::Pdf
        | SourceFormat::Doc
        | SourceFormat::Docx
        | SourceFormat::Mp4
        | SourceFormat::Webm => None,
    }
}

/// A GIF's frames: one image descriptor each, timed by the graphic control
/// extension before it, looped by a `NETSCAPE2.0` application extension
/// that counts the repeats after the first play.
///
/// The canvas is the logical screen grown to cover every frame: each image
/// descriptor states its own position and size, and a decoder allocates the
/// frame it states, however small a screen the header claims. A 1x1 screen
/// holding 4000x4000 frames is measured as 4000x4000.
fn gif_frames(bytes: &[u8]) -> Option<ContainerAnimation> {
    if bytes.len() < 13 || !(bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return None;
    }
    let mut width = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
    let mut height = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
    let mut offset = 13 + gif_color_table(bytes[10]);
    let mut frames = 0_u32;
    let mut centiseconds = 0_u64;
    let mut delay = 0_u64;
    // No looping extension means one play; ImageMagick reads it the same way.
    let mut loop_count = Some(1);
    // Each step answers the offset after one block, or `None` when the file
    // ends inside it; the walk then stops with what it has counted.
    let mut step = |offset: usize| -> Option<Option<usize>> {
        match *bytes.get(offset)? {
            // An image descriptor: position, size and flags, then an optional
            // local colour table and the image data's sub-blocks.
            0x2c => {
                let field = |at: usize| -> Option<u32> {
                    Some(u32::from(u16::from_le_bytes([
                        *bytes.get(offset + at)?,
                        *bytes.get(offset + at + 1)?,
                    ])))
                };
                width = width.max(field(1)? + field(5)?);
                height = height.max(field(3)? + field(7)?);
                let flags = *bytes.get(offset + 9)?;
                let next = gif_skip_blocks(bytes, offset + 10 + gif_color_table(flags) + 1)?;
                frames = frames.saturating_add(1);
                centiseconds += delay;
                delay = 0;
                Some(Some(next))
            }
            0x21 => {
                let label = *bytes.get(offset + 1)?;
                let body = offset + 2;
                match label {
                    0xf9 if bytes.get(body).is_some_and(|size| *size >= 4) => {
                        delay = u64::from(u16::from_le_bytes([
                            *bytes.get(body + 2)?,
                            *bytes.get(body + 3)?,
                        ]));
                    }
                    0xff if bytes.get(body) == Some(&11)
                        && bytes
                            .get(body + 1..body + 12)
                            .is_some_and(|id| id == b"NETSCAPE2.0" || id == b"ANIMEXTS1.0") =>
                    {
                        let data = body + 12;
                        if bytes.get(data) == Some(&3) && bytes.get(data + 1) == Some(&1) {
                            // The field counts repeats after the first play,
                            // with zero for forever: ImageMagick writes a
                            // play count of three as two, and reads it back
                            // as three.
                            let repeats =
                                u16::from_le_bytes([*bytes.get(data + 2)?, *bytes.get(data + 3)?]);
                            loop_count = Some(match repeats {
                                0 => 0,
                                repeats => u32::from(repeats) + 1,
                            });
                        }
                    }
                    _ => {}
                }
                Some(Some(gif_skip_blocks(bytes, body)?))
            }
            // The trailer, or something that is not GIF: either way the walk
            // ends with what it has counted.
            _ => Some(None),
        }
    };
    while let Some(Some(next)) = step(offset) {
        offset = next;
    }
    (frames > 0).then_some(ContainerAnimation {
        frames,
        width,
        height,
        duration_ms: centiseconds * 10,
        loop_count,
    })
}

/// The size of the colour table a GIF flags byte declares.
fn gif_color_table(flags: u8) -> usize {
    if flags & 0x80 == 0 {
        0
    } else {
        3 << ((flags & 0x07) + 1)
    }
}

/// Skip a chain of GIF sub-blocks, each a size byte and that many bytes,
/// ended by a zero size. `None` when the file ends inside the chain.
fn gif_skip_blocks(bytes: &[u8], mut offset: usize) -> Option<usize> {
    loop {
        let size = usize::from(*bytes.get(offset)?);
        offset += 1;
        if size == 0 {
            return Some(offset);
        }
        offset += size;
    }
}

/// A WebP's frames: `ANMF` chunks, with the canvas in `VP8X` and the play
/// count in `ANIM`. A WebP with no `ANMF` chunk is one still frame.
///
/// The canvas is `VP8X`'s grown to cover every frame, as in a GIF: each
/// `ANMF` states its own offset and size, and the `VP8 ` or `VP8L`
/// bitstream inside it states the size the decoder allocates. A 1x1 canvas
/// holding 4000x4000 frames is measured as 4000x4000.
fn webp_frames(bytes: &[u8]) -> Option<ContainerAnimation> {
    if bytes.len() < 12 || !bytes.starts_with(b"RIFF") || &bytes[8..12] != b"WEBP" {
        return None;
    }
    let u24 = |at: usize| -> Option<u32> {
        let field = bytes.get(at..at + 3)?;
        Some(u32::from_le_bytes([field[0], field[1], field[2], 0]))
    };
    let mut held = ContainerAnimation {
        frames: 0,
        width: 0,
        height: 0,
        duration_ms: 0,
        loop_count: None,
    };
    let mut still = false;
    let mut offset = 12;
    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let size = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().ok()?) as usize;
        let payload = offset + 8;
        let end = payload.saturating_add(size);
        if end > bytes.len() {
            break;
        }
        match id {
            b"VP8X" if size >= 10 => {
                held.width = u24(payload + 4)? + 1;
                held.height = u24(payload + 7)? + 1;
            }
            b"ANIM" if size >= 6 => {
                held.loop_count = Some(u32::from(u16::from_le_bytes([
                    bytes[payload + 4],
                    bytes[payload + 5],
                ])));
            }
            b"ANMF" if size >= 16 => {
                held.frames = held.frames.saturating_add(1);
                held.duration_ms += u64::from(u24(payload + 12)?);
                // Offsets are stored halved, sizes minus one.
                let x = u24(payload)? * 2;
                let y = u24(payload + 3)? * 2;
                let mut width = u24(payload + 6)? + 1;
                let mut height = u24(payload + 9)? + 1;
                if let Some((coded_width, coded_height)) = webp_coded_size(bytes, payload + 16, end)
                {
                    width = width.max(coded_width);
                    height = height.max(coded_height);
                }
                held.width = held.width.max(x + width);
                held.height = held.height.max(y + height);
            }
            b"VP8 " | b"VP8L" => {
                still = true;
                if let Some((width, height)) = webp_coded_size(bytes, offset, end) {
                    held.width = held.width.max(width);
                    held.height = held.height.max(height);
                }
            }
            _ => {}
        }
        offset = end + (size & 1);
    }
    if held.frames == 0 {
        if !still {
            return None;
        }
        held.frames = 1;
    }
    Some(held)
}

/// The size a `VP8 ` or `VP8L` bitstream codes, from the first such chunk
/// between `start` and `end`; the header a decoder reads before it
/// allocates. `None` when there is no bitstream chunk or its header is cut
/// short.
fn webp_coded_size(bytes: &[u8], start: usize, end: usize) -> Option<(u32, u32)> {
    let mut offset = start;
    while end.saturating_sub(offset) >= 8 {
        let size = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().ok()?) as usize;
        let payload = offset + 8;
        let header = &bytes[payload..payload.saturating_add(size).min(end)];
        match &bytes[offset..offset + 4] {
            // A key frame's tag, the start code, then 14-bit sides.
            b"VP8 " if header.len() >= 10 && header[3..6] == [0x9d, 0x01, 0x2a] => {
                let width = u16::from_le_bytes([header[6], header[7]]) & 0x3fff;
                let height = u16::from_le_bytes([header[8], header[9]]) & 0x3fff;
                return Some((u32::from(width), u32::from(height)));
            }
            // The signature, then 14-bit sides minus one.
            b"VP8L" if header.len() >= 5 && header[0] == 0x2f => {
                let bits = u32::from_le_bytes(header[1..5].try_into().ok()?);
                return Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1));
            }
            b"VP8 " | b"VP8L" => return None,
            _ => {}
        }
        offset = payload.saturating_add(size).saturating_add(size & 1);
    }
    None
}

/// An APNG's frames: `acTL` declares the count and the plays, each frame
/// has an `fcTL` with its delay, and `IHDR` is the canvas. A PNG without an
/// `acTL` is one still frame, whatever `fcTL` chunks it carries, as decoders
/// read it.
///
/// In an APNG the canvas is `IHDR`'s grown to cover every frame, as in a
/// GIF: each `fcTL` states its own offset and size, and the frame's data is
/// decoded at that size, however small a canvas `IHDR` claims.
fn png_frames(bytes: &[u8]) -> Option<ContainerAnimation> {
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return None;
    }
    let u32_at = |at: usize| -> Option<u32> {
        Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
    };
    let mut held = ContainerAnimation {
        frames: 1,
        width: 0,
        height: 0,
        duration_ms: 0,
        loop_count: None,
    };
    let mut declared = None;
    let mut controls = 0_u32;
    let (mut reach_width, mut reach_height) = (0_u32, 0_u32);
    let mut offset = 8;
    while offset + 12 <= bytes.len() {
        let size = u32_at(offset)? as usize;
        let payload = offset + 8;
        let end = offset.saturating_add(12 + size);
        if end > bytes.len() {
            break;
        }
        match &bytes[offset + 4..offset + 8] {
            b"IHDR" if size >= 8 => {
                held.width = u32_at(payload)?;
                held.height = u32_at(payload + 4)?;
            }
            b"acTL" if size >= 8 => {
                declared = Some(u32_at(payload)?);
                held.loop_count = Some(u32_at(payload + 4)?);
            }
            b"fcTL" if size >= 26 => {
                controls = controls.saturating_add(1);
                reach_width =
                    reach_width.max(u32_at(payload + 12)?.saturating_add(u32_at(payload + 4)?));
                reach_height =
                    reach_height.max(u32_at(payload + 16)?.saturating_add(u32_at(payload + 8)?));
                let numerator = u64::from(u16::from_be_bytes([
                    bytes[payload + 20],
                    bytes[payload + 21],
                ]));
                let denominator =
                    match u16::from_be_bytes([bytes[payload + 22], bytes[payload + 23]]) {
                        0 => 100,
                        denominator => u64::from(denominator),
                    };
                held.duration_ms += numerator * 1000 / denominator;
            }
            b"IEND" => break,
            _ => {}
        }
        offset = end;
    }
    match declared {
        // The larger of the declaration and the frames actually present: a
        // lying header is exactly what the scan is for.
        Some(declared) => {
            held.frames = declared.max(controls).max(1);
            held.width = held.width.max(reach_width);
            held.height = held.height.max(reach_height);
        }
        None => {
            held.duration_ms = 0;
            held.loop_count = None;
        }
    }
    Some(held)
}

/// An AVIF sequence's frames: the samples of its picture track, timed by the
/// track's `stts` in its `mdhd` timescale. An AVIF without a movie track is
/// one still item. A sequence has no field for a play count that this
/// reads, so `loop_count` is `None`.
///
/// The canvas covers every visual track, the alpha track's too, as each
/// track's `tkhd` and each of its sample entries state it: a decoder
/// allocates the size the sample entry codes, however small a track header
/// claims. The frame count is the largest any of those tracks holds.
fn avif_frames(bytes: &[u8]) -> Option<ContainerAnimation> {
    if !validate_signature(SourceFormat::Avif, bytes) {
        return None;
    }
    let still = ContainerAnimation {
        frames: 1,
        width: 0,
        height: 0,
        duration_ms: 0,
        loop_count: None,
    };
    let Some(moov) = box_range(bytes, 0, bytes.len(), b"moov") else {
        return Some(still);
    };
    let u32_at = |at: usize| -> Option<u32> {
        Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
    };
    let (mut frames, mut width, mut height) = (0_u32, 0_u32, 0_u32);
    let mut duration_ms = None;
    let mut scan = moov.start;
    while let Some(trak) = box_range(bytes, scan, moov.end, b"trak") {
        scan = trak.end;
        let Some(mdia) = box_range(bytes, trak.start, trak.end, b"mdia") else {
            continue;
        };
        let handler = box_range(bytes, mdia.start, mdia.end, b"hdlr")
            .filter(|hdlr| hdlr.end - hdlr.start >= 12)
            .map(|hdlr| &bytes[hdlr.start + 8..hdlr.start + 12]);
        let picture = matches!(handler, Some(b"pict" | b"vide"));
        if !picture && handler != Some(b"auxv") {
            continue;
        }
        let tkhd = box_range(bytes, trak.start, trak.end, b"tkhd")?;
        // Width and height close the box as 16.16 fixed point, whatever
        // its version.
        if tkhd.end - tkhd.start < 8 {
            return None;
        }
        width = width.max(u32_at(tkhd.end - 8)? >> 16);
        height = height.max(u32_at(tkhd.end - 4)? >> 16);
        let minf = box_range(bytes, mdia.start, mdia.end, b"minf")?;
        let stbl = box_range(bytes, minf.start, minf.end, b"stbl")?;
        if let Some(stsd) = box_range(bytes, stbl.start, stbl.end, b"stsd") {
            let (coded_width, coded_height) = sample_entries_size(bytes, stsd);
            width = width.max(coded_width);
            height = height.max(coded_height);
        }
        let stsz = box_range(bytes, stbl.start, stbl.end, b"stsz")?;
        frames = frames.max(u32_at(stsz.start + 8)?);
        if !picture || duration_ms.is_some() {
            continue;
        }
        let mdhd = box_range(bytes, mdia.start, mdia.end, b"mdhd")?;
        let timescale = match bytes.get(mdhd.start)? {
            0 => u32_at(mdhd.start + 12)?,
            _ => u32_at(mdhd.start + 20)?,
        };
        let mut ticks = 0_u64;
        if let Some(stts) = box_range(bytes, stbl.start, stbl.end, b"stts") {
            let entries = u32_at(stts.start + 4)? as usize;
            let mut at = stts.start + 8;
            for _ in 0..entries {
                if at + 8 > stts.end {
                    break;
                }
                ticks = ticks.saturating_add(u64::from(u32_at(at)?) * u64::from(u32_at(at + 4)?));
                at += 8;
            }
        }
        duration_ms = Some(if timescale == 0 {
            0
        } else {
            ticks.saturating_mul(1000) / u64::from(timescale)
        });
    }
    let Some(duration_ms) = duration_ms else {
        return Some(still);
    };
    Some(ContainerAnimation {
        frames: frames.max(1),
        width,
        height,
        duration_ms,
        loop_count: None,
    })
}

/// The largest size the sample entries of an `stsd` box code. A visual
/// sample entry's width and height follow its box header and 24 bytes of
/// fixed fields; an entry too short to hold them is skipped.
fn sample_entries_size(bytes: &[u8], stsd: std::ops::Range<usize>) -> (u32, u32) {
    let u16_at = |at: usize| u32::from(u16::from_be_bytes([bytes[at], bytes[at + 1]]));
    let (mut width, mut height) = (0, 0);
    // The full box's version and flags, then the entry count.
    let mut offset = stsd.start + 8;
    while offset + 8 <= stsd.end {
        let size = u32::from_be_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]) as usize;
        if size < 8 || offset + size > stsd.end {
            break;
        }
        if size >= 36 {
            width = width.max(u16_at(offset + 32));
            height = height.max(u16_at(offset + 34));
        }
        offset += size;
    }
    (width, height)
}

pub async fn sha256_file(path: &Path) -> Result<String, std::io::Error> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// The report ImageMagick prints for `-format "%w %h %[opaque]\n" info:`.
///
/// The report is one width, height and opacity triple per frame, one line
/// each, so the number of lines is the number of frames. The whole report is
/// read, not just its first line — the authoritative check behind the
/// container scan, because it sees what the decoder sees.
fn parse_dimensions(bytes: &[u8]) -> Result<ImageDimensions, MediaError> {
    let output = std::str::from_utf8(bytes)
        .map_err(|_| MediaError::Invalid("Image dimensions could not be read.".to_owned()))?;
    let unreadable = || MediaError::Invalid("Image dimensions could not be read.".to_owned());
    let mut dimensions: Option<ImageDimensions> = None;
    let mut frames = 0_usize;
    for line in output.lines().filter(|line| !line.trim().is_empty()) {
        let mut parts = line.split_whitespace();
        let width: u32 = parts
            .next()
            .and_then(|value| value.parse().ok())
            .ok_or_else(unreadable)?;
        let height: u32 = parts
            .next()
            .and_then(|value| value.parse().ok())
            .ok_or_else(unreadable)?;
        let opaque = match parts.next() {
            Some(value) if value.eq_ignore_ascii_case("true") => true,
            Some(value) if value.eq_ignore_ascii_case("false") => false,
            _ => {
                return Err(MediaError::Invalid(
                    "Image opacity could not be read.".to_owned(),
                ));
            }
        };
        if width == 0 || height == 0 {
            return Err(MediaError::Invalid(
                "The image has invalid dimensions.".to_owned(),
            ));
        }
        frames += 1;
        dimensions.get_or_insert(ImageDimensions {
            width,
            height,
            opaque,
            animation: None,
        });
    }
    if frames > 1 {
        return Err(MediaError::MultiFrame(format!(
            "ImageMagick reports {frames} frames; Atlas accepts single-frame images only."
        )));
    }
    dimensions.ok_or_else(unreadable)
}

/// Whether `magick -list configure` names `wanted` among the delegates.
fn has_delegate(configure: &str, wanted: &str) -> bool {
    configure
        .lines()
        .filter_map(|line| line.strip_prefix("DELEGATES"))
        .flat_map(str::split_whitespace)
        .any(|delegate| delegate == wanted)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{
        AnimationLimits, AnimationReport, AnimationSupport, ContainerAnimation, ImageDimensions,
        ImageProcessor, MediaError, SRGB_PROFILE, SourceAnimation, detect_multiframe,
        ensure_exact_outputs, has_delegate, parse_animation_report, parse_dimensions, read_formats,
        read_write_formats, scan_animation, validate_signature,
    };
    use crate::model::{RenditionFormat, RenditionRecord, SourceFormat};
    use std::path::Path;
    use std::time::Duration;

    /// The listing a build without loadable modules prints.
    const STATIC_BUILD_LISTING: &str = "   Format  Mode  Description\n\
        -------------------------------------------------------------------------------\n\
        \x20    3FR  r--   Hasselblad CFV/H3D39II Raw Format (0.22.1-Release)\n\
        \x20   AVIF* HEIC      rw+   AV1 Image File Format\n\
        \x20   HEIC* HEIC      rw+   High Efficiency Image Format\n\
        \x20    JXL* rw+   JPEG XL (ISO/IEC 18181) (libjxl 0.12.0)\n\
        \x20   JPEG* rw-   Joint Photographic Experts Group JFIF format\n\
        \x20    PNG* rw-   Portable Network Graphics (libpng 1.6.58)\n\
        \x20   WEBP* rw+   WebP Image Format (libwebp 1.6.0 [0210])\n";

    /// The listing a build with loadable modules prints, which is how Debian
    /// and Ubuntu ship ImageMagick: the module the format lives in sits
    /// between the name and the mode.
    const MODULE_BUILD_LISTING: &str = " Format  Module    Mode  Description\n\
        -------------------------------------------------------------------------------\n\
        \x20    3FR  DNG       r--   Hasselblad CFV/H3D39II Raw Format (0.22.1-Release)\n\
        \x20   AVIF  HEIC      rw+   AV1 Image File Format\n\
        \x20   HEIC  HEIC      rw+   High Efficiency Image Format\n\
        \x20    JXL  JXL       rw+   JPEG XL (ISO/IEC 18181) (libjxl 0.12.0)\n\
        \x20   JPEG  JPEG      rw-   Joint Photographic Experts Group JFIF format\n\
        \x20    PNG  PNG       rw-   Portable Network Graphics (libpng 1.6.58)\n\
        \x20   WEBP  WEBP      rw+   WebP Image Format (libwebp 1.6.0 [0210])\n";

    /// The mode column is found by its shape, not by its position: a module
    /// build puts the module's name where a static build puts the mode, and
    /// reading that column as the mode finds nothing that reads and writes.
    #[test]
    fn the_codec_listing_is_read_the_same_way_in_both_shapes() {
        for listing in [STATIC_BUILD_LISTING, MODULE_BUILD_LISTING] {
            let available = read_write_formats(listing);
            for required in ["AVIF", "HEIC", "JXL", "JPEG", "PNG", "WEBP"] {
                assert!(
                    available.iter().any(|format| format == required),
                    "{required} is missing from {available:?}"
                );
            }
            // A format that only reads is not a format Atlas can write a
            // rendition in.
            assert!(!available.iter().any(|format| format == "3FR"));
            // An accepted upload format only has to be readable, so a build
            // without the JXL writer can still accept a JPEG XL source.
            assert!(read_formats(listing).iter().any(|format| format == "3FR"));
        }
    }

    /// The header of the listing is not a format, and neither is a line
    /// without a mode.
    #[test]
    fn a_listing_without_modes_yields_no_formats() {
        assert!(read_write_formats("   Format  Mode  Description\n").is_empty());
        assert!(read_write_formats("").is_empty());
        assert!(read_formats("").is_empty());
    }

    /// Startup requires a writer only for configured formats, but still
    /// requires the accepted source formats to be readable.
    #[cfg(unix)]
    #[tokio::test]
    async fn startup_checks_configured_writers_and_source_readers() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("magick");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             cat <<'EOF'\n\
             \x20   Format  Mode  Description\n\
             \x20   AVIF* rw+   AV1 Image File Format\n\
             \x20   HEIC* rw+   High Efficiency Image Format\n\
             \x20    JXL* r--   JPEG XL, read-only in this fake build\n\
             \x20   JPEG* rw-   Joint Photographic Experts Group JFIF format\n\
             \x20    PNG* rw-   Portable Network Graphics\n\
             \x20   WEBP* rw-   WebP Image Format\n\
             EOF\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let processor = ImageProcessor::new(
            script.display().to_string(),
            std::path::PathBuf::from("/tmp/sRGB.icc"),
            40_000_000,
            12_000,
            Duration::from_secs(45),
        );

        // A WebP-only instance accepts a JPEG XL source even though its build
        // cannot write one.
        processor
            .verify_formats(&[RenditionFormat::Webp])
            .await
            .expect("read support is enough for an accepted source format");

        let error = processor
            .verify_formats(&[RenditionFormat::Jxl])
            .await
            .unwrap_err();
        match error {
            MediaError::Invalid(message) => assert!(
                message.contains("JXL"),
                "the message should name the missing writer: {message}"
            ),
            other => panic!("expected a missing-writer error, got {other:?}"),
        }
    }

    #[test]
    fn signature_allowlist_rejects_raw_image_bytes() {
        assert!(validate_signature(SourceFormat::Jpeg, b"\xff\xd8\xff\xe0"));
        assert!(!validate_signature(SourceFormat::Jpeg, b"II*\0raw data"));
        assert!(validate_signature(
            SourceFormat::Png,
            b"\x89PNG\r\n\x1a\nmore"
        ));
        assert!(validate_signature(SourceFormat::Webp, b"RIFF\0\0\0\0WEBP"));
    }

    /// An EBML header with optional elements before one `DocType` element.
    fn webm_with_prefix(doc_type: &[u8], prefix: &[u8]) -> Vec<u8> {
        let mut body = prefix.to_vec();
        body.extend_from_slice(&[0x42, 0x82, 0x80 | doc_type.len() as u8]);
        body.extend_from_slice(doc_type);
        let mut bytes = vec![0x1a, 0x45, 0xdf, 0xa3, 0x80 | body.len() as u8];
        bytes.extend(body);
        bytes.extend_from_slice(b"\0\0\0\0");
        bytes
    }

    fn webm_with_doctype(doc_type: &[u8]) -> Vec<u8> {
        webm_with_prefix(doc_type, &[])
    }

    /// An ISOBMFF `ftyp` box with an explicit major brand, minor version and
    /// compatible brands.
    fn ftyp(major: &[u8; 4], minor: &[u8; 4], compatible: &[&[u8; 4]]) -> Vec<u8> {
        let mut body = major.to_vec();
        body.extend_from_slice(minor);
        for brand in compatible {
            body.extend_from_slice(*brand);
        }
        let mut bytes = ((8 + body.len()) as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(b"ftyp");
        bytes.extend(body);
        bytes
    }

    #[test]
    fn video_containers_are_told_apart_by_brand_and_doctype() {
        let mp4 = b"\0\0\0\x18ftypisom\0\0\0\0isommp42";
        assert!(validate_signature(SourceFormat::Mp4, mp4));
        assert!(!validate_signature(SourceFormat::Webm, mp4));
        assert!(!validate_signature(
            SourceFormat::Mp4,
            &webm_with_doctype(b"webm")
        ));

        // Still-image brands share `ftyp` and must not become videos.
        for image_brand in [b"avif".as_slice(), b"avis", b"heic", b"hevc"] {
            let mut bytes = b"\0\0\0\x18ftyp".to_vec();
            bytes.extend_from_slice(image_brand);
            bytes.extend_from_slice(b"\0\0\0\0");
            bytes.extend_from_slice(image_brand);
            bytes.extend_from_slice(b"mif1");
            assert!(
                !validate_signature(SourceFormat::Mp4, &bytes),
                "{:?} was accepted as MP4",
                String::from_utf8_lossy(image_brand)
            );
        }

        assert!(validate_signature(
            SourceFormat::Webm,
            &webm_with_doctype(b"webm")
        ));
        assert!(!validate_signature(
            SourceFormat::Webm,
            &webm_with_doctype(b"matroska")
        ));
        assert!(!validate_signature(SourceFormat::Webm, b"\x1a\x45\xdf\xa3"));
    }

    #[test]
    fn webm_accepts_variable_length_element_ids_before_doctype() {
        // A Void (0xEC) and a CRC-32 (0xBF) element may precede DocType and
        // both use one-byte IDs; the walk must not assume two-byte IDs.
        for prefix in [vec![0xEC, 0x80], vec![0xBF, 0x84, 0, 0, 0, 0]] {
            assert!(validate_signature(
                SourceFormat::Webm,
                &webm_with_prefix(b"webm", &prefix)
            ));
        }
    }

    #[test]
    fn the_mp4_minor_version_is_not_a_brand() {
        let file = ftyp(b"isom", b"avif", &[]);
        assert!(validate_signature(SourceFormat::Mp4, &file));
        assert!(!validate_signature(SourceFormat::Avif, &file));

        let avif = ftyp(b"avif", b"isom", &[b"mif1"]);
        assert!(validate_signature(SourceFormat::Avif, &avif));
        assert!(!validate_signature(SourceFormat::Mp4, &avif));
    }

    #[test]
    fn image_dimensions_are_parsed() {
        let dimensions = parse_dimensions(b"640 480 true").unwrap();
        assert_eq!(dimensions.width, 640);
        assert_eq!(dimensions.height, 480);
        assert!(dimensions.opaque);
    }

    /// ImageMagick prints one width, height and opacity line per frame, so
    /// the number of lines is the number of frames. Reading only the first
    /// line would confirm the upload while the rendition quietly held the
    /// first frame alone.
    #[test]
    fn a_multi_frame_report_is_refused() {
        for report in ["60 40 True\n60 40 False", "60 40 True\n1 1 False"] {
            let error = parse_dimensions(report.as_bytes()).unwrap_err();
            assert!(
                matches!(error, MediaError::MultiFrame(_)),
                "{report} should read as more than one frame, said {error}"
            );
        }
        let dimensions = parse_dimensions(b"640 480 false").unwrap();
        assert!(!dimensions.opaque);
        assert!(matches!(
            parse_dimensions(b"640 480 banana").unwrap_err(),
            MediaError::Invalid(_)
        ));
        assert!(matches!(
            parse_dimensions(b"").unwrap_err(),
            MediaError::Invalid(_)
        ));
    }

    /// A `RIFF`/`WEBP` container with chunks of the given kinds.
    fn webp_with(chunks: &[(&'static [u8; 4], Vec<u8>)]) -> Vec<u8> {
        let mut bytes = b"RIFF\0\0\0\0WEBP".to_vec();
        for (kind, body) in chunks.iter() {
            bytes.extend_from_slice(kind.as_slice());
            bytes.extend_from_slice(&(body.len() as u32).to_le_bytes());
            bytes.extend_from_slice(body);
            if body.len() % 2 == 1 {
                bytes.push(0);
            }
        }
        bytes
    }

    #[test]
    fn an_animated_webp_is_refused_by_its_anmf_chunk() {
        let still = webp_with(&[(b"VP8X", vec![0_u8; 10]), (b"VP8 ", vec![0_u8; 32])]);
        assert!(detect_multiframe(SourceFormat::Webp, &still).is_none());

        let animated = webp_with(&[
            (b"VP8X", vec![0_u8; 10]),
            (b"ANMF", vec![0_u8; 32]),
            (b"ANMF", vec![0_u8; 8]),
        ]);
        let evidence = detect_multiframe(SourceFormat::Webp, &animated).unwrap();
        assert!(evidence.contains("ANMF"), "said: {evidence}");
    }

    /// A PNG with chunks of the given kinds, CRCs left as zeroes: the scan
    /// walks chunk headers, not checksums.
    fn png_with(chunks: &[(&'static [u8; 4], Vec<u8>)]) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        for (kind, body) in chunks.iter() {
            bytes.extend_from_slice(&(body.len() as u32).to_be_bytes());
            bytes.extend_from_slice(kind.as_slice());
            bytes.extend_from_slice(body);
            bytes.extend_from_slice(&[0, 0, 0, 0]);
        }
        bytes
    }

    fn apng(num_frames: u32, fctl_chunks: usize) -> Vec<(&'static [u8; 4], Vec<u8>)> {
        // acTL declares the frame count first, then the play count.
        let mut header = num_frames.to_be_bytes().to_vec();
        header.extend_from_slice(&0_u32.to_be_bytes());
        let mut chunks: Vec<(&[u8; 4], Vec<u8>)> =
            vec![(b"IHDR", vec![0_u8; 13]), (b"acTL", header.to_vec())];
        for _ in 0..fctl_chunks {
            chunks.push((b"fcTL", vec![0_u8; 26]));
        }
        chunks.push((b"IDAT", vec![0_u8; 4]));
        chunks.push((b"IEND", Vec::new()));
        chunks
    }

    #[test]
    fn an_apng_is_refused_by_its_animation_header() {
        // A single-frame APNG is still one picture.
        assert!(detect_multiframe(SourceFormat::Png, &png_with(&apng(1, 1))).is_none());
        // The declaration decides, and a lying declaration is caught by the
        // frame headers it cannot hide.
        let evidence = detect_multiframe(SourceFormat::Png, &png_with(&apng(2, 2))).unwrap();
        assert!(evidence.contains("acTL"), "said: {evidence}");
        let evidence = detect_multiframe(SourceFormat::Png, &png_with(&apng(1, 2))).unwrap();
        assert!(evidence.contains("fcTL"), "said: {evidence}");
        // An fcTL without an acTL is ignored, the way decoders ignore it.
        let orphans = vec![
            (b"IHDR", vec![0_u8; 13]),
            (b"fcTL", vec![0_u8; 26]),
            (b"IDAT", vec![0_u8; 4]),
            (b"IEND", Vec::new()),
        ];
        assert!(detect_multiframe(SourceFormat::Png, &png_with(&orphans)).is_none());
    }

    /// One ISOBMFF box: its size, type and body.
    fn box_bytes(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut bytes = ((8 + body.len()) as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(kind);
        bytes.extend_from_slice(body);
        bytes
    }

    /// An ISOBMFF file with a `ftyp` brand and, optionally, one movie track.
    fn isobmff(brand: &[u8; 4], handler: Option<&[u8; 4]>, samples: u32) -> Vec<u8> {
        let mut ftyp_body = brand.to_vec();
        ftyp_body.extend_from_slice(b"\0\0\0\0");
        let mut bytes = box_bytes(b"ftyp", &ftyp_body);

        if let Some(handler) = handler {
            let mut hdlr_body = [0_u8; 12];
            hdlr_body[8..12].copy_from_slice(handler);
            let stsz_body: [u8; 12] = [
                0, 0, 0, 0, // version and flags
                0, 0, 0, 0, // sample_size
                0, 0, 0, 0, // overwritten below with the sample count
            ];
            let mut stsz_body = stsz_body;
            stsz_body[8..12].copy_from_slice(&samples.to_be_bytes());
            let stbl = box_bytes(b"stbl", &box_bytes(b"stsz", &stsz_body));
            let minf = box_bytes(b"minf", &stbl);
            let mut mdia_body = box_bytes(b"hdlr", &hdlr_body);
            mdia_body.extend_from_slice(&minf);
            let trak = box_bytes(b"trak", &box_bytes(b"mdia", &mdia_body));
            bytes.extend_from_slice(&box_bytes(b"moov", &trak));
        }
        bytes
    }

    #[test]
    fn an_isobmff_sequence_is_refused_and_a_still_image_passes() {
        // A two-frame picture track is an animation, whatever its brand says.
        let evidence =
            detect_multiframe(SourceFormat::Avif, &isobmff(b"avif", Some(b"pict"), 2)).unwrap();
        assert!(evidence.contains("movie track"), "said: {evidence}");
        // The sequence brands are themselves the evidence, even when no track
        // is there for the walk to read.
        for (format, brand) in [(SourceFormat::Avif, b"avis"), (SourceFormat::Heic, b"hevc")] {
            let evidence = detect_multiframe(format, &isobmff(brand, None, 0)).unwrap();
            assert!(evidence.contains("brand"), "said: {evidence}");
        }
        // A still image: one frame or none, no sequence brand.
        assert!(
            detect_multiframe(SourceFormat::Heic, &isobmff(b"heic", Some(b"pict"), 1)).is_none()
        );
        assert!(detect_multiframe(SourceFormat::Avif, &isobmff(b"avif", None, 0)).is_none());
        // An audio or metadata track is not a frame.
        assert!(
            detect_multiframe(SourceFormat::Heic, &isobmff(b"heic", Some(b"soun"), 9)).is_none()
        );
    }

    #[test]
    fn formats_without_a_scan_lean_on_the_report() {
        for format in [
            SourceFormat::Jpeg,
            SourceFormat::Jxl,
            SourceFormat::Pdf,
            SourceFormat::Doc,
            SourceFormat::Docx,
            SourceFormat::Mp4,
            SourceFormat::Webm,
        ] {
            assert!(detect_multiframe(format, &isobmff(b"hevc", Some(b"pict"), 9)).is_none());
        }
    }

    #[test]
    fn lcms_is_found_only_on_the_delegates_line() {
        let configure = "NAME           ImageMagick\n\
                         DELEGATES      bzlib heic jpeg lcms png webp zlib\n\
                         FEATURES       Cipher DPC HDRI\n";
        assert!(has_delegate(configure, "lcms"));
        assert!(!has_delegate(
            "DELEGATES      bzlib heic jpeg png webp zlib\nLIBS           -llcms2\n",
            "lcms"
        ));
    }

    /// The two bytes that start a JPEG XL, from the two encoders that exist.
    const JXL_CODESTREAM: &[u8] = b"\xff\x0a\x68\x06\x7e\x0e";
    const JXL_CONTAINER: &[u8] = b"\x00\x00\x00\x0cJXL \x0d\x0a\x87\x0a";

    #[test]
    fn jpeg_xl_is_accepted_in_both_of_its_serialisations() {
        // ImageMagick writes the bare codestream; most other encoders write the
        // ISOBMFF container. Rejecting either breaks a round trip.
        assert!(validate_signature(SourceFormat::Jxl, JXL_CODESTREAM));
        assert!(validate_signature(SourceFormat::Jxl, JXL_CONTAINER));
        assert!(!validate_signature(
            SourceFormat::Jxl,
            b"\xff\xd8\xff\xe0jpeg"
        ));
        assert!(!validate_signature(SourceFormat::Jxl, b"\x89PNG\r\n\x1a\n"));
    }

    #[test]
    fn avif_and_heic_are_told_apart_by_their_brand() {
        // Both are ISO base media files starting with an `ftyp` box, so the
        // brand inside it is the only thing that distinguishes them.
        assert!(validate_signature(
            SourceFormat::Avif,
            b"\x00\x00\x00\x1cftypavif\x00\x00\x00\x00"
        ));
        assert!(validate_signature(
            SourceFormat::Avif,
            b"\x00\x00\x00\x1cftypavis"
        ));
        assert!(validate_signature(
            SourceFormat::Heic,
            b"\x00\x00\x00\x18ftypheic\x00\x00\x00\x00"
        ));
        assert!(validate_signature(
            SourceFormat::Heic,
            // A major brand of mif1 with heic listed as compatible: a real
            // shape, not a contrived one.
            b"\x00\x00\x00\x20ftypmif1\x00\x00\x00\x00heicmif1"
        ));

        // An AVIF renamed to .heic, and the reverse, are the case this exists
        // for: the bytes would decode fine, just not as what was declared.
        assert!(!validate_signature(
            SourceFormat::Heic,
            b"\x00\x00\x00\x1cftypavif\x00\x00\x00\x00"
        ));
        assert!(!validate_signature(
            SourceFormat::Avif,
            b"\x00\x00\x00\x18ftypheic\x00\x00\x00\x00"
        ));
        // Neither is anything else that merely starts with four bytes.
        assert!(!validate_signature(
            SourceFormat::Avif,
            b"\x00\x00\x00\x1cftyp"
        ));
        assert!(!validate_signature(
            SourceFormat::Heic,
            b"\x89PNG\r\n\x1a\n"
        ));
    }

    #[test]
    fn every_accepted_image_format_recognises_its_own_bytes() {
        // A format that cannot be recognised from its own output would only be
        // found out about when somebody tried to upload a file Atlas made.
        for (format, bytes) in [
            (SourceFormat::Jpeg, &b"\xff\xd8\xff\xe0"[..]),
            (SourceFormat::Png, &b"\x89PNG\r\n\x1a\n"[..]),
            (SourceFormat::Webp, &b"RIFF\0\0\0\0WEBP"[..]),
            (SourceFormat::Avif, &b"\x00\x00\x00\x1cftypavif"[..]),
            (SourceFormat::Jxl, JXL_CODESTREAM),
            (SourceFormat::Heic, &b"\x00\x00\x00\x18ftypheic"[..]),
        ] {
            assert!(validate_signature(format, bytes), "{format:?}");
            assert!(
                !validate_signature(format, b"not an image at all"),
                "{format:?}"
            );
        }
    }

    /// The image the fidelity test converts.
    ///
    /// A synthetic photograph — smooth gradients, a soft-edged shape, a dark
    /// band and a patch of fine texture — committed rather than generated, so
    /// that the numbers stay comparable between runs and between machines.
    /// It is a JPEG, like most of what a camera produces, so the test also
    /// covers the conventional fallback rather than the lossless one.
    pub(crate) const REFERENCE_IMAGE: &str =
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/reference.jpg");

    /// The width the fidelity test converts at. One is enough: the encoders
    /// behave the same way at every size, and a second width would only double
    /// the time the test takes.
    pub(crate) const FIDELITY_WIDTH: u32 = 320;

    /// How close a rendition has to stay to the source, per format.
    ///
    /// These are floors, not exact values, so an encoder that legitimately
    /// does better does not break the build. They are calibrated against the
    /// ImageMagick the development shell pins, which measures about 39.7 dB
    /// for JPEG XL, 39.6 for AVIF, 40.2 for WebP and 40.9 for the JPEG
    /// fallback on the fixture below, and every floor sits a decibel or two
    /// under that. A floor is a floor: a build whose encoders measure lower
    /// than this has genuinely got worse, and the number to raise is here.
    const FIDELITY_FLOORS: &[(&str, f64)] = &[
        ("jxl", 38.0),
        ("avif", 36.0),
        ("webp", 37.0),
        ("jpeg", 37.0),
        // PNG is lossless, so it should match the reference exactly. The floor
        // leaves room for colour-space rounding in the decoder.
        ("png", 50.0),
    ];

    /// A rendition has to be a faithful copy of the source.
    ///
    /// Every other test in this file checks that a rendition *exists*, that it
    /// has the right width, that it has the right signature. None of them
    /// notice that the encoder settings changed and the pictures quietly got
    /// worse: a flag that costs seven decibels passes every other check in the
    /// suite. This one measures the distance between the rendition and the
    /// image the encoder was given, and refuses to let it grow.
    #[tokio::test]
    async fn renditions_stay_close_to_the_source() {
        require_image_magick();

        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path().join("sRGB.icc");
        std::fs::write(&profile, SRGB_PROFILE).unwrap();
        let processor = ImageProcessor::new(
            "magick".to_owned(),
            profile,
            40_000_000,
            12_000,
            Duration::from_secs(45),
        );

        let source = directory.path().join("source.jpg");
        std::fs::copy(REFERENCE_IMAGE, &source).unwrap();

        let dimensions = processor
            .inspect(&source, SourceFormat::Jpeg, directory.path())
            .await
            .expect("the reference image should be readable");
        let renditions = processor
            .generate(
                &source,
                SourceFormat::Jpeg,
                dimensions,
                &[FIDELITY_WIDTH],
                &RenditionFormat::ALL,
                directory.path(),
            )
            .await
            .expect("the reference image should convert");

        // A JPEG source gets both conventional formats as well as the three
        // modern ones.
        assert_eq!(renditions.len(), 5, "every format should be written");
        assert_renditions_are_faithful(
            &processor,
            &source,
            &renditions,
            directory.path(),
            directory.path(),
        )
        .await;
    }

    /// Hold every rendition of the reference image to its format's floor.
    ///
    /// Shared with the re-encode path, which has to meet the same floors as
    /// the upload: a re-encode exists to correct an encoding, and one that
    /// quietly made the pictures worse would be the bug it was meant to fix.
    /// The renditions are read from `rendition_dir`; the lossless references
    /// they are measured against are written to `scratch`.
    pub(crate) async fn assert_renditions_are_faithful(
        processor: &ImageProcessor,
        source: &Path,
        renditions: &[RenditionRecord],
        rendition_dir: &Path,
        scratch: &Path,
    ) {
        for rendition in renditions {
            let key = rendition.format.key();
            let floor = FIDELITY_FLOORS
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, floor)| *floor)
                .unwrap_or_else(|| panic!("no fidelity floor for {key}"));

            // What the rendition would be if the encoder lost nothing: the
            // same image, resized the same way, written losslessly. It is
            // written with `-write` rather than as a second bare file name,
            // because a file name after the input is another *input* to
            // ImageMagick, not the output.
            let reference = scratch.join(format!("reference-{key}.png"));
            let mut args =
                processor.base_args(&format!("JPEG:{}", source.display()), rendition.width);
            args.push("-write".to_owned());
            args.push(format!("PNG:{}", reference.display()));
            args.push("null:".to_owned());
            processor
                .run(args, scratch)
                .await
                .expect("the reference should render");

            let expected =
                decode_to_rgb(processor, &format!("PNG:{}", reference.display()), scratch).await;
            let actual = decode_to_rgb(
                processor,
                &format!(
                    "{}:{}",
                    rendition.format.magick_name(),
                    rendition_dir.join(&rendition.file_name).display()
                ),
                scratch,
            )
            .await;

            let measured = peak_signal_to_noise_ratio(&expected, &actual);
            assert!(
                measured >= floor,
                "the {key} rendition is {measured:.2} dB from the source, \
                 below the {floor:.1} dB floor"
            );
        }
    }

    /// The raw 8-bit RGB pixels of an image, so two of them can be compared.
    async fn decode_to_rgb(processor: &ImageProcessor, input: &str, staging: &Path) -> Vec<u8> {
        processor
            .run(
                [
                    input.to_owned(),
                    "-depth".to_owned(),
                    "8".to_owned(),
                    "rgb:-".to_owned(),
                ],
                staging,
            )
            .await
            .expect("ImageMagick should decode the image it wrote")
            .stdout
    }

    /// The peak signal-to-noise ratio of two images, in decibels.
    ///
    /// The peak is 255, because the images are compared as 8-bit RGB, which
    /// is what every format Atlas writes carries.
    fn peak_signal_to_noise_ratio(expected: &[u8], actual: &[u8]) -> f64 {
        assert_eq!(
            expected.len(),
            actual.len(),
            "the two images are not the same size"
        );
        let mut squared = 0f64;
        for (left, right) in expected.iter().zip(actual) {
            let difference = f64::from(*left) - f64::from(*right);
            squared += difference * difference;
        }
        if squared == 0.0 {
            return f64::INFINITY;
        }
        let mean = squared / expected.len() as f64;
        10.0 * (255.0f64 * 255.0 / mean).log10()
    }

    /// A transparent source cannot be written as JPEG. A configuration that
    /// offers no alpha-capable format refuses the upload instead of silently
    /// flattening the image onto a colour.
    #[tokio::test]
    async fn a_transparent_source_refuses_a_jpeg_only_configuration() {
        require_image_magick();

        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path().join("sRGB.icc");
        std::fs::write(&profile, SRGB_PROFILE).unwrap();
        let processor = ImageProcessor::new(
            "magick".to_owned(),
            profile,
            40_000_000,
            12_000,
            Duration::from_secs(45),
        );

        let source = directory.path().join("transparent.png");
        let generated = std::process::Command::new("magick")
            .args(["-size", "60x40", "xc:none"])
            .arg(format!("PNG:{}", source.display()))
            .output()
            .unwrap();
        assert!(
            generated.status.success(),
            "could not generate a transparent PNG fixture"
        );

        let dimensions = processor
            .inspect(&source, SourceFormat::Png, directory.path())
            .await
            .unwrap();
        assert!(!dimensions.opaque, "the fixture should have transparency");

        let error = processor
            .generate(
                &source,
                SourceFormat::Png,
                dimensions,
                &[60],
                &[RenditionFormat::Jpeg],
                directory.path(),
            )
            .await
            .unwrap_err();
        match error {
            MediaError::Invalid(message) => assert!(
                message.contains("transparency"),
                "the refusal should name transparency: {message}"
            ),
            other => panic!("expected a clear refusal, got {other:?}"),
        }

        // The same source converts when at least one configured format can
        // carry alpha, and only the configured formats are written.
        let renditions = processor
            .generate(
                &source,
                SourceFormat::Png,
                dimensions,
                &[60],
                &[RenditionFormat::Webp, RenditionFormat::Png],
                directory.path(),
            )
            .await
            .expect("WebP and PNG can both store transparency");
        let formats: Vec<RenditionFormat> = renditions
            .iter()
            .map(|rendition| rendition.format)
            .collect();
        assert_eq!(formats, vec![RenditionFormat::Webp, RenditionFormat::Png]);
    }

    /// The JPEG XL rendition is written before any quality or distance is set.
    ///
    /// A quality setting applies to every write after it, and ImageMagick's
    /// JPEG XL coder turns one into a libjxl *distance* rather than a
    /// quality. So a quality left in force by an earlier write decides how
    /// lossy the JPEG XL rendition is, without anything in the response
    /// saying so. The fidelity test above cannot see this on its own: the
    /// distance a stray quality produces is worth about a decibel and a half,
    /// which is inside the margin a floor has to leave for an encoder that
    /// legitimately improves. This test sees the flag itself.
    #[test]
    fn the_jpeg_xl_write_carries_no_quality() {
        let processor = ImageProcessor::new(
            "magick".to_owned(),
            std::path::PathBuf::from("/tmp/sRGB.icc"),
            40_000_000,
            12_000,
            Duration::from_secs(45),
        );
        let formats = ImageProcessor::generation_formats(&RenditionFormat::ALL, true);
        let outputs = ImageProcessor::output_paths(std::path::Path::new("/tmp"), 320, &formats);
        let args = processor.rendition_args("JPEG:/tmp/source.jpg", 320, &outputs);

        assert_eq!(
            outputs[0].0,
            RenditionFormat::Jxl,
            "JPEG XL is written first"
        );
        let jxl = args
            .iter()
            .position(|argument| argument.starts_with("JXL:"))
            .expect("the JPEG XL rendition is written");
        assert!(
            !args[..jxl].iter().any(|argument| argument == "-quality"),
            "a quality is in force when the JPEG XL rendition is written, \
             and ImageMagick turns it into a libjxl distance: {args:?}"
        );
        assert!(
            !args
                .iter()
                .any(|argument| argument.starts_with("jxl:distance=")),
            "JPEG XL should use libjxl's own distance, not an unverified define: {args:?}"
        );
    }

    /// Only the configured formats are written, in the order their encoder
    /// settings require.
    #[test]
    fn a_configured_subset_writes_only_those_formats() {
        let processor = ImageProcessor::new(
            "magick".to_owned(),
            std::path::PathBuf::from("/tmp/sRGB.icc"),
            40_000_000,
            12_000,
            Duration::from_secs(45),
        );
        let formats = ImageProcessor::generation_formats(
            &[RenditionFormat::Webp, RenditionFormat::Png],
            true,
        );
        assert_eq!(
            formats,
            vec![RenditionFormat::Webp, RenditionFormat::Png],
            "WebP is written before PNG, and no unconfigured format is added"
        );
        let outputs = ImageProcessor::output_paths(std::path::Path::new("/tmp"), 320, &formats);
        let args = processor.rendition_args("PNG:/tmp/source.png", 320, &outputs);
        let writes: Vec<&str> = args
            .iter()
            .enumerate()
            .filter(|(_, argument)| argument.as_str() == "-write")
            .filter_map(|(index, _)| args.get(index + 1).map(String::as_str))
            .collect();
        assert_eq!(
            writes,
            vec!["WEBP:/tmp/w320.webp", "PNG:/tmp/w320.png"],
            "only the configured formats are written: {args:?}"
        );
        assert!(
            !args.iter().any(|argument| argument.starts_with("JXL:")),
            "an unconfigured JPEG XL write slipped in: {args:?}"
        );
    }

    /// Transparency selects the alpha-capable formats, and a JPEG-only
    /// configuration has no format that can represent the source.
    #[test]
    fn transparent_sources_never_select_jpeg() {
        assert_eq!(
            ImageProcessor::generation_formats(&RenditionFormat::ALL, false),
            vec![
                RenditionFormat::Jxl,
                RenditionFormat::Webp,
                RenditionFormat::Avif,
                RenditionFormat::Png,
            ]
        );
        assert_eq!(
            ImageProcessor::generation_formats(&RenditionFormat::ALL, true),
            vec![
                RenditionFormat::Jxl,
                RenditionFormat::Webp,
                RenditionFormat::Avif,
                RenditionFormat::Jpeg,
                RenditionFormat::Png,
            ]
        );
        assert!(
            ImageProcessor::generation_formats(&[RenditionFormat::Jpeg], false).is_empty(),
            "JPEG cannot store the alpha channel"
        );
    }

    /// The container scan is not the last word: the per-frame report is. A
    /// file whose container hides its frames is still refused here, on the
    /// authority of what the decoder reports.
    #[tokio::test]
    async fn inspect_refuses_what_the_per_frame_report_counts() {
        require_image_magick();

        let directory = tempfile::tempdir().unwrap();
        let profile = directory.path().join("sRGB.icc");
        std::fs::write(&profile, SRGB_PROFILE).unwrap();
        let processor = ImageProcessor::new(
            "magick".to_owned(),
            profile,
            40_000_000,
            12_000,
            Duration::from_secs(45),
        );

        let animated = directory.path().join("animated.webp");
        let generated = std::process::Command::new("magick")
            .args([
                "-size", "60x40", "xc:red", "-delay", "10", "-size", "60x40", "xc:blue",
            ])
            .arg(format!("WEBP:{}", animated.display()))
            .output()
            .unwrap();
        assert!(
            generated.status.success(),
            "could not generate an animated WebP fixture"
        );

        let error = processor
            .inspect(&animated, SourceFormat::Webp, directory.path())
            .await
            .unwrap_err();
        assert!(
            matches!(error, MediaError::MultiFrame(_)),
            "a two-frame WebP should be refused by its report, said {error:?}"
        );
    }

    /// The fidelity test runs the real ImageMagick, so it needs the real
    /// ImageMagick.
    ///
    /// The development shell refuses to open without the codecs this needs,
    /// so a missing binary means the environment is broken rather than that
    /// the test has nothing to say. Failing says so out loud: a test that
    /// quietly passes without running is worse than no test at all.
    fn require_image_magick() {
        let available = std::process::Command::new("magick")
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        assert!(
            available,
            "ImageMagick is required for the fidelity test; run the tests inside `nix develop`"
        );
    }

    /// A real ImageMagick processor writing into `directory`.
    fn real_processor(directory: &Path) -> ImageProcessor {
        let profile = directory.join("sRGB.icc");
        std::fs::write(&profile, SRGB_PROFILE).unwrap();
        ImageProcessor::new(
            "magick".to_owned(),
            profile,
            40_000_000,
            12_000,
            Duration::from_secs(45),
        )
    }

    /// A GIF built byte by byte: a 4x2 canvas without a global colour table,
    /// an optional looping extension, then one graphic control extension and
    /// one image descriptor per delay.
    fn gif_with(repeats: Option<u16>, delays: &[u16]) -> Vec<u8> {
        let mut bytes = b"GIF89a".to_vec();
        bytes.extend_from_slice(&[4, 0, 2, 0, 0, 0, 0]);
        if let Some(repeats) = repeats {
            bytes.extend_from_slice(&[0x21, 0xff, 11]);
            bytes.extend_from_slice(b"NETSCAPE2.0");
            bytes.extend_from_slice(&[3, 1]);
            bytes.extend_from_slice(&repeats.to_le_bytes());
            bytes.push(0);
        }
        for delay in delays {
            bytes.extend_from_slice(&[0x21, 0xf9, 4, 0]);
            bytes.extend_from_slice(&delay.to_le_bytes());
            bytes.extend_from_slice(&[0, 0]);
            // A descriptor with a two-entry local colour table, then one
            // data sub-block and the terminator.
            bytes.extend_from_slice(&[0x2c, 0, 0, 0, 0, 4, 0, 2, 0, 0x80]);
            bytes.extend_from_slice(&[0; 6]);
            bytes.extend_from_slice(&[2, 2, 0x4c, 0x01, 0]);
        }
        bytes.push(0x3b);
        bytes
    }

    #[test]
    fn a_gif_is_counted_timed_and_looped_from_its_blocks() {
        let held = scan_animation(SourceFormat::Gif, &gif_with(Some(0), &[10, 20, 30])).unwrap();
        assert_eq!(
            held,
            ContainerAnimation {
                frames: 3,
                width: 4,
                height: 2,
                duration_ms: 600,
                loop_count: Some(0),
            }
        );
        // The looping field counts repeats after the first play.
        let held = scan_animation(SourceFormat::Gif, &gif_with(Some(2), &[10, 10])).unwrap();
        assert_eq!(held.loop_count, Some(3));
        // No looping extension: one play.
        let held = scan_animation(SourceFormat::Gif, &gif_with(None, &[10])).unwrap();
        assert_eq!((held.frames, held.loop_count), (1, Some(1)));
        // A file that stops early answers with the frames it held.
        let mut truncated = gif_with(Some(0), &[10, 10, 10]);
        truncated.truncate(truncated.len() - 8);
        assert_eq!(
            scan_animation(SourceFormat::Gif, &truncated)
                .unwrap()
                .frames,
            2
        );
        assert!(scan_animation(SourceFormat::Gif, b"GIF89a").is_none());
        assert!(scan_animation(SourceFormat::Gif, b"not a gif at all").is_none());
    }

    /// A RIFF chunk: id, little-endian size, payload, pad byte.
    fn riff_chunk(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut chunk = id.to_vec();
        chunk.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        chunk.extend_from_slice(payload);
        if payload.len() % 2 == 1 {
            chunk.push(0);
        }
        chunk
    }

    fn webp_of(chunks: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = chunks.concat();
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&((body.len() + 4) as u32).to_le_bytes());
        bytes.extend_from_slice(b"WEBP");
        bytes.extend(body);
        bytes
    }

    fn anmf(duration_ms: u32) -> Vec<u8> {
        let mut payload = vec![0; 12];
        payload.extend_from_slice(&duration_ms.to_le_bytes()[..3]);
        payload.push(0);
        riff_chunk(b"ANMF", &payload)
    }

    #[test]
    fn a_webp_is_counted_timed_and_looped_from_its_chunks() {
        // A 640x480 canvas: each side is stored minus one, in 24 bits.
        let vp8x = riff_chunk(b"VP8X", &[0x02, 0, 0, 0, 0x7f, 0x02, 0, 0xdf, 0x01, 0]);
        let anim = riff_chunk(b"ANIM", &[0, 0, 0, 0, 5, 0]);
        let held = scan_animation(
            SourceFormat::Webp,
            &webp_of(&[vp8x, anim, anmf(40), anmf(60), anmf(100)]),
        )
        .unwrap();
        assert_eq!(
            held,
            ContainerAnimation {
                frames: 3,
                width: 640,
                height: 480,
                duration_ms: 200,
                loop_count: Some(5),
            }
        );
        let still = scan_animation(
            SourceFormat::Webp,
            &webp_of(&[riff_chunk(b"VP8L", &[0; 5])]),
        )
        .unwrap();
        assert_eq!(still.frames, 1);
        assert!(scan_animation(SourceFormat::Webp, &webp_of(&[])).is_none());
    }

    /// A PNG chunk: big-endian length, type, payload and a CRC nobody checks.
    fn png_chunk(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut chunk = (payload.len() as u32).to_be_bytes().to_vec();
        chunk.extend_from_slice(kind);
        chunk.extend_from_slice(payload);
        chunk.extend_from_slice(&[0; 4]);
        chunk
    }

    fn fctl(numerator: u16, denominator: u16) -> Vec<u8> {
        let mut payload = vec![0; 20];
        payload.extend_from_slice(&numerator.to_be_bytes());
        payload.extend_from_slice(&denominator.to_be_bytes());
        payload.extend_from_slice(&[0, 0]);
        png_chunk(b"fcTL", &payload)
    }

    #[test]
    fn an_apng_is_counted_timed_and_looped_from_its_chunks() {
        let mut ihdr = 32_u32.to_be_bytes().to_vec();
        ihdr.extend_from_slice(&16_u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        let mut actl = 2_u32.to_be_bytes().to_vec();
        actl.extend_from_slice(&4_u32.to_be_bytes());
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        for chunk in [
            png_chunk(b"IHDR", &ihdr),
            png_chunk(b"acTL", &actl),
            // A zero denominator means hundredths.
            fctl(25, 0),
            fctl(1, 4),
            png_chunk(b"IEND", &[]),
        ] {
            bytes.extend(chunk);
        }
        assert_eq!(
            scan_animation(SourceFormat::Png, &bytes).unwrap(),
            ContainerAnimation {
                frames: 2,
                width: 32,
                height: 16,
                duration_ms: 500,
                loop_count: Some(4),
            }
        );

        // Without an animation header it is one still picture, whatever else
        // it carries.
        let mut still = b"\x89PNG\r\n\x1a\n".to_vec();
        still.extend(png_chunk(b"IHDR", &ihdr));
        still.extend(fctl(10, 100));
        still.extend(fctl(10, 100));
        let held = scan_animation(SourceFormat::Png, &still).unwrap();
        assert_eq!(
            (held.frames, held.duration_ms, held.loop_count),
            (1, 0, None)
        );
    }

    /// An ISOBMFF box: big-endian size, type, body.
    fn iso_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut bytes = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(kind);
        bytes.extend_from_slice(body);
        bytes
    }

    #[test]
    fn an_avif_sequence_is_counted_and_timed_from_its_picture_track() {
        let mut tkhd = vec![0; 76];
        tkhd.extend_from_slice(&(320_u32 << 16).to_be_bytes());
        tkhd.extend_from_slice(&(240_u32 << 16).to_be_bytes());
        let mut mdhd = vec![0; 12];
        mdhd.extend_from_slice(&1000_u32.to_be_bytes());
        mdhd.extend_from_slice(&[0; 8]);
        let mut hdlr = vec![0; 8];
        hdlr.extend_from_slice(b"pict");
        hdlr.extend_from_slice(&[0; 12]);
        let mut stts = vec![0, 0, 0, 0];
        stts.extend_from_slice(&2_u32.to_be_bytes());
        for (count, delta) in [(2_u32, 100_u32), (1, 250)] {
            stts.extend_from_slice(&count.to_be_bytes());
            stts.extend_from_slice(&delta.to_be_bytes());
        }
        let mut stsz = vec![0; 8];
        stsz.extend_from_slice(&3_u32.to_be_bytes());
        let stbl = iso_box(
            b"stbl",
            &[iso_box(b"stts", &stts), iso_box(b"stsz", &stsz)].concat(),
        );
        let minf = iso_box(b"minf", &stbl);
        let mdia = iso_box(
            b"mdia",
            &[iso_box(b"mdhd", &mdhd), iso_box(b"hdlr", &hdlr), minf].concat(),
        );
        let trak = iso_box(b"trak", &[iso_box(b"tkhd", &tkhd), mdia].concat());
        let mut bytes = iso_box(b"ftyp", b"avis\0\0\0\0avismif1");
        bytes.extend(iso_box(b"moov", &trak));

        assert_eq!(
            scan_animation(SourceFormat::Avif, &bytes).unwrap(),
            ContainerAnimation {
                frames: 3,
                width: 320,
                height: 240,
                duration_ms: 450,
                loop_count: None,
            }
        );
        let still = iso_box(b"ftyp", b"avif\0\0\0\0avifmif1");
        assert_eq!(
            scan_animation(SourceFormat::Avif, &still).unwrap().frames,
            1
        );
    }

    /// An `ANMF` chunk placed at `(x, y)` with the given size, holding a
    /// `VP8L` bitstream header that codes `coded`.
    fn anmf_at(x: u32, y: u32, size: (u32, u32), coded: (u32, u32)) -> Vec<u8> {
        let mut payload = Vec::new();
        for field in [x / 2, y / 2, size.0 - 1, size.1 - 1, 100] {
            payload.extend_from_slice(&field.to_le_bytes()[..3]);
        }
        payload.push(0);
        let bits = (coded.0 - 1) | ((coded.1 - 1) << 14);
        let mut vp8l = vec![0x2f];
        vp8l.extend_from_slice(&bits.to_le_bytes());
        payload.extend(riff_chunk(b"VP8L", &vp8l));
        riff_chunk(b"ANMF", &payload)
    }

    #[test]
    fn a_webp_canvas_covers_every_frame_and_its_bitstream() {
        // A 1x1 canvas.
        let vp8x = riff_chunk(b"VP8X", &[0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        // A frame placed past the canvas grows it by its offset and size.
        let held = scan_animation(
            SourceFormat::Webp,
            &webp_of(&[
                vp8x.clone(),
                anmf_at(0, 0, (1, 1), (1, 1)),
                anmf_at(100, 50, (4000, 3000), (4000, 3000)),
            ]),
        )
        .unwrap();
        assert_eq!((held.frames, held.width, held.height), (2, 4100, 3050));
        // A bitstream that codes more than its frame states is measured as
        // the bitstream.
        let held = scan_animation(
            SourceFormat::Webp,
            &webp_of(&[
                vp8x,
                anmf_at(0, 0, (1, 1), (1, 1)),
                anmf_at(2, 0, (1, 1), (4000, 4000)),
            ]),
        )
        .unwrap();
        assert_eq!((held.width, held.height), (4002, 4000));
        // A lossy key frame states its sides after the start code.
        let mut vp8 = vec![0, 0, 0, 0x9d, 0x01, 0x2a];
        vp8.extend_from_slice(&3000_u16.to_le_bytes());
        vp8.extend_from_slice(&2000_u16.to_le_bytes());
        let still =
            scan_animation(SourceFormat::Webp, &webp_of(&[riff_chunk(b"VP8 ", &vp8)])).unwrap();
        assert_eq!((still.frames, still.width, still.height), (1, 3000, 2000));
    }

    fn fctl_at(x: u32, y: u32, width: u32, height: u32) -> Vec<u8> {
        let mut payload = 0_u32.to_be_bytes().to_vec();
        for field in [width, height, x, y] {
            payload.extend_from_slice(&field.to_be_bytes());
        }
        payload.extend_from_slice(&[0, 10, 0, 100, 0, 0]);
        png_chunk(b"fcTL", &payload)
    }

    #[test]
    fn an_apng_canvas_covers_every_frame() {
        let mut ihdr = 1_u32.to_be_bytes().to_vec();
        ihdr.extend_from_slice(&1_u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        let mut actl = 2_u32.to_be_bytes().to_vec();
        actl.extend_from_slice(&0_u32.to_be_bytes());
        let png = |chunks: &[Vec<u8>]| {
            let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
            bytes.extend(png_chunk(b"IHDR", &ihdr));
            bytes.extend(chunks.concat());
            bytes.extend(png_chunk(b"IEND", &[]));
            bytes
        };
        let held = scan_animation(
            SourceFormat::Png,
            &png(&[
                png_chunk(b"acTL", &actl),
                fctl_at(0, 0, 1, 1),
                fctl_at(10, 20, 4000, 3000),
            ]),
        )
        .unwrap();
        assert_eq!((held.frames, held.width, held.height), (2, 4010, 3020));
        // A side that does not fit 32 bits is measured as the largest that
        // does, which no cap admits.
        let held = scan_animation(
            SourceFormat::Png,
            &png(&[png_chunk(b"acTL", &actl), fctl_at(u32::MAX, 0, 2, 1)]),
        )
        .unwrap();
        assert_eq!(held.width, u32::MAX);
        // A still's frame controls are not read, so they do not grow it.
        let held = scan_animation(SourceFormat::Png, &png(&[fctl_at(0, 0, 4000, 4000)])).unwrap();
        assert_eq!((held.frames, held.width, held.height), (1, 1, 1));
    }

    /// One track of [`avif_sequence`]: handler, declared sides, coded sides
    /// and sample count.
    type AvifTrack<'a> = (&'a [u8; 4], (u32, u32), (u16, u16), u32);

    /// An AVIF sequence with one track per handler, each declaring `tkhd`
    /// sides and holding one `av01` sample entry that codes `coded`, and
    /// `samples` samples timed by `stts`.
    fn avif_sequence(tracks: &[AvifTrack], stts: &[(u32, u32)]) -> Vec<u8> {
        let traks: Vec<u8> = tracks
            .iter()
            .flat_map(|(handler, declared, coded, samples)| {
                let mut tkhd = vec![0; 76];
                tkhd.extend_from_slice(&(declared.0 << 16).to_be_bytes());
                tkhd.extend_from_slice(&(declared.1 << 16).to_be_bytes());
                let mut mdhd = vec![0; 12];
                mdhd.extend_from_slice(&1000_u32.to_be_bytes());
                mdhd.extend_from_slice(&[0; 8]);
                let mut hdlr = vec![0; 8];
                hdlr.extend_from_slice(*handler);
                hdlr.extend_from_slice(&[0; 12]);
                let mut entry = vec![0; 24];
                entry.extend_from_slice(&coded.0.to_be_bytes());
                entry.extend_from_slice(&coded.1.to_be_bytes());
                entry.extend_from_slice(&[0; 50]);
                let mut stsd = vec![0, 0, 0, 0, 0, 0, 0, 1];
                stsd.extend(iso_box(b"av01", &entry));
                let mut table = vec![0, 0, 0, 0];
                table.extend_from_slice(&(stts.len() as u32).to_be_bytes());
                for (count, delta) in stts {
                    table.extend_from_slice(&count.to_be_bytes());
                    table.extend_from_slice(&delta.to_be_bytes());
                }
                let mut stsz = vec![0; 8];
                stsz.extend_from_slice(&samples.to_be_bytes());
                let stbl = iso_box(
                    b"stbl",
                    &[
                        iso_box(b"stsd", &stsd),
                        iso_box(b"stts", &table),
                        iso_box(b"stsz", &stsz),
                    ]
                    .concat(),
                );
                let mdia = iso_box(
                    b"mdia",
                    &[
                        iso_box(b"mdhd", &mdhd),
                        iso_box(b"hdlr", &hdlr),
                        iso_box(b"minf", &stbl),
                    ]
                    .concat(),
                );
                iso_box(b"trak", &[iso_box(b"tkhd", &tkhd), mdia].concat())
            })
            .collect();
        let mut bytes = iso_box(b"ftyp", b"avis\0\0\0\0avismif1");
        bytes.extend(iso_box(b"moov", &traks));
        bytes
    }

    #[test]
    fn an_avif_canvas_covers_every_sample_entry_and_visual_track() {
        // A sample entry that codes more than its track header states is
        // measured as the sample entry.
        let held = scan_animation(
            SourceFormat::Avif,
            &avif_sequence(&[(b"pict", (1, 1), (4000, 3000), 2)], &[(2, 100)]),
        )
        .unwrap();
        assert_eq!(
            held,
            ContainerAnimation {
                frames: 2,
                width: 4000,
                height: 3000,
                duration_ms: 200,
                loop_count: None,
            }
        );
        // An alpha track is decoded too, so its size and samples count.
        let held = scan_animation(
            SourceFormat::Avif,
            &avif_sequence(
                &[
                    (b"pict", (8, 8), (8, 8), 2),
                    (b"auxv", (5000, 10), (10, 5000), 400),
                ],
                &[(2, 100)],
            ),
        )
        .unwrap();
        assert_eq!((held.frames, held.width, held.height), (400, 5000, 5000));
        assert_eq!(held.duration_ms, 200);
        // Timing large enough to overflow is held at the largest duration.
        let held = scan_animation(
            SourceFormat::Avif,
            &avif_sequence(
                &[(b"pict", (8, 8), (8, 8), 2)],
                &[(u32::MAX, u32::MAX), (u32::MAX, u32::MAX)],
            ),
        )
        .unwrap();
        assert_eq!(held.duration_ms, u64::MAX / 1000);
    }

    /// The container scans read untrusted bytes, so each is run over every
    /// truncation of a well-formed file and over seeded random corruptions
    /// of it: none may panic, and whatever it answers holds a frame.
    #[test]
    fn container_scans_survive_truncated_and_corrupted_files() {
        let vp8x = riff_chunk(b"VP8X", &[0x02, 0, 0, 0, 0x7f, 0x02, 0, 0xdf, 0x01, 0]);
        let anim = riff_chunk(b"ANIM", &[0, 0, 0, 0, 5, 0]);
        let mut actl = 2_u32.to_be_bytes().to_vec();
        actl.extend_from_slice(&0_u32.to_be_bytes());
        let mut ihdr = 32_u32.to_be_bytes().to_vec();
        ihdr.extend_from_slice(&16_u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        let mut apng = b"\x89PNG\r\n\x1a\n".to_vec();
        for chunk in [
            png_chunk(b"IHDR", &ihdr),
            png_chunk(b"acTL", &actl),
            fctl_at(0, 0, 32, 16),
            fctl_at(4, 4, 8, 8),
            png_chunk(b"IEND", &[]),
        ] {
            apng.extend(chunk);
        }
        let samples = [
            (SourceFormat::Gif, gif_with(Some(0), &[10, 20, 30])),
            (
                SourceFormat::Webp,
                webp_of(&[
                    vp8x,
                    anim,
                    anmf_at(0, 0, (640, 480), (640, 480)),
                    anmf_at(2, 2, (8, 8), (8, 8)),
                ]),
            ),
            (SourceFormat::Png, apng),
            (
                SourceFormat::Avif,
                avif_sequence(
                    &[(b"pict", (8, 8), (8, 8), 2), (b"auxv", (8, 8), (8, 8), 2)],
                    &[(2, 100)],
                ),
            ),
        ];
        // xorshift64: a fixed seed keeps a failure reproducible.
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let check = |format: SourceFormat, bytes: &[u8]| {
            if let Some(held) = scan_animation(format, bytes) {
                assert!(held.frames >= 1, "{format:?} answered no frames");
            }
        };
        for (format, bytes) in samples {
            for length in 0..=bytes.len() {
                check(format, &bytes[..length]);
            }
            for _ in 0..20_000 {
                let mut corrupted = bytes.clone();
                for _ in 0..=next() % 8 {
                    let at = (next() as usize) % corrupted.len();
                    corrupted[at] = match next() % 3 {
                        0 => 0,
                        1 => 0xff,
                        _ => next() as u8,
                    };
                }
                check(format, &corrupted);
            }
        }
    }

    /// Every cap is checked from the container, before a pixel is decoded,
    /// and a still is refused the same way.
    #[test]
    fn declared_animations_are_held_to_their_caps() {
        let processor = ImageProcessor::new(
            "magick".to_owned(),
            std::path::PathBuf::from("/tmp/sRGB.icc"),
            40_000_000,
            12_000,
            Duration::from_secs(45),
        )
        .with_animation_limits(AnimationLimits {
            max_frames: 3,
            max_pixels: 4 * 2 * 3,
            timeout: Duration::from_secs(45),
        });
        assert!(
            processor
                .declared_animation(SourceFormat::Gif, &gif_with(Some(0), &[10, 10, 10]))
                .is_ok()
        );
        assert!(matches!(
            processor.declared_animation(SourceFormat::Gif, &gif_with(Some(0), &[10])),
            Err(MediaError::NotAnimated(_))
        ));
        match processor.declared_animation(SourceFormat::Gif, &gif_with(Some(0), &[10; 4])) {
            Err(MediaError::AnimationLimit(message)) => {
                assert!(message.contains("4 frames"), "{message}")
            }
            other => panic!("expected a frame cap refusal, got {other:?}"),
        }
        let tight = processor.clone().with_animation_limits(AnimationLimits {
            max_frames: 300,
            max_pixels: 4 * 2 * 2,
            timeout: Duration::from_secs(45),
        });
        match tight.declared_animation(SourceFormat::Gif, &gif_with(Some(0), &[10, 10, 10])) {
            Err(MediaError::AnimationLimit(message)) => {
                assert!(message.contains("24 pixels"), "{message}")
            }
            other => panic!("expected a pixel budget refusal, got {other:?}"),
        }
        // A frame larger than the screen the header claims is measured as
        // the frame: a 1x1 screen does not shrink the budget.
        let mut shrunk = gif_with(Some(0), &[10, 10, 10]);
        shrunk[6..10].copy_from_slice(&[1, 0, 1, 0]);
        let held = scan_animation(SourceFormat::Gif, &shrunk).unwrap();
        assert_eq!((held.width, held.height), (4, 2));
        match tight.declared_animation(SourceFormat::Gif, &shrunk) {
            Err(MediaError::AnimationLimit(message)) => {
                assert!(message.contains("24 pixels"), "{message}")
            }
            other => panic!("expected a pixel budget refusal, got {other:?}"),
        }
        // A frame placed past the screen's edge grows the canvas too.
        let mut offset = gif_with(Some(0), &[10]);
        let descriptor = offset.iter().position(|byte| *byte == 0x2c).unwrap();
        offset[descriptor + 1..descriptor + 5].copy_from_slice(&[6, 0, 3, 0]);
        let held = scan_animation(SourceFormat::Gif, &offset).unwrap();
        assert_eq!((held.width, held.height), (10, 5));
    }

    /// An animation with a fixed play count is written only in formats that
    /// keep it, and refused when none can; the poster follows the first
    /// frame's opacity, whatever the configuration lists.
    #[test]
    fn animated_output_formats_follow_support_play_count_and_opacity() {
        let processor = ImageProcessor::new(
            "magick".to_owned(),
            std::path::PathBuf::from("/tmp/sRGB.icc"),
            40_000_000,
            12_000,
            Duration::from_secs(45),
        )
        .with_animation_support(AnimationSupport {
            sources: vec![SourceFormat::Gif, SourceFormat::Webp, SourceFormat::Avif],
            renditions: vec![RenditionFormat::Webp, RenditionFormat::Avif],
            keeps_loop_count: vec![RenditionFormat::Webp],
        });
        let dimensions = |opaque, loop_count| ImageDimensions {
            width: 64,
            height: 48,
            opaque,
            animation: Some(SourceAnimation {
                frames: 3,
                loop_count,
            }),
        };
        let all = RenditionFormat::ALL;
        assert_eq!(
            processor
                .output_formats(&all, &dimensions(true, Some(0)))
                .unwrap(),
            [
                RenditionFormat::Webp,
                RenditionFormat::Avif,
                RenditionFormat::Jpeg
            ]
        );
        assert_eq!(
            processor
                .output_formats(&all, &dimensions(false, None))
                .unwrap(),
            [
                RenditionFormat::Webp,
                RenditionFormat::Avif,
                RenditionFormat::Png
            ]
        );
        assert_eq!(
            processor
                .output_formats(&all, &dimensions(true, Some(3)))
                .unwrap(),
            [RenditionFormat::Webp, RenditionFormat::Jpeg]
        );
        assert!(matches!(
            processor.output_formats(&[RenditionFormat::Avif], &dimensions(true, Some(3))),
            Err(MediaError::Invalid(_))
        ));
        // A poster does not need JPEG configured.
        assert_eq!(
            processor
                .output_formats(&[RenditionFormat::Webp], &dimensions(true, Some(0)))
                .unwrap(),
            [RenditionFormat::Webp, RenditionFormat::Jpeg]
        );
        assert!(matches!(
            processor.output_formats(&[RenditionFormat::Jpeg], &dimensions(true, Some(0))),
            Err(MediaError::Invalid(_))
        ));
    }

    #[test]
    fn an_animation_report_reads_frames_canvas_and_first_opacity() {
        assert_eq!(
            parse_animation_report(b"64 48 False 10\n64 48 True 10\n64 48 True 20\n").unwrap(),
            AnimationReport {
                frames: 3,
                width: 64,
                height: 48,
                first_opaque: false,
            }
        );
        // Coalesced frames share the canvas; one that does not is refused.
        assert!(parse_animation_report(b"64 48 True 10\n32 48 True 10\n").is_err());
        assert!(parse_animation_report(b"").is_err());
    }

    /// A run that wrote numbered files instead of its target, or left the
    /// target missing, fails, and the strays go.
    #[tokio::test]
    async fn numbered_strays_and_missing_targets_fail_a_run() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("w64.png");
        let outputs = vec![(RenditionFormat::Png, target.clone(), "w64.png".to_owned())];

        std::fs::write(directory.path().join("w64-0.png"), b"frame").unwrap();
        std::fs::write(directory.path().join("w64-1.png"), b"frame").unwrap();
        assert!(matches!(
            ensure_exact_outputs(directory.path(), 64, &outputs).await,
            Err(MediaError::ProcessFailed)
        ));
        assert!(!directory.path().join("w64-0.png").exists());

        std::fs::write(&target, b"poster").unwrap();
        ensure_exact_outputs(directory.path(), 64, &outputs)
            .await
            .unwrap();
        // A generation's name is not a numbered stray.
        std::fs::write(directory.path().join("w64-g2.png"), b"older").unwrap();
        ensure_exact_outputs(directory.path(), 64, &outputs)
            .await
            .unwrap();
    }

    /// Generating a transparent animation writes exactly the rendition and
    /// poster paths at each width — a PNG poster from a multi-frame source
    /// included — and not one file more.
    #[tokio::test]
    async fn an_animation_writes_its_exact_paths_and_nothing_else() {
        require_image_magick();
        let directory = tempfile::tempdir().unwrap();
        let staging = directory.path().join("staging");
        std::fs::create_dir(&staging).unwrap();
        let processor = real_processor(directory.path());
        let support = processor.probe_animation(directory.path()).await;
        let processor = processor.with_animation_support(support.clone());
        let source = directory.path().join("source.gif");
        let generated = std::process::Command::new("magick")
            .args([
                "-size", "80x60", "-delay", "10", "xc:none", "xc:blue", "xc:red",
            ])
            .arg(format!("GIF:{}", source.display()))
            .output()
            .unwrap();
        assert!(generated.status.success());

        let dimensions = processor
            .inspect_animation(&source, SourceFormat::Gif, &staging)
            .await
            .unwrap();
        assert_eq!((dimensions.width, dimensions.height), (80, 60));
        assert!(!dimensions.opaque, "the first frame is transparent");
        assert_eq!(dimensions.animation.unwrap().frames, 3);
        let records = processor
            .generate(
                &source,
                SourceFormat::Gif,
                dimensions,
                &[40, 640],
                &RenditionFormat::ALL,
                &staging,
            )
            .await
            .unwrap();

        let mut expected: Vec<String> = Vec::new();
        for width in [40, 80] {
            for format in &support.renditions {
                expected.push(format!("w{width}.{}", format.extension()));
            }
            expected.push(format!("w{width}.png"));
        }
        expected.sort_unstable();
        let mut written: Vec<String> = std::fs::read_dir(&staging)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        written.sort_unstable();
        assert_eq!(written, expected);
        for record in &records {
            match record.format {
                RenditionFormat::Png => assert_eq!(record.frames, None),
                _ => assert_eq!(record.frames.map(|frames| frames.count), Some(3)),
            }
        }
    }

    /// The probe's verdict on each candidate is what a round trip through
    /// the same build says, frame count and delays included — not what the
    /// mode letter in `magick -list format` claims.
    #[tokio::test]
    async fn the_probe_admits_what_round_trips_and_nothing_else() {
        require_image_magick();
        let directory = tempfile::tempdir().unwrap();
        let support = real_processor(directory.path())
            .probe_animation(directory.path())
            .await;
        for (format, coder) in [
            (SourceFormat::Gif, "GIF"),
            (SourceFormat::Webp, "WEBP"),
            (SourceFormat::Avif, "AVIF"),
            (SourceFormat::Png, "APNG"),
        ] {
            let path = directory
                .path()
                .join(format!("truth.{}", format.extension()));
            let wrote = std::process::Command::new("magick")
                .args(["-size", "4x4", "-delay", "10", "xc:red", "xc:blue"])
                .arg(format!("{coder}:{}", path.display()))
                .output()
                .is_ok_and(|output| output.status.success())
                && path.exists();
            let delays = wrote
                .then(|| {
                    std::process::Command::new("magick")
                        .arg(format!("{coder}:{}", path.display()))
                        .args(["-format", "%T\n", "info:"])
                        .output()
                        .ok()
                })
                .flatten()
                .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
                .unwrap_or_default();
            let delays: Vec<&str> = delays.lines().collect();
            let round_trips = delays.len() == 2
                && delays
                    .iter()
                    .all(|delay| delay.parse::<u64>().is_ok_and(|delay| delay > 0));
            assert_eq!(
                support.sources.contains(&format),
                round_trips,
                "{coder}: the probe and a round trip disagree ({delays:?})"
            );
        }
        assert!(
            !support.sources.contains(&SourceFormat::Jxl)
                && !support.sources.contains(&SourceFormat::Heic),
            "JPEG XL and HEIC are never animation candidates, whatever they round-trip"
        );
    }

    /// A build whose listing promises every format but cannot write one of
    /// them is offered nothing: the listing is never asked.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_build_that_cannot_write_sequences_is_offered_no_animations() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("magick");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             case \"$*\" in\n\
             *'-list format'*) printf '  GIF* rw+  GIF\\n WEBP* rw+  WebP\\n AVIF* rw+  AVIF\\n';;\n\
             *) exit 1;;\n\
             esac\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let processor = ImageProcessor::new(
            script.display().to_string(),
            std::path::PathBuf::from("/tmp/sRGB.icc"),
            40_000_000,
            12_000,
            Duration::from_secs(45),
        );
        assert_eq!(
            processor.probe_animation(directory.path()).await,
            AnimationSupport::default()
        );
        assert!(
            !directory.path().join("animation-probe").exists(),
            "the probe cleans up after itself"
        );
    }

    /// A probe whose runs failed is not remembered: the same executable is
    /// probed again, and offers what the build round-trips once its runs
    /// succeed.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_probe_run_is_probed_again() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let failing = directory.path().join("failing");
        std::fs::write(&failing, "").unwrap();
        let script = directory.path().join("magick");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n[ -e '{}' ] && exit 1\nexec magick \"$@\"\n",
                failing.display()
            ),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let processor = ImageProcessor::new(
            script.display().to_string(),
            std::path::PathBuf::from("/tmp/sRGB.icc"),
            40_000_000,
            12_000,
            Duration::from_secs(45),
        );
        assert_eq!(
            processor.probe_animation(directory.path()).await,
            AnimationSupport::default()
        );
        std::fs::remove_file(&failing).unwrap();
        let support = processor.probe_animation(directory.path()).await;
        assert!(support.sources.contains(&SourceFormat::Gif), "{support:?}");
    }
}
