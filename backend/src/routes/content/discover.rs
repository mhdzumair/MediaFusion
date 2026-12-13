/// Discover/trending feed endpoints — require JWT authentication.
///
/// Routes (prefix /api/v1/discover):
///   GET /trending          → discover_trending
///   GET /list              → discover_list
///   GET /watch-providers   → discover_watch_providers
///   GET /provider-feed     → discover_provider_feed
///   GET /anime             → discover_anime
///   GET /search            → discover_search
///   GET /tvdb-filter       → discover_tvdb_filter
///   GET /mdblist           → discover_mdblist
///   GET /verify-tmdb-key   → verify_tmdb_key
use std::sync::Arc;

use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::Utc;
use hmac::{Hmac, KeyInit, Mac};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Sha256;

use crate::{
    db::MediaId,
    state::{AppState, KeywordFilterCache},
};

// ─── Auth ─────────────────────────────────────────────────────────────────────

fn validate_token(headers: &HeaderMap, secret_key: &str) -> Option<i64> {
    let token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_string)?;
    let dot = token.rfind('.')?;
    let (payload_str, sig) = token.split_at(dot);
    let sig = &sig[1..];
    let mut mac = Hmac::<Sha256>::new_from_slice(secret_key.as_bytes()).ok()?;
    mac.update(payload_str.as_bytes());
    let expected: String = mac
        .finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if expected != sig {
        return None;
    }
    let decoded = URL_SAFE_NO_PAD.decode(payload_str).ok()?;
    let data: Value = serde_json::from_slice(&decoded).ok()?;
    let exp = data["exp"].as_f64()?;
    if exp < Utc::now().timestamp() as f64 {
        return None;
    }
    if data["type"].as_str() != Some("access") {
        return None;
    }
    data["sub"].as_str()?.parse().ok()
}

// ─── TMDB key resolution ──────────────────────────────────────────────────────

/// Fetch TMDB API key for a user: check user profile first, then server fallback.
async fn resolve_tmdb_key(state: &AppState, user_id: i64) -> Option<String> {
    // Try user profile first
    let user_key: Option<String> = sqlx::query_scalar(
        "SELECT config->'tmdb'->>'ak' FROM user_profiles WHERE user_id = $1 AND is_default = true",
    )
    .bind(user_id)
    .fetch_optional(&state.pool_ro)
    .await
    .ok()
    .flatten()
    .flatten()
    .filter(|s: &String| !s.is_empty());

    if user_key.is_some() {
        return user_key;
    }

    // Fall back to server key if allowed
    if state.config.discover_allow_server_key {
        return state.config.tmdb_api_key.clone();
    }

    None
}

fn tmdb_key_required_error() -> Response {
    (
        StatusCode::PRECONDITION_FAILED,
        Json(json!({
            "code": "tmdb_key_required",
            "message": "Add your TMDB API key in Settings to use the Discover feature."
        })),
    )
        .into_response()
}

fn discover_disabled_error() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"detail": "Discover feature is disabled on this instance."})),
    )
        .into_response()
}

// ─── TMDB item normalization ──────────────────────────────────────────────────

fn normalize_tmdb_item(item: &Value) -> Value {
    let media_type_raw = item["media_type"].as_str().unwrap_or("");
    let media_type = if media_type_raw == "tv" {
        "series"
    } else if media_type_raw == "movie" {
        "movie"
    } else if item.get("first_air_date").is_some() {
        "series"
    } else {
        "movie"
    };

    let title = item["title"]
        .as_str()
        .or_else(|| item["name"].as_str())
        .or_else(|| item["original_title"].as_str())
        .or_else(|| item["original_name"].as_str())
        .unwrap_or("")
        .to_string();

    let year_str = item["release_date"]
        .as_str()
        .or_else(|| item["first_air_date"].as_str())
        .unwrap_or("");
    let year = if year_str.len() >= 4 {
        year_str[..4].parse::<i32>().ok()
    } else {
        None
    };

    let poster = item["poster_path"]
        .as_str()
        .map(|p| format!("https://image.tmdb.org/t/p/w500{p}"));
    let backdrop = item["backdrop_path"]
        .as_str()
        .map(|p| format!("https://image.tmdb.org/t/p/w1280{p}"));

    let tmdb_id = item["id"]
        .as_i64()
        .map(|id| id.to_string())
        .unwrap_or_default();

    json!({
        "external_id": tmdb_id,
        "provider": "tmdb",
        "media_type": media_type,
        "title": title,
        "year": year,
        "poster": poster,
        "backdrop": backdrop,
    })
}

async fn build_db_index(pool: &sqlx::PgPool, items: &[Value]) -> Value {
    let providers: Vec<&str> = items
        .iter()
        .filter_map(|v| v["provider"].as_str())
        .collect();
    let external_ids: Vec<&str> = items
        .iter()
        .filter_map(|v| v["external_id"].as_str())
        .collect();

    if providers.is_empty() {
        return json!({});
    }

    let rows: Vec<(String, String, MediaId, Option<String>)> = sqlx::query_as(
        r#"
        WITH lookup(provider, external_id) AS (
            SELECT unnest($1::text[]), unnest($2::text[])
        )
        SELECT meid.provider, meid.external_id, m.id, imdb.external_id
        FROM lookup l
        JOIN media_external_id meid ON meid.provider = l.provider AND meid.external_id = l.external_id
        JOIN media m ON m.id = meid.media_id
        LEFT JOIN media_external_id imdb ON imdb.media_id = m.id AND imdb.provider = 'imdb'
        "#,
    )
    .bind(&providers)
    .bind(&external_ids)
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    let mut map = serde_json::Map::new();
    for (provider, external_id, media_id, imdb_id) in rows {
        let key = format!("{provider}:{external_id}");
        map.insert(key, json!({ "id": media_id.0, "imdb_id": imdb_id }));
    }
    Value::Object(map)
}

async fn paginated_response(
    pool: &sqlx::PgPool,
    items: Vec<Value>,
    page: u64,
    total_pages: u64,
    total_results: u64,
) -> Value {
    let db_index = build_db_index(pool, &items).await;
    json!({
        "items": items,
        "page": page,
        "total_pages": total_pages,
        "total_results": total_results,
        "db_index": db_index,
    })
}

/// Remove items whose title matches the global keyword blocklist.
/// Checks `title` first (TMDB/MDBList convention), falls back to `name` (TVDB convention).
fn filter_items_by_keyword(kf: &KeywordFilterCache, items: Vec<Value>) -> Vec<Value> {
    if kf.keywords.is_empty() {
        return items;
    }
    items
        .into_iter()
        .filter(|item| {
            let title = item["title"]
                .as_str()
                .or_else(|| item["name"].as_str())
                .unwrap_or("");
            !kf.matches_blocked_media_keyword(title)
        })
        .collect()
}

// ─── Query param structs ──────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct TrendingQuery {
    #[serde(default = "default_media_type_all")]
    pub media_type: String,
    #[serde(default = "default_window")]
    pub window: String,
    pub language: Option<String>,
    #[serde(default = "default_page")]
    pub page: u64,
}

#[derive(Deserialize)]
pub struct ListQuery {
    #[serde(default = "default_kind_popular")]
    pub kind: String,
    #[serde(default = "default_media_type_movie")]
    pub media_type: String,
    pub language: Option<String>,
    #[serde(default = "default_page")]
    pub page: u64,
    pub region: Option<String>,
}

#[derive(Deserialize)]
pub struct WatchProvidersQuery {
    #[serde(default = "default_media_type_movie")]
    pub media_type: String,
    pub region: Option<String>,
}

#[derive(Deserialize)]
pub struct ProviderFeedQuery {
    #[serde(default = "default_media_type_movie")]
    pub media_type: String,
    pub provider_id: Option<String>,
    pub region: Option<String>,
    pub sort_by: Option<String>,
    pub language: Option<String>,
    #[serde(default = "default_page")]
    pub page: u64,
}

#[derive(Deserialize)]
pub struct AnimeQuery {
    #[serde(default = "default_kind_trending")]
    pub kind: String,
    pub season: Option<String>,
    pub year: Option<u32>,
    #[serde(default = "default_source_anilist")]
    pub source: String,
    #[serde(default = "default_page")]
    pub page: u64,
}

#[derive(Deserialize)]
pub struct SearchQuery {
    pub query: Option<String>,
    #[serde(default = "default_media_type_all")]
    pub media_type: String,
    pub language: Option<String>,
    #[serde(default = "default_page")]
    pub page: u64,
}

#[derive(Deserialize)]
pub struct TvdbFilterQuery {
    #[serde(default = "default_media_type_movie")]
    pub media_type: String,
    pub sort: Option<String>,
    pub sort_type: Option<String>,
    #[serde(default = "default_page")]
    pub page: u64,
}

#[derive(Deserialize)]
pub struct MdblistQuery {
    pub list_id: Option<String>,
    pub catalog_type: Option<String>,
    #[serde(default = "default_page")]
    pub page: u64,
}

#[derive(Deserialize)]
pub struct VerifyTmdbKeyQuery {
    pub api_key: Option<String>,
}

fn default_media_type_all() -> String {
    "all".to_string()
}
fn default_media_type_movie() -> String {
    "movie".to_string()
}
fn default_window() -> String {
    "week".to_string()
}
fn default_page() -> u64 {
    1
}
fn default_kind_popular() -> String {
    "popular".to_string()
}
fn default_kind_trending() -> String {
    "trending".to_string()
}
fn default_source_anilist() -> String {
    "anilist".to_string()
}

// ─── Handlers ─────────────────────────────────────────────────────────────────

// TMDB's language parameter localizes metadata. Only Discover supports
// with_original_language, so check the original language on raw results too.
fn tmdb_items(data: &Value, media_type: &str, language: Option<&str>) -> Vec<Value> {
    data["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["media_type"].as_str() != Some("person"))
        .filter(|item| language.is_none_or(|lang| item["original_language"].as_str() == Some(lang)))
        .map(|item| {
            let mut item = item.clone();
            if item["media_type"].as_str().is_none_or(str::is_empty) {
                item["media_type"] = json!(media_type);
            }
            normalize_tmdb_item(&item)
        })
        .collect()
}

fn list_url(params: &ListQuery, key: &str, today: chrono::NaiveDate) -> reqwest::Url {
    let mut url = reqwest::Url::parse("https://api.themoviedb.org/3/").unwrap();
    {
        let mut path = url.path_segments_mut().unwrap();
        path.pop_if_empty();
        if params.language.is_some() {
            path.push("discover").push(&params.media_type);
        } else {
            path.push(&params.media_type).push(&params.kind);
        }
    }
    let mut query = url.query_pairs_mut();
    query
        .append_pair("api_key", key)
        .append_pair("page", &params.page.to_string());
    if let Some(region) = &params.region {
        query.append_pair("region", region);
    }
    if let Some(lang) = &params.language {
        query.append_pair("with_original_language", lang);
        match params.kind.as_str() {
            "top_rated" => {
                query
                    .append_pair("sort_by", "vote_average.desc")
                    .append_pair("vote_count.gte", "10");
            }
            "now_playing" | "upcoming" => {
                let (start, end) = if params.kind == "upcoming" {
                    (1, 90)
                } else {
                    (-42, 0)
                };
                query
                    .append_pair("with_release_type", "2|3")
                    .append_pair(
                        "release_date.gte",
                        &(today + chrono::Duration::days(start)).to_string(),
                    )
                    .append_pair(
                        "release_date.lte",
                        &(today + chrono::Duration::days(end)).to_string(),
                    );
            }
            _ => {
                query.append_pair("sort_by", "popularity.desc");
            }
        }
    }
    drop(query);
    url
}

/// GET /api/v1/discover/trending
pub async fn discover_trending(
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
    Query(params): Query<TrendingQuery>,
) -> Response {
    if !state.config.discover_enabled {
        return discover_disabled_error();
    }
    let user_id = match validate_token(&headers, &state.config.secret_key_raw) {
        Some(id) => id,
        None => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail": "Unauthorized"})),
            )
                .into_response();
        }
    };

    let api_key = match resolve_tmdb_key(&state, user_id).await {
        Some(k) => k,
        None => return tmdb_key_required_error(),
    };

    let media_type = &params.media_type;
    let window = &params.window;
    let url = format!(
        "https://api.themoviedb.org/3/trending/{media_type}/{window}?api_key={api_key}&page={}",
        params.page
    );
    let resp = match state.http.get(&url).send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("discover_trending: TMDB request failed: {e}");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"detail": "TMDB API error"})),
            )
                .into_response();
        }
    };

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        return (
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            Json(json!({"detail": "TMDB API returned error"})),
        )
            .into_response();
    }

    let data: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("discover_trending: failed to parse TMDB response: {e}");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"detail": "TMDB API parse error"})),
            )
                .into_response();
        }
    };

    let kf = { state.keyword_filters.read().unwrap().clone() };
    let items = tmdb_items(&data, &params.media_type, params.language.as_deref());
    let items = filter_items_by_keyword(&kf, items);
    let page = data["page"].as_u64().unwrap_or(params.page);
    let total_pages = data["total_pages"].as_u64().unwrap_or(1);
    let total_results = data["total_results"].as_u64().unwrap_or(0);

    Json(paginated_response(&state.pool_ro, items, page, total_pages, total_results).await)
        .into_response()
}

/// GET /api/v1/discover/list
pub async fn discover_list(
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
    Query(params): Query<ListQuery>,
) -> Response {
    if !state.config.discover_enabled {
        return discover_disabled_error();
    }
    let user_id = match validate_token(&headers, &state.config.secret_key_raw) {
        Some(id) => id,
        None => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail": "Unauthorized"})),
            )
                .into_response();
        }
    };

    let api_key = match resolve_tmdb_key(&state, user_id).await {
        Some(k) => k,
        None => return tmdb_key_required_error(),
    };

    let url = list_url(&params, &api_key, Utc::now().date_naive());

    let resp = match state.http.get(url).send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("discover_list: TMDB request failed: {e}");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"detail": "TMDB API error"})),
            )
                .into_response();
        }
    };

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        return (
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            Json(json!({"detail": "TMDB API returned error"})),
        )
            .into_response();
    }

    let data: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("discover_list: failed to parse TMDB response: {e}");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"detail": "TMDB API parse error"})),
            )
                .into_response();
        }
    };

    let kf = { state.keyword_filters.read().unwrap().clone() };
    let items = tmdb_items(&data, &params.media_type, params.language.as_deref());
    let items = filter_items_by_keyword(&kf, items);
    let page = data["page"].as_u64().unwrap_or(params.page);
    let total_pages = data["total_pages"].as_u64().unwrap_or(1);
    let total_results = data["total_results"].as_u64().unwrap_or(0);

    Json(paginated_response(&state.pool_ro, items, page, total_pages, total_results).await)
        .into_response()
}

/// GET /api/v1/discover/watch-providers
pub async fn discover_watch_providers(
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
    Query(params): Query<WatchProvidersQuery>,
) -> Response {
    if !state.config.discover_enabled {
        return discover_disabled_error();
    }
    let user_id = match validate_token(&headers, &state.config.secret_key_raw) {
        Some(id) => id,
        None => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail": "Unauthorized"})),
            )
                .into_response();
        }
    };

    let api_key = match resolve_tmdb_key(&state, user_id).await {
        Some(k) => k,
        None => return tmdb_key_required_error(),
    };

    let media_type = &params.media_type;
    let mut url =
        format!("https://api.themoviedb.org/3/watch/providers/{media_type}?api_key={api_key}");
    if let Some(ref region) = params.region {
        url.push_str(&format!("&watch_region={region}"));
    }

    let resp = match state.http.get(&url).send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("discover_watch_providers: TMDB request failed: {e}");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"detail": "TMDB API error"})),
            )
                .into_response();
        }
    };

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        return (
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            Json(json!({"detail": "TMDB API returned error"})),
        )
            .into_response();
    }

    let data: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("discover_watch_providers: failed to parse TMDB response: {e}");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"detail": "TMDB API parse error"})),
            )
                .into_response();
        }
    };

    let providers = data["results"].clone();
    Json(json!({
        "providers": providers,
        "region": params.region,
    }))
    .into_response()
}

/// GET /api/v1/discover/provider-feed
pub async fn discover_provider_feed(
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
    Query(params): Query<ProviderFeedQuery>,
) -> Response {
    if !state.config.discover_enabled {
        return discover_disabled_error();
    }
    let user_id = match validate_token(&headers, &state.config.secret_key_raw) {
        Some(id) => id,
        None => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail": "Unauthorized"})),
            )
                .into_response();
        }
    };

    let api_key = match resolve_tmdb_key(&state, user_id).await {
        Some(k) => k,
        None => return tmdb_key_required_error(),
    };

    let media_type = &params.media_type;
    let mut url = format!(
        "https://api.themoviedb.org/3/discover/{media_type}?api_key={api_key}&page={}",
        params.page
    );
    if let Some(ref pid) = params.provider_id {
        url.push_str(&format!("&with_watch_providers={pid}"));
    }
    if let Some(ref region) = params.region {
        url.push_str(&format!("&watch_region={region}"));
    }
    if let Some(ref sort_by) = params.sort_by {
        url.push_str(&format!("&sort_by={sort_by}"));
    }
    if let Some(ref lang) = params.language {
        url.push_str(&format!(
            "&with_original_language={}",
            urlencoding::encode(lang)
        ));
    }

    let resp = match state.http.get(&url).send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("discover_provider_feed: TMDB request failed: {e}");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"detail": "TMDB API error"})),
            )
                .into_response();
        }
    };

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        return (
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            Json(json!({"detail": "TMDB API returned error"})),
        )
            .into_response();
    }

    let data: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("discover_provider_feed: failed to parse TMDB response: {e}");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"detail": "TMDB API parse error"})),
            )
                .into_response();
        }
    };

    let kf = { state.keyword_filters.read().unwrap().clone() };
    let items = tmdb_items(&data, &params.media_type, params.language.as_deref());
    let items = filter_items_by_keyword(&kf, items);
    let page = data["page"].as_u64().unwrap_or(params.page);
    let total_pages = data["total_pages"].as_u64().unwrap_or(1);
    let total_results = data["total_results"].as_u64().unwrap_or(0);

    Json(paginated_response(&state.pool_ro, items, page, total_pages, total_results).await)
        .into_response()
}

/// GET /api/v1/discover/anime
pub async fn discover_anime(
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
    Query(_params): Query<AnimeQuery>,
) -> Response {
    if !state.config.discover_enabled {
        return discover_disabled_error();
    }
    if validate_token(&headers, &state.config.secret_key_raw).is_none() {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": "Unauthorized"})),
        )
            .into_response();
    }

    let graphql_query = json!({
        "query": "query { Page(page: 1, perPage: 20) { media(type: ANIME, sort: TRENDING_DESC) { id title { english romaji } coverImage { large } } } }"
    });

    let resp = match state
        .http
        .post("https://graphql.anilist.co")
        .json(&graphql_query)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("discover_anime: AniList request failed: {e}");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"detail": "AniList API error"})),
            )
                .into_response();
        }
    };

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        return (
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            Json(json!({"detail": "AniList API returned error"})),
        )
            .into_response();
    }

    let data: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("discover_anime: failed to parse AniList response: {e}");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"detail": "AniList API parse error"})),
            )
                .into_response();
        }
    };

    let empty = vec![];
    let media_list = data["data"]["Page"]["media"].as_array().unwrap_or(&empty);

    let kf = { state.keyword_filters.read().unwrap().clone() };
    let items: Vec<Value> = media_list
        .iter()
        .map(|item| {
            let id = item["id"]
                .as_i64()
                .map(|i| i.to_string())
                .unwrap_or_default();
            let title = item["title"]["english"]
                .as_str()
                .or_else(|| item["title"]["romaji"].as_str())
                .unwrap_or("")
                .to_string();
            let poster = item["coverImage"]["large"].as_str().map(str::to_string);
            json!({
                "provider": "anilist",
                "external_id": id,
                "media_type": "series",
                "title": title,
                "poster": poster,
            })
        })
        .collect();
    let items = filter_items_by_keyword(&kf, items);

    let total = items.len() as u64;
    Json(json!({
        "items": items,
        "page": 1,
        "total_pages": 1,
        "total_results": total,
        "db_index": {},
    }))
    .into_response()
}

/// GET /api/v1/discover/search
pub async fn discover_search(
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
    Query(params): Query<SearchQuery>,
) -> Response {
    if !state.config.discover_enabled {
        return discover_disabled_error();
    }
    let user_id = match validate_token(&headers, &state.config.secret_key_raw) {
        Some(id) => id,
        None => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail": "Unauthorized"})),
            )
                .into_response();
        }
    };

    let api_key = match resolve_tmdb_key(&state, user_id).await {
        Some(k) => k,
        None => return tmdb_key_required_error(),
    };

    let q = match params.query {
        Some(ref q) if !q.trim().is_empty() => urlencoding::encode(q.trim()),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"detail": "query parameter required"})),
            )
                .into_response();
        }
    };

    let url = if params.media_type == "all" {
        format!(
            "https://api.themoviedb.org/3/search/multi?api_key={api_key}&query={q}&page={}",
            params.page
        )
    } else {
        let mt = &params.media_type;
        format!(
            "https://api.themoviedb.org/3/search/{mt}?api_key={api_key}&query={q}&page={}",
            params.page
        )
    };

    let resp = match state.http.get(&url).send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("discover_search: TMDB request failed: {e}");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"detail": "TMDB API error"})),
            )
                .into_response();
        }
    };

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        return (
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            Json(json!({"detail": "TMDB API returned error"})),
        )
            .into_response();
    }

    let data: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("discover_search: failed to parse TMDB response: {e}");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"detail": "TMDB API parse error"})),
            )
                .into_response();
        }
    };

    let privileged =
        crate::routes::auth_guard::is_privileged(&headers, &state.config.secret_key_raw);
    let kf = { state.keyword_filters.read().unwrap().clone() };
    let items = tmdb_items(&data, &params.media_type, params.language.as_deref());
    let items = if privileged {
        items
    } else {
        filter_items_by_keyword(&kf, items)
    };
    let page = data["page"].as_u64().unwrap_or(params.page);
    let total_pages = data["total_pages"].as_u64().unwrap_or(1);
    let total_results = data["total_results"].as_u64().unwrap_or(0);

    Json(paginated_response(&state.pool_ro, items, page, total_pages, total_results).await)
        .into_response()
}

/// Exchange a TVDB API key for a short-lived JWT via POST /v4/login.
/// The caller is responsible for caching the result.
async fn tvdb_login(http: &reqwest::Client, api_key: &str) -> Option<String> {
    let resp = http
        .post("https://api4.thetvdb.com/v4/login")
        .json(&serde_json::json!({ "apikey": api_key }))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        tracing::warn!(
            "tvdb_login: login request failed with status {}",
            resp.status()
        );
        return None;
    }
    let body: serde_json::Value = resp.json().await.ok()?;
    body["data"]["token"].as_str().map(str::to_string)
}

/// GET /api/v1/discover/tvdb-filter
pub async fn discover_tvdb_filter(
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
    Query(params): Query<TvdbFilterQuery>,
) -> Response {
    if !state.config.discover_enabled {
        return discover_disabled_error();
    }
    let user_id = match validate_token(&headers, &state.config.secret_key_raw) {
        Some(id) => id,
        None => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail": "Unauthorized"})),
            )
                .into_response();
        }
    };

    // Get user's TVDB key
    let tvdb_key: Option<String> = sqlx::query_scalar(
        "SELECT config->'tvdb'->>'ak' FROM user_profiles WHERE user_id = $1 AND is_default = true",
    )
    .bind(user_id)
    .fetch_optional(&state.pool_ro)
    .await
    .ok()
    .flatten()
    .flatten()
    .filter(|s: &String| !s.is_empty());

    let tvdb_key = match tvdb_key {
        Some(k) => k,
        None => {
            return (
                StatusCode::PRECONDITION_FAILED,
                Json(json!({
                    "code": "tvdb_key_required",
                    "message": "Add your TVDB API key in Settings to use this feature."
                })),
            )
                .into_response();
        }
    };

    // Exchange raw API key for a JWT (TVDB v4 requires a JWT, not the raw key).
    // Use the in-memory cache to avoid a login round-trip on every request.
    let tvdb_jwt = if let Some(cached) = state.tvdb_jwt_cache.get(&tvdb_key).await {
        cached
    } else {
        match tvdb_login(&state.http, &tvdb_key).await {
            Some(jwt) => {
                state
                    .tvdb_jwt_cache
                    .insert(tvdb_key.clone(), jwt.clone())
                    .await;
                jwt
            }
            None => {
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(
                        json!({"detail": "Failed to authenticate with TVDB — check your API key."}),
                    ),
                )
                    .into_response();
            }
        }
    };

    let media_segment = if params.media_type == "movie" {
        "movies"
    } else {
        "series"
    };
    let mut url = format!(
        "https://api4.thetvdb.com/v4/{media_segment}/filter?page={}",
        params.page
    );
    if let Some(ref sort) = params.sort {
        url.push_str(&format!("&sort={sort}"));
    }
    if let Some(ref sort_type) = params.sort_type {
        url.push_str(&format!("&sortType={sort_type}"));
    }

    let resp = match state
        .http
        .get(&url)
        .header("Authorization", format!("Bearer {tvdb_jwt}"))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("discover_tvdb_filter: TVDB request failed: {e}");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"detail": "TVDB API error"})),
            )
                .into_response();
        }
    };

    if !resp.status().is_success() {
        // Evict the cached JWT on 401 so it is refreshed on the next request.
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
            state.tvdb_jwt_cache.invalidate(&tvdb_key).await;
        }
        // Always return 502 — never proxy an upstream 4xx directly, as the
        // frontend treats a 401 from MediaFusion as a session expiry and logs the user out.
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({"detail": "TVDB API returned an error — your API key may be invalid."})),
        )
            .into_response();
    }

    let data: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("discover_tvdb_filter: failed to parse TVDB response: {e}");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"detail": "TVDB API parse error"})),
            )
                .into_response();
        }
    };

    let kf = { state.keyword_filters.read().unwrap().clone() };
    let items: Vec<Value> = data["data"]
        .as_array()
        .map(|arr| arr.to_vec())
        .unwrap_or_default();
    let items = filter_items_by_keyword(&kf, items);
    let total = items.len() as u64;

    Json(json!({
        "items": items,
        "page": params.page,
        "total_pages": 1,
        "total_results": total,
        "db_index": {},
    }))
    .into_response()
}

/// GET /api/v1/discover/mdblist
pub async fn discover_mdblist(
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
    Query(params): Query<MdblistQuery>,
) -> Response {
    if !state.config.discover_enabled {
        return discover_disabled_error();
    }
    let user_id = match validate_token(&headers, &state.config.secret_key_raw) {
        Some(id) => id,
        None => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail": "Unauthorized"})),
            )
                .into_response();
        }
    };

    let mdb_key: Option<String> = sqlx::query_scalar(
        "SELECT config->'mdb'->>'ak' FROM user_profiles WHERE user_id = $1 AND is_default = true",
    )
    .bind(user_id)
    .fetch_optional(&state.pool_ro)
    .await
    .ok()
    .flatten()
    .flatten()
    .filter(|s: &String| !s.is_empty());

    let mdb_key = match mdb_key {
        Some(k) => k,
        None => {
            return (
                StatusCode::PRECONDITION_FAILED,
                Json(json!({
                    "code": "mdblist_key_required",
                    "message": "Add your MDBList API key in Settings to use this feature."
                })),
            )
                .into_response();
        }
    };

    let list_id = match params.list_id {
        Some(ref id) if !id.is_empty() => id.clone(),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"detail": "list_id parameter required"})),
            )
                .into_response();
        }
    };

    let page = params.page.max(1);
    let offset = (page - 1) * 20;
    let url = format!(
        "https://mdblist.com/api/lists/{list_id}/items?apikey={mdb_key}&limit=20&offset={offset}"
    );

    let resp = match state.http.get(&url).send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("discover_mdblist: MDBList request failed: {e}");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"detail": "MDBList API error"})),
            )
                .into_response();
        }
    };

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        return (
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            Json(json!({"detail": "MDBList API returned error"})),
        )
            .into_response();
    }

    let data: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("discover_mdblist: failed to parse MDBList response: {e}");
            return (
                StatusCode::BAD_GATEWAY,
                Json(json!({"detail": "MDBList API parse error"})),
            )
                .into_response();
        }
    };

    let kf = { state.keyword_filters.read().unwrap().clone() };
    let items: Vec<Value> = data["movies"]
        .as_array()
        .or_else(|| data["shows"].as_array())
        .or_else(|| data.as_array())
        .cloned()
        .unwrap_or_default();
    let items = filter_items_by_keyword(&kf, items);
    let total = items.len() as u64;

    Json(json!({
        "items": items,
        "page": page,
        "total_pages": 1,
        "total_results": total,
        "db_index": {},
    }))
    .into_response()
}

/// GET /api/v1/discover/verify-tmdb-key
pub async fn verify_tmdb_key(
    State(state): State<Arc<AppState>>,
    Query(params): Query<VerifyTmdbKeyQuery>,
) -> Response {
    let api_key = match params.api_key {
        Some(ref k) if !k.is_empty() => k.clone(),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"detail": "api_key query param required"})),
            )
                .into_response();
        }
    };

    let url = format!("https://api.themoviedb.org/3/configuration?api_key={api_key}");
    let resp = match state.http.get(&url).send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("verify_tmdb_key: TMDB request failed: {e}");
            return Json(json!({"valid": false})).into_response();
        }
    };

    Json(json!({"valid": resp.status().is_success()})).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tamil_filters_original_language_even_when_display_titles_are_translated() {
        let data = json!({"results":[
            {"id":1,"title":"Tamil film","original_language":"ta","media_type":"movie"},
            {"id":2,"title":"தமிழ்","original_language":"en","media_type":"movie"},
            {"id":3,"name":"Series","original_language":"ta","media_type":"tv"},
            {"id":4,"name":"Actor","media_type":"person","original_language":"ta"},
            {"id":5,"name":"Unknown"}
        ]});
        let items = tmdb_items(&data, "all", Some("ta"));
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["external_id"], "1");
        assert_eq!(items[1]["media_type"], "series");
        assert_eq!(tmdb_items(&data, "all", None).len(), 4);
        assert_eq!(
            tmdb_items(
                &json!({"results":[{"id":6,"original_language":"ta"}]}),
                "tv",
                Some("ta")
            )[0]["media_type"],
            "series"
        );
    }

    #[test]
    fn language_lists_filter_before_pagination_and_keep_region_separate() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 12, 14).unwrap();
        for media_type in ["movie", "tv"] {
            let mut params = ListQuery {
                media_type: media_type.into(),
                language: Some("ta".into()),
                kind: "popular".into(),
                page: 2,
                region: Some("US".into()),
            };
            let url = list_url(&params, "test", today);
            assert_eq!(url.path(), format!("/3/discover/{media_type}"));
            let q: std::collections::HashMap<_, _> = url.query_pairs().collect();
            assert_eq!(q["with_original_language"], "ta");
            assert_eq!(q["page"], "2");
            assert_eq!(q["region"], "US");
            assert!(!q.contains_key("language"));
            params.language = None;
            assert_eq!(
                list_url(&params, "test", today).path(),
                format!("/3/{media_type}/popular")
            );
        }
    }
}
