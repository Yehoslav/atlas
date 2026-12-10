use serde::Serialize;

use crate::ident::AssetId;

/// Which collection an asset belongs to: the caller's choice, recorded.
///
/// Not the same thing as the stored format. A PNG can be an `image` (inspected,
/// converted into renditions, served inline) or a `document` (stored untouched,
/// served as an attachment), and both take the identical path through storage,
/// hashing and delivery. Format decides what the bytes may be *done to*; kind
/// decides which operations exist at all.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Image,
    Document,
    /// Timed sequences of frames: GIF, animated WebP and animated AVIF, as
    /// far as this ImageMagick build can prove it reads and writes them.
    Animation,
}

impl Kind {
    /// The URL segment for this collection.
    pub fn slug(self) -> &'static str {
        match self {
            Self::Image => "images",
            Self::Document => "documents",
            Self::Animation => "animations",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Document => "document",
            Self::Animation => "animation",
        }
    }

    pub fn from_key(value: &str) -> Option<Self> {
        match value {
            "image" => Some(Self::Image),
            "document" => Some(Self::Document),
            "animation" => Some(Self::Animation),
            _ => None,
        }
    }

    /// Parse a URL segment. Anything else is not a collection.
    ///
    /// The stored key is accepted as well as the slug. A caller that read
    /// `kind` out of a response and put it straight into a route gets the
    /// collection it meant instead of a 404 that reads like a missing asset,
    /// which is the confusing way to be wrong.
    pub fn from_slug(value: &str) -> Option<Self> {
        match value {
            "images" | "image" => Some(Self::Image),
            "documents" | "document" => Some(Self::Document),
            "animations" | "animation" => Some(Self::Animation),
            _ => None,
        }
    }

    /// What this collection may hold.
    ///
    /// Images are the convertible formats, so they are the ones that can have
    /// renditions. Documents accept the document formats and, deliberately,
    /// images too: storing a picture without converting it is the reason the
    /// collection exists.
    ///
    /// GIF belongs to animations alone. It is an animation format, and
    /// neither of the other collections took it before animations existed.
    /// Animations take the formats that carry a timed sequence; which of
    /// them an instance accepts *now* is narrower still, because the startup
    /// probe decides what its ImageMagick build can round-trip. This is the
    /// static half: what an animation could ever be stored as.
    pub fn accepts(self, format: SourceFormat) -> bool {
        match self {
            Self::Image => format.is_image() && format != SourceFormat::Gif,
            Self::Document => format != SourceFormat::Gif,
            Self::Animation => format.animation_magick_name().is_some(),
        }
    }

    /// Whether uploads into this collection are inspected and converted.
    pub fn generates_renditions(self) -> bool {
        matches!(self, Self::Image | Self::Animation)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceFormat {
    Jpeg,
    Png,
    Webp,
    Avif,
    Jxl,
    Heic,
    Gif,
    Pdf,
    Doc,
    Docx,
    Mp4,
    Webm,
}

impl SourceFormat {
    /// The format a media type names, if Atlas accepts that media type.
    pub fn parse_content_type(content_type: &str) -> Option<Self> {
        let wanted = content_type.split(';').next()?.trim().to_ascii_lowercase();
        SourceFormat::ALL.into_iter().find(|format| {
            format
                .accepted_content_types()
                .iter()
                .any(|accepted| *accepted == wanted)
        })
    }

    /// Every media type this format may be declared as.
    ///
    /// Most formats have exactly one spelling, but HEIF has two and the
    /// desktop decides which one a browser sends: freedesktop.org makes
    /// `image/heif` the canonical type for a `.heic` file and keeps
    /// `image/heic` as an alias of it, so a browser, a file manager and a
    /// command line all disagree about the string to put on the wire.
    ///
    /// Declaring either is the same request. The bytes still decide what the
    /// file is — `crate::media::validate_signature` requires an HEVC brand —
    /// so this widens what may be *declared*, never what may be *decoded*: an
    /// AV1-in-HEIF file is refused whatever it calls itself.
    pub fn accepted_content_types(self) -> &'static [&'static str] {
        match self {
            Self::Jpeg => &["image/jpeg"],
            Self::Png => &["image/png"],
            Self::Webp => &["image/webp"],
            Self::Avif => &["image/avif"],
            Self::Jxl => &["image/jxl"],
            Self::Heic => &["image/heic", "image/heif"],
            Self::Gif => &["image/gif"],
            Self::Pdf => &["application/pdf"],
            Self::Doc => &["application/msword"],
            Self::Docx => {
                &["application/vnd.openxmlformats-officedocument.wordprocessingml.document"]
            }
            Self::Mp4 => &["video/mp4"],
            Self::Webm => &["video/webm"],
        }
    }

    pub fn from_database(value: &str) -> Option<Self> {
        match value {
            "jpeg" => Some(Self::Jpeg),
            "png" => Some(Self::Png),
            "webp" => Some(Self::Webp),
            "avif" => Some(Self::Avif),
            "jxl" => Some(Self::Jxl),
            "heic" => Some(Self::Heic),
            "gif" => Some(Self::Gif),
            "pdf" => Some(Self::Pdf),
            "doc" => Some(Self::Doc),
            "docx" => Some(Self::Docx),
            "mp4" => Some(Self::Mp4),
            "webm" => Some(Self::Webm),
            _ => None,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Jpeg => "jpeg",
            Self::Png => "png",
            Self::Webp => "webp",
            Self::Avif => "avif",
            Self::Jxl => "jxl",
            Self::Heic => "heic",
            Self::Gif => "gif",
            Self::Pdf => "pdf",
            Self::Doc => "doc",
            Self::Docx => "docx",
            Self::Mp4 => "mp4",
            Self::Webm => "webm",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Png => "png",
            Self::Webp => "webp",
            Self::Avif => "avif",
            Self::Jxl => "jxl",
            Self::Heic => "heic",
            Self::Gif => "gif",
            Self::Pdf => "pdf",
            Self::Doc => "doc",
            Self::Docx => "docx",
            Self::Mp4 => "mp4",
            Self::Webm => "webm",
        }
    }

    /// The media type this format is stored and served as.
    ///
    /// The first accepted spelling is the canonical one, so a file uploaded
    /// as `image/heif` is stored as `image/heic`: the media type a caller
    /// reads back does not depend on which spelling it happened to send.
    pub fn mime_type(self) -> &'static str {
        self.accepted_content_types()[0]
    }

    pub fn magick_name(self) -> Option<&'static str> {
        match self {
            Self::Jpeg => Some("JPEG"),
            Self::Png => Some("PNG"),
            Self::Webp => Some("WEBP"),
            Self::Avif => Some("AVIF"),
            Self::Jxl => Some("JXL"),
            Self::Heic => Some("HEIC"),
            Self::Gif => Some("GIF"),
            Self::Pdf | Self::Doc | Self::Docx | Self::Mp4 | Self::Webm => None,
        }
    }

    /// The ImageMagick coder that reads this format as a timed sequence, for
    /// the formats an animation may be stored as.
    ///
    /// Not always the still coder: ImageMagick's `PNG` reader stops after the
    /// first frame of an APNG, so an animated PNG is read through `APNG` or
    /// not at all. Whether a coder really keeps the frames and their timing
    /// on a given build is for the startup probe to prove; this only names
    /// the coder it asks.
    pub fn animation_magick_name(self) -> Option<&'static str> {
        match self {
            Self::Gif => Some("GIF"),
            Self::Webp => Some("WEBP"),
            Self::Avif => Some("AVIF"),
            Self::Png => Some("APNG"),
            Self::Jpeg
            | Self::Jxl
            | Self::Heic
            | Self::Pdf
            | Self::Doc
            | Self::Docx
            | Self::Mp4
            | Self::Webm => None,
        }
    }

    /// Every format Atlas accepts, in one place.
    ///
    /// Queries about what an upload *could* be — "which media types may this
    /// collection contain" — are answered from this list rather than a second
    /// one written beside it, which is how the two start disagreeing.
    pub const ALL: [SourceFormat; 12] = [
        SourceFormat::Jpeg,
        SourceFormat::Png,
        SourceFormat::Webp,
        SourceFormat::Avif,
        SourceFormat::Jxl,
        SourceFormat::Heic,
        SourceFormat::Gif,
        SourceFormat::Pdf,
        SourceFormat::Doc,
        SourceFormat::Docx,
        SourceFormat::Mp4,
        SourceFormat::Webm,
    ];

    /// The collection a file of this format belongs in by default.
    ///
    /// This is the format's habit, not a rule: the documents collection also
    /// accepts images, because a caller may want a picture stored whole, and
    /// a WebP may be an animation. GIF is only ever an animation.
    pub fn kind(self) -> Kind {
        match self {
            Self::Jpeg | Self::Png | Self::Webp | Self::Avif | Self::Jxl | Self::Heic => {
                Kind::Image
            }
            Self::Gif => Kind::Animation,
            Self::Pdf | Self::Doc | Self::Docx | Self::Mp4 | Self::Webm => Kind::Document,
        }
    }

    pub fn is_image(self) -> bool {
        self.magick_name().is_some()
    }

    /// A container Atlas stores and serves without decoding its contents.
    pub fn is_video(self) -> bool {
        matches!(self, Self::Mp4 | Self::Webm)
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RenditionFormat {
    Jpeg,
    Png,
    Webp,
    Avif,
    Jxl,
}

impl RenditionFormat {
    /// Every rendition format Atlas can write, and the default set an instance
    /// generates.
    ///
    /// A deployment may configure a subset. A transparent source is written
    /// only in the alpha-capable members, so JPEG is absent for that source.
    pub const ALL: [RenditionFormat; 5] =
        [Self::Jpeg, Self::Png, Self::Webp, Self::Avif, Self::Jxl];

    /// Whether the format can store transparency.
    ///
    /// JPEG is the only rendition format that cannot. A transparent source
    /// therefore has to be written in one of the others; generating a JPEG
    /// would silently flatten it onto a colour.
    pub fn supports_alpha(self) -> bool {
        !matches!(self, Self::Jpeg)
    }

    /// The formats an animation's renditions are written in.
    ///
    /// An animation's other rendition rows are its poster, the first frame
    /// as a still, and a poster is only ever JPEG or PNG. The two sets never
    /// meet, which is what lets one table hold both under its
    /// `(asset_id, max_width, format)` key, and what tells a row's role from
    /// its format.
    pub const ANIMATED: [RenditionFormat; 2] = [Self::Webp, Self::Avif];

    /// Whether this format carries an animation's frames, rather than its
    /// poster, when the asset is an animation.
    pub fn is_animated(self) -> bool {
        Self::ANIMATED.contains(&self)
    }

    /// The configured formats in the order their encoders are invoked.
    ///
    /// JPEG XL comes first because ImageMagick's JXL coder must not see a
    /// quality left over from a later write. A transparent source is written
    /// only in the formats that can carry alpha; an empty result means the
    /// configured set cannot represent the source at all.
    pub fn generation_order(configured: &[Self], opaque: bool) -> Vec<Self> {
        [Self::Jxl, Self::Webp, Self::Avif, Self::Jpeg, Self::Png]
            .into_iter()
            .filter(|format| configured.contains(format) && (opaque || format.supports_alpha()))
            .collect()
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Jpeg => "jpeg",
            Self::Png => "png",
            Self::Webp => "webp",
            Self::Avif => "avif",
            Self::Jxl => "jxl",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Png => "png",
            Self::Webp => "webp",
            Self::Avif => "avif",
            Self::Jxl => "jxl",
        }
    }

    /// The ImageMagick coder that writes this format.
    pub fn magick_name(self) -> &'static str {
        match self {
            Self::Jpeg => "JPEG",
            Self::Png => "PNG",
            Self::Webp => "WEBP",
            Self::Avif => "AVIF",
            Self::Jxl => "JXL",
        }
    }

    pub fn mime_type(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Png => "image/png",
            Self::Webp => "image/webp",
            Self::Avif => "image/avif",
            Self::Jxl => "image/jxl",
        }
    }

    /// The format a key names.
    ///
    /// The same key names a format in the database and in a caller's query
    /// string, so one lookup answers both: `webp` is the WebP rendition
    /// wherever it is asked for.
    pub fn from_key(value: &str) -> Option<Self> {
        match value {
            "jpeg" => Some(Self::Jpeg),
            "png" => Some(Self::Png),
            "webp" => Some(Self::Webp),
            "avif" => Some(Self::Avif),
            "jxl" => Some(Self::Jxl),
            _ => None,
        }
    }

    /// Parse a rendition format stored in the database.
    pub fn from_database(value: &str) -> Option<Self> {
        Self::from_key(value)
    }
}

#[derive(Clone, Debug)]
pub struct AssetRecord {
    pub id: AssetId,
    pub source_format: SourceFormat,
    pub bytes: u64,
    pub sha256: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub created_at: i64,
    /// The name the uploader gave the file, if it sent one. Never a path.
    pub original_name: Option<String>,
    /// Which collection this was uploaded into. Absent only for a row written
    /// before the column existed, which is backfilled from the format.
    pub kind: Option<Kind>,
    /// When the asset moved to trash; `None` while it is live.
    pub deleted_at: Option<i64>,
    /// When the trashed bytes were discarded; the row outlives them as a tombstone.
    pub purged_at: Option<i64>,
    /// Set by a consuming application that still uses this asset, so purge skips it.
    pub pinned: bool,
    /// A consumer's own opaque note. Atlas stores it, hands it back untouched
    /// and never looks inside; see the migration for why the column is named
    /// more plainly than the API field.
    pub consumer_data: Option<String>,
    /// Which encoding of the original the renditions are. Starts at 1 and
    /// grows by one with every re-encode; a rendition URL names it, so the
    /// bytes behind a URL that was handed out never change.
    pub generation: u32,
}

impl AssetRecord {
    pub fn state(&self) -> AssetState {
        if self.purged_at.is_some() {
            AssetState::Purged
        } else if self.deleted_at.is_some() {
            AssetState::Deleted
        } else {
            AssetState::Active
        }
    }
}

/// How Atlas should treat an asset: live, in trash, or purged to a tombstone.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum AssetState {
    Active,
    Deleted,
    Purged,
    /// Atlas has no row with this id. Only a state lookup reports this;
    /// `GET /api/v1/assets/{id}` answers `404` instead.
    Missing,
}

impl AssetState {
    /// Anything but a live asset has no bytes to publish, so public delivery
    /// answers with the placeholder instead.
    pub fn is_retired(self) -> bool {
        !matches!(self, Self::Active)
    }
}

#[derive(Clone, Debug)]
pub struct RenditionRecord {
    pub max_width: u32,
    pub width: u32,
    pub height: u32,
    pub format: RenditionFormat,
    pub bytes: u64,
    pub sha256: String,
    /// File name inside the asset directory, relative to it. Named after the
    /// actual output width, which may be smaller than `max_width`.
    pub file_name: String,
    /// What the file holds when it is an animation. `None` for a still,
    /// which is every image rendition and every poster.
    pub frames: Option<Frames>,
}

/// The frames an animated file holds, read from its container.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Frames {
    pub count: u32,
    /// The sum of the frame delays: how long one play of the loop lasts.
    pub duration_ms: u64,
}

#[derive(Clone, Debug)]
pub struct StoredAsset {
    pub asset: AssetRecord,
    pub renditions: Vec<RenditionRecord>,
}

#[cfg(test)]
mod tests {
    use super::SourceFormat;

    /// HEIF has two spellings and the desktop picks which one goes on the
    /// wire: freedesktop.org makes `image/heif` canonical and keeps
    /// `image/heic` as its alias.
    #[test]
    fn both_spellings_of_heif_name_the_same_format() {
        assert_eq!(
            SourceFormat::parse_content_type("image/heic"),
            Some(SourceFormat::Heic)
        );
        assert_eq!(
            SourceFormat::parse_content_type("image/heif"),
            Some(SourceFormat::Heic)
        );
        assert_eq!(
            SourceFormat::parse_content_type("IMAGE/HEIF"),
            Some(SourceFormat::Heic)
        );
    }

    /// The canonical spelling is what gets stored and served, whichever one
    /// the caller happened to send.
    #[test]
    fn the_stored_media_type_is_the_canonical_one() {
        assert_eq!(SourceFormat::Heic.mime_type(), "image/heic");
        assert_eq!(
            SourceFormat::Heic.accepted_content_types(),
            ["image/heic", "image/heif"]
        );
    }

    /// An image sequence is a grid of pictures, not a picture.
    #[test]
    fn an_image_sequence_is_not_accepted() {
        assert_eq!(
            SourceFormat::parse_content_type("image/heic-sequence"),
            None
        );
        assert_eq!(
            SourceFormat::parse_content_type("image/heif-sequence"),
            None
        );
    }

    #[test]
    fn a_content_type_outside_the_allowlist_names_no_format() {
        for content_type in [
            "image/tiff",
            "image/heif-sequence",
            "application/octet-stream",
            "text/plain",
            "",
        ] {
            assert_eq!(
                SourceFormat::parse_content_type(content_type),
                None,
                "{content_type} is not a format Atlas accepts"
            );
        }
    }

    /// The allowlist and the formats that back it cannot disagree: every
    /// accepted media type names a format, and every format is reachable.
    #[test]
    fn every_accepted_media_type_names_a_format() {
        for format in SourceFormat::ALL {
            for content_type in format.accepted_content_types() {
                assert_eq!(
                    SourceFormat::parse_content_type(content_type),
                    Some(format),
                    "{content_type} should name {format:?}"
                );
            }
        }
    }
}
