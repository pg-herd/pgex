use anyhow::{Context, Result, ensure};
use pg_dump_planner::{Profile, SchemaPlan, SourceCopyTable, SourceRelation, SourceTableLayout};
use prost::Message;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

// The child inherits the write end of the planner reply pipe on this descriptor.
pub(super) const PLANNER_REPLY_FD: i32 = 3;

#[derive(Message)]
pub(super) struct Startup {
    #[prost(enumeration = "Profile", tag = "5")]
    pub(super) profile: i32,
    #[prost(message, repeated, tag = "7")]
    pub(super) selected: Vec<SelectedTable>,
    // Resolved credentials travel only through the private startup pipe.
    #[prost(string, tag = "2")]
    pub(super) conninfo: String,
    #[prost(uint32, tag = "8")]
    pub(super) transaction_timeout_ms: u32,
    #[prost(uint32, tag = "9")]
    pub(super) idle_in_transaction_timeout_ms: u32,
    #[prost(uint32, tag = "10")]
    pub(super) lock_wait_timeout_ms: u32,
    #[prost(uint32, tag = "11")]
    pub(super) client_connection_check_interval_ms: u32,
}

#[derive(Message)]
pub(super) struct SelectedTable {
    #[prost(string, tag = "1")]
    pub(super) schema: String,
    #[prost(string, tag = "2")]
    pub(super) name: String,
}

#[derive(Message)]
pub(super) struct PlannerReply {
    #[prost(oneof = "PlanOutcome", tags = "1, 2")]
    pub(super) outcome: Option<PlanOutcome>,
}

#[derive(prost::Oneof)]
pub(super) enum PlanOutcome {
    #[prost(message, tag = "1")]
    Plan(Box<FinishedPlan>),
    #[prost(string, tag = "2")]
    Failure(String),
}

#[derive(Message)]
pub(super) struct FinishedPlan {
    #[prost(message, required, tag = "1")]
    pub(super) actions: SchemaPlan,
    #[prost(fixed64, tag = "2")]
    pub(super) startup_received: u64,
    #[prost(fixed64, tag = "3")]
    pub(super) connected: u64,
    #[prost(fixed64, tag = "4")]
    pub(super) discovery_start: u64,
    #[prost(fixed64, tag = "5")]
    pub(super) sort_start: u64,
    #[prost(fixed64, tag = "6")]
    pub(super) actions_start: u64,
    #[prost(fixed64, tag = "7")]
    pub(super) actions_ready: u64,
    #[prost(message, repeated, tag = "8")]
    pub(super) table_layouts: Vec<SourceTableLayout>,
    #[prost(message, repeated, tag = "9")]
    pub(super) copy_tables: Vec<SourceCopyTable>,
    #[prost(message, repeated, tag = "10")]
    pub(super) matched_relations: Vec<SourceRelation>,
    #[prost(string, tag = "11")]
    pub(super) snapshot_id: String,
    #[prost(int32, tag = "12")]
    pub(super) backend_pid: i32,
    #[prost(bool, tag = "13")]
    pub(super) standby: bool,
}

#[derive(Message)]
pub(super) struct ReleaseSourceLocks {}

pub(super) async fn write_message(
    out: &mut (impl AsyncWrite + Unpin),
    msg: &impl Message,
) -> Result<()> {
    let bytes = msg.encode_to_vec();
    out.write_u64(bytes.len() as u64).await?;
    out.write_all(&bytes).await?;
    Ok(out.flush().await?)
}

pub(super) async fn read_frame<M: Message + Default>(
    input: &mut (impl AsyncRead + Unpin),
) -> Result<Option<M>> {
    let mut header = [0; 8];
    if input.read(&mut header[..1]).await? == 0 {
        return Ok(None);
    }
    input
        .read_exact(&mut header[1..])
        .await
        .context("Incomplete planner frame header")?;
    let len = u64::from_be_bytes(header);
    let mut bytes = Vec::new();
    input.take(len).read_to_end(&mut bytes).await?;
    ensure!(
        bytes.len() as u64 == len,
        "Incomplete planner frame payload"
    );
    Ok(Some(M::decode(bytes.as_slice())?))
}
