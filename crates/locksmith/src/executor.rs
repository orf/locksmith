use crate::ConnectionID;
use crate::connector::{PgConnector, PgStream, drive};
use anyhow::{Context, bail};
use std::pin::pin;
use tokio_postgres::tls::NoTlsStream;
use tokio_postgres::{AsyncMessage, Client, Connection};
use tracing::{debug, trace};

/// A [StatementExecutor] is a client for executing statements on a Postgres database.
/// It provides a method, [StatementExecutor::check_statement_for_locks], which executes a statement
/// and returns true if the statement was blocked by a lock.
pub struct StatementExecutor<S: PgStream> {
    client: Client,
    connection: Connection<S, NoTlsStream>,
    connection_id: ConnectionID,
}

impl<S: PgStream> StatementExecutor<S> {
    /// Create a new [StatementExecutor] using the given [`PgConnector`].
    pub async fn connect<C>(connector: &C) -> anyhow::Result<Self>
    where
        C: PgConnector<Stream = S>,
    {
        let (client, mut connection) = connector.connect().await.context("Creating connection")?;

        let row = drive(
            &mut connection,
            client.query_one("SELECT pg_backend_pid()", &[]),
            "Query error while retrieving connection ID",
        )
        .await?;
        let connection_id = ConnectionID(row.get(0));

        // These statements are necessary to enable logging of lock waits. See
        // `detect_if_statement_blocks` for the implementation details.
        const SETUP_STATEMENTS: &str = r#"
            BEGIN;
            SET log_lock_waits=true;
            SET deadlock_timeout='1ms';
            SET client_min_messages='log';
        "#;
        drive(
            &mut connection,
            client.batch_execute(SETUP_STATEMENTS),
            "Query error while executing setup statement",
        )
        .await?;

        Ok(Self {
            client,
            connection,
            connection_id,
        })
    }

    /// Attempt to terminate the backend connection. This is best-effort.
    pub async fn attempt_termination<C: PgConnector>(&self, connector: &C) {
        connector.cancel(&self.client).await;
    }

    /// Get the connection ID for this [StatementExecutor].
    pub fn connection_id(&self) -> ConnectionID {
        self.connection_id
    }

    /// Check whether executing the statement (and committing) is blocked by a lock.
    ///
    /// Postgres takes some locks when `COMMIT`ing a transaction, so this method will also attempt
    /// to commit the transaction after executing the statement.
    ///
    /// If this method returns `true`, the connection and transaction will still be open and
    /// blocked until the [StatementExecutor] is dropped. This allows the caller to inspect
    /// the locks taken by the statement via another connection.
    #[tracing::instrument(skip(self, statement))]
    pub async fn check_statement_for_locks(&mut self, statement: &str) -> anyhow::Result<bool> {
        for to_execute in [statement, "COMMIT;"] {
            let is_blocked = self.detect_if_statement_blocks(to_execute).await?;
            if is_blocked {
                return Ok(true);
            }
        }
        debug!("Statement succeeded");
        Ok(false)
    }

    /// Detect if a statement is blocked by a lock.
    ///
    /// The implementation of this method relies on a Postgres server feature called
    /// [log_lock_waits](https://pgpedia.info/l/log_lock_waits.html).
    /// In [StatementExecutor::connect] we enable this option for our transaction, which causes the
    /// server to send us a NOTICE message if the statement is blocked by a lock.
    /// Server messages are delivered asynchronously to the [Connection], so we poll both the
    /// [Connection] and the [Client] in parallel to drive the query and receive messages.
    ///
    /// If the server delivers us a NOTICE message that the statement is blocked, we stop polling
    /// and return `true`. In this state the connection is still open and the transaction is still
    /// intact.
    ///
    /// When the [StatementExecutor] is dropped the connection will be closed and the transaction
    /// will be aborted.
    #[tracing::instrument(skip(self, statement))]
    async fn detect_if_statement_blocks(&mut self, statement: &str) -> anyhow::Result<bool> {
        let mut poll_message_future = std::future::poll_fn(|cx| self.connection.poll_message(cx));
        let mut execute_future = pin!(self.client.batch_execute(statement));

        // Drive both the query future and the message future in parallel.
        loop {
            tokio::select! {
                res = &mut execute_future => {
                    res.context("Failed to execute statement")?;
                    debug!("Statement executed successfully");
                    return Ok(false)
                },
                async_message = &mut poll_message_future => {
                    match async_message {
                        None => {
                            bail!("Connection unexpectedly finished: executing statement")
                        }
                        Some(msg) => {
                            let async_message = msg.context("Reading message from server")?;
                            trace!(?async_message, "Received message");

                            if let AsyncMessage::Notice(msg) = async_message {
                                // Postgres doesn't provide a structured code for notice messages,
                                // so the best we can do is check the message text.
                                let message = msg.message();
                                if message.contains("still waiting for") {
                                    debug!("Statement blocked");
                                    return Ok(true)
                                }
                            }
                        }
                    }
                }
            };
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use crate::TcpConnector;
    use crate::executor::StatementExecutor;
    use crate::tests::{lock_tables, start_test_postgres, table_exists};
    use tracing_test::traced_test;

    #[traced_test]
    #[tokio::test]
    async fn test_get_connection_id() {
        let (_container, dsn) = start_test_postgres().await;
        let connector = TcpConnector::new(&dsn);
        let executor = StatementExecutor::connect(&connector).await.unwrap();
        assert!(executor.connection_id.0 > 0)
    }

    #[traced_test]
    #[tokio::test]
    async fn test_check_statement_does_not_commit_if_blocked() {
        let (_container, dsn) = start_test_postgres().await;
        let connector = TcpConnector::new(&dsn);
        let mut executor = StatementExecutor::connect(&connector).await.unwrap();
        let _locker = lock_tables(&dsn, ["orders"]).await;
        let is_blocked = executor
            .check_statement_for_locks("drop table orders;")
            .await
            .unwrap();
        assert!(is_blocked);
        assert!(table_exists(&dsn, "orders").await);
    }

    #[traced_test]
    #[tokio::test]
    async fn test_check_statement_commits() {
        let (_container, dsn) = start_test_postgres().await;
        let connector = TcpConnector::new(&dsn);
        let mut executor = StatementExecutor::connect(&connector).await.unwrap();
        let is_blocked = executor
            .check_statement_for_locks("drop table orders;")
            .await
            .unwrap();
        assert!(!is_blocked);
        assert!(!table_exists(&dsn, "orders").await);
    }

    #[traced_test]
    #[tokio::test]
    async fn test_check_statement_with_invalid_sql() {
        let (_container, dsn) = start_test_postgres().await;
        let connector = TcpConnector::new(&dsn);
        let mut executor = StatementExecutor::connect(&connector).await.unwrap();
        assert!(executor.check_statement_for_locks("foobar").await.is_err());
    }

    #[traced_test]
    #[tokio::test]
    async fn test_is_statement_blocked() {
        let (_container, dsn) = start_test_postgres().await;
        let connector = TcpConnector::new(&dsn);

        assert!(
            !StatementExecutor::connect(&connector)
                .await
                .unwrap()
                .detect_if_statement_blocks("select * from customers")
                .await
                .unwrap()
        );

        let _locker = lock_tables(&dsn, ["customers"]).await;

        assert!(
            StatementExecutor::connect(&connector)
                .await
                .unwrap()
                .detect_if_statement_blocks("select * from customers")
                .await
                .unwrap()
        );
        drop(_locker)
    }
}
