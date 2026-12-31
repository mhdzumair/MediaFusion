/// Scraper for 5movierulz — Indian cinema magnet listings (WordPress catalog site).
///
/// The domain rotates every few months (.day → .kitchen → .equipment as of
/// 2026-12) and the old one 301-redirects to the new. The crawl fetches the
/// configured homepage first and uses the post-redirect domain for everything.
///
/// Site structure (2026-12):
///   - Homepage lists recent movie pages and a menu of category hubs:
///     `/category/<lang>-featured` and `/category/<lang>-movies-<year>`
///   - Category hubs paginate as `/page/N/`
///   - Movie pages are `/<title>-<year>-<quality>-<lang>-<id>.html` and embed
///     `magnet:` links plus an `h2.entry-title`
use async_trait::async_trait;
use regex::Regex;
use scraper::{Html, Selector};
use std::collections::HashSet;
use tracing::{debug, info};

use crate::{
    jobs::{
        error::JobError,
        handler::{JobCtx, JobHandler},
    },
    parser,
    scrapers::{
        ScrapedStream, SearchMeta,
        fetcher::{fetch_plain, fetch_trawl},
        media_resolve, stream_convert,
    },
    util::{rate_limit, retry},
};

use super::spider_args::parse_listing_page_args;

const SOURCE: &str = "MovieRulz";
const CATALOG: &str = "movierulz";
/// Any recent domain works: old ones 301 to the live one, which the crawl
/// follows at runtime (see `origin_of`).
const DEFAULT_HOMEPAGE: &str = "https://www.5movierulz.equipment";

fn load_movierulz_config(root: &serde_json::Value) -> (String, Vec<String>) {
    let default_homepage = DEFAULT_HOMEPAGE.to_string();

    if let Some(cfg) = root.get("movierulz") {
        let homepage = cfg
            .get("homepage")
            .and_then(|v| v.as_str())
            .unwrap_or(&default_homepage)
            .trim_end_matches('/')
            .to_string();
        let categories = cfg
            .get("categories")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty())
            // Configured categories are now EXTRA seeds (rebased onto the live
            // domain at crawl time); they no longer replace discovery.
            .unwrap_or_default();
        return (homepage, categories);
    }

    (default_homepage, Vec::new())
}

/// Fallback seeds, used only when the homepage menu can't be read. The
/// year-less `*-featured` hubs are stable across years; the old
/// `/telugu-movie/`-style hubs 404 on the current site.
fn default_category_urls(homepage: &str) -> Vec<String> {
    let base = homepage.trim_end_matches('/');
    [
        "telugu",
        "tamil",
        "malayalam",
        "kannada",
        "bollywood",
        "hollywood",
    ]
    .iter()
    .map(|lang| format!("{base}/category/{lang}-featured/"))
    .collect()
}

/// Homepages to try, in order: the configured one, then the built-in default
/// (when different) so a dead configured domain doesn't block the crawl.
fn homepage_candidates(configured: &str) -> Vec<String> {
    let configured = configured.trim_end_matches('/').to_string();
    let mut out = vec![configured.clone()];
    if configured != DEFAULT_HOMEPAGE {
        out.push(DEFAULT_HOMEPAGE.to_string());
    }
    out
}

/// Category hubs to crawl: discovered hubs (else the built-in defaults) plus
/// configured extras. Configured URLs are moved onto `homepage` only when it
/// is a live origin; without one they are kept as configured. De-duplicated,
/// order kept, homepage itself excluded.
fn build_seed_urls(
    discovered: Vec<String>,
    configured: &[String],
    homepage: &str,
    live_origin: bool,
) -> Vec<String> {
    let mut seen = HashSet::new();
    let base_seeds = if discovered.is_empty() {
        default_category_urls(homepage)
    } else {
        discovered
    };
    base_seeds
        .into_iter()
        .chain(configured.iter().map(|s| {
            if live_origin {
                rebase_onto(s, homepage)
            } else {
                s.clone()
            }
        }))
        .filter(|s| !is_homepage_seed(s, homepage))
        .filter(|s| seen.insert(s.trim_end_matches('/').to_string()))
        .collect()
}

fn is_homepage_seed(seed: &str, homepage: &str) -> bool {
    seed.trim_end_matches('/') == homepage.trim_end_matches('/')
}

/// `scheme://host` of a URL, without path. MovieRulz rotates domains every few
/// months (.day → .kitchen → .equipment) and 301-redirects the old one, so the
/// homepage fetch's final URL tells us the domain that is live right now.
fn origin_of(url: &str) -> Option<String> {
    let scheme_end = url.find("://")? + 3;
    let host_end = url[scheme_end..]
        .find('/')
        .map_or(url.len(), |i| scheme_end + i);
    let origin = &url[..host_end];
    (host_end > scheme_end).then(|| origin.to_string())
}

/// Move a configured URL onto the live domain, keeping its path. Configured
/// category URLs go stale when the site rotates domains; without this they
/// keep pointing at a dead host and the crawl silently finds nothing.
fn rebase_onto(url: &str, base: &str) -> String {
    match origin_of(url) {
        Some(o) => format!("{}{}", base.trim_end_matches('/'), &url[o.len()..]),
        None => url.to_string(),
    }
}

/// Evidence that a page is a real MovieRulz homepage, not a parking page.
fn looks_like_movierulz(html: &str, base: &str) -> bool {
    !discover_categories(html, base).is_empty() || !extract_movie_links(html, base).is_empty()
}

/// Language category hubs linked from the homepage menu, e.g.
/// `/category/telugu-featured` and `/category/telugu-movies-2026`. Year hubs
/// go back to 2015; only the two newest years are kept so each run stays
/// focused on new releases rather than re-walking the archive.
fn discover_categories(html: &str, base: &str) -> Vec<String> {
    static CAT_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = CAT_RE.get_or_init(|| {
        Regex::new(
            r#"href="(?:https?://[^/"]+)?/category/((?:telugu|tamil|malayalam|kannada|bollywood|hindi|hollywood)-(?:featured|movies-(\d{4})))/?""#,
        )
        .expect("category regex")
    });

    let mut featured = Vec::new();
    let mut by_year: Vec<(i32, String)> = Vec::new();
    for caps in re.captures_iter(html) {
        let slug = caps[1].to_string();
        match caps.get(2).and_then(|y| y.as_str().parse::<i32>().ok()) {
            Some(year) => by_year.push((year, slug)),
            None => featured.push(slug),
        }
    }
    // Two newest *available* years per language (2026 + 2024 when 2025 is
    // missing), so one language's newer hub never hides another's.
    let lang_of = |slug: &str| slug.split('-').next().unwrap_or("").to_string();
    let mut years_by_lang: std::collections::HashMap<String, Vec<i32>> = Default::default();
    for (y, s) in &by_year {
        years_by_lang.entry(lang_of(s)).or_default().push(*y);
    }
    for ys in years_by_lang.values_mut() {
        ys.sort_unstable_by(|a, b| b.cmp(a));
        ys.dedup();
        ys.truncate(2);
    }

    let mut out: Vec<String> = featured
        .into_iter()
        .chain(
            by_year
                .into_iter()
                .filter(|(y, s)| {
                    years_by_lang
                        .get(&lang_of(s))
                        .is_some_and(|ys| ys.contains(y))
                })
                .map(|(_, s)| s),
        )
        .map(|slug| format!("{}/category/{slug}/", base.trim_end_matches('/')))
        .collect();
    out.sort();
    out.dedup();
    out
}

fn resolve_url(base: &str, href: &str) -> String {
    if href.starts_with("http") {
        href.to_string()
    } else {
        format!("{}{}", base.trim_end_matches('/'), href)
    }
}

fn is_movie_page_url(url: &str) -> bool {
    if url.contains("watch-online-free") || url.contains("watch-online") {
        return true;
    }
    if url.contains("-movie-") && url.ends_with('/') {
        return true;
    }
    // Current permalink shape: /alias-rukmini-2026-hdrip-telugu-7989.html
    // (title, release year, quality, language, post id).
    static HTML_PAGE_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    HTML_PAGE_RE
        .get_or_init(|| Regex::new(r"-(?:19|20)\d{2}-[a-z0-9-]*\.html$").expect("page regex"))
        .is_match(url)
}

fn extract_movie_links(html: &str, base_url: &str) -> Vec<String> {
    static HREF_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = HREF_RE.get_or_init(|| Regex::new(r#"href="([^"]+)""#).expect("href regex"));

    re.captures_iter(html)
        .filter_map(|caps| caps.get(1).map(|m| m.as_str()))
        .map(|href| resolve_url(base_url, href))
        .filter(|url| is_movie_page_url(url))
        .collect()
}

fn parse_movie_page(html: &str) -> (String, Vec<String>) {
    let doc = Html::parse_document(html);
    let title_sel = Selector::parse("h2.entry-title").unwrap();
    let title = doc
        .select(&title_sel)
        .next()
        .map(|el| el.text().collect::<String>().trim().to_string())
        .unwrap_or_default();

    static MAGNET_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let magnet_re = MAGNET_RE
        .get_or_init(|| Regex::new(r"magnet:\?xt=urn:btih:[^[:space:]<>]+").expect("magnet regex"));

    let magnets: Vec<String> = magnet_re
        .find_iter(html)
        .map(|m| m.as_str().replace("&amp;", "&"))
        .collect();

    (title, magnets)
}

fn parse_media_title(raw: &str) -> (String, Option<i32>) {
    let parsed = parser::parse_title(raw);
    let title = parsed
        .title
        .clone()
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| raw.to_string());
    (title, parsed.year)
}

async fn fetch_page(
    label: &str,
    url: &str,
    client: &reqwest::Client,
    trawl_url: &Option<String>,
) -> Option<crate::scrapers::fetcher::FetchResult> {
    retry::with_retry(label, || {
        let url = url.to_string();
        let client = client.clone();
        let bp = trawl_url.clone();
        async move {
            if let Some(bp_url) = &bp
                && let Some(r) = fetch_trawl(&client, bp_url, &url).await
            {
                return Ok(r);
            }
            fetch_plain(&client, &url)
                .await
                .ok_or_else(|| format!("fetch failed: {url}"))
        }
    })
    .await
    .ok()
}

async fn fetch_html(
    label: &str,
    url: &str,
    client: &reqwest::Client,
    trawl_url: &Option<String>,
) -> Option<String> {
    fetch_page(label, url, client, trawl_url)
        .await
        .map(|r| r.html)
}

async fn scrape_movierulz(args: &serde_json::Value, ctx: &JobCtx) -> Result<(), JobError> {
    let (pages, start_page) = parse_listing_page_args(args);
    let root = crate::scrapers::scraper_config::load(&ctx.state).await;
    let (configured_homepage, configured_seeds) = load_movierulz_config(&root);
    let client = &ctx.state.http;
    let pool = &ctx.state.pool;
    let trawl_url = ctx.state.config.trawl_url.clone();
    let tmdb_api_key = ctx.state.config.tmdb_api_key.as_deref();
    let cinemeta_fallback = ctx.state.config.imdb_cinemeta_fallback_enabled;

    let mut movie_urls: HashSet<String> = HashSet::new();

    // Fetch the homepage first: its final URL (after redirects) is the live
    // domain, and its menu lists the current category hubs. Fall back to the
    // built-in default domain if the configured one is unreachable.
    let mut home = None;
    let mut live_origin: Option<String> = None;
    for candidate in homepage_candidates(&configured_homepage) {
        if ctx.is_cancelled() {
            return Err(JobError::Cancelled);
        }
        rate_limit::wait(&rate_limit::domain_key(&candidate), 1).await;
        let Some(r) = fetch_page(SOURCE, &format!("{candidate}/"), client, &trawl_url).await else {
            info!("{SOURCE}: homepage {candidate} unreachable");
            continue;
        };
        // A parked or hijacked domain can still answer 200: require the
        // MovieRulz menu or movie links before trusting this origin.
        let base = origin_of(&r.final_url).unwrap_or_else(|| candidate.clone());
        if !looks_like_movierulz(&r.html, &base) {
            info!("{SOURCE}: {candidate} answered but is not a MovieRulz homepage");
            continue;
        }
        live_origin = Some(base);
        home = Some(r);
        break;
    }
    let homepage = live_origin
        .clone()
        .unwrap_or_else(|| configured_homepage.clone());
    if live_origin.is_none() {
        info!("{SOURCE}: no homepage reachable; keeping configured category URLs as-is");
    } else if homepage != configured_homepage {
        info!("{SOURCE}: {configured_homepage} redirects to {homepage}; using the live domain");
    }
    let rate_key = rate_limit::domain_key(&homepage);

    let discovered = home
        .as_ref()
        .map(|r| discover_categories(&r.html, &homepage))
        .unwrap_or_default();
    if let Some(r) = &home {
        for url in extract_movie_links(&r.html, &homepage) {
            movie_urls.insert(url);
        }
    }

    let seed_urls = build_seed_urls(
        discovered,
        &configured_seeds,
        &homepage,
        live_origin.is_some(),
    );
    info!(
        "{SOURCE}: crawling {} category hubs on {homepage}",
        seed_urls.len()
    );

    for seed in seed_urls {
        if ctx.is_cancelled() {
            return Err(JobError::Cancelled);
        }

        for page in start_page..start_page.saturating_add(pages) {
            if ctx.is_cancelled() {
                return Err(JobError::Cancelled);
            }

            let listing_url = if page == 1 {
                seed.clone()
            } else {
                format!("{}/page/{page}/", seed.trim_end_matches('/'))
            };

            rate_limit::wait(&rate_key, 1).await;
            let Some(html) = fetch_html(SOURCE, &listing_url, client, &trawl_url).await else {
                break;
            };

            let links = extract_movie_links(&html, &homepage);
            if links.is_empty() {
                break;
            }
            for url in links {
                movie_urls.insert(url);
            }
        }
    }

    info!("{SOURCE}: discovered {} movie pages", movie_urls.len());

    let mut total_streams = 0usize;
    for movie_url in movie_urls {
        if ctx.is_cancelled() {
            return Err(JobError::Cancelled);
        }

        rate_limit::wait(&rate_key, 1).await;
        let Some(html) = fetch_html(SOURCE, &movie_url, client, &trawl_url).await else {
            continue;
        };

        let (page_title, magnets) = parse_movie_page(&html);
        if page_title.is_empty() || magnets.is_empty() {
            continue;
        }

        let (media_title, year) = parse_media_title(&page_title);
        let media = media_resolve::find_or_create_media(
            pool,
            client,
            &media_title,
            year,
            false,
            &[CATALOG],
            tmdb_api_key,
            cinemeta_fallback,
        )
        .await;

        let Some(media) = media else {
            debug!("{SOURCE}: could not resolve media for {page_title}");
            continue;
        };

        media_resolve::link_to_catalogs(pool, media.id, &[CATALOG]).await;

        let mut block_streams = Vec::new();
        for magnet in magnets {
            let Some(info_hash) = parser::extract_info_hash(&magnet).map(|h| h.to_lowercase())
            else {
                continue;
            };
            let stream_name = parser::stream_name_from_magnet(&magnet, &page_title);
            let parsed = parser::parse_title(&stream_name);
            block_streams.push(ScrapedStream {
                info_hash,
                name: stream_name,
                source: SOURCE.to_string(),
                seeders: None,
                size: None,
                parsed,
                files: vec![],
                is_cached: false,
                torrent_type: crate::db::TorrentType::Public,
                torrent_file: None,
                announce_list: vec![],
                uploader: None,
            });
        }

        if block_streams.is_empty() {
            continue;
        }

        let meta = SearchMeta {
            media_id: crate::db::MediaId(media.id),
            imdb_id: None,
            title: media.title.clone(),
            year: media.year,
        };
        stream_convert::write_back_torrents(pool, &block_streams, &meta, "movie", None, None).await;
        total_streams += block_streams.len();
    }

    info!("{SOURCE}: wrote {total_streams} streams");
    Ok(())
}

pub struct MovieRulzCrawl;

#[async_trait]
impl JobHandler for MovieRulzCrawl {
    const QUEUE: &'static str = "spider_movierulz";
    const CONCURRENCY: usize = 1;
    type Args = serde_json::Value;

    async fn run(&self, args: Self::Args, ctx: JobCtx) -> Result<(), JobError> {
        scrape_movierulz(&args, &ctx).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn homepage_seed_detection() {
        assert!(is_homepage_seed(
            "https://www.5movierulz.day/",
            "https://www.5movierulz.day"
        ));
        assert!(!is_homepage_seed(
            "https://www.5movierulz.day/tamil-movie-free/",
            "https://www.5movierulz.day"
        ));
    }

    #[test]
    fn default_categories_are_featured_hubs() {
        let urls = default_category_urls("https://www.5movierulz.equipment");
        assert!(
            urls.contains(
                &"https://www.5movierulz.equipment/category/telugu-featured/".to_string()
            )
        );
        assert!(urls.iter().all(|u| u.ends_with("-featured/")));
        // The old language hubs 404 on the current site.
        assert!(!urls.iter().any(|u| u.contains("telugu-movie/")));
    }

    #[test]
    fn movie_page_url_detection() {
        // Legacy permalink shape.
        assert!(is_movie_page_url(
            "https://www.5movierulz.day/peter-2026-hdrip-original-tamil-malayalam-movie-watch-online-free/"
        ));
        // Current permalink shape.
        assert!(is_movie_page_url(
            "https://www.5movierulz.equipment/alias-rukmini-2026-hdrip-telugu-7989.html"
        ));
        assert!(is_movie_page_url(
            "https://www.5movierulz.equipment/sholay-1975-bdrip-hindi-1234.html"
        ));
        // Not movie pages.
        assert!(!is_movie_page_url(
            "https://www.5movierulz.day/category/telugu-movies-2025/"
        ));
        assert!(!is_movie_page_url(
            "https://www.5movierulz.equipment/about.html"
        ));
    }

    #[test]
    fn origin_and_rebase_follow_domain_rotation() {
        assert_eq!(
            origin_of("https://www.5movierulz.equipment/x/y").as_deref(),
            Some("https://www.5movierulz.equipment")
        );
        assert_eq!(
            origin_of("https://www.5movierulz.equipment").as_deref(),
            Some("https://www.5movierulz.equipment")
        );
        assert_eq!(origin_of("not a url"), None);
        assert_eq!(
            rebase_onto(
                "https://www.5movierulz.day/category/telugu-featured/",
                "https://www.5movierulz.equipment"
            ),
            "https://www.5movierulz.equipment/category/telugu-featured/"
        );
    }

    #[test]
    fn discovers_featured_and_two_newest_years() {
        let html = r#"
            <a href="https://www.5movierulz.equipment/category/telugu-featured">T</a>
            <a href="/category/tamil-featured/">T</a>
            <a href="https://www.5movierulz.equipment/category/telugu-movies-2026">2026</a>
            <a href="https://www.5movierulz.equipment/category/telugu-movies-2025">2025</a>
            <a href="https://www.5movierulz.equipment/category/telugu-movies-2015">2015</a>
            <a href="https://www.5movierulz.equipment/category/adult-movies-2026">x</a>
            <a href="https://www.5movierulz.equipment/alias-rukmini-2026-hdrip-telugu-7989.html">m</a>
        "#;
        let cats = discover_categories(html, "https://www.5movierulz.equipment");
        let base = "https://www.5movierulz.equipment/category";
        assert!(cats.contains(&format!("{base}/telugu-featured/")));
        assert!(cats.contains(&format!("{base}/tamil-featured/")));
        assert!(cats.contains(&format!("{base}/telugu-movies-2026/")));
        assert!(cats.contains(&format!("{base}/telugu-movies-2025/")));
        assert!(
            !cats.iter().any(|c| c.contains("2015")),
            "old years skipped"
        );
        assert!(
            !cats.iter().any(|c| c.contains("adult")),
            "only listed languages"
        );
        assert_eq!(cats.len(), 4);
    }

    #[test]
    fn configured_categories_are_extra_seeds() {
        let cfg = serde_json::json!({"movierulz": {
            "homepage": "https://www.5movierulz.kitchen/",
            "categories": ["https://www.5movierulz.day/telugu-movie/"]
        }});
        let (home, extra) = load_movierulz_config(&cfg);
        assert_eq!(home, "https://www.5movierulz.kitchen");
        assert_eq!(
            extra,
            vec!["https://www.5movierulz.day/telugu-movie/".to_string()]
        );

        let (_, none) = load_movierulz_config(&serde_json::json!({"movierulz": {}}));
        assert!(
            none.is_empty(),
            "no configured categories means discovery only"
        );
    }

    #[test]
    fn year_hubs_are_two_newest_available_per_language() {
        let html = r#"<a href="/category/telugu-movies-2026/"></a>
            <a href="/category/telugu-movies-2024/"></a>
            <a href="/category/telugu-movies-2019/"></a>
            <a href="/category/tamil-movies-2023/"></a>
            <a href="/category/tamil-movies-2022/"></a>"#;
        let got = discover_categories(html, "https://x");
        for want in [
            "telugu-movies-2026",
            "telugu-movies-2024",
            "tamil-movies-2023",
            "tamil-movies-2022",
        ] {
            assert!(
                got.iter().any(|u| u.contains(want)),
                "missing {want}: {got:?}"
            );
        }
        assert!(!got.iter().any(|u| u.contains("2019")));
    }

    #[test]
    fn parking_page_is_not_a_homepage() {
        assert!(!looks_like_movierulz(
            "<html><body>This domain is for sale</body></html>",
            "https://x"
        ));
        assert!(looks_like_movierulz(
            r#"<a href="/category/telugu-featured/">Telugu</a>"#,
            "https://x"
        ));
    }

    #[test]
    fn homepage_candidates_fall_back_to_default() {
        assert_eq!(
            homepage_candidates("https://www.5movierulz.day/"),
            vec![
                "https://www.5movierulz.day".to_string(),
                DEFAULT_HOMEPAGE.to_string()
            ]
        );
        assert_eq!(
            homepage_candidates(DEFAULT_HOMEPAGE),
            vec![DEFAULT_HOMEPAGE.to_string()]
        );
    }

    #[test]
    fn configured_seeds_rebased_only_with_live_origin() {
        let configured = vec![
            "https://www.5movierulz.equipment/category/telugu-featured/".to_string(),
            "https://www.5movierulz.day/".to_string(),
        ];
        let discovered = vec!["https://www.5movierulz.new/category/tamil-featured/".to_string()];

        // Live origin discovered: configured URLs move onto it.
        let live = build_seed_urls(
            discovered.clone(),
            &configured,
            "https://www.5movierulz.new",
            true,
        );
        assert_eq!(
            live,
            vec![
                "https://www.5movierulz.new/category/tamil-featured/".to_string(),
                "https://www.5movierulz.new/category/telugu-featured/".to_string(),
            ]
        );

        // No live origin: configured absolute URLs are kept unchanged.
        let dead = build_seed_urls(vec![], &configured, "https://www.5movierulz.day", false);
        assert!(
            dead.contains(
                &"https://www.5movierulz.equipment/category/telugu-featured/".to_string()
            )
        );
        assert!(dead.contains(&"https://www.5movierulz.day/category/telugu-featured/".to_string()));
        assert!(!dead.iter().any(|u| u == "https://www.5movierulz.day/"));
    }

    #[test]
    fn extracts_magnets_from_sample_html() {
        let html = r#"<h2 class="entry-title">Peter (2026) HDRip</h2>
            <a href="magnet:?xt=urn:btih:abc123&dn=test">Download</a>"#;
        let (title, magnets) = parse_movie_page(html);
        assert_eq!(title, "Peter (2026) HDRip");
        assert_eq!(magnets.len(), 1);
        assert!(magnets[0].starts_with("magnet:"));
    }

    #[test]
    fn magnet_dn_drives_stream_resolution() {
        let magnet =
            "magnet:?xt=urn:btih:abc123deadbeefabc123deadbeefabc123&dn=Peter.(2026).1080p.WEB-DL";
        let stream_name = parser::stream_name_from_magnet(magnet, "Peter (2026) HDRip");
        let parsed = parser::parse_title(&stream_name);
        assert_eq!(parsed.resolution.as_deref(), Some("1080p"));
    }
}
