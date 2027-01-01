//! Oracle ODBC cannot fetch MDSYS.SDO_GEOMETRY, even to discard it.
//! Describe the visible columns before sending a generated wildcard preview.
//! A failed fetch is too late: some drivers just report an empty result.

use super::{DbError, Engine, failure, sql};
use crate::db::Row;

pub(super) fn catalog(engine: Engine, sql: &str) -> Option<String> {
    sql.strip_prefix("SELECT * FROM ")?;
    if engine.spec().sql.backslash_escapes {
        return None;
    }
    let (read, _, quoted) = sql::table_read_quoted(engine, &sql::unpaged(sql)).ok()?;
    let [schema, relation] = read.table.as_slice() else {
        return None;
    };
    if quoted.table != [true, true] {
        return None;
    }
    // SQLColumns need not expose the owner of an object type. Hidden columns
    // (including invisible user columns) must stay out of a star expansion.
    let statement = format!(
        "SELECT COLUMN_NAME, DATA_TYPE_OWNER, DATA_TYPE, COUNT(*) OVER () FROM SYS.ALL_TAB_COLS \
         WHERE OWNER = {} AND TABLE_NAME = {} AND HIDDEN_COLUMN = 'NO' ORDER BY COLUMN_ID",
        engine.quote_literal(schema),
        engine.quote_literal(relation),
    );
    sql::is_generated_select(engine, &statement).then_some(statement)
}

pub(super) fn project(
    engine: Engine,
    sql: &str,
    columns: &[Row],
) -> Result<Option<String>, DbError> {
    let spatial =
        |column: &Row| column.get(1) == Some("MDSYS") && column.get(2) == Some("SDO_GEOMETRY");
    if !columns.iter().any(spatial) {
        return Ok(None);
    }
    let refused = || failure("Could not safely project the Oracle spatial preview.".into());
    // The fetch is uncapped. Also check the server's count before using
    // the list as a replacement for *, including in a copied result.
    if columns
        .iter()
        .any(|row| row.get(3).and_then(|n| n.trim().parse().ok()) != Some(columns.len()))
    {
        return Err(refused());
    }
    let rest = sql.strip_prefix("SELECT * FROM ").ok_or_else(refused)?;
    let item = |column: &Row| {
        let name = engine.quote_identifier(column.get(0)?);
        // A visible marker keeps the column in copies and exports without
        // passing an Oracle object to the driver or inventing a NULL.
        Some(if spatial(column) {
            format!(
                "CASE WHEN {name} IS NULL THEN NULL ELSE '[SDO_GEOMETRY unavailable]' END AS {name}"
            )
        } else {
            name
        })
    };
    let items = columns
        .iter()
        .map(item)
        .collect::<Option<Vec<_>>>()
        .ok_or_else(refused)?;
    let projected = format!("SELECT {} FROM {rest}", items.join(", "));
    if !sql::is_generated_select(engine, &sql::unpaged(&projected)) {
        return Err(refused());
    }
    Ok(Some(projected))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spatial_preview_returns_markers_in_place_and_preserves_the_page() {
        let engine = Engine::Generic;
        let sql = r#"SELECT * FROM "O'Neil"."Lots" WHERE "Id" > 2 ORDER BY "Id" DESC OFFSET 2 ROWS FETCH NEXT 2 ROWS ONLY"#;
        let columns = [
            Row::new([Some("Id"), None, Some("NUMBER"), Some("3")]).unwrap(),
            Row::new([
                Some("Shape"),
                Some("MDSYS"),
                Some("SDO_GEOMETRY"),
                Some("3"),
            ])
            .unwrap(),
            Row::new([Some("Lot name"), None, Some("VARCHAR2"), Some("3")]).unwrap(),
        ];
        assert!(project(engine, sql, &columns[..2]).is_err());
        let projected = project(engine, sql, &columns).unwrap().unwrap();
        assert_eq!(
            projected,
            r#"SELECT "Id", CASE WHEN "Shape" IS NULL THEN NULL ELSE '[SDO_GEOMETRY unavailable]' END AS "Shape", "Lot name" FROM "O'Neil"."Lots" WHERE "Id" > 2 ORDER BY "Id" DESC OFFSET 2 ROWS FETCH NEXT 2 ROWS ONLY"#
        );
        let metadata = catalog(engine, sql).unwrap();
        assert!(metadata.contains("OWNER = 'O''Neil' AND TABLE_NAME = 'Lots'"));
        assert!(metadata.contains("HIDDEN_COLUMN = 'NO' ORDER BY COLUMN_ID"));
    }

    #[test]
    fn a_generated_preview_of_a_spatial_only_table_keeps_the_column() {
        let engine = Engine::from_dbms_name("Oracle").unwrap_or(Engine::Generic);
        let columns =
            [Row::new([Some("P"), Some("MDSYS"), Some("SDO_GEOMETRY"), Some("1")]).unwrap()];
        for (limit, offset) in [(None, 0), (Some(1000), 0), (Some(1000), 1000)] {
            let sql = crate::explorer::preview_sql(engine, "GIS", "PLACES", "", limit, offset);
            let sql = sql::paged(engine, &sql, &[]).unwrap();
            assert!(catalog(engine, &sql).is_some());
            let projected = project(engine, &sql, &columns).unwrap().unwrap();
            assert!(projected.contains(r#"END AS "P""#));
            assert!(projected.ends_with(sql.strip_prefix("SELECT *").unwrap()));
            assert!(project(engine, &format!("{sql}; DELETE FROM t"), &columns).is_err());
        }
    }

    #[test]
    fn ordinary_previews_and_non_preview_reads_are_left_alone() {
        let engine = Engine::Generic;
        let sql = r#"SELECT * FROM "main"."places""here""#;
        assert!(
            catalog(engine, sql)
                .unwrap()
                .contains("TABLE_NAME = 'places\"here'")
        );
        let other = Row::new([Some("P"), Some("APP"), Some("SDO_GEOMETRY")]).unwrap();
        assert_eq!(project(engine, sql, &[other]).unwrap(), None);
        assert!(catalog(engine, r#"SELECT COUNT(*) FROM "main"."places""#).is_none());
        assert!(catalog(engine, r#"SELECT * FROM "main"."places"; DELETE FROM t"#).is_none());
    }
}
