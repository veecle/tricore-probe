//! Helper module to abstract over transactions
//!
//! TODO What is the significance of transactions in the MCD library? This module
//! is currently not part of the public API, should/must we change that? E.g. are
//! transactions executed in an atomic order?

use crate::mcd_bindings::{mcd_addr_st, mcd_tx_st, MCD_TX_AT_R, MCD_TX_AT_W, MCD_TX_OPT_DEFAULT};

#[derive(Clone, Copy)]
pub enum Type {
    Read,
    Write,
}

impl Type {
    fn as_access_type(&self) -> u32 {
        match self {
            Type::Read => MCD_TX_AT_R as u32,
            Type::Write => MCD_TX_AT_W as u32,
        }
    }
}

/// Helper method to create a transaction
pub fn create_transaction(address: u64, transaction_type: Type, buffer: &mut [u8]) -> mcd_tx_st {
    mcd_tx_st {
        addr: mcd_addr_st {
            address,
            mem_space_id: 0,
            addr_space_id: 0,
            addr_space_type: 0,
        },
        access_type: transaction_type.as_access_type(),
        options: MCD_TX_OPT_DEFAULT as u32,
        access_width: 0,
        core_mode: 0,
        data: buffer.as_mut_ptr(),
        num_bytes: buffer.len() as u32,
        num_bytes_ok: 0,
    }
}

/// A rejected transfer never returns its partial read buffer as valid data.
#[derive(Debug, thiserror::Error)]
#[error("Transfer failed at {address:#x} after {completed} complete bytes: {reason}")]
pub struct TransferFailure {
    pub address: u64,
    pub completed: usize,
    pub requested: usize,
    pub reported_bytes: Option<usize>,
    pub reason: String,
}

pub(crate) fn transfer_chunks(
    address: u64,
    buffer: &mut [u8],
    payload: usize,
    width: Option<u8>,
    mut execute: impl FnMut(usize, u8, &mut [u8]) -> anyhow::Result<(u32, usize)>,
) -> anyhow::Result<()> {
    anyhow::ensure!(payload > 0, "Zero payload size");
    if let Some(width) = width {
        anyhow::ensure!(
            matches!(width, 1 | 2 | 4)
                && address % width as u64 == 0
                && buffer.len() % width as usize == 0
                && payload >= width as usize,
            "Invalid access width/alignment"
        );
    }
    if !buffer.is_empty() {
        address
            .checked_add((buffer.len() - 1) as u64)
            .ok_or_else(|| anyhow::anyhow!("Address range overflows"))?;
    }
    let mut offset = 0;
    while offset < buffer.len() {
        let remaining = (buffer.len() - offset).min(payload);
        let width = width.unwrap_or_else(|| {
            [4, 2, 1]
                .into_iter()
                .find(|&w| (address + offset as u64) % w as u64 == 0 && remaining >= w as usize)
                .unwrap()
        });
        let size = remaining / width as usize * width as usize;
        let result = execute(offset, width, &mut buffer[offset..offset + size]);
        match result {
            Ok((1, done)) if done == size => offset += size,
            other => {
                let (reported_bytes,reason) = match other {
                    Ok((transactions, bytes)) => (Some(bytes),format!("Incomplete MCD transaction: transactions={transactions}/1 bytes={bytes}/{size}")),
                    Err(error) => (None,format!("{error:#}")),
                };
                return Err(TransferFailure {
                    address: address + offset as u64,
                    completed: offset,
                    requested: buffer.len(),
                    reported_bytes,
                    reason,
                }
                .into());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn chunks_have_aligned_access_widths_and_correct_offsets() {
        let mut observed = Vec::new();
        transfer_chunks(1, &mut [0; 12], 5, None, |offset, width, chunk| {
            observed.push((offset, width, chunk.len()));
            Ok((1, chunk.len()))
        })
        .unwrap();
        assert_eq!(observed, [(0, 1, 5), (5, 2, 4), (9, 2, 2), (11, 1, 1)]);
    }
    #[test]
    fn rejects_partial_and_inconsistent_counts_without_retry() {
        for result in [(0, 4), (1, 2), (1, 5), (0, 0)] {
            let mut calls = 0;
            let error = transfer_chunks(0, &mut [0; 8], 4, None, |_, _, _| {
                calls += 1;
                Ok(result)
            })
            .unwrap_err();
            let failure = error.downcast_ref::<TransferFailure>().unwrap();
            assert_eq!(calls, 1);
            assert_eq!(failure.completed, 0);
            assert_eq!(failure.reported_bytes, Some(result.1));
        }
    }
    #[test]
    fn error_reports_prior_complete_chunks() {
        let error = transfer_chunks(0x1000, &mut [0; 8], 4, None, |offset, _, chunk| {
            if offset == 0 {
                Ok((1, chunk.len()))
            } else {
                anyhow::bail!("disconnected")
            }
        })
        .unwrap_err();
        let failure = error.downcast_ref::<TransferFailure>().unwrap();
        assert_eq!(failure.completed, 4);
        assert_eq!(failure.address, 0x1004);
    }
    #[test]
    fn explicit_width_rejects_unaligned_access_before_execution() {
        assert!(transfer_chunks(1, &mut [0; 4], 4, Some(4), |_, _, _| unreachable!()).is_err());
        assert!(transfer_chunks(0, &mut [0; 3], 4, Some(4), |_, _, _| unreachable!()).is_err());
    }
}
