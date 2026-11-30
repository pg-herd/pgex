mod archive;
mod benchmark;
mod copy_catalog_tests;
mod layout_tests;
mod locking_tests;
mod protocol_tests;
mod selection_tests;
mod snapshot_tests;

use super::postgres::PostgresTestDatabase;
use anyhow::Result;
use std::path::Path;
use tokio::process::Command;

const PLANNER_CHILD_ENV: &str = "PGEX_TEST_PLANNER_CHILD";

pub(super) fn planner_command(launcher: Option<&Path>) -> Result<Command> {
    let executable = std::env::current_exe()?;
    let mut command = Command::new(launcher.unwrap_or(&executable));
    if launcher.is_some() {
        command.arg(executable);
    }
    command
        .args([
            "--exact",
            "planner_child::run_planner_child",
            "--ignored",
            "--nocapture",
        ])
        .env(PLANNER_CHILD_ENV, "1");
    Ok(command)
}

// Re-execute the integration test binary so the child has its own process and
// inherited pipes. The environment check also lets ordinary ignored-test runs skip this entry.
#[tokio::test]
#[ignore = "planner subprocess entry point"]
async fn run_planner_child() -> Result<()> {
    if std::env::var_os(PLANNER_CHILD_ENV).is_none() {
        return Ok(());
    }
    pgex::catalog::planner_child::run()
        .await
        .inspect_err(|error| eprintln!("{error:#}"))
}
