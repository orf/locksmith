use crate::connector::PgConnector;
#[cfg(not(target_arch = "wasm32"))]
use crate::connector::TcpConnector;
use crate::executor::StatementExecutor;
use crate::introspection::Introspector;
use crate::locker::Locker;
use crate::{DBObject, TableLock};
use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use tracing::{debug, info};

/// [InspectedStatement] is a struct that contains the side effects of inspecting a SQL statement.
/// It includes the objects that were added, removed, locked, and rewritten by the statement.
#[derive(Debug, Clone, Eq, PartialEq, Default, Serialize, Deserialize)]
pub struct InspectedStatement {
    pub added_objects: HashSet<DBObject>,
    pub removed_objects: HashSet<DBObject>,
    pub locks: HashSet<TableLock>,
    pub rewrites: HashSet<DBObject>,
}

#[cfg(not(target_arch = "wasm32"))]
pub struct QueryOracle<C = TcpConnector> {
    connector: C,
}

#[cfg(target_arch = "wasm32")]
pub struct QueryOracle<C> {
    connector: C,
}

#[cfg(not(target_arch = "wasm32"))]
impl QueryOracle<TcpConnector> {
    pub fn new(dsn: impl ToString) -> Self {
        Self {
            connector: TcpConnector::new(dsn),
        }
    }
}

impl<C: PgConnector> QueryOracle<C> {
    /// Create a [`QueryOracle`] backed by a custom [`PgConnector`] (for example,
    /// an in-browser `unkernel` vsock bridge on `wasm32`).
    pub fn with_connector(connector: C) -> Self {
        Self { connector }
    }

    /// Inspect a statement and return an [InspectedStatement], containing a summary of the
    /// side effects of the statement.
    ///
    /// See module documentation for details on the controlled lock-conflict algorithm.
    pub async fn inspect_statement(
        &mut self,
        statement: &str,
    ) -> anyhow::Result<InspectedStatement> {
        let mut all_detected_locks: HashSet<TableLock> = HashSet::new();

        // Create an inspector, and list the initial objects in the database.
        let mut introspector = Introspector::connect(&self.connector)
            .await
            .context("Creating introspector")?;
        let initial_objects = introspector
            .list_objects()
            .await
            .context("Listing initial objects")?;
        let initial_table_file_nodes = introspector
            .list_object_file_nodes()
            .await
            .context("Listing object file nodes")?;

        // Retrieve the set of initial tables
        let all_tables: HashSet<_> = initial_objects
            .iter()
            .filter_map(|obj| match obj {
                DBObject::Table(table) => Some(table),
                _ => None,
            })
            .collect();

        // This implements the main loop of the algorithm.
        // Here we repeatedly lock tables and execute the statement until it is no longer blocked.
        loop {
            // Create a set of tables to lock that we have not yet observed requiring a lock.
            let known_locked_table: HashSet<_> =
                all_detected_locks.iter().map(|t| &t.table).collect();
            let tables_to_lock = all_tables.difference(&known_locked_table);

            // Create a new "locker" connection and lock those tables
            let mut locker = Locker::connect(&self.connector)
                .await
                .context("Creating locker")?;
            locker
                .lock_tables(tables_to_lock.into_iter().copied())
                .await?;

            // Create a statement executor and retrieve its connection ID
            let mut executor = StatementExecutor::connect(&self.connector)
                .await
                .context("Creating executor")?;
            let connection_id = executor.connection_id();
            debug!("Executor created with connection ID {connection_id:?}");

            // Execute the statement, returning true if the statement has been blocked by
            // a lock taken by the locker connection.
            // If the statement successfully executed without any blocking, we can break the loop
            let is_blocked = executor.check_statement_for_locks(statement).await?;
            if !is_blocked {
                info!("Statement executed successfully");
                break;
            }

            // List all locks that are taken by the executor connection and add them to our
            // set of seen locks.
            let new_locks: Vec<_> = locker
                .list_connection_locks(connection_id)
                .await
                .context("Listing connection locks")?;
            debug!(?new_locks, "Detected {} new locks", new_locks.len());
            all_detected_locks.extend(new_locks);

            // Attempt to terminate the executor connection. Not required, but prevents some
            // spurious issues with Postgres 13 and connection limits.
            executor.attempt_termination(&self.connector).await;
        }

        // Take a snapshot of the objects in the database after the statement has executed
        let new_objects: HashSet<_> = introspector
            .list_objects()
            .await
            .context("Listing new objects")?;

        let added_objects: HashSet<_> = new_objects.difference(&initial_objects).cloned().collect();
        let removed_objects: HashSet<_> =
            initial_objects.difference(&new_objects).cloned().collect();

        // Detect any tables that have been rewritten. A rewritten table will always have a
        // different file node than the original table.
        let new_table_file_nodes = introspector
            .list_object_file_nodes()
            .await
            .context("Listing new table file nodes")?;

        let rewrites: HashSet<_> = new_table_file_nodes
            .into_iter()
            .filter_map(|(table, node)| match initial_table_file_nodes.get(&table) {
                Some(initial_node) if initial_node != &node => Some(table),
                _ => None,
            })
            .collect();

        Ok(InspectedStatement {
            added_objects,
            removed_objects,
            locks: all_detected_locks,
            rewrites,
        })
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use crate::tests::start_test_postgres;

    use crate::InspectedStatement;
    use crate::oracle::QueryOracle;

    use tracing_test::traced_test;

    #[traced_test]
    #[tokio::test]
    async fn test_simple_inspect_statement() {
        let (_container, dsn) = start_test_postgres().await;
        let mut oracle = QueryOracle::new(&dsn);
        let result = oracle.inspect_statement("select 1;").await.unwrap();
        assert_eq!(result, InspectedStatement::default())
    }
}
