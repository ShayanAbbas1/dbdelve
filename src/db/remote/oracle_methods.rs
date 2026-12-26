#[cfg(not(feature = "native-oracle"))]
#[derive(Clone)]
pub struct Oracle(Session);

#[cfg(not(feature = "native-oracle"))]
impl Oracle {
    pub fn open(server: &ServerConfig) -> Result<Self, DbError> {
        oracle::validate(server)?;
        Session::server("oracle", server, oracle::DEFAULT_PORT).map(Self)
    }

    pub fn alongside(&self) -> Result<Self, DbError> {
        self.0.branch("alongside", ()).map(Self)
    }

    pub fn retired(&self) -> bool {
        self.0.retired() || self.0.is_lost()
    }

    pub fn is_lost(&self) -> bool {
        self.retired() || self.0.simple("is_lost", ()).unwrap_or(true)
    }

    pub fn cancel(&self, cancel: &CancelToken) -> Result<(), DbError> {
        self.0.cancel(Some(cancel))
    }

    pub(in crate::db) fn rollback_import(
        &self,
        sql: &str,
        cancel: &CancelToken,
    ) -> Result<QueryResult, DbError> {
        self.0
            .query("rollback_import", (sql,), Some(cancel), Fetch::default())
    }

    pub fn query_with(
        &self,
        sql: &str,
        cancel: &CancelToken,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        self.0.query("query_with", (sql,), Some(cancel), fetch)
    }

    pub fn databases(&self, cancel: &CancelToken) -> Result<Databases, DbError> {
        self.0.call("databases", (), Some(cancel), None)
    }

    pub fn catalog(&self, cancel: &CancelToken) -> Result<Catalog, DbError> {
        self.0.call("catalog", (), Some(cancel), None)
    }

    pub fn routines(&self, cancel: &CancelToken) -> Result<Catalog, DbError> {
        self.0.call("routines", (), Some(cancel), None)
    }

    pub fn structure(
        &self,
        schema: &str,
        relation: &str,
        cancel: &CancelToken,
    ) -> Result<Structure, DbError> {
        self.0
            .call("structure", (schema, relation), Some(cancel), None)
    }

    pub fn schema_graph(
        &self,
        schemas: &[String],
        cancel: &CancelToken,
    ) -> Result<SchemaGraph, DbError> {
        self.0.call("schema_graph", (schemas,), Some(cancel), None)
    }

    pub fn ddl(
        &self,
        schema: &str,
        relation: &str,
        kind: RelationKind,
        cancel: &CancelToken,
    ) -> Result<String, DbError> {
        self.0
            .call("ddl", (schema, relation, kind), Some(cancel), None)
    }
}
