#[cfg(feature = "native-turso")]
mod turso_worker {
    use super::*;
    pub(super) const ID: &str = "turso";
    // The same helper can serve either embedded engine over SSH. Keep
    // the original Turso open tuple for already-installed desktop builds.
    #[derive(Clone)]
    pub(super) enum Driver {
        Turso(turso::Connection),
        Sqlite(sqlite::Connection),
    }
    pub(super) fn open(data: &[u8]) -> Result<Driver, DbError> {
        let (path, timeout, ro): (String, u32, bool) = args(data)?;
        open_path("turso", &path, timeout, ro)
    }

    pub(super) fn open_file(data: &[u8]) -> Result<Driver, DbError> {
        let (engine, path, timeout, ro): (String, String, u32, bool) = args(data)?;
        open_path(&engine, &path, timeout, ro)
    }

    fn open_path(engine: &str, path: &str, timeout: u32, ro: bool) -> Result<Driver, DbError> {
        match (engine, ro) {
            ("turso", true) => turso::Connection::open_query_only(path, timeout).map(Driver::Turso),
            ("turso", false) => turso::Connection::open(path, timeout).map(Driver::Turso),
            ("sqlite", true) => {
                sqlite::Connection::open_read_only(path, timeout).map(Driver::Sqlite)
            }
            ("sqlite", false) => sqlite::Connection::open(path, timeout).map(Driver::Sqlite),
            _ => Err(protocol()),
        }
    }
    pub(super) fn dispatch(
        ctx: &Call,
        driver: Driver,
        method: &str,
        data: &[u8],
        fetch: Fetch,
    ) -> Result<Vec<u8>, DbError> {
        macro_rules! call {
            ($name:ident($($arg:expr),*)) => {
                match driver {
                    Driver::Turso(c) => c.$name($($arg),*),
                    Driver::Sqlite(c) => c.$name($($arg),*),
                }
            };
        }
        match method {
            "require_typed_verified_edits" => encode(&()),
            "alongside" => encode(&ctx.branch(match driver {
                Driver::Turso(c) => Driver::Turso(c.alongside()?),
                Driver::Sqlite(c) => Driver::Sqlite(c.alongside()?),
            })),
            "with_startup" => {
                let (statements,): (Vec<String>,) = args(data)?;
                encode(&ctx.branch(match driver {
                    Driver::Turso(c) => Driver::Turso(c.with_startup(statements)?),
                    Driver::Sqlite(c) => Driver::Sqlite(c.with_startup(statements)?),
                }))
            }
            "apply_verified" => {
                let (steps,): (Vec<VerifiedStep>,) = args(data)?;
                let result = match &driver {
                    Driver::Turso(c) => {
                        let outcome = c.apply_verified(&steps, &|| !ctx.token.is_asked());
                        if c.is_lost() {
                            write(ctx.id, RETIRED, &[]);
                        }
                        outcome
                    }
                    Driver::Sqlite(c) => c.apply_verified(&steps, &|| !ctx.token.is_asked()),
                };
                encode(&result)
            }
            "query" => {
                let (sql,): (String,) = args(data)?;
                ctx.result(call!(query(&sql, fetch))?)
            }
            "catalog" => encode(&call!(catalog())?),
            "routines" => encode(&call!(routines())?),
            "references" => {
                let (schema, relation): (String, String) = args(data)?;
                encode(&call!(references(&schema, &relation))?)
            }
            "structure" => {
                let (schema, relation): (String, String) = args(data)?;
                encode(&call!(structure(&schema, &relation))?)
            }
            "ddl" => {
                let (schema, relation): (String, String) = args(data)?;
                encode(&call!(ddl(&schema, &relation))?)
            }
            "schema_graph" => {
                let (schemas,): (Vec<String>,) = args(data)?;
                encode(&call!(schema_graph(&schemas))?)
            }
            _ => Err(protocol()),
        }
    }
    pub(super) fn interrupt(driver: &Driver, token: &CancelToken) -> Result<(), DbError> {
        token.ask();
        match driver {
            Driver::Turso(c) => c.cancel(),
            Driver::Sqlite(c) => c.cancel(),
        }
    }
}
#[cfg(feature = "native-turso")]
use turso_worker::{Driver, ID, dispatch, interrupt, open};
#[cfg(feature = "native-redis")]
mod redis_worker {
    use super::*;
    pub(super) const ID: &str = "redis";
    pub(super) type Driver = crate::db::redis::Connection;
    pub(super) fn open(data: &[u8]) -> Result<Driver, DbError> {
        let (mut config, secrets, addr): (ServerConfig, Secrets, Option<std::net::SocketAddr>) =
            args(data)?;
        secrets.apply(&mut config);
        Driver::open_forwarded(&config, addr)
    }
    pub(super) fn dispatch(
        ctx: &Call,
        driver: Driver,
        method: &str,
        data: &[u8],
        fetch: Fetch,
    ) -> Result<Vec<u8>, DbError> {
        match method {
            "alongside" => encode(&ctx.branch(driver.alongside()?)),
            "on_database" => {
                let (database,): (String,) = args(data)?;
                encode(&ctx.branch(driver.on_database(&database)?))
            }
            "ping" => encode(&driver.ping()?),
            "query" => {
                let (text,): (String,) = args(data)?;
                ctx.result(driver.query(&text, fetch)?)
            }
            "query_bound" => {
                let (text,): (String,) = args(data)?;
                ctx.result(driver.query_bound(&text, fetch)?)
            }
            "generated" => {
                let (text,): (String,) = args(data)?;
                ctx.result(driver.generated(&text, fetch)?)
            }
            "generated_bound" => {
                let (text,): (String,) = args(data)?;
                ctx.result(driver.generated_bound(&text, fetch)?)
            }
            "databases" => encode(&driver.databases()?),
            "catalog" => encode(&driver.catalog()?),
            "structure" => {
                let (schema, relation): (String, String) = args(data)?;
                encode(&driver.structure(&schema, &relation)?)
            }
            "ddl" => {
                let (schema, relation): (String, String) = args(data)?;
                encode(&driver.ddl(&schema, &relation)?)
            }
            _ => Err(protocol()),
        }
    }
    pub(super) fn interrupt(driver: &Driver, token: &CancelToken) -> Result<(), DbError> {
        token.ask();
        driver.cancel()
    }
}
#[cfg(feature = "native-redis")]
use redis_worker::{Driver, ID, dispatch, interrupt, open};
#[cfg(feature = "native-mongodb")]
mod mongo_worker {
    use super::*;
    pub(super) const ID: &str = "mongodb";
    pub(super) type Driver = crate::db::mongo::Connection;
    pub(super) fn open(data: &[u8]) -> Result<Driver, DbError> {
        let (mut config, secrets): (MongoConfig, Secrets) = args(data)?;
        secrets.apply(&mut config.server);
        Driver::open(&config)
    }
    pub(super) fn dispatch(
        ctx: &Call,
        driver: Driver,
        method: &str,
        data: &[u8],
        fetch: Fetch,
    ) -> Result<Vec<u8>, DbError> {
        match method {
            "on_database" => {
                let (database,): (String,) = args(data)?;
                encode(&ctx.branch(driver.on_database(&database)))
            }
            "query" => {
                let (text,): (String,) = args(data)?;
                ctx.result(driver.query(&text, &ctx.token, fetch)?)
            }
            "apply_verified" => {
                let (steps,): (Vec<VerifiedStep>,) = args(data)?;
                encode(&driver.apply_verified(&steps, &ctx.token))
            }
            "databases" => encode(&driver.databases()?),
            "catalog" => encode(&driver.catalog()?),
            "catalog_cancellable" => encode(&driver.catalog_cancellable(&ctx.token)?),
            "routines" => encode(&driver.routines()?),
            "sizes" => encode(&driver.sizes()?),
            "sizes_cancellable" => encode(&driver.sizes_cancellable(&ctx.token)?),
            "structure" => {
                let (schema, relation): (String, String) = args(data)?;
                encode(&driver.structure(&schema, &relation)?)
            }
            "structure_cancellable" => {
                let (schema, relation): (String, String) = args(data)?;
                encode(&driver.structure_cancellable(&schema, &relation, &ctx.token)?)
            }
            "ddl" => {
                let (schema, relation): (String, String) = args(data)?;
                encode(&driver.ddl(&schema, &relation)?)
            }
            _ => Err(protocol()),
        }
    }
    pub(super) fn interrupt(driver: &Driver, token: &CancelToken) -> Result<(), DbError> {
        token.ask();
        driver.cancel(token)
    }
}
#[cfg(feature = "native-mongodb")]
use mongo_worker::{Driver, ID, dispatch, interrupt, open};
#[cfg(feature = "native-snowflake")]
mod snowflake_worker {
    use super::*;
    pub(super) const ID: &str = "snowflake";
    pub(super) type Driver = crate::db::snowflake::Connection;
    pub(super) fn open(data: &[u8]) -> Result<Driver, DbError> {
        Driver::open(&args(data)?)
    }
    pub(super) fn dispatch(
        ctx: &Call,
        driver: Driver,
        method: &str,
        data: &[u8],
        fetch: Fetch,
    ) -> Result<Vec<u8>, DbError> {
        match method {
            "on_database" => {
                let (database,): (String,) = args(data)?;
                encode(&ctx.branch(driver.on_database(&database)))
            }
            "databases" => encode(&driver.databases()?),
            "databases_cancellable" => encode(&driver.databases_cancellable(&ctx.token)?),
            "query_bound" => {
                let (schema, sql): (Option<String>, String) = args(data)?;
                ctx.result(driver.query_bound(schema.as_deref(), &sql, &ctx.token, fetch)?)
            }
            "generated" => {
                let (sql,): (String,) = args(data)?;
                ctx.result(driver.generated(&sql, &ctx.token, fetch)?)
            }
            "catalog" => encode(&driver.catalog()?),
            "catalog_cancellable" => encode(&driver.catalog_cancellable(&ctx.token)?),
            "routines" => encode(&driver.routines()?),
            "routines_cancellable" => encode(&driver.routines_cancellable(&ctx.token)?),
            "sequences" => encode(&driver.sequences()?),
            "sequences_cancellable" => encode(&driver.sequences_cancellable(&ctx.token)?),
            "structure" => {
                let (schema, relation): (String, String) = args(data)?;
                encode(&driver.structure(&schema, &relation)?)
            }
            "structure_cancellable" => {
                let (schema, relation): (String, String) = args(data)?;
                encode(&driver.structure_cancellable(&schema, &relation, &ctx.token)?)
            }
            "schema_graph" => {
                let (schemas,): (Vec<String>,) = args(data)?;
                encode(&driver.schema_graph(&schemas)?)
            }
            "ddl" => {
                let (schema, relation, kind): (String, String, RelationKind) = args(data)?;
                encode(&driver.ddl(&schema, &relation, kind)?)
            }
            "ddl_cancellable" => {
                let (schema, relation, kind): (String, String, RelationKind) = args(data)?;
                encode(&driver.ddl_cancellable(&schema, &relation, kind, &ctx.token)?)
            }
            "sequence_ddl" => {
                let (schema, name): (String, String) = args(data)?;
                encode(&driver.sequence_ddl(&schema, &name)?)
            }
            _ => Err(protocol()),
        }
    }
    pub(super) fn interrupt(driver: &Driver, token: &CancelToken) -> Result<(), DbError> {
        token.ask();
        driver.cancel(token)
    }
}
#[cfg(feature = "native-snowflake")]
use snowflake_worker::{Driver, ID, dispatch, interrupt, open};
#[cfg(feature = "native-clickhouse")]
mod clickhouse_worker {
    use super::*;
    pub(super) const ID: &str = "clickhouse";
    pub(super) type Driver = crate::db::clickhouse::Connection;
    pub(super) fn open(data: &[u8]) -> Result<Driver, DbError> {
        let (mut config, secrets, addr): (ServerConfig, Secrets, Option<std::net::SocketAddr>) =
            args(data)?;
        secrets.apply(&mut config);
        Driver::open_forwarded(&config, addr)
    }
    pub(super) fn dispatch(
        ctx: &Call,
        driver: Driver,
        method: &str,
        data: &[u8],
        fetch: Fetch,
    ) -> Result<Vec<u8>, DbError> {
        match method {
            "query" => {
                let (sql,): (String,) = args(data)?;
                ctx.result(driver.query(&sql, &ctx.token, fetch)?)
            }
            "query_bound" => {
                let (sql,): (String,) = args(data)?;
                ctx.result(driver.query_bound(&sql, &ctx.token, fetch)?)
            }
            "generated" => {
                let (sql,): (String,) = args(data)?;
                ctx.result(driver.generated(&sql, &ctx.token, fetch)?)
            }
            "query_alongside" => {
                let (sql, read_only): (String, bool) = args(data)?;
                ctx.result(driver.query_alongside(&sql, &ctx.token, fetch, read_only)?)
            }
            "apart" => encode(&ctx.branch(driver.apart())),
            "on_database" => {
                let (database,): (String,) = args(data)?;
                encode(&ctx.branch(driver.on_database(&database)?))
            }
            "catalog" => {
                let (shown,): (Shown,) = args(data)?;
                encode(&driver.catalog(&shown)?)
            }
            "catalog_cancellable" => {
                let (shown,): (Shown,) = args(data)?;
                encode(&driver.catalog_cancellable(&shown, &ctx.token)?)
            }
            "databases" => encode(&driver.databases()?),
            "databases_cancellable" => encode(&driver.databases_cancellable(&ctx.token)?),
            "catalog_databases" => encode(&driver.catalog_databases()?),
            "structure" => {
                let (schema, relation): (String, String) = args(data)?;
                encode(&driver.structure(&schema, &relation)?)
            }
            "structure_cancellable" => {
                let (schema, relation): (String, String) = args(data)?;
                encode(&driver.structure_cancellable(&schema, &relation, &ctx.token)?)
            }
            "ddl" => {
                let (schema, relation, kind): (String, String, RelationKind) = args(data)?;
                encode(&driver.ddl(&schema, &relation, kind)?)
            }
            "ddl_cancellable" => {
                let (schema, relation, kind): (String, String, RelationKind) = args(data)?;
                encode(&driver.ddl_cancellable(&schema, &relation, kind, &ctx.token)?)
            }
            "set_read_only" => {
                let (read_only,): (bool,) = args(data)?;
                encode(&driver.set_read_only(read_only)?)
            }
            _ => Err(protocol()),
        }
    }
    pub(super) fn interrupt(driver: &Driver, token: &CancelToken) -> Result<(), DbError> {
        token.ask();
        driver.cancel(token)
    }
}
#[cfg(feature = "native-clickhouse")]
use clickhouse_worker::{Driver, ID, dispatch, interrupt, open};
