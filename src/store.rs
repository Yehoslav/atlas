use std::{collections::HashMap, error::Error, fmt, path::Path, sync::Arc, time::Duration};

use arc_swap::ArcSwap;
use sqlx::{
    QueryBuilder, Row, Sqlite, SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
};

use crate::{
    error::FailureClass,
    ident::AssetId,
    model::{
        AssetRecord, AssetState, Frames, Kind, RenditionFormat, RenditionRecord, SourceFormat,
        StoredAsset,
    },
};

#[derive(Clone)]
pub struct Store {
    /// Swappable so a restore can close the database, replace its file and
    /// reopen it without rebuilding every `AppState` clone that holds a store.
    pool: Arc<ArcSwap<SqlitePool>>,
}

/// A row reported by `PRAGMA foreign_key_check`.
#[derive(Clone, Debug)]
pub struct ForeignKeyViolation {
    pub table: String,
    pub rowid: i64,
    pub parent: String,
    pub fkid: i64,
}

impl fmt::Display for ForeignKeyViolation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "row {} in {} (fk #{}) references a missing row in {}",
            self.rowid, self.table, self.fkid, self.parent
        )
    }
}

#[derive(Debug)]
pub enum StoreError {
    Database(sqlx::Error),
    Migration(sqlx::migrate::MigrateError),
    /// `PRAGMA integrity_check` did not return `ok`.
    Corrupt(String),
    /// `PRAGMA foreign_key_check` reported orphan rows.
    ForeignKeys(Vec<ForeignKeyViolation>),
}

impl StoreError {
    /// Whether the same write could succeed if it were simply tried again:
    /// another writer held the database (`SQLITE_BUSY`, `SQLITE_LOCKED`) or
    /// no pooled connection came free in time. A full disk, a read-only or
    /// failing file, or corruption is persistent; trying again only repeats
    /// the error.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Database(sqlx::Error::PoolTimedOut) => true,
            Self::Database(sqlx::Error::Database(error)) => error
                .code()
                .is_some_and(|code| sqlite_failure_class(&code) == FailureClass::Transient),
            _ => false,
        }
    }

    /// Whether a store failure is process-wide rather than a transient busy
    /// signal or a job-local error. SQLite's full/read-only/I/O/corrupt/NOMEM
    /// codes and our own integrity failures cannot be fixed by retrying this
    /// request; unrecognised SQLite codes stay job-local rather than pausing
    /// every upload.
    pub fn failure_class(&self) -> FailureClass {
        match self {
            Self::Database(sqlx::Error::PoolTimedOut) => FailureClass::Transient,
            Self::Database(sqlx::Error::Database(error)) => error
                .code()
                .map(|code| sqlite_failure_class(&code))
                .unwrap_or(FailureClass::JobLocal),
            Self::Database(_) | Self::Migration(_) | Self::Corrupt(_) | Self::ForeignKeys(_) => {
                FailureClass::Global
            }
        }
    }

    pub fn is_storage_full(&self) -> bool {
        match self {
            Self::Database(sqlx::Error::Database(error)) => error
                .code()
                .is_some_and(|code| sqlite_primary_code(&code) == Some(13)),
            _ => false,
        }
    }
}

/// Extended SQLite result codes carry the primary code in the low byte.
fn sqlite_primary_code(code: &str) -> Option<i32> {
    code.parse::<i32>().ok().map(|code| code & 0xff)
}

fn sqlite_failure_class(code: &str) -> FailureClass {
    match sqlite_primary_code(code) {
        Some(5 | 6) => FailureClass::Transient,
        // FULL, READONLY, IOERR, CORRUPT, CANTOPEN, NOTADB, NOMEM.
        Some(7 | 8 | 10 | 11 | 13 | 14 | 26) => FailureClass::Global,
        _ => FailureClass::JobLocal,
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => write!(formatter, "database error: {error}"),
            Self::Migration(error) => write!(formatter, "schema migration failed: {error}"),
            Self::Corrupt(report) => {
                write!(formatter, "SQLite integrity check failed: {report}")
            }
            Self::ForeignKeys(violations) => {
                write!(formatter, "SQLite foreign key check failed:")?;
                for violation in violations {
                    write!(formatter, " {violation};")?;
                }
                Ok(())
            }
        }
    }
}

impl Error for StoreError {}

impl From<sqlx::Error> for StoreError {
    fn from(value: sqlx::Error) -> Self {
        Self::Database(value)
    }
}

impl From<sqlx::migrate::MigrateError> for StoreError {
    fn from(value: sqlx::migrate::MigrateError) -> Self {
        Self::Migration(value)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Sort {
    CreatedAt,
    Bytes,
    Width,
    Filename,
}

/// Which async job family owns a job id.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JobKind {
    Upload,
    ReRender,
    Prune,
}

impl JobKind {
    pub fn key(self) -> &'static str {
        match self {
            Self::Upload => "upload",
            Self::ReRender => "re-render",
            Self::Prune => "prune",
        }
    }

    pub fn from_key(value: &str) -> Option<Self> {
        match value {
            "upload" => Some(Self::Upload),
            "re-render" => Some(Self::ReRender),
            "prune" => Some(Self::Prune),
            _ => None,
        }
    }
}

/// The shared lifecycle of every asynchronous job family.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JobState {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl JobState {
    pub fn key(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn from_key(value: &str) -> Option<Self> {
        match value {
            "queued" => Some(Self::Queued),
            "running" => Some(Self::Running),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }
}

/// What cancelling a job found and did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CancelJobOutcome {
    Cancelled,
    AlreadyCancelled,
    NotCancellable(JobState),
    NotFound,
}

/// One row in the unified job listing.
#[derive(Clone, Debug)]
pub struct JobListRow {
    pub kind: JobKind,
    pub id: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub state: JobState,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

/// Filters for the unified job listing.
#[derive(Clone, Copy, Debug)]
pub struct JobListQuery {
    pub kind: Option<JobKind>,
    pub state: Option<JobState>,
    pub limit: i64,
    pub offset: i64,
}

/// Counts of one job family by lifecycle state.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct JobStateCounts {
    pub queued: i64,
    pub running: i64,
    pub completed: i64,
    pub failed: i64,
    pub cancelled: i64,
}

impl JobStateCounts {
    fn add(&mut self, state: JobState, count: i64) {
        let count = count.max(0);
        match state {
            JobState::Queued => self.queued += count,
            JobState::Running => self.running += count,
            JobState::Completed => self.completed += count,
            JobState::Failed => self.failed += count,
            JobState::Cancelled => self.cancelled += count,
        }
    }
}

/// Aggregate job counts and staleness across every family.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct JobSummary {
    pub upload: JobStateCounts,
    pub re_render: JobStateCounts,
    pub prune: JobStateCounts,
    pub stale: i64,
}

/// What happened to one asset inside a job.
///
/// `Pending` means not yet attempted, including items a restart left
/// untouched; anything else is final for that item.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReRenderJobOutcome {
    Pending,
    ReEncoded,
    Skipped,
    Failed,
}

impl ReRenderJobOutcome {
    pub fn key(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::ReEncoded => "re_encoded",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
        }
    }

    fn from_key(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "re_encoded" => Some(Self::ReEncoded),
            "skipped" => Some(Self::Skipped),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// One re-render job as stored: lifecycle only. Progress is derived from the
/// items so counters cannot drift away from outcomes.
#[derive(Debug)]
pub struct ReRenderJobRow {
    pub id: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub state: JobState,
    pub kind: Kind,
    pub error_code: Option<String>,
    pub error: Option<String>,
}

/// One asset's slot in a job, in selection order.
#[derive(Debug)]
pub struct ReRenderJobItemRow {
    pub position: i64,
    pub id: String,
    pub expect_generation: Option<i64>,
    pub outcome: ReRenderJobOutcome,
    pub generation: Option<i64>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

/// One rendition row as a prune sees it, from either rendition table.
///
/// The format stays the stored key, so a row this build cannot read still
/// keeps its file referenced, and a pruned generation takes it along.
#[derive(Clone, Debug)]
pub struct PruneRow {
    pub generation: u32,
    pub max_width: u32,
    pub width: u32,
    pub format: String,
    pub bytes: u64,
    /// The file the row names. A row without one gets the legacy name every
    /// reader resolves it to, or `None` if its format is unreadable too.
    pub file_name: Option<String>,
}

/// A tombstone as a media URL sees it: which profile and actual width the
/// pruned row had, and when it went.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PrunedRendition {
    pub max_width: u32,
    pub width: u32,
    pub pruned_at: i64,
}

/// What a prune decides from, read from one snapshot.
#[derive(Debug)]
pub struct PruneInventory {
    pub kind: Option<Kind>,
    pub state: AssetState,
    pub generation: u32,
    pub current: Vec<PruneRow>,
    pub superseded: Vec<PruneRow>,
    /// Generations with at least one pruned rendition.
    pub pruned_generations: Vec<u32>,
}

/// A rendition row a prune removes, and the tombstone it leaves.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PruneKey {
    pub generation: u32,
    pub max_width: u32,
    pub width: u32,
    pub format: String,
    pub file_name: String,
}

/// One prune job as stored. Progress is derived from the items.
#[derive(Debug)]
pub struct PruneJobRow {
    pub id: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub state: JobState,
    pub error_code: Option<String>,
    pub error: Option<String>,
    /// The asset collection this job prunes.
    pub kind: Kind,
    /// The requested generations, as a JSON array.
    pub generations: String,
    /// The configured rendition formats at job creation, as a JSON array of
    /// format keys. `None` for jobs created before the column existed.
    pub rendition_formats: Option<String>,
    pub prune_unconfigured_formats: bool,
}

/// One asset's slot in a prune job, in selection order.
#[derive(Debug)]
pub struct PruneJobItemRow {
    pub position: i64,
    pub id: String,
    pub outcome: String,
    /// The item's result as JSON, once it has one.
    pub result: Option<String>,
}

/// The file a `renditions` row names, with the legacy name migration 0003
/// backfilled for a row that still has none.
const RENDITION_FILE_NAME: &str = "COALESCE(file_name, 'w' || width || '.' || CASE format WHEN 'jpeg' THEN 'jpg' ELSE format END)";

/// Every job family as one relation with the common listing columns.
const JOB_UNION: &str = "
    SELECT 'upload' AS kind, id, created_at, updated_at, state,
           error_code, error_message
    FROM upload_jobs
    UNION ALL
    SELECT 're-render' AS kind, id, created_at, updated_at, state,
           error_code, error AS error_message
    FROM re_render_jobs
    UNION ALL
    SELECT 'prune' AS kind, id, created_at, updated_at, state,
           error_code, error AS error_message
    FROM prune_jobs";

/// One accepted upload as stored: what intake learned about the bytes, the id
/// it reserved, and how the conversion ended.
#[derive(Clone, Debug)]
pub struct UploadJobRow {
    pub id: String,
    pub asset_id: AssetId,
    pub created_at: i64,
    pub updated_at: i64,
    pub state: JobState,
    pub kind: Kind,
    pub source_format: SourceFormat,
    pub bytes: u64,
    pub sha256: String,
    pub original_name: Option<String>,
    /// The asset a `completed` job resolved to.
    pub result_id: Option<AssetId>,
    pub deduplicated: bool,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

/// The fields intake hands to a new upload job.
pub struct NewUploadJob<'a> {
    pub id: &'a str,
    pub asset_id: &'a AssetId,
    pub created_at: i64,
    pub kind: Kind,
    pub source_format: SourceFormat,
    pub bytes: u64,
    pub sha256: &'a str,
    pub original_name: Option<&'a str>,
}

/// The fields a prune request hands to a new prune job.
pub struct NewPruneJob<'a> {
    pub id: &'a str,
    pub created_at: i64,
    pub kind: Kind,
    pub generations: &'a str,
    pub rendition_formats: &'a str,
    pub prune_unconfigured_formats: bool,
    pub items: &'a [AssetId],
}

/// Why an upload job was or was not written.
#[derive(Debug, Eq, PartialEq)]
pub enum CreateUploadJob {
    Created,
    /// The reserved asset id is already an asset or another job's: generate
    /// a new one and try again.
    DuplicateId,
    /// As many uploads as the cap allows are already waiting to convert.
    Full,
}

/// How promoting a converted upload ended.
#[derive(Debug, Eq, PartialEq)]
pub enum PromoteUpload {
    /// The asset row and its renditions are committed under the reserved id.
    Created,
    /// A live image with the same bytes was committed while this one was
    /// converting; the job resolved to it and nothing was inserted.
    Deduplicated(AssetId),
    /// The reserved id was taken by an asset after the job reserved it.
    DuplicateId,
    /// The job is no longer active — promoted, failed, or cancelled already —
    /// so nothing was written. A second promotion is refused here.
    NotActive,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Order {
    Asc,
    Desc,
}

/// Which part of an asset's life a listing covers.
///
/// "Deleted" and "purged" are deliberately different questions. A deleted asset
/// still has its bytes in the trash and can be restored; a purged one is a
/// tombstone, and listing one under the other is how a caller ends up offering
/// a reader a restore that can no longer work.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StateFilter {
    Live,
    Deleted,
    Purged,
    All,
}

/// A browsable page of one collection.
///
/// Every field is optional except the collection and the window: an absent
/// filter means "no opinion", which is what makes a query builder's job easy.
#[derive(Clone, Debug)]
pub struct ListQuery {
    pub kind: Kind,
    pub state: StateFilter,
    /// Stored format keys this listing is limited to, already resolved from
    /// the caller's media type or group.
    pub mime: Option<Vec<&'static str>>,
    pub name_contains: Option<String>,
    pub created_after: Option<i64>,
    pub created_before: Option<i64>,
    pub bytes_min: Option<i64>,
    pub bytes_max: Option<i64>,
    pub width_min: Option<i64>,
    pub height_min: Option<i64>,
    pub sort: Sort,
    pub order: Order,
    pub limit: i64,
    pub offset: i64,
}

/// One asset that owns a requested content hash, chosen per `(sha256, kind)`.
#[derive(Clone, Debug)]
pub struct HashMatch {
    pub sha256: String,
    pub kind: Kind,
    pub id: AssetId,
    pub state: AssetState,
}

/// The answer to a batch hash lookup.
#[derive(Clone, Debug, Default)]
pub struct HashLookup {
    /// The best readable asset for each hash and collection.
    pub matches: Vec<HashMatch>,
    /// Hashes with a matching row that does not parse.
    ///
    /// Such a hash is neither present nor missing: it cannot be answered, and
    /// an importer must not treat it as absent.
    pub unreadable: Vec<UnreadableHash>,
}

/// A matching row that could not be read back into a [`HashMatch`].
#[derive(Clone, Debug)]
pub struct UnreadableHash {
    pub sha256: String,
    /// What was wrong, for the log. Never sent to a client.
    pub detail: String,
}

impl Default for ListQuery {
    fn default() -> Self {
        Self {
            kind: Kind::Image,
            state: StateFilter::Live,
            mime: None,
            name_contains: None,
            created_after: None,
            created_before: None,
            bytes_min: None,
            bytes_max: None,
            width_min: None,
            height_min: None,
            sort: Sort::CreatedAt,
            order: Order::Desc,
            limit: DEFAULT_LIST_LIMIT,
            offset: 0,
        }
    }
}

pub const DEFAULT_LIST_LIMIT: i64 = 50;
pub const MAX_LIST_LIMIT: i64 = 200;

/// Append the `WHERE` clause for a listing, including the leading `WHERE`.
///
/// Used by both the count and the page query so the two can never disagree
/// about what "the filtered set" means.
fn push_filters<'a>(builder: &mut QueryBuilder<'a, Sqlite>, query: &ListQuery) {
    builder.push(" WHERE kind = ");
    builder.push_bind(query.kind.key());

    match query.state {
        StateFilter::Live => {
            builder.push(" AND deleted_at IS NULL");
        }
        StateFilter::Deleted => {
            builder.push(" AND deleted_at IS NOT NULL AND purged_at IS NULL");
        }
        StateFilter::Purged => {
            builder.push(" AND purged_at IS NOT NULL");
        }
        StateFilter::All => {}
    }

    if let Some(formats) = &query.mime {
        // Resolved to keys by the caller, so this stays an equality test: no
        // LIKE, no interpolated values, and a wildcard group cannot become a
        // pattern by accident.
        builder.push(" AND source_format IN (");
        for (index, format) in formats.iter().enumerate() {
            if index > 0 {
                builder.push(", ");
            }
            builder.push_bind(*format);
        }
        builder.push(")");
    }

    if let Some(needle) = query.name_contains.as_deref() {
        builder.push(" AND original_name LIKE ");
        builder.push_bind(format!("%{}%", escape_like(needle)));
        builder.push(" ESCAPE '\\'");
    }
    for (column, value) in [
        ("created_at >=", query.created_after),
        ("created_at <=", query.created_before),
        ("bytes >=", query.bytes_min),
        ("bytes <=", query.bytes_max),
        ("width >=", query.width_min),
        ("height >=", query.height_min),
    ] {
        if let Some(value) = value {
            builder.push(format!(" AND {column} "));
            builder.push_bind(value);
        }
    }
}

/// Escape the characters `LIKE` treats as wildcards, so a search for `50%` or
/// `a_b` looks for those characters instead of matching everything.
fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Outcome of an insert, distinguishing a lost ID race from a real failure so
/// the caller can retry with a freshly generated ID.
#[derive(Debug, Eq, PartialEq)]
pub enum InsertOutcome {
    Created,
    DuplicateId,
}

/// How publishing a synchronous upload ended.
#[derive(Debug, Eq, PartialEq)]
pub enum PublishAsset {
    /// The asset row and its renditions are committed.
    Created,
    /// A live asset with the same bytes in the same collection was committed
    /// while this one was being converted; nothing was inserted.
    Deduplicated(AssetId),
    /// The id lost a race; the caller retries under a fresh one.
    DuplicateId,
}

/// One stored API token. The bearer secret is deliberately absent: only its
/// hash is in the database, and `id` is the public identifier used for listing
/// and revocation.
#[derive(Clone, Debug)]
pub(crate) struct ApiTokenRow {
    pub id: String,
    /// The hash used for bearer lookup. It is not returned by the API.
    pub token_hash: String,
    pub name: Option<String>,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    pub expires_at: Option<i64>,
    pub revoked_at: Option<i64>,
}

impl ApiTokenRow {
    pub(crate) fn is_active(&self, now: i64) -> bool {
        self.revoked_at.is_none() && self.expires_at.is_none_or(|expires| expires > now)
    }

    fn from_row(row: &sqlx::sqlite::SqliteRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            token_hash: row.try_get("token_hash")?,
            name: row.try_get("name")?,
            created_at: row.try_get("created_at")?,
            last_used_at: row.try_get("last_used_at")?,
            expires_at: row.try_get("expires_at")?,
            revoked_at: row.try_get("revoked_at")?,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RevokeApiToken {
    NotFound,
    Revoked,
    /// The token is active and it is the only active credential.
    LastActive,
    /// The token is the last active credential without an expiry, and other
    /// active credentials all expire. Revoking it would eventually leave the
    /// instance with none.
    LastPermanent,
}

/// The result of inserting a new API token under the active-token bound.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum InsertApiToken {
    Created,
    /// The active-token count is already at the limit.
    Limit,
    /// The token expires, and no active token without an expiry exists to
    /// remain after it does.
    PermanentRequired,
}

impl Store {
    pub async fn connect(path: &Path) -> Result<Self, StoreError> {
        let pool = Self::open_pool(path).await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        let store = Self {
            pool: Arc::new(ArcSwap::from_pointee(pool)),
        };
        store.check_integrity().await?;
        Ok(store)
    }

    async fn open_pool(path: &Path) -> Result<SqlitePool, StoreError> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .foreign_keys(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(5));
        Ok(SqlitePoolOptions::new()
            .max_connections(5)
            .connect_with(options)
            .await?)
    }

    /// Close the current pool, so a restore can replace the database file.
    ///
    /// The caller must have stopped every request and job that reads the
    /// store; closing only makes later queries fail.
    pub async fn close_pool(&self) {
        self.pool.load_full().close().await;
    }

    /// Reopen the database at `path`, applying migrations and the startup
    /// integrity checks. Used after a restore swaps the file in.
    pub async fn reload(&self, path: &Path) -> Result<(), StoreError> {
        self.close_pool().await;
        let pool = Self::open_pool(path).await?;
        if let Err(error) = sqlx::migrate!("./migrations").run(&pool).await {
            pool.close().await;
            return Err(error.into());
        }
        let candidate = Self {
            pool: Arc::new(ArcSwap::from_pointee(pool)),
        };
        if let Err(error) = candidate.check_integrity().await {
            // The candidate never becomes live, so close it here: an idle
            // connection left behind can keep a `-wal` beside a file the next
            // step is about to rename.
            candidate.close_pool().await;
            return Err(error);
        }
        self.pool.store(candidate.pool.load_full());
        Ok(())
    }

    /// Seed the environment token when no stored token is active.
    ///
    /// `ATLAS_API_TOKEN` initializes a fresh database and is not a permanent
    /// shadow token: once a token is active, editing the environment variable
    /// has no effect. A value is inserted only if no token is active and that
    /// exact secret has never been stored before. A revoked or expired environment
    /// token therefore stays dead across restarts instead of having its
    /// revocation or lifetime cleared. Recovery from a fully expired token set
    /// is a new environment value, not a restart of the old one.
    pub async fn seed_environment_token(
        &self,
        id: &str,
        token_hash: &str,
        name: &str,
        now: i64,
    ) -> Result<bool, StoreError> {
        let mut transaction = self.pool.load().begin_with("BEGIN IMMEDIATE").await?;
        let active: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM api_tokens
             WHERE revoked_at IS NULL AND (expires_at IS NULL OR expires_at > ?)",
        )
        .bind(now)
        .fetch_one(&mut *transaction)
        .await?;
        if active > 0 {
            return Ok(false);
        }

        // The unique hash remembers that this secret has already been used.
        // Insert only a secret Atlas has never seen, so restart cannot undo a
        // revocation or extend an expiry.
        let existing: Option<String> =
            sqlx::query_scalar("SELECT id FROM api_tokens WHERE token_hash = ?")
                .bind(token_hash)
                .fetch_optional(&mut *transaction)
                .await?;
        if existing.is_some() {
            return Ok(false);
        }

        sqlx::query(
            "INSERT INTO api_tokens (id, token_hash, name, created_at)
             VALUES (?, ?, ?, ?)",
        )
        .bind(id)
        .bind(token_hash)
        .bind(name)
        .bind(now)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(true)
    }

    /// Insert a token under the active-token bound and the permanent-anchor
    /// rule, in one immediate transaction.
    ///
    /// An expiring token is accepted only while an active token without an
    /// expiry exists. That guarantees the instance always has a credential
    /// that cannot silently age out. The count and insert must not be separate
    /// statements: concurrent authenticated requests could otherwise all read
    /// the same state and overshoot the bound together.
    pub async fn insert_api_token(
        &self,
        id: &str,
        token_hash: &str,
        name: Option<&str>,
        created_at: i64,
        expires_at: Option<i64>,
        max_active: i64,
    ) -> Result<InsertApiToken, StoreError> {
        let mut transaction = self.pool.load().begin_with("BEGIN IMMEDIATE").await?;
        let active: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM api_tokens
             WHERE revoked_at IS NULL AND (expires_at IS NULL OR expires_at > ?)",
        )
        .bind(created_at)
        .fetch_one(&mut *transaction)
        .await?;
        if active >= max_active {
            return Ok(InsertApiToken::Limit);
        }
        if expires_at.is_some() {
            let permanent: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM api_tokens
                 WHERE revoked_at IS NULL AND expires_at IS NULL",
            )
            .fetch_one(&mut *transaction)
            .await?;
            if permanent == 0 {
                return Ok(InsertApiToken::PermanentRequired);
            }
        }
        sqlx::query(
            "INSERT INTO api_tokens (id, token_hash, name, created_at, expires_at)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(token_hash)
        .bind(name)
        .bind(created_at)
        .bind(expires_at)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(InsertApiToken::Created)
    }

    /// The active token matching a bearer secret's hash, if there is one.
    pub async fn active_api_token(
        &self,
        token_hash: &str,
        now: i64,
    ) -> Result<Option<ApiTokenRow>, StoreError> {
        let row = sqlx::query(
            "SELECT id, token_hash, name, created_at, last_used_at, expires_at, revoked_at
             FROM api_tokens
             WHERE token_hash = ? AND revoked_at IS NULL
               AND (expires_at IS NULL OR expires_at > ?)
             LIMIT 1",
        )
        .bind(token_hash)
        .bind(now)
        .fetch_optional(&**self.pool.load())
        .await?;
        row.as_ref()
            .map(ApiTokenRow::from_row)
            .transpose()
            .map_err(Into::into)
    }

    /// Record token use without writing on every request. A coarser
    /// `last_used_at` is enough to tell an unused credential from a live one.
    pub async fn touch_api_token(&self, id: &str, now: i64) -> Result<(), StoreError> {
        sqlx::query(
            "UPDATE api_tokens SET last_used_at = ?
             WHERE id = ? AND (last_used_at IS NULL OR last_used_at < ?)",
        )
        .bind(now)
        .bind(id)
        .bind(now - 300)
        .execute(&**self.pool.load())
        .await?;
        Ok(())
    }

    pub async fn token_count(&self) -> Result<i64, StoreError> {
        Ok(sqlx::query_scalar("SELECT COUNT(*) FROM api_tokens")
            .fetch_one(&**self.pool.load())
            .await?)
    }

    pub async fn active_token_count(&self, now: i64) -> Result<i64, StoreError> {
        Ok(sqlx::query_scalar(
            "SELECT COUNT(*) FROM api_tokens
             WHERE revoked_at IS NULL AND (expires_at IS NULL OR expires_at > ?)",
        )
        .bind(now)
        .fetch_one(&**self.pool.load())
        .await?)
    }

    pub async fn active_permanent_token_count(&self) -> Result<i64, StoreError> {
        Ok(sqlx::query_scalar(
            "SELECT COUNT(*) FROM api_tokens
             WHERE revoked_at IS NULL AND expires_at IS NULL",
        )
        .fetch_one(&**self.pool.load())
        .await?)
    }

    pub async fn list_api_tokens(&self) -> Result<Vec<ApiTokenRow>, StoreError> {
        let rows = sqlx::query(
            "SELECT id, token_hash, name, created_at, last_used_at, expires_at, revoked_at
             FROM api_tokens ORDER BY created_at DESC, id DESC",
        )
        .fetch_all(&**self.pool.load())
        .await?;
        rows.iter()
            .map(ApiTokenRow::from_row)
            .collect::<Result<_, _>>()
            .map_err(Into::into)
    }

    pub async fn revoke_api_token(&self, id: &str, now: i64) -> Result<RevokeApiToken, StoreError> {
        let mut transaction = self.pool.load().begin_with("BEGIN IMMEDIATE").await?;
        let row = sqlx::query(
            "SELECT id, token_hash, name, created_at, last_used_at, expires_at, revoked_at
             FROM api_tokens WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&mut *transaction)
        .await?;
        let Some(row) = row.as_ref().map(ApiTokenRow::from_row).transpose()? else {
            return Ok(RevokeApiToken::NotFound);
        };
        if !row.is_active(now) {
            // Revoking an already revoked or expired token is a no-op, so a
            // retried rotation is harmless.
            return Ok(RevokeApiToken::Revoked);
        }

        let active: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM api_tokens
             WHERE revoked_at IS NULL AND (expires_at IS NULL OR expires_at > ?)",
        )
        .bind(now)
        .fetch_one(&mut *transaction)
        .await?;
        if active <= 1 {
            return Ok(RevokeApiToken::LastActive);
        }
        if row.expires_at.is_none() {
            let permanent: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM api_tokens
                 WHERE revoked_at IS NULL AND expires_at IS NULL",
            )
            .fetch_one(&mut *transaction)
            .await?;
            if permanent <= 1 {
                return Ok(RevokeApiToken::LastPermanent);
            }
        }

        sqlx::query("UPDATE api_tokens SET revoked_at = ? WHERE id = ?")
            .bind(now)
            .bind(id)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(RevokeApiToken::Revoked)
    }

    /// Replace the stored credentials with the set a running instance already
    /// had.
    ///
    /// Used after a restore: the database in a bundle is a snapshot of an
    /// earlier instance, and restoring its token table would resurrect
    /// credentials that had since been revoked. Credentials belong to the
    /// running deployment, not to the media bundle, so the current rows are
    /// carried across the swap instead.
    pub async fn replace_api_tokens(&self, tokens: &[ApiTokenRow]) -> Result<(), StoreError> {
        let mut transaction = self.pool.load().begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("DELETE FROM api_tokens")
            .execute(&mut *transaction)
            .await?;
        for token in tokens {
            sqlx::query(
                "INSERT INTO api_tokens
                    (id, token_hash, name, created_at, last_used_at, expires_at, revoked_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&token.id)
            .bind(&token.token_hash)
            .bind(&token.name)
            .bind(token.created_at)
            .bind(token.last_used_at)
            .bind(token.expires_at)
            .bind(token.revoked_at)
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    /// A `SELECT 1` against the pool, for the readiness probe.
    ///
    /// Deliberately not [`Self::check_integrity`]: that is a startup check,
    /// and a deploy gate wants to know whether the database answers, not
    /// whether every page is sound.
    pub async fn ping(&self) -> Result<(), StoreError> {
        sqlx::query("SELECT 1").execute(&**self.pool.load()).await?;
        Ok(())
    }

    /// Close the pool so the next query fails, for the readiness test.
    #[cfg(test)]
    pub(crate) async fn close(&self) {
        self.pool.load().close().await;
    }

    /// Refuse to serve from a database that is corrupt or has orphaned rows.
    ///
    /// Both checks run after migrations, so a failed migration is reported as a
    /// migration error and a database that is merely inconsistent is reported
    /// here rather than silently read.
    pub async fn check_integrity(&self) -> Result<(), StoreError> {
        let rows = sqlx::query("PRAGMA integrity_check")
            .fetch_all(&**self.pool.load())
            .await?;
        let report: Vec<String> = rows
            .iter()
            .filter_map(|row| row.try_get::<String, _>(0).ok())
            .collect();
        if report.len() != 1 || &report[0] != "ok" {
            let report = if report.is_empty() {
                "no result".to_owned()
            } else {
                report.join("; ")
            };
            tracing::error!("Atlas metadata database is corrupt: {report}");
            return Err(StoreError::Corrupt(report));
        }

        let violations = self.foreign_key_violations().await?;
        if !violations.is_empty() {
            for violation in &violations {
                tracing::error!("Atlas metadata database foreign key violation: {violation}");
            }
            return Err(StoreError::ForeignKeys(violations));
        }

        Ok(())
    }

    pub async fn foreign_key_violations(&self) -> Result<Vec<ForeignKeyViolation>, StoreError> {
        let rows = sqlx::query("PRAGMA foreign_key_check")
            .fetch_all(&**self.pool.load())
            .await?;
        Ok(rows
            .iter()
            .filter_map(|row| {
                Some(ForeignKeyViolation {
                    table: row.try_get("table").ok()?,
                    rowid: row.try_get("rowid").ok()?,
                    parent: row.try_get("parent").ok()?,
                    fkid: row.try_get("fkid").ok()?,
                })
            })
            .collect())
    }

    /// Publish a synchronous upload: the hash is checked again and the rows
    /// are inserted in one transaction.
    ///
    /// The lookup before conversion is only an optimisation. Two uploads of
    /// the same bytes can both pass it and then wait for conversion permits
    /// side by side, so the check that decides is this one. The transaction
    /// is immediate, as [`Self::promote_upload_job`]'s is: SQLite admits one
    /// writer at a time, so a second publish of the same bytes, sync or
    /// async, reads the first one's row instead of racing it.
    pub async fn publish_asset(
        &self,
        asset: &AssetRecord,
        renditions: &[RenditionRecord],
    ) -> Result<PublishAsset, StoreError> {
        let mut transaction = self.pool.load().begin_with("BEGIN IMMEDIATE").await?;
        let kind = asset.kind.unwrap_or(Kind::Image);
        if let Some(existing) = Self::live_by_sha256(&mut transaction, &asset.sha256, kind).await? {
            return Ok(PublishAsset::Deduplicated(existing));
        }
        match Self::insert_asset_rows(&mut transaction, asset, renditions).await? {
            InsertOutcome::Created => {
                transaction.commit().await?;
                Ok(PublishAsset::Created)
            }
            InsertOutcome::DuplicateId => Ok(PublishAsset::DuplicateId),
        }
    }

    /// Insert an asset without the hash check, for tests that need several
    /// assets with the same bytes.
    #[cfg(test)]
    pub async fn insert_asset(
        &self,
        asset: &AssetRecord,
        renditions: &[RenditionRecord],
    ) -> Result<InsertOutcome, StoreError> {
        let mut transaction = self.pool.load().begin().await?;
        let outcome = Self::insert_asset_rows(&mut transaction, asset, renditions).await?;
        if outcome == InsertOutcome::Created {
            transaction.commit().await?;
        }
        Ok(outcome)
    }

    /// The oldest live asset with these bytes in this collection, read inside
    /// a caller's transaction.
    async fn live_by_sha256(
        connection: &mut sqlx::SqliteConnection,
        sha256: &str,
        kind: Kind,
    ) -> Result<Option<AssetId>, StoreError> {
        let existing: Option<String> = sqlx::query_scalar(
            "SELECT id FROM assets
             WHERE sha256 = ? AND kind = ? AND deleted_at IS NULL
             ORDER BY created_at ASC LIMIT 1",
        )
        .bind(sha256)
        .bind(kind.key())
        .fetch_optional(&mut *connection)
        .await?;
        Ok(existing.and_then(|id| AssetId::parse(&id).ok()))
    }

    /// The asset row and its renditions, inside a caller's transaction. A
    /// lost id race is reported before anything else is written, and the
    /// caller rolls back by dropping the transaction.
    async fn insert_asset_rows(
        connection: &mut sqlx::SqliteConnection,
        asset: &AssetRecord,
        renditions: &[RenditionRecord],
    ) -> Result<InsertOutcome, StoreError> {
        let insert = sqlx::query(
            "INSERT INTO assets (id, source_format, bytes, sha256, width, height, created_at,
                                 original_name, kind)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(asset.id.as_str())
        .bind(asset.source_format.key())
        .bind(i64::try_from(asset.bytes).unwrap_or(i64::MAX))
        .bind(&asset.sha256)
        .bind(asset.width.map(i64::from))
        .bind(asset.height.map(i64::from))
        .bind(asset.created_at)
        .bind(&asset.original_name)
        .bind(asset.kind.map(Kind::key))
        .execute(&mut *connection)
        .await;

        if let Err(error) = insert {
            return if Self::is_unique_violation(&error) {
                Ok(InsertOutcome::DuplicateId)
            } else {
                Err(StoreError::Database(error))
            };
        }

        for rendition in renditions {
            sqlx::query(
                "INSERT INTO renditions
                    (asset_id, max_width, width, height, format, bytes, sha256, file_name,
                     frame_count, duration_ms)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(asset.id.as_str())
            .bind(i64::from(rendition.max_width))
            .bind(i64::from(rendition.width))
            .bind(i64::from(rendition.height))
            .bind(rendition.format.key())
            .bind(i64::try_from(rendition.bytes).unwrap_or(i64::MAX))
            .bind(&rendition.sha256)
            .bind(&rendition.file_name)
            .bind(rendition.frames.map(|frames| i64::from(frames.count)))
            .bind(
                rendition
                    .frames
                    .map(|frames| i64::try_from(frames.duration_ms).unwrap_or(i64::MAX)),
            )
            .execute(&mut *connection)
            .await?;
        }

        Ok(InsertOutcome::Created)
    }

    /// Add renditions to an asset that already exists.
    ///
    /// Used when an asset gains a width it did not have: the bytes are
    /// written first and the rows follow, so a crash in between leaves files
    /// nobody points at rather than rows whose files are not there.
    ///
    /// The rows are unique per `(asset_id, max_width, format)`, so a width
    /// that is already recorded is refused rather than replaced. What a
    /// public URL means does not change under a consumer that is holding it.
    pub async fn insert_renditions(
        &self,
        asset_id: &AssetId,
        renditions: &[RenditionRecord],
    ) -> Result<(), StoreError> {
        if renditions.is_empty() {
            return Ok(());
        }
        let mut transaction = self.pool.load().begin().await?;
        for rendition in renditions {
            sqlx::query(
                "INSERT INTO renditions
                    (asset_id, max_width, width, height, format, bytes, sha256, file_name,
                     frame_count, duration_ms)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(asset_id.as_str())
            .bind(i64::from(rendition.max_width))
            .bind(i64::from(rendition.width))
            .bind(i64::from(rendition.height))
            .bind(rendition.format.key())
            .bind(i64::try_from(rendition.bytes).unwrap_or(i64::MAX))
            .bind(&rendition.sha256)
            .bind(&rendition.file_name)
            .bind(rendition.frames.map(|frames| i64::from(frames.count)))
            .bind(
                rendition
                    .frames
                    .map(|frames| i64::try_from(frames.duration_ms).unwrap_or(i64::MAX)),
            )
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    /// Replace an asset's renditions with a new generation of them.
    ///
    /// The rows being replaced are kept, under the generation they belonged
    /// to, because the URLs that name that generation are still out there and
    /// must keep their bytes. The new files are already in place; this only
    /// moves the rows, so a crash leaves files nobody points at rather than
    /// rows whose files are not there.
    ///
    /// `None` when the asset is no longer at `generation`: another re-encode
    /// got there first, and nothing was changed.
    pub async fn supersede_renditions(
        &self,
        asset_id: &AssetId,
        generation: u32,
        renditions: &[RenditionRecord],
    ) -> Result<Option<u32>, StoreError> {
        let next = generation + 1;
        let mut transaction = self.pool.load().begin().await?;
        let bumped = sqlx::query(
            "UPDATE assets SET generation = ? WHERE id = ? AND generation = ? AND deleted_at IS NULL",
        )
        .bind(i64::from(next))
        .bind(asset_id.as_str())
        .bind(i64::from(generation))
        .execute(&mut *transaction)
        .await?;
        if bumped.rows_affected() == 0 {
            return Ok(None);
        }

        // A row that names its file is copied as it is, so one this build
        // cannot read, such as a format a newer Atlas wrote, moves with the
        // rest instead of being dropped while its file stays on disk.
        sqlx::query(
            "INSERT INTO superseded_renditions
                (asset_id, generation, max_width, width, height, format, bytes, sha256, file_name,
                 frame_count, duration_ms)
             SELECT asset_id, ?, max_width, width, height, format, bytes, sha256, file_name,
                    frame_count, duration_ms
             FROM renditions WHERE asset_id = ? AND file_name IS NOT NULL",
        )
        .bind(i64::from(generation))
        .bind(asset_id.as_str())
        .execute(&mut *transaction)
        .await?;

        // A row without one is read through `to_rendition`, so it gets the
        // same legacy name every reader resolves it to.
        let legacy = sqlx::query(
            "SELECT asset_id, max_width, width, height, format, bytes, sha256, file_name,
                    frame_count, duration_ms
             FROM renditions WHERE asset_id = ? AND file_name IS NULL",
        )
        .bind(asset_id.as_str())
        .fetch_all(&mut *transaction)
        .await?;
        let legacy_rows = legacy.len();
        let current: Vec<RenditionRecord> = legacy
            .into_iter()
            .filter_map(to_rendition)
            .map(|(_, rendition)| rendition)
            .collect();
        if current.len() < legacy_rows {
            tracing::warn!(asset = %asset_id, dropped = legacy_rows - current.len(), "dropping rendition rows with neither a file name nor a format this build reads");
        }
        for rendition in &current {
            sqlx::query(
                "INSERT INTO superseded_renditions
                    (asset_id, generation, max_width, width, height, format, bytes, sha256, file_name,
                     frame_count, duration_ms)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(asset_id.as_str())
            .bind(i64::from(generation))
            .bind(i64::from(rendition.max_width))
            .bind(i64::from(rendition.width))
            .bind(i64::from(rendition.height))
            .bind(rendition.format.key())
            .bind(i64::try_from(rendition.bytes).unwrap_or(i64::MAX))
            .bind(&rendition.sha256)
            .bind(&rendition.file_name)
            .bind(rendition.frames.map(|frames| i64::from(frames.count)))
            .bind(
                rendition
                    .frames
                    .map(|frames| i64::try_from(frames.duration_ms).unwrap_or(i64::MAX)),
            )
            .execute(&mut *transaction)
            .await?;
        }
        sqlx::query("DELETE FROM renditions WHERE asset_id = ?")
            .bind(asset_id.as_str())
            .execute(&mut *transaction)
            .await?;
        for rendition in renditions {
            sqlx::query(
                "INSERT INTO renditions
                    (asset_id, max_width, width, height, format, bytes, sha256, file_name,
                     frame_count, duration_ms)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(asset_id.as_str())
            .bind(i64::from(rendition.max_width))
            .bind(i64::from(rendition.width))
            .bind(i64::from(rendition.height))
            .bind(rendition.format.key())
            .bind(i64::try_from(rendition.bytes).unwrap_or(i64::MAX))
            .bind(&rendition.sha256)
            .bind(&rendition.file_name)
            .bind(rendition.frames.map(|frames| i64::from(frames.count)))
            .bind(
                rendition
                    .frames
                    .map(|frames| i64::try_from(frames.duration_ms).unwrap_or(i64::MAX)),
            )
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        Ok(Some(next))
    }

    /// The renditions an asset had at a generation it has since moved past.
    ///
    /// Empty for a generation the asset never had, and for its current one,
    /// whose rows are in `renditions`.
    pub async fn superseded_renditions(
        &self,
        asset_id: &AssetId,
        generation: u32,
    ) -> Result<Vec<RenditionRecord>, StoreError> {
        let rows = sqlx::query(
            "SELECT asset_id, max_width, width, height, format, bytes, sha256, file_name,
                    frame_count, duration_ms
             FROM superseded_renditions WHERE asset_id = ? AND generation = ?
             ORDER BY max_width ASC, format ASC",
        )
        .bind(asset_id.as_str())
        .bind(i64::from(generation))
        .fetch_all(&**self.pool.load())
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(to_rendition)
            .map(|(_, rendition)| rendition)
            .collect())
    }

    /// Live assets of one collection in id order, after `after`, for walking
    /// the whole collection a page at a time. Also how many live assets of
    /// that kind follow the page, so a caller can tell how far along it is.
    pub async fn live_assets_after(
        &self,
        kind: Kind,
        after: Option<&AssetId>,
        limit: i64,
    ) -> Result<(Vec<AssetId>, i64), StoreError> {
        let after = after.map(AssetId::as_str).unwrap_or("");
        let kind_key = kind.key();
        let rows = sqlx::query(
            "SELECT id FROM assets
             WHERE kind = ? AND deleted_at IS NULL AND id > ?
             ORDER BY id ASC LIMIT ?",
        )
        .bind(kind_key)
        .bind(after)
        .bind(limit)
        .fetch_all(&**self.pool.load())
        .await?;
        let ids: Vec<AssetId> = rows
            .into_iter()
            .map(|row| {
                let id: String = row.try_get("id").map_err(|error| {
                    StoreError::Corrupt(format!("live asset has a non-text asset id: {error}"))
                })?;
                AssetId::parse(&id).map_err(|error| {
                    StoreError::Corrupt(format!("live asset has invalid asset id {id:?}: {error}"))
                })
            })
            .collect::<Result<_, _>>()?;

        let last = ids.last().map(AssetId::as_str).unwrap_or(after);
        let remaining: i64 = sqlx::query(
            "SELECT COUNT(*) FROM assets WHERE kind = ? AND deleted_at IS NULL AND id > ?",
        )
        .bind(kind_key)
        .bind(last)
        .fetch_one(&**self.pool.load())
        .await?
        .try_get(0)?;
        Ok((ids, remaining))
    }

    /// Persist an asynchronous re-render job: one row for the lifecycle and
    /// one row per selected asset, written in a single transaction so a job
    /// is never half-created. The items are the durable record of progress;
    /// the job row carries only state and the job-level error.
    pub async fn create_re_render_job(
        &self,
        id: &str,
        created_at: i64,
        kind: Kind,
        items: &[(AssetId, Option<u32>)],
    ) -> Result<(), StoreError> {
        let mut transaction = self.pool.load().begin().await?;
        sqlx::query(
            "INSERT INTO re_render_jobs (id, created_at, updated_at, state, kind)
             VALUES (?, ?, ?, 'queued', ?)",
        )
        .bind(id)
        .bind(created_at)
        .bind(created_at)
        .bind(kind.key())
        .execute(&mut *transaction)
        .await?;
        for (position, (asset_id, expect_generation)) in items.iter().enumerate() {
            sqlx::query(
                "INSERT INTO re_render_job_items
                     (job_id, position, id, expect_generation, outcome)
                 VALUES (?, ?, ?, ?, 'pending')",
            )
            .bind(id)
            .bind(i64::try_from(position).unwrap_or(i64::MAX))
            .bind(asset_id.as_str())
            .bind(expect_generation.map(i64::from))
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    /// A job and its items in selection order, or `None` if Atlas has never
    /// heard of the id.
    pub async fn re_render_job(
        &self,
        id: &str,
    ) -> Result<Option<(ReRenderJobRow, Vec<ReRenderJobItemRow>)>, StoreError> {
        let row = sqlx::query(
            "SELECT id, created_at, updated_at, state, kind, error_code, error
             FROM re_render_jobs WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&**self.pool.load())
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let state = row.try_get::<String, _>("state")?;
        let kind = row.try_get::<String, _>("kind")?;
        let job = ReRenderJobRow {
            id: row.try_get("id")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
            state: JobState::from_key(&state).ok_or_else(|| {
                StoreError::Corrupt(format!("re-render job has unknown state {state:?}"))
            })?,
            kind: Kind::from_key(&kind).ok_or_else(|| {
                StoreError::Corrupt(format!("re-render job has unknown kind {kind:?}"))
            })?,
            error_code: row.try_get("error_code")?,
            error: row.try_get("error")?,
        };

        let rows = sqlx::query(
            "SELECT position, id, expect_generation, outcome, generation,
                    error_code, error_message
             FROM re_render_job_items WHERE job_id = ? ORDER BY position ASC",
        )
        .bind(id)
        .fetch_all(&**self.pool.load())
        .await?;
        let items = rows
            .into_iter()
            .map(|row| {
                let outcome = row.try_get::<String, _>("outcome")?;
                Ok(ReRenderJobItemRow {
                    position: row.try_get("position")?,
                    id: row.try_get("id")?,
                    expect_generation: row.try_get("expect_generation")?,
                    outcome: ReRenderJobOutcome::from_key(&outcome).ok_or_else(|| {
                        StoreError::Corrupt(format!(
                            "re-render job item has unknown outcome {outcome:?}"
                        ))
                    })?,
                    generation: row.try_get("generation")?,
                    error_code: row.try_get("error_code")?,
                    error_message: row.try_get("error_message")?,
                })
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        Ok(Some((job, items)))
    }

    /// Jobs a restarted process should pick up again: the ones that were
    /// queued or running when the previous process stopped.
    pub async fn resumable_re_render_jobs(&self) -> Result<Vec<String>, StoreError> {
        let rows = sqlx::query(
            "SELECT id FROM re_render_jobs
             WHERE state IN ('queued', 'running') ORDER BY created_at ASC",
        )
        .fetch_all(&**self.pool.load())
        .await?;
        rows.into_iter()
            .map(|row| row.try_get::<String, _>("id").map_err(StoreError::Database))
            .collect()
    }

    /// Claim a job for processing. Returns how many rows the claim moved, so
    /// a caller can tell a real claim from a job that is already terminal
    /// (finished, or pruned) and must not run twice.
    pub async fn mark_re_render_job_running(
        &self,
        id: &str,
        updated_at: i64,
    ) -> Result<u64, StoreError> {
        let result = sqlx::query(
            "UPDATE re_render_jobs SET state = 'running', updated_at = ?
             WHERE id = ? AND state IN ('queued', 'running')",
        )
        .bind(updated_at)
        .bind(id)
        .execute(&**self.pool.load())
        .await?;
        Ok(result.rows_affected())
    }

    /// Whether a re-render job may still process items.
    pub async fn re_render_job_active(&self, id: &str) -> Result<bool, StoreError> {
        let active: i64 = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM re_render_jobs
                           WHERE id = ? AND state IN ('queued', 'running'))",
        )
        .bind(id)
        .fetch_one(&**self.pool.load())
        .await?;
        Ok(active != 0)
    }

    /// Record one item's outcome. Items only ever move off `pending`, so a
    /// completed outcome is written once; the job's `updated_at` moves with
    /// it while the job is active so polling has a freshness signal. Returns
    /// `false` when the item was no longer pending. Cancel only stops new
    /// items from starting, so an item already in flight still records its
    /// outcome even if the job became terminal meanwhile.
    #[allow(clippy::too_many_arguments)]
    pub async fn update_re_render_job_item(
        &self,
        job_id: &str,
        position: i64,
        updated_at: i64,
        outcome: ReRenderJobOutcome,
        generation: Option<u32>,
        error_code: Option<&str>,
        error_message: Option<&str>,
    ) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE re_render_job_items
             SET outcome = ?, generation = ?, error_code = ?, error_message = ?
             WHERE job_id = ? AND position = ? AND outcome = 'pending'",
        )
        .bind(outcome.key())
        .bind(generation.map(i64::from))
        .bind(error_code)
        .bind(error_message)
        .bind(job_id)
        .bind(position)
        .execute(&**self.pool.load())
        .await?;
        if result.rows_affected() == 0 {
            return Ok(false);
        }
        sqlx::query(
            "UPDATE re_render_jobs SET updated_at = ?
             WHERE id = ? AND state IN ('queued', 'running')",
        )
        .bind(updated_at)
        .bind(job_id)
        .execute(&**self.pool.load())
        .await?;
        Ok(true)
    }

    /// Move a job to a terminal state. Only queued/running jobs move, so a
    /// late writer cannot resurrect a finished, cancelled, or pruned job.
    pub async fn finish_re_render_job(
        &self,
        id: &str,
        updated_at: i64,
        state: JobState,
        error_code: Option<&str>,
        error: Option<&str>,
    ) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE re_render_jobs SET state = ?, error_code = ?, error = ?, updated_at = ?
             WHERE id = ? AND state IN ('queued', 'running')",
        )
        .bind(state.key())
        .bind(error_code)
        .bind(error)
        .bind(updated_at)
        .bind(id)
        .execute(&**self.pool.load())
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Drop terminal jobs last touched before `before`.
    ///
    /// Results are durable while they matter and bounded afterwards, the same
    /// bargain the trash retention window makes: a job row is metadata, and
    /// unbounded metadata is its own leak. Active jobs are never touched.
    pub async fn prune_re_render_jobs(&self, before: i64) -> Result<usize, StoreError> {
        let result = sqlx::query(
            "DELETE FROM re_render_jobs
             WHERE state IN ('completed', 'failed', 'cancelled') AND updated_at < ?",
        )
        .bind(before)
        .execute(&**self.pool.load())
        .await?;
        Ok(result.rows_affected() as usize)
    }

    /// Accept an upload for detached conversion, unless the queue is full or
    /// the reserved id is already somebody's.
    ///
    /// The count and the insert share one transaction, and the caller holds
    /// the process's upload-jobs lock around it, so the cap is exact rather
    /// than a number two concurrent intakes can both slip under.
    pub async fn create_upload_job(
        &self,
        job: &NewUploadJob<'_>,
        cap: usize,
    ) -> Result<CreateUploadJob, StoreError> {
        // Immediate, because it reads before it writes: a deferred
        // transaction would fail with `SQLITE_BUSY_SNAPSHOT`, which the busy
        // timeout does not retry, if any other connection committed between
        // the two.
        let mut transaction = self.pool.load().begin_with("BEGIN IMMEDIATE").await?;
        let active: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM upload_jobs WHERE state IN ('queued', 'running')",
        )
        .fetch_one(&mut *transaction)
        .await?;
        if active >= i64::try_from(cap).unwrap_or(i64::MAX) {
            return Ok(CreateUploadJob::Full);
        }
        let taken: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM assets WHERE id = ?)")
            .bind(job.asset_id.as_str())
            .fetch_one(&mut *transaction)
            .await?;
        if taken {
            return Ok(CreateUploadJob::DuplicateId);
        }
        let insert = sqlx::query(
            "INSERT INTO upload_jobs
                 (id, asset_id, created_at, updated_at, state, kind, source_format, bytes, sha256,
                  original_name)
             VALUES (?, ?, ?, ?, 'queued', ?, ?, ?, ?, ?)",
        )
        .bind(job.id)
        .bind(job.asset_id.as_str())
        .bind(job.created_at)
        .bind(job.created_at)
        .bind(job.kind.key())
        .bind(job.source_format.key())
        .bind(i64::try_from(job.bytes).unwrap_or(i64::MAX))
        .bind(job.sha256)
        .bind(job.original_name)
        .execute(&mut *transaction)
        .await;
        if let Err(error) = insert {
            return if Self::is_unique_violation(&error) {
                Ok(CreateUploadJob::DuplicateId)
            } else {
                Err(StoreError::Database(error))
            };
        }
        transaction.commit().await?;
        Ok(CreateUploadJob::Created)
    }

    /// How many accepted uploads are waiting to convert, for refusing a new
    /// one before its body is read. [`Self::create_upload_job`] repeats the
    /// count where it is authoritative.
    pub async fn active_upload_count(&self) -> Result<usize, StoreError> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM upload_jobs WHERE state IN ('queued', 'running')",
        )
        .fetch_one(&**self.pool.load())
        .await?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    /// One upload job, or `None` if Atlas has never heard of the id.
    pub async fn upload_job(&self, id: &str) -> Result<Option<UploadJobRow>, StoreError> {
        let row = sqlx::query(
            "SELECT id, asset_id, created_at, updated_at, state, kind, source_format, bytes, sha256,
                    original_name, result_id, deduplicated, error_code, error_message
             FROM upload_jobs WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&**self.pool.load())
        .await?;
        row.as_ref().map(upload_job_from_row).transpose()
    }

    /// Mark an upload job as running once it has a conversion slot. Returns
    /// `false` when the job was cancelled or otherwise became terminal.
    pub async fn mark_upload_job_running(
        &self,
        id: &str,
        updated_at: i64,
    ) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE upload_jobs SET state = 'running', updated_at = ?
             WHERE id = ? AND state IN ('queued', 'running')",
        )
        .bind(updated_at)
        .bind(id)
        .execute(&**self.pool.load())
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Uploads a restarted process converts again: every active job, oldest
    /// first, so they are promoted in the order they were accepted.
    pub async fn active_upload_jobs(&self) -> Result<Vec<UploadJobRow>, StoreError> {
        let rows = sqlx::query(
            "SELECT id, asset_id, created_at, updated_at, state, kind, source_format, bytes, sha256,
                    original_name, result_id, deduplicated, error_code, error_message
             FROM upload_jobs WHERE state IN ('queued', 'running')
             ORDER BY created_at ASC, id ASC",
        )
        .fetch_all(&**self.pool.load())
        .await?;
        rows.iter().map(upload_job_from_row).collect()
    }

    /// Publish a converted upload: the asset row, its renditions and the
    /// job's `completed` state in one transaction, so a poll never sees
    /// `completed` without the asset and the asset never exists without its
    /// job saying so.
    ///
    /// The hash is checked again here, against assets committed while this
    /// one converted, and the caller holds the upload-jobs lock: two async
    /// uploads of the same bytes converge on the first one promoted.
    pub async fn promote_upload_job(
        &self,
        job_id: &str,
        asset: &AssetRecord,
        renditions: &[RenditionRecord],
        updated_at: i64,
    ) -> Result<PromoteUpload, StoreError> {
        // Immediate for the reason `create_upload_job` is: a sync upload or a
        // metadata edit committing between the reads and the insert would
        // otherwise fail a conversion that already succeeded.
        let mut transaction = self.pool.load().begin_with("BEGIN IMMEDIATE").await?;
        let state: Option<String> =
            sqlx::query_scalar("SELECT state FROM upload_jobs WHERE id = ?")
                .bind(job_id)
                .fetch_optional(&mut *transaction)
                .await?;
        let active = state
            .as_deref()
            .and_then(JobState::from_key)
            .is_some_and(JobState::is_active);
        if !active {
            return Ok(PromoteUpload::NotActive);
        }

        let kind = asset.kind.unwrap_or(Kind::Image);
        let existing = Self::live_by_sha256(&mut transaction, &asset.sha256, kind).await?;

        let (result_id, deduplicated) = match &existing {
            Some(existing) => (existing.clone(), true),
            None => {
                match Self::insert_asset_rows(&mut transaction, asset, renditions).await? {
                    InsertOutcome::Created => {}
                    InsertOutcome::DuplicateId => return Ok(PromoteUpload::DuplicateId),
                }
                (asset.id.clone(), false)
            }
        };
        sqlx::query(
            "UPDATE upload_jobs SET state = 'completed', result_id = ?, deduplicated = ?,
                                    updated_at = ?
             WHERE id = ? AND state IN ('queued', 'running')",
        )
        .bind(result_id.as_str())
        .bind(deduplicated)
        .bind(updated_at)
        .bind(job_id)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(match existing {
            Some(existing) => PromoteUpload::Deduplicated(existing),
            None => PromoteUpload::Created,
        })
    }

    /// Record why a conversion failed. Only an active job moves, so a late
    /// failure cannot overwrite a promotion or cancellation.
    pub async fn fail_upload_job(
        &self,
        id: &str,
        updated_at: i64,
        code: &str,
        message: &str,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "UPDATE upload_jobs SET state = 'failed', error_code = ?, error_message = ?,
                                    updated_at = ?
             WHERE id = ? AND state IN ('queued', 'running')",
        )
        .bind(code)
        .bind(message)
        .bind(updated_at)
        .bind(id)
        .execute(&**self.pool.load())
        .await?;
        Ok(())
    }

    /// Drop terminal upload jobs last touched before `before`, the same
    /// retention bargain re-render jobs make. Converting jobs are never
    /// touched: their reserved id is a promise still being kept.
    pub async fn prune_upload_jobs(&self, before: i64) -> Result<usize, StoreError> {
        let result = sqlx::query(
            "DELETE FROM upload_jobs
             WHERE state IN ('completed', 'failed', 'cancelled') AND updated_at < ?",
        )
        .bind(before)
        .execute(&**self.pool.load())
        .await?;
        Ok(result.rows_affected() as usize)
    }

    /// SQLite extended result codes for a primary-key or unique constraint failure.
    fn is_unique_violation(error: &sqlx::Error) -> bool {
        match error {
            sqlx::Error::Database(database) => database
                .code()
                .is_some_and(|code| matches!(code.as_ref(), "1555" | "2067")),
            _ => false,
        }
    }

    /// Every asset ID with its lifecycle state, for reconciling stored files
    /// against the index at startup.
    pub async fn asset_states(&self) -> Result<HashMap<String, AssetState>, StoreError> {
        let rows = sqlx::query("SELECT id, deleted_at, purged_at FROM assets")
            .fetch_all(&**self.pool.load())
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let id: String = row.try_get("id").ok()?;
                Some((id, state_from(&row)))
            })
            .collect())
    }

    /// A live asset whose original bytes hash to `sha256` *in the same
    /// collection*.
    ///
    /// Only live assets match: re-uploading after a delete is a decision to add
    /// the file again, not to resurrect an old one. The kind is part of the
    /// lookup because identical bytes mean different things in different
    /// collections - a document must never answer a request for an image that
    /// needs renditions. Uploads ask this before converting, to save the
    /// conversion; [`Self::publish_asset`] asks again where it decides. See
    /// `migrations/README.md` for why a unique index is not an option.
    pub async fn find_live_by_sha256(
        &self,
        sha256: &str,
        kind: Kind,
    ) -> Result<Option<AssetId>, StoreError> {
        let row = sqlx::query(
            "SELECT id FROM assets
             WHERE sha256 = ? AND kind = ? AND deleted_at IS NULL
             ORDER BY created_at ASC LIMIT 1",
        )
        .bind(sha256)
        .bind(kind.key())
        .fetch_optional(&**self.pool.load())
        .await?;
        Ok(row
            .and_then(|row| row.try_get::<String, _>("id").ok())
            .and_then(|id| AssetId::parse(&id).ok()))
    }

    /// The best asset for each requested hash, per collection.
    ///
    /// Dedup keys on `(sha256, kind)`, so one hash can answer in both
    /// collections. For each pair this picks the oldest live asset when one
    /// exists, otherwise the oldest retired one, and reports the state: an
    /// upload only deduplicates against a live asset, so "only in the trash"
    /// must not read as "already here". `kind` narrows the answer to one
    /// collection for a consumer that already knows what it is importing, but
    /// it is applied after each row is read: filtering in SQL would hide a row
    /// whose kind is NULL before it could be reported as unreadable, and a
    /// NULL kind must not look like a miss.
    ///
    /// A hash with a matching row that does not parse comes back in
    /// [`HashLookup::unreadable`], never as a miss: `missing` is the answer
    /// that tells an importer to upload, so corruption must not be able to
    /// masquerade as absence.
    pub async fn assets_by_sha256(
        &self,
        hashes: &[String],
        kind: Option<Kind>,
    ) -> Result<HashLookup, StoreError> {
        if hashes.is_empty() {
            return Ok(HashLookup::default());
        }

        let mut query = QueryBuilder::<Sqlite>::new(
            "SELECT sha256, kind, id, deleted_at, purged_at FROM assets WHERE sha256 IN (",
        );
        let mut separated = query.separated(", ");
        for hash in hashes {
            separated.push_bind(hash);
        }
        separated.push_unseparated(")");
        // Best first: a live asset beats a retired one, and the oldest row
        // wins a tie, matching `find_live_by_sha256`.
        query.push(" ORDER BY (deleted_at IS NULL AND purged_at IS NULL) DESC, created_at ASC");

        let rows = query.build().fetch_all(&**self.pool.load()).await?;
        let mut best: HashMap<(String, &'static str), HashMatch> = HashMap::new();
        let mut unreadable: HashMap<String, String> = HashMap::new();
        for row in rows {
            let sha256: String = row.try_get("sha256")?;
            let stored_kind: Option<String> = row.try_get("kind")?;
            let parsed_kind = stored_kind.as_deref().and_then(Kind::from_key);

            // A row whose kind is readable and outside the requested collection
            // cannot affect that answer: dedup keys on `(sha256, kind)`. A row
            // whose kind cannot be read might belong to any collection, so it
            // is unreadable whatever was asked for.
            if let (Some(wanted), Some(row_kind)) = (kind, parsed_kind)
                && row_kind != wanted
            {
                continue;
            }

            let Some(row_kind) = parsed_kind else {
                unreadable
                    .entry(sha256)
                    .or_insert_with(|| format!("kind does not parse: {stored_kind:?}"));
                continue;
            };
            let stored_id: String = row.try_get("id")?;
            let Ok(id) = AssetId::parse(&stored_id) else {
                unreadable
                    .entry(sha256)
                    .or_insert_with(|| format!("id does not parse: {stored_id:?}"));
                continue;
            };
            // `ORDER BY` puts a live row before a retired one and the oldest
            // before a newer one, so the first row for a pair is the one to
            // keep. `or_insert` relies on that ordering: changing the
            // `ORDER BY` means revisiting this loop.
            best.entry((sha256.clone(), row_kind.key()))
                .or_insert(HashMatch {
                    sha256,
                    kind: row_kind,
                    id,
                    state: state_from(&row),
                });
        }
        // A hash with any unreadable row is answered as an error rather than
        // with the rows that did parse: the unreadable one may be the live row
        // an upload would deduplicate against.
        for hash in unreadable.keys() {
            best.retain(|(candidate, _), _| candidate != hash);
        }
        Ok(HashLookup {
            matches: best.into_values().collect(),
            unreadable: unreadable
                .into_iter()
                .map(|(sha256, detail)| UnreadableHash { sha256, detail })
                .collect(),
        })
    }

    /// A page of one collection, plus the size of the whole filtered set.
    pub async fn list_assets(
        &self,
        query: ListQuery,
    ) -> Result<(Vec<StoredAsset>, i64), StoreError> {
        let total: i64 = {
            let mut count = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM assets");
            push_filters(&mut count, &query);
            count
                .build()
                .fetch_one(&**self.pool.load())
                .await?
                .try_get(0)?
        };

        let direction = match query.order {
            Order::Asc => "ASC",
            Order::Desc => "DESC",
        };
        // `id` is the tiebreaker on every sort, so equal keys cannot make a row
        // appear on two pages or on none.
        let ordering = match query.sort {
            Sort::CreatedAt => format!("created_at {direction}, id {direction}"),
            Sort::Bytes => format!("bytes {direction}, id {direction}"),
            Sort::Width => format!("width {direction}, id {direction}"),
            Sort::Filename => {
                // Unnamed assets last, whichever way the list is ordered.
                format!("(original_name IS NULL) ASC, original_name {direction}, id {direction}")
            }
        };

        let mut page = QueryBuilder::<Sqlite>::new(
            "SELECT id, source_format, bytes, sha256, width, height, created_at, \
             original_name, kind, deleted_at, purged_at, pinned, consumer_data, generation \
             FROM assets",
        );
        push_filters(&mut page, &query);
        page.push(format!(" ORDER BY {ordering} LIMIT "));
        page.push_bind(query.limit);
        page.push(" OFFSET ");
        page.push_bind(query.offset);
        let rows = page.build().fetch_all(&**self.pool.load()).await?;

        let mut assets = Vec::with_capacity(rows.len());
        for row in rows {
            let raw_id = row.try_get::<String, _>("id")?;
            let Ok(id) = AssetId::parse(&raw_id) else {
                tracing::error!("stored asset id is not a valid identifier: {raw_id}");
                continue;
            };
            let Some(asset) = asset_from_row(&row, id)? else {
                continue;
            };
            assets.push(StoredAsset {
                asset,
                renditions: Vec::new(),
            });
        }

        Ok((assets, total))
    }

    /// Counts and bytes for each collection, for a library header.
    pub async fn summary(&self) -> Result<Vec<(Kind, i64, i64)>, StoreError> {
        let rows = sqlx::query(
            "SELECT kind, COUNT(*) AS count, COALESCE(SUM(bytes), 0) AS bytes
             FROM assets GROUP BY kind",
        )
        .fetch_all(&**self.pool.load())
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let kind = row
                    .try_get::<Option<String>, _>("kind")
                    .ok()
                    .flatten()
                    .and_then(|value| Kind::from_key(&value))?;
                Some((
                    kind,
                    row.try_get::<i64, _>("count").ok()?,
                    row.try_get::<i64, _>("bytes").ok()?.max(0),
                ))
            })
            .collect())
    }

    /// Renditions for a set of assets, in one query, for a listing page.
    pub async fn renditions_for(
        &self,
        ids: &[&AssetId],
    ) -> Result<HashMap<String, Vec<RenditionRecord>>, StoreError> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }

        let mut query = QueryBuilder::<Sqlite>::new(
            "SELECT asset_id, max_width, width, height, format, bytes, sha256, file_name,
                    frame_count, duration_ms
             FROM renditions WHERE asset_id IN (",
        );
        let mut separated = query.separated(", ");
        for id in ids {
            separated.push_bind(id.as_str());
        }
        separated.push_unseparated(") ORDER BY max_width ASC, format ASC");

        let rows = query.build().fetch_all(&**self.pool.load()).await?;
        let mut by_asset: HashMap<String, Vec<RenditionRecord>> = HashMap::new();
        for row in rows {
            if let Some((asset_id, rendition)) = to_rendition(row) {
                by_asset.entry(asset_id).or_default().push(rendition);
            }
        }
        Ok(by_asset)
    }

    /// Lifecycle state for a set of ids the caller already knows.
    ///
    /// Ids with no row are simply absent from the map: "Atlas has never heard of
    /// this" is an answer, not an error.
    pub async fn asset_states_by_id(
        &self,
        ids: &[AssetId],
    ) -> Result<HashMap<String, (AssetState, bool, Option<Kind>)>, StoreError> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }

        let mut query = QueryBuilder::<Sqlite>::new(
            "SELECT id, kind, deleted_at, purged_at, pinned FROM assets WHERE id IN (",
        );
        let mut separated = query.separated(", ");
        for id in ids {
            separated.push_bind(id.as_str());
        }
        separated.push_unseparated(")");

        let rows = query.build().fetch_all(&**self.pool.load()).await?;
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let id: String = row.try_get("id").ok()?;
                let pinned = row.try_get::<bool, _>("pinned").ok()?;
                let kind = row
                    .try_get::<Option<String>, _>("kind")
                    .ok()
                    .flatten()
                    .and_then(|value| Kind::from_key(&value));
                Some((id, (state_from(&row), pinned, kind)))
            })
            .collect())
    }

    pub async fn get_asset(&self, id: &AssetId) -> Result<Option<StoredAsset>, StoreError> {
        // One read transaction, so the asset and its renditions come from the
        // same snapshot. Two autocommit reads would let a re-encode commit
        // between them, pairing one generation's number with the next one's
        // rows, and a `?g=` URL would then serve, and cache for a year, bytes
        // it never named.
        let mut transaction = self.pool.load().begin().await?;
        let row = sqlx::query(
            "SELECT id, source_format, bytes, sha256, width, height, created_at,
                    original_name, kind, deleted_at, purged_at, pinned, consumer_data,
                    generation
             FROM assets WHERE id = ?",
        )
        .bind(id.as_str())
        .fetch_optional(&mut *transaction)
        .await?;

        let Some(row) = row else {
            return Ok(None);
        };

        let Some(asset) = asset_from_row(&row, id.clone())? else {
            return Ok(None);
        };

        let rows = sqlx::query(
            "SELECT asset_id, max_width, width, height, format, bytes, sha256, file_name,
                    frame_count, duration_ms
             FROM renditions WHERE asset_id = ? ORDER BY max_width ASC, format ASC",
        )
        .bind(id.as_str())
        .fetch_all(&mut *transaction)
        .await?;
        transaction.commit().await?;

        let renditions = rows
            .into_iter()
            .filter_map(to_rendition)
            .map(|(_, rendition)| rendition)
            .collect();

        Ok(Some(StoredAsset { asset, renditions }))
    }

    /// Stamp the soft delete. Callers must move the files out of `assets/` only
    /// after this succeeds, so that a crash leaves bytes Atlas still refuses to
    /// publish rather than a live row whose bytes have vanished.
    pub async fn mark_deleted(&self, id: &AssetId, now: i64) -> Result<bool, StoreError> {
        let result =
            sqlx::query("UPDATE assets SET deleted_at = ? WHERE id = ? AND deleted_at IS NULL")
                .bind(now)
                .bind(id.as_str())
                .execute(&**self.pool.load())
                .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn mark_restored(&self, id: &AssetId) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE assets SET deleted_at = NULL, purged_at = NULL
             WHERE id = ? AND deleted_at IS NOT NULL",
        )
        .bind(id.as_str())
        .execute(&**self.pool.load())
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Store, replace, or clear a consumer's opaque note.
    ///
    /// The value is bound straight through. There is no validation of its shape
    /// anywhere in this path, because a consumer is entitled to put whatever it
    /// likes in a field the API documented as opaque.
    pub async fn set_consumer_data(
        &self,
        id: &AssetId,
        data: Option<&str>,
    ) -> Result<bool, StoreError> {
        let result = sqlx::query("UPDATE assets SET consumer_data = ? WHERE id = ?")
            .bind(data)
            .bind(id.as_str())
            .execute(&**self.pool.load())
            .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn set_pinned(&self, id: &AssetId, pinned: bool) -> Result<bool, StoreError> {
        let result = sqlx::query("UPDATE assets SET pinned = ? WHERE id = ?")
            .bind(pinned)
            .bind(id.as_str())
            .execute(&**self.pool.load())
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Set or clear an active asset's stored original filename.
    ///
    /// The state predicate is part of the write, not only of the handler's
    /// check: a delete that lands between the two must not leave a renamed
    /// entry in the trash. `false` means no active row matched.
    pub async fn set_original_name(
        &self,
        id: &AssetId,
        name: Option<&str>,
    ) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE assets SET original_name = ?
             WHERE id = ? AND deleted_at IS NULL AND purged_at IS NULL",
        )
        .bind(name)
        .bind(id.as_str())
        .execute(&**self.pool.load())
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Assets past the retention window that no consumer has pinned. Already
    /// purged tombstones are not candidates again.
    pub async fn purge_candidates(&self, cutoff: i64) -> Result<Vec<String>, StoreError> {
        let rows = sqlx::query(
            "SELECT id FROM assets
             WHERE deleted_at IS NOT NULL AND purged_at IS NULL AND pinned = 0
               AND deleted_at <= ?
             ORDER BY deleted_at ASC",
        )
        .bind(cutoff)
        .fetch_all(&**self.pool.load())
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(|row| row.try_get::<String, _>("id").ok())
            .collect())
    }

    /// Keep the row as a tombstone and drop the metadata that described bytes
    /// which are about to disappear. The rendition rows go with the files: a
    /// tombstone that still advertised rendition URLs would report URLs whose
    /// bytes no longer exist.
    pub async fn mark_purged(&self, id: &AssetId, now: i64) -> Result<bool, StoreError> {
        let mut transaction = self.pool.load().begin().await?;
        sqlx::query("DELETE FROM renditions WHERE asset_id = ?")
            .bind(id.as_str())
            .execute(&mut *transaction)
            .await?;
        sqlx::query("DELETE FROM superseded_renditions WHERE asset_id = ?")
            .bind(id.as_str())
            .execute(&mut *transaction)
            .await?;
        sqlx::query("DELETE FROM pruned_renditions WHERE asset_id = ?")
            .bind(id.as_str())
            .execute(&mut *transaction)
            .await?;
        let result = sqlx::query("UPDATE assets SET purged_at = ? WHERE id = ?")
            .bind(now)
            .bind(id.as_str())
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(result.rows_affected() > 0)
    }

    /// How many assets are in the trash, for paging.
    pub async fn trashed_count(&self) -> Result<i64, StoreError> {
        Ok(
            sqlx::query("SELECT COUNT(*) FROM assets WHERE deleted_at IS NOT NULL")
                .fetch_one(&**self.pool.load())
                .await?
                .try_get::<i64, _>(0)?
                .max(0),
        )
    }

    /// Soft-deleted and purged assets, newest deletion first.
    ///
    /// A window rather than the whole trash: an admin who has deleted a few
    /// thousand assets over the years should still get a page that loads.
    pub async fn trashed_assets(
        &self,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<StoredAsset>, StoreError> {
        let rows = sqlx::query(
            "SELECT id, source_format, bytes, sha256, width, height, created_at,
                    original_name, kind, deleted_at, purged_at, pinned, consumer_data,
                    generation
             FROM assets WHERE deleted_at IS NOT NULL
             ORDER BY deleted_at DESC, id ASC
             LIMIT ? OFFSET ?",
        )
        .bind(limit)
        .bind(offset)
        .fetch_all(&**self.pool.load())
        .await?;

        let mut assets = Vec::with_capacity(rows.len());
        for row in rows {
            let raw_id = row.try_get::<String, _>("id")?;
            let Ok(id) = AssetId::parse(&raw_id) else {
                tracing::error!("stored asset id is not a valid identifier: {raw_id}");
                continue;
            };
            let Some(asset) = asset_from_row(&row, id)? else {
                continue;
            };
            assets.push(StoredAsset {
                asset,
                renditions: Vec::new(),
            });
        }

        Ok(assets)
    }

    /// Move a deletion into the past so retention can be exercised without waiting.
    #[cfg(test)]
    pub(crate) async fn backdate_deletion(&self, id: &AssetId, deleted_at: i64) {
        sqlx::query("UPDATE assets SET deleted_at = ? WHERE id = ?")
            .bind(deleted_at)
            .bind(id.as_str())
            .execute(&**self.pool.load())
            .await
            .expect("the asset row exists");
    }

    /// Record different bytes for one rendition file, so a test can stand in
    /// for an encoding that turned out to be bad.
    #[cfg(test)]
    pub(crate) async fn replace_rendition_bytes(
        &self,
        id: &AssetId,
        file_name: &str,
        bytes: u64,
        sha256: &str,
    ) {
        let result = sqlx::query(
            "UPDATE renditions SET bytes = ?, sha256 = ? WHERE asset_id = ? AND file_name = ?",
        )
        .bind(i64::try_from(bytes).unwrap())
        .bind(sha256)
        .bind(id.as_str())
        .bind(file_name)
        .execute(&**self.pool.load())
        .await
        .expect("the rendition row can be updated");
        assert!(
            result.rows_affected() > 0,
            "no rendition is stored as {file_name}"
        );
    }
}

/// Decode an upload job row. A row that does not parse is corruption, not a
/// miss: a status poll must not read a damaged job as an unknown one.
impl Store {
    /// An asset's generation, state and every rendition row and tombstone,
    /// from one read transaction, so a prune plans against one snapshot.
    pub async fn prune_inventory(
        &self,
        id: &AssetId,
    ) -> Result<Option<PruneInventory>, StoreError> {
        let mut transaction = self.pool.load().begin().await?;
        let row = sqlx::query(
            "SELECT kind, source_format, deleted_at, purged_at, generation
             FROM assets WHERE id = ?",
        )
        .bind(id.as_str())
        .fetch_optional(&mut *transaction)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let kind = match row.try_get::<Option<String>, _>("kind")? {
            Some(value) => Kind::from_key(&value),
            None => row
                .try_get::<String, _>("source_format")
                .ok()
                .and_then(|value| SourceFormat::from_database(&value))
                .map(SourceFormat::kind),
        };
        let state = state_from(&row);
        let generation = stored_u32(&row, "generation")?;

        let current = sqlx::query(
            "SELECT max_width, width, format, bytes, file_name
             FROM renditions WHERE asset_id = ? ORDER BY max_width ASC, format ASC",
        )
        .bind(id.as_str())
        .fetch_all(&mut *transaction)
        .await?
        .iter()
        .map(|row| prune_row(row, generation))
        .collect::<Result<Vec<_>, _>>()?;
        let superseded = sqlx::query(
            "SELECT generation, max_width, width, format, bytes, file_name
             FROM superseded_renditions WHERE asset_id = ?
             ORDER BY generation ASC, max_width ASC, format ASC",
        )
        .bind(id.as_str())
        .fetch_all(&mut *transaction)
        .await?
        .iter()
        .map(|row| prune_row(row, stored_u32(row, "generation")?))
        .collect::<Result<Vec<_>, _>>()?;
        let pruned_generations = sqlx::query(
            "SELECT DISTINCT generation FROM pruned_renditions
             WHERE asset_id = ? ORDER BY generation ASC",
        )
        .bind(id.as_str())
        .fetch_all(&mut *transaction)
        .await?
        .iter()
        .map(|row| stored_u32(row, "generation"))
        .collect::<Result<Vec<_>, StoreError>>()?;
        transaction.commit().await?;

        Ok(Some(PruneInventory {
            kind,
            state,
            generation,
            current,
            superseded,
            pruned_generations,
        }))
    }

    /// Remove the planned rows and leave their tombstones, in one
    /// transaction, and answer with the planned files no remaining row of
    /// the asset names.
    ///
    /// The caller unlinks those files after this commits: a crash in between
    /// leaves files that only tombstones name, which startup removes, rather
    /// than rows whose files are gone. `None` means the asset is no longer
    /// live at `generation`, or a planned row is no longer there; nothing was
    /// changed.
    pub async fn prune_renditions(
        &self,
        id: &AssetId,
        generation: u32,
        rows: &[PruneKey],
        now: i64,
    ) -> Result<Option<Vec<String>>, StoreError> {
        let mut transaction = self.pool.load().begin_with("BEGIN IMMEDIATE").await?;
        let live = sqlx::query(
            "SELECT 1 FROM assets
             WHERE id = ? AND generation = ? AND deleted_at IS NULL AND purged_at IS NULL",
        )
        .bind(id.as_str())
        .bind(i64::from(generation))
        .fetch_optional(&mut *transaction)
        .await?;
        if live.is_none() {
            return Ok(None);
        }

        for row in rows {
            let deleted = if row.generation == generation {
                sqlx::query(
                    "DELETE FROM renditions WHERE asset_id = ? AND max_width = ? AND format = ?",
                )
                .bind(id.as_str())
                .bind(i64::from(row.max_width))
                .bind(&row.format)
                .execute(&mut *transaction)
                .await?
            } else {
                sqlx::query(
                    "DELETE FROM superseded_renditions
                     WHERE asset_id = ? AND generation = ? AND max_width = ? AND format = ?",
                )
                .bind(id.as_str())
                .bind(i64::from(row.generation))
                .bind(i64::from(row.max_width))
                .bind(&row.format)
                .execute(&mut *transaction)
                .await?
            };
            if deleted.rows_affected() == 0 {
                return Ok(None);
            }
            // A format pruned again after it was configured and generated
            // once more keeps one tombstone, with the latest time and file.
            sqlx::query(
                "INSERT INTO pruned_renditions
                    (asset_id, generation, max_width, width, format, file_name, pruned_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT (asset_id, generation, max_width, format)
                 DO UPDATE SET width = excluded.width, file_name = excluded.file_name,
                    pruned_at = excluded.pruned_at",
            )
            .bind(id.as_str())
            .bind(i64::from(row.generation))
            .bind(i64::from(row.max_width))
            .bind(i64::from(row.width))
            .bind(&row.format)
            .bind(&row.file_name)
            .bind(now)
            .execute(&mut *transaction)
            .await?;
        }

        // Profiles that share an actual width share its files, so a file is
        // only free once no remaining row of the asset names it.
        let referenced: std::collections::HashSet<String> = sqlx::query(&format!(
            "SELECT {RENDITION_FILE_NAME} AS name FROM renditions WHERE asset_id = ?
             UNION SELECT file_name AS name FROM superseded_renditions WHERE asset_id = ?"
        ))
        .bind(id.as_str())
        .bind(id.as_str())
        .fetch_all(&mut *transaction)
        .await?
        .iter()
        .map(|row| row.try_get::<String, _>("name"))
        .collect::<Result<_, _>>()?;
        transaction.commit().await?;

        let mut files: Vec<String> = rows
            .iter()
            .map(|row| row.file_name.clone())
            .filter(|name| !referenced.contains(name))
            .collect();
        files.sort_unstable();
        files.dedup();
        Ok(Some(files))
    }

    /// When a rendition of `generation` was last pruned, in any format.
    /// `None` if nothing there was pruned.
    pub async fn pruned_at(
        &self,
        id: &AssetId,
        generation: u32,
    ) -> Result<Option<i64>, StoreError> {
        let row = sqlx::query(
            "SELECT MAX(pruned_at) FROM pruned_renditions
             WHERE asset_id = ? AND generation = ?",
        )
        .bind(id.as_str())
        .bind(i64::from(generation))
        .fetch_one(&**self.pool.load())
        .await?;
        Ok(row.try_get::<Option<i64>, _>(0)?)
    }

    /// The tombstones of `format` in `generation`, one per pruned profile.
    pub async fn pruned_renditions(
        &self,
        id: &AssetId,
        generation: u32,
        format: RenditionFormat,
    ) -> Result<Vec<PrunedRendition>, StoreError> {
        sqlx::query(
            "SELECT max_width, width, pruned_at FROM pruned_renditions
             WHERE asset_id = ? AND generation = ? AND format = ?
             ORDER BY max_width ASC",
        )
        .bind(id.as_str())
        .bind(i64::from(generation))
        .bind(format.key())
        .fetch_all(&**self.pool.load())
        .await?
        .iter()
        .map(|row| {
            Ok(PrunedRendition {
                max_width: stored_u32(row, "max_width")?,
                width: stored_u32(row, "width")?,
                pruned_at: row.try_get("pruned_at")?,
            })
        })
        .collect()
    }

    /// The superseded generations whose rows are still stored, ascending.
    pub async fn superseded_generations(&self, id: &AssetId) -> Result<Vec<u32>, StoreError> {
        sqlx::query(
            "SELECT DISTINCT generation FROM superseded_renditions
             WHERE asset_id = ? ORDER BY generation ASC",
        )
        .bind(id.as_str())
        .fetch_all(&**self.pool.load())
        .await?
        .iter()
        .map(|row| stored_u32(row, "generation"))
        .collect()
    }

    /// Files a tombstone names that no rendition row of its asset names any
    /// more, for every asset that still has storage: what a prune that was
    /// interrupted between its commit and its unlinks left behind.
    pub async fn unreferenced_pruned_files(&self) -> Result<Vec<(String, String)>, StoreError> {
        sqlx::query(&format!(
            "SELECT DISTINCT p.asset_id, p.file_name FROM pruned_renditions p
             JOIN assets a ON a.id = p.asset_id
             WHERE a.purged_at IS NULL
               AND NOT EXISTS (SELECT 1 FROM renditions
                   WHERE asset_id = p.asset_id AND {RENDITION_FILE_NAME} = p.file_name)
               AND NOT EXISTS (SELECT 1 FROM superseded_renditions
                   WHERE asset_id = p.asset_id AND file_name = p.file_name)
             ORDER BY p.asset_id, p.file_name"
        ))
        .fetch_all(&**self.pool.load())
        .await?
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect()
    }

    /// Persist a prune job and one pending item per selected asset, in one
    /// transaction, so a job is never half-created.
    pub async fn create_prune_job(&self, job: &NewPruneJob<'_>) -> Result<(), StoreError> {
        let mut transaction = self.pool.load().begin().await?;
        sqlx::query(
            "INSERT INTO prune_jobs
                (id, created_at, updated_at, state, kind, generations, rendition_formats,
                 prune_unconfigured_formats)
             VALUES (?, ?, ?, 'queued', ?, ?, ?, ?)",
        )
        .bind(job.id)
        .bind(job.created_at)
        .bind(job.created_at)
        .bind(job.kind.key())
        .bind(job.generations)
        .bind(job.rendition_formats)
        .bind(job.prune_unconfigured_formats)
        .execute(&mut *transaction)
        .await?;
        for (position, asset_id) in job.items.iter().enumerate() {
            sqlx::query(
                "INSERT INTO prune_job_items (job_id, position, id, outcome)
                 VALUES (?, ?, ?, 'pending')",
            )
            .bind(job.id)
            .bind(i64::try_from(position).unwrap_or(i64::MAX))
            .bind(asset_id.as_str())
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    /// Persist the configured formats for a legacy prune job the first time
    /// it resumes, so a later restart or settings change keeps the snapshot.
    pub async fn set_prune_job_rendition_formats(
        &self,
        id: &str,
        rendition_formats: &str,
    ) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE prune_jobs SET rendition_formats = ?
             WHERE id = ? AND rendition_formats IS NULL",
        )
        .bind(rendition_formats)
        .bind(id)
        .execute(&**self.pool.load())
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// A prune job and its items in selection order, or `None` if Atlas has
    /// never heard of the id.
    pub async fn prune_job(
        &self,
        id: &str,
    ) -> Result<Option<(PruneJobRow, Vec<PruneJobItemRow>)>, StoreError> {
        let row = sqlx::query(
            "SELECT id, created_at, updated_at, state, kind, error_code, error, generations,
                    rendition_formats, prune_unconfigured_formats
             FROM prune_jobs WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&**self.pool.load())
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let state = row.try_get::<String, _>("state")?;
        let kind = row.try_get::<String, _>("kind")?;
        let job = PruneJobRow {
            id: row.try_get("id")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
            state: JobState::from_key(&state).ok_or_else(|| {
                StoreError::Corrupt(format!("prune job has unknown state {state:?}"))
            })?,
            kind: Kind::from_key(&kind).ok_or_else(|| {
                StoreError::Corrupt(format!("prune job has unknown kind {kind:?}"))
            })?,
            error_code: row.try_get("error_code")?,
            error: row.try_get("error")?,
            generations: row.try_get("generations")?,
            rendition_formats: row.try_get("rendition_formats")?,
            prune_unconfigured_formats: row.try_get("prune_unconfigured_formats")?,
        };
        let items = sqlx::query(
            "SELECT position, id, outcome, result
             FROM prune_job_items WHERE job_id = ? ORDER BY position ASC",
        )
        .bind(id)
        .fetch_all(&**self.pool.load())
        .await?
        .iter()
        .map(|row| {
            Ok(PruneJobItemRow {
                position: row.try_get("position")?,
                id: row.try_get("id")?,
                outcome: row.try_get("outcome")?,
                result: row.try_get("result")?,
            })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;
        Ok(Some((job, items)))
    }

    /// Prune jobs a restarted process picks up again.
    pub async fn resumable_prune_jobs(&self) -> Result<Vec<String>, StoreError> {
        sqlx::query(
            "SELECT id FROM prune_jobs
             WHERE state IN ('queued', 'running') ORDER BY created_at ASC",
        )
        .fetch_all(&**self.pool.load())
        .await?
        .into_iter()
        .map(|row| row.try_get::<String, _>("id").map_err(StoreError::Database))
        .collect()
    }

    /// Claim a prune job; zero rows means it is terminal or gone.
    pub async fn mark_prune_job_running(
        &self,
        id: &str,
        updated_at: i64,
    ) -> Result<u64, StoreError> {
        let result = sqlx::query(
            "UPDATE prune_jobs SET state = 'running', updated_at = ?
             WHERE id = ? AND state IN ('queued', 'running')",
        )
        .bind(updated_at)
        .bind(id)
        .execute(&**self.pool.load())
        .await?;
        Ok(result.rows_affected())
    }

    /// Whether a prune job may still process items.
    pub async fn prune_job_active(&self, id: &str) -> Result<bool, StoreError> {
        let active: i64 = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM prune_jobs
                           WHERE id = ? AND state IN ('queued', 'running'))",
        )
        .bind(id)
        .fetch_one(&**self.pool.load())
        .await?;
        Ok(active != 0)
    }

    /// Record one item's outcome and result, and move the job's `updated_at`
    /// while the job is active. Returns `false` when the item was no longer
    /// pending. The write is deliberately not gated on the job's state: a
    /// prune that already deleted files must keep its record after a cancel,
    /// which only stops new items from starting.
    pub async fn update_prune_job_item(
        &self,
        job_id: &str,
        position: i64,
        updated_at: i64,
        outcome: &str,
        result: &str,
    ) -> Result<bool, StoreError> {
        let mut transaction = self.pool.load().begin().await?;
        let updated = sqlx::query(
            "UPDATE prune_job_items SET outcome = ?, result = ?
             WHERE job_id = ? AND position = ? AND outcome = 'pending'",
        )
        .bind(outcome)
        .bind(result)
        .bind(job_id)
        .bind(position)
        .execute(&mut *transaction)
        .await?;
        if updated.rows_affected() == 0 {
            transaction.commit().await?;
            return Ok(false);
        }
        sqlx::query(
            "UPDATE prune_jobs SET updated_at = ?
             WHERE id = ? AND state IN ('queued', 'running')",
        )
        .bind(updated_at)
        .bind(job_id)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(true)
    }

    /// Move a prune job to a terminal state, unless it already is in one.
    pub async fn finish_prune_job(
        &self,
        id: &str,
        updated_at: i64,
        state: JobState,
        error_code: Option<&str>,
        error: Option<&str>,
    ) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE prune_jobs SET state = ?, error_code = ?, error = ?, updated_at = ?
             WHERE id = ? AND state IN ('queued', 'running')",
        )
        .bind(state.key())
        .bind(error_code)
        .bind(error)
        .bind(updated_at)
        .bind(id)
        .execute(&**self.pool.load())
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Drop terminal prune jobs last touched before `before`, the same
    /// retention bargain as re-render jobs.
    pub async fn delete_old_prune_jobs(&self, before: i64) -> Result<usize, StoreError> {
        let result = sqlx::query(
            "DELETE FROM prune_jobs
             WHERE state IN ('completed', 'failed', 'cancelled') AND updated_at < ?",
        )
        .bind(before)
        .execute(&**self.pool.load())
        .await?;
        Ok(result.rows_affected() as usize)
    }

    /// How many re-render jobs are still active.
    pub async fn active_re_render_job_count(&self) -> Result<usize, StoreError> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM re_render_jobs WHERE state IN ('queued', 'running')",
        )
        .fetch_one(&**self.pool.load())
        .await?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    /// How many prune jobs are still active.
    pub async fn active_prune_job_count(&self) -> Result<usize, StoreError> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM prune_jobs WHERE state IN ('queued', 'running')",
        )
        .fetch_one(&**self.pool.load())
        .await?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    /// One page of the unified job listing across every family.
    pub async fn list_jobs(
        &self,
        query: &JobListQuery,
    ) -> Result<(Vec<JobListRow>, i64), StoreError> {
        let kind = query.kind.map(JobKind::key);
        let state = query.state.map(JobState::key);
        let filter = "WHERE (? IS NULL OR kind = ?) AND (? IS NULL OR state = ?)";
        let total_sql = format!("SELECT COUNT(*) FROM ({JOB_UNION}) {filter}");
        let total: i64 = sqlx::query_scalar(&total_sql)
            .bind(kind)
            .bind(kind)
            .bind(state)
            .bind(state)
            .fetch_one(&**self.pool.load())
            .await?;
        let list_sql = format!(
            "SELECT kind, id, created_at, updated_at, state, error_code, error_message
             FROM ({JOB_UNION}) {filter}
             ORDER BY created_at DESC, id DESC
             LIMIT ? OFFSET ?"
        );
        let rows = sqlx::query(&list_sql)
            .bind(kind)
            .bind(kind)
            .bind(state)
            .bind(state)
            .bind(query.limit)
            .bind(query.offset)
            .fetch_all(&**self.pool.load())
            .await?;
        let jobs = rows
            .iter()
            .map(job_list_row_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        Ok((jobs, total))
    }

    /// One job by id across every family, for unified status and cancel.
    pub async fn job_by_id(&self, id: &str) -> Result<Option<JobListRow>, StoreError> {
        let sql = format!(
            "SELECT kind, id, created_at, updated_at, state, error_code, error_message
             FROM ({JOB_UNION})
             WHERE id = ?
             ORDER BY kind ASC
             LIMIT 1"
        );
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&**self.pool.load())
            .await?;
        row.as_ref().map(job_list_row_from_row).transpose()
    }

    /// Counts by kind and state across all job families, plus how many active
    /// jobs have not been updated since `before`.
    pub async fn job_summary(&self, before: i64) -> Result<JobSummary, StoreError> {
        let sql = format!(
            "SELECT kind, state, COUNT(*) AS count
             FROM ({JOB_UNION})
             GROUP BY kind, state"
        );
        let rows = sqlx::query(&sql).fetch_all(&**self.pool.load()).await?;
        let mut summary = JobSummary::default();
        for row in rows {
            let kind: String = row.try_get("kind")?;
            let state: String = row.try_get("state")?;
            let count: i64 = row.try_get("count")?;
            let kind = JobKind::from_key(&kind)
                .ok_or_else(|| StoreError::Corrupt(format!("job has unknown kind {kind:?}")))?;
            let state = JobState::from_key(&state)
                .ok_or_else(|| StoreError::Corrupt(format!("job has unknown state {state:?}")))?;
            let counts = match kind {
                JobKind::Upload => &mut summary.upload,
                JobKind::ReRender => &mut summary.re_render,
                JobKind::Prune => &mut summary.prune,
            };
            counts.add(state, count);
        }
        let stale_sql = format!(
            "SELECT COUNT(*) FROM ({JOB_UNION})
             WHERE state IN ('queued', 'running') AND updated_at < ?"
        );
        summary.stale = sqlx::query_scalar(&stale_sql)
            .bind(before)
            .fetch_one(&**self.pool.load())
            .await?;
        Ok(summary)
    }

    async fn cancel_job_in_table(
        &self,
        table: &str,
        id: &str,
        now: i64,
    ) -> Result<CancelJobOutcome, StoreError> {
        let mut transaction = self.pool.load().begin_with("BEGIN IMMEDIATE").await?;
        let update = format!(
            "UPDATE {table} SET state = 'cancelled', updated_at = ?
             WHERE id = ? AND state IN ('queued', 'running')"
        );
        let result = sqlx::query(&update)
            .bind(now)
            .bind(id)
            .execute(&mut *transaction)
            .await?;
        if result.rows_affected() == 1 {
            transaction.commit().await?;
            return Ok(CancelJobOutcome::Cancelled);
        }
        let current: Option<String> =
            sqlx::query_scalar(&format!("SELECT state FROM {table} WHERE id = ?"))
                .bind(id)
                .fetch_optional(&mut *transaction)
                .await?;
        transaction.commit().await?;
        let Some(current) = current else {
            return Ok(CancelJobOutcome::NotFound);
        };
        let state = JobState::from_key(&current)
            .ok_or_else(|| StoreError::Corrupt(format!("job has unknown state {current:?}")))?;
        Ok(match state {
            JobState::Cancelled => CancelJobOutcome::AlreadyCancelled,
            other => CancelJobOutcome::NotCancellable(other),
        })
    }

    pub async fn cancel_upload_job(
        &self,
        id: &str,
        now: i64,
    ) -> Result<CancelJobOutcome, StoreError> {
        self.cancel_job_in_table("upload_jobs", id, now).await
    }

    pub async fn cancel_re_render_job(
        &self,
        id: &str,
        now: i64,
    ) -> Result<CancelJobOutcome, StoreError> {
        self.cancel_job_in_table("re_render_jobs", id, now).await
    }

    pub async fn cancel_prune_job(
        &self,
        id: &str,
        now: i64,
    ) -> Result<CancelJobOutcome, StoreError> {
        self.cancel_job_in_table("prune_jobs", id, now).await
    }
}

/// A non-negative integer column that must fit a `u32`.
fn stored_u32(row: &sqlx::sqlite::SqliteRow, column: &str) -> Result<u32, StoreError> {
    let value: i64 = row.try_get(column)?;
    u32::try_from(value)
        .map_err(|_| StoreError::Corrupt(format!("{column} {value} is out of range")))
}

fn prune_row(row: &sqlx::sqlite::SqliteRow, generation: u32) -> Result<PruneRow, StoreError> {
    let format: String = row.try_get("format")?;
    let width = stored_u32(row, "width")?;
    let file_name = match row.try_get::<Option<String>, _>("file_name")? {
        Some(name) => Some(name),
        None => RenditionFormat::from_database(&format)
            .map(|known| format!("w{width}.{}", known.extension())),
    };
    Ok(PruneRow {
        generation,
        max_width: stored_u32(row, "max_width")?,
        width,
        bytes: row.try_get::<i64, _>("bytes")?.max(0) as u64,
        format,
        file_name,
    })
}

fn job_list_row_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<JobListRow, StoreError> {
    let kind: String = row.try_get("kind")?;
    let state: String = row.try_get("state")?;
    Ok(JobListRow {
        kind: JobKind::from_key(&kind)
            .ok_or_else(|| StoreError::Corrupt(format!("job has unknown kind {kind:?}")))?,
        id: row.try_get("id")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        state: JobState::from_key(&state)
            .ok_or_else(|| StoreError::Corrupt(format!("job has unknown state {state:?}")))?,
        error_code: row.try_get("error_code")?,
        error_message: row.try_get("error_message")?,
    })
}

fn upload_job_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<UploadJobRow, StoreError> {
    let id: String = row.try_get("id")?;
    let corrupt = |what: &str| StoreError::Corrupt(format!("upload job {id:?} has {what}"));
    let asset_id = AssetId::parse(&row.try_get::<String, _>("asset_id")?)
        .map_err(|_| corrupt("an invalid asset id"))?;
    let state = row.try_get::<String, _>("state")?;
    let state = JobState::from_key(&state).ok_or_else(|| corrupt("an unknown state"))?;
    let kind = row.try_get::<String, _>("kind")?;
    let kind = Kind::from_key(&kind).ok_or_else(|| corrupt("an unknown kind"))?;
    let source_format = SourceFormat::from_database(&row.try_get::<String, _>("source_format")?)
        .ok_or_else(|| corrupt("an unknown source format"))?;
    let result_id = row
        .try_get::<Option<String>, _>("result_id")?
        .map(|value| AssetId::parse(&value).map_err(|_| corrupt("an invalid result id")))
        .transpose()?;
    Ok(UploadJobRow {
        asset_id,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        state,
        kind,
        source_format,
        bytes: row.try_get::<i64, _>("bytes")?.max(0) as u64,
        sha256: row.try_get("sha256")?,
        original_name: row.try_get("original_name")?,
        result_id,
        deduplicated: row.try_get::<bool, _>("deduplicated")?,
        error_code: row.try_get("error_code")?,
        error_message: row.try_get("error_message")?,
        id,
    })
}

/// What a database snapshot says about itself, for a backup manifest or a
/// restore validation report.
#[derive(Clone, Debug)]
pub struct DatabaseInspection {
    /// The newest applied migration. A snapshot from a newer Atlas is refused.
    pub schema_version: i64,
    pub assets: i64,
    pub renditions: i64,
    pub superseded_renditions: i64,
    /// Ids the snapshot calls live, whose directories must be in `assets/`.
    pub live_asset_ids: Vec<String>,
    /// Ids in the trash whose bytes have not been purged, whose directories
    /// must be in `trash/`.
    pub trashed_asset_ids: Vec<String>,
}

/// The newest migration this build carries.
pub fn latest_schema_version() -> i64 {
    crate::MIGRATION_FILES
        .iter()
        .filter_map(|name| name.split('_').next()?.parse::<i64>().ok())
        .max()
        .unwrap_or(0)
}

impl Store {
    /// Take a consistent, compacted copy of the live database with `VACUUM
    /// INTO`. WAL mode means copying `atlas.sqlite3` would miss committed rows
    /// still in the `-wal` file; this is the only snapshot that is a cut.
    pub async fn snapshot_to(&self, path: &Path) -> Result<(), StoreError> {
        let escaped = path.to_string_lossy().replace('\'', "''");
        sqlx::query(&format!("VACUUM INTO '{escaped}'"))
            .execute(&**self.pool.load())
            .await?;
        Ok(())
    }

    /// Make a snapshot shallow: keep the assets but drop every rendition row.
    ///
    /// A shallow bundle carries only originals, so the restored database must
    /// not advertise renditions whose files were not copied. The original and
    /// its dimensions stay; the consumer can generate renditions again.
    pub async fn strip_renditions(path: &Path) -> Result<(), StoreError> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(false)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        let mut transaction = pool.begin().await?;
        sqlx::query("DELETE FROM renditions")
            .execute(&mut *transaction)
            .await?;
        sqlx::query("DELETE FROM superseded_renditions")
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        pool.close().await;
        Ok(())
    }

    /// Check and describe a database snapshot without touching the live store.
    ///
    /// Read-only on purpose: a restore upload is untrusted input, and opening
    /// it read-only means validation can never migrate or change it before an
    /// apply is asked for.
    pub async fn inspect_snapshot(path: &Path) -> Result<DatabaseInspection, StoreError> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .read_only(true)
            // `immutable` forbids SQLite from creating `-wal`/`-shm` beside
            // an untrusted upload, so validation cannot change the file it is
            // inspecting.
            .immutable(true)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        let store = Self {
            pool: Arc::new(ArcSwap::from_pointee(pool)),
        };
        store.check_integrity().await?;

        let schema_version: i64 =
            sqlx::query("SELECT COALESCE(MAX(version), 0) FROM _sqlx_migrations")
                .fetch_one(&**store.pool.load())
                .await?
                .try_get(0)?;
        let assets: i64 = sqlx::query("SELECT COUNT(*) FROM assets")
            .fetch_one(&**store.pool.load())
            .await?
            .try_get(0)?;
        let renditions: i64 = sqlx::query("SELECT COUNT(*) FROM renditions")
            .fetch_one(&**store.pool.load())
            .await?
            .try_get(0)?;
        let superseded_renditions: i64 = sqlx::query("SELECT COUNT(*) FROM superseded_renditions")
            .fetch_one(&**store.pool.load())
            .await?
            .try_get(0)?;
        let rows = sqlx::query("SELECT id FROM assets WHERE deleted_at IS NULL ORDER BY id")
            .fetch_all(&**store.pool.load())
            .await?;
        let live_asset_ids = rows
            .into_iter()
            .map(|row| row.try_get::<String, _>(0).map_err(StoreError::Database))
            .collect::<Result<Vec<_>, _>>()?;
        let rows = sqlx::query(
            "SELECT id FROM assets
             WHERE deleted_at IS NOT NULL AND purged_at IS NULL ORDER BY id",
        )
        .fetch_all(&**store.pool.load())
        .await?;
        let trashed_asset_ids = rows
            .into_iter()
            .map(|row| row.try_get::<String, _>(0).map_err(StoreError::Database))
            .collect::<Result<Vec<_>, _>>()?;

        Ok(DatabaseInspection {
            schema_version,
            assets,
            renditions,
            superseded_renditions,
            live_asset_ids,
            trashed_asset_ids,
        })
    }
}

/// Build an `AssetRecord` from a row that selected the asset columns.
///
/// `None` means the row cannot be trusted: an unknown format or an identifier
/// that is not an asset id. Kind is read from the column and, for a row written
/// before that column existed, derived from the format the row already had.
fn asset_from_row(
    row: &sqlx::sqlite::SqliteRow,
    id: AssetId,
) -> Result<Option<AssetRecord>, StoreError> {
    let Some(source_format) = row
        .try_get::<String, _>("source_format")
        .ok()
        .and_then(|value| SourceFormat::from_database(&value))
    else {
        tracing::error!(asset = %id, "stored asset has an unknown source format");
        return Ok(None);
    };

    let kind = match row.try_get::<Option<String>, _>("kind").ok().flatten() {
        Some(value) => match Kind::from_key(&value) {
            Some(kind) => Some(kind),
            None => {
                tracing::error!(asset = %id, kind = %value, "stored asset has an unknown kind");
                None
            }
        },
        None => {
            tracing::warn!(asset = %id, "stored asset has no kind; deriving it from its format");
            Some(source_format.kind())
        }
    };

    Ok(Some(AssetRecord {
        id,
        source_format,
        bytes: row.try_get::<i64, _>("bytes")?.max(0) as u64,
        sha256: row.try_get("sha256")?,
        width: row
            .try_get::<Option<i64>, _>("width")?
            .and_then(|value| u32::try_from(value).ok()),
        height: row
            .try_get::<Option<i64>, _>("height")?
            .and_then(|value| u32::try_from(value).ok()),
        created_at: row.try_get("created_at")?,
        original_name: row.try_get("original_name")?,
        kind,
        deleted_at: row.try_get("deleted_at")?,
        purged_at: row.try_get("purged_at")?,
        pinned: row.try_get::<bool, _>("pinned")?,
        consumer_data: row.try_get("consumer_data")?,
        generation: u32::try_from(row.try_get::<i64, _>("generation")?).unwrap_or(1),
    }))
}

/// The asset ID and the rendition it describes, or `None` for a row Atlas cannot
/// make sense of.
fn to_rendition(row: sqlx::sqlite::SqliteRow) -> Option<(String, RenditionRecord)> {
    let asset_id: String = row.try_get("asset_id").ok()?;
    let format = row
        .try_get::<String, _>("format")
        .ok()
        .and_then(|value| RenditionFormat::from_database(&value))?;
    let max_width = u32::try_from(row.try_get::<i64, _>("max_width").ok()?).ok()?;
    let width = u32::try_from(row.try_get::<i64, _>("width").ok()?).ok()?;
    let file_name = match row.try_get::<Option<String>, _>("file_name").ok().flatten() {
        Some(name) => name,
        None => {
            // A row written before renditions recorded their file name. The
            // backfill in migration 0003 covers the database as a whole; this
            // keeps one odd row from silently losing its rendition. Files have
            // always been named after the actual width.
            tracing::warn!(asset = %row.try_get::<String, _>("asset_id").unwrap_or_default(), max_width, "rendition row has no file name; using the legacy name");
            format!("w{width}.{}", format.extension())
        }
    };

    Some((
        asset_id,
        RenditionRecord {
            max_width,
            width,
            height: u32::try_from(row.try_get::<i64, _>("height").ok()?).ok()?,
            format,
            bytes: row.try_get::<i64, _>("bytes").ok()?.max(0) as u64,
            sha256: row.try_get("sha256").ok()?,
            file_name,
            frames: frames_from(&row),
        },
    ))
}

/// The frames a rendition row records: both columns, or neither.
///
/// A still rendition has neither. A row with only one of them, or with a
/// value no frame count can be, describes no animation Atlas wrote, so it is
/// read as a still rather than as an animation with an invented half.
fn frames_from(row: &sqlx::sqlite::SqliteRow) -> Option<Frames> {
    let count = row.try_get::<Option<i64>, _>("frame_count").ok()??;
    let duration_ms = row.try_get::<Option<i64>, _>("duration_ms").ok()??;
    Some(Frames {
        count: u32::try_from(count).ok()?,
        duration_ms: u64::try_from(duration_ms).ok()?,
    })
}

fn state_from(row: &sqlx::sqlite::SqliteRow) -> AssetState {
    if row
        .try_get::<Option<i64>, _>("purged_at")
        .ok()
        .flatten()
        .is_some()
    {
        AssetState::Purged
    } else if row
        .try_get::<Option<i64>, _>("deleted_at")
        .ok()
        .flatten()
        .is_some()
    {
        AssetState::Deleted
    } else {
        AssetState::Active
    }
}

#[cfg(test)]
mod tests {
    use sqlx::{Acquire, Row};

    use super::{
        InsertApiToken, InsertOutcome, JobState, NewPruneJob, PublishAsset, ReRenderJobOutcome,
        RevokeApiToken, Store, StoreError,
    };
    use crate::{
        MIGRATION_FILES,
        ident::{AssetId, DEFAULT_LENGTH},
        model::Kind,
        model::{AssetRecord, AssetState, Frames, RenditionFormat, RenditionRecord, SourceFormat},
    };

    fn record(id: &AssetId) -> AssetRecord {
        AssetRecord {
            id: id.clone(),
            source_format: SourceFormat::Jpeg,
            bytes: 1024,
            sha256: "abc123".to_owned(),
            width: Some(640),
            height: Some(480),
            created_at: 1_700_000_000,
            original_name: None,
            kind: Some(Kind::Image),
            deleted_at: None,
            purged_at: None,
            pinned: false,
            consumer_data: None,
            generation: 1,
        }
    }

    fn rendition() -> RenditionRecord {
        RenditionRecord {
            max_width: 320,
            width: 320,
            height: 240,
            format: RenditionFormat::Jpeg,
            bytes: 512,
            sha256: "def456".to_owned(),
            file_name: "w320.jpg".to_owned(),
            frames: None,
        }
    }

    async fn store_with_asset(directory: &std::path::Path) -> (Store, AssetId) {
        let store = Store::connect(&directory.join("atlas.sqlite3"))
            .await
            .unwrap();
        let id = AssetId::generate(DEFAULT_LENGTH).unwrap();
        let outcome = store
            .insert_asset(&record(&id), &[rendition()])
            .await
            .unwrap();
        assert!(matches!(outcome, InsertOutcome::Created));
        (store, id)
    }

    fn token_id(value: u64) -> String {
        format!("{value:032x}")
    }

    fn token_hash(value: u64) -> String {
        format!("{value:064x}")
    }

    async fn token_store(directory: &std::path::Path) -> Store {
        Store::connect(&directory.join("atlas.sqlite3"))
            .await
            .unwrap()
    }

    /// The environment secret is a first-start credential, not a recovery
    /// switch that a restart can use to bypass an expiry.
    #[tokio::test]
    async fn an_expired_environment_token_is_not_revived_on_restart() {
        let directory = tempfile::tempdir().unwrap();
        let store = token_store(directory.path()).await;
        let now = 1_700_000_000;
        let id = token_id(1);
        let token_hash = token_hash(1);

        assert!(
            store
                .seed_environment_token(&id, &token_hash, "environment", now)
                .await
                .unwrap()
        );
        sqlx::query("UPDATE api_tokens SET expires_at = ? WHERE id = ?")
            .bind(now - 1)
            .bind(&id)
            .execute(&**store.pool.load())
            .await
            .unwrap();
        assert_eq!(store.active_token_count(now).await.unwrap(), 0);

        assert!(
            !store
                .seed_environment_token(&id, &token_hash, "environment", now)
                .await
                .unwrap(),
            "a previously stored secret must stay expired"
        );
        let row = store
            .list_api_tokens()
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.id == id)
            .unwrap();
        assert_eq!(row.expires_at, Some(now - 1));
    }

    /// A revoked environment token is not resurrected when every other token
    /// has also become inactive.
    #[tokio::test]
    async fn a_revoked_environment_token_is_not_revived_on_restart() {
        let directory = tempfile::tempdir().unwrap();
        let store = token_store(directory.path()).await;
        let now = 1_700_000_000;
        let environment_id = token_id(2);
        let environment_hash = token_hash(2);
        let other_id = token_id(3);
        let other_hash = token_hash(3);

        assert!(
            store
                .seed_environment_token(&environment_id, &environment_hash, "environment", now)
                .await
                .unwrap()
        );
        assert_eq!(
            store
                .insert_api_token(&other_id, &other_hash, Some("runtime"), now, None, 10)
                .await
                .unwrap(),
            InsertApiToken::Created
        );
        assert_eq!(
            store.revoke_api_token(&environment_id, now).await.unwrap(),
            RevokeApiToken::Revoked
        );
        sqlx::query("UPDATE api_tokens SET expires_at = ? WHERE id = ?")
            .bind(now - 1)
            .bind(&other_id)
            .execute(&**store.pool.load())
            .await
            .unwrap();
        assert_eq!(store.active_token_count(now).await.unwrap(), 0);

        assert!(
            !store
                .seed_environment_token(&environment_id, &environment_hash, "environment", now)
                .await
                .unwrap(),
            "a revoked secret must not come back because the table is empty of active tokens"
        );
        let row = store
            .list_api_tokens()
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.id == environment_id)
            .unwrap();
        assert_eq!(row.revoked_at, Some(now));
    }

    /// The active-token bound is checked inside the same immediate transaction
    /// as the insert, so two concurrent creates cannot both pass the check.
    #[tokio::test]
    async fn the_active_token_limit_is_atomic() {
        let directory = tempfile::tempdir().unwrap();
        let store = token_store(directory.path()).await;
        let now = 1_700_000_000;

        let first_id = token_id(4);
        let first_hash = token_hash(4);
        let second_id = token_id(5);
        let second_hash = token_hash(5);
        let first = store.insert_api_token(&first_id, &first_hash, Some("first"), now, None, 1);
        let second = store.insert_api_token(&second_id, &second_hash, Some("second"), now, None, 1);
        let (first, second) = tokio::join!(first, second);
        let created = |result: InsertApiToken| u8::from(result == InsertApiToken::Created);
        assert_eq!(
            created(first.unwrap()) + created(second.unwrap()),
            1,
            "exactly one create may win under the limit"
        );
        assert_eq!(store.active_token_count(now).await.unwrap(), 1);
    }

    /// An expiring token cannot be created when no permanent token remains.
    #[tokio::test]
    async fn an_expiring_token_requires_a_permanent_anchor() {
        let directory = tempfile::tempdir().unwrap();
        let store = token_store(directory.path()).await;
        let now = 1_700_000_000;

        assert_eq!(
            store
                .insert_api_token(
                    &token_id(8),
                    &token_hash(8),
                    Some("expiring"),
                    now,
                    Some(now + 86_400),
                    10,
                )
                .await
                .unwrap(),
            InsertApiToken::PermanentRequired
        );
        assert_eq!(
            store
                .insert_api_token(
                    &token_id(9),
                    &token_hash(9),
                    Some("permanent"),
                    now,
                    None,
                    10,
                )
                .await
                .unwrap(),
            InsertApiToken::Created
        );
        assert_eq!(
            store
                .insert_api_token(
                    &token_id(10),
                    &token_hash(10),
                    Some("expiring"),
                    now,
                    Some(now + 86_400),
                    10,
                )
                .await
                .unwrap(),
            InsertApiToken::Created
        );
    }

    /// The last permanent token cannot be revoked while only expiring tokens
    /// would remain. The next step would be zero active tokens.
    #[tokio::test]
    async fn the_last_permanent_token_cannot_be_revoked_into_an_expiring_only_set() {
        let directory = tempfile::tempdir().unwrap();
        let store = token_store(directory.path()).await;
        let now = 1_700_000_000;
        let permanent_id = token_id(11);
        let expiring_id = token_id(12);

        assert_eq!(
            store
                .insert_api_token(
                    &permanent_id,
                    &token_hash(11),
                    Some("permanent"),
                    now,
                    None,
                    10
                )
                .await
                .unwrap(),
            InsertApiToken::Created
        );
        assert_eq!(
            store
                .insert_api_token(
                    &expiring_id,
                    &token_hash(12),
                    Some("expiring"),
                    now,
                    Some(now + 86_400),
                    10,
                )
                .await
                .unwrap(),
            InsertApiToken::Created
        );
        assert_eq!(
            store.revoke_api_token(&permanent_id, now).await.unwrap(),
            RevokeApiToken::LastPermanent
        );
        assert_eq!(
            store.revoke_api_token(&expiring_id, now).await.unwrap(),
            RevokeApiToken::Revoked
        );
    }

    // The list is a constant, so Clippy can prove this assertion true for the
    // current build; it is here to fail if `build.rs` ever embeds nothing.
    #[allow(clippy::const_is_empty)]
    #[test]
    fn every_migration_file_is_embedded_and_ordered() {
        assert!(!MIGRATION_FILES.is_empty());
        assert!(
            MIGRATION_FILES
                .iter()
                .all(|name| name.ends_with(".sql") && name.len() > 5),
            "{MIGRATION_FILES:?}"
        );
        let mut sorted = MIGRATION_FILES.to_vec();
        sorted.sort_unstable();
        assert_eq!(sorted, MIGRATION_FILES, "migrations are applied in order");
    }

    /// The publish is where a synchronous upload's dedup is decided: a live
    /// asset with the same bytes in the same collection wins, and nothing is
    /// inserted. A trashed one or one in the other collection does not.
    #[tokio::test]
    async fn publish_resolves_to_a_live_asset_with_the_same_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let (store, existing) = store_with_asset(directory.path()).await;

        let late = AssetId::generate(DEFAULT_LENGTH).unwrap();
        let outcome = store
            .publish_asset(&record(&late), &[rendition()])
            .await
            .unwrap();
        assert_eq!(outcome, PublishAsset::Deduplicated(existing.clone()));
        assert!(store.get_asset(&late).await.unwrap().is_none());

        let document = AssetId::generate(DEFAULT_LENGTH).unwrap();
        let mut document_record = record(&document);
        document_record.kind = Some(Kind::Document);
        let outcome = store.publish_asset(&document_record, &[]).await.unwrap();
        assert_eq!(outcome, PublishAsset::Created, "another collection");

        store.mark_deleted(&existing, 1_700_000_100).await.unwrap();
        let outcome = store
            .publish_asset(&record(&late), &[rendition()])
            .await
            .unwrap();
        assert_eq!(outcome, PublishAsset::Created, "a trashed asset");
        assert!(store.get_asset(&late).await.unwrap().is_some());

        let mut taken = record(&late);
        taken.sha256 = "other".to_owned();
        let outcome = store.publish_asset(&taken, &[]).await.unwrap();
        assert_eq!(outcome, PublishAsset::DuplicateId);
    }

    /// Busy and locked databases and pool timeouts pass; a full database or
    /// a constraint does not. The errors come from SQLite itself.
    #[tokio::test]
    async fn only_errors_that_pass_are_transient() {
        use sqlx::{
            ConnectOptions,
            sqlite::{SqliteConnectOptions, SqliteJournalMode},
        };

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("atlas.sqlite3");
        let (_store, id) = store_with_asset(directory.path()).await;
        let options = SqliteConnectOptions::new()
            .filename(&path)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(std::time::Duration::ZERO);
        let mut holder = options.connect().await.unwrap();
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut holder)
            .await
            .unwrap();
        let mut waiter = options.connect().await.unwrap();
        let busy = sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut waiter)
            .await
            .unwrap_err();
        assert_eq!(busy.as_database_error().unwrap().code().unwrap(), "5");
        assert!(StoreError::Database(busy).is_transient());
        sqlx::query("ROLLBACK").execute(&mut holder).await.unwrap();

        assert!(StoreError::Database(sqlx::Error::PoolTimedOut).is_transient());

        let mut full = SqliteConnectOptions::new()
            .in_memory(true)
            .connect()
            .await
            .unwrap();
        sqlx::query("CREATE TABLE t (b BLOB)")
            .execute(&mut full)
            .await
            .unwrap();
        sqlx::query("PRAGMA max_page_count = 2")
            .execute(&mut full)
            .await
            .unwrap();
        let error = sqlx::query("INSERT INTO t VALUES (zeroblob(100000))")
            .execute(&mut full)
            .await
            .unwrap_err();
        assert_eq!(error.as_database_error().unwrap().code().unwrap(), "13");
        let full = StoreError::Database(error);
        assert!(!full.is_transient());
        assert!(full.is_storage_full());
        assert_eq!(full.failure_class(), crate::error::FailureClass::Global);

        let duplicate = sqlx::query(
            "INSERT INTO assets (id, source_format, bytes, sha256, created_at)
             VALUES (?, 'jpeg', 1, 'x', 1)",
        )
        .bind(id.as_str())
        .execute(&mut waiter)
        .await
        .unwrap_err();
        assert_eq!(
            duplicate.as_database_error().unwrap().code().unwrap(),
            "1555"
        );
        let duplicate = StoreError::Database(duplicate);
        assert!(!duplicate.is_transient());
        assert_eq!(
            duplicate.failure_class(),
            crate::error::FailureClass::JobLocal
        );
    }

    #[test]
    fn sqlite_write_failure_codes_classify_global_and_transient() {
        use crate::error::FailureClass;

        for code in ["5", "6", "517", "261"] {
            assert_eq!(
                super::sqlite_failure_class(code),
                FailureClass::Transient,
                "{code}"
            );
        }
        for code in ["7", "8", "10", "11", "13", "14", "26", "1546"] {
            assert_eq!(
                super::sqlite_failure_class(code),
                FailureClass::Global,
                "{code}"
            );
        }
        for code in ["1", "19", "21", "1555"] {
            assert_eq!(
                super::sqlite_failure_class(code),
                FailureClass::JobLocal,
                "{code}"
            );
        }
    }

    #[tokio::test]
    async fn fresh_database_reports_no_integrity_problems() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("atlas.sqlite3"))
            .await
            .unwrap();
        assert!(store.foreign_key_violations().await.unwrap().is_empty());
        store.check_integrity().await.unwrap();
    }

    #[tokio::test]
    async fn orphaned_rows_are_reported_and_block_startup() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("atlas.sqlite3"))
            .await
            .unwrap();

        // Written with enforcement off: only a migration or a bug can do this.
        let mut connection = store.pool.load().acquire().await.unwrap();
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&mut *connection)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO renditions
                (asset_id, max_width, width, height, format, bytes, sha256)
             VALUES ('aaaaaaaaaaaaaaaaaa', 320, 320, 240, 'jpeg', 1, 'x')",
        )
        .execute(&mut *connection)
        .await
        .unwrap();

        let violations = store.foreign_key_violations().await.unwrap();
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].table, "renditions");
        assert!(matches!(
            store.check_integrity().await,
            Err(StoreError::ForeignKeys(_))
        ));
    }

    /// The 12-step rebuild from the SQLite documentation, and the procedure
    /// `migrations/README.md` documents for Atlas.
    ///
    /// A new table is created under a temporary name and swapped in, because
    /// `ALTER TABLE ... ADD COLUMN` cannot change a column's type or drop a
    /// constraint, and `DROP TABLE assets` would fire the `renditions`
    /// `ON DELETE CASCADE` if foreign keys were still enforced.
    async fn rebuild_assets_with_note_column(store: &Store, guard: bool) {
        let mut connection = store.pool.load().acquire().await.unwrap();
        if guard {
            // Outside the transaction: SQLite ignores the pragma inside one,
            // and the pragma applies to this connection only.
            sqlx::query("PRAGMA foreign_keys = OFF")
                .execute(&mut *connection)
                .await
                .unwrap();
        }

        let mut transaction = connection.begin().await.unwrap();
        sqlx::query(
            "CREATE TABLE assets_new (
                id TEXT PRIMARY KEY NOT NULL,
                source_format TEXT NOT NULL,
                bytes INTEGER NOT NULL,
                sha256 TEXT NOT NULL,
                width INTEGER,
                height INTEGER,
                created_at INTEGER NOT NULL,
                original_name TEXT,
                kind TEXT,
                deleted_at INTEGER,
                purged_at INTEGER,
                pinned INTEGER NOT NULL DEFAULT 0,
                note TEXT,
                consumer_data TEXT,
                generation INTEGER NOT NULL DEFAULT 1
            )",
        )
        .execute(&mut *transaction)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO assets_new (id, source_format, bytes, sha256, width, height,
                                     created_at, original_name, kind, deleted_at, purged_at, pinned,
                                     consumer_data, generation)
             SELECT id, source_format, bytes, sha256, width, height,
                    created_at, original_name, kind, deleted_at, purged_at, pinned,
                    consumer_data, generation
             FROM assets",
        )
        .execute(&mut *transaction)
        .await
        .unwrap();
        sqlx::query("DROP TABLE assets")
            .execute(&mut *transaction)
            .await
            .unwrap();
        sqlx::query("ALTER TABLE assets_new RENAME TO assets")
            .execute(&mut *transaction)
            .await
            .unwrap();
        transaction.commit().await.unwrap();

        if guard {
            sqlx::query("PRAGMA foreign_keys = ON")
                .execute(&mut *connection)
                .await
                .unwrap();
            sqlx::query("PRAGMA foreign_key_check")
                .execute(&mut *connection)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn guarded_table_rebuild_keeps_child_rows() {
        let directory = tempfile::tempdir().unwrap();
        let (store, id) = store_with_asset(directory.path()).await;
        // Superseded renditions hang off `assets` the same way.
        store
            .supersede_renditions(&id, 1, &[rendition()])
            .await
            .unwrap();
        rebuild_assets_with_note_column(&store, true).await;

        assert!(store.foreign_key_violations().await.unwrap().is_empty());
        let stored = store.get_asset(&id).await.unwrap().unwrap();
        assert_eq!(
            stored.renditions.len(),
            1,
            "renditions survived the rebuild"
        );
        assert_eq!(
            store.superseded_renditions(&id, 1).await.unwrap().len(),
            1,
            "superseded renditions survived the rebuild"
        );
        assert_eq!(stored.asset.sha256, "abc123");
    }

    #[tokio::test]
    async fn unguarded_table_rebuild_cascades_child_rows_away() {
        let directory = tempfile::tempdir().unwrap();
        let (store, id) = store_with_asset(directory.path()).await;

        // The same rebuild with enforcement left on: `DROP TABLE` fires
        // `ON DELETE CASCADE`, the parent comes back, and the database looks
        // self-consistent while the renditions are gone.
        rebuild_assets_with_note_column(&store, false).await;

        let violations = store.foreign_key_violations().await.unwrap();
        assert!(
            violations.is_empty(),
            "the cascade leaves nothing for the foreign key check to detect: {violations:?}"
        );
        assert!(
            store
                .get_asset(&id)
                .await
                .unwrap()
                .unwrap()
                .renditions
                .is_empty()
        );
    }

    #[tokio::test]
    async fn lifecycle_transitions_are_recorded() {
        let directory = tempfile::tempdir().unwrap();
        let (store, id) = store_with_asset(directory.path()).await;

        assert_eq!(
            store.get_asset(&id).await.unwrap().unwrap().asset.state(),
            AssetState::Active
        );

        assert!(store.mark_deleted(&id, 1_700_000_100).await.unwrap());
        assert!(
            !store.mark_deleted(&id, 1_700_000_200).await.unwrap(),
            "deleting twice is a no-op"
        );
        assert_eq!(
            store.get_asset(&id).await.unwrap().unwrap().asset.state(),
            AssetState::Deleted
        );

        assert!(store.set_pinned(&id, true).await.unwrap());
        assert!(store.get_asset(&id).await.unwrap().unwrap().asset.pinned);
        assert!(
            store
                .purge_candidates(1_700_000_500)
                .await
                .unwrap()
                .is_empty(),
            "a pinned asset is never a purge candidate"
        );

        assert!(store.mark_restored(&id).await.unwrap());
        assert_eq!(
            store.get_asset(&id).await.unwrap().unwrap().asset.state(),
            AssetState::Active
        );
        assert!(store.get_asset(&id).await.unwrap().unwrap().asset.pinned);
    }

    #[tokio::test]
    async fn hash_lookup_prefers_live_and_separates_collections() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("atlas.sqlite3"))
            .await
            .unwrap();
        let hash = "a".repeat(64);

        // An older trashed image and a newer live one with the same bytes.
        let trashed_image = AssetId::generate(DEFAULT_LENGTH).unwrap();
        let mut trashed = record(&trashed_image);
        trashed.sha256 = hash.clone();
        trashed.created_at = 1_700_000_000;
        store.insert_asset(&trashed, &[]).await.unwrap();
        store
            .mark_deleted(&trashed_image, 1_700_000_100)
            .await
            .unwrap();

        let live_image = AssetId::generate(DEFAULT_LENGTH).unwrap();
        let mut live = record(&live_image);
        live.sha256 = hash.clone();
        live.created_at = 1_700_000_200;
        store.insert_asset(&live, &[]).await.unwrap();

        // The same bytes as a document are a different answer.
        let document = AssetId::generate(DEFAULT_LENGTH).unwrap();
        let mut document_record = record(&document);
        document_record.sha256 = hash.clone();
        document_record.kind = Some(Kind::Document);
        store.insert_asset(&document_record, &[]).await.unwrap();

        let found = store
            .assets_by_sha256(std::slice::from_ref(&hash), None)
            .await
            .unwrap();
        assert!(found.unreadable.is_empty());
        let found = found.matches;
        assert_eq!(found.len(), 2, "one answer per collection");
        let image = found
            .iter()
            .find(|matched| matched.kind == Kind::Image)
            .unwrap();
        assert_eq!(
            image.id, live_image,
            "the live row beats the older trashed one"
        );
        assert_eq!(image.state, AssetState::Active);
        let document_match = found
            .iter()
            .find(|matched| matched.kind == Kind::Document)
            .unwrap();
        assert_eq!(document_match.id, document);

        let images_only = store
            .assets_by_sha256(std::slice::from_ref(&hash), Some(Kind::Image))
            .await
            .unwrap()
            .matches;
        assert_eq!(images_only.len(), 1);
        assert_eq!(images_only[0].kind, Kind::Image);

        assert!(
            store
                .assets_by_sha256(&["b".repeat(64)], None)
                .await
                .unwrap()
                .matches
                .is_empty(),
            "an unknown hash has no row"
        );
    }

    #[tokio::test]
    async fn the_hash_lookup_uses_the_composite_index() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("atlas.sqlite3"))
            .await
            .unwrap();

        let rows = sqlx::query(
            "EXPLAIN QUERY PLAN
             SELECT sha256, kind, id, deleted_at, purged_at FROM assets
             WHERE sha256 IN (?, ?)
             ORDER BY (deleted_at IS NULL AND purged_at IS NULL) DESC, created_at ASC",
        )
        .bind("a".repeat(64))
        .bind("b".repeat(64))
        .fetch_all(&**store.pool.load())
        .await
        .unwrap();
        let plan: Vec<String> = rows
            .iter()
            .map(|row| row.try_get::<String, _>("detail").unwrap())
            .collect();
        assert!(
            plan.iter()
                .any(|line| line.contains("assets_by_sha256_kind")),
            "the lookup must not grow into a table scan: {plan:?}"
        );
    }

    #[tokio::test]
    async fn the_composite_index_replaces_the_single_column_one() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("atlas.sqlite3"))
            .await
            .unwrap();

        let names: Vec<String> = sqlx::query(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = 'assets'",
        )
        .fetch_all(&**store.pool.load())
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get::<String, _>("name").unwrap())
        .collect();
        assert!(names.iter().any(|name| name == "assets_by_sha256_kind"));
        assert!(
            !names.iter().any(|name| name == "assets_by_sha256"),
            "the single-column index only duplicated the composite's leading column"
        );
    }

    async fn insert_corrupt_asset(store: &Store, id: &str, hash: &str, kind: Option<&str>) {
        sqlx::query(
            "INSERT INTO assets
                 (id, source_format, bytes, sha256, width, height, created_at, kind)
             VALUES (?, 'jpeg', 1, ?, 1, 1, 0, ?)",
        )
        .bind(id)
        .bind(hash)
        .bind(kind)
        .execute(&**store.pool.load())
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_matching_row_that_does_not_parse_is_reported_not_dropped() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("atlas.sqlite3"))
            .await
            .unwrap();

        let second = AssetId::generate(DEFAULT_LENGTH).unwrap();
        let third = AssetId::generate(DEFAULT_LENGTH).unwrap();
        let cases = [
            ("not-an-asset-id".to_owned(), "a".repeat(64), Some("image")),
            (second.to_string(), "b".repeat(64), Some("video")),
            (third.to_string(), "c".repeat(64), None),
        ];
        for (id, hash, kind) in cases {
            insert_corrupt_asset(&store, &id, &hash, kind).await;

            let lookup = store
                .assets_by_sha256(std::slice::from_ref(&hash), None)
                .await
                .expect("a bad row is reported, not fatal");
            assert!(lookup.matches.is_empty(), "{id:?} must not look present");
            assert_eq!(lookup.unreadable.len(), 1, "{id:?}");
            assert_eq!(lookup.unreadable[0].sha256, hash);
            assert!(!lookup.unreadable[0].detail.is_empty());
        }
    }

    #[tokio::test]
    async fn a_kind_filter_does_not_hide_an_unreadable_row() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("atlas.sqlite3"))
            .await
            .unwrap();

        // A NULL kind is invisible to `kind = ?` in SQL, so the filter has to
        // run after the row is read; otherwise this hash answers `missing`.
        let hash = "f".repeat(64);
        insert_corrupt_asset(&store, "not-an-asset-id", &hash, None).await;

        let lookup = store
            .assets_by_sha256(std::slice::from_ref(&hash), Some(Kind::Image))
            .await
            .unwrap();
        assert!(lookup.matches.is_empty());
        assert_eq!(lookup.unreadable.len(), 1, "not a miss");
        assert_eq!(lookup.unreadable[0].sha256, hash);
    }

    #[tokio::test]
    async fn an_unreadable_row_only_affects_the_collection_it_names() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("atlas.sqlite3"))
            .await
            .unwrap();

        // The kind parses, so this row belongs to documents and says nothing
        // about whether the same bytes are an image.
        let hash = "9".repeat(64);
        insert_corrupt_asset(&store, "not-an-asset-id", &hash, Some("document")).await;

        let images = store
            .assets_by_sha256(std::slice::from_ref(&hash), Some(Kind::Image))
            .await
            .unwrap();
        assert!(images.matches.is_empty());
        assert!(
            images.unreadable.is_empty(),
            "the image answer is well defined"
        );

        let documents = store
            .assets_by_sha256(std::slice::from_ref(&hash), Some(Kind::Document))
            .await
            .unwrap();
        assert!(documents.matches.is_empty());
        assert_eq!(documents.unreadable.len(), 1);

        // Without a filter the document answer is still part of the question.
        let all = store
            .assets_by_sha256(std::slice::from_ref(&hash), None)
            .await
            .unwrap();
        assert_eq!(all.unreadable.len(), 1);
    }

    #[tokio::test]
    async fn one_unreadable_hash_does_not_spoil_the_rest_of_the_batch() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("atlas.sqlite3"))
            .await
            .unwrap();

        let good_hash = "d".repeat(64);
        let mut good = record(&AssetId::generate(DEFAULT_LENGTH).unwrap());
        good.sha256 = good_hash.clone();
        store.insert_asset(&good, &[]).await.unwrap();

        let bad_hash = "e".repeat(64);
        insert_corrupt_asset(&store, "not-an-asset-id", &bad_hash, Some("image")).await;

        let lookup = store
            .assets_by_sha256(&[good_hash.clone(), bad_hash.clone()], None)
            .await
            .unwrap();
        assert_eq!(lookup.matches.len(), 1, "the readable hash still answers");
        assert_eq!(lookup.matches[0].sha256, good_hash);
        assert_eq!(lookup.unreadable.len(), 1);
        assert_eq!(lookup.unreadable[0].sha256, bad_hash);
    }

    #[tokio::test]
    async fn purge_keeps_a_tombstone_without_rendition_metadata() {
        let directory = tempfile::tempdir().unwrap();
        let (store, id) = store_with_asset(directory.path()).await;

        store.mark_deleted(&id, 1_700_000_100).await.unwrap();
        assert_eq!(
            store.purge_candidates(1_700_000_500).await.unwrap(),
            [id.to_string()]
        );
        assert!(
            store
                .purge_candidates(1_700_000_050)
                .await
                .unwrap()
                .is_empty(),
            "assets inside the retention window are kept"
        );

        assert!(store.mark_purged(&id, 1_700_000_600).await.unwrap());
        let stored = store.get_asset(&id).await.unwrap().unwrap();
        assert_eq!(stored.asset.state(), AssetState::Purged);
        assert!(stored.renditions.is_empty(), "purge drops rendition rows");
        assert_eq!(stored.asset.deleted_at, Some(1_700_000_100));
        assert!(store.foreign_key_violations().await.unwrap().is_empty());
        assert!(store.purge_candidates(i64::MAX).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn renditions_record_the_name_of_the_file_they_were_written_to() {
        let directory = tempfile::tempdir().unwrap();
        let (store, id) = store_with_asset(directory.path()).await;
        let stored = store.get_asset(&id).await.unwrap().unwrap();
        assert_eq!(stored.renditions.len(), 1);
        assert_eq!(stored.renditions[0].file_name, "w320.jpg");
    }

    #[tokio::test]
    async fn a_rendition_without_a_file_name_still_resolves() {
        let directory = tempfile::tempdir().unwrap();
        let (store, id) = store_with_asset(directory.path()).await;
        sqlx::query("UPDATE renditions SET file_name = NULL WHERE asset_id = ?")
            .bind(id.as_str())
            .execute(&**store.pool.load())
            .await
            .unwrap();

        let stored = store.get_asset(&id).await.unwrap().unwrap();
        assert_eq!(
            stored.renditions[0].file_name, "w320.jpg",
            "a row the backfill missed keeps the legacy name instead of vanishing"
        );

        store
            .supersede_renditions(&id, 1, &[])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            store.superseded_renditions(&id, 1).await.unwrap()[0].file_name,
            "w320.jpg",
            "a superseded row keeps the name it was served under"
        );
    }

    /// An animated rendition's frames are facts of its bytes. They come back
    /// as they were written, and a re-encode carries them into the
    /// generation it supersedes, because that generation's URLs still serve
    /// those bytes.
    #[tokio::test]
    async fn frames_survive_a_read_and_a_supersede() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("atlas.sqlite3"))
            .await
            .unwrap();
        let id = AssetId::generate(DEFAULT_LENGTH).unwrap();
        let frames = Frames {
            count: 24,
            duration_ms: 2_400,
        };
        let animated = RenditionRecord {
            format: RenditionFormat::Webp,
            file_name: "w320.webp".to_owned(),
            frames: Some(frames),
            ..rendition()
        };
        store
            .insert_asset(&record(&id), &[rendition(), animated])
            .await
            .unwrap();

        let stored = store.get_asset(&id).await.unwrap().unwrap();
        let read = |renditions: &[RenditionRecord], format| {
            renditions
                .iter()
                .find(|rendition| rendition.format == format)
                .unwrap()
                .frames
        };
        assert_eq!(
            read(&stored.renditions, RenditionFormat::Webp),
            Some(frames)
        );
        assert_eq!(
            read(&stored.renditions, RenditionFormat::Jpeg),
            None,
            "a still rendition has no frames"
        );

        store
            .supersede_renditions(&id, 1, &[])
            .await
            .unwrap()
            .unwrap();
        let superseded = store.superseded_renditions(&id, 1).await.unwrap();
        assert_eq!(read(&superseded, RenditionFormat::Webp), Some(frames));
        assert_eq!(read(&superseded, RenditionFormat::Jpeg), None);
    }

    #[tokio::test]
    async fn superseding_keeps_a_row_this_build_cannot_read() {
        let directory = tempfile::tempdir().unwrap();
        let (store, id) = store_with_asset(directory.path()).await;
        sqlx::query(
            "INSERT INTO renditions
                (asset_id, max_width, width, height, format, bytes, sha256, file_name)
             VALUES (?, 320, 320, 240, 'jxl2', 7, 'abc', 'w320.jxl2')",
        )
        .bind(id.as_str())
        .execute(&**store.pool.load())
        .await
        .unwrap();

        store
            .supersede_renditions(&id, 1, &[])
            .await
            .unwrap()
            .unwrap();
        let formats: Vec<String> = sqlx::query_scalar(
            "SELECT format FROM superseded_renditions
             WHERE asset_id = ? AND generation = 1 ORDER BY format",
        )
        .bind(id.as_str())
        .fetch_all(&**store.pool.load())
        .await
        .unwrap();
        assert_eq!(
            formats,
            ["jpeg", "jxl2"],
            "a format a newer Atlas wrote moves with the rest instead of vanishing"
        );
    }

    #[tokio::test]
    async fn trash_listing_reports_deleted_and_purged_assets() {
        let directory = tempfile::tempdir().unwrap();
        let (store, deleted) = store_with_asset(directory.path()).await;
        let purged = AssetId::generate(DEFAULT_LENGTH).unwrap();
        store.insert_asset(&record(&purged), &[]).await.unwrap();
        store.mark_deleted(&deleted, 1_700_000_100).await.unwrap();
        store.mark_deleted(&purged, 1_700_000_200).await.unwrap();
        store.mark_purged(&purged, 1_700_000_300).await.unwrap();

        let trashed = store.trashed_assets(200, 0).await.unwrap();
        assert_eq!(store.trashed_count().await.unwrap(), 2);
        assert_eq!(trashed.len(), 2);
        assert_eq!(trashed[0].asset.id, purged, "newest deletion first");
        assert_eq!(trashed[0].asset.state(), AssetState::Purged);
        assert_eq!(trashed[1].asset.id, deleted);
    }

    /// A re-encode moves the current rows aside under their generation, so
    /// the URLs that name it keep resolving to the same files.
    #[tokio::test]
    async fn a_new_generation_keeps_the_rows_it_replaces() {
        let directory = tempfile::tempdir().unwrap();
        let (store, id) = store_with_asset(directory.path()).await;
        let mut next = rendition();
        next.sha256 = "0a1b2c".to_owned();
        next.file_name = "w320-g2.jpg".to_owned();

        assert_eq!(
            store
                .supersede_renditions(&id, 1, std::slice::from_ref(&next))
                .await
                .unwrap(),
            Some(2)
        );
        let stored = store.get_asset(&id).await.unwrap().unwrap();
        assert_eq!(stored.asset.generation, 2);
        assert_eq!(stored.renditions.len(), 1);
        assert_eq!(stored.renditions[0].file_name, "w320-g2.jpg");

        let first = store.superseded_renditions(&id, 1).await.unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].file_name, "w320.jpg");
        assert_eq!(first[0].sha256, "def456");
        assert!(
            store
                .superseded_renditions(&id, 2)
                .await
                .unwrap()
                .is_empty()
        );

        // A re-encode that started from a generation the asset has left
        // changes nothing.
        assert_eq!(
            store
                .supersede_renditions(&id, 1, std::slice::from_ref(&next))
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            store
                .get_asset(&id)
                .await
                .unwrap()
                .unwrap()
                .asset
                .generation,
            2
        );

        // A tombstone advertises no generation's bytes.
        store.mark_deleted(&id, 1_700_000_100).await.unwrap();
        store.mark_purged(&id, 1_700_000_200).await.unwrap();
        assert!(
            store
                .superseded_renditions(&id, 1)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(store.foreign_key_violations().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn live_images_are_walked_in_pages_with_a_count_of_what_is_left() {
        let directory = tempfile::tempdir().unwrap();
        let (store, first) = store_with_asset(directory.path()).await;
        let mut ids = vec![first];
        for _ in 0..2 {
            let id = AssetId::generate(DEFAULT_LENGTH).unwrap();
            store.insert_asset(&record(&id), &[]).await.unwrap();
            ids.push(id);
        }
        let trashed = AssetId::generate(DEFAULT_LENGTH).unwrap();
        store.insert_asset(&record(&trashed), &[]).await.unwrap();
        store.mark_deleted(&trashed, 1_700_000_100).await.unwrap();
        ids.sort_by(|left, right| left.as_str().cmp(right.as_str()));

        let (page, remaining) = store.live_assets_after(Kind::Image, None, 2).await.unwrap();
        assert_eq!(page, ids[..2]);
        assert_eq!(remaining, 1);
        let (page, remaining) = store
            .live_assets_after(Kind::Image, Some(&ids[1]), 2)
            .await
            .unwrap();
        assert_eq!(page, ids[2..]);
        assert_eq!(remaining, 0);
    }

    #[tokio::test]
    async fn live_image_walk_fails_on_an_unparseable_stored_id() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("atlas.sqlite3"))
            .await
            .unwrap();
        let id = AssetId::generate(DEFAULT_LENGTH).unwrap();
        store.insert_asset(&record(&id), &[]).await.unwrap();
        sqlx::query("UPDATE assets SET id = 'bad-id' WHERE id = ?")
            .bind(id.as_str())
            .execute(&**store.pool.load())
            .await
            .unwrap();

        let error = store
            .live_assets_after(Kind::Image, None, 10)
            .await
            .unwrap_err();
        assert!(matches!(error, StoreError::Corrupt(_)));
        assert!(error.to_string().contains("bad-id"));
    }

    #[tokio::test]
    async fn re_render_jobs_track_items_and_prune_only_terminal_jobs() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("atlas.sqlite3"))
            .await
            .unwrap();
        let first = AssetId::generate(DEFAULT_LENGTH).unwrap();
        let second = AssetId::generate(DEFAULT_LENGTH).unwrap();

        store
            .create_re_render_job(
                "jobone",
                1_000,
                Kind::Image,
                &[(first.clone(), Some(2)), (second.clone(), None)],
            )
            .await
            .unwrap();
        let (job, items) = store.re_render_job("jobone").await.unwrap().unwrap();
        assert_eq!(job.state, JobState::Queued);
        assert_eq!(job.created_at, 1_000);
        assert!(job.error.is_none());
        assert!(job.error_code.is_none());
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, first.to_string());
        assert_eq!(items[0].expect_generation, Some(2));
        assert_eq!(items[0].outcome, ReRenderJobOutcome::Pending);
        assert_eq!(items[1].id, second.to_string());
        assert_eq!(items[1].expect_generation, None);

        // A claim moves queued jobs forward, and running jobs stay
        // claimable — that second case is what a restarted process does.
        assert_eq!(
            store
                .mark_re_render_job_running("jobone", 1_001)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .mark_re_render_job_running("jobone", 1_002)
                .await
                .unwrap(),
            1
        );
        let (job, _) = store.re_render_job("jobone").await.unwrap().unwrap();
        assert_eq!(job.state, JobState::Running);

        store
            .update_re_render_job_item(
                "jobone",
                0,
                1_003,
                ReRenderJobOutcome::ReEncoded,
                Some(3),
                None,
                None,
            )
            .await
            .unwrap();
        store
            .update_re_render_job_item(
                "jobone",
                1,
                1_004,
                ReRenderJobOutcome::Failed,
                None,
                Some("asset_not_found"),
                Some("The asset was not found."),
            )
            .await
            .unwrap();
        let (job, items) = store.re_render_job("jobone").await.unwrap().unwrap();
        assert_eq!(job.updated_at, 1_004, "the item write moves updated_at");
        assert_eq!(items[0].outcome, ReRenderJobOutcome::ReEncoded);
        assert_eq!(items[0].generation, Some(3));
        assert_eq!(items[1].outcome, ReRenderJobOutcome::Failed);
        assert_eq!(items[1].generation, None);
        assert_eq!(items[1].error_code.as_deref(), Some("asset_not_found"));

        assert!(
            store
                .finish_re_render_job("jobone", 1_005, JobState::Completed, None, None)
                .await
                .unwrap()
        );
        // Terminal jobs are not resumable, and a late writer cannot move
        // one: the WHERE guard makes finish idempotent in spirit.
        assert!(store.resumable_re_render_jobs().await.unwrap().is_empty());
        assert!(
            !store
                .finish_re_render_job(
                    "jobone",
                    1_006,
                    JobState::Failed,
                    Some("internal_error"),
                    Some("late"),
                )
                .await
                .unwrap()
        );
        let (job, _) = store.re_render_job("jobone").await.unwrap().unwrap();
        assert_eq!(job.state, JobState::Completed);
        assert!(job.error.is_none());
        assert!(job.error_code.is_none());

        // Pruning removes terminal jobs past the cutoff — and only those.
        // A queued job with old timestamps must survive: it has not run.
        store
            .create_re_render_job("jobtwo", 100, Kind::Image, &[(first, None)])
            .await
            .unwrap();
        sqlx::query("UPDATE re_render_jobs SET updated_at = 500 WHERE id = 'jobone'")
            .execute(&**store.pool.load())
            .await
            .unwrap();
        assert_eq!(store.prune_re_render_jobs(600).await.unwrap(), 1);
        assert!(store.re_render_job("jobone").await.unwrap().is_none());
        assert!(store.re_render_job("jobtwo").await.unwrap().is_some());
        assert_eq!(
            store.resumable_re_render_jobs().await.unwrap(),
            vec!["jobtwo".to_string()]
        );
        // The pruned job's items went with it through the cascade.
        let orphans: i64 =
            sqlx::query("SELECT COUNT(*) FROM re_render_job_items WHERE job_id = 'jobone'")
                .fetch_one(&**store.pool.load())
                .await
                .unwrap()
                .try_get(0)
                .unwrap();
        assert_eq!(orphans, 0);
    }

    #[tokio::test]
    async fn a_cancelled_job_still_records_an_item_already_in_flight() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("atlas.sqlite3"))
            .await
            .unwrap();
        let asset = AssetId::generate(DEFAULT_LENGTH).unwrap();

        store
            .create_re_render_job(
                "rerender",
                1_000,
                Kind::Image,
                &[(asset.clone(), None), (asset.clone(), None)],
            )
            .await
            .unwrap();
        store.cancel_re_render_job("rerender", 1_010).await.unwrap();
        assert!(!store.re_render_job_active("rerender").await.unwrap());
        assert!(
            store
                .update_re_render_job_item(
                    "rerender",
                    0,
                    1_011,
                    ReRenderJobOutcome::ReEncoded,
                    Some(2),
                    None,
                    None,
                )
                .await
                .unwrap(),
            "an in-flight item records its outcome after cancel"
        );
        assert!(
            !store
                .update_re_render_job_item(
                    "rerender",
                    0,
                    1_012,
                    ReRenderJobOutcome::Failed,
                    None,
                    Some("asset_not_found"),
                    Some("late"),
                )
                .await
                .unwrap(),
            "an item moves off pending once"
        );
        let (job, items) = store.re_render_job("rerender").await.unwrap().unwrap();
        assert_eq!(job.state, JobState::Cancelled);
        assert_eq!(job.updated_at, 1_010, "a terminal job keeps its timestamp");
        assert_eq!(items[0].outcome, ReRenderJobOutcome::ReEncoded);
        assert_eq!(items[0].generation, Some(2));
        assert_eq!(items[1].outcome, ReRenderJobOutcome::Pending);

        store
            .create_prune_job(&NewPruneJob {
                id: "prune",
                created_at: 2_000,
                kind: Kind::Image,
                generations: "[1]",
                rendition_formats: r#"["webp"]"#,
                prune_unconfigured_formats: false,
                items: &[asset.clone(), asset],
            })
            .await
            .unwrap();
        store.cancel_prune_job("prune", 2_010).await.unwrap();
        assert!(!store.prune_job_active("prune").await.unwrap());
        assert!(
            store
                .update_prune_job_item(
                    "prune",
                    0,
                    2_011,
                    "pruned",
                    r#"{"outcome":"pruned","files":2}"#,
                )
                .await
                .unwrap(),
            "a prune that already deleted files keeps its record after cancel"
        );
        assert!(
            !store
                .update_prune_job_item("prune", 0, 2_012, "failed", r#"{"outcome":"failed"}"#,)
                .await
                .unwrap()
        );
        let (job, items) = store.prune_job("prune").await.unwrap().unwrap();
        assert_eq!(job.state, JobState::Cancelled);
        assert_eq!(job.updated_at, 2_010, "a terminal job keeps its timestamp");
        assert_eq!(items[0].outcome, "pruned");
        assert_eq!(
            items[0].result.as_deref(),
            Some(r#"{"outcome":"pruned","files":2}"#)
        );
        assert_eq!(items[1].outcome, "pending");
        assert!(items[1].result.is_none());
    }

    #[tokio::test]
    async fn a_legacy_prune_job_sets_its_formats_once() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("atlas.sqlite3"))
            .await
            .unwrap();
        let asset = AssetId::generate(DEFAULT_LENGTH).unwrap();
        store
            .create_prune_job(&NewPruneJob {
                id: "legacy",
                created_at: 100,
                kind: Kind::Image,
                generations: "[1]",
                rendition_formats: r#"["png"]"#,
                prune_unconfigured_formats: true,
                items: &[asset],
            })
            .await
            .unwrap();
        sqlx::query("UPDATE prune_jobs SET rendition_formats = NULL WHERE id = ?")
            .bind("legacy")
            .execute(&**store.pool.load())
            .await
            .unwrap();

        assert!(
            store
                .set_prune_job_rendition_formats("legacy", r#"["png","webp"]"#)
                .await
                .unwrap()
        );
        assert!(
            !store
                .set_prune_job_rendition_formats("legacy", r#"["jxl"]"#)
                .await
                .unwrap(),
            "a second resume must not replace the first snapshot"
        );
        let (job, _) = store.prune_job("legacy").await.unwrap().unwrap();
        assert_eq!(job.rendition_formats.as_deref(), Some(r#"["png","webp"]"#));
    }
}
