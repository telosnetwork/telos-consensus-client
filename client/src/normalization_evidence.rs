use eyre::{eyre, Context, Result};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};
use telos_translator_rs::canonical_receipts::ReceiptNormalizationEvidence;

const MAX_EVIDENCE_BYTES: usize = 1024 * 1024;

pub struct NormalizationEvidenceStore {
    directory: PathBuf,
}

impl NormalizationEvidenceStore {
    pub fn new(directory: &Path) -> Result<Self> {
        if !directory.is_absolute() {
            return Err(eyre!(
                "receipt normalization evidence directory must be absolute"
            ));
        }
        fs::create_dir_all(directory)
            .wrap_err("failed to create receipt normalization evidence directory")?;
        let metadata = fs::symlink_metadata(directory)
            .wrap_err("failed to inspect receipt normalization evidence directory")?;
        if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
            return Err(eyre!(
                "receipt normalization evidence path must be a real directory"
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(directory, fs::Permissions::from_mode(0o700))
                .wrap_err("failed to secure receipt normalization evidence directory")?;
        }
        Ok(Self {
            directory: directory.to_path_buf(),
        })
    }

    pub fn persist(&self, evidence: &ReceiptNormalizationEvidence) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(evidence)
            .wrap_err("failed to serialize receipt normalization evidence")?;
        if bytes.len() > MAX_EVIDENCE_BYTES {
            return Err(eyre!(
                "receipt normalization evidence exceeds {MAX_EVIDENCE_BYTES} bytes"
            ));
        }
        let hash = evidence.canonical_block_hash.to_string();
        let filename = format!(
            "{:010}-{}.json",
            evidence.evm_block_number,
            hash.strip_prefix("0x").unwrap_or(&hash)
        );
        let final_path = self.directory.join(&filename);
        if final_path.exists() {
            return verify_existing(&final_path, &bytes);
        }

        let temporary = self
            .directory
            .join(format!(".{filename}.{}.tmp", std::process::id()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options
                .mode(0o600)
                .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW);
        }
        let mut file = options
            .open(&temporary)
            .wrap_err("failed to create temporary receipt normalization evidence")?;
        let write_result = (|| -> Result<()> {
            file.write_all(&bytes)
                .wrap_err("failed to write receipt normalization evidence")?;
            file.write_all(b"\n")
                .wrap_err("failed to terminate receipt normalization evidence")?;
            file.sync_all()
                .wrap_err("failed to sync receipt normalization evidence")?;
            Ok(())
        })();
        drop(file);
        if let Err(error) = write_result {
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }

        match fs::hard_link(&temporary, &final_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                verify_existing(&final_path, &bytes)?;
            }
            Err(error) => {
                let _ = fs::remove_file(&temporary);
                return Err(error).wrap_err("failed to publish receipt normalization evidence");
            }
        }
        fs::remove_file(&temporary)
            .wrap_err("failed to remove temporary receipt normalization evidence")?;
        File::open(&self.directory)
            .and_then(|directory| directory.sync_all())
            .wrap_err("failed to sync receipt normalization evidence directory")?;
        Ok(())
    }
}

fn verify_existing(path: &Path, expected: &[u8]) -> Result<()> {
    let metadata = fs::symlink_metadata(path)
        .wrap_err("failed to inspect existing receipt normalization evidence")?;
    if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
        return Err(eyre!(
            "existing receipt normalization evidence is not a regular file"
        ));
    }
    if metadata.len() > (MAX_EVIDENCE_BYTES + 1) as u64 {
        return Err(eyre!(
            "existing receipt normalization evidence is too large"
        ));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW);
    }
    let mut actual = Vec::with_capacity(metadata.len() as usize);
    options
        .open(path)
        .and_then(|mut file| file.read_to_end(&mut actual))
        .wrap_err("failed to read existing receipt normalization evidence")?;
    if actual.last() == Some(&b'\n') {
        actual.pop();
    }
    if actual != expected {
        return Err(eyre!(
            "existing receipt normalization evidence conflicts with accepted block"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::B256;
    use std::time::{SystemTime, UNIX_EPOCH};
    use telos_translator_rs::canonical_receipts::ReceiptGasNormalization;

    fn temporary_directory() -> PathBuf {
        std::env::temp_dir().join(format!(
            "telos-normalization-evidence-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn evidence() -> ReceiptNormalizationEvidence {
        ReceiptNormalizationEvidence {
            schema: "telos-receipt-normalization/v1".to_string(),
            evm_block_number: 182_376_723,
            native_block_number: 182_376_759,
            native_block_hash: "native".to_string(),
            canonical_block_hash: B256::repeat_byte(0x42),
            reference_client_version: "reth/v1".to_string(),
            reference_transactions_matched: true,
            transactions: vec![ReceiptGasNormalization {
                transaction_hash: B256::repeat_byte(0x24),
                transaction_index: 0,
                ship_transaction_gas_used: 108_744,
                canonical_transaction_gas_used: 93_744,
                refund_delta: 15_000,
                ship_cumulative_gas_used: 108_744,
                canonical_cumulative_gas_used: 93_744,
            }],
            recovered_receipts: vec![],
        }
    }

    #[test]
    fn evidence_persistence_is_idempotent_and_conflicts_fail_closed() {
        let directory = temporary_directory();
        let store = NormalizationEvidenceStore::new(&directory).unwrap();
        let evidence = evidence();
        store.persist(&evidence).unwrap();
        store.persist(&evidence).unwrap();

        let mut conflict = evidence;
        conflict.transactions[0].canonical_transaction_gas_used -= 1;
        assert!(store.persist(&conflict).is_err());
        fs::remove_dir_all(directory).unwrap();
    }
}
