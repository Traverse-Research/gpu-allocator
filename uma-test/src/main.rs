use std::time::Instant;

use ash::vk;
use gpu_allocator::vulkan::{
    Allocation, AllocationCreateDesc, AllocationScheme, Allocator, AllocatorCreateDesc,
};
use gpu_allocator::MemoryLocation;

#[cfg(windows)]
mod d3d12;
#[cfg(target_vendor = "apple")]
mod metal;

const SIZE: u64 = 64 << 20;

fn pattern() -> Vec<u8> {
    (0..SIZE as usize).map(|i| (i as u32).wrapping_mul(2654435761).to_le_bytes()[3]).collect()
}

fn main() {
    #[cfg(target_vendor = "apple")]
    metal::run(&pattern());
    let Ok(entry) = (unsafe { ash::Entry::load() }) else {
        println!("no Vulkan loader, skipping Vulkan");
        return;
    };
    let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_1);
    let instance = unsafe {
        entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app), None)
    }
    .unwrap();

    for pdev in unsafe { instance.enumerate_physical_devices() }.unwrap() {
        let props = unsafe { instance.get_physical_device_properties(pdev) };
        if props.device_type == vk::PhysicalDeviceType::CPU {
            continue;
        }
        let name = props.device_name_as_c_str().unwrap().to_string_lossy();
        println!("\n=== {name} ({:?})", props.device_type);
        let mem = unsafe { instance.get_physical_device_memory_properties(pdev) };
        for (i, h) in mem.memory_heaps_as_slice().iter().enumerate() {
            println!("  heap {i}: {:6} MiB {:?}", h.size >> 20, h.flags);
        }
        for (i, t) in mem.memory_types_as_slice().iter().enumerate() {
            println!("  type {i}: heap {} {:?}", t.heap_index, t.property_flags);
        }
        test_device(&instance, pdev);
    }

    #[cfg(windows)]
    d3d12::run(&pattern());
}

fn test_device(instance: &ash::Instance, pdev: vk::PhysicalDevice) {
    let qf = unsafe { instance.get_physical_device_queue_family_properties(pdev) }
        .iter()
        .position(|q| q.queue_flags.intersects(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE))
        .unwrap() as u32;
    let prio = [1.0];
    let qci = [vk::DeviceQueueCreateInfo::default().queue_family_index(qf).queue_priorities(&prio)];
    let device = unsafe {
        instance.create_device(pdev, &vk::DeviceCreateInfo::default().queue_create_infos(&qci), None)
    }
    .unwrap();
    let queue = unsafe { device.get_device_queue(qf, 0) };

    let mut allocator = Allocator::new(&AllocatorCreateDesc {
        instance: instance.clone(),
        device: device.clone(),
        physical_device: pdev,
        debug_settings: Default::default(),
        buffer_device_address: false,
        allocation_sizes: Default::default(),
    })
    .unwrap();

    let make = |allocator: &mut Allocator, name: &str, usage, location| {
        let buffer = unsafe {
            device.create_buffer(&vk::BufferCreateInfo::default().size(SIZE).usage(usage), None)
        }
        .unwrap();
        let requirements = unsafe { device.get_buffer_memory_requirements(buffer) };
        let allocation = allocator
            .allocate(&AllocationCreateDesc {
                name,
                requirements,
                location,
                linear: true,
                allocation_scheme: AllocationScheme::GpuAllocatorManaged,
            })
            .unwrap();
        unsafe { device.bind_buffer_memory(buffer, allocation.memory(), allocation.offset()) }
            .unwrap();
        (buffer, allocation)
    };
    let describe = |a: &Allocation| format!("{:?} mapped={}", a.memory_properties(), a.mapped_ptr().is_some());

    for location in [MemoryLocation::GpuOnly, MemoryLocation::CpuToGpu] {
        let (b, a) = make(&mut allocator, "probe", vk::BufferUsageFlags::TRANSFER_SRC, location);
        println!("  {location:?}: {}", describe(&a));
        allocator.free(a).unwrap();
        unsafe { device.destroy_buffer(b, None) };
    }

    let usage = vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::STORAGE_BUFFER;
    let (src, mut src_alloc) = make(&mut allocator, "src", usage, MemoryLocation::GpuPreferMappable);
    println!("  GpuPreferMappable: {}", describe(&src_alloc));

    let pattern = pattern();
    let Some(mapped) = src_alloc.mapped_uninit_slice_mut() else {
        println!("  RESULT: fell back to non-mappable memory, a staging upload would be needed");
        return;
    };
    let t = Instant::now();
    mapped.write_copy_of_slice(&pattern);
    let dt = t.elapsed();
    println!(
        "  CPU write of {} MiB into it: {:.2?} ({:.1} GiB/s)",
        SIZE >> 20,
        dt,
        SIZE as f64 / dt.as_secs_f64() / (1u64 << 30) as f64
    );

    let (dst, dst_alloc) = make(&mut allocator, "dst", vk::BufferUsageFlags::TRANSFER_DST, MemoryLocation::GpuToCpu);
    unsafe {
        let pool = device
            .create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(qf), None)
            .unwrap();
        let cb = device
            .allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default().command_pool(pool).command_buffer_count(1),
            )
            .unwrap()[0];
        device.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()).unwrap();
        device.cmd_copy_buffer(cb, src, dst, &[vk::BufferCopy::default().size(SIZE)]);
        let barrier = vk::MemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .dst_access_mask(vk::AccessFlags::HOST_READ);
        device.cmd_pipeline_barrier(
            cb,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::HOST,
            vk::DependencyFlags::empty(),
            &[barrier],
            &[],
            &[],
        );
        device.end_command_buffer(cb).unwrap();
        let fence = device.create_fence(&vk::FenceCreateInfo::default(), None).unwrap();
        let cbs = [cb];
        device
            .queue_submit(queue, &[vk::SubmitInfo::default().command_buffers(&cbs)], fence)
            .unwrap();
        device.wait_for_fences(&[fence], true, u64::MAX).unwrap();
        if !dst_alloc.memory_properties().contains(vk::MemoryPropertyFlags::HOST_COHERENT) {
            device
                .invalidate_mapped_memory_ranges(&[vk::MappedMemoryRange::default()
                    .memory(dst_alloc.memory())
                    .offset(0)
                    .size(vk::WHOLE_SIZE)])
                .unwrap();
        }
        // SAFETY: the GPU copy above initialized every byte and has finished
        let readback = dst_alloc.mapped_slice().unwrap();
        let ok = readback[..SIZE as usize] == pattern[..];
        println!("  RESULT: GPU copy of the directly written buffer {}", if ok { "matches" } else { "MISMATCHES" });
        device.destroy_fence(fence, None);
        device.destroy_command_pool(pool, None);
    }
    allocator.free(src_alloc).unwrap();
    allocator.free(dst_alloc).unwrap();

    masked(instance, pdev, &device, &mut allocator);

    if std::env::args().any(|a| a == "--exhaust") {
        exhaust(instance, pdev, &device, &mut allocator, &make, &describe);
    }
    drop(allocator);
    unsafe {
        device.destroy_buffer(src, None);
        device.destroy_buffer(dst, None);
        device.destroy_device(None);
    }
}

fn exhaust(
    instance: &ash::Instance,
    pdev: vk::PhysicalDevice,
    device: &ash::Device,
    allocator: &mut Allocator,
    make: &dyn Fn(&mut Allocator, &str, vk::BufferUsageFlags, MemoryLocation) -> (vk::Buffer, Allocation),
    describe: &dyn Fn(&Allocation) -> String,
) {
    let mem = unsafe { instance.get_physical_device_memory_properties(pdev) };
    let wanted = vk::MemoryPropertyFlags::DEVICE_LOCAL | vk::MemoryPropertyFlags::HOST_VISIBLE;
    let bar = mem
        .memory_types_as_slice()
        .iter()
        .filter(|t| t.property_flags.contains(wanted))
        .map(|t| mem.memory_heaps[t.heap_index as usize].size)
        .max()
        .unwrap_or(0);
    let limit = bar + (512 << 20);
    if limit > 4 << 30 {
        println!("  exhaust: mappable VRAM heap is {} MiB, too large to fill safely, skipped", bar >> 20);
        return;
    }
    println!("  exhaust: filling the {} MiB mappable VRAM heap with {} MiB buffers", bar >> 20, SIZE >> 20);
    let mut held = vec![];
    let mut total = 0;
    while total < limit {
        let (b, a) = make(allocator, "exhaust", vk::BufferUsageFlags::TRANSFER_SRC, MemoryLocation::GpuPreferMappable);
        total += SIZE;
        let mapped = a.mapped_ptr().is_some();
        if !mapped {
            println!("  exhaust: buffer {} ({} MiB in) fell back: {}", held.len(), total >> 20, describe(&a));
            held.push((b, a));
            break;
        }
        held.push((b, a));
    }
    if held.last().is_some_and(|(_, a)| a.mapped_ptr().is_some()) {
        println!("  exhaust: no fallback after {} MiB", total >> 20);
    }
    for (b, a) in held {
        allocator.free(a).unwrap();
        unsafe { device.destroy_buffer(b, None) };
    }
}

fn masked(instance: &ash::Instance, pdev: vk::PhysicalDevice, device: &ash::Device, allocator: &mut Allocator) {
    let mem = unsafe { instance.get_physical_device_memory_properties(pdev) };
    let types = mem.memory_types_as_slice();
    let buffer = unsafe {
        device.create_buffer(
            &vk::BufferCreateInfo::default().size(SIZE).usage(vk::BufferUsageFlags::TRANSFER_SRC),
            None,
        )
    }
    .unwrap();
    let requirements = unsafe { device.get_buffer_memory_requirements(buffer) };
    unsafe { device.destroy_buffer(buffer, None) };
    let bits_where = |f: &dyn Fn(vk::MemoryPropertyFlags) -> bool| {
        types.iter().enumerate().filter(|(_, t)| f(t.property_flags)).fold(0u32, |b, (i, _)| b | 1 << i)
            & requirements.memory_type_bits
    };
    let try_with = |allocator: &mut Allocator, what: &str, bits: u32| {
        let result = allocator.allocate(&AllocationCreateDesc {
            name: what,
            requirements: vk::MemoryRequirements { memory_type_bits: bits, ..requirements },
            location: MemoryLocation::GpuPreferMappable,
            linear: true,
            allocation_scheme: AllocationScheme::GpuAllocatorManaged,
        });
        match result {
            Ok(a) => {
                println!("  masked, {what} (bits {bits:#b}): {:?} mapped={}", a.memory_properties(), a.mapped_ptr().is_some());
                allocator.free(a).unwrap();
            }
            Err(e) => println!("  masked, {what} (bits {bits:#b}): {e}"),
        }
    };
    try_with(allocator, "no host-visible types", bits_where(&|f| !f.contains(vk::MemoryPropertyFlags::HOST_VISIBLE)));
    let amd = vk::MemoryPropertyFlags::DEVICE_COHERENT_AMD;
    if types.iter().any(|t| t.property_flags.contains(amd)) {
        try_with(
            allocator,
            "only AMD device-coherent and plain device-local types",
            types.iter().enumerate().filter(|(_, t)| t.property_flags.contains(amd) || t.property_flags == vk::MemoryPropertyFlags::DEVICE_LOCAL).fold(0u32, |b, (i, _)| b | 1 << i),
        );
    }
}
