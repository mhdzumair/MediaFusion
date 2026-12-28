/// Incremental DMM hashlist scraper.
///
/// Mirrors the Python `DMMHashlistScraper` in `workers/scrapers/dmm_hashlist.py`.
///
/// Algorithm (incremental pass):
///   1. Bootstrap from the latest N commits, then compare from the saved SHA.
///   2. Process the oldest pending commits first, up to the configured limit.
///   3. For each new commit, iterate its changed HTML and stored list files.
///      - Fetch the raw file, extract the DMM iframe hash fragment, decompress
///        the LZString-encoded JSON payload, and store new torrent_stream rows.
///      - Mark the resolved payload digest as processed.
///   4. Save progress per commit and advance the base only at the pinned head.
///
/// Backfill pass (optional, walks parents of the oldest known commit):
///   Uses `dmm_hashlist_scraper:backfill_next_commit_sha`.
///
/// GitHub repo settings come from `AppConfig` (`DMM_HASHLIST_*`, optional
/// `DMM_HASHLIST_GITHUB_TOKEN` / `GITHUB_TOKEN` for authenticated API access).
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use fred::prelude::{HashesInterface, KeysInterface, LuaInterface, SetsInterface};
use once_cell::sync::Lazy;
use regex::Regex;
use sha2::{Digest, Sha256};
use tracing::{debug, info, warn};

use crate::config::AppConfig;
use crate::db::TorrentType;
use crate::state::KeywordFilterCache;
use crate::{
    jobs::{
        error::JobError,
        handler::{JobCtx, JobHandler},
    },
    parser,
    scrapers::{ScrapedStream, SearchMeta, StreamFile, media_resolve, stream_convert},
};

// ─── Redis key constants (must match Python side) ─────────────────────────────

const LATEST_SHA_KEY: &str = "dmm_hashlist_scraper:latest_commit_sha";
const CURSOR_KEY: &str = "dmm_hashlist_scraper:incremental_cursor";
const OFFSETS_KEY: &str = "dmm_hashlist_scraper:file_offsets";
const BACKFILL_SHA_KEY: &str = "dmm_hashlist_scraper:backfill_next_commit_sha";
const PROCESSED_FILES_KEY: &str = "dmm_hashlist_scraper:processed_file_shas";
const STATUS_KEY: &str = "dmm_hashlist:status";

const BACKFILL_DONE: &str = "__done__";
const FULL_INGEST_MAX_ITERATIONS: usize = 200;

// ─── Regex ────────────────────────────────────────────────────────────────────

static IFRAME: Lazy<scraper::Selector> =
    Lazy::new(|| scraper::Selector::parse("iframe[src]").expect("iframe selector"));

static INFO_HASH_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^[0-9a-fA-F]{40}$").expect("info hash regex"));

// ─── GitHub API helpers ───────────────────────────────────────────────────────

/// Parse the X-RateLimit-Reset header and sleep until that epoch second (+ 1s buffer).
async fn wait_for_rate_limit_reset(resp: &reqwest::Response) {
    let reset_epoch = resp
        .headers()
        .get("x-ratelimit-reset")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<i64>().ok());

    let remaining = resp
        .headers()
        .get("x-ratelimit-remaining")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(-1);

    if let Some(reset) = reset_epoch {
        let now = chrono::Utc::now().timestamp();
        let wait_secs = (reset - now + 1).clamp(1, 120) as u64;
        warn!(
            "dmm_hashlist: GitHub rate limit hit (remaining={remaining}, reset in {wait_secs}s) — sleeping"
        );
        tokio::time::sleep(std::time::Duration::from_secs(wait_secs)).await;
    } else {
        warn!("dmm_hashlist: GitHub rate limit hit but no reset header, sleeping 60s");
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
    }
}

async fn github_get_json(
    http: &reqwest::Client,
    url: &str,
    token: Option<&str>,
) -> Result<serde_json::Value, JobError> {
    let mut req = http
        .get(url)
        .header("Accept", "application/vnd.github+json");
    if let Some(tok) = token {
        req = req.header("Authorization", format!("Bearer {tok}"));
    }
    let resp = req
        .timeout(std::time::Duration::from_secs(40))
        .send()
        .await?;

    let status = resp.status();
    if status == reqwest::StatusCode::FORBIDDEN || status == reqwest::StatusCode::TOO_MANY_REQUESTS
    {
        wait_for_rate_limit_reset(&resp).await;
        return Err(JobError::other(format!(
            "GitHub API rate limited on {url} (HTTP {status}) — will retry next run"
        )));
    }
    if !status.is_success() {
        return Err(JobError::other(format!(
            "GitHub API {url} returned HTTP {status}"
        )));
    }

    // Warn proactively when remaining budget is low so operators notice before hitting 0.
    if let Some(remaining) = resp
        .headers()
        .get("x-ratelimit-remaining")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<i64>().ok())
        && remaining < 10
    {
        warn!(
            "dmm_hashlist: GitHub rate limit almost exhausted (remaining={remaining}). Set DMM_HASHLIST_GITHUB_TOKEN to raise the limit."
        );
    }

    let val: serde_json::Value = resp.json().await?;
    Ok(val)
}

async fn github_get_text(
    http: &reqwest::Client,
    url: &str,
    token: Option<&str>,
) -> Result<String, JobError> {
    let mut req = http.get(url).timeout(std::time::Duration::from_secs(40));
    if let Some(tok) = token {
        req = req.header("Authorization", format!("Bearer {tok}"));
    }
    let resp = req.send().await?;

    let status = resp.status();
    if status == reqwest::StatusCode::FORBIDDEN || status == reqwest::StatusCode::TOO_MANY_REQUESTS
    {
        wait_for_rate_limit_reset(&resp).await;
        return Err(JobError::other(format!(
            "GitHub raw fetch rate limited on {url} (HTTP {status}) — will retry next run"
        )));
    }
    if !status.is_success() {
        return Err(JobError::other(format!(
            "raw fetch {url} returned HTTP {status}"
        )));
    }
    Ok(resp.text().await?)
}

// ─── Payload decoding ─────────────────────────────────────────────────────────

#[derive(Debug)]
struct HashlistEntry {
    filename: String,
    info_hash: String,
    size: i64,
}

fn extract_hash_fragment(html: &str) -> Option<String> {
    let doc = scraper::Html::parse_document(html);
    doc.select(&IFRAME).find_map(|frame| {
        let src = frame.value().attr("src")?.trim();
        let rest = src.strip_prefix("https://debridmediamanager.com/hashlist")?;
        if rest.is_empty() {
            return Some(String::new());
        }
        rest.strip_prefix('#').map(str::to_owned)
    })
}

fn raw_url(root: &str, path: &str) -> Result<reqwest::Url, JobError> {
    let mut url =
        reqwest::Url::parse(root).map_err(|_| JobError::other("Invalid DMM repository URL"))?;
    url.path_segments_mut()
        .map_err(|_| JobError::other("Invalid raw URL"))?
        .extend(path.split('/'));
    Ok(url)
}

struct Payload {
    key: String,
    entries: Vec<HashlistEntry>,
}

async fn resolve_payload(
    http: &reqwest::Client,
    root: &str,
    token: Option<&str>,
    file_path: &str,
    mut text: String,
) -> Result<Option<Payload>, JobError> {
    let mut visited = std::collections::HashSet::new();
    loop {
        let fragment = if visited.is_empty() && file_path.ends_with(".html") {
            let Some(fragment) = extract_hash_fragment(&text) else {
                return Ok(None); // unrelated page, e.g. a repository index
            };
            fragment
        } else if text.trim_start().starts_with('<') {
            extract_hash_fragment(&text).ok_or_else(|| JobError::other("Missing DMM iframe"))?
        } else {
            text
        };
        let fragment = fragment.trim();
        let Some(id) = fragment.strip_prefix("id=") else {
            if fragment.is_empty() {
                return Err(JobError::other("Empty DMM fragment"));
            }
            return Ok(Some(Payload {
                key: URL_SAFE_NO_PAD.encode(Sha256::digest(fragment.as_bytes())),
                entries: decode_hashlist_payload(fragment)?,
            }));
        };
        let uuid = uuid::Uuid::parse_str(id).map_err(|_| JobError::other("Invalid DMM list ID"))?;
        if !uuid.to_string().eq_ignore_ascii_case(id) || !visited.insert(uuid) || visited.len() > 3
        {
            return Err(JobError::other("Invalid or recursive DMM list reference"));
        }
        text = github_get_text(http, &format!("{root}/lists/{uuid}.txt"), token).await?;
    }
}

fn decode_hashlist_payload(encoded: &str) -> Result<Vec<HashlistEntry>, JobError> {
    // Decompress using the lz-str crate (LZString.decompressFromEncodedURIComponent)
    let decompressed = match lz_str::decompress_from_encoded_uri_component(encoded) {
        Some(d) => d,
        None => {
            warn!("dmm_hashlist: LZString decompression returned None");
            return Err(JobError::other("Invalid compressed DMM payload"));
        }
    };

    // lz_str returns Vec<u16>; convert to UTF-16 string
    let json_str = match String::from_utf16(&decompressed) {
        Ok(s) => s,
        Err(e) => {
            warn!("dmm_hashlist: UTF-16 decode error: {e}");
            return Err(JobError::other("Invalid DMM text"));
        }
    };

    let payload: serde_json::Value = match serde_json::from_str(&json_str) {
        Ok(v) => v,
        Err(e) => {
            warn!("dmm_hashlist: JSON parse error: {e}");
            return Err(JobError::other("Invalid DMM JSON"));
        }
    };

    let torrent_rows: &Vec<serde_json::Value> = match &payload {
        serde_json::Value::Array(arr) => arr,
        serde_json::Value::Object(obj) => match obj.get("torrents") {
            Some(serde_json::Value::Array(arr)) => arr,
            _ => return Err(JobError::other("Missing DMM torrents")),
        },
        _ => return Err(JobError::other("Invalid DMM payload")),
    };

    let mut entries = Vec::new();
    for row in torrent_rows {
        let obj = match row.as_object() {
            Some(o) => o,
            None => continue,
        };

        let filename = match obj.get("filename").and_then(|v| v.as_str()) {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => continue,
        };

        let info_hash = match obj.get("hash").and_then(|v| v.as_str()) {
            Some(s) => s.to_lowercase(),
            None => continue,
        };

        if !INFO_HASH_RE.is_match(&info_hash) {
            continue;
        }

        let size = obj
            .get("bytes")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
            .max(0);

        entries.push(HashlistEntry {
            filename,
            info_hash,
            size,
        });
    }

    // Deduplicate by info_hash (keep first occurrence)
    let mut seen = std::collections::HashSet::new();
    entries.retain(|e| seen.insert(e.info_hash.clone()));

    if entries.is_empty() && !torrent_rows.is_empty() {
        return Err(JobError::other("No valid DMM rows"));
    }
    Ok(entries)
}

// ─── Stream building ────────────────────────────────────────────────────────────

fn build_series_files(entry: &HashlistEntry, parsed: &parser::ParsedTitle) -> Vec<StreamFile> {
    let mut files = Vec::new();
    if parsed.seasons.is_empty() {
        return files;
    }

    if !parsed.episodes.is_empty() {
        for &episode in &parsed.episodes {
            files.push(StreamFile {
                file_index: 0,
                filename: entry.filename.clone(),
                season_number: parsed.seasons[0],
                episode_number: episode,
            });
        }
    } else {
        for &season in &parsed.seasons {
            files.push(StreamFile {
                file_index: 0,
                filename: entry.filename.clone(),
                season_number: season,
                episode_number: 1,
            });
        }
    }

    files
}

struct ResolvedStream {
    meta: SearchMeta,
    media_type: String,
    parsed: parser::ParsedTitle,
    files: Vec<StreamFile>,
    season: Option<i32>,
    episode: Option<i32>,
}

// ─── DB helpers ───────────────────────────────────────────────────────────────

/// Parse, resolve, validate, and persist a single hashlist entry.
///
/// Returns true if a new row was inserted, false if skipped or already present.
async fn store_torrent_stream(
    pool: &sqlx::PgPool,
    http: &reqwest::Client,
    entry: &HashlistEntry,
    tmdb_api_key: Option<&str>,
    tvdb_api_key: Option<&str>,
    cinemeta_fallback: bool,
    keyword_filters: &KeywordFilterCache,
    repairs: &media_resolve::DmmRepairs,
) -> Result<bool, JobError> {
    // An existing hash may still need its media link repaired by the store.
    if keyword_filters.matches_blocked_keyword(&entry.filename) {
        return Ok(false);
    }

    let parsed = parser::parse_title(&entry.filename);

    let is_series = !parsed.seasons.is_empty() || !parsed.episodes.is_empty();
    let media_type = if is_series { "series" } else { "movie" };
    let title = parsed
        .title
        .as_deref()
        .filter(|t| !t.is_empty())
        .unwrap_or(entry.filename.as_str());

    let Some(meta) = media_resolve::search_meta_for_dmm_hashlist(
        pool,
        http,
        title,
        parsed.year,
        is_series,
        tmdb_api_key,
        tvdb_api_key,
        cinemeta_fallback,
        Some(entry.filename.as_str()),
        parsed.episodes.first().copied(),
        repairs,
    )
    .await?
    else {
        return Ok(false);
    };

    let files = if is_series {
        build_series_files(entry, &parsed)
    } else {
        vec![]
    };
    let season = parsed.seasons.first().copied();
    let episode = parsed.episodes.first().copied();

    let resolved = ResolvedStream {
        meta,
        media_type: media_type.to_string(),
        parsed,
        files,
        season,
        episode,
    };

    let stream = ScrapedStream {
        info_hash: entry.info_hash.clone(),
        name: entry.filename.clone(),
        source: "dmm_hashlist".to_string(),
        seeders: Some(0),
        size: Some(entry.size),
        parsed: resolved.parsed,
        files: resolved.files,
        is_cached: false,
        torrent_type: TorrentType::Public,
        torrent_file: None,
        announce_list: vec![],
        uploader: None,
    };

    if resolved.meta.media_id.0 <= 0 {
        return Ok(false);
    }
    let opts = stream_convert::scraper_store_opts(
        resolved.meta.media_id,
        &resolved.media_type,
        resolved.season,
        resolved.episode,
    );
    Ok(
        crate::db::store_torrent_stream(pool, &(&stream).into(), &opts)
            .await?
            .was_inserted(),
    )
}

// ─── Commit processing ────────────────────────────────────────────────────────

struct CommitStats {
    files_processed: usize,
    streams_created: usize,
    next_parent_sha: Option<String>,
}

fn redis_error(e: fred::error::Error) -> JobError {
    JobError::other(format!("DMM checkpoint: {e}"))
}

// Persist only complete chunks. A retry replays at most one chunk, and the
// caller marks the entire blob seen only after the final chunk succeeds.
async fn store_chunks<'a, Store, Save>(
    entries: &'a [HashlistEntry],
    offset: usize,
    mut store: impl FnMut(&'a HashlistEntry) -> Store,
    mut save: impl FnMut(usize) -> Save,
) -> Result<usize, JobError>
where
    Store: Future<Output = Result<bool, JobError>> + Send,
    Save: Future<Output = Result<(), JobError>> + Send,
{
    let remaining = entries
        .get(offset..)
        .ok_or_else(|| JobError::other("Invalid DMM offset"))?;
    let mut created = 0;
    let mut done = offset;
    for chunk in remaining.chunks(50) {
        for entry in chunk {
            created += usize::from(store(entry).await?);
        }
        done += chunk.len();
        if done < entries.len() {
            save(done).await?;
        }
    }
    Ok(created)
}

fn check_file_count(count: usize) -> Result<(), JobError> {
    if count >= 3000 {
        return Err(JobError::other(
            "GitHub's 3000-file commit limit reached; refusing to checkpoint a potentially truncated diff",
        ));
    }
    Ok(())
}

const COMPLETE_FILE: &str = r#"
    redis.call('HDEL', KEYS[2], ARGV[1])
    return redis.call('SADD', KEYS[1], ARGV[1])
"#;

async fn process_commit(
    ctx: &JobCtx,
    http: &reqwest::Client,
    pool: &sqlx::PgPool,
    redis: &fred::clients::Client,
    app_cfg: &AppConfig,
    commit_sha: &str,
    tmdb_api_key: Option<&str>,
    tvdb_api_key: Option<&str>,
    cinemeta_fallback: bool,
    github_token: Option<&str>,
    keyword_filters: &KeywordFilterCache,
    repairs: &media_resolve::DmmRepairs,
) -> Result<CommitStats, JobError> {
    let commit_url = format!(
        "https://api.github.com/repos/{}/{}/commits/{}",
        app_cfg.dmm_hashlist_repo_owner, app_cfg.dmm_hashlist_repo_name, commit_sha
    );
    let commit_data =
        github_get_json(http, &format!("{commit_url}?per_page=100"), github_token).await?;

    let next_parent_sha = commit_data
        .get("parents")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|p| p.get("sha"))
        .and_then(|v| v.as_str())
        .map(str::to_string);

    let mut files = commit_data["files"]
        .as_array()
        .ok_or_else(|| JobError::other("Missing commit files"))?
        .clone();
    while !files.is_empty() && files.len().is_multiple_of(100) {
        check_file_count(files.len())?;
        let page = files.len() / 100 + 1;
        let data = github_get_json(
            http,
            &format!("{commit_url}?per_page=100&page={page}"),
            github_token,
        )
        .await?;
        let batch = data["files"]
            .as_array()
            .ok_or_else(|| JobError::other("Missing commit files"))?;
        files.extend_from_slice(batch);
        if batch.len() < 100 {
            break;
        }
    }
    check_file_count(files.len())?;
    let root = format!(
        "https://raw.githubusercontent.com/{}/{}/{commit_sha}",
        app_cfg.dmm_hashlist_repo_owner, app_cfg.dmm_hashlist_repo_name
    );

    let mut files_processed = 0usize;
    let mut streams_created = 0usize;

    for file_data in &files {
        let file_path = match file_data.get("filename").and_then(|v| v.as_str()) {
            Some(p) => p,
            None => continue,
        };

        if file_data["status"] == "removed"
            || !(file_path.ends_with(".html")
                || (file_path.starts_with("lists/") && file_path.ends_with(".txt")))
        {
            continue;
        }

        let url = raw_url(&root, file_path)?;
        let text = github_get_text(http, url.as_str(), github_token).await?;
        let Some(Payload { key, entries }) =
            resolve_payload(http, &root, github_token, file_path, text).await?
        else {
            continue;
        };
        // An unchanged wrapper can point to a different list in another revision.
        let payload_key = key.as_str();
        if redis
            .sismember::<bool, _, _>(PROCESSED_FILES_KEY, payload_key)
            .await
            .map_err(redis_error)?
        {
            continue;
        }

        let offset = redis
            .hget::<Option<usize>, _, _>(OFFSETS_KEY, payload_key)
            .await
            .map_err(redis_error)?
            .unwrap_or_default();
        let file_new = store_chunks(
            &entries,
            offset,
            |entry| async move {
                if ctx.is_cancelled() {
                    return Err(JobError::Cancelled);
                }
                store_torrent_stream(
                    pool,
                    http,
                    entry,
                    tmdb_api_key,
                    tvdb_api_key,
                    cinemeta_fallback,
                    keyword_filters,
                    repairs,
                )
                .await
            },
            |done| async move {
                redis
                    .hset::<(), _, _>(OFFSETS_KEY, (payload_key, done))
                    .await
                    .map_err(redis_error)
            },
        )
        .await?;

        streams_created += file_new;
        files_processed += 1;

        redis
            .eval::<i64, _, _, _>(
                COMPLETE_FILE,
                vec![PROCESSED_FILES_KEY, OFFSETS_KEY],
                payload_key,
            )
            .await
            .map_err(redis_error)?;

        info!(
            "dmm_hashlist: file={} entries={} new={}",
            file_path,
            entries.len(),
            file_new
        );
    }

    Ok(CommitStats {
        files_processed,
        streams_created,
        next_parent_sha,
    })
}

// ─── Run stats + status ───────────────────────────────────────────────────────

#[derive(Default, Clone)]
struct RunStats {
    incr_commits: usize,
    incr_files: usize,
    incr_streams: usize,
    bf_commits: usize,
    bf_files: usize,
    bf_streams: usize,
}

impl RunStats {
    fn made_progress(&self) -> bool {
        self.incr_commits
            + self.incr_files
            + self.incr_streams
            + self.bf_commits
            + self.bf_files
            + self.bf_streams
            > 0
    }

    fn absorb(&mut self, other: &RunStats) {
        self.incr_commits += other.incr_commits;
        self.incr_files += other.incr_files;
        self.incr_streams += other.incr_streams;
        self.bf_commits += other.bf_commits;
        self.bf_files += other.bf_files;
        self.bf_streams += other.bf_streams;
    }
}

/// Publish progress and report whether both backfill and incremental work are complete.
async fn write_dmm_status(
    redis: &fred::clients::Client,
    app_cfg: &AppConfig,
) -> Result<bool, JobError> {
    let latest_commit_sha: Option<String> = redis.get(LATEST_SHA_KEY).await.map_err(redis_error)?;
    let cursor = read_cursor(redis).await?;
    let backfill_next_raw: Option<String> =
        redis.get(BACKFILL_SHA_KEY).await.map_err(redis_error)?;
    let backfill_complete = backfill_next_raw.as_deref() == Some(BACKFILL_DONE);
    let backfill_next_commit_sha = if backfill_complete {
        None
    } else {
        backfill_next_raw
    };
    let processed_file_sha_count: i64 = redis
        .scard(PROCESSED_FILES_KEY)
        .await
        .map_err(redis_error)?;

    let status = serde_json::json!({
        "enabled": app_cfg.is_scrap_from_dmm_hashlist,
        "scheduler_disabled": app_cfg.disable_dmm_hashlist_scraper,
        "cron_expression": "0 * * * *",
        "repo": format!(
            "{}/{}",
            app_cfg.dmm_hashlist_repo_owner, app_cfg.dmm_hashlist_repo_name
        ),
        "branch": app_cfg.dmm_hashlist_branch,
        "sync_interval_hours": app_cfg.dmm_hashlist_sync_ttl / 3600,
        "commits_per_run": app_cfg.dmm_hashlist_commits_per_run,
        "backfill_commits_per_run": app_cfg.dmm_hashlist_backfill_commits_per_run,
        "latest_commit_sha": latest_commit_sha,
        "incremental_cursor": cursor,
        "backfill_next_commit_sha": backfill_next_commit_sha,
        "backfill_complete": backfill_complete,
        "processed_file_sha_count": processed_file_sha_count,
    });

    let payload =
        serde_json::to_string(&status).map_err(|e| JobError::other(format!("status JSON: {e}")))?;
    redis
        .set::<(), _, _>(STATUS_KEY, payload.as_str(), None, None, false)
        .await
        .map_err(redis_error)?;
    Ok(backfill_complete && cursor.is_none())
}

async fn reset_checkpoints(redis: &fred::clients::Client) -> Result<(), JobError> {
    redis
        .del::<(), _>(vec![
            LATEST_SHA_KEY,
            CURSOR_KEY,
            OFFSETS_KEY,
            BACKFILL_SHA_KEY,
            PROCESSED_FILES_KEY,
        ])
        .await
        .map_err(redis_error)
}

// Comparison order can interleave independent branches. A partially processed
// page is progress within a fixed range, not a new ancestor of every pending SHA.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct Cursor {
    base: Option<String>,
    target: String,
    total: usize,
    done: usize,
    last_processed_sha: Option<String>,
}

async fn read_cursor(redis: &fred::clients::Client) -> Result<Option<Cursor>, JobError> {
    redis
        .get::<Option<String>, _>(CURSOR_KEY)
        .await
        .map_err(redis_error)?
        .map(|raw| serde_json::from_str(&raw))
        .transpose()
        .map_err(Into::into)
}

impl Cursor {
    fn page_url(&self, repo: &str) -> String {
        if let Some(base) = &self.base {
            format!(
                "{repo}/compare/{base}...{}?per_page=100&page={}",
                self.target,
                self.done / 100 + 1
            )
        } else {
            format!("{repo}/commits?sha={}&per_page={}", self.target, self.total)
        }
    }

    fn batch(&self, data: &serde_json::Value, limit: usize) -> Result<Vec<String>, JobError> {
        let page = pending_commits(data, self.base.as_deref(), 100)?;
        let skip = self.done % 100;
        let expected = self
            .total
            .checked_sub(self.done)
            .ok_or_else(|| JobError::other("Invalid DMM cursor"))?;
        if expected == 0
            || page.len() != (skip + expected).min(100)
            || (self.base.is_some() && comparison_size(data)? != self.total)
            || (skip + expected <= 100 && page.last() != Some(&self.target))
        {
            return Err(JobError::other(
                "Incomplete or inconsistent DMM history page",
            ));
        }
        Ok(page.into_iter().skip(skip).take(limit).collect())
    }
}

fn comparison_size(data: &serde_json::Value) -> Result<usize, JobError> {
    data["total_commits"]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n > 0)
        .ok_or_else(|| JobError::other("Missing DMM comparison size"))
}

async fn incremental_batch(
    http: &reqwest::Client,
    redis: &fred::clients::Client,
    repo: &str,
    branch: &str,
    token: Option<&str>,
    limit: usize,
) -> Result<Option<(Cursor, Vec<String>)>, JobError> {
    if let Some(cursor) = read_cursor(redis).await? {
        let data = github_get_json(http, &cursor.page_url(repo), token).await?;
        let batch = cursor.batch(&data, limit)?;
        return Ok(Some((cursor, batch)));
    }
    let base = redis
        .get::<Option<String>, _>(LATEST_SHA_KEY)
        .await
        .map_err(redis_error)?;
    let count = if base.is_some() { 1 } else { limit };
    let url = format!("{repo}/commits?sha={branch}&per_page={count}");
    let head = github_get_json(http, &url, token).await?;
    let target = head[0]["sha"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| JobError::other("Missing DMM branch head"))?
        .to_owned();
    if base.as_ref() == Some(&target) {
        return Ok(None);
    }
    let mut cursor = Cursor {
        base,
        target,
        done: 0,
        total: 0,
        last_processed_sha: None,
    };
    let data = if cursor.base.is_some() {
        let page = github_get_json(http, &cursor.page_url(repo), token).await?;
        cursor.total = comparison_size(&page)?;
        page
    } else {
        cursor.total = head.as_array().map_or(0, Vec::len);
        head
    };
    let batch = cursor.batch(&data, limit)?;
    redis
        .set::<(), _, _>(
            CURSOR_KEY,
            serde_json::to_string(&cursor)?,
            None,
            None,
            false,
        )
        .await
        .map_err(redis_error)?;
    Ok(Some((cursor, batch)))
}

const FINISH_RANGE: &str = r#"
    redis.call('SET', KEYS[1], ARGV[1])
    return redis.call('DEL', KEYS[2])
"#;

async fn advance_cursor(
    redis: &fred::clients::Client,
    cursor: &mut Cursor,
    sha: String,
) -> Result<(), JobError> {
    cursor.done += 1;
    if cursor.done == cursor.total {
        redis
            .eval::<i64, _, _, _>(
                FINISH_RANGE,
                vec![LATEST_SHA_KEY, CURSOR_KEY],
                cursor.target.as_str(),
            )
            .await
            .map_err(redis_error)?;
    } else {
        cursor.last_processed_sha = Some(sha);
        redis
            .set::<(), _, _>(
                CURSOR_KEY,
                serde_json::to_string(cursor)?,
                None,
                None,
                false,
            )
            .await
            .map_err(redis_error)?;
    }
    Ok(())
}

fn pending_commits(
    data: &serde_json::Value,
    checkpoint: Option<&str>,
    limit: usize,
) -> Result<Vec<String>, JobError> {
    // GitHub compare pages are oldest-first, unlike the branch commits endpoint.
    let rows = if let Some(base) = checkpoint {
        if data["merge_base_commit"]["sha"] != base
            || !matches!(data["status"].as_str(), Some("ahead" | "identical"))
        {
            return Err(JobError::other(
                "DMM checkpoint is not an ancestor of the branch",
            ));
        }
        &data["commits"]
    } else {
        data
    };
    let mut commits = rows
        .as_array()
        .ok_or_else(|| JobError::other("Missing DMM commits"))?
        .iter()
        .take(limit)
        .map(|row| {
            row["sha"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| JobError::other("Missing DMM commit SHA"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if checkpoint.is_none() {
        commits.reverse();
    } else if data["status"] == "ahead" && commits.is_empty() {
        return Err(JobError::other("Empty DMM comparison"));
    }
    Ok(commits)
}

async fn run_ingestion(
    http: &reqwest::Client,
    pool: &sqlx::PgPool,
    redis: &fred::clients::Client,
    app_cfg: &AppConfig,
    ctx: &JobCtx,
    tmdb_api_key: Option<&str>,
    tvdb_api_key: Option<&str>,
    cinemeta_fallback: bool,
    keyword_filters: &KeywordFilterCache,
    repairs: &media_resolve::DmmRepairs,
) -> Result<RunStats, JobError> {
    let github_token = app_cfg.dmm_hashlist_github_token.as_deref();
    let mut stats = RunStats::default();

    if app_cfg.dmm_hashlist_commits_per_run == 0
        && app_cfg.dmm_hashlist_backfill_commits_per_run == 0
    {
        info!("dmm_hashlist: both incremental and backfill limits are 0, nothing to do");
        return Ok(stats);
    }

    // ── Incremental pass ────────────────────────────────────────────────

    if app_cfg.dmm_hashlist_commits_per_run > 0 {
        let limit = app_cfg.dmm_hashlist_commits_per_run.min(100);
        let repo = format!(
            "https://api.github.com/repos/{}/{}",
            app_cfg.dmm_hashlist_repo_owner, app_cfg.dmm_hashlist_repo_name
        );
        if let Some((mut cursor, to_process)) = incremental_batch(
            http,
            redis,
            &repo,
            &app_cfg.dmm_hashlist_branch,
            github_token,
            limit,
        )
        .await?
        {
            for commit_sha in to_process {
                if ctx.is_cancelled() {
                    return Err(JobError::Cancelled);
                }

                let commit_stats = process_commit(
                    ctx,
                    http,
                    pool,
                    redis,
                    app_cfg,
                    &commit_sha,
                    tmdb_api_key,
                    tvdb_api_key,
                    cinemeta_fallback,
                    github_token,
                    keyword_filters,
                    repairs,
                )
                .await?;
                advance_cursor(redis, &mut cursor, commit_sha).await?;
                write_dmm_status(redis, app_cfg).await?;
                stats.incr_commits += 1;
                stats.incr_files += commit_stats.files_processed;
                stats.incr_streams += commit_stats.streams_created;
            }
        }
    }

    // ── Backfill pass ────────────────────────────────────────────────────

    if app_cfg.dmm_hashlist_backfill_commits_per_run > 0 {
        let backfill_sha: Option<String> = redis
            .get::<Option<String>, _>(BACKFILL_SHA_KEY)
            .await
            .map_err(redis_error)?;

        let next_sha = match backfill_sha.as_deref() {
            Some(BACKFILL_DONE) => {
                debug!("dmm_hashlist: backfill already complete");
                None
            }
            Some(sha) => Some(sha.to_string()),
            None => {
                let latest_sha: Option<String> = redis
                    .get::<Option<String>, _>(LATEST_SHA_KEY)
                    .await
                    .unwrap_or(None);

                if let Some(ref sha) = latest_sha {
                    let commit_url = format!(
                        "https://api.github.com/repos/{}/{}/commits/{}",
                        app_cfg.dmm_hashlist_repo_owner, app_cfg.dmm_hashlist_repo_name, sha
                    );
                    match github_get_json(http, &commit_url, github_token).await {
                        Ok(data) => {
                            let parent = data
                                .get("parents")
                                .and_then(|v| v.as_array())
                                .and_then(|arr| arr.first())
                                .and_then(|p| p.get("sha"))
                                .and_then(|v| v.as_str())
                                .map(str::to_string);

                            if let Some(ref p) = parent {
                                let _ = redis
                                    .set::<(), _, _>(
                                        BACKFILL_SHA_KEY,
                                        p.as_str(),
                                        None,
                                        None,
                                        false,
                                    )
                                    .await;
                            }
                            parent
                        }
                        Err(e) => {
                            warn!("dmm_hashlist: backfill seed fetch failed: {e}");
                            None
                        }
                    }
                } else {
                    None
                }
            }
        };

        // Only persist the backfill position when we actually had a starting SHA.
        // If next_sha is None here it means latest_commit_sha hasn't been established
        // yet (first ever run), so we must NOT write __done__ — otherwise backfill
        // would be considered complete before a single commit was processed.
        let had_backfill_start = next_sha.is_some();

        let mut current_sha = next_sha;
        while let Some(ref sha) = current_sha.clone() {
            if ctx.is_cancelled() {
                return Err(JobError::Cancelled);
            }
            if stats.bf_commits >= app_cfg.dmm_hashlist_backfill_commits_per_run {
                break;
            }

            match process_commit(
                ctx,
                http,
                pool,
                redis,
                app_cfg,
                sha,
                tmdb_api_key,
                tvdb_api_key,
                cinemeta_fallback,
                github_token,
                keyword_filters,
                repairs,
            )
            .await
            {
                Ok(commit_stats) => {
                    stats.bf_commits += 1;
                    stats.bf_files += commit_stats.files_processed;
                    stats.bf_streams += commit_stats.streams_created;
                    current_sha = commit_stats.next_parent_sha;
                }
                Err(e) => {
                    warn!("dmm_hashlist: backfill commit {} failed: {e}", sha);
                    break;
                }
            }
        }

        if had_backfill_start {
            let sentinel = current_sha.as_deref().unwrap_or(BACKFILL_DONE);
            let _ = redis
                .set::<(), _, _>(BACKFILL_SHA_KEY, sentinel, None, None, false)
                .await;
        }
    }

    // Refresh the TTL on the processed-file-shas set so it never grows
    // unbounded: if the set goes untouched for 90 days it will be evicted.
    const PROCESSED_FILES_TTL_SECS: i64 = 90 * 24 * 3600; // 90 days
    let _ = redis
        .expire::<i64, _>(PROCESSED_FILES_KEY, PROCESSED_FILES_TTL_SECS, None)
        .await;

    info!(
        "dmm_hashlist: incremental commits={} files={} streams={} | backfill commits={} files={} streams={}",
        stats.incr_commits,
        stats.incr_files,
        stats.incr_streams,
        stats.bf_commits,
        stats.bf_files,
        stats.bf_streams,
    );

    Ok(stats)
}

// ─── Handler ──────────────────────────────────────────────────────────────────

pub struct DmmHashlistScraper;

#[async_trait]
impl JobHandler for DmmHashlistScraper {
    const QUEUE: &'static str = "dmm_hashlist";
    const CONCURRENCY: usize = 1;
    type Args = serde_json::Value;

    async fn run(&self, args: Self::Args, ctx: JobCtx) -> Result<(), JobError> {
        let full = args.get("full").and_then(|v| v.as_bool()).unwrap_or(false);
        let reset = args
            .get("reset_checkpoints")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let app_cfg = &ctx.state.config;
        let http = &ctx.state.http;
        let pool = &ctx.state.pool;
        let redis = &ctx.state.redis;

        if reset {
            reset_checkpoints(redis).await?;
        }

        let tmdb_api_key = app_cfg.tmdb_api_key.as_deref();
        let tvdb_api_key = app_cfg.tvdb_api_key.as_deref();
        let cinemeta_fallback = app_cfg.imdb_cinemeta_fallback_enabled;
        let kf = ctx
            .state
            .keyword_filters
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();

        let mut totals = RunStats::default();
        let repairs = media_resolve::DmmRepairs::default();

        if full {
            for _ in 0..FULL_INGEST_MAX_ITERATIONS {
                if ctx.is_cancelled() {
                    return Err(JobError::Cancelled);
                }

                let iteration_stats = run_ingestion(
                    http,
                    pool,
                    redis,
                    app_cfg,
                    &ctx,
                    tmdb_api_key,
                    tvdb_api_key,
                    cinemeta_fallback,
                    &kf,
                    &repairs,
                )
                .await?;
                totals.absorb(&iteration_stats);
                let complete = write_dmm_status(redis, app_cfg).await?;
                if complete || !iteration_stats.made_progress() {
                    break;
                }
            }
        } else {
            let iteration_stats = run_ingestion(
                http,
                pool,
                redis,
                app_cfg,
                &ctx,
                tmdb_api_key,
                tvdb_api_key,
                cinemeta_fallback,
                &kf,
                &repairs,
            )
            .await?;
            totals.absorb(&iteration_stats);
            write_dmm_status(redis, app_cfg).await?;
        }

        info!(
            "dmm_hashlist: run complete — incremental commits={} files={} streams={} | backfill commits={} files={} streams={}",
            totals.incr_commits,
            totals.incr_files,
            totals.incr_streams,
            totals.bf_commits,
            totals.bf_files,
            totals.bf_streams,
        );

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires migrated TEST_DATABASE_URL"]
    async fn retry_repairs_missing_media_link_without_counting_an_insert() {
        let pool = sqlx::PgPool::connect(&std::env::var("TEST_DATABASE_URL").unwrap())
            .await
            .unwrap();
        let media_id: i32 = sqlx::query_scalar(
            "INSERT INTO media (type,title,year,adult,is_blocked,is_public,is_user_created,total_streams,nudity_status,created_at)
             VALUES ($1,'Dmm Retry Fixture',2001,false,false,true,false,0,'UNKNOWN',now()) RETURNING id"
        ).bind(crate::db::MediaType::Movie).fetch_one(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO media_external_id (media_id,provider,external_id) VALUES ($1,'tmdb',$2)",
        )
        .bind(media_id)
        .bind(format!("fixture-{media_id}"))
        .execute(&pool)
        .await
        .unwrap();
        let entry = HashlistEntry {
            filename: "Dmm.Retry.Fixture.2001.1080p.mkv".into(),
            info_hash: format!("00000000{}", uuid::Uuid::new_v4().simple()),
            size: 1000,
        };
        let http = reqwest::Client::new();
        let filters = KeywordFilterCache::default();
        let repairs = media_resolve::DmmRepairs::default();
        let store =
            || store_torrent_stream(&pool, &http, &entry, None, None, false, &filters, &repairs);
        assert!(store().await.unwrap());
        let stream_id: i32 =
            sqlx::query_scalar("SELECT stream_id FROM torrent_stream WHERE info_hash=$1")
                .bind(&entry.info_hash)
                .fetch_one(&pool)
                .await
                .unwrap();
        sqlx::query("DELETE FROM stream_media_link WHERE stream_id=$1")
            .bind(stream_id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(!store().await.unwrap());
        assert!(!store().await.unwrap());
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM stream_media_link WHERE stream_id=$1 AND media_id=$2",
        )
        .bind(stream_id)
        .bind(media_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query("DELETE FROM stream WHERE id=$1")
            .bind(stream_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM media WHERE id=$1")
            .bind(media_id)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn interrupted_file_resumes_after_last_complete_chunk() {
        let rows: Vec<_> = (0..104)
            .map(|size| HashlistEntry {
                filename: "Example.mkv".into(),
                info_hash: format!("{size:040x}"),
                size,
            })
            .collect();
        let mut offset = 0;
        let first = store_chunks(
            &rows,
            0,
            |entry| async move {
                if entry.size == 53 {
                    return Err(JobError::other("write failed"));
                }
                Ok(true)
            },
            |done| {
                offset = done;
                std::future::ready(Ok(()))
            },
        )
        .await;
        assert!(first.is_err());
        assert_eq!(offset, 50);
        let mut retried = Vec::new();
        let count = store_chunks(
            &rows,
            offset,
            |entry| {
                retried.push(entry.size);
                std::future::ready(Ok(entry.size >= 53))
            },
            |done| {
                offset = done;
                std::future::ready(Ok(()))
            },
        )
        .await
        .unwrap();
        assert_eq!(retried, (50..104).collect::<Vec<_>>());
        assert_eq!(count, 51);
        assert_eq!(offset, 100);
    }

    #[test]
    fn oldest_pending_commits_win_even_with_a_large_backlog() {
        use serde_json::json;
        let history = json!({"status":"ahead","merge_base_commit":{"sha":"base"},
            "ahead_by":1500,"commits":[{"sha":"a"},{"sha":"b"},{"sha":"c"}]});
        assert_eq!(
            pending_commits(&history, Some("base"), 2).unwrap(),
            ["a", "b"]
        );
        assert!(pending_commits(&history, Some("lost"), 2).is_err());
        assert_eq!(
            pending_commits(&json!([{"sha":"b"},{"sha":"a"}]), None, 2).unwrap(),
            ["a", "b"]
        );
    }

    #[tokio::test]
    async fn stored_and_inline_lists_decode_at_the_same_revision() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
        let server = MockServer::start().await;
        let root = format!("{}/revision", server.uri());
        let id = "aaaaaaaa-1111-2222-3333-bbbbbbbbbbbb";
        let payload = lz_str::compress_to_encoded_uri_component(
            r#"{"torrents":[{"filename":"Example.mkv","hash":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}]}"#,
        );
        Mock::given(path(format!("/revision/lists/{id}.txt")))
            .respond_with(ResponseTemplate::new(200).set_body_string(payload.clone()))
            .expect(1)
            .mount(&server)
            .await;
        let http = reqwest::Client::new();
        for fragment in [format!("id={id}"), payload] {
            let html = format!(
                r#"<iframe src="https://debridmediamanager.com/hashlist#{fragment}"></iframe>"#
            );
            let rows = resolve_payload(&http, &root, None, "list.html", format!("Welcome {html}"))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(rows.entries[0].filename, "Example.mkv");
        }
    }

    #[tokio::test]
    async fn unusable_lists_fail_instead_of_becoming_empty_successes() {
        let server = wiremock::MockServer::start().await;
        let http = reqwest::Client::new();
        for text in [
            "id=../other",
            "id=aaaaaaaa-1111-2222-3333-bbbbbbbbbbbb",
            "<html/>",
            "bad",
        ] {
            assert!(
                resolve_payload(&http, &server.uri(), None, "lists/list.txt", text.into())
                    .await
                    .is_err()
            );
        }
    }

    #[test]
    fn iframe_uses_exact_src_and_raw_urls_preserve_filename() {
        let page = r#"<iframe title="x" src = 'https://debridmediamanager.com/hashlist#valid' data-src="https://debridmediamanager.com/hashlist#bad"></iframe>"#;
        assert_eq!(extract_hash_fragment(page).as_deref(), Some("valid"));
        assert_eq!(
            raw_url("https://example.org/revision", "lists/Summer #1?%.html")
                .unwrap()
                .as_str(),
            "https://example.org/revision/lists/Summer%20%231%3F%25.html"
        );
        assert!(check_file_count(2999).is_ok());
        assert!(check_file_count(3000).is_err());
    }

    #[tokio::test]
    async fn unrelated_html_is_skipped_but_broken_wrappers_fail() {
        let http = reqwest::Client::new();
        let index = "<iframe data-src='https://debridmediamanager.com/hashlist#bad'></iframe>";
        assert!(
            resolve_payload(&http, "", None, "index.html", index.into())
                .await
                .unwrap()
                .is_none()
        );
        for fragment in ["", "#", "#bad"] {
            let page = format!(
                "<iframe src='https://debridmediamanager.com/hashlist{fragment}'></iframe>"
            );
            assert!(
                resolve_payload(&http, "", None, "bad.html", page)
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn shared_wrapper_tracks_the_resolved_list_across_revisions() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
        let server = MockServer::start().await;
        let id = "aaaaaaaa-1111-2222-3333-bbbbbbbbbbbb";
        let wrapper =
            format!("<iframe src='https://debridmediamanager.com/hashlist#id={id}'></iframe>");
        let http = reqwest::Client::new();
        let mut keys = Vec::new();
        for rev in ["first", "second"] {
            let root = format!("{}/{rev}", server.uri());
            let body = lz_str::compress_to_encoded_uri_component(
                format!(r#"{{"title":"{rev}","torrents":[]}}"#).as_str(),
            );
            Mock::given(path(format!("/{rev}/lists/{id}.txt")))
                .respond_with(ResponseTemplate::new(200).set_body_string(body.clone()))
                .mount(&server)
                .await;
            let direct = resolve_payload(&http, &root, None, "list.txt", body)
                .await
                .unwrap()
                .unwrap();
            for _ in 0..2 {
                let wrapped = resolve_payload(&http, &root, None, "same.html", wrapper.clone())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(direct.key, wrapped.key);
            }
            keys.push(direct.key);
        }
        assert_ne!(keys[0], keys[1]);
    }

    #[test]
    fn pinned_history_handles_page_boundaries_and_short_bootstrap() {
        use serde_json::json;
        let mut cursor = Cursor {
            base: Some("a".into()),
            target: "merge".into(),
            total: 101,
            done: 99,
            last_processed_sha: None,
        };
        let page = json!({"status":"ahead","merge_base_commit":{"sha":"a"},"total_commits":101,
            "commits":(1..=100).map(|i|json!({"sha":i.to_string()})).collect::<Vec<_>>()});
        assert_eq!(cursor.batch(&page, 4).unwrap(), ["100"]);
        cursor.done += 1;
        assert!(
            cursor
                .page_url("repo")
                .ends_with("a...merge?per_page=100&page=2")
        );
        let mut last = json!({"status":"ahead","merge_base_commit":{"sha":"a"},"total_commits":101,"commits":[{"sha":"wrong"}]});
        assert!(cursor.batch(&last, 1).is_err());
        last["commits"][0]["sha"] = json!("merge");
        assert_eq!(cursor.batch(&last, 1).unwrap(), ["merge"]);
        let initial = Cursor {
            base: None,
            total: 2,
            done: 1,
            ..cursor
        };
        assert_eq!(
            initial
                .batch(&json!([{"sha":"merge"},{"sha":"older"}]), 1)
                .unwrap(),
            ["merge"]
        );
    }

    #[tokio::test]
    #[ignore = "requires a disposable empty TEST_REDIS_URL and SECRET_KEY"]
    async fn merge_retries_publish_partial_progress_without_switching_branches() {
        use serde_json::json;
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
        let redis = crate::cache::client::build(&std::env::var("TEST_REDIS_URL").unwrap())
            .await
            .unwrap();
        for key in [
            CURSOR_KEY,
            BACKFILL_SHA_KEY,
            LATEST_SHA_KEY,
            OFFSETS_KEY,
            PROCESSED_FILES_KEY,
            STATUS_KEY,
        ] {
            assert!(!redis.exists::<bool, _>(key).await.unwrap());
        }
        let server = MockServer::start().await;
        let repo = server.uri();
        let http = reqwest::Client::new();
        Mock::given(path("/commits"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"sha":"merge"}])))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(path("/compare/start...merge"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status":"ahead","merge_base_commit":{"sha":"start"},"total_commits":3,
                "commits":[{"sha":"left"},{"sha":"right"},{"sha":"merge"}]
            })))
            .mount(&server)
            .await;
        redis
            .set::<(), _, _>(LATEST_SHA_KEY, "start", None, None, false)
            .await
            .unwrap();
        redis
            .set::<(), _, _>(BACKFILL_SHA_KEY, BACKFILL_DONE, None, None, false)
            .await
            .unwrap();
        for expected in ["left", "right", "merge"] {
            let (mut cursor, batch) = incremental_batch(&http, &redis, &repo, "main", None, 1)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(batch, [expected]);
            assert_eq!(
                redis.get::<String, _>(LATEST_SHA_KEY).await.unwrap(),
                "start"
            );
            if expected == "right" {
                // Simulate the second commit failing before it can advance.
                let status: String = redis.get(STATUS_KEY).await.unwrap();
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(&status).unwrap()["incremental_cursor"]
                        ["last_processed_sha"],
                    "left"
                );
                assert_eq!(
                    incremental_batch(&http, &redis, &repo, "main", None, 1)
                        .await
                        .unwrap()
                        .unwrap()
                        .1,
                    batch
                );
            }
            advance_cursor(&redis, &mut cursor, expected.into())
                .await
                .unwrap();
            let complete = write_dmm_status(&redis, &AppConfig::from_env())
                .await
                .unwrap();
            assert_eq!(complete, expected == "merge");
        }
        assert_eq!(
            redis.get::<String, _>(LATEST_SHA_KEY).await.unwrap(),
            "merge"
        );
        assert!(read_cursor(&redis).await.unwrap().is_none());
        redis
            .hset::<(), _, _>(OFFSETS_KEY, ("payload", 50))
            .await
            .unwrap();
        for _ in 0..2 {
            redis
                .eval::<i64, _, _, _>(
                    COMPLETE_FILE,
                    vec![PROCESSED_FILES_KEY, OFFSETS_KEY],
                    "payload",
                )
                .await
                .unwrap();
        }
        assert!(
            redis
                .sismember::<bool, _, _>(PROCESSED_FILES_KEY, "payload")
                .await
                .unwrap()
        );
        assert_eq!(
            redis
                .hget::<Option<usize>, _, _>(OFFSETS_KEY, "payload")
                .await
                .unwrap(),
            None
        );
        redis
            .del::<(), _>(vec![
                LATEST_SHA_KEY,
                STATUS_KEY,
                PROCESSED_FILES_KEY,
                BACKFILL_SHA_KEY,
            ])
            .await
            .unwrap();
    }

    #[test]
    fn is_valid_metadata_match_accepts_confident_series_year() {
        assert!(media_resolve::is_valid_dmm_metadata_match(
            "Breaking Bad",
            Some(2010),
            "series",
            "Breaking Bad",
            Some(2008),
            Some(2013),
            None,
        ));
    }

    #[test]
    fn is_valid_metadata_match_rejects_movie_year_mismatch() {
        assert!(!media_resolve::is_valid_dmm_metadata_match(
            "Inception",
            Some(2012),
            "movie",
            "Inception",
            Some(2010),
            None,
            None,
        ));
    }

    #[test]
    fn is_valid_metadata_match_rejects_low_similarity() {
        assert!(!media_resolve::is_valid_dmm_metadata_match(
            "Totally Different Film",
            Some(1999),
            "movie",
            "The Matrix",
            Some(1999),
            None,
            None,
        ));
    }

    #[test]
    fn is_valid_metadata_match_rejects_implausible_episode_for_young_series() {
        assert!(!media_resolve::is_valid_dmm_metadata_match(
            "Running Man",
            Some(2025),
            "series",
            "Running Man",
            Some(2017),
            None,
            Some(751),
        ));
    }

    #[test]
    fn extract_bracket_air_year_parses_yymmdd() {
        assert_eq!(
            media_resolve::extract_bracket_air_year("Running Man - 751 [250504].mp4"),
            Some(2025)
        );
    }

    #[test]
    fn build_series_files_expands_episodes() {
        let entry = HashlistEntry {
            filename: "Show.S01E02.mkv".to_string(),
            info_hash: "a".repeat(40),
            size: 1,
        };
        let parsed = parser::parse_title(&entry.filename);
        let files = build_series_files(&entry, &parsed);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].season_number, 1);
        assert_eq!(files[0].episode_number, 2);
    }

    #[test]
    fn adult_keywords_filter_matches() {
        let kf = KeywordFilterCache {
            keywords: vec![],
            stream_keywords: vec!["brazzers".to_string()],
            whitelist: vec![],
            nsfw_filter_enabled: false,
        };
        assert!(kf.matches_blocked_keyword("Some.Adult.Title.Brazzers.1080p"));
    }
}
