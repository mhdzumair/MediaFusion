DELETE FROM cron_jobs WHERE name = 'restore_ambiguous_imdb_links';
DROP TABLE IF EXISTS imdb_link_restore_log;
