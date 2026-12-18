use gpu_allocator::d3d12::{
    AllocationCreateDesc, Allocator, AllocatorCreateDesc, ID3D12DeviceVersion,
};
use gpu_allocator::MemoryLocation;
use windows::core::Interface;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::*;

use super::SIZE;

pub fn run(pattern: &[u8]) {
    let factory: IDXGIFactory6 = unsafe { CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS::default()) }.unwrap();
    for idx in 0.. {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(idx) }) else { break };
        let adapter: IDXGIAdapter4 = adapter.cast().unwrap();
        let desc = unsafe { adapter.GetDesc3() }.unwrap();
        if (desc.Flags & DXGI_ADAPTER_FLAG3_SOFTWARE) == DXGI_ADAPTER_FLAG3_SOFTWARE {
            continue;
        }
        let name = String::from_utf16_lossy(&desc.Description).trim_end_matches('\0').to_owned();
        let mut device: Option<ID3D12Device> = None;
        if unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device) }.is_err() {
            println!("\n=== D3D12 {name}: no device");
            continue;
        }
        test_device(&name, device.unwrap(), pattern);
    }
}

fn buffer_desc() -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: SIZE,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    }
}

fn test_device(name: &str, device: ID3D12Device, pattern: &[u8]) {
    let mut arch = D3D12_FEATURE_DATA_ARCHITECTURE::default();
    let mut options16 = D3D12_FEATURE_DATA_D3D12_OPTIONS16::default();
    unsafe {
        device
            .CheckFeatureSupport(D3D12_FEATURE_ARCHITECTURE, (&raw mut arch).cast(), size_of_val(&arch) as u32)
            .unwrap();
        let _ = device.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS16,
            (&raw mut options16).cast(),
            size_of_val(&options16) as u32,
        );
    }
    println!(
        "\n=== D3D12 {name}: UMA={} CacheCoherentUMA={} GPUUploadHeapSupported={}",
        arch.UMA.as_bool(),
        arch.CacheCoherentUMA.as_bool(),
        options16.GPUUploadHeapSupported.as_bool()
    );

    let mut allocator = Allocator::new(&AllocatorCreateDesc {
        device: ID3D12DeviceVersion::Device(device.clone()),
        debug_settings: Default::default(),
        allocation_sizes: Default::default(),
    })
    .unwrap();

    let desc = buffer_desc();
    let place = |allocator: &mut Allocator, location| {
        let allocation = allocator
            .allocate(&AllocationCreateDesc::from_d3d12_resource_desc(allocator.device(), &desc, "buffer", location))
            .unwrap();
        let mut resource: Option<ID3D12Resource> = None;
        unsafe {
            device.CreatePlacedResource(allocation.heap(), allocation.offset(), &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut resource)
        }
        .unwrap();
        (resource.unwrap(), allocation)
    };

    let (src, src_alloc) = place(&mut allocator, MemoryLocation::GpuPreferMappable);
    let heap_type = unsafe { src_alloc.heap().GetDesc() }.Properties.Type;
    println!("  GpuPreferMappable: memory_location={:?} heap type={heap_type:?}", src_alloc.memory_location());
    if src_alloc.memory_location() != MemoryLocation::GpuPreferMappable {
        println!("  RESULT: fell back to the default heap, a staging upload would be needed");
        return;
    }

    unsafe {
        let mut ptr = std::ptr::null_mut();
        src.Map(0, Some(&D3D12_RANGE::default()), Some(&mut ptr)).unwrap();
        let t = std::time::Instant::now();
        std::ptr::copy_nonoverlapping(pattern.as_ptr(), ptr.cast(), pattern.len());
        let dt = t.elapsed();
        src.Unmap(0, None);
        println!(
            "  CPU write of {} MiB into it: {:.2?} ({:.1} GiB/s)",
            SIZE >> 20,
            dt,
            SIZE as f64 / dt.as_secs_f64() / (1u64 << 30) as f64
        );
    }

    let (dst, dst_alloc) = place(&mut allocator, MemoryLocation::GpuToCpu);
    unsafe {
        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
            .unwrap();
        let cmd_alloc: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList =
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &cmd_alloc, None).unwrap();
        list.CopyBufferRegion(&dst, 0, &src, 0, SIZE);
        list.Close().unwrap();
        queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        queue.Signal(&fence, 1).unwrap();
        fence.SetEventOnCompletion(1, HANDLE::default()).unwrap();

        let mut ptr = std::ptr::null_mut();
        dst.Map(0, None, Some(&mut ptr)).unwrap();
        let readback = std::slice::from_raw_parts(ptr.cast::<u8>(), pattern.len());
        let ok = readback == pattern;
        dst.Unmap(0, Some(&D3D12_RANGE::default()));
        println!("  RESULT: GPU copy of the directly written buffer {}", if ok { "matches" } else { "MISMATCHES" });
    }
    drop((src, dst));
    allocator.free(src_alloc).unwrap();
    allocator.free(dst_alloc).unwrap();
}
