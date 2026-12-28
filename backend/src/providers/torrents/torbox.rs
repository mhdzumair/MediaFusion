/// TorBox streaming provider.
///
/// Token format: raw API token used directly as Bearer.
use std::collections::HashSet;

use serde_json::Value;

use crate::providers::{
    ProviderError,
    file_selection::select_debrid_file_index,
    response_json,
    torrents::{
        metadata_update::ProviderFile,
        transport::{MediaFlowForward, encode_form_body},
    },
};

const BASE_URL: &str = "https://api.torbox.app/v1/api";

// ─── Video file selection helper ──────────────────────────────────────────────

fn select_video_file(
    files: &[(String, i64)],
    release_name: &str,
    filename: Option<&str>,
    file_index: Option<i32>,
    season: Option<i32>,
    episode: Option<i32>,
) -> usize {
    select_debrid_file_index(
        files,
        release_name,
        filename,
        file_index,
        season,
        episode,
        None,
    )
}

// ─── Error mapping ────────────────────────────────────────────────────────────

fn map_torbox_error(error_code: &str) -> Option<(&'static str, &'static str)> {
    Some(match error_code {
        "BAD_TOKEN" | "AUTH_ERROR" | "NO_AUTH" => ("Invalid TorBox token", "invalid_token.mp4"),
        "DOWNLOAD_TOO_LARGE" => ("Download size too large", "not_enough_space.mp4"),
        "ACTIVE_LIMIT" | "MONTHLY_LIMIT" => ("Download limit exceeded", "daily_download_limit.mp4"),
        "PLAN_RESTRICTED_FEATURE" => ("Need premium TorBox account", "need_premium.mp4"),
        // Transient TorBox-side errors — service will recover on retry.
        "DATABASE_ERROR" | "DOWNSTREAM_ERROR" | "REQUEST_FAILED" | "NO_SERVERS_AVAILABLE_ERROR" => {
            (
                "TorBox service error, please retry",
                "debrid_service_down_error.mp4",
            )
        }
        "BOZO_TORRENT" => ("Invalid magnet link", "transfer_error.mp4"),
        _ => return None,
    })
}

fn check_torbox_error(body: &Value) -> Result<(), ProviderError> {
    if let Some(error_code) = body.get("error").and_then(|v| v.as_str()) {
        if let Some((label, file)) = map_torbox_error(error_code) {
            return Err(ProviderError::api(label, file));
        }
        let detail = body
            .get("detail")
            .and_then(|v| v.as_str())
            .unwrap_or("Unknown error");
        return Err(ProviderError::api(
            format!("TorBox error {error_code}: {detail}"),
            "api_error.mp4",
        ));
    }
    if body.get("success").and_then(|v| v.as_bool()) == Some(false) {
        let detail = body
            .get("detail")
            .and_then(|v| v.as_str())
            .unwrap_or("TorBox request failed");
        return Err(ProviderError::api(
            format!("TorBox: {detail}"),
            "transfer_error.mp4",
        ));
    }
    Ok(())
}

// ─── HTTP helpers ─────────────────────────────────────────────────────────────

async fn tb_get(
    http: &reqwest::Client,
    token: &str,
    url: &str,
    forward: Option<&MediaFlowForward>,
) -> Result<Value, ProviderError> {
    let body = tb_get_body(http, token, url, forward).await?;
    check_torbox_error(&body)?;
    Ok(body)
}

async fn tb_get_body(
    http: &reqwest::Client,
    token: &str,
    url: &str,
    forward: Option<&MediaFlowForward>,
) -> Result<Value, ProviderError> {
    let resp = if let Some(fwd) = forward {
        fwd.get(http, url, token).await?
    } else {
        http.get(url).bearer_auth(token).send().await?
    };
    response_json(resp, "tb_get").await
}

async fn tb_post_form(
    http: &reqwest::Client,
    token: &str,
    url: &str,
    form: &[(&str, &str)],
    forward: Option<&MediaFlowForward>,
) -> Result<Value, ProviderError> {
    let resp = if let Some(fwd) = forward {
        let body_str = encode_form_body(form);
        fwd.post_form(http, url, token, body_str).await?
    } else {
        http.post(url).bearer_auth(token).form(form).send().await?
    };
    let body: Value = response_json(resp, "tb_post_form").await?;
    check_torbox_error(&body)?;
    Ok(body)
}

async fn tb_post_json(
    http: &reqwest::Client,
    token: &str,
    url: &str,
    payload: &Value,
) -> Result<Value, ProviderError> {
    let resp = http
        .post(url)
        .bearer_auth(token)
        .json(payload)
        .send()
        .await?;
    let body: Value = response_json(resp, "tb_post_json").await?;
    check_torbox_error(&body)?;
    Ok(body)
}

// ─── TorBox API operations ────────────────────────────────────────────────────

pub async fn validate_credentials(
    http: &reqwest::Client,
    token: &str,
) -> Result<(), ProviderError> {
    let resp = http
        .get(format!("{BASE_URL}/user/me"))
        .bearer_auth(token)
        .send()
        .await?
        .error_for_status()?;
    let body = response_json(resp, "torbox user/me").await?;
    check_torbox_error(&body)
}

async fn get_mylist(
    http: &reqwest::Client,
    token: &str,
    torrent_id: Option<i64>,
    forward: Option<&MediaFlowForward>,
) -> Result<Value, ProviderError> {
    let url = match torrent_id {
        Some(id) => format!("{BASE_URL}/torrents/mylist?id={id}&bypass_cache=true"),
        None => format!("{BASE_URL}/torrents/mylist?bypass_cache=true"),
    };
    let body = tb_get_body(http, token, &url, forward).await?;
    // TorBox uses ITEM_NOT_FOUND when the account or the requested ID has no entries.
    if body["error"].as_str() == Some("ITEM_NOT_FOUND") {
        return Ok(Value::Null);
    }
    check_torbox_error(&body)?;
    Ok(body)
}

fn torrent_entries(list: &Value) -> &[Value] {
    match list.get("data") {
        Some(Value::Array(entries)) => entries,
        Some(entry @ Value::Object(_)) => std::slice::from_ref(entry),
        _ => &[],
    }
}

fn torrent_hashes(torrent: &Value) -> impl Iterator<Item = &str> {
    torrent
        .get("hash")
        .and_then(Value::as_str)
        .into_iter()
        .chain(
            torrent
                .get("alternative_hashes")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str),
        )
}

fn torrent_is_ready(torrent: &Value) -> bool {
    torrent.get("download_finished").and_then(Value::as_bool) == Some(true)
        && torrent.get("download_present").and_then(Value::as_bool) == Some(true)
}

fn matches_primary_hash(torrent: &Value, info_hash: &str) -> bool {
    torrent
        .get("hash")
        .and_then(Value::as_str)
        .is_some_and(|hash| hash.eq_ignore_ascii_case(info_hash))
}

fn find_playback_torrent<'a>(list: &'a Value, info_hash: &str) -> Option<&'a Value> {
    // If there are duplicate entries, an unfinished one must not hide a ready copy.
    torrent_entries(list)
        .iter()
        .filter(|torrent| torrent_hashes(torrent).any(|hash| hash.eq_ignore_ascii_case(info_hash)))
        .min_by_key(|torrent| {
            (
                !torrent_is_ready(torrent),
                !matches_primary_hash(torrent, info_hash),
            )
        })
}

async fn get_queued(
    http: &reqwest::Client,
    token: &str,
    forward: Option<&MediaFlowForward>,
) -> Result<Value, ProviderError> {
    let url = format!("{BASE_URL}/queued/getqueued?type=torrent&bypass_cache=true");
    tb_get(http, token, &url, forward).await
}

fn is_torrent_queued(queued: &Value, info_hash: &str) -> bool {
    torrent_entries(queued)
        .iter()
        .any(|torrent| torrent_hashes(torrent).any(|hash| hash.eq_ignore_ascii_case(info_hash)))
}

async fn create_torrent(
    http: &reqwest::Client,
    token: &str,
    magnet: &str,
    forward: Option<&MediaFlowForward>,
) -> Result<Value, ProviderError> {
    let url = format!("{BASE_URL}/torrents/createtorrent");
    tb_post_form(http, token, &url, &[("magnet", magnet)], forward).await
}

async fn create_torrent_file(
    http: &reqwest::Client,
    token: &str,
    torrent_bytes: &[u8],
    torrent_name: Option<&str>,
    forward: Option<&MediaFlowForward>,
) -> Result<Value, ProviderError> {
    let url = format!("{BASE_URL}/torrents/createtorrent");
    let filename = torrent_name
        .filter(|n| !n.is_empty())
        .map(|n| {
            if n.ends_with(".torrent") {
                n.to_string()
            } else {
                format!("{n}.torrent")
            }
        })
        .unwrap_or_else(|| "torrent.torrent".to_string());

    let resp = if let Some(fwd) = forward {
        let boundary = "mediafusion_boundary_torrent_upload";
        let mut body: Vec<u8> = Vec::new();
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: application/x-bittorrent\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(torrent_bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let content_type = format!("multipart/form-data; boundary={boundary}");
        fwd.post_raw(http, &url, token, &content_type, body).await?
    } else {
        let part = reqwest::multipart::Part::bytes(torrent_bytes.to_vec())
            .file_name(filename)
            .mime_str("application/x-bittorrent")
            .map_err(|e| ProviderError::Other(format!("TorBox: mime error: {e}")))?;
        let form = reqwest::multipart::Form::new().part("file", part);
        http.post(&url)
            .bearer_auth(token)
            .multipart(form)
            .send()
            .await?
    };

    let body: Value = response_json(resp, "torbox create_torrent_file").await?;
    check_torbox_error(&body)?;
    Ok(body)
}

async fn submit_torrent(
    http: &reqwest::Client,
    token: &str,
    magnet: &str,
    torrent_file: Option<&[u8]>,
    torrent_name: Option<&str>,
    forward: Option<&MediaFlowForward>,
) -> Result<Value, ProviderError> {
    // Prefer magnet (fast). Fall back to .torrent upload if magnet fails.
    let magnet_resp = create_torrent(http, token, magnet, forward).await;
    match magnet_resp {
        Ok(resp) => return Ok(resp),
        Err(e) if torrent_file.filter(|b| !b.is_empty()).is_none() => return Err(e),
        Err(_) => {}
    }
    let bytes = torrent_file.filter(|b| !b.is_empty()).ok_or_else(|| {
        ProviderError::api("TorBox rejected the magnet link", "transfer_error.mp4")
    })?;
    create_torrent_file(http, token, bytes, torrent_name, forward).await
}

/// Build a TorBox `requestdl` URL with `redirect=true` so the player follows
/// straight to the CDN without an extra server-side JSON round trip.
fn request_download_link(token: &str, torrent_id: i64, file_id: i64) -> String {
    format!(
        "{BASE_URL}/torrents/requestdl?token={}&torrent_id={torrent_id}&file_id={file_id}&redirect=true",
        urlencoding::encode(token)
    )
}

fn extract_files_from_torrent(torrent: &Value) -> Vec<(i64, String, i64)> {
    // Returns (file_id, name, size)
    torrent
        .get("files")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|f| {
                    let id = f.get("id").and_then(|v| v.as_i64())?;
                    let name = f
                        .get("short_name")
                        .or_else(|| f.get("name"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let size = f.get("size").and_then(|v| v.as_i64()).unwrap_or(0);
                    Some((id, name, size))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn build_download_link_from_torrent(
    token: &str,
    torrent: &Value,
    filename: Option<&str>,
    file_index: Option<i32>,
    season: Option<i32>,
    episode: Option<i32>,
) -> Result<(String, Vec<ProviderFile>), ProviderError> {
    let torrent_id = torrent.get("id").and_then(|v| v.as_i64()).ok_or_else(|| {
        ProviderError::api("Missing torrent id in TorBox response", "api_error.mp4")
    })?;

    let raw_files = extract_files_from_torrent(torrent);
    if raw_files.is_empty() {
        return Err(ProviderError::api(
            "No files found in TorBox torrent",
            "torrent_not_downloaded.mp4",
        ));
    }

    let name_size: Vec<(String, i64)> = raw_files
        .iter()
        .map(|(_, name, size)| (name.clone(), *size))
        .collect();

    let release_name = torrent.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let idx = select_video_file(
        &name_size,
        release_name,
        filename,
        file_index,
        season,
        episode,
    );
    let file_id = raw_files[idx].0;

    let files = raw_files
        .into_iter()
        .enumerate()
        .map(|(index, (_, path, bytes))| ProviderFile {
            file_index: index as i32,
            path,
            bytes,
        })
        .collect();
    Ok((request_download_link(token, torrent_id, file_id), files))
}

async fn ready_playback_from_mylist(
    http: &reqwest::Client,
    token: &str,
    info_hash: &str,
    torrent_id: Option<i64>,
    forward: Option<&MediaFlowForward>,
    filename: Option<&str>,
    file_index: Option<i32>,
    season: Option<i32>,
    episode: Option<i32>,
) -> Result<(String, Vec<ProviderFile>), ProviderError> {
    // A cached torrent can take a moment to appear after creation. Only poll its ID.
    let delays: &[u64] = if torrent_id.is_some() {
        &[0, 500, 1000, 2000]
    } else {
        &[0]
    };
    for &delay in delays {
        if delay > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        }
        let mylist = get_mylist(http, token, torrent_id, forward).await?;
        // A cached equivalent may omit the requested hash even in alternative_hashes.
        let selected = match torrent_id {
            Some(id) => torrent_entries(&mylist)
                .iter()
                .find(|entry| entry["id"].as_i64() == Some(id)),
            None => find_playback_torrent(&mylist, info_hash),
        };
        if let Some(torrent) = selected.filter(|t| torrent_is_ready(t))
            && torrent["files"]
                .as_array()
                .is_some_and(|files| !files.is_empty())
        {
            return build_download_link_from_torrent(
                token, torrent, filename, file_index, season, episode,
            );
        }
    }
    Err(ProviderError::api(
        "Torrent is queued on TorBox but not yet downloaded",
        "torrent_not_downloaded.mp4",
    ))
}

// ─── Public entry points ──────────────────────────────────────────────────────

/// Resolve a direct video URL from TorBox for the given torrent.
#[allow(clippy::too_many_arguments)]
pub async fn get_video_url(
    http: &reqwest::Client,
    token: &str,
    info_hash: &str,
    announce_list: &[String],
    filename: Option<&str>,
    file_index: Option<i32>,
    season: Option<i32>,
    episode: Option<i32>,
    torrent_file: Option<&[u8]>,
    torrent_name: Option<&str>,
    forward: Option<&crate::providers::torrents::transport::MediaFlowForward>,
) -> Result<(String, Vec<ProviderFile>), ProviderError> {
    let magnet = format!(
        "magnet:?xt=urn:btih:{}&{}",
        info_hash,
        announce_list
            .iter()
            .map(|t| format!("tr={}", urlencoding::encode(t)))
            .collect::<Vec<_>>()
            .join("&")
    );

    // Check if torrent already exists and is ready
    let mylist = get_mylist(http, token, None, forward).await?;
    if let Some(torrent) = find_playback_torrent(&mylist, info_hash) {
        if torrent_is_ready(torrent) {
            return build_download_link_from_torrent(
                token, torrent, filename, file_index, season, episode,
            );
        }
        return Err(ProviderError::api(
            "Torrent is downloading on TorBox",
            "torrent_downloading.mp4",
        ));
    }

    // Check queued list before creating
    let queued = get_queued(http, token, forward)
        .await
        .unwrap_or(Value::Null);
    if is_torrent_queued(&queued, info_hash) {
        return Err(ProviderError::api(
            "Torrent is downloading on TorBox",
            "torrent_downloading.mp4",
        ));
    }

    // Add the torrent; DIFF_ISSUE means TorBox already has it (caching race with
    // our earlier mylist/queued check) — re-check mylist once.
    let create_resp =
        match submit_torrent(http, token, &magnet, torrent_file, torrent_name, forward).await {
            Ok(r) => r,
            Err(ProviderError::Api { ref message, .. }) if message.contains("DIFF_ISSUE") => {
                return ready_playback_from_mylist(
                    http, token, info_hash, None, forward, filename, file_index, season, episode,
                )
                .await;
            }
            Err(e) => return Err(e),
        };

    let detail = create_resp
        .get("detail")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if detail.contains("Found Cached") {
        return ready_playback_from_mylist(
            http,
            token,
            info_hash,
            create_resp
                .pointer("/data/torrent_id")
                .and_then(Value::as_i64),
            forward,
            filename,
            file_index,
            season,
            episode,
        )
        .await;
    }

    Err(ProviderError::api(
        "Torrent added to TorBox but not yet downloaded",
        "torrent_not_downloaded.mp4",
    ))
}

/// Delete the torrent matching `info_hash` from TorBox.
/// Returns `true` if found and deleted, `false` if not found.
/// Return all downloaded torrents with their files, ready for the missing-import flow.
pub async fn list_downloaded_torrents(
    http: &reqwest::Client,
    token: &str,
) -> Result<Vec<crate::providers::torrents::realdebrid::DownloadedTorrent>, ProviderError> {
    let list = get_mylist(http, token, None, None).await?;
    let arr = list
        .get("data")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    Ok(arr
        .into_iter()
        .filter_map(|t| {
            let hash = t.get("hash")?.as_str()?.to_lowercase();
            let id = t
                .get("id")
                .and_then(|v| v.as_i64())
                .map(|v| v.to_string())
                .unwrap_or_default();
            let name = t
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or(&hash)
                .to_string();
            let size = t.get("size").and_then(|v| v.as_i64()).unwrap_or(0);
            let raw = t.clone();
            Some(crate::providers::torrents::realdebrid::DownloadedTorrent {
                id,
                info_hash: hash,
                name,
                size,
                raw,
            })
        })
        .collect())
}

pub async fn delete_torrent_by_hash(
    http: &reqwest::Client,
    token: &str,
    info_hash: &str,
) -> Result<bool, ProviderError> {
    let mylist = get_mylist(http, token, None, None).await?;
    match torrent_entries(&mylist)
        .iter()
        .find(|torrent| matches_primary_hash(torrent, info_hash))
    {
        None => Ok(false),
        Some(torrent) => {
            if let Some(id) = torrent.get("id").and_then(|v| v.as_i64()) {
                let url = format!("{BASE_URL}/torrents/controltorrent");
                let payload = serde_json::json!({ "torrent_id": id, "operation": "delete" });
                tb_post_json(http, token, &url, &payload).await.ok();
            }
            Ok(true)
        }
    }
}

/// Delete ALL torrents from the user's TorBox account.
pub async fn delete_all_torrents(http: &reqwest::Client, token: &str) -> Result<(), ProviderError> {
    let mylist = get_mylist(http, token, None, None).await?;
    let torrents = mylist
        .get("data")
        .and_then(|d| d.as_array())
        .cloned()
        .unwrap_or_default();

    for torrent in torrents {
        if let Some(id) = torrent.get("id").and_then(|v| v.as_i64()) {
            let url = format!("{BASE_URL}/torrents/controltorrent");
            let payload = serde_json::json!({
                "torrent_id": id,
                "operation": "delete"
            });
            tb_post_json(http, token, &url, &payload).await.ok();
        }
    }

    Ok(())
}

// ─── Debrid cache check ───────────────────────────────────────────────────────

fn collect_cached_hashes(data: &Value, cached: &mut Vec<String>) {
    match data {
        Value::Object(obj) => {
            for hash in obj.keys() {
                cached.push(hash.clone());
            }
        }
        Value::Array(arr) => {
            for v in arr {
                if let Some(h) = v.get("hash").and_then(|v| v.as_str()) {
                    cached.push(h.to_string());
                } else if let Some(h) = v.as_str() {
                    cached.push(h.to_string());
                }
            }
        }
        _ => {}
    }
}

async fn check_cached_batch(
    http: &reqwest::Client,
    url: &str,
    token: &str,
    hashes: &[&str],
) -> Vec<String> {
    let resp = match http
        .post(url)
        .bearer_auth(token)
        .json(&serde_json::json!({ "hashes": hashes }))
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(e) => {
            tracing::debug!(
                hashes = hashes.len(),
                error_kind = crate::util::http::transport_error_kind(&e),
                "torbox checkcached: {e}"
            );
            return Vec::new();
        }
    };
    let mut reported = Vec::new();
    if let Ok(body) = response_json(resp, "torbox checkcached").await
        && body.get("success").and_then(Value::as_bool) != Some(false)
        && let Some(data) = body.get("data")
    {
        collect_cached_hashes(data, &mut reported);
    }
    reported
}

/// Check which hashes are instantly cached on TorBox.
///
/// Uses the POST batch endpoint (`{ hashes: [...] }`) so large stream lists are
/// not limited by URL length. `format=object` — only cached hashes appear as keys.
pub async fn check_cached(http: &reqwest::Client, token: &str, hashes: &[String]) -> Vec<String> {
    let url = format!("{BASE_URL}/torrents/checkcached?format=object");
    check_cached_at(http, &url, token, hashes).await
}

async fn check_cached_at(
    http: &reqwest::Client,
    url: &str,
    token: &str,
    hashes: &[String],
) -> Vec<String> {
    // POST accepts far more hashes per request than GET query params.
    const CHUNK: usize = 500;
    // Keep extra traffic bounded even when a large batch contains many aliases.
    let mut remaining_rechecks = 24;
    let mut cached = Vec::new();

    for chunk in hashes.chunks(CHUNK) {
        let mut batch = chunk.iter().map(String::as_str).collect::<Vec<_>>();
        let mut pending = Vec::new();
        loop {
            let reported = check_cached_batch(http, url, token, &batch).await;
            if !reported.is_empty() {
                if batch.len() == 1 {
                    // A hit in a single-hash request can only belong to that hash,
                    // even if TorBox returned its canonical hash instead.
                    cached.push(batch[0].to_string());
                } else {
                    let reported: HashSet<_> = reported
                        .iter()
                        .map(|hash| hash.to_ascii_lowercase())
                        .collect();
                    let original_len = batch.len();
                    batch.retain(|hash| {
                        let hit = reported.contains(&hash.to_ascii_lowercase());
                        if hit {
                            cached.push((*hash).to_string());
                        }
                        !hit
                    });
                    if batch.len() == original_len {
                        // No returned hash identifies its request. Narrow the
                        // candidates without treating unrelated misses as hits.
                        let right = batch.split_off(batch.len() / 2);
                        pending.push(right);
                    }
                    if !batch.is_empty() {
                        // Recheck misses without the exact hits, which could
                        // otherwise mask aliases that share a canonical hash.
                        pending.push(batch);
                    }
                }
            }
            if remaining_rechecks == 0 {
                break;
            }
            let Some(next) = pending.pop() else {
                break;
            };
            remaining_rechecks -= 1;
            batch = next;
        }
    }
    cached
}

#[cfg(test)]
mod tests {
    use super::request_download_link;

    #[tokio::test]
    async fn empty_library_allows_playback_to_submit_torrent() {
        use serde_json::json;
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path, query_param},
        };

        let server = MockServer::start().await;
        for (method_name, endpoint, status, body) in [
            (
                "GET",
                "/torrents/mylist?bypass_cache=true",
                404,
                json!({
                    "success": false, "error": "ITEM_NOT_FOUND", "detail": "No torrents found for this user."
                }),
            ),
            (
                "GET",
                "/queued/getqueued?type=torrent&bypass_cache=true",
                200,
                json!({"data": []}),
            ),
            (
                "POST",
                "/torrents/createtorrent",
                200,
                json!({"success": true, "data": {"torrent_id": 42}}),
            ),
        ] {
            Mock::given(method(method_name))
                .and(path("/proxy/forward"))
                .and(query_param("d", format!("{}{endpoint}", super::BASE_URL)))
                .respond_with(ResponseTemplate::new(status).set_body_json(body))
                .expect(1)
                .mount(&server)
                .await;
        }
        let forward = super::MediaFlowForward::new(&server.uri(), "test-password");
        let error = super::get_video_url(
            &reqwest::Client::new(),
            "token",
            "abcdef",
            &[],
            None,
            None,
            None,
            None,
            None,
            None,
            Some(&forward),
        )
        .await
        .unwrap_err();
        assert_eq!(error.video_file(), "torrent_not_downloaded.mp4");
    }

    #[test]
    fn no_auth_is_an_invalid_token_error() {
        let error = super::check_torbox_error(&serde_json::json!({
            "success": false, "error": "NO_AUTH"
        }))
        .unwrap_err();
        assert_eq!(error.video_file(), "invalid_token.mp4");
    }

    fn ready_torrent() -> serde_json::Value {
        serde_json::json!({
            "id":42, "hash":"abcdef", "name":"Show.S04", "download_finished":true,
            "download_present":true, "files":[
                {"id":11,"short_name":"Show.S04E01.mkv","size":100},
                {"id":18,"short_name":"Show.S04E08.mkv","size":200}
            ]
        })
    }

    #[tokio::test]
    async fn canonical_cache_hit_marks_requested_alias_without_marking_misses() {
        use serde_json::json;
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{body_json, method, path},
        };

        let server = MockServer::start().await;
        for (hashes, data) in [
            (vec!["canonical", "alias", "miss"], json!({"canonical": {}})),
            (vec!["alias", "miss"], json!({"canonical": {}})),
            (vec!["alias"], json!({"canonical": {}})),
            (vec!["miss"], json!({})),
        ] {
            Mock::given(method("POST"))
                .and(path("/torrents/checkcached"))
                .and(body_json(json!({"hashes": hashes})))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": data})))
                .expect(1)
                .mount(&server)
                .await;
        }
        let requested = ["canonical".into(), "alias".into(), "miss".into()];
        let cached = super::check_cached_at(
            &reqwest::Client::new(),
            &format!("{}/torrents/checkcached", server.uri()),
            "token",
            &requested,
        )
        .await;
        assert_eq!(cached, ["canonical", "alias"]);
    }

    #[tokio::test]
    async fn ready_torrent_resolves_alternative_hash_and_returns_playback_metadata() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path, query_param},
        };
        let server = MockServer::start().await;
        let mut ready = ready_torrent();
        ready["alternative_hashes"] = serde_json::json!(["abc123"]);
        Mock::given(method("GET"))
            .and(path("/proxy/forward"))
            .and(query_param(
                "d",
                format!("{}/torrents/mylist?bypass_cache=true", super::BASE_URL),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"success":true,"data":[
                    {"id":1,"hash":"abc123","download_finished":false},
                    ready
                ]}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        let forward = super::MediaFlowForward::new(&server.uri(), "test-password");
        let http = crate::util::http::build_debrid(None, 30);
        let (url, files) = super::get_video_url(
            &http,
            "token",
            "ABC123",
            &[],
            None,
            Some(0),
            Some(4),
            Some(8),
            None,
            None,
            Some(&forward),
        )
        .await
        .unwrap();
        assert!(url.contains("torrent_id=42&file_id=18&redirect=true"));
        assert_eq!(files.len(), 2);
        assert_eq!(files[1].file_index, 1);
        assert_eq!(files[1].path, "Show.S04E08.mkv");
        assert_eq!(files[1].bytes, 200);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    async fn cached_lookup(
        responses: Vec<(u16, serde_json::Value)>,
    ) -> Result<(String, Vec<super::ProviderFile>), super::ProviderError> {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path, query_param},
        };
        let server = MockServer::start().await;
        let expected = responses.len();
        for (status, body) in responses {
            Mock::given(method("GET"))
                .and(path("/proxy/forward"))
                .and(query_param(
                    "d",
                    format!(
                        "{}/torrents/mylist?id=42&bypass_cache=true",
                        super::BASE_URL
                    ),
                ))
                .respond_with(ResponseTemplate::new(status).set_body_json(body))
                .up_to_n_times(1)
                .expect(1)
                .mount(&server)
                .await;
        }
        let forward = super::MediaFlowForward::new(&server.uri(), "test-password");
        let http = crate::util::http::build_debrid(None, 30);
        let result = super::ready_playback_from_mylist(
            &http,
            "token",
            "different-requested-hash",
            Some(42),
            Some(&forward),
            None,
            None,
            Some(4),
            Some(8),
        )
        .await;
        assert_eq!(server.received_requests().await.unwrap().len(), expected);
        result
    }

    #[tokio::test]
    async fn newly_created_cached_torrent_fetches_only_its_own_details() {
        let (url, files) = cached_lookup(vec![(
            200,
            serde_json::json!({"success":true,"data":ready_torrent()}),
        )])
        .await
        .unwrap();
        assert!(url.contains("file_id=18"));
        assert_eq!(files.len(), 2);
    }

    #[tokio::test]
    async fn cached_torrent_appears_after_initial_miss() {
        use serde_json::json;
        let (url, _) = cached_lookup(vec![
            (404, json!({"success":false,"error":"ITEM_NOT_FOUND"})),
            (200, json!({"data":ready_torrent()})),
        ])
        .await
        .unwrap();
        assert!(url.contains("torrent_id=42&file_id=18"));
    }

    #[tokio::test]
    async fn cached_torrent_waits_for_completion_presence_and_files() {
        use serde_json::json;
        let mut unfinished = ready_torrent();
        unfinished["download_finished"] = json!(false);
        let mut unavailable = ready_torrent();
        unavailable["download_present"] = json!(false);
        let mut empty = ready_torrent();
        empty["files"] = json!([]);
        let (url, _) = cached_lookup(vec![
            (200, json!({"data":unfinished})),
            (200, json!({"data":unavailable})),
            (200, json!({"data":empty})),
            (200, json!({"data":ready_torrent()})),
        ])
        .await
        .unwrap();
        assert!(url.contains("file_id=18"));
    }

    #[tokio::test]
    async fn cached_torrent_stops_after_three_retries() {
        let missing = serde_json::json!({"success":false,"error":"ITEM_NOT_FOUND"});
        let error = cached_lookup(vec![(404, missing); 4]).await.unwrap_err();
        assert_eq!(error.video_file(), "torrent_not_downloaded.mp4");
    }

    #[tokio::test]
    async fn cached_torrent_does_not_retry_auth_errors() {
        let error = cached_lookup(vec![(
            401,
            serde_json::json!({"success":false,"error":"NO_AUTH"}),
        )])
        .await
        .unwrap_err();
        assert_eq!(error.video_file(), "invalid_token.mp4");
    }

    #[test]
    fn redirect_download_link_does_not_pin_cdn_to_resolver_ip() {
        let url = request_download_link("token with spaces", 42, 7);

        assert!(url.contains("token=token%20with%20spaces"));
        assert!(url.contains("torrent_id=42"));
        assert!(url.contains("file_id=7"));
        assert!(url.contains("redirect=true"));
        assert!(!url.contains("user_ip="));
    }
}
