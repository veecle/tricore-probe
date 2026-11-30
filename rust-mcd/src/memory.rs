//! Abstracts over memory spaces and blocks within.
//!
//! TODO The implementations in this module are poorly documented (due to my
//! poor understanding of the concept) and mostly untested.
#![allow(dead_code)]
use std::{ffi::CStr, fmt::Debug, ptr};

use anyhow::Context;

use crate::{
    core::Core,
    error::expect_error,
    mcd_bindings::{mcd_memblock_st, mcd_memspace_st, MCD_MEM_BLOCK_NOPARENT},
    MCD_LIB,
};

pub struct MemorySpace<'a> {
    inner: mcd_memspace_st,
    core: &'a Core<'a>,
}

impl<'a> MemorySpace<'a> {
    pub fn get_all(core: &'a Core) -> Vec<MemorySpace<'a>> {
        let mut query_spaces = 0;
        let result = unsafe {
            MCD_LIB.mcd_qry_mem_spaces_f(core.core.as_ptr(), 0, &mut query_spaces, ptr::null_mut())
        };
        assert_eq!(result, 0);

        println!("Found {:?} spaces", query_spaces);
        let mut reserved_spaces = Vec::new();
        for _ in 0..query_spaces {
            reserved_spaces.push(mcd_memspace_st::default())
        }

        let result = unsafe {
            MCD_LIB.mcd_qry_mem_spaces_f(
                core.core.as_ptr(),
                0,
                &mut query_spaces,
                reserved_spaces.as_mut_ptr(),
            )
        };
        assert_eq!(result, 0);

        reserved_spaces
            .into_iter()
            .map(|inner| MemorySpace { inner, core })
            .collect()
    }

    pub fn get_blocks(&self) -> anyhow::Result<Vec<MemoryBlock<'_>>> {
        log::trace!("Querying for the number of memory spaces");

        let mut result_block_count = 0;

        let result = unsafe {
            MCD_LIB.mcd_qry_mem_blocks_f(
                self.core.core.as_ptr(),
                self.inner.mem_space_id,
                0,
                &mut result_block_count,
                ptr::null_mut(),
            )
        };

        if result != 0 {
            return Err(expect_error(Some(self.core)))
                .with_context(|| "MCD library reported an error");
        }

        log::trace!(
            "Querying additional information for {:?} blocks",
            result_block_count
        );

        let mut reserved_spaces = vec![mcd_memblock_st::default(); result_block_count as usize];

        let result = unsafe {
            MCD_LIB.mcd_qry_mem_blocks_f(
                self.core.core.as_ptr(),
                self.inner.mem_space_id,
                0,
                &mut result_block_count,
                reserved_spaces.as_mut_ptr(),
            )
        };
        if result != 0 {
            return Err(expect_error(Some(self.core)))
                .with_context(|| "MCD library reported an error");
        }

        Ok(reserved_spaces
            .into_iter()
            .map(|inner| MemoryBlock {
                inner,
                core: self.core,
            })
            .collect())
    }

    /// Returns the name of this space as reported from the debug
    /// controller.
    pub fn get_name(&self) -> &str {
        unsafe { CStr::from_ptr(&self.inner.mem_space_name[0] as *const i8) }
            .to_str()
            .unwrap()
    }
}

impl Debug for MemorySpace<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemorySpace")
            .field("space_id", &self.inner.mem_space_id)
            .field("space_name", &self.get_name())
            .field("min_address", &format_args!("{:#X}", self.inner.min_addr))
            .field("max_address", &format_args!("{:#X}", self.inner.max_addr))
            .field("count_inner_blocks", &self.inner.num_mem_blocks)
            .finish()
    }
}

pub struct MemoryBlock<'a> {
    core: &'a Core<'a>,
    inner: mcd_memblock_st,
}

impl MemoryBlock<'_> {
    pub fn parent(&self) -> Option<u32> {
        if self.inner.parent_id == MCD_MEM_BLOCK_NOPARENT {
            None
        } else {
            Some(self.inner.parent_id)
        }
    }

    /// Returns the name of this block as reported from the debug controller.
    pub fn name(&self) -> &str {
        unsafe { CStr::from_ptr(&self.inner.mem_block_name[0] as *const i8) }
            .to_str()
            .unwrap()
    }
}

impl Debug for MemoryBlock<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryBlock")
            .field("block_id", &self.inner.mem_block_id)
            .field("block_name", &self.name())
            .field("parent", &self.parent())
            .field("start", &self.inner.start_addr)
            .field("end", &self.inner.end_addr)
            .finish()
    }
}

/// Byte-addressable memory space reported by the driver.
#[derive(Clone, Debug)]
pub struct Region {
    pub id: u32,
    pub name: String,
    pub start: u64,
    pub end: u64,
    pub bits_per_unit: u32,
}

pub(crate) fn query_regions(core: &Core<'_>) -> anyhow::Result<Vec<Region>> {
    let mut count = 0;
    let rc =
        unsafe { MCD_LIB.mcd_qry_mem_spaces_f(core.core.as_ptr(), 0, &mut count, ptr::null_mut()) };
    if rc != 0 {
        return Err(expect_error(Some(core))).context("Cannot enumerate memory spaces");
    }
    anyhow::ensure!(
        count > 0 && count <= 4096,
        "Invalid memory space count: {count}"
    );
    let mut raw = vec![crate::mcd_bindings::mcd_memspace_st::default(); count as usize];
    let rc = unsafe {
        MCD_LIB.mcd_qry_mem_spaces_f(core.core.as_ptr(), 0, &mut count, raw.as_mut_ptr())
    };
    if rc != 0 {
        return Err(expect_error(Some(core))).context("Cannot read memory space descriptors");
    }
    anyhow::ensure!(
        count as usize <= raw.len(),
        "Memory spaces changed during query"
    );
    raw.truncate(count as usize);
    Ok(raw
        .into_iter()
        .map(|r| Region {
            id: r.mem_space_id,
            name: crate::discovery::name(&r.mem_space_name),
            start: r.min_addr,
            end: r.max_addr,
            bits_per_unit: r.bits_per_mau,
        })
        .collect())
}

pub(crate) fn resolve_region(
    regions: &[Region],
    address: u64,
    length: usize,
    space: Option<u32>,
) -> anyhow::Result<&Region> {
    anyhow::ensure!(length > 0, "Empty memory range");
    let end = address
        .checked_add((length - 1) as u64)
        .context("Address range overflows")?;
    let mut matching = regions.iter().filter(|r| {
        r.bits_per_unit == 8
            && r.start <= address
            && end <= r.end
            && space.map_or(true, |id| r.id == id)
    });
    let region = matching
        .next()
        .context("No byte-addressable MCD memory space covers the entire range")?;
    anyhow::ensure!(
        matching.next().is_none(),
        "Ambiguous memory space; specify space explicitly"
    );
    Ok(region)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn region(id: u32, start: u64, end: u64) -> Region {
        Region {
            id,
            name: String::new(),
            start,
            end,
            bits_per_unit: 8,
        }
    }
    #[test]
    fn resolve_checks_coverage_and_ambiguity() {
        let spaces = vec![region(1, 0, 255), region(2, 128, 511)];
        assert_eq!(resolve_region(&spaces, 0, 128, None).unwrap().id, 1);
        assert!(resolve_region(&spaces, 128, 4, None).is_err());
        assert_eq!(resolve_region(&spaces, 128, 4, Some(2)).unwrap().id, 2);
        assert!(resolve_region(&spaces, 250, 12, Some(1)).is_err());
        assert!(resolve_region(&spaces, u64::MAX, 2, None).is_err());
        assert!(resolve_region(&spaces, 0, 1, Some(7)).is_err());
    }
}
