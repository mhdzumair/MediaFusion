-- budget/revenue are i64 in NormalizedMetadata but INTEGER here, so storing any
-- film that grossed more than 2,147,483,647 (Titanic, Avatar, Avengers: Endgame,
-- ...) fails with "integer out of range" and the whole metadata write is lost.
ALTER TABLE movie_metadata
    ALTER COLUMN budget TYPE bigint,
    ALTER COLUMN revenue TYPE bigint;
