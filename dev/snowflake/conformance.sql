-- Run once in an isolated test database with the role used by the live suite.
-- Both driver builds reuse this fixture. Do not replace an existing schema.
CREATE SCHEMA DBDELVE_CONFORMANCE;
CREATE TABLE DBDELVE_CONFORMANCE."conformance" (
    "id" NUMBER(38, 0) NOT NULL PRIMARY KEY,
    "label" VARCHAR NOT NULL,
    "whole" NUMBER(38, 0),
    "fraction" NUMBER(10, 2),
    "ratio" FLOAT,
    "flag" NUMBER(1, 0),
    "day" DATE,
    "moment" TIMESTAMP_NTZ(0),
    "bytes" BINARY
);
INSERT INTO DBDELVE_CONFORMANCE."conformance"
SELECT 1, 'alpha', 9007199254740993, 12.50, 0.5, 1, '2024-02-29'::DATE,
       '2024-02-29 12:34:56'::TIMESTAMP_NTZ, TO_BINARY('00FF', 'HEX')
UNION ALL
SELECT 2, 'Zoë 李 🐉 ''quoted''', -42, -0.01, -1.25, 0, '1999-12-31'::DATE,
       '1999-12-31 23:59:59'::TIMESTAMP_NTZ, TO_BINARY('DEADBEEF', 'HEX')
UNION ALL
SELECT 3, 'nulls', NULL, NULL, NULL, NULL, NULL, NULL, NULL;
