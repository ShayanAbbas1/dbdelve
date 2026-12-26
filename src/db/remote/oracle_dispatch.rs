#[cfg(feature = "native-oracle")]
mod oracle_worker {
    use super::*;

    pub(super) const ID: &str = "oracle";
    pub(super) type Driver = crate::db::oracle::Connection;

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
        let result = execute(ctx, &driver, method, data, fetch);
        // Deliver the session state before the terminal response, even on
        // failure. The host checks this without a round trip on the UI thread.
        if driver.retired() {
            write(ctx.id, RETIRED, &[]);
        }
        result
    }

    fn execute(
        ctx: &Call,
        driver: &Driver,
        method: &str,
        data: &[u8],
        fetch: Fetch,
    ) -> Result<Vec<u8>, DbError> {
        match method {
            "alongside" => encode(&ctx.branch(driver.alongside()?)),
            "is_lost" => encode(&driver.is_lost()),
            "query_with" => {
                let (sql,): (String,) = args(data)?;
                ctx.result(driver.query_with(&sql, &ctx.token, fetch)?)
            }
            "rollback_import" => {
                let (sql,): (String,) = args(data)?;
                ctx.result(driver.rollback_import(&sql, &ctx.token)?)
            }
            "databases" => encode(&driver.databases(&ctx.token)?),
            "catalog" => encode(&driver.catalog(&ctx.token)?),
            "routines" => encode(&driver.routines(&ctx.token)?),
            "structure" => {
                let (schema, relation): (String, String) = args(data)?;
                encode(&driver.structure(&schema, &relation, &ctx.token)?)
            }
            "schema_graph" => {
                let (schemas,): (Vec<String>,) = args(data)?;
                encode(&driver.schema_graph(&schemas, &ctx.token)?)
            }
            "ddl" => {
                let (schema, relation, kind): (String, String, RelationKind) = args(data)?;
                encode(&driver.ddl(&schema, &relation, kind, &ctx.token)?)
            }
            _ => Err(protocol()),
        }
    }

    pub(super) fn interrupt(driver: &Driver, token: &CancelToken) -> Result<(), DbError> {
        driver.cancel(token)
    }
}

#[cfg(feature = "native-oracle")]
use oracle_worker::{Driver, ID, dispatch, interrupt, open};
