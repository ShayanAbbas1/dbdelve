#[cfg(feature = "native-databricks")]
mod databricks_worker {
    use super::*;
    pub(super) const ID: &str = "databricks";
    pub(super) type Driver = crate::db::databricks::Connection;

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
            "query_bound" => {
                let (schema, sql): (Option<String>, String) = args(data)?;
                ctx.result(driver.query_bound(schema.as_deref(), &sql, &ctx.token, fetch)?)
            }
            "generated" => {
                let (sql,): (String,) = args(data)?;
                ctx.result(driver.generated(&sql, &ctx.token, fetch)?)
            }
            "catalog_cancellable" => encode(&driver.catalog_cancellable(&ctx.token)?),
            "structure_cancellable" => {
                let (schema, relation): (String, String) = args(data)?;
                encode(&driver.structure_cancellable(&schema, &relation, &ctx.token)?)
            }
            "import_structure" => {
                let (schema, relation): (String, String) = args(data)?;
                encode(&driver.import_structure(&schema, &relation)?)
            }
            "schema_graph" => {
                let (schemas,): (Vec<String>,) = args(data)?;
                encode(&driver.schema_graph(&schemas, &ctx.token)?)
            }
            _ => Err(protocol()),
        }
    }

    pub(super) fn interrupt(driver: &Driver, token: &CancelToken) -> Result<(), DbError> {
        driver.cancel(token)
    }
}
#[cfg(feature = "native-databricks")]
use databricks_worker::{Driver, ID, dispatch, interrupt, open};
