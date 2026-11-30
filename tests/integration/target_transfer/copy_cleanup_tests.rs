use super::PostgresTestDatabase;
use crate::postgres::sql_state;
use anyhow::{Context, Result};
use pgex::connection::Row;
use std::time::Duration;

#[tokio::test]
async fn rolls_back_on_the_same_connection_after_copy_in_startup_fails() -> Result<()> {
    let database = PostgresTestDatabase::start().await?;
    let session = database.connector().await?.connect().await?;
    let client = session.client();
    client
        .batch_execute(
            "CREATE TABLE public.items (id integer); INSERT INTO public.items VALUES (1)",
        )
        .await?;

    client
        .batch_execute("BEGIN; DELETE FROM public.items")
        .await?;
    let error = {
        let mut connection = client.connection().await?;
        connection
            .get()
            .await?
            .copy_in_raw("COPY public.missing FROM STDIN")
            .await
            .err()
    }
    .context("COPY should fail at startup for a missing table")?;
    assert_eq!(sql_state(&error).as_deref(), Some("42P01"));
    client.batch_execute("ROLLBACK").await?;
    let id: i32 = client
        .query_one("SELECT id FROM public.items", &[])
        .await?
        .get(0);
    assert_eq!(id, 1);

    session.close().await;
    Ok(())
}

#[tokio::test]
async fn rolls_back_on_same_connection_after_aborting_copy_sink() -> Result<()> {
    let database = PostgresTestDatabase::start().await?;
    let session = database.connector().await?.connect().await?;
    let client = session.client();
    client
        .batch_execute(
            "CREATE TABLE public.items (id integer); INSERT INTO public.items VALUES (1)",
        )
        .await?;
    client
        .batch_execute("BEGIN; DELETE FROM public.items")
        .await?;
    {
        let mut connection = client.connection().await?;
        let mut sink = connection
            .get()
            .await?
            .copy_in_raw("COPY public.items FROM STDIN (FORMAT TEXT)")
            .await?;
        sink.send(bytes::Bytes::from_static(b"2\n")).await?;
        sink.abort("Intentional COPY cancellation").await?;
    }
    tokio::time::timeout(Duration::from_secs(5), client.batch_execute("ROLLBACK")).await??;
    let id: i32 = client
        .query_one("SELECT id FROM public.items", &[])
        .await?
        .get(0);
    assert_eq!(id, 1);
    session.close().await;
    Ok(())
}

#[tokio::test]
async fn closing_after_failed_copy_out_startup_rolls_back_the_transaction() -> Result<()> {
    let database = PostgresTestDatabase::start().await?;
    let connector = database.connector().await?;
    let observer = connector.connect().await?;
    observer
        .client()
        .batch_execute(
            "CREATE TABLE public.items (id integer); INSERT INTO public.items VALUES (1)",
        )
        .await?;
    let session = connector.connect().await?;
    session
        .client()
        .batch_execute("BEGIN; DELETE FROM public.items")
        .await?;
    let error = {
        let mut connection = session.client().connection().await?;
        connection
            .get()
            .await?
            .copy_out_raw("COPY public.missing TO STDOUT")
            .await
            .err()
    }
    .context("Expected source COPY startup to fail")?;
    assert_eq!(sql_state(&error).as_deref(), Some("42P01"));
    // Closing a failed source COPY session must roll back its transaction
    // and release the locks even if no COPY stream was returned.
    session.close().await;
    let id: i32 = observer
        .client()
        .query_one("SELECT id FROM public.items", &[])
        .await?
        .get(0);
    assert_eq!(id, 1);
    Ok(())
}

#[tokio::test]
async fn dropping_session_with_unfinished_copy_restores_destination_rows() -> Result<()> {
    let database = PostgresTestDatabase::start().await?;
    let connector = database.connector().await?;
    let observer = connector.connect().await?;
    observer
        .client()
        .batch_execute(
            "CREATE TABLE public.items (id integer); INSERT INTO public.items VALUES (1)",
        )
        .await?;
    let session = connector.connect().await?;
    session
        .client()
        .batch_execute("BEGIN; DELETE FROM public.items")
        .await?;
    {
        let mut connection = session.client().connection().await?;
        let mut copy = connection
            .get()
            .await?
            .copy_in_raw("COPY public.items FROM STDIN")
            .await?;
        copy.send(bytes::Bytes::from_static(b"2\n")).await?;
    }
    drop(session);
    let id: i32 = tokio::time::timeout(Duration::from_secs(5), async {
        observer
            .client()
            .query_one("SELECT id FROM public.items FOR UPDATE", &[])
            .await
            .map(|row| row.get(0))
    })
    .await??;
    assert_eq!(id, 1);
    Ok(())
}
