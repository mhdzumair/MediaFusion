use chrono::NaiveDate;
use sqlx::{PgConnection, PgPool};
use tracing::{debug, warn};

use super::metadata_model::{
    NormalizedCastMember, NormalizedCrewMember, NormalizedEpisode, NormalizedMetadata,
    NormalizedRating, NormalizedSeason, NormalizedTrailer, StoreMediaOpts,
};
use super::types::{MediaId, MediaType};

/// Upsert a single season/episode row for a series that has no external
/// metadata provider (e.g. a sports "stub" series). Without this, `episode`
/// stays empty even though `file_media_link` correctly points at the right
/// season/episode, so the Stremio "videos" list for the series renders empty.
pub async fn upsert_series_episode(
    pool: &PgPool,
    media_id: MediaId,
    season_number: i32,
    episode_number: i32,
    title: &str,
) -> Result<(), sqlx::Error> {
    let season = NormalizedSeason {
        season_number,
        episodes: vec![NormalizedEpisode {
            episode_number,
            title: title.to_string(),
            ..Default::default()
        }],
        ..Default::default()
    };
    upsert_series(
        &mut *pool.acquire().await?,
        media_id,
        std::slice::from_ref(&season),
        false,
        None,
        WritePolicy::BestEffort,
    )
    .await
}

/// Idempotent find-or-create media + linked rows. On existing media, COALESCE-updates
/// scalar fields and upserts children (refresh mode uses the same path).
pub async fn store_media(
    pool: &PgPool,
    meta: &NormalizedMetadata,
    opts: StoreMediaOpts,
) -> Result<MediaId, sqlx::Error> {
    let existing = if let Some(id) = opts.existing_media_id {
        Some(id)
    } else {
        resolve_existing_media(pool, meta).await?
    };

    let media_id = write_media(
        &mut *pool.acquire().await?,
        existing,
        meta,
        &opts,
        WritePolicy::BestEffort,
    )
    .await?;
    if opts.nsfw_scan_on_import {
        let _ = crate::jobs::enqueue::enqueue_simple(
            pool,
            "poster_nsfw_scan",
            &serde_json::json!({"media_id": media_id.0}),
            crate::jobs::enqueue::EnqueueOpts {
                dedupe_key: Some(format!("poster_nsfw:{}", media_id.0)),
                ..Default::default()
            },
        )
        .await;
    }
    Ok(media_id)
}

/// A retry must never see a parent (or provider ID) left by a failed import.
pub(crate) async fn store_dmm_media(
    pool: &PgPool,
    meta: &NormalizedMetadata,
) -> Result<MediaId, sqlx::Error> {
    let existing = resolve_existing_media(pool, meta).await?;
    let mut tx = pool.begin().await?;
    let id = write_media(
        &mut tx,
        existing,
        meta,
        &StoreMediaOpts::default(),
        WritePolicy::Checkpointed,
    )
    .await?;
    tx.commit().await?;
    Ok(id)
}

#[cfg(test)]
#[tokio::test]
#[ignore = "requires migrated TEST_DATABASE_URL"]
async fn dmm_rejects_optional_failures_but_standard_import_continues() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&std::env::var("TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    sqlx::query("CREATE TEMP TABLE aka_title (LIKE public.aka_title INCLUDING ALL, CHECK(title <> 'Rejected'))")
            .execute(&pool).await.unwrap();
    sqlx::query(
        "CREATE TEMP TABLE episode_image (LIKE public.episode_image INCLUDING ALL, CHECK(false))",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut meta = NormalizedMetadata {
        media_type: MediaType::Series,
        title: format!("Fixture {}", uuid::Uuid::new_v4().simple()),
        external_ids: vec![("tmdb".into(), uuid::Uuid::new_v4().to_string())],
        aka_titles: ["Rejected", "Accepted"]
            .map(|title| crate::db::NormalizedAkaTitle {
                title: title.into(),
                language_code: None,
            })
            .to_vec(),
        seasons: vec![NormalizedSeason {
            season_number: 1,
            episodes: vec![
                NormalizedEpisode {
                    episode_number: 1,
                    still_url: Some("https://example.org/still".into()),
                    ..Default::default()
                },
                NormalizedEpisode {
                    episode_number: 2,
                    ..Default::default()
                },
            ],
            ..Default::default()
        }],
        ..Default::default()
    };
    let id = store_media(&pool, &meta, StoreMediaOpts::default())
        .await
        .unwrap();
    let titles = crate::db::media::try_load_aka_titles(&pool, id)
        .await
        .unwrap();
    assert_eq!(titles, ["Accepted"]);
    let episodes: i64 =
            sqlx::query_scalar("SELECT count(*) FROM episode e JOIN season s ON s.id=e.season_id JOIN series_metadata m ON m.id=s.series_id WHERE m.media_id=$1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
    assert_eq!(episodes, 2);
    for table in ["aka_title", "episode_image"] {
        let err = store_dmm_media(&pool, &meta).await.unwrap_err();
        assert_eq!(err.as_database_error().unwrap().table(), Some(table));
        meta.aka_titles.clear();
    }
    sqlx::query("DELETE FROM media WHERE id=$1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
}

#[derive(Clone, Copy, PartialEq)]
enum WritePolicy {
    BestEffort,
    Checkpointed,
}

impl WritePolicy {
    fn optional(self, result: Result<(), sqlx::Error>) -> Result<(), sqlx::Error> {
        match result {
            Err(e) if self == Self::BestEffort => {
                warn!("Optional metadata write failed: {e}");
                Ok(())
            }
            other => other,
        }
    }
}

async fn write_media(
    conn: &mut PgConnection,
    existing: Option<MediaId>,
    meta: &NormalizedMetadata,
    opts: &StoreMediaOpts,
    policy: WritePolicy,
) -> Result<MediaId, sqlx::Error> {
    let media_id = if let Some(media_id) = existing.filter(|id| id.0 > 0) {
        // A checkpointed retry repairs children without overwriting the
        // existing title or visibility with defaults from a sparse match.
        if policy == WritePolicy::BestEffort {
            upsert_media_row(conn, media_id, meta, opts).await?;
        }
        media_id
    } else {
        insert_media_row(conn, meta, opts).await?
    };

    let child = |result| policy.optional(result);
    for (provider, id) in &meta.external_ids {
        child(
            insert_external_id(
                conn,
                media_id.0,
                provider,
                id,
                policy == WritePolicy::Checkpointed,
            )
            .await,
        )?;
    }
    for genre in meta.genres.iter().filter(|g| !g.is_empty()) {
        child(insert_genre_link(conn, media_id.0, genre, meta.media_type).await)?;
    }
    child(upsert_catalogs(conn, media_id.0, &meta.catalogs, policy).await)?;
    for (kind, url) in [
        ("poster", &meta.poster_url),
        ("background", &meta.backdrop_url),
        ("logo", &meta.logo_url),
    ] {
        if let Some(url) = url {
            child(insert_primary_image(conn, media_id.0, kind, url).await)?;
        }
    }
    child(upsert_cast(conn, media_id.0, &meta.cast, policy).await)?;
    child(upsert_crew(conn, media_id.0, &meta.crew, policy).await)?;
    child(upsert_trailers(conn, media_id.0, &meta.trailers, policy).await)?;
    child(upsert_aka_titles(conn, media_id.0, &meta.title, &meta.aka_titles, policy).await)?;
    child(upsert_keywords(conn, media_id.0, &meta.keywords, policy).await)?;
    child(upsert_ratings(conn, media_id.0, &meta.ratings, policy).await)?;
    child(upsert_certificates(conn, media_id.0, &meta.certificates, policy).await)?;
    child(upsert_country(conn, media_id, meta.country.as_deref()).await)?;

    if meta.media_type == MediaType::Series {
        upsert_series(
            conn,
            media_id,
            &meta.seasons,
            opts.is_user_created,
            meta.network.as_deref(),
            policy,
        )
        .await?;
    } else if meta.media_type == MediaType::Movie {
        upsert_movie_metadata(conn, media_id, meta.budget, meta.revenue).await?;
    }

    Ok(media_id)
}

/// Resolve an existing media row via external ids, then exact/fuzzy title match.
pub async fn find_existing_media(
    pool: &PgPool,
    media_type: MediaType,
    title: &str,
    year: Option<i32>,
) -> Option<MediaId> {
    try_find_existing_media(pool, media_type, title, year)
        .await
        .ok()
        .flatten()
}

async fn try_find_existing_media(
    pool: &PgPool,
    media_type: MediaType,
    title: &str,
    year: Option<i32>,
) -> Result<Option<MediaId>, sqlx::Error> {
    let row: Option<(i32,)> = if let Some(y) = year {
        sqlx::query_as(
            "SELECT id FROM media \
             WHERE LOWER(title) = LOWER($1) AND type = $2 \
             AND (year = $3 OR year = $4 OR year IS NULL) LIMIT 1",
        )
        .bind(title)
        .bind(media_type)
        .bind(y)
        .bind(y - 1)
        .fetch_optional(pool)
        .await?
    } else {
        sqlx::query_as("SELECT id FROM media WHERE LOWER(title) = LOWER($1) AND type = $2 LIMIT 1")
            .bind(title)
            .bind(media_type)
            .fetch_optional(pool)
            .await?
    };

    if let Some((id,)) = row {
        return Ok(Some(MediaId(id)));
    }

    // Year-aware fuzzy match: when a year is known, only match rows with a
    // matching or unknown year so same-title/different-year movies don't
    // collapse into one record.
    let fuzzy: Option<(i32, String)> = if let Some(y) = year {
        sqlx::query_as(
            "SELECT id, title FROM media \
             WHERE type = $1 AND title % $2 AND (year = $3 OR year IS NULL) \
             ORDER BY similarity(title, $2) DESC LIMIT 1",
        )
        .bind(media_type)
        .bind(title)
        .bind(y)
        .fetch_optional(pool)
        .await?
    } else {
        sqlx::query_as(
            "SELECT id, title FROM media \
             WHERE type = $1 AND title % $2 \
             ORDER BY similarity(title, $2) DESC LIMIT 1",
        )
        .bind(media_type)
        .bind(title)
        .fetch_optional(pool)
        .await?
    };

    if let Some((id, existing_title)) = fuzzy
        && (media_type != MediaType::Series
            || crate::parser::series_identity::series_editions_match(title, &existing_title))
        && crate::parser::similarity_ratio(title, &existing_title) >= 70
    {
        return Ok(Some(MediaId(id)));
    }

    Ok(None)
}

async fn resolve_existing_media(
    pool: &PgPool,
    meta: &NormalizedMetadata,
) -> Result<Option<MediaId>, sqlx::Error> {
    let wire = meta.media_type.as_wire();
    for (provider, ext_id) in &meta.external_ids {
        if let Some(id) = crate::db::get_media_id_by_external_id(
            pool,
            &format!("{provider}:{ext_id}"),
            Some(wire),
        )
        .await?
        {
            return Ok(Some(id));
        }
        if provider == "imdb"
            && let Some(id) =
                crate::db::get_media_id_by_external_id(pool, ext_id, Some(wire)).await?
        {
            return Ok(Some(id));
        }
    }

    // A new IMDb identity may fill a stub but must never overwrite a
    // different film on the strength of a fuzzy or yearless title match.
    if meta.external_id("imdb").is_some() {
        let Some(year) = meta.year else {
            return Ok(None);
        };
        let id: Option<i32> = sqlx::query_scalar(
            "SELECT min(m.id) FROM media m
             WHERE m.type = $1 AND lower(m.title) = lower($2) AND m.year = $3
             AND NOT EXISTS (SELECT 1 FROM media_external_id e
                             WHERE e.media_id = m.id)
             AND NOT EXISTS (SELECT 1 FROM ambiguous_imdb_link a WHERE a.media_id = m.id)
             HAVING count(*) = 1",
        )
        .bind(meta.media_type)
        .bind(&meta.title)
        .bind(year)
        .fetch_optional(pool)
        .await?;
        return Ok(id.map(MediaId));
    }
    try_find_existing_media(pool, meta.media_type, &meta.title, meta.year).await
}

async fn insert_media_row(
    pool: &mut PgConnection,
    meta: &NormalizedMetadata,
    opts: &StoreMediaOpts,
) -> Result<MediaId, sqlx::Error> {
    let release_date = parse_release_date(meta.release_date.as_deref());
    let end_date = parse_release_date(meta.end_date.as_deref());
    let id: i32 = sqlx::query_scalar(
        r#"
        INSERT INTO media (
            type, title, original_title, year, release_date, end_date,
            description, tagline, runtime_minutes, status, original_language, website,
            adult, popularity, is_blocked, is_public, is_user_created, created_by_user_id,
            is_add_title_to_poster, nudity_status, total_streams, created_at
        )
        VALUES (
            $1, $2, $3, $4, $5, $6,
            $7, $8, $9, $10, $11, $12,
            $13, $14, false, $15, $16, $17,
            $18, $19, 0, NOW()
        )
        RETURNING id
        "#,
    )
    .bind(meta.media_type)
    .bind(&meta.title)
    .bind(&meta.original_title)
    .bind(meta.year)
    .bind(release_date)
    .bind(end_date)
    .bind(&meta.description)
    .bind(&meta.tagline)
    .bind(meta.runtime_minutes)
    .bind(&meta.status)
    .bind(&meta.original_language)
    .bind(&meta.website)
    .bind(meta.adult)
    .bind(meta.popularity)
    .bind(opts.is_public)
    .bind(opts.is_user_created)
    .bind(opts.created_by_user_id)
    .bind(opts.is_add_title_to_poster)
    .bind(meta.nudity_status)
    .fetch_one(pool)
    .await?;

    Ok(MediaId(id))
}

async fn upsert_media_row(
    pool: &mut PgConnection,
    media_id: MediaId,
    meta: &NormalizedMetadata,
    opts: &StoreMediaOpts,
) -> Result<(), sqlx::Error> {
    let release_date = parse_release_date(meta.release_date.as_deref());
    let end_date = parse_release_date(meta.end_date.as_deref());
    sqlx::query(
        r#"
        UPDATE media SET
            title = $2,
            original_title = COALESCE($3, original_title),
            year = COALESCE($4, year),
            release_date = COALESCE($5, release_date),
            end_date = COALESCE($6, end_date),
            description = COALESCE($7, description),
            tagline = COALESCE($8, tagline),
            runtime_minutes = COALESCE($9, runtime_minutes),
            status = COALESCE($10, status),
            original_language = COALESCE($11, original_language),
            website = COALESCE($12, website),
            adult = CASE WHEN $13 THEN true ELSE media.adult END,
            popularity = COALESCE($14, popularity),
            nudity_status = CASE WHEN $15 <> 'UNKNOWN'::nuditystatus THEN $15 ELSE media.nudity_status END,
            is_user_created = CASE WHEN $16 THEN true ELSE is_user_created END,
            created_by_user_id = COALESCE($17, created_by_user_id),
            is_add_title_to_poster = CASE WHEN $18 THEN true ELSE is_add_title_to_poster END,
            is_public = COALESCE($19, is_public),
            last_scraped_at = NOW(),
            updated_at = NOW()
        WHERE id = $1
        "#,
    )
    .bind(media_id)
    .bind(&meta.title)
    .bind(&meta.original_title)
    .bind(meta.year)
    .bind(release_date)
    .bind(end_date)
    .bind(&meta.description)
    .bind(&meta.tagline)
    .bind(meta.runtime_minutes)
    .bind(&meta.status)
    .bind(&meta.original_language)
    .bind(&meta.website)
    .bind(meta.adult)
    .bind(meta.popularity)
    .bind(meta.nudity_status)
    .bind(opts.is_user_created)
    .bind(opts.created_by_user_id)
    .bind(opts.is_add_title_to_poster)
    .bind(opts.is_public)
    .execute(pool)
    .await?;
    Ok(())
}

fn parse_release_date(raw: Option<&str>) -> Option<NaiveDate> {
    raw.and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
}

pub async fn store_external_id(pool: &PgPool, media_id: i32, provider: &str, external_id: &str) {
    if let Ok(mut conn) = pool.acquire().await
        && let Err(e) = insert_external_id(&mut conn, media_id, provider, external_id, false).await
    {
        warn!("store_external_id({provider}, media_id={media_id}): {e}");
    }
}

async fn insert_external_id(
    conn: &mut PgConnection,
    media_id: i32,
    provider: &str,
    external_id: &str,
    strict: bool,
) -> Result<(), sqlx::Error> {
    if external_id.is_empty() {
        return Ok(());
    }
    let result = sqlx::query(
        "INSERT INTO media_external_id (media_id, provider, external_id, created_at) \
         VALUES ($1, $2, $3, NOW()) \
         ON CONFLICT DO NOTHING",
    )
    .bind(media_id)
    .bind(provider)
    .bind(external_id)
    .execute(&mut *conn)
    .await?;
    if strict && result.rows_affected() == 0 {
        // DO NOTHING is only success if this exact association already exists.
        sqlx::query(
            "SELECT 1 FROM media_external_id WHERE media_id=$1 AND provider=$2 AND external_id=$3",
        )
        .bind(media_id)
        .bind(provider)
        .bind(external_id)
        .fetch_one(conn)
        .await?;
    }
    Ok(())
}

/// Assign an external ID to a media row, replacing any prior value for that provider.
///
/// Returns `true` when the media row ends up linked to `external_id` for `provider`.
/// Returns `false` when `external_id` is empty or already belongs to a different media row.
pub async fn set_external_id_for_media(
    pool: &PgPool,
    media_id: i32,
    provider: &str,
    external_id: &str,
) -> bool {
    let provider = provider.to_ascii_lowercase();
    let external_id = external_id.trim();
    if external_id.is_empty() {
        return false;
    }

    let existing_owner: Option<i32> = sqlx::query_scalar(
        "SELECT media_id FROM media_external_id WHERE provider = $1 AND external_id = $2",
    )
    .bind(&provider)
    .bind(external_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();

    if let Some(owner_id) = existing_owner
        && owner_id != media_id
    {
        debug!(
            "set_external_id_for_media: {provider}={external_id} already linked to media {owner_id}, skipping media {media_id}"
        );
        return false;
    }

    if let Err(e) = sqlx::query(
        "DELETE FROM media_external_id WHERE media_id = $1 AND provider = $2 AND external_id != $3",
    )
    .bind(media_id)
    .bind(&provider)
    .bind(external_id)
    .execute(pool)
    .await
    {
        warn!("set_external_id_for_media: delete old {provider} for media {media_id}: {e}");
        return false;
    }

    if existing_owner == Some(media_id) {
        return true;
    }

    match sqlx::query(
        "INSERT INTO media_external_id (media_id, provider, external_id, created_at, updated_at) \
         VALUES ($1, $2, $3, NOW(), NOW()) \
         ON CONFLICT (provider, external_id) DO NOTHING",
    )
    .bind(media_id)
    .bind(&provider)
    .bind(external_id)
    .execute(pool)
    .await
    {
        Ok(_) => true,
        Err(e) => {
            warn!("set_external_id_for_media({provider}, media_id={media_id}): {e}");
            false
        }
    }
}

pub async fn link_genre(pool: &PgPool, media_id: i32, genre_name: &str, media_type: MediaType) {
    if let Ok(mut conn) = pool.acquire().await {
        let _ = insert_genre_link(&mut conn, media_id, genre_name, media_type).await;
    }
}

async fn insert_genre_link(
    conn: &mut PgConnection,
    media_id: i32,
    genre_name: &str,
    media_type: MediaType,
) -> Result<(), sqlx::Error> {
    // INSERT ... DO NOTHING avoids the hot-row lock that DO UPDATE SET name=EXCLUDED.name
    // causes on high-concurrency ingests.  If the row already exists we fall through to SELECT.
    let genre_id: Option<i32> = sqlx::query_scalar(
        "INSERT INTO genre (name) VALUES ($1) ON CONFLICT (name) DO NOTHING RETURNING id",
    )
    .bind(genre_name)
    .fetch_optional(&mut *conn)
    .await?;

    let genre_id = match genre_id {
        Some(id) => id,
        None => {
            sqlx::query_scalar("SELECT id FROM genre WHERE name = $1")
                .bind(genre_name)
                .fetch_one(&mut *conn)
                .await?
        }
    };

    let _ = sqlx::query(
        "INSERT INTO media_genre_link (media_id, genre_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
    )
    .bind(media_id)
    .bind(genre_id)
    .execute(&mut *conn)
    .await?;

    // Register (genre, media_type) pairing. DO NOTHING preserves any admin is_hidden edits.
    let _ = sqlx::query(
        "INSERT INTO genre_media_type (genre_id, media_type) VALUES ($1, $2) \
         ON CONFLICT (genre_id, media_type) DO NOTHING",
    )
    .bind(genre_id)
    .bind(media_type.as_wire())
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn link_to_catalogs(pool: &PgPool, media_id: i32, catalog_ids: &[&str]) {
    try_link_to_catalogs(pool, media_id, catalog_ids).await;
}

/// Like [`link_to_catalogs`], but reports whether every link is in place.
/// An empty list and an already-existing link both count as success.
pub async fn try_link_to_catalogs(pool: &PgPool, media_id: i32, catalog_ids: &[&str]) -> bool {
    let mut ok = true;
    for catalog_name in catalog_ids {
        if catalog_name.is_empty() {
            continue;
        }
        let created = sqlx::query(
            "INSERT INTO catalog (name, display_name, is_system, display_order) \
             VALUES ($1, $1, true, 0) ON CONFLICT (name) DO NOTHING",
        )
        .bind(catalog_name)
        .execute(pool)
        .await;

        let linked = sqlx::query(
            "INSERT INTO media_catalog_link (media_id, catalog_id) \
             SELECT $1, c.id FROM catalog c WHERE c.name = $2 \
             ON CONFLICT DO NOTHING",
        )
        .bind(media_id)
        .bind(catalog_name)
        .execute(pool)
        .await;
        ok &= created.is_ok() && linked.is_ok();
    }
    ok
}

/// Replace all catalog links for a media row with the given catalog names.
pub async fn replace_catalogs_for_media(pool: &PgPool, media_id: i32, catalog_names: &[String]) {
    if let Err(e) = sqlx::query("DELETE FROM media_catalog_link WHERE media_id = $1")
        .bind(media_id)
        .execute(pool)
        .await
    {
        warn!("replace_catalogs_for_media: delete failed for media {media_id}: {e}");
        return;
    }

    let refs: Vec<&str> = catalog_names
        .iter()
        .map(String::as_str)
        .filter(|name| !name.is_empty())
        .collect();
    link_to_catalogs(pool, media_id, &refs).await;
}

async fn upsert_catalogs(
    conn: &mut PgConnection,
    media_id: i32,
    catalogs: &[String],
    policy: WritePolicy,
) -> Result<(), sqlx::Error> {
    for name in catalogs {
        if name.is_empty() {
            continue;
        }
        policy.optional(
            async {
                sqlx::query(
                    "INSERT INTO catalog (name, display_name, is_system, display_order) \
             VALUES ($1, $1, true, 0) ON CONFLICT (name) DO NOTHING",
                )
                .bind(name)
                .execute(&mut *conn)
                .await?;

                let _ = sqlx::query(
                    "INSERT INTO media_catalog_link (media_id, catalog_id) \
             SELECT $1, c.id FROM catalog c WHERE c.name = $2 \
             ON CONFLICT DO NOTHING",
                )
                .bind(media_id)
                .bind(name)
                .execute(&mut *conn)
                .await?;
                Ok(())
            }
            .await,
        )?;
    }
    Ok(())
}

pub async fn upsert_primary_image(pool: &PgPool, media_id: i32, image_type: &str, url: &str) {
    if let Ok(mut conn) = pool.acquire().await
        && let Err(e) = insert_primary_image(&mut conn, media_id, image_type, url).await
    {
        warn!("upsert_primary_image({image_type}, media_id={media_id}): {e}");
    }
}

async fn insert_primary_image(
    conn: &mut PgConnection,
    media_id: i32,
    image_type: &str,
    url: &str,
) -> Result<(), sqlx::Error> {
    if url.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO media_image \
         (media_id, provider_id, image_type, url, is_primary, display_order) \
         VALUES ($1, 1, $2, $3, true, 0) \
         ON CONFLICT (media_id, provider_id, image_type, url) DO NOTHING",
    )
    .bind(media_id)
    .bind(image_type)
    .bind(url)
    .execute(conn)
    .await?;
    Ok(())
}

async fn upsert_series(
    pool: &mut PgConnection,
    media_id: MediaId,
    seasons: &[NormalizedSeason],
    user_created_episodes: bool,
    network: Option<&str>,
    policy: WritePolicy,
) -> Result<(), sqlx::Error> {
    let total_seasons = seasons.len() as i32;
    let total_episodes: i32 = seasons.iter().map(|s| s.episodes.len() as i32).sum();

    let series_id: i32 = sqlx::query_scalar(
        r#"
        INSERT INTO series_metadata (media_id, total_seasons, total_episodes, network, created_at)
        VALUES ($1, $2, $3, $4, NOW())
        ON CONFLICT (media_id) DO UPDATE SET
            total_seasons = GREATEST(series_metadata.total_seasons, EXCLUDED.total_seasons),
            total_episodes = GREATEST(series_metadata.total_episodes, EXCLUDED.total_episodes),
            network = COALESCE(EXCLUDED.network, series_metadata.network),
            updated_at = NOW()
        RETURNING id
        "#,
    )
    .bind(media_id)
    .bind(total_seasons)
    .bind(total_episodes)
    .bind(network)
    .fetch_one(&mut *pool)
    .await?;

    for season in seasons {
        upsert_season(pool, series_id, season, user_created_episodes, policy).await?;
    }

    sqlx::query(
        r#"
        UPDATE series_metadata SET
            total_seasons = (SELECT COUNT(*)::int FROM season WHERE series_id = $1),
            total_episodes = (
                SELECT COUNT(*)::int FROM episode e
                JOIN season s ON e.season_id = s.id
                WHERE s.series_id = $1
            ),
            updated_at = NOW()
        WHERE id = $1
        "#,
    )
    .bind(series_id)
    .execute(pool)
    .await?;

    Ok(())
}

async fn upsert_season(
    pool: &mut PgConnection,
    series_id: i32,
    season: &NormalizedSeason,
    user_created_episodes: bool,
    policy: WritePolicy,
) -> Result<(), sqlx::Error> {
    let air_date = parse_release_date(season.air_date.as_deref());
    let episode_count = season.episodes.len() as i32;

    let season_id: i32 = sqlx::query_scalar(
        r#"
        INSERT INTO season (series_id, season_number, name, overview, air_date, episode_count)
        VALUES ($1, $2, $3, $4, $5, $6)
        ON CONFLICT (series_id, season_number) DO UPDATE SET
            name = COALESCE(EXCLUDED.name, season.name),
            overview = COALESCE(EXCLUDED.overview, season.overview),
            air_date = COALESCE(EXCLUDED.air_date, season.air_date),
            episode_count = GREATEST(season.episode_count, EXCLUDED.episode_count)
        RETURNING id
        "#,
    )
    .bind(series_id)
    .bind(season.season_number)
    .bind(&season.name)
    .bind(&season.overview)
    .bind(air_date)
    .bind(episode_count)
    .fetch_one(&mut *pool)
    .await?;

    for ep in &season.episodes {
        upsert_episode(pool, season_id, ep, user_created_episodes, policy).await?;
    }

    sqlx::query(
        "UPDATE season SET episode_count = \
         (SELECT COUNT(*)::int FROM episode e WHERE e.season_id = $1) \
         WHERE id = $1",
    )
    .bind(season_id)
    .execute(pool)
    .await?;

    Ok(())
}

async fn upsert_episode(
    pool: &mut PgConnection,
    season_id: i32,
    ep: &super::metadata_model::NormalizedEpisode,
    user_created: bool,
    policy: WritePolicy,
) -> Result<(), sqlx::Error> {
    let air_date = parse_release_date(ep.air_date.as_deref());
    let title = if ep.title.is_empty() {
        format!("Episode {}", ep.episode_number)
    } else {
        ep.title.clone()
    };

    let episode_id: i32 = sqlx::query_scalar(
        r#"
        INSERT INTO episode (
            season_id, episode_number, title, overview, air_date, runtime_minutes,
            imdb_id, tmdb_id, tvdb_id,
            is_user_created, is_user_addition, created_at, updated_at
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, false, NOW(), NOW())
        ON CONFLICT (season_id, episode_number) DO UPDATE SET
            title = CASE WHEN episode.is_user_created THEN episode.title ELSE EXCLUDED.title END,
            overview = COALESCE(EXCLUDED.overview, episode.overview),
            air_date = COALESCE(EXCLUDED.air_date, episode.air_date),
            runtime_minutes = COALESCE(EXCLUDED.runtime_minutes, episode.runtime_minutes),
            imdb_id = COALESCE(episode.imdb_id, EXCLUDED.imdb_id),
            tmdb_id = COALESCE(episode.tmdb_id, EXCLUDED.tmdb_id),
            tvdb_id = COALESCE(episode.tvdb_id, EXCLUDED.tvdb_id),
            updated_at = NOW()
        RETURNING id
        "#,
    )
    .bind(season_id)
    .bind(ep.episode_number)
    .bind(&title)
    .bind(&ep.overview)
    .bind(air_date)
    .bind(ep.runtime_minutes)
    .bind(&ep.imdb_id)
    .bind(ep.tmdb_id)
    .bind(ep.tvdb_id)
    .bind(user_created)
    .fetch_one(&mut *pool)
    .await?;

    if let Some(ref still) = ep.still_url {
        policy.optional(
            sqlx::query(
                "INSERT INTO episode_image \
             (episode_id, provider_id, image_type, url, is_primary) \
             VALUES ($1, 1, 'still', $2, true) \
             ON CONFLICT (episode_id, provider_id, image_type, url) DO NOTHING",
            )
            .bind(episode_id)
            .bind(still)
            .execute(pool)
            .await
            .map(|_| ()),
        )?;
    }

    Ok(())
}

async fn upsert_cast(
    conn: &mut PgConnection,
    media_id: i32,
    cast: &[NormalizedCastMember],
    policy: WritePolicy,
) -> Result<(), sqlx::Error> {
    if cast.is_empty() {
        return Ok(());
    }
    sqlx::query("DELETE FROM media_cast WHERE media_id = $1")
        .bind(media_id)
        .execute(&mut *conn)
        .await?;

    for member in cast {
        policy.optional(
            async {
                let person_id = resolve_person_id(conn, member).await?;
                let _ = sqlx::query(
                    "INSERT INTO media_cast (media_id, person_id, character, display_order) \
             VALUES ($1, $2, $3, $4)",
                )
                .bind(media_id)
                .bind(person_id)
                .bind(&member.character)
                .bind(member.order)
                .execute(&mut *conn)
                .await?;
                Ok(())
            }
            .await,
        )?;
    }
    Ok(())
}

async fn resolve_person_id(
    conn: &mut PgConnection,
    member: &NormalizedCastMember,
) -> Result<i32, sqlx::Error> {
    if let Some(tmdb_id) = member.tmdb_id {
        return sqlx::query_scalar(
            r#"
            INSERT INTO person (name, tmdb_id, profile_url, created_at, updated_at)
            VALUES ($1, $2, $3, NOW(), NOW())
            ON CONFLICT (tmdb_id) DO UPDATE SET
                name = EXCLUDED.name,
                profile_url = COALESCE(EXCLUDED.profile_url, person.profile_url),
                updated_at = NOW()
            RETURNING id
            "#,
        )
        .bind(&member.name)
        .bind(tmdb_id)
        .bind(&member.profile_url)
        .fetch_one(conn)
        .await;
    }

    if let Some(id) = sqlx::query_scalar(
        "SELECT id FROM person WHERE lower(name) = lower($1) ORDER BY id LIMIT 1",
    )
    .bind(&member.name)
    .fetch_optional(&mut *conn)
    .await?
    {
        return Ok(id);
    }

    sqlx::query_scalar(
        r#"
        INSERT INTO person (name, profile_url, created_at, updated_at)
        VALUES ($1, $2, NOW(), NOW())
        RETURNING id
        "#,
    )
    .bind(&member.name)
    .bind(&member.profile_url)
    .fetch_one(conn)
    .await
}

async fn upsert_trailers(
    conn: &mut PgConnection,
    media_id: i32,
    trailers: &[NormalizedTrailer],
    policy: WritePolicy,
) -> Result<(), sqlx::Error> {
    if trailers.is_empty() {
        return Ok(());
    }
    let _ = sqlx::query("DELETE FROM media_trailer WHERE media_id = $1")
        .bind(media_id)
        .execute(&mut *conn)
        .await?;

    for trailer in trailers {
        policy.optional(
            sqlx::query(
                r#"
            INSERT INTO media_trailer (
                media_id, video_key, site, name, trailer_type,
                is_official, is_primary, size, created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, NOW(), NOW())
            ON CONFLICT (media_id, video_key, site) DO UPDATE SET
                name = COALESCE(EXCLUDED.name, media_trailer.name),
                trailer_type = EXCLUDED.trailer_type,
                is_official = EXCLUDED.is_official,
                is_primary = EXCLUDED.is_primary,
                updated_at = NOW()
            "#,
            )
            .bind(media_id)
            .bind(&trailer.video_key)
            .bind(&trailer.site)
            .bind(&trailer.name)
            .bind(&trailer.trailer_type)
            .bind(trailer.is_official)
            .bind(trailer.is_primary)
            .bind(trailer.size)
            .execute(&mut *conn)
            .await
            .map(|_| ()),
        )?;
    }
    Ok(())
}

async fn upsert_country(
    conn: &mut PgConnection,
    media_id: MediaId,
    country: Option<&str>,
) -> Result<(), sqlx::Error> {
    let Some(country) = country.filter(|c| !c.is_empty()) else {
        return Ok(());
    };
    let _ = sqlx::query(
        r#"
        INSERT INTO tv_metadata (media_id, country, created_at)
        VALUES ($1, $2, NOW())
        ON CONFLICT (media_id) DO UPDATE SET
            country = COALESCE(EXCLUDED.country, tv_metadata.country),
            updated_at = NOW()
        "#,
    )
    .bind(media_id)
    .bind(country)
    .execute(conn)
    .await?;
    Ok(())
}

async fn upsert_movie_metadata(
    pool: &mut PgConnection,
    media_id: MediaId,
    budget: Option<i64>,
    revenue: Option<i64>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        INSERT INTO movie_metadata (media_id, budget, revenue, created_at)
        VALUES ($1, $2, $3, NOW())
        ON CONFLICT (media_id) DO UPDATE SET
            budget = COALESCE(EXCLUDED.budget, movie_metadata.budget),
            revenue = COALESCE(EXCLUDED.revenue, movie_metadata.revenue),
            updated_at = NOW()
        "#,
    )
    .bind(media_id)
    .bind(budget)
    .bind(revenue)
    .execute(pool)
    .await?;
    Ok(())
}

async fn upsert_aka_titles(
    conn: &mut PgConnection,
    media_id: i32,
    primary_title: &str,
    aka_titles: &[super::metadata_model::NormalizedAkaTitle],
    policy: WritePolicy,
) -> Result<(), sqlx::Error> {
    if aka_titles.is_empty() {
        return Ok(());
    }
    let _ = sqlx::query("DELETE FROM aka_title WHERE media_id = $1")
        .bind(media_id)
        .execute(&mut *conn)
        .await?;

    let primary = primary_title.to_ascii_lowercase();
    for aka in aka_titles {
        if aka.title.is_empty() || aka.title.to_ascii_lowercase() == primary {
            continue;
        }
        policy.optional(
            sqlx::query(
                "INSERT INTO aka_title (media_id, title, language_code) \
             VALUES ($1, $2, $3) ON CONFLICT (media_id, title) DO NOTHING",
            )
            .bind(media_id)
            .bind(&aka.title)
            .bind(&aka.language_code)
            .execute(&mut *conn)
            .await
            .map(|_| ()),
        )?;
    }
    Ok(())
}

async fn upsert_keywords(
    conn: &mut PgConnection,
    media_id: i32,
    keywords: &[String],
    policy: WritePolicy,
) -> Result<(), sqlx::Error> {
    if keywords.is_empty() {
        return Ok(());
    }
    let _ = sqlx::query("DELETE FROM media_keyword_link WHERE media_id = $1")
        .bind(media_id)
        .execute(&mut *conn)
        .await?;

    for keyword in keywords {
        if keyword.is_empty() {
            continue;
        }
        policy.optional(
            async {
                let kid: i32 = sqlx::query_scalar(
                    "INSERT INTO keyword (name) VALUES ($1) \
             ON CONFLICT (name) DO UPDATE SET name = EXCLUDED.name \
             RETURNING id",
                )
                .bind(keyword)
                .fetch_one(&mut *conn)
                .await?;
                let _ = sqlx::query(
                    "INSERT INTO media_keyword_link (media_id, keyword_id) \
                 VALUES ($1, $2) ON CONFLICT DO NOTHING",
                )
                .bind(media_id)
                .bind(kid)
                .execute(&mut *conn)
                .await?;
                Ok(())
            }
            .await,
        )?;
    }
    Ok(())
}

async fn ensure_rating_provider(
    conn: &mut PgConnection,
    name: &str,
    max_rating: f64,
) -> Result<i32, sqlx::Error> {
    sqlx::query_scalar(
        r#"
        INSERT INTO rating_provider (name, display_name, max_rating, is_percentage, is_active, display_order)
        VALUES ($1, $1, $2, false, true, 0)
        ON CONFLICT (name) DO UPDATE SET name = EXCLUDED.name
        RETURNING id
        "#,
    )
    .bind(name)
    .bind(max_rating)
    .fetch_one(conn)
    .await
}

async fn upsert_ratings(
    conn: &mut PgConnection,
    media_id: i32,
    ratings: &[NormalizedRating],
    policy: WritePolicy,
) -> Result<(), sqlx::Error> {
    for rating in ratings {
        if rating.rating <= 0.0 {
            continue;
        }
        let max = match rating.provider.as_str() {
            "mal" | "kitsu" | "anilist" => 10.0,
            _ => 10.0,
        };
        policy.optional(
            async {
                let provider_id = ensure_rating_provider(conn, &rating.provider, max).await?;
                let _ = sqlx::query(
                    r#"
            INSERT INTO media_rating (
                media_id, rating_provider_id, rating, vote_count, rating_type,
                fetched_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, NOW(), NOW())
            ON CONFLICT (media_id, rating_provider_id, rating_type) DO UPDATE SET
                rating = EXCLUDED.rating,
                vote_count = COALESCE(EXCLUDED.vote_count, media_rating.vote_count),
                updated_at = NOW()
            "#,
                )
                .bind(media_id)
                .bind(provider_id)
                .bind(rating.rating)
                .bind(rating.vote_count)
                .bind(&rating.rating_type)
                .execute(&mut *conn)
                .await?;
                Ok(())
            }
            .await,
        )?;
    }
    Ok(())
}

async fn upsert_certificates(
    conn: &mut PgConnection,
    media_id: i32,
    certificates: &[String],
    policy: WritePolicy,
) -> Result<(), sqlx::Error> {
    if certificates.is_empty() {
        return Ok(());
    }
    let _ = sqlx::query("DELETE FROM media_parental_certificate_link WHERE media_id = $1")
        .bind(media_id)
        .execute(&mut *conn)
        .await?;

    for cert in certificates {
        if cert.is_empty() {
            continue;
        }
        policy.optional(
            async {
                let cid: i32 = sqlx::query_scalar(
                    "INSERT INTO parental_certificate (name) VALUES ($1) \
             ON CONFLICT (name) DO UPDATE SET name = EXCLUDED.name \
             RETURNING id",
                )
                .bind(cert)
                .fetch_one(&mut *conn)
                .await?;
                let _ = sqlx::query(
                    "INSERT INTO media_parental_certificate_link (media_id, certificate_id) \
                 VALUES ($1, $2) ON CONFLICT DO NOTHING",
                )
                .bind(media_id)
                .bind(cid)
                .execute(&mut *conn)
                .await?;
                Ok(())
            }
            .await,
        )?;
    }
    Ok(())
}

async fn upsert_crew(
    conn: &mut PgConnection,
    media_id: i32,
    crew: &[NormalizedCrewMember],
    policy: WritePolicy,
) -> Result<(), sqlx::Error> {
    if crew.is_empty() {
        return Ok(());
    }
    sqlx::query("DELETE FROM media_crew WHERE media_id = $1")
        .bind(media_id)
        .execute(&mut *conn)
        .await?;

    for member in crew {
        policy.optional(
            async {
                let person_id = resolve_crew_person_id(conn, member).await?;
                let _ = sqlx::query(
                    "INSERT INTO media_crew (media_id, person_id, department, job) \
             VALUES ($1, $2, $3, $4)",
                )
                .bind(media_id)
                .bind(person_id)
                .bind(&member.department)
                .bind(&member.job)
                .execute(&mut *conn)
                .await?;
                Ok(())
            }
            .await,
        )?;
    }
    Ok(())
}

async fn resolve_crew_person_id(
    conn: &mut PgConnection,
    member: &NormalizedCrewMember,
) -> Result<i32, sqlx::Error> {
    if let Some(tmdb_id) = member.tmdb_id {
        return sqlx::query_scalar(
            r#"
            INSERT INTO person (name, tmdb_id, profile_url, created_at, updated_at)
            VALUES ($1, $2, $3, NOW(), NOW())
            ON CONFLICT (tmdb_id) DO UPDATE SET
                name = EXCLUDED.name,
                profile_url = COALESCE(EXCLUDED.profile_url, person.profile_url),
                updated_at = NOW()
            RETURNING id
            "#,
        )
        .bind(&member.name)
        .bind(tmdb_id)
        .bind(&member.profile_url)
        .fetch_one(conn)
        .await;
    }

    if let Some(ref imdb_id) = member.imdb_id
        && let Some(id) = sqlx::query_scalar("SELECT id FROM person WHERE imdb_id = $1 LIMIT 1")
            .bind(imdb_id)
            .fetch_optional(&mut *conn)
            .await?
    {
        return Ok(id);
    }

    if let Some(id) = sqlx::query_scalar(
        "SELECT id FROM person WHERE lower(name) = lower($1) ORDER BY id LIMIT 1",
    )
    .bind(&member.name)
    .fetch_optional(&mut *conn)
    .await?
    {
        return Ok(id);
    }

    sqlx::query_scalar(
        r#"
        INSERT INTO person (name, profile_url, created_at, updated_at)
        VALUES ($1, $2, NOW(), NOW())
        RETURNING id
        "#,
    )
    .bind(&member.name)
    .bind(&member.profile_url)
    .fetch_one(conn)
    .await
}
