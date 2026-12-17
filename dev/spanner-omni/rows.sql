INSERT OR UPDATE INTO singers (id, name, born, score, raw, tags, doc, ok, f, seen) VALUES
  (1, 'it\'s \\ a\nb', DATE '2020-01-02', NUMERIC '1.5', b'abc', ['x', 'y'], JSON '{"a":1}', TRUE, 1.25, TIMESTAMP '2020-01-02T03:04:05Z'),
  (2, NULL, NULL, NULL, NULL, NULL, NULL, NULL, CAST('NaN' AS FLOAT64), NULL);
INSERT OR UPDATE INTO labels (name, note, rank, made) VALUES
  ('alpha', 'first', 1, DATE '2026-01-01'),
  ('it\'s', 'a quote in the key', 2, NULL);
INSERT OR UPDATE INTO conformance (id, label, whole, fraction, ratio, flag, day, moment, bytes) VALUES
  (1, 'alpha', 9007199254740993, NUMERIC '12.50', 0.5, TRUE, DATE '2024-02-29', TIMESTAMP '2024-02-29T12:34:56Z', FROM_BASE64('AP8=')),
  (2, 'Zoë 李 🐉 \'quoted\'', -42, NUMERIC '-0.01', -1.25, FALSE, DATE '1999-12-31', TIMESTAMP '1999-12-31T23:59:59Z', FROM_BASE64('3q2+7w==')),
  (3, 'nulls', NULL, NULL, NULL, NULL, NULL, NULL, NULL);
