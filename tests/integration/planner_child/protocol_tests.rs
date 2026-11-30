use super::PostgresTestDatabase;
use anyhow::Result;
use pgex::{
    catalog::planner_child::{PLANNER_CHILD_FLAG, PlannerChild, Profile},
    connection::Connector,
};
use tokio::process::Command;

#[tokio::test]
async fn connection_failure_is_reported_through_the_reply_pipe() -> Result<()> {
    let db = PostgresTestDatabase::start_pg18().await?;
    let connector = Connector::new(&db.connection_string, Some(db.ca.path()), Some("")).await?;
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", r#"exec "$@" 2>/dev/null"#, "sh"])
        .arg(env!("CARGO_BIN_EXE_pgex"))
        .arg(format!("--{PLANNER_CHILD_FLAG}"));

    let error = PlannerChild::start_with_command(
        command,
        &connector,
        Profile::Clone,
        &[],
        &Default::default(),
        None,
    )
    .await
    .err()
    .expect("planner connected with no password");
    assert!(
        format!("{error:#}").contains("no password supplied"),
        "{error:#}"
    );
    Ok(())
}

#[tokio::test]
async fn truncated_reply_is_rejected_and_child_is_reaped() -> Result<()> {
    use std::{fs, io, os::unix::fs::PermissionsExt};

    let db = PostgresTestDatabase::start_pg18().await?;
    let connector = db.connector().await?;
    let dir = tempfile::tempdir()?;
    let child = dir.path().join("child");
    for (bytes, diagnostic) in [
        (r"\000\000", "Incomplete planner frame header"),
        (
            r"\000\000\000\000\000\000\000\010abc",
            "Incomplete planner frame payload",
        ),
    ] {
        fs::write(
            &child,
            format!(
                "#!/bin/sh\nn=0; for b in $(dd bs=1 count=8 2>/dev/null | od -An -tu1); do n=$((n*256+b)); done; head -c $n >/dev/null\necho $$ > \"$0.pid\"\nprintf '{bytes}' >&3\nexec 3>&-\nexec sleep 10\n"
            ),
        )?;
        fs::set_permissions(&child, fs::Permissions::from_mode(0o700))?;
        let error = PlannerChild::start_with_command(
            Command::new(&child),
            &connector,
            Profile::Clone,
            &[],
            &Default::default(),
            None,
        )
        .await
        .err()
        .expect("parent accepted a truncated plan");
        assert!(format!("{error:#}").contains(diagnostic), "{error:#}");
        let pid = fs::read_to_string(child.with_extension("pid"))?
            .trim()
            .parse::<i32>()?;
        assert_eq!(
            unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }
    Ok(())
}
