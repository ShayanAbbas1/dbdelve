#[cfg(not(feature = "native-databricks"))]
#[derive(Clone)]
pub struct Databricks {
    session: Session,
    // A schema selection is local. Capture it once per user statement,
    // leaving generated reads and reviewed Delta writes fully qualified.
    schema: Arc<Mutex<Option<String>>>,
}

#[cfg(not(feature = "native-databricks"))]
impl Databricks {
    pub(in crate::db) fn is_lost(&self) -> bool {
        self.session.is_lost()
    }

    pub fn open(config: &DatabricksConfig) -> Result<Self, DbError> {
        config.validate_target()?;
        Ok(Self {
            session: Session::open("databricks", config)?,
            schema: Arc::new(Mutex::new(config.schema.clone())),
        })
    }

    pub fn set_schema(&self, schema: Option<&str>) {
        *self.schema.lock().unwrap_or_else(PoisonError::into_inner) = schema.map(str::to_owned);
    }

    pub fn query_with(
        &self,
        sql: &str,
        cancel: &CancelToken,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        let schema = self
            .schema
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        self.query_bound(schema.as_deref(), sql, cancel, fetch)
    }

    pub fn query_bound(
        &self,
        schema: Option<&str>,
        sql: &str,
        cancel: &CancelToken,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        self.session
            .query("query_bound", (schema, sql), Some(cancel), fetch)
    }

    pub fn generated(
        &self,
        sql: &str,
        cancel: &CancelToken,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        self.session.query("generated", (sql,), Some(cancel), fetch)
    }

    pub fn cancel(&self, cancel: &CancelToken) -> Result<(), DbError> {
        self.session.cancel(Some(cancel))
    }

    pub fn catalog_cancellable(&self, cancel: &CancelToken) -> Result<Catalog, DbError> {
        self.session
            .call("catalog_cancellable", (), Some(cancel), None)
    }

    pub fn structure_cancellable(
        &self,
        schema: &str,
        relation: &str,
        cancel: &CancelToken,
    ) -> Result<Structure, DbError> {
        self.session.call(
            "structure_cancellable",
            (schema, relation),
            Some(cancel),
            None,
        )
    }

    pub fn import_structure(&self, schema: &str, relation: &str) -> Result<Structure, DbError> {
        self.session
            .call("import_structure", (schema, relation), None, None)
    }

    pub(in crate::db) fn schema_graph(
        &self,
        schemas: &[String],
        cancel: &CancelToken,
    ) -> Result<SchemaGraph, DbError> {
        self.session
            .call("schema_graph", (schemas,), Some(cancel), None)
    }
}
