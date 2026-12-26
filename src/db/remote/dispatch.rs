#[cfg(feature = "native-turso")]
mod turso_worker {
    use super::*;
    pub(super) const ID: &str = "turso";
    pub(super) type Driver = crate::db::turso::Connection;
    pub(super) fn open(data: &[u8]) -> Result<Driver, DbError> {
        let (path, timeout, ro): (String, u32, bool) = args(data)?;
        if ro {
            Driver::open_query_only(&path, timeout)
        } else {
            Driver::open(&path, timeout)
        }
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
            "with_startup" => {
                let (statements,): (Vec<String>,) = args(data)?;
                encode(&ctx.branch(driver.with_startup(statements)?))
            }
            "query" => {
                let (sql,): (String,) = args(data)?;
                ctx.result(driver.query(&sql, fetch)?)
            }
            "catalog" => encode(&driver.catalog()?),
            "routines" => encode(&driver.routines()?),
            "references" => {
                let (schema, relation): (String, String) = args(data)?;
                encode(&driver.references(&schema, &relation)?)
            }
            "structure" => {
                let (schema, relation): (String, String) = args(data)?;
                encode(&driver.structure(&schema, &relation)?)
            }
            "ddl" => {
                let (schema, relation): (String, String) = args(data)?;
                encode(&driver.ddl(&schema, &relation)?)
            }
            "schema_graph" => {
                let (schemas,): (Vec<String>,) = args(data)?;
                encode(&driver.schema_graph(&schemas)?)
            }
            _ => Err(protocol()),
        }
    }
    pub(super) fn interrupt(driver: &Driver, token: &CancelToken) -> Result<(), DbError> {
        token.ask();
        driver.cancel()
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
