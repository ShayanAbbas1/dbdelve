CREATE TABLE singers (id INT64 NOT NULL, name STRING(MAX), born DATE, score NUMERIC, raw BYTES(MAX), tags ARRAY<STRING(MAX)>, doc JSON, ok BOOL, f FLOAT64, seen TIMESTAMP OPTIONS (allow_commit_timestamp = true), up STRING(MAX) AS (UPPER(name)) STORED) PRIMARY KEY (id);
CREATE TABLE albums (id INT64 NOT NULL, album_id INT64 NOT NULL, title STRING(100) DEFAULT ('untitled'), note STRING(MAX), CONSTRAINT fk_singer FOREIGN KEY (id) REFERENCES singers (id)) PRIMARY KEY (id, album_id), INTERLEAVE IN PARENT singers ON DELETE CASCADE;
CREATE UNIQUE INDEX albums_by_title ON albums (title) STORING (note);
CREATE VIEW singer_names SQL SECURITY INVOKER AS SELECT s.id, s.name FROM singers AS s;
CREATE TABLE labels (name STRING(64) NOT NULL, note STRING(MAX), rank INT64, made DATE) PRIMARY KEY (name);
CREATE TABLE conformance (id INT64 NOT NULL, label STRING(MAX) NOT NULL, whole INT64, fraction NUMERIC, ratio FLOAT64, flag BOOL, day DATE, moment TIMESTAMP, bytes BYTES(MAX)) PRIMARY KEY (id);
