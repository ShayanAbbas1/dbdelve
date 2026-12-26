-- Run once in a fresh, disposable Unity Catalog schema. Set
-- DATABRICKS_TEST_SCHEMA to its lowercase dbdelve_qa_* name.
-- The complete row identifies a Delta edit. Unity Catalog key declarations
-- are informational only.
CREATE TABLE conformance (id BIGINT NOT NULL, label STRING) USING DELTA;
INSERT INTO conformance VALUES (1, 'alpha'), (2, 'beta'), (3, 'gamma');
