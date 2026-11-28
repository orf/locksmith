//! Bridges `locksmith::QueryOracle` to PostgreSQL running inside an `unkernel`
//! Linux guest VM over vsock TCP (`vm.connect(5432)`), using lazy 9p Nix store
//! mounting and build-time pre-initialized `pgdata` snapshots.

use crate::nix::{
    LazyStoreStats, PostgresVersion, build_lazy_store_fs, load_pgdata_snapshot,
    save_fallback_pgdata, walk_closure,
};
use crate::unkernel::{GuestTcpStream, MemoryFs, Unkernel};
use anyhow::{Context, Result, bail};
use locksmith::tokio_postgres::{Client, Config, NoTls};
use locksmith::{BoxFuture, InspectedStatement, PgConnectionPair, PgConnector, QueryOracle};
use std::rc::Rc;

const PG_PORT: u16 = 5432;
const PG_USER: &str = "postgres";
const PG_DB: &str = "locksmith";

/// `locksmith::PgConnector` implementation that dials `127.0.0.1:5432` inside
/// the `unkernel` Linux guest over vsock and performs the Postgres v3 handshake
/// using `tokio_postgres::Config::connect_raw`.
#[derive(Clone)]
pub struct UnkernelPgConnector {
    vm: Unkernel,
    port: u16,
    user: String,
    dbname: String,
}

impl UnkernelPgConnector {
    pub fn new(
        vm: Unkernel,
        port: u16,
        user: impl Into<String>,
        dbname: impl Into<String>,
    ) -> Self {
        Self {
            vm,
            port,
            user: user.into(),
            dbname: dbname.into(),
        }
    }
}

impl PgConnector for UnkernelPgConnector {
    type Stream = GuestTcpStream;

    fn connect(&self) -> BoxFuture<'_, Result<PgConnectionPair<Self::Stream>>> {
        let vm = self.vm.clone();
        let port = self.port;
        let user = self.user.clone();
        let dbname = self.dbname.clone();
        Box::pin(async move {
            let stream = vm
                .connect(port)
                .await
                .context("Opening vsock TCP stream to Postgres in guest")?;
            let mut cfg = Config::new();
            cfg.user(&user).dbname(&dbname);
            cfg.connect_raw(stream, NoTls)
                .await
                .context("PostgreSQL handshake over unkernel vsock")
        })
    }

    fn cancel(&self, client: &Client) -> BoxFuture<'_, ()> {
        let token = client.cancel_token();
        let vm = self.vm.clone();
        let port = self.port;
        Box::pin(async move {
            if let Ok(stream) = vm.connect(port).await {
                let _ = token.cancel_query_raw(stream, NoTls).await;
            }
        })
    }
}

#[derive(Debug, Clone)]
pub enum BootStage {
    WalkingClosure {
        discovered: usize,
    },
    BootingKernel,
    RestoringPgData,
    InitDb,
    StartingPostgres,
    Ready {
        version_banner: String,
        prebuilt_pgdata: bool,
    },
}

/// Manages a running PostgreSQL cluster inside an `unkernel` guest VM.
#[derive(Clone)]
pub struct PostgresVm {
    pub version: PostgresVersion,
    vm: Unkernel,
    pg_bin: String,
}

impl PostgresVm {
    pub async fn boot<F, S, L>(
        version: PostgresVersion,
        mut on_stage: F,
        on_lazy_stats: S,
        mut on_log: L,
    ) -> Result<Self>
    where
        F: FnMut(BootStage),
        S: Fn(LazyStoreStats) + 'static,
        L: FnMut(String),
    {
        let t0 = now_ms();
        on_log(format!(
            "Walking Nix closure for {} ({}) from cache.nixos.org…",
            version.label, version.digest
        ));

        // 1. Walk only .narinfo metadata (~200 ms); NARs load lazily over 9p on first open.
        let closure = Rc::new(
            walk_closure(version.digest, |discovered| {
                on_stage(BootStage::WalkingClosure { discovered });
            })
            .await?,
        );
        let pg_bin = format!("{}/bin", closure.root_store_path);
        on_log(format!(
            "Indexed {} Nix store paths ({:.1} MB compressed / {:.1} MB unpacked) in {:.2}s — mounting lazily over 9p",
            closure.total_paths,
            closure.total_compressed_bytes as f64 / 1e6,
            closure.total_uncompressed_bytes as f64 / 1e6,
            (now_ms() - t0) / 1000.0
        ));

        // 2. Prepare lazy /nix/store mount and load build-time pre-initialized pgdata snapshot.
        let (lazy_store_fs, stats_cell) =
            build_lazy_store_fs(closure.clone(), on_lazy_stats).await?;
        let pgcache_fs = MemoryFs::new().await?;

        let t_pgdata = now_ms();
        let prebuilt = match load_pgdata_snapshot(&version).await {
            Ok(data) => data,
            Err(e) => {
                on_log(format!(
                    "Prebuilt pgdata unavailable ({e}); will fall back to initdb"
                ));
                None
            }
        };
        let has_pgdata_snapshot = if let Some((tar_bytes, comp_len)) = prebuilt {
            pgcache_fs.write_file("/pgdata.tar", &tar_bytes, 0o644)?;
            on_log(format!(
                "Loaded prebuilt pgdata ({:.2} MB zstd -> {:.1} MB tar) in {:.2}s — skipping initdb",
                comp_len as f64 / 1e6,
                tar_bytes.len() as f64 / 1e6,
                (now_ms() - t_pgdata) / 1000.0
            ));
            true
        } else {
            false
        };

        // 3. Boot unkernel Linux 7.x in a Web Worker.
        on_stage(BootStage::BootingKernel);
        let t_boot = now_ms();
        let vm = Unkernel::builder()
            .memory_mib(512)
            .worker(true)
            .mount_lazy_ro("/nix/store", lazy_store_fs)
            .mount_memory_rw("/mnt/pgcache", pgcache_fs.clone())
            .boot()
            .await?;
        on_log(format!(
            "Linux 7.x kernel booted in {:.2}s (Web Worker, lazy 9p /nix/store)",
            (now_ms() - t_boot) / 1000.0
        ));

        // 4. Restore prebuilt pgdata (or fall back to initdb).
        if has_pgdata_snapshot {
            on_stage(BootStage::RestoringPgData);
        } else {
            on_stage(BootStage::InitDb);
        }
        let t_init = now_ms();
        let init_script = include_str!("init_postgres.sh").replace("{{PG_BIN}}", &pg_bin);
        let init_res = vm.exec("/bin/sh", &["-c", &init_script]).await?;
        if init_res.exit_code != 0 {
            bail!(
                "init_postgres.sh failed (exit {}):\n{}\n{}",
                init_res.exit_code,
                init_res.stdout,
                init_res.stderr
            );
        }
        if has_pgdata_snapshot {
            on_log(format!(
                "Restored prebuilt pgdata cluster in {:.2}s (skipped initdb)",
                (now_ms() - t_init) / 1000.0
            ));
            let _ = pgcache_fs.rm_force("/pgdata.tar");
        } else {
            on_log(format!(
                "Fallback initdb finished in {:.2}s",
                (now_ms() - t_init) / 1000.0
            ));
            if pgcache_fs.exists("/pgdata.tar")
                && let Ok(tar_bytes) = pgcache_fs.read_file("/pgdata.tar")
            {
                let _ = pgcache_fs.rm_force("/pgdata.tar");
                let _ = save_fallback_pgdata(version.digest, &tar_bytes).await;
            }
        }

        // 5. Start PostgreSQL server.
        on_stage(BootStage::StartingPostgres);
        let t_start = now_ms();
        let start_cmd = format!(
            "su postgres -s /bin/sh -c '{pg_bin}/pg_ctl -D /tmp/pgdata -l /tmp/pg.log -w start'"
        );
        let start_res = vm.exec("/bin/sh", &["-c", &start_cmd]).await?;
        if start_res.exit_code != 0 {
            let pg_log = vm
                .exec("/bin/sh", &["-c", "cat /tmp/pg.log 2>/dev/null || true"])
                .await
                .map(|r| r.stdout)
                .unwrap_or_default();
            bail!(
                "pg_ctl start failed (exit {}):\n{}\n{}\n--- pg.log ---\n{}",
                start_res.exit_code,
                start_res.stdout,
                start_res.stderr,
                pg_log
            );
        }
        on_log(format!(
            "PostgreSQL started in {:.2}s",
            (now_ms() - t_start) / 1000.0
        ));

        let ver_cmd = format!("{pg_bin}/psql -h 127.0.0.1 -U postgres -tAc 'SELECT version();'");
        let ver_res = vm.exec("/bin/sh", &["-c", &ver_cmd]).await?;
        let version_banner = ver_res.stdout.trim().to_owned();

        let st = stats_cell.borrow().clone();
        on_log(format!(
            "Lazy 9p store loaded {}/{} paths ({:.1}/{:.1} MB compressed) — total boot {:.2}s",
            st.loaded_paths,
            st.total_paths,
            st.loaded_compressed_bytes as f64 / 1e6,
            st.total_compressed_bytes as f64 / 1e6,
            (now_ms() - t0) / 1000.0
        ));
        on_log(format!("Ready: {version_banner}"));
        on_stage(BootStage::Ready {
            version_banner: version_banner.clone(),
            prebuilt_pgdata: has_pgdata_snapshot,
        });

        Ok(Self {
            version,
            vm,
            pg_bin,
        })
    }

    async fn exec_psql(&self, db: &str, sql: &str) -> Result<String> {
        let psql = format!("{}/psql", self.pg_bin);
        let res = self
            .vm
            .exec_with_input(
                &psql,
                &[
                    "-h",
                    "127.0.0.1",
                    "-U",
                    PG_USER,
                    "-d",
                    db,
                    "-v",
                    "ON_ERROR_STOP=1",
                ],
                Some(sql),
            )
            .await?;
        if res.exit_code != 0 {
            let msg = if res.stderr.trim().is_empty() {
                res.stdout
            } else {
                res.stderr
            };
            bail!("{}", msg.trim());
        }
        Ok(res.stdout)
    }

    /// Recreate a fresh database, apply `schema_sql`, and run Locksmith's
    /// `QueryOracle::inspect_statement` natively in WASM over `vm.connect(5432)`.
    pub async fn inspect(
        &self,
        schema_sql: &str,
        statement_sql: &str,
    ) -> Result<(InspectedStatement, f64)> {
        let t0 = now_ms();

        let reset_sql = format!(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '{PG_DB}' AND pid <> pg_backend_pid();\n\
             DROP DATABASE IF EXISTS {PG_DB};\n\
             CREATE DATABASE {PG_DB};\n"
        );
        self.exec_psql("postgres", &reset_sql)
            .await
            .context("Resetting temporary database")?;

        if !schema_sql.trim().is_empty() {
            self.exec_psql(PG_DB, schema_sql)
                .await
                .context("Loading schema SQL")?;
        }

        let connector = UnkernelPgConnector::new(self.vm.clone(), PG_PORT, PG_USER, PG_DB);
        let mut oracle = QueryOracle::with_connector(connector);
        let inspected = oracle
            .inspect_statement(statement_sql)
            .await
            .context("Inspecting SQL statement")?;

        Ok((inspected, now_ms() - t0))
    }

    pub fn stop(&self) {
        self.vm.stop();
    }
}

#[cfg(target_arch = "wasm32")]
fn now_ms() -> f64 {
    web_sys::window()
        .and_then(|w| w.performance())
        .map(|p| p.now())
        .unwrap_or(0.0)
}

#[cfg(not(target_arch = "wasm32"))]
fn now_ms() -> f64 {
    0.0
}
