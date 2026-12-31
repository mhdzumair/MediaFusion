//! IMDb / Cinemeta metadata provider.

use std::collections::HashMap;

use serde_json::Value;

use crate::db::{MediaType, NormalizedEpisode, NormalizedMetadata, NormalizedSeason};

use super::{FetchCtx, MIN_TITLE_SIMILARITY, MetadataMatch, year_matches};

pub async fn fetch_by_id(
    http: &reqwest::Client,
    ctx: &FetchCtx<'_>,
    imdb_id: &str,
    is_series: bool,
) -> Option<NormalizedMetadata> {
    if ctx.tmdb_api_key.is_some()
        && let Some(meta) =
            super::tmdb::find_by_external(http, ctx, "imdb_id", imdb_id, is_series).await
    {
        return Some(meta);
    }

    if ctx.cinemeta_fallback {
        return try_cinemeta_fetch(http, imdb_id, is_series)
            .await
            .ok()
            .flatten();
    }
    None
}

pub(super) async fn try_cinemeta_fetch(
    http: &reqwest::Client,
    imdb_id: &str,
    is_series: bool,
) -> Result<Option<NormalizedMetadata>, super::JobError> {
    let kind = if is_series { "series" } else { "movie" };
    let url = format!("https://v3-cinemeta.strem.io/meta/{kind}/{imdb_id}.json");
    let Some(data) =
        super::provider_json(http.get(&url).timeout(std::time::Duration::from_secs(10))).await?
    else {
        return Ok(None);
    };
    let meta = data.get("meta").ok_or_else(super::invalid_response)?;
    if meta.is_null() {
        return Ok(None);
    }
    parse_cinemeta_meta(meta, imdb_id, is_series)
        .map(Some)
        .ok_or_else(super::invalid_response)
}

fn parse_cinemeta_meta(meta: &Value, imdb_id: &str, is_series: bool) -> Option<NormalizedMetadata> {
    let title = meta["name"].as_str()?.to_string();
    let year = cinemeta_year(meta);

    let genres: Vec<String> = meta["genre"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|g| g.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let mut seasons = vec![];
    if is_series {
        seasons = videos_to_seasons(meta);
    }

    Some(NormalizedMetadata {
        media_type: if is_series {
            MediaType::Series
        } else {
            MediaType::Movie
        },
        title,
        original_title: None,
        year,
        description: meta["description"].as_str().map(str::to_string),
        tagline: None,
        release_date: meta["released"].as_str().map(str::to_string),
        runtime_minutes: meta["runtime"].as_str().and_then(|r| r.parse().ok()),
        original_language: None,
        status: None,
        poster_url: meta["poster"].as_str().map(str::to_string),
        backdrop_url: meta["background"].as_str().map(str::to_string),
        logo_url: None,
        genres,
        external_ids: vec![("imdb".to_string(), imdb_id.to_string())],
        catalogs: vec![],
        seasons,
        ..Default::default()
    })
}

/// Group Cinemeta `meta.videos[]` by season number into normalized seasons/episodes.
pub fn videos_to_seasons(meta: &Value) -> Vec<NormalizedSeason> {
    let videos = match meta["videos"].as_array() {
        Some(v) if !v.is_empty() => v,
        _ => return vec![],
    };

    let mut by_season: HashMap<i32, Vec<NormalizedEpisode>> = HashMap::new();
    for video in videos {
        let season_number = video["season"].as_i64().unwrap_or(1) as i32;
        let episode_number = video["episode"].as_i64().unwrap_or(1) as i32;
        let title = video["title"]
            .as_str()
            .or_else(|| video["name"].as_str())
            .unwrap_or("Episode")
            .to_string();
        let ep = NormalizedEpisode {
            episode_number,
            title,
            overview: video["overview"].as_str().map(str::to_string),
            air_date: video["released"].as_str().map(str::to_string),
            runtime_minutes: None,
            still_url: video["thumbnail"].as_str().map(str::to_string),
            imdb_id: video["id"].as_str().map(str::to_string),
            tmdb_id: None,
            tvdb_id: None,
        };
        by_season.entry(season_number).or_default().push(ep);
    }

    let mut seasons: Vec<NormalizedSeason> = by_season
        .into_iter()
        .map(|(season_number, mut episodes)| {
            episodes.sort_by_key(|e| e.episode_number);
            NormalizedSeason {
                season_number,
                name: Some(format!("Season {season_number}")),
                overview: None,
                air_date: None,
                episodes,
            }
        })
        .collect();
    seasons.sort_by_key(|s| s.season_number);
    seasons
}

pub async fn search(
    http: &reqwest::Client,
    title: &str,
    year: Option<i32>,
    is_series: bool,
    limit: usize,
) -> Vec<MetadataMatch> {
    try_search(http, title, year, is_series, limit)
        .await
        .unwrap_or_default()
}

pub(super) async fn try_search(
    http: &reqwest::Client,
    title: &str,
    year: Option<i32>,
    is_series: bool,
    limit: usize,
) -> Result<Vec<MetadataMatch>, super::JobError> {
    let kind = if is_series { "series" } else { "movie" };
    let encoded = urlencoding::encode(title);
    let url = format!("https://v3-cinemeta.strem.io/catalog/{kind}/top/search={encoded}.json");

    let data = super::provider_json(http.get(&url).timeout(std::time::Duration::from_secs(10)))
        .await?
        .ok_or_else(super::invalid_response)?;
    let metas = data["metas"]
        .as_array()
        .ok_or_else(super::invalid_response)?;

    Ok(rank_candidates(metas, title, year, is_series, limit))
}

/// Cinemeta usually leaves `year` null and puts the year in `releaseInfo`
/// ("2026", or "2019-2022" / "2019–" for series).
fn cinemeta_year(meta: &Value) -> Option<i32> {
    ["year", "releaseInfo"].iter().find_map(|key| {
        let value = &meta[*key];
        value.as_i64().map(|y| y as i32).or_else(|| {
            let digits: String = value
                .as_str()?
                .trim()
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            (digits.len() == 4).then(|| digits.parse().ok())?
        })
    })
}

/// Dubs are often posted with the year of the dub, a few years after the film.
const LATE_RELEASE_YEARS: i32 = 3;

/// Best candidates first: films from the right year, then exact-title films
/// that are at most `LATE_RELEASE_YEARS` older than the release.
fn rank_candidates(
    metas: &[Value],
    title: &str,
    year: Option<i32>,
    is_series: bool,
    limit: usize,
) -> Vec<MetadataMatch> {
    let mut ranked: Vec<(bool, std::cmp::Reverse<u32>, MetadataMatch)> = Vec::new();
    for m in metas {
        let title_str = m["name"].as_str().unwrap_or("").to_string();
        if is_series && !crate::parser::series_identity::series_editions_match(title, &title_str) {
            continue;
        }

        let item_year = cinemeta_year(m);
        let mut sim = crate::parser::similarity_ratio(title, &title_str);
        // Later seasons carry a later year than the series' first one.
        let running_series = is_series && year.zip(item_year).is_some_and(|(q, i)| i <= q);
        let late = !running_series && !year_matches(year, item_year);
        if late {
            let gap = year.zip(item_year).map_or(0, |(q, i)| q - i);
            if is_series || sim < 100 || !(0..=LATE_RELEASE_YEARS).contains(&gap) {
                continue;
            }
        } else if year.is_some() && item_year == year {
            // Word matching scores "Savithri" / "Savithiri" as different words.
            // Accept a small spelling difference only in the very same year.
            sim = sim.max(spelling_similarity(title, &title_str));
        }
        if sim < MIN_TITLE_SIMILARITY {
            continue;
        }

        let external_id = match m["id"].as_str() {
            Some(id) if !id.is_empty() => id.to_string(),
            _ => continue,
        };
        let poster_url = m["poster"].as_str().map(str::to_string);

        ranked.push((
            late,
            std::cmp::Reverse(sim),
            MetadataMatch {
                provider: "imdb".to_string(),
                external_id,
                title: title_str,
                year: item_year,
                poster_url,
            },
        ));
    }
    // Stable sort: Cinemeta's own order decides ties.
    ranked.sort_by_key(|(late, sim, _)| (*late, *sim));
    ranked.into_iter().take(limit).map(|(_, _, m)| m).collect()
}

/// 0-100 letter-level similarity, or 0 unless the titles differ by at most two
/// letters. Sequel numbers must be identical, and short titles never qualify.
fn spelling_similarity(a: &str, b: &str) -> u32 {
    fn words(s: &str) -> Vec<String> {
        s.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_string)
            .collect()
    }
    fn numbers(words: &[String]) -> Vec<&String> {
        words
            .iter()
            .filter(|w| {
                w.chars().any(|c| c.is_ascii_digit()) || w.chars().all(|c| "ivx".contains(c))
            })
            .collect()
    }

    let (wa, wb) = (words(a), words(b));
    if numbers(&wa) != numbers(&wb) {
        return 0;
    }
    let (ja, jb) = (wa.concat(), wb.concat());
    if ja.chars().count().min(jb.chars().count()) < 8 || strsim::levenshtein(&ja, &jb) > 2 {
        return 0;
    }
    let sim = (strsim::normalized_levenshtein(&ja, &jb) * 100.0) as u32;
    if sim >= 85 { sim } else { 0 }
}

pub async fn search_single(
    http: &reqwest::Client,
    title: &str,
    year: Option<i32>,
    is_series: bool,
) -> Option<MetadataMatch> {
    search(http, title, year, is_series, 1)
        .await
        .into_iter()
        .next()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cinemeta_videos_grouped_into_seasons() {
        let meta = json!({
            "videos": [
                {"season": 1, "episode": 1, "title": "Ep 1", "id": "tt1"},
                {"season": 1, "episode": 2, "title": "Ep 2", "id": "tt2"},
                {"season": 2, "episode": 1, "title": "S2E1", "id": "tt3"}
            ]
        });
        let seasons = videos_to_seasons(&meta);
        assert_eq!(seasons.len(), 2);
        assert_eq!(seasons[0].episodes.len(), 2);
        assert_eq!(seasons[1].season_number, 2);
    }

    fn pick(title: &str, year: i32, metas: Value) -> Option<String> {
        rank_candidates(metas.as_array().unwrap(), title, Some(year), false, 1)
            .pop()
            .map(|m| m.external_id)
    }

    #[test]
    fn cinemeta_year_falls_back_to_release_info() {
        assert_eq!(
            cinemeta_year(&json!({"year": null, "releaseInfo": "2026"})),
            Some(2026)
        );
        assert_eq!(
            cinemeta_year(&json!({"releaseInfo": "2019\u{2013}2022"})),
            Some(2019)
        );
        assert_eq!(cinemeta_year(&json!({"year": "2020-2021"})), Some(2020));
        assert_eq!(cinemeta_year(&json!({"year": 1999})), Some(1999));
        assert_eq!(cinemeta_year(&json!({"releaseInfo": ""})), None);
    }

    #[test]
    fn misspelled_title_matches_film_of_the_right_year() {
        let metas = json!([
            {"id": "tt0187486", "name": "Sathyavan Savithri", "releaseInfo": "1977"},
            {"id": "tt38123579", "name": "Sathyavan Savithiri", "releaseInfo": "2026"},
            {"id": "tt14288528", "name": "Sathyavan Savithri", "releaseInfo": "2007"}
        ]);
        assert_eq!(
            pick("Sathyavan Savithri", 2026, metas).as_deref(),
            Some("tt38123579")
        );
    }

    #[test]
    fn spelling_tolerance_needs_the_exact_year() {
        let metas = json!([{"id": "tt1", "name": "Narasimham", "releaseInfo": "2000"}]);
        assert_eq!(pick("Narasimha", 1999, metas.clone()), None);
        assert_eq!(pick("Narasimha", 2000, metas).as_deref(), Some("tt1"));
    }

    #[test]
    fn old_film_with_same_title_is_rejected() {
        let metas = json!([{"id": "tt1", "name": "Magudi", "releaseInfo": "1984"}]);
        assert_eq!(pick("Magudi", 2025, metas), None);
    }

    #[test]
    fn late_dub_matches_only_with_exact_title() {
        let metas = json!([{"id": "tt1", "name": "Iravan", "releaseInfo": "2023"}]);
        assert_eq!(pick("Iravan", 2026, metas.clone()).as_deref(), Some("tt1"));
        assert_eq!(pick("Iravan Returns", 2026, metas), None);
    }

    #[test]
    fn later_season_matches_series_that_started_years_ago() {
        let metas = json!([{"id": "tt1", "name": "Suzhal", "releaseInfo": "2022-"}]);
        let found =
            |y| rank_candidates(metas.as_array().unwrap(), "Suzhal", Some(y), true, 1).len();
        assert_eq!(found(2026), 1);
        assert_eq!(found(2015), 0);
    }

    #[test]
    fn spelling_tolerance_keeps_sequels_and_short_titles_apart() {
        assert!(spelling_similarity("Sathyavan Savithri", "Sathyavan Savithiri") >= 85);
        assert_eq!(spelling_similarity("Maanagaram 2", "Maanagaram 3"), 0);
        assert_eq!(spelling_similarity("Kanchana II", "Kanchana III"), 0);
        assert_eq!(spelling_similarity("Dada", "Dad"), 0);
    }
}
