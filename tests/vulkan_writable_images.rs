//! Images that the GPU can write share memory blocks with each other, and not with other resources.
//!
//! Runs on a Vulkan driver that only hands out memory handles, so it doesn't need a GPU.

use std::{
    cell::Cell,
    ffi::{c_void, CStr},
    sync::atomic::{AtomicU64, Ordering},
};

use ash::vk::{self, Handle as _};
use gpu_allocator::{
    vulkan::{Allocation, AllocationCreateDesc, AllocationScheme, Allocator, AllocatorCreateDesc},
    AllocationError, AllocationSizes, MemoryLocation, Result,
};

const MIB: u64 = 1024 * 1024;
const BUFFER: vk::ImageUsageFlags = vk::ImageUsageFlags::empty();
const SAMPLED: vk::ImageUsageFlags = vk::ImageUsageFlags::SAMPLED;
const STORAGE: vk::ImageUsageFlags = vk::ImageUsageFlags::STORAGE;

thread_local! {
    /// Makes the driver fail new allocations. Every test runs on a thread of its own.
    static OUT_OF_MEMORY: Cell<bool> = const { Cell::new(false) };
}

unsafe extern "system" fn get_physical_device_memory_properties(
    _: vk::PhysicalDevice,
    properties: *mut vk::PhysicalDeviceMemoryProperties,
) {
    let mut fake = vk::PhysicalDeviceMemoryProperties {
        memory_type_count: 1,
        memory_heap_count: 1,
        ..Default::default()
    };
    fake.memory_types[0].property_flags = vk::MemoryPropertyFlags::DEVICE_LOCAL;
    fake.memory_heaps[0].size = 8 << 30;
    unsafe { properties.write(fake) };
}

unsafe extern "system" fn get_physical_device_properties(
    _: vk::PhysicalDevice,
    properties: *mut vk::PhysicalDeviceProperties,
) {
    let mut fake = vk::PhysicalDeviceProperties::default();
    fake.limits.buffer_image_granularity = 1024;
    unsafe { properties.write(fake) };
}

unsafe extern "system" fn allocate_memory(
    _: vk::Device,
    _: *const vk::MemoryAllocateInfo<'_>,
    _: *const vk::AllocationCallbacks<'_>,
    memory: *mut vk::DeviceMemory,
) -> vk::Result {
    if OUT_OF_MEMORY.with(Cell::get) {
        return vk::Result::ERROR_OUT_OF_DEVICE_MEMORY;
    }

    static NEXT_HANDLE: AtomicU64 = AtomicU64::new(1);
    let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
    unsafe { memory.write(vk::DeviceMemory::from_raw(handle)) };
    vk::Result::SUCCESS
}

unsafe extern "system" fn free_memory(
    _: vk::Device,
    _: vk::DeviceMemory,
    _: *const vk::AllocationCallbacks<'_>,
) {
}

fn fake_driver(name: &CStr) -> *const c_void {
    match name.to_bytes() {
        b"vkGetPhysicalDeviceMemoryProperties" => get_physical_device_memory_properties as _,
        b"vkGetPhysicalDeviceProperties" => get_physical_device_properties as _,
        b"vkAllocateMemory" => allocate_memory as _,
        b"vkFreeMemory" => free_memory as _,
        // `ash` panics when one of these is called.
        _ => std::ptr::null(),
    }
}

fn allocator(allocation_sizes: AllocationSizes) -> Allocator {
    Allocator::new(&AllocatorCreateDesc {
        instance: unsafe { ash::Instance::load_with(fake_driver, vk::Instance::from_raw(1)) },
        device: unsafe { ash::Device::load_with(fake_driver, vk::Device::from_raw(1)) },
        physical_device: vk::PhysicalDevice::from_raw(1),
        debug_settings: Default::default(),
        buffer_device_address: false,
        allocation_sizes,
    })
    .unwrap()
}

fn desc(size: u64, image_usage: vk::ImageUsageFlags) -> AllocationCreateDesc<'static> {
    AllocationCreateDesc {
        name: "test",
        requirements: vk::MemoryRequirements {
            size,
            alignment: 1024,
            memory_type_bits: 1,
        },
        location: MemoryLocation::GpuOnly,
        linear: image_usage.is_empty(),
        image_usage,
        allocation_scheme: AllocationScheme::GpuAllocatorManaged,
    }
}

/// Allocates 64 MiB.
fn try_allocate(allocator: &mut Allocator, image_usage: vk::ImageUsageFlags) -> Result<Allocation> {
    allocator.allocate(&desc(64 * MIB, image_usage))
}

fn allocate(allocator: &mut Allocator, image_usage: vk::ImageUsageFlags) -> Allocation {
    try_allocate(allocator, image_usage).unwrap()
}

fn free(allocator: &mut Allocator, allocations: impl IntoIterator<Item = Allocation>) {
    for allocation in allocations {
        allocator.free(allocation).unwrap();
    }
}

fn memory(allocation: &Allocation) -> vk::DeviceMemory {
    unsafe { allocation.memory() }
}

#[test]
fn writable_images_only_share_blocks_with_each_other() {
    for usage in [
        vk::ImageUsageFlags::COLOR_ATTACHMENT,
        vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT,
        vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR,
        vk::ImageUsageFlags::VIDEO_DECODE_DPB_KHR,
        vk::ImageUsageFlags::VIDEO_ENCODE_DPB_KHR,
    ] {
        let mut allocator = allocator(AllocationSizes::default());
        let buffer = allocate(&mut allocator, BUFFER);
        let sampled = allocate(&mut allocator, SAMPLED | vk::ImageUsageFlags::TRANSFER_DST);
        let storage = allocate(&mut allocator, SAMPLED | STORAGE);
        let writable = allocate(&mut allocator, SAMPLED | usage);

        assert_eq!(memory(&buffer), memory(&sampled));
        assert_eq!(memory(&storage), memory(&writable), "{usage:?}");
        assert_ne!(memory(&buffer), memory(&storage));

        free(&mut allocator, [buffer, sampled, storage, writable]);
    }
}

#[test]
fn each_kind_keeps_its_last_block() {
    let mut allocator = allocator(AllocationSizes::default());
    let buffer = allocate(&mut allocator, BUFFER);
    let storage = allocate(&mut allocator, STORAGE);
    let capacity = allocator.capacity();
    let (buffer_memory, storage_memory) = (memory(&buffer), memory(&storage));

    free(&mut allocator, [buffer, storage]);
    assert_eq!(allocator.capacity(), capacity);

    let buffer = allocate(&mut allocator, BUFFER);
    let storage = allocate(&mut allocator, STORAGE);
    assert_eq!(memory(&buffer), buffer_memory);
    assert_eq!(memory(&storage), storage_memory);

    free(&mut allocator, [buffer, storage]);
}

#[test]
fn spare_blocks_of_each_kind_are_released() {
    for image_usage in [BUFFER, STORAGE] {
        let mut allocator = allocator(AllocationSizes::default());
        // More than fits in one block.
        let allocations: Vec<_> = (0..5)
            .map(|_| allocate(&mut allocator, image_usage))
            .collect();
        assert_ne!(memory(&allocations[0]), memory(&allocations[4]));
        let capacity = allocator.capacity();

        free(&mut allocator, allocations);
        assert_eq!(allocator.capacity(), capacity / 2);
    }
}

#[test]
fn block_sizes_grow_per_kind() {
    let sizes = AllocationSizes::new(64 * MIB, 64 * MIB).with_max_device_memblock_size(256 * MIB);
    let mut allocator = allocator(sizes);
    let mut allocations = Vec::new();

    // Every allocation needs a new block.
    for (image_usage, capacity_mib) in [
        (BUFFER, 64),
        (BUFFER, 64 + 128),
        (STORAGE, 64 + 128 + 64),
        (STORAGE, 64 + 128 + 64 + 128),
    ] {
        allocations.push(allocate(&mut allocator, image_usage));
        assert_eq!(allocator.capacity(), capacity_mib * MIB);
    }

    free(&mut allocator, allocations);
}

#[test]
fn kinds_share_blocks_when_memory_runs_out() {
    for (first, second) in [(BUFFER, STORAGE), (STORAGE, BUFFER)] {
        let mut allocator = allocator(AllocationSizes::default());
        let mut allocations = vec![allocate(&mut allocator, first)];

        OUT_OF_MEMORY.with(|out| out.set(true));
        // The block of 256 MiB has room for three more.
        for _ in 0..3 {
            allocations.push(allocate(&mut allocator, second));
            assert_eq!(memory(&allocations[0]), memory(allocations.last().unwrap()));
        }
        assert!(matches!(
            try_allocate(&mut allocator, second),
            Err(AllocationError::OutOfMemory)
        ));
        OUT_OF_MEMORY.with(|out| out.set(false));

        free(&mut allocator, allocations);
    }
}

#[test]
fn images_larger_than_a_new_block_share_when_memory_runs_out() {
    let sizes = AllocationSizes::new(64 * MIB, 64 * MIB).with_max_device_memblock_size(256 * MIB);
    let mut allocator = allocator(sizes);
    // Fills blocks of 64 and 128 MiB, and a quarter of one of 256 MiB.
    let mut allocations: Vec<_> = (0..4).map(|_| allocate(&mut allocator, BUFFER)).collect();

    OUT_OF_MEMORY.with(|out| out.set(true));
    // The first block for storage images would only be 64 MiB.
    let image = desc(128 * MIB, STORAGE);
    allocations.push(allocator.allocate(&image).unwrap());
    assert_eq!(memory(&allocations[3]), memory(&allocations[4]));

    let dedicated = AllocationCreateDesc {
        allocation_scheme: AllocationScheme::DedicatedImage(vk::Image::null()),
        ..desc(64 * MIB, STORAGE)
    };
    assert!(matches!(
        allocator.allocate(&dedicated),
        Err(AllocationError::OutOfMemory)
    ));
    OUT_OF_MEMORY.with(|out| out.set(false));

    free(&mut allocator, allocations);
}
