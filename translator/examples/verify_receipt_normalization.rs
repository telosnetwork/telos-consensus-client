use eyre::{Context, Result};
use serde_json::json;
use std::fs;
use telos_translator_rs::block::TelosEVMBlock;
use telos_translator_rs::translator::{Translator, TranslatorConfig};
use tokio::sync::mpsc;

#[tokio::main]
async fn main() -> Result<()> {
    let config_path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "translator-config.toml".to_string());
    let config: TranslatorConfig = toml::from_str(
        &fs::read_to_string(&config_path)
            .wrap_err_with(|| format!("could not read {config_path}"))?,
    )
    .wrap_err("could not parse translator config")?;

    let (tx, mut rx) = mpsc::channel::<TelosEVMBlock>(config.final_message_channel_size);
    let collector = tokio::spawn(async move {
        let mut block_count = 0_u64;
        let mut last_block = None;
        let mut evidence = Vec::new();
        while let Some(block) = rx.recv().await {
            block_count += 1;
            last_block = Some((block.block_num, block.block_hash));
            if let Some(record) = block.receipt_normalization {
                evidence.push(record);
            }
        }
        (block_count, last_block, evidence)
    });

    Translator::new(config).launch(Some(tx)).await?;
    let (block_count, last_block, evidence) = collector.await?;
    let (last_block_number, last_block_hash) = last_block.unzip();
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "blocks_translated": block_count,
            "last_block_number": last_block_number,
            "last_block_hash": last_block_hash,
            "normalizations": evidence,
        }))?
    );
    Ok(())
}
