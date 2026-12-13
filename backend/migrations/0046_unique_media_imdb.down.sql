DROP FUNCTION restore_verified_imdb_links();
DROP INDEX uq_media_imdb;
INSERT INTO media_external_id (id, media_id, provider, external_id, created_at, updated_at)
SELECT a.id, a.media_id, a.provider, a.external_id, a.created_at, a.updated_at
FROM ambiguous_imdb_link a JOIN media m ON m.id = a.media_id
ON CONFLICT DO NOTHING;
DROP TABLE ambiguous_imdb_link;
