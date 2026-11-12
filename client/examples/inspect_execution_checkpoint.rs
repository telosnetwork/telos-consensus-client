use eyre::{eyre, Result};
use telos_consensus_client::data::Database;

fn main() -> Result<()> {
    let path = std::env::args()
        .nth(1)
        .ok_or_else(|| eyre!("usage: inspect_execution_checkpoint <database-path>"))?;
    let checkpoint = Database::open(&path)?
        .get_execution_checkpoint()?
        .ok_or_else(|| eyre!("database has no canonical execution checkpoint"))?;
    println!("{}", serde_json::to_string_pretty(&checkpoint)?);
    Ok(())
}
