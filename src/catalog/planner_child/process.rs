//! Parent-side lifecycle of the schema planner process.

use super::{
    lease::CloneSourceLease,
    plan::Planned,
    protocol::{
        PLANNER_REPLY_FD, PlanOutcome, PlannerReply, ReleaseSourceLocks, SelectedTable, Startup,
        read_frame, write_message,
    },
    timing::{PlannerTiming, monotonic_ns},
};
use crate::{connection::Connector, snapshot::SnapshotOptions, table::QualifiedTable};
use anyhow::{Context, Result, bail, ensure};
use pg_dump_planner::Profile;
use std::{
    io::{self, Write, pipe},
    num::NonZeroU32,
    os::fd::{AsFd, AsRawFd, BorrowedFd},
    process::{ExitStatus, Stdio},
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    net::unix::pipe::Receiver,
    process::{Child, ChildStderr, ChildStdin, Command},
    task::JoinHandle,
};

/// Hidden argument used when launching the current executable as a planner.
pub const PLANNER_CHILD_FLAG: &str = "pgex-planner-child";

pub struct PlannerChild {
    process: Child,
    requests: ChildStdin,
    replies: Receiver,
}

impl PlannerChild {
    /// Start the planner child, which discovers the schema and exports a snapshot
    /// in its own read-only transaction.
    /// pg_dump takes `ACCESS SHARE` locks during discovery, which can include
    /// tables outside a selective clone's final plan.
    ///
    /// The child returns the plan while its transaction is still open. Keep the
    /// returned lease until the last source COPY finishes.
    /// The caller can validate the requested tables on the returned plan and
    /// finish the lease if it rejects the plan.
    pub async fn start(
        connector: &Connector,
        profile: Profile,
        tables: &[QualifiedTable],
        options: &SnapshotOptions,
        lock_wait_timeout_ms: Option<NonZeroU32>,
    ) -> Result<(CloneSourceLease, Planned)> {
        let mut command = Command::new(std::env::current_exe().context("Locate pgex executable")?);
        command.arg(format!("--{PLANNER_CHILD_FLAG}"));
        Self::start_with_command(
            command,
            connector,
            profile,
            tables,
            options,
            lock_wait_timeout_ms,
        )
        .await
    }

    /// Start a supplied executable so integration tests can exercise the child protocol.
    pub async fn start_with_command(
        command: Command,
        connector: &Connector,
        profile: Profile,
        tables: &[QualifiedTable],
        options: &SnapshotOptions,
        lock_wait_timeout_ms: Option<NonZeroU32>,
    ) -> Result<(CloneSourceLease, Planned)> {
        let started = monotonic_ns();
        let (reply_reader, reply_writer) = pipe()?;
        let mut process = spawn(command, reply_writer.as_fd())?;
        drop(reply_writer);
        let mut planner_child = Self {
            requests: process.stdin.take().expect("piped stdin"),
            replies: Receiver::from_owned_fd(reply_reader.into())?,
            process,
        };
        let startup = Startup {
            profile: profile as i32,
            selected: tables
                .iter()
                .map(|table| SelectedTable {
                    schema: table.schema().into(),
                    name: table.table().into(),
                })
                .collect(),
            conninfo: connector.resolved_conninfo().to_str()?.to_owned(),
            transaction_timeout_ms: options.exporter_timeouts.transaction_ms,
            idle_in_transaction_timeout_ms: options.exporter_timeouts.idle_in_transaction_ms,
            lock_wait_timeout_ms: lock_wait_timeout_ms.map_or(0, NonZeroU32::get),
            client_connection_check_interval_ms: options.client_connection_check_interval_ms,
        };
        write_message(&mut planner_child.requests, &startup).await?;
        let diagnostics = tokio::spawn(read_diagnostics(
            planner_child.process.stderr.take().expect("piped stderr"),
        ));
        let reply = read_frame::<PlannerReply>(&mut planner_child.replies)
            .await
            .and_then(|reply| reply.context("Incomplete planner frame header"))
            .and_then(|reply| reply.outcome.context("Missing planner reply outcome"));
        let finished_plan = match reply {
            Ok(PlanOutcome::Plan(plan)) => plan,
            Ok(PlanOutcome::Failure(message)) => {
                drop(planner_child.requests);
                planner_child
                    .process
                    .wait()
                    .await
                    .with_context(|| format!("Reap planner child after failure: {message}"))?;
                let _ = diagnostics.await;
                return Err(anyhow::Error::msg(message));
            }
            Err(error) => {
                let _ = planner_child.process.kill().await;
                let diagnostics = diagnostics.await??;
                return Err(if diagnostics.is_empty() {
                    error
                } else {
                    error.context(diagnostics)
                });
            }
        };
        let decoded_at = monotonic_ns();
        if let Some(status) = planner_child.process.try_wait()? {
            check_exit(status, diagnostics).await?;
            bail!("Schema planner exited before source locks were released");
        }
        ensure!(
            [
                started,
                finished_plan.startup_received,
                finished_plan.connected,
                finished_plan.discovery_start,
                finished_plan.sort_start,
                finished_plan.actions_start,
                finished_plan.actions_ready,
                decoded_at
            ]
            .is_sorted(),
            "Invalid planner reply milestones"
        );
        ensure!(
            !finished_plan.snapshot_id.is_empty() && finished_plan.backend_pid > 0,
            "Missing planner snapshot or backend PID"
        );
        let mut process = planner_child.process;
        // Reap the child even when the lease is dropped and closes its request pipe.
        let child_exit =
            tokio::spawn(async move { check_exit(process.wait().await?, diagnostics).await });
        let source_lease = CloneSourceLease {
            requests: planner_child.requests,
            child_exit,
            snapshot_id: finished_plan.snapshot_id,
        };
        let plan = Planned {
            actions: finished_plan.actions,
            table_layouts: finished_plan.table_layouts,
            copy_tables: finished_plan.copy_tables,
            matched_relations: finished_plan.matched_relations,
            timing: PlannerTiming {
                stages: [
                    (
                        "child_launch_startup",
                        finished_plan.startup_received - started,
                    ),
                    (
                        "child_connect",
                        finished_plan.connected - finished_plan.startup_received,
                    ),
                    (
                        "child_setup",
                        finished_plan.discovery_start - finished_plan.connected,
                    ),
                    (
                        "discovery",
                        finished_plan.sort_start - finished_plan.discovery_start,
                    ),
                    (
                        "sort",
                        finished_plan.actions_start - finished_plan.sort_start,
                    ),
                    (
                        "build_actions_and_export_snapshot",
                        finished_plan.actions_ready - finished_plan.actions_start,
                    ),
                    ("return_decode", decoded_at - finished_plan.actions_ready),
                ]
                .map(|(stage, ns)| (stage, Duration::from_nanos(ns))),
                through_plan: Duration::from_nanos(decoded_at - started),
            },
            backend_pid: finished_plan.backend_pid,
            standby: finished_plan.standby,
            selected: tables.to_vec(),
        };
        Ok((source_lease, plan))
    }
}

pub(super) async fn release_source_locks(
    mut requests: ChildStdin,
    child_exit: JoinHandle<Result<()>>,
) -> Result<()> {
    let sent = write_message(&mut requests, &ReleaseSourceLocks {}).await;
    drop(requests);
    child_exit.await??;
    sent.context("Send ReleaseSourceLocks to schema planner")
}

fn spawn(mut command: Command, reply_fd: BorrowedFd<'_>) -> io::Result<Child> {
    let reply_fd = reply_fd.as_raw_fd();
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(reply_fd, PLANNER_REPLY_FD) < 0
                || libc::fcntl(PLANNER_REPLY_FD, libc::F_SETFD, 0) < 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn()
}

async fn read_diagnostics(mut stderr: ChildStderr) -> Result<String> {
    let mut buffer = [0; 4096];
    let mut diagnostic = Vec::new();
    loop {
        let count = stderr.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        std::io::stderr().write_all(&buffer[..count]).ok();
        let keep = count.min(8192 - diagnostic.len());
        diagnostic.extend_from_slice(&buffer[..keep]);
    }
    Ok(String::from_utf8_lossy(&diagnostic).trim().to_owned())
}

async fn check_exit(status: ExitStatus, diagnostics: JoinHandle<Result<String>>) -> Result<()> {
    let diagnostics = diagnostics.await??;
    ensure!(
        status.success(),
        "Schema planner exited with {status}: {diagnostics}"
    );
    Ok(())
}
