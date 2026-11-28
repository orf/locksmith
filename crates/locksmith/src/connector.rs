use anyhow::Context;
use std::future::Future;
use std::pin::Pin;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_postgres::tls::NoTlsStream;
use tokio_postgres::{Client, Connection};

/// Marker trait for bidirectional async byte streams usable by `tokio-postgres`.
pub trait PgStream: AsyncRead + AsyncWrite + Unpin + 'static {}
impl<T: AsyncRead + AsyncWrite + Unpin + 'static> PgStream for T {}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;
pub type PgConnectionPair<S> = (Client, Connection<S, NoTlsStream>);

/// Creates fresh PostgreSQL connections for [`crate::QueryOracle`].
///
/// On native targets [`TcpConnector`] connects via a standard Postgres DSN.
/// On `wasm32`, callers implement this trait to open connections over custom
/// byte streams (such as `unkernel`'s vsock TCP bridge) using
/// [`tokio_postgres::Config::connect_raw`].
pub trait PgConnector {
    type Stream: PgStream;

    /// Open a new authenticated PostgreSQL connection.
    fn connect(&self) -> BoxFuture<'_, anyhow::Result<PgConnectionPair<Self::Stream>>>;

    /// Best-effort cancellation of an in-flight query on `client`.
    fn cancel(&self, _client: &Client) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// Drive a `tokio_postgres::Connection` concurrently alongside a single client
/// operation without requiring `tokio::spawn`.
pub(crate) async fn drive<S, F, T>(
    connection: &mut Connection<S, NoTlsStream>,
    fut: F,
    context: &'static str,
) -> anyhow::Result<T>
where
    S: PgStream,
    F: Future<Output = Result<T, tokio_postgres::Error>>,
{
    tokio::select! {
        res = fut => res.context(context),
        conn_res = connection => match conn_res {
            Ok(()) => anyhow::bail!("Connection unexpectedly closed: {context}"),
            Err(e) => Err(e).context(format!("Connection error: {context}")),
        },
    }
}

/// Default native connector that opens TCP/Unix connections from a DSN string.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone)]
pub struct TcpConnector {
    dsn: String,
}

#[cfg(not(target_arch = "wasm32"))]
impl TcpConnector {
    pub fn new(dsn: impl ToString) -> Self {
        Self {
            dsn: dsn.to_string(),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl PgConnector for TcpConnector {
    type Stream = tokio_postgres::Socket;

    fn connect(&self) -> BoxFuture<'_, anyhow::Result<PgConnectionPair<Self::Stream>>> {
        Box::pin(async move {
            tokio_postgres::connect(&self.dsn, tokio_postgres::NoTls)
                .await
                .context("Creating connection")
        })
    }

    fn cancel(&self, client: &Client) -> BoxFuture<'_, ()> {
        let token = client.cancel_token();
        Box::pin(async move {
            token.cancel_query(tokio_postgres::NoTls).await.ok();
        })
    }
}
