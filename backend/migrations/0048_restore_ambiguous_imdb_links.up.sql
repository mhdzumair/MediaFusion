-- Opt-in fallback for rows 0046 left without an IMDb id. Picks are logged here
-- so each one can be reviewed and undone:
--   DELETE FROM media_external_id WHERE id = <link_id>;
CREATE TABLE IF NOT EXISTS imdb_link_restore_log (
    media_id     integer PRIMARY KEY REFERENCES media(id) ON DELETE CASCADE,
    link_id      integer NOT NULL,
    external_id  varchar NOT NULL,
    tier         text NOT NULL,
    candidates   integer NOT NULL,
    votes        bigint NOT NULL DEFAULT 0,
    restored_at  timestamptz NOT NULL DEFAULT now()
);

-- Never runs by itself: disabled, and a manual run only logs (dry_run).
INSERT INTO cron_jobs (name, schedule, queue, payload, enabled) VALUES
    ('restore_ambiguous_imdb_links', '0 6 * * 0', 'restore_ambiguous_imdb_links', '{"dry_run": true}', false)
ON CONFLICT (name) DO NOTHING;
