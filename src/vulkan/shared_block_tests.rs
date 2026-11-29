#![allow(clippy::unwrap_used)]
//! Shared-block indexing through the public allocator API, against a stub driver.
//!
//! Every allocation is checked against a reference model of the full slot scan
//! that the index replaces: a shared request is placed in the highest-indexed
//! shared block with a large enough free range, otherwise in a new block at the
//! highest vacant slot; a dedicated request takes the lowest vacant slot.
use super::*;
use alloc::{collections::BTreeMap, vec::Vec};
use ash::vk::Handle;
use core::cell::RefCell;

const MIB: u64 = 1024 * 1024;
/// Fixed shared block size; larger requests get dedicated blocks.
const BLOCK: u64 = 8 * MIB;

#[derive(Default)]
struct Driver {
    next: u64,
    live: BTreeMap<u64, u64>,
}
thread_local! {
    static DRIVER: RefCell<Driver> = RefCell::new(Driver::default());
}

unsafe extern "system" fn allocate_memory(
    _: vk::Device,
    info: *const vk::MemoryAllocateInfo<'_>,
    _: *const vk::AllocationCallbacks<'_>,
    memory: *mut vk::DeviceMemory,
) -> vk::Result {
    DRIVER.with(|d| {
        let mut d = d.borrow_mut();
        d.next += 1;
        let id = d.next;
        d.live.insert(id, unsafe { (*info).allocation_size });
        unsafe { *memory = vk::DeviceMemory::from_raw(id) };
        vk::Result::SUCCESS
    })
}
unsafe extern "system" fn free_memory(
    _: vk::Device,
    memory: vk::DeviceMemory,
    _: *const vk::AllocationCallbacks<'_>,
) {
    DRIVER.with(|d| assert!(d.borrow_mut().live.remove(&memory.as_raw()).is_some()));
}
unsafe extern "system" fn memory_properties(
    _: vk::PhysicalDevice,
    out: *mut vk::PhysicalDeviceMemoryProperties,
) {
    let mut props = vk::PhysicalDeviceMemoryProperties {
        memory_type_count: 1,
        memory_heap_count: 1,
        ..Default::default()
    };
    props.memory_types[0] = vk::MemoryType {
        property_flags: vk::MemoryPropertyFlags::DEVICE_LOCAL,
        heap_index: 0,
    };
    props.memory_heaps[0] = vk::MemoryHeap {
        size: 1 << 40,
        flags: vk::MemoryHeapFlags::DEVICE_LOCAL,
    };
    unsafe { *out = props };
}
unsafe extern "system" fn device_properties(
    _: vk::PhysicalDevice,
    out: *mut vk::PhysicalDeviceProperties,
) {
    let mut props = vk::PhysicalDeviceProperties::default();
    props.limits.buffer_image_granularity = 1;
    props.limits.max_memory_allocation_count = u32::MAX;
    unsafe { *out = props };
}

fn allocator() -> Allocator {
    DRIVER.with(|d| *d.borrow_mut() = Driver::default());
    let instance = unsafe {
        ash::Instance::load_with(
            |name| match name.to_bytes() {
                b"vkGetPhysicalDeviceMemoryProperties" => (memory_properties as *const ()).cast(),
                b"vkGetPhysicalDeviceProperties" => (device_properties as *const ()).cast(),
                _ => core::ptr::null(),
            },
            vk::Instance::null(),
        )
    };
    let device = unsafe {
        ash::Device::load_with(
            |name| match name.to_bytes() {
                b"vkAllocateMemory" => (allocate_memory as *const ()).cast(),
                b"vkFreeMemory" => (free_memory as *const ()).cast(),
                _ => core::ptr::null(),
            },
            vk::Device::null(),
        )
    };
    Allocator::new(&AllocatorCreateDesc {
        instance,
        device,
        physical_device: vk::PhysicalDevice::from_raw(1),
        debug_settings: AllocatorDebugSettings::default(),
        buffer_device_address: false,
        allocation_sizes: AllocationSizes::new(BLOCK, BLOCK),
    })
    .unwrap()
}

/// Alignment and granularity are 1, so a request fits a block exactly when the
/// block has a free range at least as large.
fn request(size: u64) -> AllocationCreateDesc<'static> {
    AllocationCreateDesc {
        name: "shared block index test",
        requirements: vk::MemoryRequirements {
            size,
            alignment: 1,
            memory_type_bits: 1,
        },
        location: MemoryLocation::GpuOnly,
        linear: true,
        allocation_scheme: AllocationScheme::GpuAllocatorManaged,
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Slot {
    Vacant,
    Dedicated,
    /// A shared block and its largest free range.
    Shared(u64),
}

/// Checks the index and native ownership against the slots and returns their state.
fn slots(a: &Allocator) -> Vec<Slot> {
    let ty = &a.memory_types[0];
    let report = a.generate_report();
    let mut reported = report.blocks.iter();
    let state: Vec<_> = ty
        .memory_blocks
        .iter()
        .map(|slot| {
            let Some(block) = slot.as_ref() else {
                return Slot::Vacant;
            };
            let reported = reported.next().unwrap();
            assert_eq!(reported.size, block.size);
            if !block.sub_allocator.supports_general_allocations() {
                return Slot::Dedicated;
            }
            let mut used: Vec<_> = report.allocations[reported.allocations.clone()]
                .iter()
                .map(|a| (a.offset, a.offset + a.size))
                .collect();
            used.sort_unstable();
            let (mut cursor, mut largest) = (0, 0);
            for (start, end) in used {
                largest = largest.max(start - cursor);
                cursor = end;
            }
            Slot::Shared(largest.max(block.size - cursor))
        })
        .collect();
    assert!(reported.next().is_none());
    let shared: Vec<_> = (0..state.len())
        .filter(|&i| matches!(state[i], Slot::Shared(_)))
        .collect();
    let mut indexed: Vec<_> = ty.general_blocks.search_order().collect();
    indexed.reverse();
    assert_eq!(
        indexed, shared,
        "index must list exactly the live shared slots"
    );
    let live = state.iter().filter(|&&s| s != Slot::Vacant).count();
    assert_eq!(
        DRIVER.with(|d| d.borrow().live.len()),
        live,
        "native memory leaked or lost"
    );
    state
}

/// The slot the former full scan would choose for a request of `size`.
fn expected_slot(state: &[Slot], size: u64) -> usize {
    let vacant = || (0..state.len()).filter(|&i| state[i] == Slot::Vacant);
    if size > BLOCK {
        return vacant().next().unwrap_or(state.len());
    }
    (0..state.len())
        .rev()
        .find(|&i| matches!(state[i], Slot::Shared(free) if free >= size))
        .or_else(|| vacant().next_back())
        .unwrap_or(state.len())
}

fn allocate(a: &mut Allocator, size: u64) -> Allocation {
    let expected = expected_slot(&slots(a), size);
    let allocation = a.allocate(&request(size)).unwrap();
    assert_eq!(
        allocation.memory_block_index, expected,
        "request of {size} bytes"
    );
    slots(a);
    allocation
}

fn free(a: &mut Allocator, allocation: Allocation) {
    a.free(allocation).unwrap();
    slots(a);
}

#[test]
fn new_shared_block_takes_highest_vacant_slot_and_is_searched_first() {
    let mut a = allocator();
    let first = allocate(&mut a, MIB);
    let dedicated: Vec<_> = (0..4).map(|_| allocate(&mut a, BLOCK + 1)).collect();
    assert_eq!(
        dedicated
            .iter()
            .map(|d| d.memory_block_index)
            .collect::<Vec<_>>(),
        [1, 2, 3, 4]
    );
    for d in dedicated {
        free(&mut a, d);
    }
    let second = allocate(&mut a, BLOCK - MIB + 1);
    assert_eq!(second.memory_block_index, 4);
    let third = allocate(&mut a, 4096);
    assert_eq!(
        third.memory_block_index, 4,
        "highest shared slot is searched first"
    );
    let dedicated = allocate(&mut a, BLOCK + 1);
    assert_eq!(
        dedicated.memory_block_index, 1,
        "dedicated blocks take the lowest vacant slot"
    );
    for allocation in [first, second, third, dedicated] {
        free(&mut a, allocation);
    }
}

#[test]
fn shared_block_inserted_below_existing_ones_keeps_search_order() {
    let mut a = allocator();
    let low = allocate(&mut a, BLOCK);
    let dedicated = allocate(&mut a, BLOCK + 1);
    let high = allocate(&mut a, BLOCK);
    assert_eq!(
        [
            low.memory_block_index,
            dedicated.memory_block_index,
            high.memory_block_index
        ],
        [0, 1, 2]
    );
    free(&mut a, dedicated);
    // Both shared blocks are full, so the new block reuses the vacancy between them.
    let middle = allocate(&mut a, MIB);
    assert_eq!(middle.memory_block_index, 1);
    let next = allocate(&mut a, MIB);
    assert_eq!(next.memory_block_index, 1);
    // Emptying the highest block either releases it or keeps it cached; the
    // model checks the refill against whichever state remains.
    free(&mut a, high);
    let refill = allocate(&mut a, MIB);
    for allocation in [low, middle, next, refill] {
        free(&mut a, allocation);
    }
}

#[test]
fn fragmented_lower_block_is_still_found_behind_full_higher_blocks() {
    let mut a = allocator();
    // Three exactly full shared blocks, separated by freed dedicated slots.
    let mut groups: Vec<Vec<Allocation>> = Vec::new();
    let mut history = Vec::new();
    for _ in 0..3 {
        groups.push((0..8).map(|_| allocate(&mut a, MIB)).collect());
        history.push(allocate(&mut a, BLOCK + 1));
    }
    for d in history {
        free(&mut a, d);
    }
    let slots_of = |g: &Vec<Allocation>| g[0].memory_block_index;
    assert_eq!(groups.iter().map(slots_of).collect::<Vec<_>>(), [0, 2, 4]);
    // A 2 MiB hole in the lowest block only.
    for allocation in groups[0].drain(3..5).collect::<Vec<_>>() {
        free(&mut a, allocation);
    }
    let blocks = a.memory_types[0].memory_blocks.len();
    let refill = allocate(&mut a, 2 * MIB);
    assert_eq!(
        refill.memory_block_index, 0,
        "no new block while a lower block fits"
    );
    assert_eq!(a.memory_types[0].memory_blocks.len(), blocks);
    groups[0].push(refill);
    for allocation in groups.into_iter().flatten() {
        free(&mut a, allocation);
    }
}

#[test]
fn long_running_adversarial_workload_matches_full_scan() {
    let mut a = allocator();
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut live: Vec<Allocation> = Vec::new();
    let mut peak_slots = 0;
    for step in 0..20_000 {
        let roll = next() % 100;
        if live.len() < 8 || (roll < 50 && live.len() < 256) {
            let size = match next() % 10 {
                0 => BLOCK + 1 + next() % BLOCK,   // dedicated history
                1 => BLOCK - next() % (MIB / 2),   // near-full shared blocks
                2..=4 => MIB + next() % (3 * MIB), // medium
                _ => 1 + next() % (256 * 1024),    // small, fragmenting
            };
            live.push(allocate(&mut a, size));
        } else {
            // Free from anywhere, biased to old allocations to churn low slots.
            let index = if step % 3 == 0 {
                0
            } else {
                (next() as usize) % live.len()
            };
            free(&mut a, live.swap_remove(index));
        }
        peak_slots = peak_slots.max(a.memory_types[0].memory_blocks.len());
    }
    for allocation in live {
        free(&mut a, allocation);
    }
    assert!(
        peak_slots > 16,
        "workload must exercise slot reuse ({peak_slots} slots)"
    );
    drop(a);
    assert!(
        DRIVER.with(|d| d.borrow().live.is_empty()),
        "dropping the allocator frees every block"
    );
}
