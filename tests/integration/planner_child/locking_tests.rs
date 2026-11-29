use super::{PostgresTestDatabase, archive, planner_command};
use anyhow::Result;
use pgex::{
    catalog::planner_child::{PlannerChild, Profile},
    connection::Row,
    snapshot::SnapshotTimeouts,
};

#[tokio::test]
async fn child_transaction_timeout_cancels_blocked_discovery() -> Result<()> {
    let db = PostgresTestDatabase::start_pg18().await?;
    let connector = db.connector().await?;
    let blocker = connector.connect().await?;
    blocker
        .client()
        .batch_execute("CREATE TABLE public.block_child(i int)")
        .await?;
    blocker
        .client()
        .batch_execute("BEGIN; LOCK TABLE public.block_child IN ACCESS EXCLUSIVE MODE")
        .await?;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        PlannerChild::start(
            planner_command(None)?,
            &connector,
            Profile::Clone,
            &[],
            SnapshotTimeouts {
                transaction_ms: 1_000,
                ..Default::default()
            },
        ),
    )
    .await?;
    let Err(error) = result else {
        panic!("blocked discovery returned a plan");
    };
    assert!(
        format!("{error:#}").contains("transaction timeout"),
        "{error:#}"
    );
    Ok(())
}

#[tokio::test]
async fn cancelled_catalog_lock_returns_no_partial_plan() -> Result<()> {
    let db = PostgresTestDatabase::start_pg18().await?;
    let connector = db.connector().await?;
    let blocker = connector.connect().await?;
    let observer = connector.connect().await?;
    blocker
        .client()
        .batch_execute("CREATE TABLE public.block_child(i int);")
        .await?;
    blocker
        .client()
        .batch_execute("BEGIN; LOCK TABLE public.block_child IN ACCESS EXCLUSIVE MODE")
        .await?;
    let planner = tokio::spawn(async move {
        PlannerChild::start(
            planner_command(None)?,
            &connector,
            Profile::Clone,
            &[],
            Default::default(),
        )
        .await
    });
    let pid = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let waiters = observer.client().query("SELECT pid FROM pg_locks WHERE relation='public.block_child'::regclass AND mode='AccessShareLock' AND NOT granted", &[]).await?;
            if let Some(row) = waiters.first() { return anyhow::Ok(row.try_get::<i32,_>(0)?); }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }).await??;
    assert!(
        observer
            .client()
            .query_one("SELECT pg_cancel_backend($1)", &[&pid])
            .await?
            .get::<bool, _>(0)
    );
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), planner).await??;
    assert!(result.is_err(), "cancelled PG18 child returned a plan");
    blocker.client().batch_execute("ROLLBACK").await?;
    wait_for_disconnect(&observer, pid).await?;
    Ok(())
}

async fn wait_for_disconnect(observer: &pgex::connection::Session, pid: i32) -> Result<()> {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let alive = observer
                .client()
                .query_one(
                    "SELECT EXISTS(SELECT FROM pg_stat_activity WHERE pid = $1)",
                    &[&pid],
                )
                .await?;
            if !alive.get::<bool, _>(0) {
                return anyhow::Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn closing_the_request_pipe_releases_planner_locks() -> Result<()> {
    use std::{fs, os::unix::fs::PermissionsExt, time::Duration};

    let db = PostgresTestDatabase::start_pg18().await?;
    let connector = db.connector().await?;
    let observer = connector.connect().await?;
    let sql = observer.client();
    sql.batch_execute("CREATE TABLE held(i int)").await?;
    let work = tempfile::tempdir()?;
    let launcher = work.path().join("planner");
    // Record the real child's exit status to distinguish EOF cleanup from a kill.
    fs::write(
        &launcher,
        "#!/bin/sh\n\"$@\" <&0\nstatus=$?\nprintf '%s\\n' \"$status\" > \"$0.status\"\nexit \"$status\"\n",
    )?;
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700))?;
    let (source_lease, result) = PlannerChild::start(
        planner_command(Some(&launcher))?,
        &connector,
        Profile::Clone,
        &[],
        Default::default(),
    )
    .await?;
    let lock_holder = sql
        .query_one(
            "SELECT pid FROM pg_locks WHERE relation = 'held'::regclass
             AND mode = 'AccessShareLock' AND granted",
            &[],
        )
        .await?;
    let pid = lock_holder.get::<i32, _>(0);
    assert_eq!(pid, result.backend_pid);
    drop(source_lease);
    wait_for_disconnect(&observer, pid).await?;
    let status = launcher.with_extension("status");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match fs::read_to_string(&status) {
                Ok(status) if !status.is_empty() => {
                    assert_eq!(status.trim(), "0");
                    return Ok(());
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    sql.batch_execute("BEGIN; LOCK TABLE held IN ACCESS EXCLUSIVE MODE NOWAIT; ROLLBACK")
        .await?;
    Ok(())
}

#[tokio::test]
async fn ddl_queued_behind_schema_child_waits_for_explicit_release() -> Result<()> {
    use pgex::connection::Session;
    use std::time::Duration;

    // Observe the actual lock queue. No timing assumptions about child startup.
    async fn waiter(observer: &Session, table: &str, mode: &str) -> Result<i32> {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let rows = observer
                    .client()
                    .query(
                        "SELECT pid FROM pg_locks WHERE relation=to_regclass($1::text)
                     AND mode=$2::text AND NOT granted",
                        &[&table, &mode],
                    )
                    .await?;
                if let Some(row) = rows.first() {
                    return anyhow::Ok(row.get::<i32, _>(0));
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?
    }

    let db = PostgresTestDatabase::start_pg18().await?;
    let connector = db.connector().await?;
    let observer = connector.connect().await?;
    let gate = connector.connect().await?;
    let ddl = connector.connect().await?;
    // getTableAttrs deparses the default with pg_get_expr(adbin, adrelid).
    // PostgreSQL needs an access-share lock on the first table for that lookup.
    observer
        .client()
        .batch_execute(
            "CREATE TABLE first_table(id int DEFAULT 17);
        CREATE TABLE second_table(id int)",
        )
        .await?;
    gate.client()
        .batch_execute("BEGIN; LOCK TABLE second_table IN ACCESS EXCLUSIVE MODE")
        .await?;
    let selected = [
        "public.first_table".parse()?,
        "public.second_table".parse()?,
    ];
    let planner = tokio::spawn({
        let connector = connector.clone();
        let selected = selected.clone();
        async move {
            PlannerChild::start(
                planner_command(None)?,
                &connector,
                Profile::Clone,
                &selected,
                Default::default(),
            )
            .await
        }
    });

    // One stock getTables batch holds first_table while waiting for second_table.
    let child_pid = waiter(&observer, "second_table", "AccessShareLock").await?;
    let child_holds_first: bool = observer
        .client()
        .query_one(
            "SELECT EXISTS (SELECT FROM pg_locks WHERE pid=$1 AND relation='first_table'::regclass
         AND mode='AccessShareLock' AND granted)",
            &[&child_pid],
        )
        .await?
        .get(0);
    assert!(child_holds_first);
    let alteration = tokio::spawn(async move {
        ddl.client()
            .batch_execute("ALTER TABLE first_table ADD COLUMN added_by_ddl int")
            .await
    });
    let ddl_pid = waiter(&observer, "first_table", "AccessExclusiveLock").await?;
    let blocked_by_child: bool = observer
        .client()
        .query_one(
            "SELECT $1::int = ANY(pg_blocking_pids($2))",
            &[&child_pid, &ddl_pid],
        )
        .await?
        .get(0);
    assert!(blocked_by_child);
    gate.client().batch_execute("ROLLBACK").await?;
    let (source_lease, plan) = tokio::time::timeout(Duration::from_secs(10), planner).await???;
    assert_eq!(plan.backend_pid, child_pid);
    assert!(!alteration.is_finished());
    let reader = connector.connect().await?;
    reader.client().batch_execute("BEGIN READ ONLY").await?;
    let lock_error = reader
        .client()
        .batch_execute("LOCK TABLE first_table IN ACCESS SHARE MODE NOWAIT")
        .await
        .unwrap_err();
    assert_eq!(
        crate::postgres::sql_state(&lock_error).as_deref(),
        Some("55P03")
    );
    reader.client().batch_execute("ROLLBACK").await?;
    assert!(
        !plan
            .actions
            .pre_data
            .iter()
            .filter_map(|e| e.definition.as_deref())
            .any(|sql| String::from_utf8_lossy(sql).contains("added_by_ddl"))
    );
    source_lease.finish().await?;
    tokio::time::timeout(Duration::from_secs(5), alteration).await???;
    wait_for_disconnect(&observer, child_pid).await?;
    let (source_lease, plan) = PlannerChild::start(
        planner_command(None)?,
        &connector,
        Profile::Clone,
        &selected,
        Default::default(),
    )
    .await?;
    assert_eq!(
        plan.actions,
        archive::stock(&db, source_lease.snapshot_id(), true, &[])?
    );
    assert!(
        plan.actions
            .pre_data
            .iter()
            .filter_map(|e| e.definition.as_deref())
            .any(|sql| String::from_utf8_lossy(sql).contains("added_by_ddl"))
    );
    source_lease.finish().await
}
