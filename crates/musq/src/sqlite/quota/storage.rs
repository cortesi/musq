//! Per-operation storage for SQLite's private files. Charge full blocks,
//! including holes. A truncation frees complete blocks immediately.

use libsqlite3_sys::{SQLITE_FULL, SQLITE_NOMEM};

use crate::SandboxWork;

/// Match the ordinary SQLite page size even for partial writes.
const BLOCK: usize = 4096;

/// One anonymous file. SQLite serializes access to each file.
pub(super) struct Storage {
    /// Each open file owns its budget until xClose.
    quota: SandboxWork,
    /// Fixed blocks avoid copying a whole file to grow it.
    blocks: Vec<Vec<u8>>,
    /// Logical end of file, including a partial final block.
    pub(super) len: usize,
}

impl Storage {
    /// Opening an empty file consumes no blocks.
    pub(super) fn new(quota: SandboxWork) -> Self {
        Self {
            quota,
            blocks: Vec::new(),
            len: 0,
        }
    }

    /// Release all charges if any allocation fails.
    fn grow(&mut self, count: usize) -> Result<(), i32> {
        let before = self.blocks.len();
        let charge = (count - before) as u64 * BLOCK as u64;
        if !self.quota.acquire_temp(charge) {
            return Err(SQLITE_FULL);
        }
        let result = self.allocate(count);
        if result.is_err() {
            self.blocks.truncate(before);
            self.quota.release_temp(charge);
        }
        result
    }

    /// Allocate exactly one zero-filled page per block.
    fn allocate(&mut self, count: usize) -> Result<(), i32> {
        self.blocks
            .try_reserve_exact(count - self.blocks.len())
            .map_err(|_| SQLITE_NOMEM)?;
        while self.blocks.len() < count {
            let mut block = Vec::new();
            block.try_reserve_exact(BLOCK).map_err(|_| SQLITE_NOMEM)?;
            block.resize(BLOCK, 0);
            self.blocks.push(block);
        }
        Ok(())
    }

    /// Release truncated blocks before other files reuse their budget.
    fn release(&mut self, count: usize) {
        let charge = (self.blocks.len() - count) as u64 * BLOCK as u64;
        self.blocks.truncate(count);
        self.quota.release_temp(charge);
    }

    /// Clear a partial tail so regrowth cannot reveal old data.
    pub(super) fn resize(&mut self, len: usize) -> Result<(), i32> {
        let count = len.div_ceil(BLOCK);
        if len < self.len {
            self.release(count);
            if !len.is_multiple_of(BLOCK) {
                self.blocks[len / BLOCK][len % BLOCK..].fill(0);
            }
        } else if count > self.blocks.len() {
            self.grow(count)?;
        }
        self.len = len;
        Ok(())
    }

    /// Return the number of bytes present before EOF.
    pub(super) fn read(&self, mut offset: usize, out: &mut [u8]) -> usize {
        let count = self.len.saturating_sub(offset).min(out.len());
        let mut copied = 0;
        while copied < count {
            let block = &self.blocks[offset / BLOCK][offset % BLOCK..];
            let n = block.len().min(count - copied);
            out[copied..copied + n].copy_from_slice(&block[..n]);
            copied += n;
            offset += n;
        }
        count
    }

    /// Reserve the complete extent before copying any input.
    pub(super) fn write(&mut self, mut offset: usize, mut data: &[u8]) -> Result<(), i32> {
        let end = offset.checked_add(data.len()).ok_or(SQLITE_FULL)?;
        if end > self.len {
            self.resize(end)?;
        }
        while !data.is_empty() {
            let block = &mut self.blocks[offset / BLOCK][offset % BLOCK..];
            let n = block.len().min(data.len());
            block[..n].copy_from_slice(&data[..n]);
            data = &data[n..];
            offset += n;
        }
        Ok(())
    }
}

impl Drop for Storage {
    fn drop(&mut self) {
        self.release(0);
    }
}
