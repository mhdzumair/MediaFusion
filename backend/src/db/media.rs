use sqlx::PgPool;
use tracing::warn;

use crate::scrapers::SearchMeta;

use super::types::{MediaId, MediaType};

#[derive(sqlx::FromRow)]
pub struct MediaCandidate {
    pub media_id: MediaId,
    pub title: String,
    pub year: Option<i32>,
    pub end_year: Option<i32>,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<String>,
    pub tvdb_id: Option<String>,
    pub mal_id: Option<String>,
    pub kitsu_id: Option<String>,
}

/// Full-text search for media candidates matching `title` and `media_type`.
/// Returns up to 12 candidates ordered by popularity, with all known external IDs.
/// When `year` is set, results are limited to ±1 year and exact-year matches rank first.
pub async fn search_media_candidates(
    pool: &PgPool,
    media_type: &str,
    title: &str,
    year: Option<i32>,
) -> Vec<MediaCandidate> {
    try_search_media_candidates(pool, media_type, title, year, false)
        .await
        .unwrap_or_else(|e| {
            warn!("search_media_candidates title={title}: {e}");
            vec![]
        })
}

pub(crate) async fn try_search_media_candidates(
    pool: &PgPool,
    media_type: &str,
    title: &str,
    year: Option<i32>,
    exclude_adult: bool,
) -> Result<Vec<MediaCandidate>, sqlx::Error> {
    let Some(mt) = MediaType::from_wire(media_type) else {
        return Ok(vec![]);
    };

    sqlx::query_as::<_, MediaCandidate>(
        r#"
        WITH matched AS (
            SELECT m.id
            FROM media m
            WHERE m.type = $1
              AND m.title_tsv @@ plainto_tsquery('simple', $2)
            UNION
            SELECT at.media_id AS id
            FROM aka_title at
            WHERE at.title_tsv @@ plainto_tsquery('simple', $2)
        )
        SELECT
            m.id AS media_id,
            m.title,
            m.year,
            EXTRACT(YEAR FROM m.end_date)::int AS end_year,
            MAX(CASE WHEN mei.provider = 'imdb' THEN mei.external_id END) AS imdb_id,
            MAX(CASE WHEN mei.provider = 'tmdb' THEN mei.external_id END) AS tmdb_id,
            MAX(CASE WHEN mei.provider = 'tvdb' THEN mei.external_id END) AS tvdb_id,
            MAX(CASE WHEN mei.provider = 'mal' THEN mei.external_id END) AS mal_id,
            MAX(CASE WHEN mei.provider = 'kitsu' THEN mei.external_id END) AS kitsu_id
        FROM media m
        INNER JOIN matched mt ON mt.id = m.id
        LEFT JOIN media_external_id mei
               ON mei.media_id = m.id
              AND mei.provider IN ('imdb', 'tmdb', 'tvdb', 'mal', 'kitsu')
        WHERE m.type = $1
          AND (NOT $4 OR m.adult = false)
          AND (
              $3::int IS NULL
              OR (m.year IS NOT NULL AND m.year BETWEEN $3 - 1 AND $3 + 1)
          )
        GROUP BY m.id, m.title, m.year, m.end_date
        ORDER BY
            CASE
                WHEN $3::int IS NULL THEN 0
                WHEN m.year = $3 THEN 0
                WHEN m.year IS NOT NULL THEN 1
                ELSE 2
            END,
            m.popularity DESC NULLS LAST,
            m.id
        LIMIT 12
        "#,
    )
    .bind(mt)
    .bind(title)
    .bind(year)
    .bind(exclude_adult)
    .fetch_all(pool)
    .await
}

/// Load alternate titles for metadata matching (e.g. IMDB AKAs).
pub async fn load_aka_titles(pool: &PgPool, media_id: MediaId) -> Vec<String> {
    try_load_aka_titles(pool, media_id)
        .await
        .unwrap_or_else(|e| {
            warn!("load_aka_titles media_id={media_id}: {e}");
            vec![]
        })
}

pub(crate) async fn try_load_aka_titles(
    pool: &PgPool,
    media_id: MediaId,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT title FROM aka_title WHERE media_id = $1")
        .bind(media_id)
        .fetch_all(pool)
        .await
}

/// Limit extra requests to identified anime/donghua. Prefer romanized and
/// native names over arbitrary localized synonyms.
pub async fn anime_search_titles(pool: &PgPool, media_id: MediaId) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT title FROM (
            SELECT original_title AS title, 1 AS priority FROM media WHERE id = $1
            UNION ALL
            SELECT title, CASE language_code WHEN 'romaji' THEN 0 WHEN 'native' THEN 2 ELSE 3 END
            FROM aka_title WHERE media_id = $1
         ) names
         WHERE title IS NOT NULL AND (
             EXISTS (SELECT 1 FROM media_external_id WHERE media_id = $1
                     AND provider IN ('anilist','mal','kitsu','anidb'))
             OR EXISTS (SELECT 1 FROM aka_title WHERE media_id = $1 AND language_code = 'romaji')
         )
         ORDER BY priority, title LIMIT 12",
    )
    .bind(media_id)
    .fetch_all(pool)
    .await
    .unwrap_or_else(|e| {
        warn!("anime_search_titles media_id={media_id}: {e}");
        vec![]
    })
}

/// Fetch title, year, and imdb_id for a known media_id.
/// Returns None if the row doesn't exist.
pub async fn get_media_meta(
    pool: &PgPool,
    media_id: MediaId,
    imdb_id: &str,
) -> Result<Option<SearchMeta>, Box<dyn std::error::Error + Send + Sync>> {
    let row: Option<(String, Option<i32>)> =
        sqlx::query_as(r#"SELECT title, year FROM media WHERE id = $1 LIMIT 1"#)
            .bind(media_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| format!("get_media_meta: {e}"))?;

    Ok(row.map(|(title, year)| SearchMeta {
        media_id,
        imdb_id: if imdb_id.is_empty() {
            None
        } else {
            Some(imdb_id.to_string())
        },
        title,
        year,
    }))
}

/// Resolve a Stremio video ID to (primary_media_id, related_media_ids).
/// Handles: tt{imdb}, mf{internal_id}, tmdb:{id}, tvdb:{id}, mal:{id}, dl prefix.
/// Returns (MediaId(0), []) if not found.
pub async fn resolve_media_ids(
    pool: &PgPool,
    video_id: &str,
    media_type: &str,
) -> Result<(MediaId, Vec<MediaId>), Box<dyn std::error::Error + Send + Sync>> {
    let Some(mt) = MediaType::from_wire(media_type) else {
        return Ok((MediaId(0), vec![]));
    };

    // mf{internal_id} — direct media.id lookup, no external ID join needed.
    if let Some(raw) = video_id
        .strip_prefix("mf:")
        .or_else(|| video_id.strip_prefix("mf"))
        && let Ok(id) = raw.parse::<i32>()
    {
        let exists: Option<(MediaId,)> = sqlx::query_as(
            "SELECT id FROM media WHERE id = $1 AND type = $2 AND adult = false LIMIT 1",
        )
        .bind(MediaId(id))
        .bind(mt)
        .fetch_optional(pool)
        .await
        .map_err(|e| format!("mf lookup: {e}"))?;
        return Ok(match exists {
            Some((media_id,)) => (media_id, vec![]),
            None => (MediaId(0), vec![]),
        });
    }

    // Determine (provider, external_id) pair for external ID types.
    let (provider, external_id) = if video_id.starts_with("tt") {
        ("imdb", video_id)
    } else if let Some(id) = video_id.strip_prefix("tmdb:") {
        ("tmdb", id)
    } else if let Some(id) = video_id.strip_prefix("tvdb:") {
        ("tvdb", id)
    } else if let Some(id) = video_id.strip_prefix("mal:") {
        ("mal", id)
    } else if let Some(id) = video_id.strip_prefix("kitsu:") {
        ("kitsu", id)
    } else {
        // Unknown prefix — fall back to imdb lookup with the raw value.
        ("imdb", video_id)
    };

    let row: Option<(MediaId,)> = sqlx::query_as(
        r#"
        SELECT m.id FROM media m
        JOIN media_external_id meid ON m.id = meid.media_id
        WHERE meid.provider = $1
          AND meid.external_id = $2
          AND m.type = $3
          AND m.adult = false
        LIMIT 1
        "#,
    )
    .bind(provider)
    .bind(external_id)
    .bind(mt)
    .fetch_optional(pool)
    .await
    .map_err(|e| format!("media lookup: {e}"))?;

    let Some((media_id,)) = row else {
        return Ok((MediaId(0), vec![]));
    };

    let related: Vec<(MediaId,)> = sqlx::query_as(
        r#"
        SELECT m.id FROM media m
        JOIN media_external_id meid ON m.id = meid.media_id
        WHERE meid.provider = $1
          AND meid.external_id = $2
          AND m.type = $3
          AND m.adult = false
          AND m.id != $4
        "#,
    )
    .bind(provider)
    .bind(external_id)
    .bind(mt)
    .bind(media_id)
    .fetch_all(pool)
    .await
    .unwrap_or_else(|e| {
        warn!("related media lookup: {e}");
        vec![]
    });

    let related_ids = related.into_iter().map(|(id,)| id).collect();
    Ok((media_id, related_ids))
}

/// Resolve a browse/search external ID to an internal `media.id`.
///
/// Supports the same formats as the Python `get_media_by_external_id`:
/// `tt*`, `mf:*`, `mftmdb*`, and `provider:id` (e.g. `tmdb:603`, `tvdb:123`).
pub async fn get_media_id_by_external_id(
    pool: &PgPool,
    external_id: &str,
    media_type: Option<&str>,
) -> Result<Option<MediaId>, sqlx::Error> {
    let external_id = external_id.trim();
    if external_id.is_empty() {
        return Ok(None);
    }

    let mt = media_type.and_then(MediaType::from_wire);

    if let Some(raw) = external_id
        .strip_prefix("mf:")
        .or_else(|| external_id.strip_prefix("mf"))
    {
        let Ok(internal_id) = raw.parse::<i32>() else {
            return Ok(None);
        };
        let mid = MediaId(internal_id);
        if let Some(mt) = mt {
            return sqlx::query_scalar(
                "SELECT id FROM media WHERE id = $1 AND type = $2 AND adult = false LIMIT 1",
            )
            .bind(mid)
            .bind(mt)
            .fetch_optional(pool)
            .await;
        }
        return sqlx::query_scalar("SELECT id FROM media WHERE id = $1 AND adult = false LIMIT 1")
            .bind(mid)
            .fetch_optional(pool)
            .await;
    }

    let (provider, provider_external_id): (String, &str) = if external_id.starts_with("tt") {
        ("imdb".to_string(), external_id)
    } else if let Some(id) = external_id.strip_prefix("mftmdb") {
        ("tmdb".to_string(), id)
    } else if let Some((provider, id)) = external_id.split_once(':') {
        (provider.to_ascii_lowercase(), id)
    } else {
        return Ok(None);
    };

    if let Some(mt) = mt {
        sqlx::query_scalar(
            r#"
            SELECT m.id FROM media m
            JOIN media_external_id meid ON m.id = meid.media_id
            WHERE meid.provider = $1
              AND meid.external_id = $2
              AND m.type = $3
              AND m.adult = false
            LIMIT 1
            "#,
        )
        .bind(&provider)
        .bind(provider_external_id)
        .bind(mt)
        .fetch_optional(pool)
        .await
    } else {
        sqlx::query_scalar(
            r#"
            SELECT m.id FROM media m
            JOIN media_external_id meid ON m.id = meid.media_id
            WHERE meid.provider = $1
              AND meid.external_id = $2
              AND m.adult = false
            LIMIT 1
            "#,
        )
        .bind(&provider)
        .bind(provider_external_id)
        .fetch_optional(pool)
        .await
    }
}

/// Delete media rows and all dependent records that lack ON DELETE CASCADE.
pub async fn delete_media_by_ids(pool: &PgPool, ids: &[i32]) -> Result<u64, sqlx::Error> {
    if ids.is_empty() {
        return Ok(0);
    }

    let mut tx = pool.begin().await?;

    sqlx::query(
        "DELETE FROM playback_tracking WHERE stream_id IN (
            SELECT sml.stream_id FROM stream_media_link sml
            WHERE sml.media_id = ANY($1)
            AND NOT EXISTS (
                SELECT 1 FROM stream_media_link sml2
                WHERE sml2.stream_id = sml.stream_id AND sml2.media_id <> ALL($1)
            )
        )",
    )
    .bind(ids)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "DELETE FROM stream WHERE id IN (
            SELECT sml.stream_id FROM stream_media_link sml
            WHERE sml.media_id = ANY($1)
            AND NOT EXISTS (
                SELECT 1 FROM stream_media_link sml2
                WHERE sml2.stream_id = sml.stream_id AND sml2.media_id <> ALL($1)
            )
        )",
    )
    .bind(ids)
    .execute(&mut *tx)
    .await?;

    sqlx::query("DELETE FROM playback_tracking WHERE media_id = ANY($1)")
        .bind(ids)
        .execute(&mut *tx)
        .await?;

    sqlx::query("DELETE FROM watch_history WHERE media_id = ANY($1)")
        .bind(ids)
        .execute(&mut *tx)
        .await?;

    sqlx::query("DELETE FROM provider_metadata WHERE media_id = ANY($1)")
        .bind(ids)
        .execute(&mut *tx)
        .await?;

    sqlx::query(
        "DELETE FROM episode_image WHERE episode_id IN (
            SELECT e.id FROM episode e
            JOIN season s ON e.season_id = s.id
            JOIN series_metadata sm ON s.series_id = sm.id
            WHERE sm.media_id = ANY($1)
        )",
    )
    .bind(ids)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "DELETE FROM episode WHERE season_id IN (
            SELECT s.id FROM season s
            JOIN series_metadata sm ON s.series_id = sm.id
            WHERE sm.media_id = ANY($1)
        )",
    )
    .bind(ids)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "DELETE FROM season WHERE series_id IN (
            SELECT id FROM series_metadata WHERE media_id = ANY($1)
        )",
    )
    .bind(ids)
    .execute(&mut *tx)
    .await?;

    let result = sqlx::query("DELETE FROM media WHERE id = ANY($1)")
        .bind(ids)
        .execute(&mut *tx)
        .await?;

    tx.commit().await?;
    Ok(result.rows_affected())
}
