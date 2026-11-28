use crate::ConnectionID;
use crate::connector::{PgConnector, PgStream, drive};
use crate::objects::{Lock, TableLock, TableObject};
use anyhow::Context;
use tokio_postgres::tls::NoTlsStream;
use tokio_postgres::{Client, Connection};
use tracing::trace;

/// A [Locker] manages Postgres table locks in a transaction.
/// It provides two methods: [Locker::lock_tables] and [Locker::list_connection_locks].
pub struct Locker<S: PgStream> {
    client: Client,
    connection: Connection<S, NoTlsStream>,
}

impl<S: PgStream> Locker<S> {
    /// Construct a new [Locker] using the given [`PgConnector`].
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
        drive(
            &mut connection,
            client.batch_execute("BEGIN;"),
            "Starting transaction",
        )
        .await?;
        Ok(Self { client, connection })
    }

    /// Lock a set of tables, by name, in the database with `ACCESS EXCLUSIVE MODE`.
    pub async fn lock_tables(
        &mut self,
        tables: impl IntoIterator<Item = &TableObject>,
    ) -> anyhow::Result<()> {
        for table in tables {
            trace!(?table, "Locking table");
            let escaped_name = table.name.replace('"', "\"\"");
            let lock_query = format!("LOCK TABLE \"{escaped_name}\" IN ACCESS EXCLUSIVE MODE;");
            drive(
                &mut self.connection,
                self.client.batch_execute(&lock_query),
                "Query error while locking table",
            )
            .await
            .with_context(|| format!("Query error while locking {table:?}"))?;
        }
        Ok(())
    }

    /// List the locks held by a given connection ID. This returns a list of [TableLock]s, which
    /// contain the table name and the lock mode.
    pub async fn list_connection_locks(
        &mut self,
        connection_id: ConnectionID,
    ) -> anyhow::Result<Vec<TableLock>> {
        const SQL: &str = r#"
            SELECT relation::regclass::text, mode::text
            FROM pg_locks l
            JOIN pg_class c ON l.relation = c.oid
            JOIN pg_namespace n ON c.relnamespace = n.oid
            WHERE l.pid = $1
              AND n.nspname = current_schema()
              AND c.relkind IN ('r', 'p')
              AND l.locktype = 'relation'
              AND l.mode IS NOT NULL
              AND database = (SELECT oid FROM pg_database WHERE datname = current_database());
        "#;
        let rows = drive(
            &mut self.connection,
            self.client.query(SQL, &[&connection_id.0]),
            "Query error while listing connection locks",
        )
        .await
        .with_context(|| {
            format!("Query error while listing connection locks for {connection_id:?}")
        })?;

        Ok(rows
            .into_iter()
            .map(|row| TableLock {
                table: TableObject { name: row.get(0) },
                lock: Lock::from(row.get::<_, String>(1)),
            })
            .collect())
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use crate::connector::drive;
    use crate::locker::Locker;
    use crate::tests::start_test_postgres;
    use crate::{ConnectionID, Lock, TableLock, TcpConnector};
    use tracing_test::traced_test;

    #[traced_test]
    #[tokio::test]
    async fn test_list_connection_locks() {
        let (_container, dsn) = start_test_postgres().await;
        let connector = TcpConnector::new(&dsn);
        let mut locker = Locker::connect(&connector).await.unwrap();
        let row = drive(
            &mut locker.connection,
            locker.client.query_one("SELECT pg_backend_pid()", &[]),
            "Retrieving backend PID",
        )
        .await
        .unwrap();
        let connection_id = ConnectionID(row.get(0));

        let orders_table = "orders".into();
        locker.lock_tables([&orders_table]).await.unwrap();
        let locks = locker.list_connection_locks(connection_id).await.unwrap();
        assert_eq!(
            locks,
            vec![TableLock {
                table: orders_table,
                lock: Lock::AccessExclusiveLock,
            }]
        )
    }
}
