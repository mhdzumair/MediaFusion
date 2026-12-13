-- Keep all candidates so a missing IMDb dataset never forces an arbitrary choice.
CREATE TABLE ambiguous_imdb_link AS
SELECT e.* FROM media_external_id e
JOIN (
    SELECT media_id FROM media_external_id WHERE provider = 'imdb'
    GROUP BY media_id HAVING count(*) > 1
) duplicates USING (media_id)
WHERE e.provider = 'imdb';

DELETE FROM media_external_id e USING ambiguous_imdb_link a WHERE e.id = a.id;
CREATE UNIQUE INDEX uq_media_imdb ON media_external_id (media_id) WHERE provider = 'imdb';

-- Retry when the optional IMDb basics dataset is loaded. Never overwrite a
-- moderator's correction or choose between two plausible same-year titles.
CREATE FUNCTION restore_verified_imdb_links() RETURNS void LANGUAGE sql AS $$
    INSERT INTO media_external_id (media_id, provider, external_id, created_at, updated_at)
    SELECT m.id, 'imdb', min(a.external_id), min(a.created_at), now()
    FROM ambiguous_imdb_link a
    JOIN media m ON m.id = a.media_id
    JOIN imdb_stage_basics b ON b.tconst = a.external_id
    WHERE b.start_year = m.year::text
      AND (lower(m.title) IN (lower(b.primary_title), lower(b.original_title))
        OR lower(m.original_title) IN (lower(b.primary_title), lower(b.original_title)))
      AND ((m.type = 'SERIES' AND lower(b.title_type) IN ('tvseries','tvminiseries'))
        OR (m.type = 'MOVIE' AND lower(b.title_type) IN ('movie','tvmovie','tvspecial','short','video')))
    GROUP BY m.id HAVING count(DISTINCT a.external_id) = 1
    ON CONFLICT DO NOTHING;
$$;

SELECT restore_verified_imdb_links();
