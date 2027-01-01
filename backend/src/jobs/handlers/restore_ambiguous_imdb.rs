//! `restore_ambiguous_imdb_links`: opt-in fallback for media rows that
//! migration 0046 left without an IMDb id.
//!
//! 0046 moves every IMDb link of a row that owned more than one into
//! `ambiguous_imdb_link`, and `restore_verified_imdb_links()` brings a link
//! back only when the IMDb dataset has exactly one title + year + type match.
//! Everything else stays unlinked, and Stremio (which looks streams up by IMDb
//! id) can no longer reach the row's streams.
//!
//! This job gives each such row one id back, chosen from the row's own
//! quarantined candidates with the staged IMDb dataset:
//!
//!   title match → type match → exact year → year ±1 → most IMDb votes
//!
//! Titles are compared case- and punctuation-insensitively against the IMDb
//! primary and original titles. By default a candidate must match the row's
//! title *and* type; `allow_title_mismatch` also accepts type(+year) matches,
//! which catches romanised titles ("Ore Dake Level Up na Ken" → "Solo
//! Leveling") at the cost of more guessing.
//!
//! It never runs on its own: the cron entry ships disabled with
//! `dry_run: true`, which only logs what it would pick. Every applied pick is
//! recorded in `imdb_link_restore_log`; to undo one,
//! `DELETE FROM media_external_id WHERE id = <log.link_id>` (the quarantined
//! row stays in `ambiguous_imdb_link`). The log row is kept, and media with a
//! log row are never picked again, so the undo sticks; delete the log row too
//! to make the media eligible again.
//!
//! Needs `imdb_stage_basics` (and ideally `imdb_stage_ratings`) from an IMDb
//! dataset import; staging is UNLOGGED, so re-run the import after a
//! Postgres restart.

use std::collections::BTreeMap;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use tracing::{info, warn};

use crate::jobs::{
    error::JobError,
    handler::{JobCtx, JobHandler},
};

pub struct RestoreAmbiguousImdbLinks;

#[derive(Debug, Deserialize)]
pub struct RestoreArgs {
    /// Log the picks without writing anything.
    #[serde(default = "d_true")]
    pub dry_run: bool,
    /// Also accept a candidate whose title differs from the row's when its
    /// type (and ideally year) matches.
    #[serde(default)]
    pub allow_title_mismatch: bool,
    /// Picks to log individually (the rest are only counted).
    #[serde(default = "d_sample")]
    pub log_sample: usize,
}

fn d_true() -> bool {
    true
}
fn d_sample() -> usize {
    50
}

/// Why a candidate was picked, best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    TitleTypeYear,
    TitleTypeNearYear,
    TitleType,
    TypeYear,
    TypeNearYear,
    TypeOnly,
}

impl Tier {
    fn as_str(self) -> &'static str {
        match self {
            Tier::TitleTypeYear => "title_type_year",
            Tier::TitleTypeNearYear => "title_type_near_year",
            Tier::TitleType => "title_type",
            Tier::TypeYear => "type_year",
            Tier::TypeNearYear => "type_near_year",
            Tier::TypeOnly => "type_only",
        }
    }
}

/// The media row a set of candidates belongs to.
#[derive(Debug, Clone)]
pub struct Row {
    pub title: String,
    pub original_title: Option<String>,
    pub year: Option<i32>,
    pub is_series: bool,
}

/// One quarantined IMDb id with its staged dataset entry (if any).
#[derive(Debug, Clone)]
pub struct Candidate {
    pub link_id: i32,
    pub external_id: String,
    pub created_at: DateTime<Utc>,
    pub title_type: Option<String>,
    pub primary_title: Option<String>,
    pub original_title: Option<String>,
    pub start_year: Option<i32>,
    pub votes: i64,
}

fn norm(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn type_ok(is_series: bool, title_type: Option<&str>) -> bool {
    let Some(t) = title_type else { return false };
    let t = t.to_ascii_lowercase();
    if is_series {
        matches!(t.as_str(), "tvseries" | "tvminiseries")
    } else {
        matches!(
            t.as_str(),
            "movie" | "tvmovie" | "tvspecial" | "short" | "video"
        )
    }
}

fn title_ok(row: &Row, c: &Candidate) -> bool {
    let ours: Vec<String> = std::iter::once(row.title.as_str())
        .chain(row.original_title.as_deref())
        .map(norm)
        .filter(|s| !s.is_empty())
        .collect();
    [c.primary_title.as_deref(), c.original_title.as_deref()]
        .into_iter()
        .flatten()
        .map(norm)
        .any(|t| !t.is_empty() && ours.contains(&t))
}

fn tier(row: &Row, c: &Candidate, allow_title_mismatch: bool) -> Option<Tier> {
    if !type_ok(row.is_series, c.title_type.as_deref()) {
        return None;
    }
    let diff = match (row.year, c.start_year) {
        (Some(a), Some(b)) => Some((a - b).abs()),
        _ => None,
    };
    let t = match (title_ok(row, c), diff) {
        (true, Some(0)) => Tier::TitleTypeYear,
        (true, Some(1)) => Tier::TitleTypeNearYear,
        (true, _) => Tier::TitleType,
        (false, Some(0)) => Tier::TypeYear,
        (false, Some(1)) => Tier::TypeNearYear,
        (false, _) => Tier::TypeOnly,
    };
    if !allow_title_mismatch && t >= Tier::TypeYear {
        return None;
    }
    Some(t)
}

/// Best candidate: lowest tier, then most votes, then lowest IMDb id.
pub fn pick<'a>(
    row: &Row,
    cands: &'a [Candidate],
    allow_title_mismatch: bool,
) -> Option<(&'a Candidate, Tier)> {
    cands
        .iter()
        .filter_map(|c| tier(row, c, allow_title_mismatch).map(|t| (c, t)))
        .min_by(|(a, ta), (b, tb)| {
            ta.cmp(tb)
                .then(b.votes.cmp(&a.votes))
                .then(a.external_id.cmp(&b.external_id))
        })
}

type CandRow = (
    i32,            // media_id
    String,         // m.title
    Option<String>, // m.original_title
    Option<i32>,    // m.year
    bool,           // is series
    i32,            // link id
    String,         // external_id
    DateTime<Utc>,  // created_at
    Option<String>, // title_type
    Option<String>, // primary_title
    Option<String>, // original_title
    Option<String>, // start_year
    Option<String>, // num_votes
);

#[async_trait]
impl JobHandler for RestoreAmbiguousImdbLinks {
    const QUEUE: &'static str = "restore_ambiguous_imdb_links";
    const CONCURRENCY: usize = 1;
    const MAX_ATTEMPTS: i32 = 1;
    type Args = RestoreArgs;

    async fn run(&self, args: Self::Args, ctx: JobCtx) -> Result<(), JobError> {
        let pool = &ctx.state.pool;
        if let Some(id) = super::imdb_dataset_import::active_import_job_id(pool).await? {
            return Err(JobError::other(format!(
                "IMDb dataset import job {id} is running; retry after it finishes"
            )));
        }
        let staged: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM imdb_stage_basics LIMIT 1)")
                .fetch_one(pool)
                .await?;
        if !staged {
            return Err(JobError::other(
                "imdb_stage_basics is empty: run the IMDb dataset import (basics + ratings) first",
            ));
        }
        let rated: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM imdb_stage_ratings LIMIT 1)")
                .fetch_one(pool)
                .await?;
        if !rated {
            warn!(
                "restore_ambiguous_imdb_links: imdb_stage_ratings is empty; ties are broken by IMDb id only"
            );
        }

        // Rows still without an IMDb link, with every quarantined candidate.
        let rows: Vec<CandRow> = sqlx::query_as(
            r#"
            SELECT a.media_id, m.title, m.original_title, m.year, m.type::text = 'SERIES',
                   a.id, a.external_id, a.created_at,
                   b.title_type, b.primary_title, b.original_title, b.start_year, r.num_votes
            FROM ambiguous_imdb_link a
            JOIN media m ON m.id = a.media_id
            LEFT JOIN LATERAL (SELECT * FROM imdb_stage_basics s
                               WHERE s.tconst = a.external_id LIMIT 1) b ON true
            LEFT JOIN LATERAL (SELECT num_votes FROM imdb_stage_ratings s
                               WHERE s.tconst = a.external_id LIMIT 1) r ON true
            WHERE m.type::text IN ('MOVIE', 'SERIES')
              AND NOT EXISTS (SELECT 1 FROM media_external_id e
                              WHERE e.media_id = a.media_id AND e.provider = 'imdb')
              -- Restored once already: an undone pick must stay undone.
              AND NOT EXISTS (SELECT 1 FROM imdb_link_restore_log l
                              WHERE l.media_id = a.media_id)
            ORDER BY a.media_id, a.id
            "#,
        )
        .fetch_all(pool)
        .await?;

        let mut grouped: BTreeMap<i32, (Row, Vec<Candidate>)> = BTreeMap::new();
        for r in rows {
            let entry = grouped.entry(r.0).or_insert_with(|| {
                (
                    Row {
                        title: r.1.clone(),
                        original_title: r.2.clone(),
                        year: r.3,
                        is_series: r.4,
                    },
                    Vec::new(),
                )
            });
            entry.1.push(Candidate {
                link_id: r.5,
                external_id: r.6,
                created_at: r.7,
                title_type: r.8,
                primary_title: r.9,
                original_title: r.10,
                start_year: r.11.and_then(|y| y.parse().ok()),
                votes: r.12.and_then(|v| v.parse().ok()).unwrap_or(0),
            });
        }

        let mut by_tier: BTreeMap<Tier, usize> = BTreeMap::new();
        let mut unmatched = 0usize;
        let mut picks: Vec<(i32, &Candidate, Tier, i32)> = Vec::new();
        for (media_id, (row, cands)) in &grouped {
            match pick(row, cands, args.allow_title_mismatch) {
                Some((c, t)) => {
                    *by_tier.entry(t).or_default() += 1;
                    if picks.len() < args.log_sample {
                        info!(
                            "restore_ambiguous_imdb_links: media {media_id} '{}' ({:?}) -> {} '{}' ({:?}, {} votes) [{}] of {} candidates",
                            row.title,
                            row.year,
                            c.external_id,
                            c.primary_title.as_deref().unwrap_or("?"),
                            c.start_year,
                            c.votes,
                            t.as_str(),
                            cands.len()
                        );
                    }
                    picks.push((*media_id, c, t, cands.len() as i32));
                }
                None => unmatched += 1,
            }
        }
        let tiers = by_tier
            .iter()
            .map(|(t, n)| format!("{}={n}", t.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        info!(
            "restore_ambiguous_imdb_links: {} rows without an IMDb id; would restore {} ({tiers}); {} left (no acceptable candidate){}",
            grouped.len(),
            picks.len(),
            unmatched,
            if args.dry_run { " [dry run]" } else { "" }
        );
        if args.dry_run || picks.is_empty() {
            return Ok(());
        }
        if ctx.is_cancelled() {
            return Err(JobError::Cancelled);
        }

        let mut tx = pool.begin().await?;
        let mut restored = 0u64;
        for chunk in picks.chunks(1000) {
            let media: Vec<i32> = chunk.iter().map(|p| p.0).collect();
            let link: Vec<i32> = chunk.iter().map(|p| p.1.link_id).collect();
            let ext: Vec<String> = chunk.iter().map(|p| p.1.external_id.clone()).collect();
            let created: Vec<DateTime<Utc>> = chunk.iter().map(|p| p.1.created_at).collect();
            let tier: Vec<&str> = chunk.iter().map(|p| p.2.as_str()).collect();
            let n: Vec<i32> = chunk.iter().map(|p| p.3).collect();
            let votes: Vec<i64> = chunk.iter().map(|p| p.1.votes).collect();
            // Reuse the quarantined row's id so the log points at the link.
            restored += sqlx::query(
                r#"
                WITH p AS (
                    SELECT * FROM UNNEST($1::int[], $2::int[], $3::text[], $4::timestamptz[])
                        AS p(media_id, link_id, external_id, created_at)
                ), ins AS (
                    INSERT INTO media_external_id (id, created_at, updated_at, media_id, provider, external_id)
                    SELECT link_id, created_at, now(), media_id, 'imdb', external_id FROM p
                    ON CONFLICT DO NOTHING
                    RETURNING id
                )
                INSERT INTO imdb_link_restore_log (media_id, link_id, external_id, tier, candidates, votes)
                SELECT l.media_id, l.link_id, l.external_id, l.tier, l.candidates, l.votes
                FROM UNNEST($1::int[], $2::int[], $3::text[], $5::text[], $6::int[], $7::bigint[])
                     AS l(media_id, link_id, external_id, tier, candidates, votes)
                JOIN ins ON ins.id = l.link_id
                ON CONFLICT (media_id) DO UPDATE SET link_id = EXCLUDED.link_id,
                    external_id = EXCLUDED.external_id, tier = EXCLUDED.tier,
                    candidates = EXCLUDED.candidates, votes = EXCLUDED.votes, restored_at = now()
                "#,
            )
            .bind(&media)
            .bind(&link)
            .bind(&ext)
            .bind(&created)
            .bind(&tier)
            .bind(&n)
            .bind(&votes)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
        tx.commit().await?;
        info!(
            "restore_ambiguous_imdb_links: restored {restored} of {} picks (the rest conflicted with an existing link)",
            picks.len()
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(title: &str, year: Option<i32>, is_series: bool) -> Row {
        Row {
            title: title.into(),
            original_title: None,
            year,
            is_series,
        }
    }

    fn cand(id: &str, kind: &str, title: &str, year: Option<i32>, votes: i64) -> Candidate {
        Candidate {
            link_id: 0,
            external_id: id.into(),
            created_at: Utc::now(),
            title_type: Some(kind.into()),
            primary_title: Some(title.into()),
            original_title: None,
            start_year: year,
            votes,
        }
    }

    #[test]
    fn exact_year_beats_more_votes() {
        let r = row("Ghosts", Some(2019), true);
        let c = [
            cand("tt11379026", "tvSeries", "Ghosts", Some(2021), 90_000),
            cand("tt8594324", "tvSeries", "Ghosts", Some(2019), 35_000),
        ];
        let (p, t) = pick(&r, &c, false).unwrap();
        assert_eq!(p.external_id, "tt8594324");
        assert_eq!(t, Tier::TitleTypeYear);
    }

    #[test]
    fn yearless_row_takes_the_most_voted_title_match() {
        let r = row("Scrubs", None, true);
        let c = [
            cand("tt0285403", "tvSeries", "Scrubs", Some(2001), 289_000),
            cand("tt32000000", "tvSeries", "Scrubs", Some(2026), 1_200),
            cand("tt0099999", "movie", "Scrubs", None, 999_999),
        ];
        let (p, t) = pick(&r, &c, false).unwrap();
        assert_eq!(p.external_id, "tt0285403");
        assert_eq!(t, Tier::TitleType);
    }

    #[test]
    fn punctuation_and_case_do_not_matter() {
        let r = row("Shogun", Some(2024), true);
        let c = [cand("tt2788316", "tvMiniSeries", "SHOGUN", Some(2024), 1)];
        assert_eq!(pick(&r, &c, false).unwrap().1, Tier::TitleTypeYear);
        let r = row("Magnum P.I.", None, true);
        let c = [cand("tt0080240", "tvSeries", "Magnum, P.I.", Some(1980), 1)];
        assert!(pick(&r, &c, false).is_some());
    }

    #[test]
    fn year_within_one_ranks_below_exact_year() {
        let r = row("Doc", Some(2025), true);
        let c = [
            cand("tt1", "tvSeries", "Doc", Some(2024), 50_000),
            cand("tt2", "tvSeries", "Doc", Some(2025), 10),
        ];
        assert_eq!(pick(&r, &c, false).unwrap().0.external_id, "tt2");
        let c = [cand("tt1", "tvSeries", "Doc", Some(2024), 50_000)];
        assert_eq!(pick(&r, &c, false).unwrap().1, Tier::TitleTypeNearYear);
    }

    #[test]
    fn wrong_type_is_never_picked() {
        let r = row("Ballerina", Some(2025), false);
        let c = [cand("tt1", "tvSeries", "Ballerina", Some(2025), 10_000)];
        assert!(pick(&r, &c, true).is_none());
    }

    #[test]
    fn title_mismatch_needs_opt_in() {
        let r = row("Ore Dake Level Up na Ken", Some(2024), true);
        let c = [cand(
            "tt21209876",
            "tvSeries",
            "Solo Leveling",
            Some(2024),
            126_000,
        )];
        assert!(pick(&r, &c, false).is_none());
        let (p, t) = pick(&r, &c, true).unwrap();
        assert_eq!(p.external_id, "tt21209876");
        assert_eq!(t, Tier::TypeYear);
    }

    #[test]
    fn near_year_beats_more_votes_without_a_title_match() {
        let r = row("Ore no Series", Some(2024), true);
        let c = [
            cand("tt1", "tvSeries", "Old Show", Some(1980), 500_000),
            cand("tt2", "tvSeries", "New Show", Some(2023), 900),
        ];
        assert!(pick(&r, &c, false).is_none());
        let (p, t) = pick(&r, &c, true).unwrap();
        assert_eq!(p.external_id, "tt2");
        assert_eq!(t, Tier::TypeNearYear);
    }

    #[test]
    fn original_title_counts_as_a_match() {
        let mut r = row("Spirited Away", Some(2001), false);
        r.original_title = Some("Sen to Chihiro no kamikakushi".into());
        let mut c = cand("tt0245429", "movie", "Spirited Away", Some(2001), 900_000);
        c.primary_title = Some("Sen to Chihiro no kamikakushi".into());
        assert_eq!(pick(&r, &[c], false).unwrap().1, Tier::TitleTypeYear);
    }

    #[test]
    fn exact_ties_break_on_imdb_id() {
        let r = row("Obsession", Some(2026), false);
        let c = [
            cand("tt39060004", "movie", "Obsession", Some(2026), 17),
            cand("tt39000000", "movie", "Obsession", Some(2026), 17),
        ];
        assert_eq!(pick(&r, &c, false).unwrap().0.external_id, "tt39000000");
    }

    #[test]
    fn unstaged_candidates_are_ignored() {
        let r = row("Anything", Some(2020), false);
        let mut c = cand("tt1", "movie", "Anything", Some(2020), 5);
        c.title_type = None;
        c.primary_title = None;
        assert!(pick(&r, &[c], true).is_none());
    }
}
