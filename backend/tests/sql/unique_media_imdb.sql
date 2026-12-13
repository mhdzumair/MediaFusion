-- Run with psql -f in a disposable database.
\set ON_ERROR_STOP on
BEGIN;
CREATE SCHEMA imdb_test;
SET LOCAL search_path = imdb_test;
CREATE TYPE mediatype AS ENUM ('MOVIE','SERIES');
CREATE TABLE media (id integer PRIMARY KEY, title text, original_title text, year integer, type mediatype);
CREATE TABLE media_external_id (id serial PRIMARY KEY, media_id integer, provider text, external_id text,
    created_at timestamptz DEFAULT now(), updated_at timestamptz, UNIQUE(provider, external_id));
CREATE TABLE imdb_stage_basics (tconst text, primary_title text, original_title text, start_year text, title_type text);
INSERT INTO media VALUES (1,'Paradise',NULL,2026,'MOVIE'), (2,'Show',NULL,2025,'SERIES'), (3,'Other',NULL,2000,'MOVIE');
INSERT INTO media_external_id (media_id,provider,external_id) VALUES
    (1,'imdb','tt1'), (1,'imdb','tt2'), (1,'imdb','tt3'), (1,'tmdb','1'),
    (2,'imdb','tt4'), (2,'imdb','tt5'), (3,'imdb','tt6');
\ir ../../migrations/0046_unique_media_imdb.up.sql
DO $$ BEGIN
    ASSERT (SELECT count(*) FROM media_external_id) = 2;
    ASSERT (SELECT count(*) FROM ambiguous_imdb_link) = 5;
END $$;
INSERT INTO imdb_stage_basics VALUES
    ('tt1','Paradise',NULL,'1974','movie'), ('tt2','Paradise',NULL,'2026','movie'),
    ('tt3','Paradise',NULL,'2026','tvSeries'), ('tt4','Show',NULL,'2025','tvSeries'),
    ('tt5','Show',NULL,'2025','tvSeries');
SELECT restore_verified_imdb_links();
SELECT restore_verified_imdb_links();
DO $$ BEGIN
    ASSERT (SELECT external_id FROM media_external_id WHERE media_id=1 AND provider='imdb') = 'tt2';
    ASSERT NOT EXISTS (SELECT FROM media_external_id WHERE media_id=2);
    BEGIN
        INSERT INTO media_external_id (media_id,provider,external_id) VALUES (1,'imdb','tt1');
        RAISE EXCEPTION 'duplicate IMDb accepted';
    EXCEPTION WHEN unique_violation THEN NULL;
    END;
END $$;
\ir ../../migrations/0046_unique_media_imdb.down.sql
DO $$ BEGIN ASSERT (SELECT count(*) FROM media_external_id) = 7; END $$;
ROLLBACK;
