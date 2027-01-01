# Snowflake test fixtures

The `.p8` keys here are throwaway RSA key pairs generated for the offline
unit tests in `src/db/snowflake.rs`. They are not registered to any Snowflake
user or account, protect nothing, and are safe to be public -- a secret
scanner flagging one of them can be dismissed.

The encrypted PKCS#8 fixture wraps the same key as the plain 2048-bit
fixture. Its test passphrase includes the leading and trailing spaces.

```sh
openssl pkcs8 -topk8 -v2 aes-256-cbc -in test-key-2048.p8 \
  -out test-key-encrypted.p8 -passout 'pass: snowflake test '
```

## Native driver conformance

Use a dedicated Snowflake test database and a warehouse. Run
[`conformance.sql`](conformance.sql) once as the test role before comparing
the embedded and downloaded drivers. This creates a new
`DBDELVE_CONFORMANCE` schema. Stop if it already exists. The suite reads the
seeded rows and reserves IDs 901 and 942 for write and import checks.

Set `DBDELVE_SNOWFLAKE_ACCOUNT`, `DBDELVE_SNOWFLAKE_USER`,
`DBDELVE_SNOWFLAKE_PRIVATE_KEY` (absolute path) and
`DBDELVE_SNOWFLAKE_DATABASE`. The variables ending in `_PRIVATE_KEY_PASSPHRASE`, `_WAREHOUSE`, `_ROLE`
and `_HOST` are optional. Use a registered test key held outside the
repository. Never register the offline fixture keys.

On Linux, set `DBDELVE_WORKER_DIR` to the absolute directory containing the
candidate `snowflake-linux-<arch>` executable for the second run. Run the
two builds sequentially against the same fixture.

```sh
cargo test --locked db::conformance::snowflake::live_conformance -- --ignored --test-threads=1
cargo test --locked --no-default-features --features desktop db::conformance::snowflake::live_conformance -- --ignored --test-threads=1
```
