/// Shared media find-or-create logic used by RSS and spider scrapers.
///
/// Resolution order:
///   1. Exact title + type + year match in `media`
///   2. pg_trgm fuzzy match (similarity > 0.4, then similarity_ratio >= 70)
///   3. External metadata: TMDB (if API key) → Cinemeta/IMDb
///   4. Minimal stub creation so the stream is never lost
use std::collections::HashMap;

use crate::jobs::JobError;
use futures::future::join_all;
use serde_json::Value;
use sqlx::PgPool;
use tracing::{debug, info};

use crate::db::MediaType;

fn wire_media_type(s: &str) -> Option<MediaType> {
    MediaType::from_wire(&s.to_ascii_lowercase())
}

pub struct MediaEntry {
    pub id: i32,
    pub title: String,
    pub year: Option<i32>,
}

pub async fn find_or_create_media(
    pool: &PgPool,
    http: &reqwest::Client,
    title: &str,
    year: Option<i32>,
    is_series: bool,
    catalog_ids: &[&str],
    tmdb_api_key: Option<&str>,
    cinemeta_fallback_enabled: bool,
) -> Option<MediaEntry> {
    find_or_create_media_with_anime(
        pool,
        http,
        title,
        year,
        is_series,
        catalog_ids,
        tmdb_api_key,
        cinemeta_fallback_enabled,
        &[],
        "tmdb",
    )
    .await
}

pub async fn find_or_create_media_with_anime(
    pool: &PgPool,
    http: &reqwest::Client,
    title: &str,
    year: Option<i32>,
    is_series: bool,
    catalog_ids: &[&str],
    tmdb_api_key: Option<&str>,
    cinemeta_fallback_enabled: bool,
    anime_source_order: &[String],
    metadata_primary_source: &str,
) -> Option<MediaEntry> {
    find_or_create_media_inner(
        pool,
        http,
        title,
        year,
        is_series,
        catalog_ids,
        tmdb_api_key,
        cinemeta_fallback_enabled,
        anime_source_order,
        metadata_primary_source,
        MatchPolicy::AllowStub,
    )
    .await
}

/// Like `find_or_create_media_with_anime`, but never creates a title-only stub
/// when DB and external lookups (TMDB/Cinemeta/anime providers) all fail to
/// confidently match — the item is skipped (`None`) instead. Used by the RSS
/// scraper (see [`crate::scrapers::media_resolve::search_meta_for_dmm_hashlist`]
/// for the equivalent DMM-side gate) so untrusted public feeds can't seed the
/// catalog with junk media rows for non-movie/series content or unmapped titles.
pub async fn find_or_create_media_strict(
    pool: &PgPool,
    http: &reqwest::Client,
    title: &str,
    year: Option<i32>,
    is_series: bool,
    catalog_ids: &[&str],
    tmdb_api_key: Option<&str>,
    cinemeta_fallback_enabled: bool,
    anime_source_order: &[String],
    metadata_primary_source: &str,
) -> Option<MediaEntry> {
    find_or_create_media_inner(
        pool,
        http,
        title,
        year,
        is_series,
        catalog_ids,
        tmdb_api_key,
        cinemeta_fallback_enabled,
        anime_source_order,
        metadata_primary_source,
        MatchPolicy::SkipStub,
    )
    .await
}

#[derive(Clone, Copy)]
enum MatchPolicy {
    AllowStub,
    SkipStub,
    // Untrusted Telegram titles may only reuse provider-linked DB matches.
    VerifiedOnly,
}

/// Resolve an existing media row for the given title/year, or create a new
/// one via external metadata lookup (TMDB → Cinemeta → anime providers).
///
/// Matching order: exact title+year → year-aware fuzzy title → external
/// metadata → stub. Fuzzy matching is constrained to rows with a matching
/// or unknown year when a year is known, so same-title/different-year
/// movies don't collapse into one record.
#[allow(clippy::too_many_arguments)]
async fn find_or_create_media_inner(
    pool: &PgPool,
    http: &reqwest::Client,
    title: &str,
    year: Option<i32>,
    is_series: bool,
    catalog_ids: &[&str],
    tmdb_api_key: Option<&str>,
    cinemeta_fallback_enabled: bool,
    anime_source_order: &[String],
    metadata_primary_source: &str,
    policy: MatchPolicy,
) -> Option<MediaEntry> {
    let media_type = if is_series {
        MediaType::Series
    } else {
        MediaType::Movie
    };

    let verified_only = matches!(policy, MatchPolicy::VerifiedOnly);

    // 1. Exact title match (case-insensitive) with ±1 year tolerance.
    let row: Option<(i32, String, Option<i32>)> = if let Some(y) = year {
        sqlx::query_as(
            "SELECT id, title, year FROM media \
             WHERE LOWER(title) = LOWER($1) AND type = $2 \
             AND (year = $3 OR year = $4 OR year IS NULL) \
             AND (NOT $5 OR (NOT is_blocked AND EXISTS \
                 (SELECT 1 FROM media_external_id WHERE media_id = media.id))) LIMIT 1",
        )
        .bind(title)
        .bind(media_type)
        .bind(y)
        .bind(y - 1)
        .bind(verified_only)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
    } else {
        sqlx::query_as(
            "SELECT id, title, year FROM media \
             WHERE LOWER(title) = LOWER($1) AND type = $2 \
             AND (NOT $3 OR (NOT is_blocked AND EXISTS \
                 (SELECT 1 FROM media_external_id WHERE media_id = media.id))) LIMIT 1",
        )
        .bind(title)
        .bind(media_type)
        .bind(verified_only)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
    };

    if let Some((id, t, y)) = row {
        debug!("media_resolve: found existing media {id} for '{title}'");
        link_to_catalogs(pool, id, catalog_ids).await;
        return Some(MediaEntry {
            id,
            title: t,
            year: y,
        });
    }

    // 2. Fuzzy pg_trgm match.
    // Use the `%` similarity operator (not the function) so the query planner
    // can use the GIN trigram index — the function form causes a seq-scan.
    // Year-aware: when a year is known, only fuzzy-match rows with a matching
    // or unknown year so same-title/different-year movies don't collapse.
    let fuzzy: Option<(i32, String, Option<i32>)> = if let Some(y) = year {
        sqlx::query_as(
            "SELECT id, title, year FROM media \
             WHERE type = $1 AND title % $2 AND (year = $3 OR year IS NULL) \
             AND (NOT $4 OR (NOT is_blocked AND EXISTS \
                 (SELECT 1 FROM media_external_id WHERE media_id = media.id))) \
             ORDER BY similarity(title, $2) DESC LIMIT 1",
        )
        .bind(media_type)
        .bind(title)
        .bind(y)
        .bind(verified_only)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
    } else {
        sqlx::query_as(
            "SELECT id, title, year FROM media \
             WHERE type = $1 AND title % $2 \
             AND (NOT $3 OR (NOT is_blocked AND EXISTS \
                 (SELECT 1 FROM media_external_id WHERE media_id = media.id))) \
             ORDER BY similarity(title, $2) DESC LIMIT 1",
        )
        .bind(media_type)
        .bind(title)
        .bind(verified_only)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
    };

    if let Some((id, t, y)) = fuzzy {
        let sim = crate::parser::similarity_ratio(title, &t);
        let min_similarity = if verified_only { 90 } else { 70 };
        if sim >= min_similarity
            && (!is_series || crate::parser::series_identity::series_editions_match(title, &t))
        {
            debug!("media_resolve: fuzzy match {id} (sim={sim}) for '{title}' → '{t}'");
            link_to_catalogs(pool, id, catalog_ids).await;
            return Some(MediaEntry {
                id,
                title: t,
                year: y,
            });
        }
    }

    // 3. External metadata lookup: TMDB → Cinemeta → anime providers.
    if let Some(meta) = crate::scrapers::metadata::search_by_title_with_anime_primary(
        http,
        title,
        year,
        is_series,
        tmdb_api_key,
        cinemeta_fallback_enabled,
        anime_source_order,
        metadata_primary_source,
    )
    .await
    {
        debug!(
            "media_resolve: external match '{}' ({:?}) via {} for '{title}'",
            meta.title, meta.year, meta.provider
        );

        // Check if this external_id is already in the DB (different local title).
        let existing: Option<(i32,)> = sqlx::query_as(
            "SELECT m.id FROM media m JOIN media_external_id mei ON mei.media_id = m.id \
             WHERE mei.provider = $1 AND mei.external_id = $2 AND m.type = $3 LIMIT 1",
        )
        .bind(&meta.provider)
        .bind(&meta.external_id)
        .bind(media_type)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();

        if let Some((media_id,)) = existing {
            debug!("media_resolve: found existing media {media_id} via external_id");
            link_to_catalogs(pool, media_id, catalog_ids).await;
            return Some(MediaEntry {
                id: media_id,
                title: meta.title,
                year: meta.year,
            });
        }

        let match_meta = meta;
        let mut normalized = crate::scrapers::metadata::fetch_normalized(
            http,
            &import_fetch_ctx(tmdb_api_key, None),
            &match_meta.provider,
            &match_meta.external_id,
            is_series,
        )
        .await
        .unwrap_or_else(|| crate::db::NormalizedMetadata {
            media_type,
            title: match_meta.title.clone(),
            year: match_meta.year,
            poster_url: match_meta.poster_url.clone(),
            external_ids: vec![(match_meta.provider.clone(), match_meta.external_id.clone())],
            ..Default::default()
        });

        if is_series {
            normalized.title = crate::parser::series_identity::restore_series_edition(
                &match_meta.title,
                &normalized.title,
            );
        }

        if normalized.adult {
            debug!(
                "media_resolve: skipping adult title '{}' ({}) for '{title}'",
                normalized.title, match_meta.provider
            );
            return None;
        }

        if match_meta.provider == "tmdb"
            && let Some(key) = tmdb_api_key
            && normalized.external_id("imdb").is_none()
            && let Some(iid) = crate::scrapers::metadata::imdb_id_from_tmdb(
                http,
                &match_meta.external_id,
                is_series,
                key,
            )
            .await
        {
            normalized.external_ids.push(("imdb".to_string(), iid));
        }

        let media_id =
            crate::db::store_media(pool, &normalized, crate::db::StoreMediaOpts::default())
                .await
                .ok()?;

        link_to_catalogs(pool, media_id.0, catalog_ids).await;
        info!(
            "media_resolve: created media {} from {} match for '{title}' → '{}'",
            media_id.0, match_meta.provider, match_meta.title
        );
        return Some(MediaEntry {
            id: media_id.0,
            title: match_meta.title,
            year: match_meta.year,
        });
    }

    // 4. No external match — in strict mode, skip rather than creating junk.
    if !matches!(policy, MatchPolicy::AllowStub) {
        debug!("media_resolve: strict mode — no confident match for '{title}', skipping");
        return None;
    }

    // No external match — create a minimal stub so the stream is not lost.
    let stub = crate::db::NormalizedMetadata {
        media_type,
        title: title.to_string(),
        year,
        ..Default::default()
    };
    let media_id = crate::db::store_media(pool, &stub, crate::db::StoreMediaOpts::default())
        .await
        .ok()?;
    link_to_catalogs(pool, media_id.0, catalog_ids).await;

    info!(
        "media_resolve: created stub media {} for '{title}'",
        media_id.0
    );
    Some(MediaEntry {
        id: media_id.0,
        title: title.to_string(),
        year,
    })
}

pub async fn insert_media_row(
    pool: &PgPool,
    media_type: MediaType,
    title: &str,
    year: Option<i32>,
) -> Option<i32> {
    let meta = crate::db::NormalizedMetadata {
        media_type,
        title: title.to_string(),
        year,
        ..Default::default()
    };
    crate::db::store_media(pool, &meta, crate::db::StoreMediaOpts::default())
        .await
        .ok()
        .map(|id| id.0)
}

pub async fn store_external_id(pool: &PgPool, media_id: i32, provider: &str, external_id: &str) {
    crate::db::store_external_id(pool, media_id, provider, external_id).await;
}

pub async fn link_to_catalogs(pool: &PgPool, media_id: i32, catalog_ids: &[&str]) {
    crate::db::link_to_catalogs(pool, media_id, catalog_ids).await;
}

pub async fn try_link_to_catalogs(pool: &PgPool, media_id: i32, catalog_ids: &[&str]) -> bool {
    crate::db::try_link_to_catalogs(pool, media_id, catalog_ids).await
}

pub async fn link_genre(
    pool: &PgPool,
    media_id: i32,
    genre_name: &str,
    media_type: crate::db::MediaType,
) {
    crate::db::link_genre(pool, media_id, genre_name, media_type).await;
}

/// Link a UFC or WWE event to the genre that the fighting catalog filters on.
pub async fn link_fighting_genre(pool: &PgPool, media_id: i32, title: &str, media_type: &str) {
    let brand = crate::parser::detect_fighting_brand(title);
    if matches!(brand, "UFC" | "WWE")
        && let Some(mt) = wire_media_type(media_type)
    {
        link_genre(pool, media_id, brand, mt).await;
    }
}

pub struct ImportMediaOverrides<'a> {
    pub title: Option<&'a str>,
    pub poster: Option<&'a str>,
    pub background: Option<&'a str>,
    pub release_date: Option<&'a str>,
    pub year: Option<i32>,
}

/// Cache key for prefetched torrent import metadata (Python `prefetched_media_payloads`).
#[derive(Clone, Hash, PartialEq, Eq)]
pub struct ImportMetaCacheKey {
    pub meta_id: String,
    pub meta_type: String,
}

/// Prefetched provider payload or a title-only fallback when fetch fails.
#[derive(Clone)]
pub enum ImportMediaPrefetchEntry {
    Fetched(Box<crate::db::NormalizedMetadata>),
    FallbackTitle(String),
}

pub type ImportMetadataCache = HashMap<ImportMetaCacheKey, ImportMediaPrefetchEntry>;

/// Normalize UI meta ids (bare numeric TMDB ids → `tmdb:123`).
pub fn normalize_contributor_meta_id(meta_id: &str) -> String {
    let meta_id = meta_id.trim();
    if meta_id.is_empty() {
        return String::new();
    }
    if meta_id.contains(':') || meta_id.starts_with("tt") {
        meta_id.to_string()
    } else {
        format!("tmdb:{meta_id}")
    }
}

/// Map sports file metadata to movie/series for external provider fetch (Python `_resolve_fetch_media_type`).
pub fn resolve_file_fetch_meta_type(
    raw_meta_type: &str,
    sports_category: Option<&str>,
) -> &'static str {
    if raw_meta_type == "sports" {
        if matches!(
            sports_category.unwrap_or("other_sports"),
            "wwe" | "mma" | "boxing"
        ) {
            "series"
        } else {
            "movie"
        }
    } else if raw_meta_type == "series" {
        "series"
    } else {
        "movie"
    }
}

fn import_fetch_ctx<'a>(
    tmdb_api_key: Option<&'a str>,
    tvdb_api_key: Option<&'a str>,
) -> crate::scrapers::metadata::FetchCtx<'a> {
    crate::scrapers::metadata::FetchCtx::with_tmdb_tvdb(tmdb_api_key, tvdb_api_key, true)
}

/// Fetch metadata from external providers without holding a DB connection (Python `fetch_external_metadata_payload`).
pub async fn fetch_external_metadata_for_import(
    http: &reqwest::Client,
    meta_id: &str,
    meta_type: &str,
    fallback_title: Option<&str>,
    tmdb_api_key: Option<&str>,
    tvdb_api_key: Option<&str>,
) -> ImportMediaPrefetchEntry {
    if meta_type == "sports" {
        return ImportMediaPrefetchEntry::FallbackTitle(
            fallback_title.unwrap_or("Unknown").to_string(),
        );
    }

    let meta_id = normalize_contributor_meta_id(meta_id);
    if meta_id.is_empty() {
        return ImportMediaPrefetchEntry::FallbackTitle(
            fallback_title.unwrap_or("Unknown").to_string(),
        );
    }

    let is_series = meta_type == "series";
    if let Some((provider, ext_id)) = crate::scrapers::metadata::parse_import_meta_id(&meta_id)
        && let Some(meta) = crate::scrapers::metadata::fetch_normalized(
            http,
            &import_fetch_ctx(tmdb_api_key, tvdb_api_key),
            provider,
            &ext_id,
            is_series,
        )
        .await
    {
        return ImportMediaPrefetchEntry::Fetched(Box::new(meta));
    }

    ImportMediaPrefetchEntry::FallbackTitle(fallback_title.unwrap_or("Unknown").to_string())
}

/// Collect unique `(meta_id, fetch_meta_type, fallback_title)` tuples for prefetch.
pub fn collect_import_prefetch_requests(
    primary_meta_id: &str,
    primary_meta_type: &str,
    primary_title: &str,
    default_sports_category: Option<&str>,
    file_rows: &[Value],
) -> Vec<(String, String, Option<String>)> {
    let mut out: Vec<(String, String, Option<String>)> = Vec::new();
    let mut seen: Vec<(String, String)> = Vec::new();

    let mut push = |meta_id: &str, fetch_type: &str, fallback: Option<String>| {
        if meta_id.is_empty() || fetch_type == "sports" {
            return;
        }
        let meta_id = normalize_contributor_meta_id(meta_id);
        if meta_id.is_empty() {
            return;
        }
        let key = (meta_id.clone(), fetch_type.to_string());
        if seen.iter().any(|k| k == &key) {
            return;
        }
        seen.push(key);
        out.push((meta_id, fetch_type.to_string(), fallback));
    };

    if primary_meta_type != "sports" && !primary_meta_id.is_empty() {
        push(
            primary_meta_id,
            primary_meta_type,
            Some(primary_title.to_string()),
        );
    }

    for file in file_rows {
        let Some(file_meta_id) = file.get("meta_id").and_then(|v| v.as_str()) else {
            continue;
        };
        if file_meta_id.is_empty() {
            continue;
        }
        let raw_type = file
            .get("meta_type")
            .and_then(|v| v.as_str())
            .unwrap_or(primary_meta_type);
        let sports_cat = file
            .get("sports_category")
            .and_then(|v| v.as_str())
            .or(default_sports_category);
        let fetch_type = if raw_type == "sports" || primary_meta_type == "sports" {
            resolve_file_fetch_meta_type("sports", sports_cat)
        } else {
            resolve_file_fetch_meta_type(raw_type, None)
        };
        let fallback = file
            .get("meta_title")
            .or_else(|| file.get("title"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        push(file_meta_id, fetch_type, fallback);
    }

    out
}

/// Prefetch all external metadata for a torrent import before DB writes.
pub async fn prefetch_import_metadata(
    http: &reqwest::Client,
    tmdb_api_key: Option<&str>,
    tvdb_api_key: Option<&str>,
    primary_meta_id: &str,
    primary_meta_type: &str,
    primary_title: &str,
    default_sports_category: Option<&str>,
    file_rows: &[Value],
) -> ImportMetadataCache {
    let requests = collect_import_prefetch_requests(
        primary_meta_id,
        primary_meta_type,
        primary_title,
        default_sports_category,
        file_rows,
    );

    let fetches = join_all(requests.into_iter().map(|(meta_id, meta_type, fallback)| {
        let http = http.clone();
        async move {
            let key = ImportMetaCacheKey {
                meta_id: meta_id.clone(),
                meta_type: meta_type.clone(),
            };
            let entry = fetch_external_metadata_for_import(
                &http,
                &meta_id,
                &meta_type,
                fallback.as_deref(),
                tmdb_api_key,
                tvdb_api_key,
            )
            .await;
            (key, entry)
        }
    }))
    .await;

    fetches.into_iter().collect()
}

fn prefetched_meta(
    cache: Option<&ImportMetadataCache>,
    meta_id: &str,
    meta_type: &str,
) -> Option<crate::db::NormalizedMetadata> {
    let key = ImportMetaCacheKey {
        meta_id: normalize_contributor_meta_id(meta_id),
        meta_type: meta_type.to_string(),
    };
    match cache?.get(&key) {
        Some(ImportMediaPrefetchEntry::Fetched(d)) => Some(d.as_ref().clone()),
        _ => None,
    }
}

fn prefetched_fallback_title(
    cache: Option<&ImportMetadataCache>,
    meta_id: &str,
    meta_type: &str,
) -> Option<String> {
    let key = ImportMetaCacheKey {
        meta_id: normalize_contributor_meta_id(meta_id),
        meta_type: meta_type.to_string(),
    };
    match cache?.get(&key) {
        Some(ImportMediaPrefetchEntry::FallbackTitle(t)) => Some(t.clone()),
        _ => None,
    }
}

/// Resolve or create `media` for a user torrent import from `meta_id` (tt*, tmdb:*, etc.).
pub async fn ensure_media_for_import(
    pool: &PgPool,
    http: &reqwest::Client,
    meta_id: &str,
    meta_type: &str,
    tmdb_api_key: Option<&str>,
    tvdb_api_key: Option<&str>,
    overrides: ImportMediaOverrides<'_>,
    prefetch: Option<&ImportMetadataCache>,
    nsfw_scan_on_import: bool,
) -> Option<i32> {
    try_ensure_media_for_import(
        pool,
        http,
        meta_id,
        meta_type,
        tmdb_api_key,
        tvdb_api_key,
        overrides,
        prefetch,
        ImportMode::Standard {
            nsfw_scan_on_import,
        },
    )
    .await
    .ok()
    .flatten()
}

// Only committed IDs are retained. Never cache guides, misses or failed writes.
pub(crate) struct DmmRepairs(moka::sync::Cache<(bool, String), i32>);

impl Default for DmmRepairs {
    fn default() -> Self {
        Self(moka::sync::Cache::new(8192))
    }
}

#[derive(Clone, Copy)]
enum ImportMode<'a> {
    Standard {
        nsfw_scan_on_import: bool,
    },
    Checkpointed {
        repairs: &'a DmmRepairs,
        cinemeta: bool,
    },
}

async fn adult_identity(pool: &PgPool, provider: &str, id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM media_external_id e JOIN media m ON m.id=e.media_id WHERE e.provider=$1 AND e.external_id=$2 AND m.adult)")
        .bind(provider).bind(id).fetch_one(pool).await
}

// Checkpointed imports must distinguish a skipped match from a failed write.
async fn try_ensure_media_for_import(
    pool: &PgPool,
    http: &reqwest::Client,
    meta_id: &str,
    meta_type: &str,
    tmdb_api_key: Option<&str>,
    tvdb_api_key: Option<&str>,
    overrides: ImportMediaOverrides<'_>,
    prefetch: Option<&ImportMetadataCache>,
    mode: ImportMode<'_>,
) -> Result<Option<i32>, JobError> {
    let meta_id = meta_id.trim();
    if meta_id.is_empty() {
        return Ok(None);
    }

    if let Some(raw) = meta_id
        .strip_prefix("mf:")
        .or_else(|| meta_id.strip_prefix("mf"))
        && let Ok(id) = raw.parse::<i32>()
    {
        return Ok(Some(id));
    }

    if matches!(mode, ImportMode::Standard { .. })
        && let Some(id) =
            crate::db::get_media_id_by_external_id(pool, meta_id, Some(meta_type)).await?
    {
        return Ok(Some(id.0));
    }

    let fetch_meta_type = if meta_type == "sports" {
        "movie"
    } else {
        meta_type
    };
    let is_series = fetch_meta_type == "series";
    if let ImportMode::Checkpointed { repairs, .. } = mode {
        if let Some(id) = repairs.0.get(&(is_series, meta_id.to_owned())) {
            return Ok(Some(id));
        }
        if let Some((provider, id)) = crate::scrapers::metadata::parse_import_meta_id(meta_id)
            && adult_identity(pool, provider, &id).await?
        {
            return Ok(None);
        }
    }
    let db_type = if is_series {
        MediaType::Series
    } else {
        MediaType::Movie
    };

    let mut normalized = prefetched_meta(prefetch, meta_id, fetch_meta_type);
    if normalized.is_none()
        && prefetch.is_none()
        && let Some((provider, ext_id)) = crate::scrapers::metadata::parse_import_meta_id(meta_id)
    {
        let mut ctx = import_fetch_ctx(tmdb_api_key, tvdb_api_key);
        normalized = match mode {
            ImportMode::Checkpointed { cinemeta, .. } => {
                ctx.cinemeta_fallback = cinemeta;
                crate::scrapers::metadata::fetch_checkpointed(
                    http, &ctx, provider, &ext_id, is_series,
                )
                .await?
            }
            ImportMode::Standard { .. } => {
                crate::scrapers::metadata::fetch_normalized(
                    http, &ctx, provider, &ext_id, is_series,
                )
                .await
            }
        };
    }

    let fallback_title = overrides
        .title
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .or_else(|| normalized.as_ref().map(|d| d.title.clone()))
        .or_else(|| prefetched_fallback_title(prefetch, meta_id, fetch_meta_type))
        .unwrap_or_else(|| meta_id.to_string());

    let mut meta = normalized.unwrap_or_else(|| crate::db::NormalizedMetadata {
        media_type: db_type,
        title: fallback_title,
        year: overrides.year,
        ..Default::default()
    });

    meta.apply_overrides(
        overrides.title,
        overrides.year,
        overrides.poster,
        overrides.background,
        overrides.release_date,
    );

    if (meta.external_ids.is_empty() || matches!(mode, ImportMode::Checkpointed { .. }))
        && let Some((provider, ext_id)) = crate::scrapers::metadata::parse_import_meta_id(meta_id)
        && !meta
            .external_ids
            .iter()
            .any(|(p, id)| p == provider && id == &ext_id)
    {
        meta.external_ids.insert(0, (provider.to_string(), ext_id));
    }

    if meta.adult {
        debug!(
            "ensure_media_for_import: rejecting adult title '{}' for meta_id={meta_id}",
            meta.title
        );
        return Ok(None);
    }

    let media_id = match mode {
        ImportMode::Checkpointed { repairs, .. } => {
            // A provider may return an IMDb alias for a TMDB/TVDB lookup.
            if meta.external_ids.len() > 1 {
                let (providers, ids): (Vec<_>, Vec<_>) = meta
                    .external_ids
                    .iter()
                    .map(|(p, id)| (p.as_str(), id.as_str()))
                    .unzip();
                let adult:bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM unnest($1::text[], $2::text[]) AS ids(provider,external_id) JOIN media_external_id e USING(provider,external_id) JOIN media m ON m.id=e.media_id WHERE m.adult)")
                    .bind(providers).bind(ids).fetch_one(pool).await?;
                if adult {
                    return Ok(None);
                }
            }
            let stored = crate::db::metadata_store::store_dmm_media(pool, &meta).await?;
            repairs.0.insert((is_series, meta_id.to_owned()), stored.0);
            for (provider, id) in &meta.external_ids {
                let alias = if provider == "imdb" {
                    id.clone()
                } else {
                    format!("{provider}:{id}")
                };
                if alias != meta_id {
                    repairs.0.insert((is_series, alias), stored.0);
                }
            }
            stored
        }
        ImportMode::Standard {
            nsfw_scan_on_import,
        } => {
            crate::db::store_media(
                pool,
                &meta,
                crate::db::StoreMediaOpts {
                    nsfw_scan_on_import,
                    ..crate::db::StoreMediaOpts::default()
                },
            )
            .await?
        }
    };

    info!(
        "ensure_media_for_import: stored media {} for meta_id={meta_id}",
        media_id.0
    );
    Ok(Some(media_id.0))
}

pub async fn link_stream_to_media(
    pool: &PgPool,
    stream_id: crate::db::StreamId,
    media_id: crate::db::MediaId,
) -> Result<(), sqlx::Error> {
    crate::db::link_stream_to_media(pool, stream_id, media_id).await
}

/// Minimum title similarity for DMM hashlist metadata linking (Python parity).
pub const DMM_METADATA_MIN_SIMILARITY: u32 = 87;

/// Dynamic similarity floor for short/generic titles (mirrors user_library).
pub fn dmm_dynamic_min_similarity(title: &str) -> u32 {
    let compact_len = title
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .count();
    if compact_len <= 4 {
        90
    } else if compact_len <= 8 {
        80
    } else {
        DMM_METADATA_MIN_SIMILARITY
    }
}

/// Extract a calendar year from a DMM-style broadcast date tag, e.g. `[250504]` → 2025.
pub fn extract_bracket_air_year(torrent_title: &str) -> Option<i32> {
    static AIR_DATE_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = AIR_DATE_RE.get_or_init(|| regex::Regex::new(r"\[(\d{6})\]").unwrap());
    let caps = re.captures(torrent_title)?;
    let tag = caps.get(1)?.as_str();
    let yy: i32 = tag.get(0..2)?.parse().ok()?;
    let mm: i32 = tag.get(2..4)?.parse().ok()?;
    let dd: i32 = tag.get(4..6)?.parse().ok()?;
    if !(1..=12).contains(&mm) || !(1..=31).contains(&dd) {
        return None;
    }
    Some(if yy >= 50 { 1900 + yy } else { 2000 + yy })
}

/// Validate a metadata candidate before linking a DMM hashlist stream.
pub fn is_valid_dmm_metadata_match(
    parsed_title: &str,
    parsed_year: Option<i32>,
    media_type: &str,
    candidate_title: &str,
    candidate_year: Option<i32>,
    candidate_end_year: Option<i32>,
    episode_number: Option<i32>,
) -> bool {
    if media_type == "series"
        && !crate::parser::series_identity::series_editions_match(parsed_title, candidate_title)
    {
        return false;
    }
    let min_similarity = dmm_dynamic_min_similarity(parsed_title);
    let similarity = crate::parser::max_similarity_ratio(parsed_title, candidate_title, &[]);
    if similarity < min_similarity {
        return false;
    }

    if let (Some(episode), Some(start_year), Some(air_year)) =
        (episode_number, candidate_year, parsed_year)
        && episode > 0
    {
        let max_reasonable = (air_year - start_year + 1).saturating_mul(60);
        if max_reasonable > 0 && episode > max_reasonable {
            return false;
        }
    }

    let Some(parsed_year) = parsed_year else {
        return true;
    };

    let Some(candidate_year) = candidate_year else {
        return true;
    };

    if media_type == "movie" {
        return candidate_year == parsed_year;
    }

    if let Some(end_year) = candidate_end_year {
        return candidate_year <= parsed_year && parsed_year <= end_year;
    }

    parsed_year >= candidate_year
}

fn dmm_import_meta_id(entry: &serde_json::Value) -> Option<String> {
    if let Some(imdb) = entry.get("imdb_id").and_then(|v| v.as_str())
        && !imdb.is_empty()
    {
        return Some(imdb.to_string());
    }
    entry
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|id| !id.is_empty() && !id.starts_with("media:") && !id.starts_with("mf:"))
        .map(str::to_string)
}

fn dmm_candidate_id(candidate: &crate::db::media::MediaCandidate) -> Option<String> {
    candidate
        .imdb_id
        .clone()
        .or_else(|| candidate.tmdb_id.as_ref().map(|id| format!("tmdb:{id}")))
        .or_else(|| candidate.tvdb_id.as_ref().map(|id| format!("tvdb:{id}")))
}

fn dmm_effective_year(parsed_year: Option<i32>, torrent_title: Option<&str>) -> Option<i32> {
    parsed_year.or_else(|| torrent_title.and_then(extract_bracket_air_year))
}

fn dmm_score_candidate(
    parsed_title: &str,
    effective_year: Option<i32>,
    candidate: &crate::db::media::MediaCandidate,
    akas: &[String],
) -> i32 {
    let sim = crate::parser::max_similarity_ratio(parsed_title, &candidate.title, akas) as i32;
    let mut score = sim;
    if let Some(y) = effective_year {
        if let Some(cy) = candidate.year {
            if cy == y {
                score += 8;
            } else if (cy - y).abs() <= 1 {
                score += 2;
            }
        }
        if let Some(end) = candidate.end_year {
            if cy_in_range(y, candidate.year, Some(end)) {
                score += 4;
            }
        } else if candidate
            .year
            .is_some_and(|cy| effective_year.is_some_and(|y| y >= cy))
        {
            score += 2;
        }
    }
    if candidate.imdb_id.is_some() {
        score += 2;
    }
    if candidate.tmdb_id.is_some() {
        score += 1;
    }
    score
}

fn cy_in_range(year: i32, start: Option<i32>, end: Option<i32>) -> bool {
    let Some(start) = start else {
        return false;
    };
    if let Some(end) = end {
        start <= year && year <= end
    } else {
        year >= start
    }
}

async fn pick_best_dmm_db_candidate(
    pool: &PgPool,
    title: &str,
    effective_year: Option<i32>,
    media_type: &str,
    episode_number: Option<i32>,
) -> Result<Option<(String, crate::scrapers::SearchMeta)>, sqlx::Error> {
    let mut best: Option<(i32, String, crate::scrapers::SearchMeta)> = None;

    for candidate in
        crate::db::media::try_search_media_candidates(pool, media_type, title, None, true).await?
    {
        let Some(provider_id) = dmm_candidate_id(&candidate) else {
            continue;
        };
        let akas = crate::db::media::try_load_aka_titles(pool, candidate.media_id).await?;
        if !is_valid_dmm_metadata_match(
            title,
            effective_year,
            media_type,
            &candidate.title,
            candidate.year,
            candidate.end_year,
            episode_number,
        ) && !akas.iter().any(|aka| {
            is_valid_dmm_metadata_match(
                title,
                effective_year,
                media_type,
                aka,
                candidate.year,
                candidate.end_year,
                episode_number,
            )
        }) {
            continue;
        }

        let score = dmm_score_candidate(title, effective_year, &candidate, &akas);
        let meta = crate::scrapers::SearchMeta {
            media_id: candidate.media_id,
            imdb_id: candidate.imdb_id,
            title: candidate.title,
            year: candidate.year,
        };
        if best
            .as_ref()
            .is_none_or(|(best_score, ..)| score > *best_score)
        {
            best = Some((score, provider_id, meta));
        }
    }

    Ok(best.map(|(_, id, meta)| (id, meta)))
}

/// Resolve DMM hashlist metadata without creating title-only stubs.
///
/// Mirrors Python `_resolve_meta_id`: DB search → external providers → `None` when
/// no confident match (similarity ≥ 87, year sanity). Requires real provider IDs
/// (imdb/tmdb/tvdb) — internal `media.id` is never written to `media_external_id`.
pub(crate) async fn search_meta_for_dmm_hashlist(
    pool: &PgPool,
    http: &reqwest::Client,
    title: &str,
    year: Option<i32>,
    is_series: bool,
    tmdb_api_key: Option<&str>,
    tvdb_api_key: Option<&str>,
    cinemeta_fallback_enabled: bool,
    torrent_title: Option<&str>,
    episode_number: Option<i32>,
    repairs: &DmmRepairs,
) -> Result<Option<crate::scrapers::SearchMeta>, JobError> {
    let media_type = if is_series { "series" } else { "movie" };
    let effective_year = dmm_effective_year(year, torrent_title);

    if let Some((provider_id, meta)) =
        pick_best_dmm_db_candidate(pool, title, effective_year, media_type, episode_number).await?
    {
        // A local match may come from a partial best-effort import too.
        let repaired = try_ensure_media_for_import(
            pool,
            http,
            &provider_id,
            media_type,
            tmdb_api_key,
            tvdb_api_key,
            ImportMediaOverrides {
                title: Some(&meta.title),
                year: meta.year,
                poster: None,
                background: None,
                release_date: None,
            },
            None,
            ImportMode::Checkpointed {
                repairs,
                cinemeta: cinemeta_fallback_enabled,
            },
        )
        .await?;
        return Ok(repaired.map(|id| crate::scrapers::SearchMeta {
            media_id: crate::db::MediaId(id),
            ..meta
        }));
    }

    let matches = crate::scrapers::metadata::search_dmm_matches(
        http,
        pool,
        title,
        effective_year,
        media_type,
        tmdb_api_key,
        tvdb_api_key,
        cinemeta_fallback_enabled,
    )
    .await?;

    let mut ranked = Vec::new();
    for entry in &matches {
        let candidate_title = match entry.get("title").and_then(|v| v.as_str()) {
            Some(t) if !t.is_empty() => t,
            _ => continue,
        };
        let candidate_year = entry.get("year").and_then(|v| v.as_i64()).map(|y| y as i32);
        let candidate_end_year = entry
            .get("end_year")
            .and_then(|v| v.as_i64())
            .map(|y| y as i32);
        if !is_valid_dmm_metadata_match(
            title,
            effective_year,
            media_type,
            candidate_title,
            candidate_year,
            candidate_end_year,
            episode_number,
        ) {
            continue;
        }

        let Some(meta_id) = dmm_import_meta_id(entry) else {
            continue;
        };

        let mut score = crate::parser::max_similarity_ratio(title, candidate_title, &[]) as i32;
        if effective_year.is_some() && candidate_year == effective_year {
            score += 8;
        }
        if entry.get("imdb_id").and_then(|v| v.as_str()).is_some() {
            score += 2;
        }
        ranked.push((score, meta_id, entry, candidate_title, candidate_year));
    }
    ranked.sort_by_key(|item| std::cmp::Reverse(item.0));
    for (_, meta_id, entry, candidate_title, candidate_year) in ranked {
        let Some(media_id) = try_ensure_media_for_import(
            pool,
            http,
            &meta_id,
            media_type,
            tmdb_api_key,
            tvdb_api_key,
            ImportMediaOverrides {
                title: Some(candidate_title),
                poster: entry.get("poster").and_then(|v| v.as_str()),
                background: None,
                release_date: None,
                year: candidate_year.or(effective_year),
            },
            None,
            ImportMode::Checkpointed {
                repairs,
                cinemeta: cinemeta_fallback_enabled,
            },
        )
        .await?
        else {
            continue;
        };

        let meta = crate::scrapers::SearchMeta {
            media_id: crate::db::MediaId(media_id),
            imdb_id: entry
                .get("imdb_id")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            title: candidate_title.to_string(),
            year: candidate_year.or(effective_year),
        };

        return Ok(Some(meta));
    }

    debug!("media_resolve: no confident DMM match for '{title}' ({media_type})");
    Ok(None)
}

/// Resolve media from a parsed title before persisting scraped streams.
pub async fn search_meta_for_title(
    pool: &PgPool,
    http: &reqwest::Client,
    title: &str,
    year: Option<i32>,
    is_series: bool,
    tmdb_api_key: Option<&str>,
    cinemeta_fallback_enabled: bool,
) -> Option<crate::scrapers::SearchMeta> {
    search_meta_for_title_with_anime(
        pool,
        http,
        title,
        year,
        is_series,
        tmdb_api_key,
        cinemeta_fallback_enabled,
        &[],
        "tmdb",
    )
    .await
}

pub async fn search_meta_for_title_with_anime(
    pool: &PgPool,
    http: &reqwest::Client,
    title: &str,
    year: Option<i32>,
    is_series: bool,
    tmdb_api_key: Option<&str>,
    cinemeta_fallback_enabled: bool,
    anime_source_order: &[String],
    metadata_primary_source: &str,
) -> Option<crate::scrapers::SearchMeta> {
    let media = find_or_create_media_with_anime(
        pool,
        http,
        title,
        year,
        is_series,
        &[],
        tmdb_api_key,
        cinemeta_fallback_enabled,
        anime_source_order,
        metadata_primary_source,
    )
    .await?;
    Some(crate::scrapers::SearchMeta {
        media_id: crate::db::MediaId(media.id),
        imdb_id: None,
        title: media.title,
        year: media.year,
    })
}

/// Resolve metadata for a Telegram feed candidate, preferring caption IMDb ID when present.
pub async fn search_meta_for_telegram_feed(
    pool: &PgPool,
    http: &reqwest::Client,
    title: &str,
    allow_unresolved: bool,
    year: Option<i32>,
    is_series: bool,
    caption_imdb_id: Option<&str>,
    tmdb_api_key: Option<&str>,
    tvdb_api_key: Option<&str>,
    cinemeta_fallback_enabled: bool,
    anime_source_order: &[String],
    metadata_primary_source: &str,
) -> Option<crate::scrapers::SearchMeta> {
    // A caption ID is a lookup hint, not proof: never manufacture an external
    // ID or overwrite the provider title with an untrusted upload filename.
    if let Some(imdb) = caption_imdb_id.filter(|s| !s.is_empty()) {
        let existing: Option<(i32, String, Option<i32>)> = sqlx::query_as(
            "SELECT m.id, m.title, m.year FROM media m \
             JOIN media_external_id mei ON mei.media_id = m.id \
             WHERE mei.provider = 'imdb' AND mei.external_id = $1 \
             AND m.type = $2 AND NOT m.is_blocked LIMIT 1",
        )
        .bind(imdb)
        .bind(if is_series {
            MediaType::Series
        } else {
            MediaType::Movie
        })
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
        if let Some((id, title, year)) = existing {
            return Some(crate::scrapers::SearchMeta {
                media_id: crate::db::MediaId(id),
                imdb_id: Some(imdb.to_string()),
                title,
                year,
            });
        }
        if let Some(meta) = crate::scrapers::metadata::fetch_normalized(
            http,
            &import_fetch_ctx(tmdb_api_key, tvdb_api_key),
            "imdb",
            imdb,
            is_series,
        )
        .await
        {
            if meta.adult {
                return None;
            }
            let id = crate::db::store_media(pool, &meta, crate::db::StoreMediaOpts::default())
                .await
                .ok()?;
            return Some(crate::scrapers::SearchMeta {
                media_id: id,
                imdb_id: Some(imdb.to_string()),
                title: meta.title,
                year: meta.year,
            });
        }
    }

    let media = find_or_create_media_inner(
        pool,
        http,
        title,
        year,
        is_series,
        &[],
        tmdb_api_key,
        cinemeta_fallback_enabled,
        anime_source_order,
        metadata_primary_source,
        if allow_unresolved {
            MatchPolicy::AllowStub
        } else {
            MatchPolicy::VerifiedOnly
        },
    )
    .await?;
    Some(crate::scrapers::SearchMeta {
        media_id: crate::db::MediaId(media.id),
        imdb_id: None,
        title: media.title,
        year: media.year,
    })
}

/// Resolve media for a feed/spider scraped torrent before persistence (skip when unresolved).
pub async fn search_meta_for_scraped(
    pool: &PgPool,
    http: &reqwest::Client,
    stream: &crate::scrapers::ScrapedStream,
    is_series: bool,
    tmdb_api_key: Option<&str>,
    cinemeta_fallback_enabled: bool,
    anime_source_order: &[String],
    metadata_primary_source: &str,
) -> Option<crate::scrapers::SearchMeta> {
    let title = stream
        .parsed
        .title
        .as_deref()
        .filter(|t| !t.is_empty())
        .unwrap_or(stream.name.as_str());
    search_meta_for_title_with_anime(
        pool,
        http,
        title,
        stream.parsed.year,
        is_series,
        tmdb_api_key,
        cinemeta_fallback_enabled,
        anime_source_order,
        metadata_primary_source,
    )
    .await
}

/// Racing categories where the title is almost entirely boilerplate ("Formula 1
/// ... Grand Prix 2026") and only the circuit name varies — bag-of-words fuzzy
/// matching routinely clears a 70% threshold for two *different* Grand Prix
/// events (e.g. "British" vs "Canadian" Grand Prix 2026 share 5 of 7 tokens),
/// silently merging unrelated races into one series. Exact title match is
/// sufficient here since the racing parser already normalises event names
/// deterministically, so fuzzy matching is skipped entirely for these.
const RACING_CATEGORIES: &[&str] = &["formula_racing", "motogp_racing"];

/// Resolve fighting content: try TMDB metadata for known series/events, then fall
/// back to a sports stub with a brand-appropriate poster.
pub async fn resolve_fighting_media(
    pool: &PgPool,
    http: &reqwest::Client,
    title: &str,
    year: Option<i32>,
    media_type: &str,
    catalog: &str,
    tmdb_api_key: Option<&str>,
    cinemeta_fallback_enabled: bool,
) -> Option<i32> {
    let is_series = media_type.eq_ignore_ascii_case("series");
    let lookup_title = if is_series {
        title.to_string()
    } else {
        crate::parser::clean_fighting_event_title(title)
    };

    if tmdb_api_key.is_some()
        && let Some(media) = find_or_create_media(
            pool,
            http,
            &lookup_title,
            year,
            is_series,
            &[catalog],
            tmdb_api_key,
            cinemeta_fallback_enabled,
        )
        .await
    {
        link_to_catalogs(pool, media.id, &[catalog]).await;
        link_fighting_genre(pool, media.id, title, media_type).await;
        return Some(media.id);
    }

    let brand_poster = crate::poster::sports::random_poster_for_fighting_title(title);
    let media_id = find_or_create_sports_stub(
        pool,
        &lookup_title,
        year,
        brand_poster.as_deref(),
        media_type,
        catalog,
    )
    .await?;
    link_fighting_genre(pool, media_id, title, media_type).await;
    Some(media_id)
}

/// Find or create a minimal media stub for a sports event, skipping any external
/// metadata lookup. Sports event titles (match replays, highlight clips) are not
/// on TMDB/IMDb, so a remote lookup would be wasted latency.
///
/// `category` is the sports catalog key (e.g. "formula_racing", "fighting") —
/// used only to decide whether fuzzy title matching is safe to apply; see
/// `RACING_CATEGORIES` and `TEAM_MATCHUP_CATEGORIES`.
///
/// Sets `is_add_title_to_poster = true` on newly-created stubs so the poster
/// endpoint auto-selects a genre-matched poster from the bundled sports artifacts.
pub async fn find_or_create_sports_stub(
    pool: &PgPool,
    title: &str,
    year: Option<i32>,
    poster_url: Option<&str>,
    media_type: &str,
    category: &str,
) -> Option<i32> {
    find_or_create_sports_stub_inner(pool, title, year, poster_url, media_type, category, false)
        .await
}

/// Like [`find_or_create_sports_stub`], but always sets `is_add_title_to_poster = true`
/// on the resolved row — used by the sport-video scraper so scraped poster URLs still
/// get the title overlay treatment.
pub async fn find_or_create_sports_stub_with_title_poster(
    pool: &PgPool,
    title: &str,
    year: Option<i32>,
    poster_url: Option<&str>,
    media_type: &str,
    category: &str,
) -> Option<i32> {
    find_or_create_sports_stub_inner(pool, title, year, poster_url, media_type, category, true)
        .await
}

pub async fn ensure_add_title_to_poster(pool: &PgPool, media_id: i32) {
    let _ = sqlx::query(
        "UPDATE media SET is_add_title_to_poster = true, updated_at = NOW() WHERE id = $1",
    )
    .bind(media_id)
    .execute(pool)
    .await;
}

/// Resolve or create a sports media stub for the given title/year/category.
///
/// Matching order: exact title+year → year-aware fuzzy title → create stub.
/// Fuzzy matching is skipped for racing and team-matchup categories (those
/// always create a new row) and is constrained to rows with a matching or
/// unknown year when a year is known, so same-title/different-year events
/// don't collapse into one record.
async fn find_or_create_sports_stub_inner(
    pool: &PgPool,
    title: &str,
    year: Option<i32>,
    poster_url: Option<&str>,
    media_type: &str,
    category: &str,
    force_add_title_to_poster: bool,
) -> Option<i32> {
    let (lookup_title, lookup_year) =
        crate::parser::resolve_team_matchup_media_title(title, category)
            .unwrap_or_else(|| (title.to_string(), year));

    // 1. Exact title match (case-insensitive).
    let mt = wire_media_type(media_type)?;
    let row: Option<(i32,)> = if let Some(y) = lookup_year {
        sqlx::query_as(
            "SELECT id FROM media WHERE LOWER(title) = LOWER($1) \
             AND type = $2 AND (year = $3 OR year IS NULL) LIMIT 1",
        )
        .bind(&lookup_title)
        .bind(mt)
        .bind(y)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
    } else {
        sqlx::query_as(
            "SELECT id FROM media WHERE LOWER(title) = LOWER($1) \
             AND type = $2 LIMIT 1",
        )
        .bind(&lookup_title)
        .bind(mt)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
    };

    if let Some((id,)) = row {
        if force_add_title_to_poster {
            ensure_add_title_to_poster(pool, id).await;
        }
        return Some(id);
    }

    let is_racing = RACING_CATEGORIES.contains(&category);
    let is_team_matchup = crate::parser::TEAM_MATCHUP_CATEGORIES.contains(&category);

    if !is_racing && !is_team_matchup {
        // 2. Fuzzy pg_trgm match (same threshold as find_or_create_media).
        // Year-aware: when a year is known, only fuzzy-match rows with a
        // matching or unknown year so same-title/different-year entries
        // don't collapse into one record.
        let fuzzy: Option<(i32, String)> = if let Some(y) = lookup_year {
            sqlx::query_as(
                "SELECT id, title FROM media WHERE type = $1 AND title % $2 \
                 AND (year = $3 OR year IS NULL) \
                 ORDER BY similarity(title, $2) DESC LIMIT 1",
            )
            .bind(mt)
            .bind(&lookup_title)
            .bind(y)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten()
        } else {
            sqlx::query_as(
                "SELECT id, title FROM media WHERE type = $1 AND title % $2 \
                 ORDER BY similarity(title, $2) DESC LIMIT 1",
            )
            .bind(mt)
            .bind(&lookup_title)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten()
        };

        if let Some((id, existing_title)) = fuzzy
            && crate::parser::similarity_ratio(&lookup_title, &existing_title) >= 70
        {
            if force_add_title_to_poster {
                ensure_add_title_to_poster(pool, id).await;
            }
            return Some(id);
        }

        // 3. Create stub with is_add_title_to_poster = true via the metadata funnel.
        if let Some(existing) =
            crate::db::find_existing_media(pool, mt, &lookup_title, lookup_year).await
        {
            if let Some(url) = poster_url {
                crate::db::upsert_primary_image(pool, existing.0, "poster", url).await;
            }
            if force_add_title_to_poster {
                ensure_add_title_to_poster(pool, existing.0).await;
            }
            return Some(existing.0);
        }
    }

    let meta = crate::db::NormalizedMetadata {
        media_type: mt,
        title: lookup_title.clone(),
        year: lookup_year,
        poster_url: poster_url.map(str::to_string),
        ..Default::default()
    };

    // `store_media` re-resolves by exact/fuzzy title match internally when
    // `existing_media_id` is unset — the same collision-prone fuzzy path we
    // just bypassed above. For racing and team matchups, we already know (via
    // the exact-match check at the top of this function) that no matching row
    // exists, so force a plain insert by passing a zero id (falls through to
    // the `insert_media_row` branch instead of `resolve_existing_media`).
    let opts = if is_racing || is_team_matchup {
        crate::db::StoreMediaOpts {
            existing_media_id: Some(crate::db::MediaId(0)),
            ..crate::db::StoreMediaOpts::sports_stub()
        }
    } else {
        crate::db::StoreMediaOpts::sports_stub()
    };

    let media_id = crate::db::store_media(pool, &meta, opts).await.ok()?;

    if force_add_title_to_poster {
        ensure_add_title_to_poster(pool, media_id.0).await;
    }

    debug!(
        "media_resolve: created sports stub {} ({media_type}) for '{title}' → '{lookup_title}'",
        media_id.0
    );
    Some(media_id.0)
}

#[cfg(test)]
mod prefetch_tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn dmm_candidate_failures_are_not_empty_matches() {
        let pool = PgPool::connect_lazy("postgresql://localhost/test").unwrap();
        pool.close().await;
        let http = reqwest::Client::new();
        let result = search_meta_for_dmm_hashlist(
            &pool,
            &http,
            "Fixture",
            None,
            false,
            None,
            None,
            false,
            None,
            None,
            &DmmRepairs::default(),
        )
        .await;
        assert!(matches!(result, Err(JobError::Db(sqlx::Error::PoolClosed))));
        let fallback = crate::scrapers::metadata::search_dmm_matches(
            &http, &pool, "Fixture", None, "movie", None, None, false,
        )
        .await;
        assert!(matches!(
            fallback,
            Err(JobError::Db(sqlx::Error::PoolClosed))
        ));
    }

    #[tokio::test]
    #[ignore = "requires migrated TEST_DATABASE_URL"]
    async fn dmm_repairs_retry_failures_reuse_success_and_skip_adult_ids() {
        let pool = sqlx::PgPool::connect(&std::env::var("TEST_DATABASE_URL").unwrap())
            .await
            .unwrap();
        let title = format!("Fixture {}", uuid::Uuid::new_v4().simple());
        let ext = format!("tt{}", uuid::Uuid::new_v4().as_u64_pair().0);
        // Reject HTTPS locally so an unnecessary provider call fails this test.
        let proxy = wiremock::MockServer::start().await;
        let http = reqwest::Client::builder()
            .proxy(reqwest::Proxy::all(proxy.uri()).unwrap())
            .build()
            .unwrap();
        let repairs = DmmRepairs::default();
        let import = |key, repairs| {
            try_ensure_media_for_import(
                &pool,
                &http,
                &ext,
                "series",
                key,
                None,
                ImportMediaOverrides {
                    title: Some(&title),
                    year: Some(2002),
                    poster: None,
                    background: None,
                    release_date: None,
                },
                None,
                ImportMode::Checkpointed {
                    repairs,
                    cinemeta: false,
                },
            )
        };
        assert!(matches!(
            import(Some("fixture"), &repairs).await,
            Err(JobError::Http(_))
        ));
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM media WHERE title=$1")
            .bind(&title)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
        let id = import(None, &repairs).await.unwrap().unwrap();
        assert_eq!(import(Some("fixture"), &repairs).await.unwrap(), Some(id));
        let next_run = DmmRepairs::default();
        assert!(matches!(
            import(Some("fixture"), &next_run).await,
            Err(JobError::Http(_))
        ));
        sqlx::query("UPDATE media SET adult=true WHERE id=$1")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            pick_best_dmm_db_candidate(&pool, &title, Some(2002), "series", None)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(import(Some("fixture"), &next_run).await.unwrap(), None);
        sqlx::query("DELETE FROM media WHERE id=$1")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    #[ignore = "requires migrated TEST_DATABASE_URL"]
    async fn dmm_child_failure_rolls_back_parent_before_retry() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&std::env::var("TEST_DATABASE_URL").unwrap())
            .await
            .unwrap();
        let http = reqwest::Client::new();
        let title = format!("DMM {}", uuid::Uuid::new_v4());
        let ext = format!("tt{}", uuid::Uuid::new_v4().as_u64_pair().0);
        let cache = ImportMetadataCache::new();
        let import = || async {
            let repairs = DmmRepairs::default();
            try_ensure_media_for_import(
                &pool,
                &http,
                &ext,
                "movie",
                None,
                None,
                ImportMediaOverrides {
                    title: Some(&title),
                    poster: Some("https://example.org/poster"),
                    background: None,
                    release_date: None,
                    year: Some(2002),
                },
                Some(&cache),
                ImportMode::Checkpointed {
                    repairs: &repairs,
                    cinemeta: false,
                },
            )
            .await
        };
        // Fail first at external ID insertion, then after it has succeeded.
        // Session-local shadow tables keep the failure isolated from other tests.
        for (create, drop_table) in [
            (
                "CREATE TEMP TABLE media_external_id (LIKE public.media_external_id INCLUDING ALL, CHECK(false))",
                "DROP TABLE pg_temp.media_external_id",
            ),
            (
                "CREATE TEMP TABLE media_image (LIKE public.media_image INCLUDING ALL, CHECK(false))",
                "DROP TABLE pg_temp.media_image",
            ),
        ] {
            sqlx::query(create).execute(&pool).await.unwrap();
            let error = import().await.unwrap_err();
            let JobError::Db(error) = error else {
                panic!("{error}")
            };
            assert_eq!(
                error.as_database_error().unwrap().code().as_deref(),
                Some("23514")
            );
            sqlx::query(drop_table).execute(&pool).await.unwrap();
            let count: i64 = sqlx::query_scalar("SELECT count(*) FROM media WHERE title=$1")
                .bind(&title)
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(count, 0);
        }
        let id = import().await.unwrap().unwrap();
        sqlx::query("DELETE FROM media_image WHERE media_id=$1")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(import().await.unwrap(), Some(id));
        let linked:bool=sqlx::query_scalar("SELECT EXISTS(SELECT FROM media_external_id e JOIN media_image i USING(media_id) WHERE e.media_id=$1)")
            .bind(id).fetch_one(&pool).await.unwrap();
        // Break only enrichment; public catalog results must retain the match.
        sqlx::query("CREATE TEMP TABLE media_rating (unrelated int)")
            .execute(&pool)
            .await
            .unwrap();
        let search = |strict| {
            crate::scrapers::metadata::search_import_db_matches(
                &pool,
                &title,
                "movie",
                Some(2002),
                5,
                strict,
            )
        };
        let matches = search(false).await.unwrap();
        assert_eq!(matches[0]["media_id"], id);
        assert!(matches[0]["poster"].is_null());
        assert!(search(true).await.is_err());
        sqlx::query("DELETE FROM media WHERE id=$1")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(linked);
    }

    #[tokio::test]
    #[ignore = "requires migrated TEST_DATABASE_URL"]
    async fn dmm_metadata_write_error_is_not_a_no_match() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .after_connect(|conn, _| {
                Box::pin(async move {
                    sqlx::query("SET default_transaction_read_only = on")
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(&std::env::var("TEST_DATABASE_URL").unwrap())
            .await
            .unwrap();
        let error = try_ensure_media_for_import(
            &pool,
            &reqwest::Client::new(),
            "tmdb:998877665",
            "movie",
            None,
            None,
            ImportMediaOverrides {
                title: Some("DMM write failure fixture"),
                poster: None,
                background: None,
                release_date: None,
                year: Some(2001),
            },
            Some(&ImportMetadataCache::new()),
            ImportMode::Checkpointed {
                repairs: &DmmRepairs::default(),
                cinemeta: false,
            },
        )
        .await
        .unwrap_err();
        let JobError::Db(error) = error else {
            panic!("{error}")
        };
        assert_eq!(
            error.as_database_error().unwrap().code().as_deref(),
            Some("25006")
        );
    }

    #[test]
    fn normalize_bare_tmdb_id() {
        assert_eq!(normalize_contributor_meta_id("603"), "tmdb:603");
        assert_eq!(normalize_contributor_meta_id("tt0111161"), "tt0111161");
    }

    #[test]
    fn collects_primary_and_per_file_prefetch_keys() {
        let files = vec![
            json!({"meta_id": "tt1234567", "meta_type": "movie"}),
            json!({"meta_id": "603", "meta_title": "Episode 2"}),
        ];
        let reqs = collect_import_prefetch_requests("tt999", "series", "Show Name", None, &files);
        assert!(
            reqs.iter()
                .any(|(id, ty, _)| id == "tt999" && ty == "series")
        );
        assert!(
            reqs.iter()
                .any(|(id, ty, _)| id == "tt1234567" && ty == "movie")
        );
        assert!(
            reqs.iter()
                .any(|(id, ty, _)| id == "tmdb:603" && ty == "series")
        );
        assert_eq!(reqs.len(), 3);
    }

    #[test]
    fn skips_prefetch_for_sports_primary() {
        let reqs =
            collect_import_prefetch_requests("tt1", "sports", "Match", Some("football"), &[]);
        assert!(reqs.is_empty());
    }
}
