//! WARP coverage for D3D12 resource-creation rollback.
//!
//! These tests call `ID3D12Device` on the WARP adapter. They do not simulate COM.

#![cfg(all(windows, feature = "d3d12"))]

use std::sync::{Mutex, OnceLock};

// D3D12CreateDevice may return the same device for the same adapter.
// Keep intentional validation errors out of other tests' debug queues.
static WARP_TEST_LOCK: Mutex<()> = Mutex::new(());

use gpu_allocator::d3d12::{
    Allocator, AllocatorCreateDesc, ID3D12DeviceVersion, ResourceCategory, ResourceCreateDesc,
    ResourceStateOrBarrierLayout, ResourceType,
};
use gpu_allocator::{AllocationError, AllocationSizes, MemoryLocation};
use windows::{
    core::Interface,
    Win32::Graphics::{
        Direct3D::D3D_FEATURE_LEVEL_11_0,
        Direct3D12::{
            D3D12CreateDevice, D3D12GetDebugInterface, ID3D12Debug, ID3D12Device, ID3D12InfoQueue,
            D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT, D3D12_HEAP_PROPERTIES,
            D3D12_HEAP_TYPE_DEFAULT, D3D12_MESSAGE, D3D12_MESSAGE_SEVERITY,
            D3D12_MESSAGE_SEVERITY_CORRUPTION, D3D12_MESSAGE_SEVERITY_ERROR, D3D12_RESOURCE_DESC,
            D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COMMON, D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        },
        Dxgi::{
            Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC},
            CreateDXGIFactory2, IDXGIAdapter, IDXGIFactory4,
        },
    },
};

fn warp_device() -> ID3D12Device {
    static DEBUG_LAYER: OnceLock<bool> = OnceLock::new();
    let _ = DEBUG_LAYER.get_or_init(|| {
        let mut debug: Option<ID3D12Debug> = None;
        if unsafe { D3D12GetDebugInterface(&mut debug) }.is_err() {
            return false;
        }
        debug.as_ref().is_some_and(|debug| {
            unsafe { debug.EnableDebugLayer() };
            true
        })
    });

    let factory: IDXGIFactory4 =
        unsafe { CreateDXGIFactory2(Default::default()) }.expect("CreateDXGIFactory2");
    let adapter: IDXGIAdapter = unsafe { factory.EnumWarpAdapter() }.expect("EnumWarpAdapter");
    let mut device = None;
    unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device) }
        .expect("WARP D3D12CreateDevice");
    device.expect("WARP device")
}

fn allocator() -> Allocator {
    Allocator::new(&AllocatorCreateDesc {
        device: ID3D12DeviceVersion::Device(warp_device()),
        debug_settings: Default::default(),
        allocation_sizes: Default::default(),
    })
    .expect("allocator")
}

fn buffer(width: u64) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT as u64,
        Width: width,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    }
}

fn row_major_texture() -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Alignment: 0,
        Width: 64,
        Height: 64,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    }
}

fn placed<'a>(
    desc: &'a D3D12_RESOURCE_DESC,
    category: ResourceCategory,
    name: &'a str,
) -> ResourceCreateDesc<'a> {
    ResourceCreateDesc {
        name,
        memory_location: MemoryLocation::GpuOnly,
        resource_category: category,
        resource_desc: desc,
        castable_formats: &[],
        clear_value: None,
        initial_state_or_layout: ResourceStateOrBarrierLayout::ResourceState(
            D3D12_RESOURCE_STATE_COMMON,
        ),
        resource_type: &ResourceType::Placed,
    }
}

fn allocated_bytes(allocator: &Allocator) -> u64 {
    allocator.generate_report().total_allocated_bytes
}

fn assert_clean(allocator: &Allocator) {
    assert_eq!(allocated_bytes(allocator), 0, "suballocation leaked");
}

fn debug_errors(device: &ID3D12Device) -> Vec<String> {
    let Ok(queue) = device.cast::<ID3D12InfoQueue>() else {
        return Vec::new();
    };
    let mut errors = Vec::new();
    let count = unsafe { queue.GetNumStoredMessages() };
    for index in 0..count {
        let mut length = 0usize;
        if unsafe { queue.GetMessage(index, None, &mut length) }.is_err() || length == 0 {
            continue;
        }
        let mut bytes = vec![0u8; length];
        if unsafe {
            queue.GetMessage(
                index,
                Some(bytes.as_mut_ptr().cast::<D3D12_MESSAGE>()),
                &mut length,
            )
        }
        .is_err()
        {
            continue;
        }
        let message = unsafe { &*bytes.as_ptr().cast::<D3D12_MESSAGE>() };
        let severity: D3D12_MESSAGE_SEVERITY = message.Severity;
        if severity == D3D12_MESSAGE_SEVERITY_ERROR || severity == D3D12_MESSAGE_SEVERITY_CORRUPTION
        {
            let text = unsafe { std::ffi::CStr::from_ptr(message.pDescription.cast::<i8>()) }
                .to_string_lossy()
                .into_owned();
            errors.push(text);
        }
    }
    unsafe { queue.ClearStoredMessages() };
    errors
}

#[test]
fn unsupported_options_do_not_reserve_memory() {
    let _guard = WARP_TEST_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let mut allocator = allocator();
    let native = buffer(64 * 1024);
    let mut desc = placed(&native, ResourceCategory::Buffer, "invalid options");
    desc.castable_formats = &[DXGI_FORMAT_R8G8B8A8_UNORM];

    let error = allocator.create_resource(&desc).unwrap_err();
    assert!(matches!(
        error,
        AllocationError::CastableFormatsRequiresEnhancedBarriers
    ));
    assert_eq!(allocator.capacity(), 0);
    assert_clean(&allocator);

    desc.castable_formats = &[];
    desc.initial_state_or_layout = ResourceStateOrBarrierLayout::BarrierLayout(Default::default());
    let error = allocator.create_resource(&desc).unwrap_err();
    assert!(matches!(error, AllocationError::BarrierLayoutNeedsDevice10));
    assert_eq!(allocator.capacity(), 0);
    assert_clean(&allocator);
}

#[test]
fn placed_native_rejection_releases_the_reservation() {
    let _guard = WARP_TEST_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let mut allocator = allocator();
    let native = row_major_texture();
    let desc = placed(&native, ResourceCategory::OtherTexture, "row-major texture");

    for _ in 0..3 {
        let error = allocator.create_resource(&desc).unwrap_err();
        match error {
            AllocationError::Internal(message) => {
                assert!(
                    message.contains("CreatePlacedResource"),
                    "expected a native creation failure, got {message}"
                );
            }
            other => panic!("expected CreatePlacedResource failure, got {other:?}"),
        }
        assert_clean(&allocator);
    }
}

#[test]
fn placed_and_committed_success_transfer_ownership() {
    let _guard = WARP_TEST_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    // 8 MiB is above the 4 MiB block size, so the placed buffer gets a dedicated heap.
    // free_resource must release that heap. The debug layer reports it if the resource is still live.
    let mut allocator = Allocator::new(&AllocatorCreateDesc {
        device: ID3D12DeviceVersion::Device(warp_device()),
        debug_settings: Default::default(),
        allocation_sizes: AllocationSizes::new(4 * 1024 * 1024, 4 * 1024 * 1024),
    })
    .expect("allocator");
    let device = allocator.device().clone();
    if let Ok(queue) = device.cast::<ID3D12InfoQueue>() {
        unsafe { queue.ClearStoredMessages() };
    }

    let native = buffer(8 * 1024 * 1024);
    let created = allocator
        .create_resource(&placed(&native, ResourceCategory::Buffer, "placed"))
        .expect("placed buffer");
    assert!(allocated_bytes(&allocator) >= native.Width);
    allocator.free_resource(created).unwrap();
    assert_clean(&allocator);
    assert_eq!(
        allocator.capacity(),
        0,
        "dedicated heap survived free_resource"
    );

    let properties = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let kind = ResourceType::Committed {
        heap_properties: &properties,
        heap_flags: Default::default(),
    };
    let mut desc = placed(&native, ResourceCategory::Buffer, "committed");
    desc.resource_type = &kind;
    let created = allocator.create_resource(&desc).expect("committed buffer");
    allocator.free_resource(created).unwrap();
    assert_clean(&allocator);
    drop(allocator);

    // The debug layer is optional. When it is installed, a resource released after its heap
    // shows up here. This machine may not have it; the dedicated-heap capacity check above
    // still runs.
    if device.cast::<ID3D12InfoQueue>().is_ok() {
        let errors = debug_errors(&device);
        assert!(
            errors.is_empty(),
            "D3D12 debug layer reported lifetime errors: {errors:?}"
        );
    }
}
