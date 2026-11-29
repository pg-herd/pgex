use std::{io::Write, time::Duration};

use anyhow::{Context, Result, bail};
use pgex::connection::Connector;
use tempfile::NamedTempFile;
use testcontainers::{
    ContainerAsync, GenericImage, ImageExt,
    core::{CmdWaitFor, ExecCommand, IntoContainerPort, WaitFor},
    runners::AsyncRunner,
};

mod native;

const POSTGRES_PORT: u16 = 5432;
const TLS_ENTRYPOINT: &str = r#"
umask 077
openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj /CN=localhost \
    -addext 'subjectAltName=DNS:localhost,IP:127.0.0.1,IP:::1' \
    -addext 'basicConstraints=critical,CA:FALSE' \
    -addext 'extendedKeyUsage=serverAuth' \
    -keyout /tmp/pgex-server.key -out /tmp/pgex-server.crt
chown postgres:postgres /tmp/pgex-server.key /tmp/pgex-server.crt
exec docker-entrypoint.sh postgres -c ssl=on \
    -c ssl_cert_file=/tmp/pgex-server.crt -c ssl_key_file=/tmp/pgex-server.key
"#;

pub(super) struct PostgresTestDatabase {
    backend: Backend,
    pub(super) connection_string: String,
    pub(super) password: String,
    pub(super) ca: NamedTempFile,
}

enum Backend {
    Container(Box<ContainerAsync<GenericImage>>),
    Native(native::NativePostgres),
}

impl PostgresTestDatabase {
    pub(super) async fn stderr(&self) -> Result<String> {
        // A completed SQL command can precede Docker's delivery of its log entry.
        // Wait for a later server message before checking statement counts/order.
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(|error| anyhow::anyhow!("{error}"))?;
        let marker = format!("pgex-log-barrier-{:032x}", u128::from_be_bytes(bytes));
        // Keep the marker independent of the test database's installed languages.
        let mut maintenance = url::Url::parse(&self.connection_string)?;
        maintenance.set_path("/postgres");
        let session = Connector::new(
            maintenance.as_str(),
            Some(self.ca.path()),
            Some(&self.password),
        )
        .await?
        .connect()
        .await?;
        session
            .client()
            .batch_execute(&format!("DO $$ BEGIN RAISE LOG '{marker}'; END $$"))
            .await?;
        session.close().await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let log = match &self.backend {
                Backend::Container(container) => {
                    String::from_utf8(container.stderr_to_vec().await?)?
                }
                Backend::Native(database) => database.stderr().await?,
            };
            if log.lines().any(|line| line.ends_with(&marker)) {
                return Ok(log);
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("PostgreSQL log barrier did not arrive within five seconds:\n{log}");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub(super) async fn connector(&self) -> Result<Connector> {
        Connector::new(
            &self.connection_string,
            Some(self.ca.path()),
            Some(&self.password),
        )
        .await
    }

    pub(super) async fn start() -> Result<Self> {
        Self::start_with_image("17.12-bookworm", Some("PGEX_TEST_POSTGRES_BIN")).await
    }

    pub(super) async fn start_pg18() -> Result<Self> {
        Self::start_with_image("18.7-bookworm", Some("PGEX_TEST_PG18_SERVER_BIN")).await
    }

    pub(super) async fn start_with_image(tag: &str, native_bin: Option<&str>) -> Result<Self> {
        Self::start_cluster(tag, native_bin, None).await
    }

    /// Start from a clean shutdown checkpoint in physical hot standby mode.
    pub(super) async fn start_standby(seed_sql: &str) -> Result<Self> {
        Self::start_cluster(
            "17.12-bookworm",
            Some("PGEX_TEST_POSTGRES_BIN"),
            Some(seed_sql),
        )
        .await
    }

    async fn start_cluster(
        tag: &str,
        native_bin: Option<&str>,
        standby_seed: Option<&str>,
    ) -> Result<Self> {
        let mut password_bytes = [0; 16];
        getrandom::fill(&mut password_bytes).map_err(|error| anyhow::anyhow!("{error}"))?;
        let password = format!("{:032x}", u128::from_be_bytes(password_bytes));

        if let Some(bin) = native_bin.and_then(std::env::var_os) {
            let database = native::start(std::path::Path::new(&bin), password).await?;
            if let Some(sql) = standby_seed {
                let session = database.connector().await?.connect().await?;
                session.client().batch_execute(sql).await?;
                session.close().await;
                if let Backend::Native(server) = &database.backend {
                    server.restart_as_standby().await?;
                }
            }
            return Ok(database);
        }

        let mut image = GenericImage::new("postgres", tag)
            .with_exposed_port(POSTGRES_PORT.tcp())
            .with_entrypoint("sh")
            .with_wait_for(WaitFor::message_on_stdout(
                "PostgreSQL init process complete",
            ))
            .with_wait_for(WaitFor::message_on_stderr(if standby_seed.is_some() {
                "database system is ready to accept read-only connections"
            } else {
                "database system is ready to accept connections"
            }))
            .with_cmd(["-ec", TLS_ENTRYPOINT])
            .with_env_var("PGDATA", "/tmp/pgex-test-data")
            .with_env_var("POSTGRES_USER", "pgex_test")
            .with_env_var("POSTGRES_DB", "pgex_snapshot_test")
            .with_env_var("POSTGRES_PASSWORD", &password);
        if let Some(sql) = standby_seed {
            image = image
                .with_copy_to(
                    "/docker-entrypoint-initdb.d/01-seed.sql",
                    sql.as_bytes().to_vec(),
                )
                .with_copy_to(
                    "/docker-entrypoint-initdb.d/02-standby.sh",
                    b"touch \"$PGDATA/standby.signal\"\n".to_vec(),
                );
        }
        let container = image
            .start()
            .await
            .context("Start the PostgreSQL test container (requires a running Docker engine)")?;

        // A test runner sharing the Docker host's network can use localhost,
        // matching the fixture certificate instead of Docker's bridge address.
        let host = match std::env::var("PGEX_TEST_HOST") {
            Ok(host) => host,
            Err(std::env::VarError::NotPresent) => container.get_host().await?.to_string(),
            Err(error) => return Err(error.into()),
        };
        let port = container.get_host_port_ipv4(POSTGRES_PORT.tcp()).await?;
        let mut certificate = container
            .exec(
                ExecCommand::new(["cat", "/tmp/pgex-server.crt"])
                    .with_cmd_ready_condition(CmdWaitFor::exit_code(0)),
            )
            .await?;
        let mut ca = NamedTempFile::new()?;
        ca.write_all(&certificate.stdout_to_vec().await?)?;

        Ok(Self {
            backend: Backend::Container(Box::new(container)),
            connection_string: format!("postgresql://pgex_test@{host}:{port}/pgex_snapshot_test"),
            password,
            ca,
        })
    }
}

pub(super) fn sql_state(error: &pgex::connection::Error) -> Option<std::borrow::Cow<'_, str>> {
    error.as_database_error().and_then(|error| error.code())
}

#[tokio::test]
async fn standby_fixture_starts_in_recovery_and_reads_seeded_rows() -> Result<()> {
    use pgex::connection::Row;

    let standby = PostgresTestDatabase::start_standby(
        "CREATE TABLE standby_seed (id integer PRIMARY KEY);
         INSERT INTO standby_seed VALUES (42);",
    )
    .await?;
    let session = standby.connector().await?.connect().await?;
    let row = session
        .client()
        .query_one("SELECT pg_is_in_recovery(), id FROM standby_seed", &[])
        .await?;
    assert!(row.try_get::<bool, _>(0)?);
    assert_eq!(row.try_get::<i32, _>(1)?, 42);
    Ok(())
}
