mod copy_cleanup_tests;
mod copy_job_tests;
mod discovery_tests;
mod hash_partition_config_tests;
mod partition_tests;
mod refresh_mode_tests;
mod row_filter_tests;
mod source_lock_tests;
mod source_snapshot_tests;

use tokio::process::Command;

use super::{postgres::PostgresTestDatabase, program::pgex_binary};

fn sync_command(
    source: &PostgresTestDatabase,
    source_url: &str,
    target: &PostgresTestDatabase,
) -> Command {
    let mut command = Command::new(pgex_binary());
    command
        .args([
            "--source",
            source_url,
            "--target",
            &target.connection_string,
        ])
        .arg("--ca")
        .arg(source.ca.path())
        .arg("--target-ca")
        .arg(target.ca.path())
        .env("PGEX_SOURCE_PASSWORD", &source.password)
        .env("PGEX_TARGET_PASSWORD", &target.password)
        .args(["--target-parallel-transfers", "1"]);
    command
}
