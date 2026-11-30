//! Independent test oracle for PG18's custom archive, written to stdout by
//! stock pg_dump using the snapshot exported by the worker under test.
use super::PostgresTestDatabase;
use anyhow::{Context, Result, ensure};
use pgex::catalog::planner_child::{SchemaAction, SchemaPlan};
use std::{io::Read, path::PathBuf, process::Command};

struct Toc<'a>(&'a [u8]);
impl Toc<'_> {
    fn byte(&mut self) -> Result<u8> {
        let mut b = [0];
        self.0.read_exact(&mut b)?;
        Ok(b[0])
    }
    fn int(&mut self) -> Result<i32> {
        let neg = self.byte()?;
        let mut b = [0; 4];
        self.0.read_exact(&mut b)?;
        let value = i32::from_le_bytes(b);
        Ok(if neg == 0 { value } else { -value })
    }
    fn string(&mut self) -> Result<Option<Vec<u8>>> {
        let length = self.int()?;
        if length == -1 {
            return Ok(None);
        }
        let (text, rest) = self
            .0
            .split_at_checked(usize::try_from(length)?)
            .context("invalid archive length")?;
        self.0 = rest;
        Ok(Some(text.to_vec()))
    }
    fn oid(&mut self) -> Result<u32> {
        Ok(std::str::from_utf8(&self.string()?.context("missing OID")?)?.parse()?)
    }
}

pub(super) fn stock(
    db: &PostgresTestDatabase,
    snapshot: &str,
    full: bool,
    tables: &[&str],
) -> Result<SchemaPlan> {
    Ok(stock_with_copy_oids(db, snapshot, full, tables)?.0)
}

pub(super) fn stock_with_copy_oids(
    db: &PostgresTestDatabase,
    snapshot: &str,
    full: bool,
    tables: &[&str],
) -> Result<(SchemaPlan, Vec<u32>)> {
    let binary = std::env::var_os("PGEX_TEST_PG18_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/pg-dump-build/install/bin")
        })
        .join("pg_dump");
    let mut pg_dump = Command::new(binary);
    pg_dump
        .args([
            "--format=custom",
            "--compress=0",
            "--snapshot",
            snapshot,
            "--dbname",
            &db.connection_string,
        ])
        .env("PGPASSWORD", &db.password)
        .env("PGSSLMODE", "verify-full")
        .env("PGSSLROOTCERT", db.ca.path());
    if !full {
        pg_dump.arg("--schema-only");
    }
    for table in tables {
        pg_dump.arg("--table").arg(table);
    }
    let output = pg_dump.output()?;
    ensure!(
        output.status.success(),
        "pg_dump: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut toc = Toc(&output.stdout);
    let mut header = [0; 12];
    toc.0.read_exact(&mut header)?;
    ensure!(
        &header[..9] == b"PGDMP\x01\x10\x00\x04",
        "expected PG18 custom archive"
    );
    let offset_size = usize::from(header[9]);
    for _ in 0..7 {
        toc.int()?;
    }
    toc.string()?;
    toc.string()?;
    ensure!(
        toc.string()?.as_deref() == Some(b"18.7"),
        "expected PG18.7 reference tools"
    );
    let mut plan = SchemaPlan::default();
    let mut copy_oids = Vec::new();
    let mut section = 2;
    for _ in 0..toc.int()? {
        let id = toc.int()?;
        toc.int()?;
        let catalog_table = toc.oid()?;
        let catalog_oid = toc.oid()?;
        let tag = toc.string()?.context("missing tag")?;
        let description = toc.string()?.context("missing description")?;
        let archive_section = toc.int()?;
        if archive_section != 1 {
            section = archive_section;
        }
        let definition = toc.string()?;
        let drop_stmt = toc.string()?;
        let copy_stmt = toc.string()?;
        let namespace = toc.string()?;
        let tablespace = toc.string()?;
        let tableam = toc.string()?;
        let relkind = toc.int()?.try_into()?;
        let owner = toc.string()?;
        toc.string()?;
        let mut prerequisites = Vec::new();
        while let Some(bytes) = toc.string()? {
            prerequisites.push(std::str::from_utf8(&bytes)?.parse()?);
        }
        toc.0 = toc
            .0
            .get(1 + offset_size..)
            .context("truncated custom TOC")?;
        let restore_pass = match description.as_slice() {
            b"ACL" | b"ACL LANGUAGE" | b"DEFAULT ACL" => 1,
            b"EVENT TRIGGER" | b"MATERIALIZED VIEW DATA" => 2,
            b"COMMENT" | b"SECURITY LABEL" if tag.starts_with(b"EVENT TRIGGER ") => 2,
            _ => 0,
        };
        let entry = SchemaAction {
            id,
            catalog_table,
            catalog_oid,
            archive_section,
            restore_pass,
            tag,
            description,
            definition,
            drop_stmt,
            copy_stmt,
            namespace,
            owner,
            tablespace,
            tableam,
            relkind,
            prerequisites,
        };
        match section {
            2 => plan.pre_data.push(entry),
            3 if entry.description == b"TABLE DATA" => copy_oids.push(entry.catalog_oid),
            3 => (),
            4 => plan.post_data.push(entry),
            _ => anyhow::bail!("unexpected section {section}"),
        }
    }
    copy_oids.sort_unstable();
    Ok((plan, copy_oids))
}
