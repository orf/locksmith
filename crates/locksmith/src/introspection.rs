use crate::connector::{PgConnector, PgStream, drive};
use crate::objects::DBObject;
use crate::{ColumnObject, IndexObject, TableObject};
use std::collections::{HashMap, HashSet};
use tokio_postgres::tls::NoTlsStream;
use tokio_postgres::{Client, Connection};

/// An [Introspector] provides various introspection functions for a given Postgres database.
/// Namely, it provides methods to list objects via [Introspector::list_objects], and to list
/// file nodes for objects via [Introspector::list_object_file_nodes].
pub struct Introspector<S: PgStream> {
    client: Client,
    connection: Connection<S, NoTlsStream>,
}

impl<S: PgStream> Introspector<S> {
    /// Construct a new [Introspector] using the given [`PgConnector`].
    pub async fn connect<C>(connector: &C) -> anyhow::Result<Self>
    where
        C: PgConnector<Stream = S>,
    {
        let (client, mut connection) = connector.connect().await?;
        drive(
            &mut connection,
            client.simple_query("SELECT 1"),
            "Pinging postgres",
        )
        .await?;
        Ok(Self { client, connection })
    }

    /// ## List all objects in the database
    /// This returns the set of all tables, columns and indexes in the database.
    pub async fn list_objects(&mut self) -> anyhow::Result<HashSet<DBObject>> {
        let tables = self.list_tables().await?.into_iter().map(DBObject::from);
        let columns = self.list_columns().await?.into_iter().map(DBObject::from);
        let indexes = self.list_indexes().await?.into_iter().map(DBObject::from);
        Ok(tables.chain(columns).chain(indexes).collect())
    }

    /// List the file nodes of all objects in the database.
    ///
    /// A file node is a unique identifier for a table's underlying storage file, which
    /// is guaranteed to change if the table is rewritten (even if the table is empty).
    /// This uses the [pg_relation_filenode](https://pgpedia.info/p/pg_relation_filenode.html)
    /// function to get the file node for each table.
    ///
    /// **Note**: Currently this only lists table file nodes, and not indexes or other objects.
    pub async fn list_object_file_nodes(&mut self) -> anyhow::Result<HashMap<DBObject, i32>> {
        const SQL: &str = r#"
            SELECT table_name::text, pg_relation_filenode(table_name::text)::int
            FROM information_schema.tables
            WHERE table_schema = "current_schema"()
              AND table_catalog = current_database()
            ORDER BY table_name;
        "#;
        let rows = drive(
            &mut self.connection,
            self.client.query(SQL, &[]),
            "Query error while listing table file nodes",
        )
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let table = DBObject::Table(TableObject { name: r.get(0) });
                let file_node: i32 = r.get(1);
                (table, file_node)
            })
            .collect())
    }

    /// ## List all tables in the database.
    /// This uses the [information_schema.tables](https://www.postgresql.org/docs/current/infoschema-tables.html)
    /// view to retrieve tables in the current schema.
    pub async fn list_tables(&mut self) -> anyhow::Result<Vec<TableObject>> {
        const SQL: &str = r#"
            SELECT table_name::text
            FROM information_schema.tables
            WHERE table_schema = "current_schema"()
              AND table_catalog = current_database()
            ORDER BY table_name;
        "#;
        let rows = drive(
            &mut self.connection,
            self.client.query(SQL, &[]),
            "Query error while listing tables",
        )
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| TableObject { name: r.get(0) })
            .collect())
    }

    /// ## List columns in the database
    /// This uses the [information_schema.columns](https://www.postgresql.org/docs/current/infoschema-columns.html)
    /// view to retrieve columns in the current schema.
    pub async fn list_columns(&mut self) -> anyhow::Result<Vec<ColumnObject>> {
        const SQL: &str = r#"
            SELECT table_name::text, column_name::text, data_type::text
            FROM information_schema.columns
            WHERE table_schema = "current_schema"()
              AND table_catalog = current_database()
            ORDER BY table_name, column_name;
        "#;
        let rows = drive(
            &mut self.connection,
            self.client.query(SQL, &[]),
            "Query error while listing columns",
        )
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| ColumnObject {
                table: TableObject { name: r.get(0) },
                name: r.get(1),
                data_type: r.get(2),
            })
            .collect())
    }

    /// ## List indexes in the database
    /// This uses the [pg_stat_all_indexes](https://pgpedia.info/p/pg_stat_all_indexes.html) view
    /// to retrieve indexes in the current schema.
    pub async fn list_indexes(&mut self) -> anyhow::Result<Vec<IndexObject>> {
        const SQL: &str = r#"
            SELECT relname::text, indexrelname::text
            FROM pg_stat_all_indexes
            WHERE schemaname = "current_schema"()
            ORDER BY 1, 2;
        "#;
        let rows = drive(
            &mut self.connection,
            self.client.query(SQL, &[]),
            "Query error while listing indexes",
        )
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| IndexObject {
                table: TableObject { name: r.get(0) },
                name: r.get(1),
            })
            .collect())
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::TcpConnector;
    use crate::tests::start_test_postgres;

    use tracing_test::traced_test;

    #[traced_test]
    #[tokio::test]
    async fn test_list_tables() {
        let (_container, dsn) = start_test_postgres().await;
        let connector = TcpConnector::new(&dsn);
        let mut target = Introspector::connect(&connector).await.unwrap();
        let tables = target.list_tables().await.unwrap();
        assert_eq!(tables, vec!["customers".into(), "orders".into()]);
    }

    #[traced_test]
    #[tokio::test]
    async fn test_list_columns() {
        let (_container, dsn) = start_test_postgres().await;
        let connector = TcpConnector::new(&dsn);
        let mut target = Introspector::connect(&connector).await.unwrap();
        let columns = target.list_columns().await.unwrap();
        assert_eq!(
            columns,
            vec![
                ColumnObject {
                    table: "customers".into(),
                    name: "id".to_string(),
                    data_type: "integer".to_string()
                },
                ColumnObject {
                    table: "customers".into(),
                    name: "name".to_string(),
                    data_type: "text".to_string()
                },
                ColumnObject {
                    table: "orders".into(),
                    name: "customer_id".to_string(),
                    data_type: "integer".to_string()
                },
                ColumnObject {
                    table: "orders".into(),
                    name: "id".to_string(),
                    data_type: "integer".to_string()
                },
                ColumnObject {
                    table: "orders".into(),
                    name: "price".to_string(),
                    data_type: "numeric".to_string()
                }
            ]
        );
    }

    #[traced_test]
    #[tokio::test]
    async fn test_list_indexes() {
        let (_container, dsn) = start_test_postgres().await;
        let connector = TcpConnector::new(&dsn);
        let mut target = Introspector::connect(&connector).await.unwrap();

        let indexes = target.list_indexes().await.unwrap();
        assert_eq!(
            indexes,
            vec![
                IndexObject {
                    table: "customers".into(),
                    name: "customers_pkey".to_string()
                },
                IndexObject {
                    table: "orders".into(),
                    name: "orders_pkey".to_string()
                },
                IndexObject {
                    table: "orders".into(),
                    name: "orders_price_idx".to_string()
                }
            ]
        )
    }
}
