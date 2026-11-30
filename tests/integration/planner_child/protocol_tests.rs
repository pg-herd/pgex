use super::PostgresTestDatabase;
use anyhow::Result;
use pgex::catalog::planner_child::{PlannerChild, Profile};
use tokio::process::Command;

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
