#![deny(unsafe_code, clippy::unwrap_used)]
#[cfg(feature = "std")]
use alloc::sync::Arc;
use alloc::{
    borrow::ToOwned,
    collections::BTreeSet,
    string::{String, ToString},
    vec::Vec,
};
#[cfg(feature = "std")]
use std::backtrace::Backtrace;
#[cfg(all(feature = "std", not(feature = "hashbrown")))]
use std::collections::HashMap;

#[cfg(feature = "hashbrown")]
use hashbrown::HashMap;
use log::{log, Level};

#[cfg(feature = "visualizer")]
pub(crate) mod visualizer;

use super::{AllocationReport, AllocationType, SubAllocator, SubAllocatorBase};
use crate::{AllocationError, Result};

/// A free chunk's position in the best-fit search: smallest first, then lowest
/// chunk ID, so equal candidates are chosen deterministically. The (size, ID)
/// key and lowest-ID policy are adopted from Sargun Vohra's #320.
type FreeKey = (u64, core::num::NonZeroU64);

fn align_down(val: u64, alignment: u64) -> u64 {
    val & !(alignment - 1u64)
}

fn align_up(val: u64, alignment: u64) -> u64 {
    align_down(val + alignment - 1u64, alignment)
}

#[derive(Debug)]
pub(crate) struct MemoryChunk {
    pub(crate) chunk_id: core::num::NonZeroU64,
    pub(crate) size: u64,
    pub(crate) offset: u64,
    pub(crate) allocation_type: AllocationType,
    pub(crate) name: Option<String>,
    /// Only used if [`crate::AllocatorDebugSettings::store_stack_traces`] is [`true`]
    #[cfg(feature = "std")]
    pub(crate) backtrace: Arc<Backtrace>,
    next: Option<core::num::NonZeroU64>,
    prev: Option<core::num::NonZeroU64>,
}

#[derive(Debug)]
pub struct FreeListAllocator {
    size: u64,
    allocated: u64,
    pub(crate) chunk_id_counter: u64,
    pub(crate) chunks: HashMap<core::num::NonZeroU64, MemoryChunk>,
    free_chunks: BTreeSet<FreeKey>,
}

/// Test if two suballocations will overlap the same page.
fn is_on_same_page(offset_a: u64, size_a: u64, offset_b: u64, page_size: u64) -> bool {
    let end_a = offset_a + size_a - 1;
    let end_page_a = align_down(end_a, page_size);
    let start_b = offset_b;
    let start_page_b = align_down(start_b, page_size);

    end_page_a == start_page_b
}

/// Test if two allocation types will be conflicting or not.
fn has_granularity_conflict(type0: AllocationType, type1: AllocationType) -> bool {
    if type0 == AllocationType::Free || type1 == AllocationType::Free {
        return false;
    }

    type0 != type1
}

impl FreeListAllocator {
    pub fn new(size: u64) -> Self {
        #[allow(clippy::unwrap_used)]
        let initial_chunk_id = core::num::NonZeroU64::new(1).unwrap();

        let mut chunks = HashMap::default();
        chunks.insert(
            initial_chunk_id,
            MemoryChunk {
                chunk_id: initial_chunk_id,
                size,
                offset: 0,
                allocation_type: AllocationType::Free,
                name: None,
                #[cfg(feature = "std")]
                backtrace: Arc::new(Backtrace::disabled()),
                prev: None,
                next: None,
            },
        );

        let mut free_chunks = BTreeSet::new();
        free_chunks.insert((size, initial_chunk_id));

        Self {
            size,
            allocated: 0,
            // 0 is not allowed as a chunk ID, 1 is used by the initial chunk, next chunk is going to be 2.
            // The system well take the counter as the ID, and the increment the counter.
            chunk_id_counter: 2,
            chunks,
            free_chunks,
        }
    }

    /// Generates a new unique chunk ID
    fn get_new_chunk_id(&mut self) -> Result<core::num::NonZeroU64> {
        if self.chunk_id_counter == u64::MAX {
            // End of chunk id counter reached, no more allocations are possible.
            return Err(AllocationError::OutOfMemory);
        }

        let id = self.chunk_id_counter;
        self.chunk_id_counter += 1;
        core::num::NonZeroU64::new(id).ok_or_else(|| {
            AllocationError::Internal("New chunk id was 0, which is not allowed.".into())
        })
    }
    /// Removes `chunk` from the free index; returns whether it was listed.
    fn unlist(&mut self, chunk: &MemoryChunk) -> bool {
        self.free_chunks.remove(&(chunk.size, chunk.chunk_id))
    }
    /// Merges two adjacent chunks. Right chunk will be merged into the left chunk
    fn merge_free_chunks(
        &mut self,
        chunk_left: core::num::NonZeroU64,
        chunk_right: core::num::NonZeroU64,
    ) -> Result<()> {
        // Gather data from right chunk and remove it
        let (right_size, right_next) = {
            let chunk = self.chunks.remove(&chunk_right).ok_or_else(|| {
                AllocationError::Internal("Chunk ID not present in chunk list.".into())
            })?;
            self.unlist(&chunk);

            (chunk.size, chunk.next)
        };

        // Merge into left chunk
        {
            let chunk = self.chunks.get_mut(&chunk_left).ok_or_else(|| {
                AllocationError::Internal("Chunk ID not present in chunk list.".into())
            })?;
            let listed = self.free_chunks.remove(&(chunk.size, chunk.chunk_id));
            chunk.next = right_next;
            chunk.size += right_size;
            if listed {
                self.free_chunks.insert((chunk.size, chunk.chunk_id));
            }
        }

        // Patch pointers
        if let Some(right_next) = right_next {
            let chunk = self.chunks.get_mut(&right_next).ok_or_else(|| {
                AllocationError::Internal("Chunk ID not present in chunk list.".into())
            })?;
            chunk.prev = Some(chunk_left);
        }

        Ok(())
    }
}

impl SubAllocatorBase for FreeListAllocator {}
impl SubAllocator for FreeListAllocator {
    fn allocate(
        &mut self,
        size: u64,
        alignment: u64,
        allocation_type: AllocationType,
        granularity: u64,
        name: &str,
        #[cfg(feature = "std")] backtrace: Arc<Backtrace>,
    ) -> Result<(u64, core::num::NonZeroU64)> {
        let free_size = self.size - self.allocated;
        if size > free_size {
            return Err(AllocationError::OutOfMemory);
        }

        let mut best_fit_id: Option<core::num::NonZeroU64> = None;
        let mut best_offset = 0u64;
        let mut best_aligned_size = 0u64;
        let mut best_chunk_size = 0u64;

        // Candidates in (size, chunk ID) order: the first that fits is the best fit.
        let candidates = self.free_chunks.range((size, core::num::NonZeroU64::MIN)..);
        for &(_, current_chunk_id) in candidates {
            let current_chunk = self.chunks.get(&current_chunk_id).ok_or_else(|| {
                AllocationError::Internal(
                    "Chunk ID in free list is not present in chunk list.".into(),
                )
            })?;

            if current_chunk.size < size {
                continue;
            }

            let mut offset = align_up(current_chunk.offset, alignment);

            if let Some(prev_idx) = current_chunk.prev {
                let previous = self.chunks.get(&prev_idx).ok_or_else(|| {
                    AllocationError::Internal("Invalid previous chunk reference.".into())
                })?;
                if is_on_same_page(previous.offset, previous.size, offset, granularity)
                    && has_granularity_conflict(previous.allocation_type, allocation_type)
                {
                    offset = align_up(offset, granularity);
                }
            }

            let padding = offset - current_chunk.offset;
            let aligned_size = padding + size;

            if aligned_size > current_chunk.size {
                continue;
            }

            if let Some(next_idx) = current_chunk.next {
                let next = self.chunks.get(&next_idx).ok_or_else(|| {
                    AllocationError::Internal("Invalid next chunk reference.".into())
                })?;
                if is_on_same_page(offset, size, next.offset, granularity)
                    && has_granularity_conflict(allocation_type, next.allocation_type)
                {
                    continue;
                }
            }

            best_fit_id = Some(current_chunk_id);
            best_aligned_size = aligned_size;
            best_offset = offset;
            best_chunk_size = current_chunk.size;
            break;
        }

        let first_fit_id = best_fit_id.ok_or(AllocationError::OutOfMemory)?;

        let chunk_id = if best_chunk_size > best_aligned_size {
            let new_chunk_id = self.get_new_chunk_id()?;

            let new_chunk = {
                let free_chunk = self.chunks.get_mut(&first_fit_id).ok_or_else(|| {
                    AllocationError::Internal("Chunk ID must be in chunk list.".into())
                })?;
                let old_key = (free_chunk.size, first_fit_id);
                let new_chunk = MemoryChunk {
                    chunk_id: new_chunk_id,
                    size: best_aligned_size,
                    offset: free_chunk.offset,
                    allocation_type,
                    name: Some(name.to_string()),
                    #[cfg(feature = "std")]
                    backtrace,
                    prev: free_chunk.prev,
                    next: Some(first_fit_id),
                };

                free_chunk.prev = Some(new_chunk.chunk_id);
                free_chunk.offset += best_aligned_size;
                free_chunk.size -= best_aligned_size;
                self.free_chunks.insert((free_chunk.size, first_fit_id));
                self.free_chunks.remove(&old_key);
                new_chunk
            };

            if let Some(prev_id) = new_chunk.prev {
                let prev_chunk = self.chunks.get_mut(&prev_id).ok_or_else(|| {
                    AllocationError::Internal("Invalid previous chunk reference.".into())
                })?;
                prev_chunk.next = Some(new_chunk.chunk_id);
            }

            self.chunks.insert(new_chunk_id, new_chunk);

            new_chunk_id
        } else {
            let chunk = self
                .chunks
                .get_mut(&first_fit_id)
                .ok_or_else(|| AllocationError::Internal("Invalid chunk reference.".into()))?;

            chunk.allocation_type = allocation_type;
            chunk.name = Some(name.to_string());
            #[cfg(feature = "std")]
            {
                chunk.backtrace = backtrace;
            }
            let key = (chunk.size, first_fit_id);

            self.free_chunks.remove(&key);

            first_fit_id
        };

        self.allocated += best_aligned_size;

        Ok((best_offset, chunk_id))
    }

    fn free(&mut self, chunk_id: Option<core::num::NonZeroU64>) -> Result<()> {
        let chunk_id = chunk_id
            .ok_or_else(|| AllocationError::Internal("Chunk ID must be a valid value.".into()))?;

        let (next_id, prev_id) = {
            let chunk = self.chunks.get_mut(&chunk_id).ok_or_else(|| {
                AllocationError::Internal(
                    "Attempting to free chunk that is not in chunk list.".into(),
                )
            })?;
            chunk.allocation_type = AllocationType::Free;
            chunk.name = None;
            #[cfg(feature = "std")]
            {
                chunk.backtrace = Arc::new(Backtrace::disabled());
            }

            self.allocated -= chunk.size;

            (chunk.next, chunk.prev)
        };

        if let Some(next_id) = next_id {
            if self.chunks[&next_id].allocation_type == AllocationType::Free {
                self.merge_free_chunks(chunk_id, next_id)?;
            }
        }

        // Merging into a free predecessor re-keys it; otherwise list the freed chunk.
        let merged_into_prev = match prev_id {
            Some(prev_id) if self.chunks[&prev_id].allocation_type == AllocationType::Free => {
                self.merge_free_chunks(prev_id, chunk_id)?;
                true
            }
            _ => false,
        };
        if !merged_into_prev {
            let chunk = &self.chunks[&chunk_id];
            self.free_chunks.insert((chunk.size, chunk_id));
        }
        Ok(())
    }

    fn rename_allocation(
        &mut self,
        chunk_id: Option<core::num::NonZeroU64>,
        name: &str,
    ) -> Result<()> {
        let chunk_id = chunk_id
            .ok_or_else(|| AllocationError::Internal("Chunk ID must be a valid value.".into()))?;

        let chunk = self.chunks.get_mut(&chunk_id).ok_or_else(|| {
            AllocationError::Internal(
                "Attempting to rename chunk that is not in chunk list.".into(),
            )
        })?;

        if chunk.allocation_type == AllocationType::Free {
            return Err(AllocationError::Internal(
                "Attempting to rename a freed allocation.".into(),
            ));
        }

        chunk.name = Some(name.into());

        Ok(())
    }

    fn report_memory_leaks(
        &self,
        log_level: Level,
        memory_type_index: usize,
        memory_block_index: usize,
    ) {
        for (chunk_id, chunk) in self.chunks.iter() {
            if chunk.allocation_type == AllocationType::Free {
                continue;
            }
            let empty = "".to_string();
            let name = chunk.name.as_ref().unwrap_or(&empty);
            let backtrace_info;
            #[cfg(feature = "std")]
            {
                // TODO: Allocation could be avoided here if https://github.com/rust-lang/rust/pull/139135 is merged and stabilized.
                backtrace_info = format!(
                    ",
        backtrace: {}",
                    chunk.backtrace
                )
            }
            #[cfg(not(feature = "std"))]
            {
                backtrace_info = ""
            }
            log!(
                log_level,
                r#"leak detected: {{
    memory type: {}
    memory block: {}
    chunk: {{
        chunk_id: {},
        size: 0x{:x},
        offset: 0x{:x},
        allocation_type: {:?},
        name: {}{backtrace_info}
    }}
}}"#,
                memory_type_index,
                memory_block_index,
                chunk_id,
                chunk.size,
                chunk.offset,
                chunk.allocation_type,
                name,
            );
        }
    }

    fn report_allocations(&self) -> Vec<AllocationReport> {
        self.chunks
            .iter()
            .filter(|(_key, chunk)| chunk.allocation_type != AllocationType::Free)
            .map(|(_key, chunk)| AllocationReport {
                name: chunk
                    .name
                    .clone()
                    .unwrap_or_else(|| "<Unnamed FreeList allocation>".to_owned()),
                offset: chunk.offset,
                size: chunk.size,
                #[cfg(feature = "visualizer")]
                backtrace: chunk.backtrace.clone(),
            })
            .collect::<Vec<_>>()
    }

    fn allocated(&self) -> u64 {
        self.allocated
    }

    fn supports_general_allocations(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use alloc::collections::BTreeSet;

    const KIB: u64 = 1024;

    fn allocate(
        a: &mut FreeListAllocator,
        size: u64,
        alignment: u64,
        ty: AllocationType,
        granularity: u64,
    ) -> Result<(u64, core::num::NonZeroU64)> {
        a.allocate(
            size,
            alignment,
            ty,
            granularity,
            "free list test",
            #[cfg(feature = "std")]
            Arc::new(Backtrace::disabled()),
        )
    }

    /// Exhaustive best fit: the smallest free chunk that can hold the request,
    /// lowest chunk ID among equal sizes. Returns the allocation offset.
    fn reference(
        a: &FreeListAllocator,
        size: u64,
        alignment: u64,
        ty: AllocationType,
        granularity: u64,
    ) -> Option<u64> {
        if size > a.size - a.allocated {
            return None;
        }
        let mut best: Option<(u64, u64, u64)> = None;
        for chunk in a.chunks.values() {
            if chunk.allocation_type != AllocationType::Free || chunk.size < size {
                continue;
            }
            let mut offset = align_up(chunk.offset, alignment);
            if let Some(prev) = chunk.prev.map(|id| &a.chunks[&id]) {
                if is_on_same_page(prev.offset, prev.size, offset, granularity)
                    && has_granularity_conflict(prev.allocation_type, ty)
                {
                    offset = align_up(offset, granularity);
                }
            }
            if offset - chunk.offset + size > chunk.size {
                continue;
            }
            if let Some(next) = chunk.next.map(|id| &a.chunks[&id]) {
                if is_on_same_page(offset, size, next.offset, granularity)
                    && has_granularity_conflict(ty, next.allocation_type)
                {
                    continue;
                }
            }
            let key = (chunk.size, chunk.chunk_id.get(), offset);
            if best.map_or(true, |b| (key.0, key.1) < (b.0, b.1)) {
                best = Some(key);
            }
        }
        best.map(|b| b.2)
    }

    /// The free index lists exactly the free chunks under their current keys,
    /// and the chunks tile the block in address order without adjacent free chunks.
    fn check(a: &FreeListAllocator) {
        let free: BTreeSet<_> = a
            .chunks
            .values()
            .filter(|c| c.allocation_type == AllocationType::Free)
            .map(|c| (c.size, c.chunk_id))
            .collect();
        assert_eq!(free, a.free_chunks);
        let mut id = a
            .chunks
            .values()
            .find(|c| c.prev.is_none())
            .map(|c| c.chunk_id);
        let (mut offset, mut allocated, mut previous_free) = (0, 0, false);
        while let Some(chunk) = id.map(|id| &a.chunks[&id]) {
            assert_eq!(chunk.offset, offset);
            let is_free = chunk.allocation_type == AllocationType::Free;
            assert!(
                !(is_free && previous_free),
                "adjacent free chunks must be merged"
            );
            if !is_free {
                allocated += chunk.size;
            }
            previous_free = is_free;
            offset += chunk.size;
            id = chunk.next;
        }
        assert_eq!(offset, a.size);
        assert_eq!(allocated, a.allocated);
    }

    #[test]
    fn equal_sized_holes_are_reused_lowest_chunk_id_first() {
        let mut a = FreeListAllocator::new(64 * KIB);
        let chunks: Vec<_> = (0..16)
            .map(|_| allocate(&mut a, 4 * KIB, 1, AllocationType::Linear, 1).unwrap())
            .collect();
        for &(_, id) in chunks.iter().skip(1).step_by(2) {
            a.free(Some(id)).unwrap();
        }
        check(&a);
        // Each allocation must take the equal-sized hole with the lowest chunk ID.
        for _ in 0..8 {
            let expected = a
                .chunks
                .values()
                .filter(|c| c.allocation_type == AllocationType::Free && c.size == 4 * KIB)
                .min_by_key(|c| c.chunk_id.get())
                .map(|c| c.offset);
            let (offset, _) = allocate(&mut a, 4 * KIB, 1, AllocationType::Linear, 1).unwrap();
            assert_eq!(Some(offset), expected);
        }
        check(&a);
    }

    #[test]
    fn indexed_best_fit_matches_exhaustive_search_under_churn() {
        let mut a = FreeListAllocator::new(64 * 1024 * KIB);
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut live = Vec::new();
        for _ in 0..8_000 {
            if live.is_empty() || next() % 100 < 55 {
                let size = 1 + next() % (1 << (6 + next() % 14));
                let alignment = 1 << (next() % 13);
                let granularity = [1, 1024, 64 * KIB][(next() % 3) as usize];
                let ty = if next() % 4 == 0 {
                    AllocationType::NonLinear
                } else {
                    AllocationType::Linear
                };
                let expected = reference(&a, size, alignment, ty, granularity);
                match allocate(&mut a, size, alignment, ty, granularity) {
                    Ok((offset, id)) => {
                        assert_eq!(Some(offset), expected);
                        live.push(id);
                    }
                    Err(AllocationError::OutOfMemory) => assert_eq!(expected, None),
                    Err(error) => panic!("{error}"),
                }
            } else {
                let index = (next() as usize) % live.len();
                a.free(Some(live.swap_remove(index))).unwrap();
            }
            check(&a);
        }
        for id in live {
            a.free(Some(id)).unwrap();
        }
        check(&a);
        assert_eq!(a.free_chunks.len(), 1);
    }
}
