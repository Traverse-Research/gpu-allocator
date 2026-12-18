use gpu_allocator::metal::{AllocationCreateDesc, Allocator, AllocatorCreateDesc};
use gpu_allocator::MemoryLocation;
use objc2_metal::{
    MTLBlitCommandEncoder, MTLBuffer, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue,
    MTLCreateSystemDefaultDevice, MTLDevice, MTLHeap, MTLResourceOptions,
};

use super::SIZE;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {}

pub fn run(pattern: &[u8]) {
    let device = MTLCreateSystemDefaultDevice().expect("no MTLDevice");
    println!("\n=== Metal {} hasUnifiedMemory={}", device.name(), device.hasUnifiedMemory());
    let mut allocator = Allocator::new(&AllocatorCreateDesc {
        device: device.clone(),
        debug_settings: Default::default(),
        allocation_sizes: Default::default(),
        create_residency_set: false,
    })
    .unwrap();

    let allocation = allocator
        .allocate(&AllocationCreateDesc::buffer(&device, "src", SIZE, MemoryLocation::GpuPreferMappable))
        .unwrap();
    // SAFETY: only this buffer is placed, within the allocation
    let heap = unsafe { allocation.heap() };
    println!(
        "  GpuPreferMappable: memory_location={:?} storageMode={:?} cpuCacheMode={:?}",
        allocation.memory_location(),
        heap.storageMode(),
        heap.cpuCacheMode()
    );
    let src = unsafe {
        heap.newBufferWithLength_options_offset(SIZE as usize, heap.resourceOptions(), allocation.offset() as usize)
    }
    .unwrap();
    if allocation.memory_location() != MemoryLocation::GpuPreferMappable {
        println!("  RESULT: fell back to a private heap, a staging upload would be needed");
        return;
    }
    let t = std::time::Instant::now();
    unsafe { std::ptr::copy_nonoverlapping(pattern.as_ptr(), src.contents().as_ptr().cast(), pattern.len()) };
    let dt = t.elapsed();
    println!(
        "  CPU write of {} MiB into it: {:.2?} ({:.1} GiB/s)",
        SIZE >> 20,
        dt,
        SIZE as f64 / dt.as_secs_f64() / (1u64 << 30) as f64
    );

    let dst = device.newBufferWithLength_options(SIZE as usize, MTLResourceOptions::StorageModeShared).unwrap();
    let queue = device.newCommandQueue().unwrap();
    let cb = queue.commandBuffer().unwrap();
    let blit = cb.blitCommandEncoder().unwrap();
    unsafe { blit.copyFromBuffer_sourceOffset_toBuffer_destinationOffset_size(&src, 0, &dst, 0, SIZE as usize) };
    blit.endEncoding();
    cb.commit();
    cb.waitUntilCompleted();
    let readback = unsafe { std::slice::from_raw_parts(dst.contents().as_ptr().cast::<u8>(), pattern.len()) };
    println!(
        "  RESULT: GPU copy of the directly written buffer {}",
        if readback == pattern { "matches" } else { "MISMATCHES" }
    );
    drop(src);
    allocator.free(&allocation).unwrap();
}
