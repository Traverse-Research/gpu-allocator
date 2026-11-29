#[cfg(feature = "std")]
use alloc::sync::Arc;
use alloc::{boxed::Box, string::String, vec::Vec};
use core::{
    fmt,
    // TODO: Remove when bumping MSRV to 1.80
    mem::size_of_val,
};
#[cfg(feature = "std")]
use std::backtrace::Backtrace;

use log::{debug, warn, Level};
use windows::Win32::{
    Foundation::E_OUTOFMEMORY,
    Graphics::{
        Direct3D12::*,
        Dxgi::{Common::DXGI_FORMAT, DXGI_ERROR_DEVICE_REMOVED},
    },
};

#[cfg(feature = "visualizer")]
mod visualizer;
#[cfg(feature = "visualizer")]
pub use visualizer::AllocatorVisualizer;

use crate::{
    allocator::{
        AllocationType, AllocatorReport, DedicatedBlockAllocator, FreeListAllocator,
        MemoryBlockReport, SharedBlockIndex, SubAllocator,
    },
    AllocationError, AllocationFailure, AllocationResult, AllocationSizes, AllocatorDebugSettings,
    MemoryBlockSizes, MemoryLocation, Result,
};

/// Whether the shared blocks of a heap with these properties use the host (CPU-visible) block
/// size range of [`AllocationSizes`] rather than the device range.
///
/// A heap uses the host range when the CPU can map it. `DEFAULT` heaps, and `CUSTOM` heaps with
/// [`D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE`], cannot be mapped. `UPLOAD`, `READBACK` and
/// `GPU_UPLOAD` heaps always resolve to a CPU-visible page property
/// (`ID3D12Device::GetCustomHeapProperties`), whichever memory pool they use.
fn uses_host_block_sizes(heap_properties: &D3D12_HEAP_PROPERTIES) -> bool {
    match heap_properties.Type {
        D3D12_HEAP_TYPE_UPLOAD | D3D12_HEAP_TYPE_READBACK | D3D12_HEAP_TYPE_GPU_UPLOAD => true,
        D3D12_HEAP_TYPE_CUSTOM => matches!(
            heap_properties.CPUPageProperty,
            D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE | D3D12_CPU_PAGE_PROPERTY_WRITE_BACK
        ),
        _ => false,
    }
}

/// [`ResourceCategory`] is used for supporting [`D3D12_RESOURCE_HEAP_TIER_1`].
/// [`ResourceCategory`] will be ignored if device supports [`D3D12_RESOURCE_HEAP_TIER_2`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceCategory {
    Buffer,
    RtvDsvTexture,
    OtherTexture,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceStateOrBarrierLayout {
    ResourceState(D3D12_RESOURCE_STATES),
    BarrierLayout(D3D12_BARRIER_LAYOUT),
}

#[derive(Clone, Copy)]
pub struct ResourceCreateDesc<'a> {
    pub name: &'a str,
    pub memory_location: MemoryLocation,
    pub resource_category: ResourceCategory,
    pub resource_desc: &'a D3D12_RESOURCE_DESC,
    pub castable_formats: &'a [DXGI_FORMAT],
    pub clear_value: Option<&'a D3D12_CLEAR_VALUE>,
    pub initial_state_or_layout: ResourceStateOrBarrierLayout,
    pub resource_type: &'a ResourceType<'a>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeapCategory {
    All,
    Buffer,
    RtvDsvTexture,
    OtherTexture,
}

impl From<ResourceCategory> for HeapCategory {
    fn from(resource_category: ResourceCategory) -> Self {
        match resource_category {
            ResourceCategory::Buffer => Self::Buffer,
            ResourceCategory::RtvDsvTexture => Self::RtvDsvTexture,
            ResourceCategory::OtherTexture => Self::OtherTexture,
        }
    }
}

impl From<&D3D12_RESOURCE_DESC> for ResourceCategory {
    fn from(desc: &D3D12_RESOURCE_DESC) -> Self {
        if desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
            Self::Buffer
        } else if (desc.Flags
            & (D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET | D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL))
            != D3D12_RESOURCE_FLAG_NONE
        {
            Self::RtvDsvTexture
        } else {
            Self::OtherTexture
        }
    }
}

#[derive(Clone, Debug)]
pub struct AllocationCreateDesc<'a> {
    /// Name of the allocation, for tracking and debugging purposes
    pub name: &'a str,
    /// Location where the memory allocation should be stored
    pub location: MemoryLocation,

    /// Size of allocation, should be queried using [`ID3D12Device::GetResourceAllocationInfo()`]
    pub size: u64,
    /// Alignment of allocation, should be queried using [`ID3D12Device::GetResourceAllocationInfo()`]
    pub alignment: u64,
    /// Resource category based on resource dimension and flags. Can be created from a [`D3D12_RESOURCE_DESC`]
    /// using the [helper `into()` function]. The resource category is ignored when Resource Heap Tier 2 or higher
    /// is supported.
    ///
    /// [helper `into()` function]: ResourceCategory::from()
    pub resource_category: ResourceCategory,
}

impl<'a> AllocationCreateDesc<'a> {
    /// Helper function to construct an [`AllocationCreateDesc`] from an existing
    /// [`D3D12_RESOURCE_DESC`] utilizing [`ID3D12Device::GetResourceAllocationInfo()`].
    pub fn from_d3d12_resource_desc(
        device: &ID3D12Device,
        desc: &D3D12_RESOURCE_DESC,
        name: &'a str,
        location: MemoryLocation,
    ) -> Self {
        // SAFETY: `device` is a valid device handle, and no arguments (like pointers) are passed
        // that could induce UB.
        let allocation_info =
            unsafe { device.GetResourceAllocationInfo(0, core::slice::from_ref(desc)) };
        let resource_category: ResourceCategory = desc.into();

        AllocationCreateDesc {
            name,
            location,
            size: allocation_info.SizeInBytes,
            alignment: allocation_info.Alignment.max(desc.Alignment),
            resource_category,
        }
    }
}

#[derive(Clone, Debug)]
pub enum ID3D12DeviceVersion {
    /// Basic device compatible with legacy barriers only, i.e. can only be used in conjunction
    /// with [`ResourceStateOrBarrierLayout::ResourceState`].
    Device(ID3D12Device),
    /// Required for enhanced barrier support, i.e. when using
    /// [`ResourceStateOrBarrierLayout::BarrierLayout`].
    Device10(ID3D12Device10),
    /// Required for castable formats support, implies use of enhanced barriers
    Device12(ID3D12Device12),
}

impl core::ops::Deref for ID3D12DeviceVersion {
    type Target = ID3D12Device;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Device(device) => device,
            Self::Device10(device10) => device10.into(),
            Self::Device12(device12) => device12.into(),
        }
    }
}

#[derive(Debug)]
pub struct AllocatorCreateDesc {
    pub device: ID3D12DeviceVersion,
    pub debug_settings: AllocatorDebugSettings,
    pub allocation_sizes: AllocationSizes,
}

pub enum ResourceType<'a> {
    /// Create a D3D12 [`CommittedResource`].
    ///
    /// [`CommittedResource`]: https://learn.microsoft.com/en-us/windows/win32/api/d3d12/nf-d3d12-id3d12device-createcommittedresource
    Committed {
        heap_properties: &'a D3D12_HEAP_PROPERTIES,
        heap_flags: D3D12_HEAP_FLAGS,
    },
    /// Create a D3D12 [`PlacedResource`].
    ///
    /// [`PlacedResource`]: https://learn.microsoft.com/en-us/windows/win32/api/d3d12/nf-d3d12-id3d12device-createplacedresource
    Placed,
}

#[derive(Debug)]
pub struct Resource {
    name: String,
    pub allocation: Option<Allocation>,
    resource: Option<ID3D12Resource>,
    pub memory_location: MemoryLocation,
    memory_type_index: Option<usize>,
    pub size: u64,
}

impl Resource {
    pub fn resource(&self) -> &ID3D12Resource {
        self.resource.as_ref().expect("Resource was already freed.")
    }
}

impl Drop for Resource {
    fn drop(&mut self) {
        if self.resource.is_some() {
            warn!("Dropping resource `{}` that was not freed. Call `Allocator::free_resource(resource)` instead.", self.name);
        }
    }
}

#[derive(Debug)]
pub struct CommittedAllocationStatistics {
    pub num_allocations: usize,
    pub total_size: u64,
}

#[derive(Debug)]
pub struct Allocation {
    chunk_id: Option<core::num::NonZeroU64>,
    offset: u64,
    size: u64,
    memory_block_index: usize,
    memory_type_index: usize,
    heap: ID3D12Heap,

    name: Option<Box<str>>,
}

impl Allocation {
    pub fn chunk_id(&self) -> Option<core::num::NonZeroU64> {
        self.chunk_id
    }

    /// Returns the [`ID3D12Heap`] object that is backing this allocation.
    ///
    /// This heap object can be shared with multiple other allocations and shouldn't be allocated from
    /// without this library, because that will lead to undefined behavior.
    ///
    /// # Safety
    /// The result of this function can safely be passed into [`ID3D12Device::CreatePlacedResource()`].
    /// It is exposed for this reason.  Keep in mind to also pass [`Self::offset()`] along to it.
    ///
    /// Also, this [`Allocation`] must not be [`Allocator::free()`]d while such a created resource
    /// on this [`ID3D12Heap`] is still live.
    pub unsafe fn heap(&self) -> &ID3D12Heap {
        &self.heap
    }

    /// Returns the offset of the allocation on the [`ID3D12Heap`].
    /// When creating a placed resource, this offset needs to be supplied as well.
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// Returns the size of the allocation
    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn is_null(&self) -> bool {
        self.chunk_id.is_none()
    }
}

#[derive(Debug)]
struct MemoryBlock {
    heap: ID3D12Heap,
    size: u64,
    sub_allocator: Box<dyn SubAllocator>,
}
impl MemoryBlock {
    fn new(
        device: &ID3D12Device,
        size: u64,
        heap_properties: &D3D12_HEAP_PROPERTIES,
        heap_category: HeapCategory,
        dedicated: bool,
    ) -> AllocationResult<Self> {
        let heap = {
            let mut desc = D3D12_HEAP_DESC {
                SizeInBytes: size,
                Properties: *heap_properties,
                Alignment: D3D12_DEFAULT_MSAA_RESOURCE_PLACEMENT_ALIGNMENT as u64,
                ..Default::default()
            };
            desc.Flags = match heap_category {
                HeapCategory::All => D3D12_HEAP_FLAG_NONE,
                HeapCategory::Buffer => D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
                HeapCategory::RtvDsvTexture => D3D12_HEAP_FLAG_ALLOW_ONLY_RT_DS_TEXTURES,
                HeapCategory::OtherTexture => D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES,
            };

            let mut heap = None;
            let hr = unsafe { device.CreateHeap(&desc, &mut heap) };
            match hr {
                Err(e) if e.code() == E_OUTOFMEMORY => Err(AllocationError::OutOfMemory),
                Err(e) => Err(AllocationError::Internal(format!(
                    "ID3D12Device::CreateHeap failed: {e}"
                ))),
                Ok(()) => heap.ok_or_else(|| {
                    AllocationError::Internal(
                        "ID3D12Heap pointer is null, but should not be.".into(),
                    )
                }),
            }?
        };

        let sub_allocator: Box<dyn SubAllocator> = if dedicated {
            Box::new(DedicatedBlockAllocator::new(size))
        } else {
            Box::new(FreeListAllocator::new(size))
        };

        Ok(Self {
            heap,
            size,
            sub_allocator,
        })
    }
}

#[derive(Debug)]
struct MemoryType {
    memory_blocks: Vec<Option<MemoryBlock>>,
    committed_allocations: CommittedAllocationStatistics,
    memory_location: MemoryLocation,
    heap_category: HeapCategory,
    heap_properties: D3D12_HEAP_PROPERTIES,
    memory_type_index: usize,
    general_blocks: SharedBlockIndex,
    empty_block_index: Option<usize>,
    block_sizes: MemoryBlockSizes,
}

impl MemoryType {
    fn block_size(&self, desc: &AllocationCreateDesc<'_>) -> u64 {
        let size = desc.size;
        if size > self.block_sizes.dedicated_threshold() {
            return size;
        }
        let occupied = self.general_blocks.len() - usize::from(self.empty_block_index.is_some());
        self.block_sizes.shared_block_size(occupied, size)
    }

    fn cached_size(&self) -> u64 {
        self.empty_block_index
            .and_then(|i| self.memory_blocks.get(i))
            .and_then(Option::as_ref)
            .filter(|block| block.sub_allocator.is_empty())
            .map_or(0, |block| block.size)
    }

    fn release_cached(&mut self) -> u64 {
        let Some(index) = self.empty_block_index.take() else {
            return 0;
        };
        let Some(slot) = self.memory_blocks.get_mut(index) else {
            return 0;
        };
        if !slot.as_ref().is_some_and(|block| {
            block.sub_allocator.is_empty() && block.sub_allocator.supports_general_allocations()
        }) {
            return 0;
        }
        if let Some(block) = slot.take() {
            let bytes = block.size;
            self.general_blocks.remove(index);
            drop(block);
            bytes
        } else {
            0
        }
    }

    fn allocate(
        &mut self,
        device: &ID3D12DeviceVersion,
        desc: &AllocationCreateDesc<'_>,

        #[cfg(feature = "std")] backtrace: Arc<Backtrace>,
        new_block_size: Option<u64>,
    ) -> AllocationResult<Allocation> {
        let size = desc.size;
        let alignment = desc.alignment;

        let allocation_type = AllocationType::Linear;
        let dedicated_allocation = false;
        let dedicated = dedicated_allocation || size > self.block_sizes.dedicated_threshold();
        if !dedicated {
            for index in self.general_blocks.search_order() {
                let block = self.memory_blocks[index].as_mut().ok_or_else(|| {
                    AllocationError::Internal("Indexed shared memory block is missing".into())
                })?;
                match block.sub_allocator.allocate(
                    size,
                    alignment,
                    allocation_type,
                    1,
                    desc.name,
                    #[cfg(feature = "std")]
                    backtrace.clone(),
                ) {
                    Ok((offset, chunk_id)) => {
                        if self.empty_block_index == Some(index) {
                            self.empty_block_index = None;
                        }

                        return Ok(Allocation {
                            chunk_id: Some(chunk_id),
                            size,
                            offset,
                            memory_block_index: index,
                            memory_type_index: self.memory_type_index,
                            name: Some(desc.name.into()),
                            heap: block.heap.clone(),
                        });
                    }
                    Err(AllocationError::OutOfMemory) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        let Some(block_size) = new_block_size else {
            return Err(AllocationError::OutOfMemory.into());
        };
        let mut block = MemoryBlock::new(
            device,
            if dedicated { size } else { block_size },
            &self.heap_properties,
            self.heap_category,
            dedicated,
        )?;
        let (offset, chunk_id) = match block.sub_allocator.allocate(
            size,
            alignment,
            allocation_type,
            1,
            desc.name,
            #[cfg(feature = "std")]
            backtrace,
        ) {
            Ok(value) => value,
            Err(error) => {
                drop(block);
                return Err(AllocationFailure::fatal(error));
            }
        };

        // Dedicated blocks take the lowest vacant slot, shared blocks the highest,
        // as the former reverse scan of every slot chose them.
        let index = if dedicated {
            self.memory_blocks.iter().position(Option::is_none)
        } else {
            self.memory_blocks.iter().rposition(Option::is_none)
        };
        let index = match index {
            Some(index) => {
                self.memory_blocks[index] = Some(block);
                index
            }
            None => {
                self.memory_blocks.push(Some(block));
                self.memory_blocks.len() - 1
            }
        };
        if !dedicated {
            self.general_blocks.insert(index);
        }
        let block = self.memory_blocks[index]
            .as_ref()
            .ok_or_else(|| AllocationError::Internal("Published memory block is missing".into()))?;

        Ok(Allocation {
            chunk_id: Some(chunk_id),
            size,
            offset,
            memory_block_index: index,
            memory_type_index: self.memory_type_index,
            name: Some(desc.name.into()),
            heap: block.heap.clone(),
        })
    }

    #[allow(clippy::needless_pass_by_value)]
    fn free(&mut self, allocation: Allocation) -> Result<()> {
        let block_idx = allocation.memory_block_index;

        let mem_block = self.memory_blocks[block_idx]
            .as_mut()
            .ok_or_else(|| AllocationError::Internal("Memory block must be Some.".into()))?;

        mem_block.sub_allocator.free(allocation.chunk_id)?;

        if !mem_block.sub_allocator.is_empty() {
            return Ok(());
        }
        let mut block_idx = block_idx;
        let general = mem_block.sub_allocator.supports_general_allocations();
        let block_size = mem_block.size;
        if general {
            let cached_size = self
                .empty_block_index
                .and_then(|i| self.memory_blocks[i].as_ref())
                .map(|block| block.size);
            if self
                .block_sizes
                .should_cache_empty_block(block_size, cached_size)
            {
                let previous = self.empty_block_index.replace(block_idx);
                if let Some(previous) = previous {
                    block_idx = previous;
                } else {
                    return Ok(());
                }
            }
        }
        {
            let block = self.memory_blocks[block_idx]
                .take()
                .ok_or_else(|| AllocationError::Internal("Memory block must be Some.".into()))?;

            if block.sub_allocator.supports_general_allocations() {
                self.general_blocks.remove(block_idx);
            }

            // Note that `block` will be destroyed on `drop` here
        }

        Ok(())
    }
}

pub struct Allocator {
    device: ID3D12DeviceVersion,
    debug_settings: AllocatorDebugSettings,
    memory_types: Vec<MemoryType>,
}

impl Allocator {
    pub fn device(&self) -> &ID3D12DeviceVersion {
        &self.device
    }

    pub fn new(desc: &AllocatorCreateDesc) -> Result<Self> {
        // Perform AddRef on the device
        let device = desc.device.clone();

        // Query device for feature level
        let mut options = Default::default();
        unsafe {
            device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS,
                <*mut D3D12_FEATURE_DATA_D3D12_OPTIONS>::cast(&mut options),
                size_of_val(&options) as u32,
            )
        }
        .map_err(|e| {
            AllocationError::Internal(format!("ID3D12Device::CheckFeatureSupport failed: {e}"))
        })?;

        let is_heap_tier1 = options.ResourceHeapTier == D3D12_RESOURCE_HEAP_TIER_1;

        let heap_types = [
            (
                MemoryLocation::GpuOnly,
                D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_DEFAULT,
                    ..Default::default()
                },
            ),
            (
                MemoryLocation::CpuToGpu,
                D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_CUSTOM,
                    CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE,
                    MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                    ..Default::default()
                },
            ),
            (
                MemoryLocation::GpuToCpu,
                D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_CUSTOM,
                    CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
                    MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                    ..Default::default()
                },
            ),
        ];

        let heap_types = if is_heap_tier1 {
            heap_types
                .iter()
                .flat_map(|(memory_location, heap_properties)| {
                    [
                        (HeapCategory::Buffer, *memory_location, *heap_properties),
                        (
                            HeapCategory::RtvDsvTexture,
                            *memory_location,
                            *heap_properties,
                        ),
                        (
                            HeapCategory::OtherTexture,
                            *memory_location,
                            *heap_properties,
                        ),
                    ]
                    .to_vec()
                })
                .collect::<Vec<_>>()
        } else {
            heap_types
                .iter()
                .map(|(memory_location, heap_properties)| {
                    (HeapCategory::All, *memory_location, *heap_properties)
                })
                .collect::<Vec<_>>()
        };

        let memory_types = heap_types
            .iter()
            .enumerate()
            .map(
                |(i, &(heap_category, memory_location, heap_properties))| MemoryType {
                    memory_blocks: Vec::default(),
                    memory_location,
                    heap_category,
                    heap_properties,
                    memory_type_index: i,
                    general_blocks: SharedBlockIndex::default(),
                    empty_block_index: None,
                    block_sizes: desc
                        .allocation_sizes
                        .block_sizes_for(uses_host_block_sizes(&heap_properties)),
                    committed_allocations: CommittedAllocationStatistics {
                        num_allocations: 0,
                        total_size: 0,
                    },
                },
            )
            .collect::<Vec<_>>();

        Ok(Self {
            memory_types,
            device,
            debug_settings: desc.debug_settings,
        })
    }

    fn allocate_type(
        &mut self,
        index: usize,
        desc: &AllocationCreateDesc<'_>,
        #[cfg(feature = "std")] backtrace: &Arc<Backtrace>,
        block_size: Option<u64>,
    ) -> AllocationResult<Allocation> {
        self.memory_types[index].allocate(
            &self.device,
            desc,
            #[cfg(feature = "std")]
            backtrace.clone(),
            block_size,
        )
    }

    pub fn allocate(&mut self, desc: &AllocationCreateDesc<'_>) -> Result<Allocation> {
        let size = desc.size;
        let alignment = desc.alignment;

        #[cfg(feature = "std")]
        let backtrace = Arc::new(if self.debug_settings.store_stack_traces {
            Backtrace::force_capture()
        } else {
            Backtrace::disabled()
        });

        if self.debug_settings.log_allocations {
            debug!(
                "Allocating `{}` of {} bytes with an alignment of {}.",
                desc.name, size, alignment
            );
            #[cfg(feature = "std")]
            if self.debug_settings.log_stack_traces {
                let backtrace = Backtrace::force_capture();
                debug!("Allocation stack trace: {backtrace}");
            }
        }

        if size == 0 || !alignment.is_power_of_two() {
            return Err(AllocationError::InvalidAllocationCreateDesc);
        }

        let index = self
            .memory_types
            .iter()
            .position(|ty| {
                let location =
                    desc.location == MemoryLocation::Unknown || desc.location == ty.memory_location;
                let category = ty.heap_category == HeapCategory::All
                    || ty.heap_category == desc.resource_category.into();
                location && category
            })
            .ok_or(AllocationError::NoCompatibleMemoryTypeFound)?;
        let mut attempted_size = self.memory_types[index].block_size(desc);
        let first_error = match self.allocate_type(
            index,
            desc,
            #[cfg(feature = "std")]
            &backtrace,
            Some(attempted_size),
        ) {
            Ok(allocation) => return Ok(allocation),
            Err(error) if error.is_memory_pressure() => error,
            Err(error) => return Err(error.error),
        };
        let mut can_shrink = first_error.may_shrink();
        if self.trim() != 0 {
            attempted_size = self.memory_types[index].block_size(desc);
            match self.allocate_type(
                index,
                desc,
                #[cfg(feature = "std")]
                &backtrace,
                Some(attempted_size),
            ) {
                Ok(allocation) => return Ok(allocation),
                Err(error) if error.is_memory_pressure() => {
                    if error.is_allocation_limit() {
                        return Err(error.error);
                    }
                    can_shrink = error.may_shrink();
                }
                Err(error) => return Err(error.error),
            }
        }
        let minimum = size
            .checked_add(D3D12_DEFAULT_MSAA_RESOURCE_PLACEMENT_ALIGNMENT as u64 - 1)
            .map_or(size, |size| {
                size & !(D3D12_DEFAULT_MSAA_RESOURCE_PLACEMENT_ALIGNMENT as u64 - 1)
            });
        while can_shrink && size <= self.memory_types[index].block_sizes.max {
            let Some(next) = crate::smaller_block_size(
                attempted_size,
                minimum,
                D3D12_DEFAULT_MSAA_RESOURCE_PLACEMENT_ALIGNMENT as u64,
            ) else {
                break;
            };
            attempted_size = next;
            match self.allocate_type(
                index,
                desc,
                #[cfg(feature = "std")]
                &backtrace,
                Some(attempted_size),
            ) {
                Ok(allocation) => return Ok(allocation),
                Err(error) if error.is_memory_pressure() => {
                    if error.is_allocation_limit() {
                        return Err(error.error);
                    }
                    can_shrink = error.may_shrink();
                }
                Err(error) => return Err(error.error),
            }
        }
        Err(first_error.error)
    }

    /// Returns the allocator capacity held by cached empty blocks.
    pub fn cached_capacity(&self) -> u64 {
        self.memory_types.iter().map(MemoryType::cached_size).sum()
    }

    /// Releases cached empty blocks and returns bytes removed from allocator capacity.
    /// Live indices remain valid. This does not wait for GPU work or release external references.
    pub fn trim(&mut self) -> u64 {
        self.memory_types
            .iter_mut()
            .map(|ty| ty.release_cached())
            .sum()
    }

    /// Releases largest cached blocks until their total capacity is at most `bytes`.
    /// The target applies to empty cached capacity, not live allocations or an OS memory budget.
    pub fn trim_to(&mut self, bytes: u64) -> u64 {
        let mut cached = self.cached_capacity();
        let before = cached;
        while cached > bytes {
            let Some((index, size)) = self
                .memory_types
                .iter()
                .enumerate()
                .map(|(index, ty)| (index, ty.cached_size()))
                .max_by_key(|(_, size)| *size)
                .filter(|(_, size)| *size != 0)
            else {
                break;
            };
            let released = self.memory_types[index].release_cached();
            debug_assert_eq!(released, size);
            if released == 0 {
                break;
            }
            cached -= released;
        }
        before - cached
    }

    pub fn free(&mut self, allocation: Allocation) -> Result<()> {
        if self.debug_settings.log_frees {
            let name = allocation.name.as_deref().unwrap_or("<null>");
            debug!("Freeing `{name}`.");
            #[cfg(feature = "std")]
            if self.debug_settings.log_stack_traces {
                let backtrace = Backtrace::force_capture();
                debug!("Free stack trace: {backtrace}");
            }
        }

        if allocation.is_null() {
            return Ok(());
        }

        self.memory_types[allocation.memory_type_index].free(allocation)?;

        Ok(())
    }

    pub fn rename_allocation(&mut self, allocation: &mut Allocation, name: &str) -> Result<()> {
        allocation.name = Some(name.into());

        if allocation.is_null() {
            return Ok(());
        }

        let mem_type = &mut self.memory_types[allocation.memory_type_index];
        let mem_block = mem_type.memory_blocks[allocation.memory_block_index]
            .as_mut()
            .ok_or_else(|| AllocationError::Internal("Memory block must be Some.".into()))?;

        mem_block
            .sub_allocator
            .rename_allocation(allocation.chunk_id, name)?;

        Ok(())
    }

    pub fn report_memory_leaks(&self, log_level: Level) {
        for (mem_type_i, mem_type) in self.memory_types.iter().enumerate() {
            for (block_i, mem_block) in mem_type.memory_blocks.iter().enumerate() {
                if let Some(mem_block) = mem_block {
                    mem_block
                        .sub_allocator
                        .report_memory_leaks(log_level, mem_type_i, block_i);
                }
            }
        }
    }

    fn d3d12_resource_desc_1(desc: &D3D12_RESOURCE_DESC) -> D3D12_RESOURCE_DESC1 {
        D3D12_RESOURCE_DESC1 {
            Dimension: desc.Dimension,
            Alignment: desc.Alignment,
            Width: desc.Width,
            Height: desc.Height,
            DepthOrArraySize: desc.DepthOrArraySize,
            MipLevels: desc.MipLevels,
            Format: desc.Format,
            SampleDesc: desc.SampleDesc,
            Layout: desc.Layout,
            Flags: desc.Flags,
            // TODO: This is the only new field
            SamplerFeedbackMipRegion: D3D12_MIP_REGION::default(),
        }
    }

    fn resource_allocation_info(
        device: &ID3D12DeviceVersion,
        desc: &ResourceCreateDesc<'_>,
    ) -> D3D12_RESOURCE_ALLOCATION_INFO {
        match device {
            ID3D12DeviceVersion::Device(device) => unsafe {
                device.GetResourceAllocationInfo(0, &[*desc.resource_desc])
            },
            ID3D12DeviceVersion::Device10(device) => unsafe {
                device.GetResourceAllocationInfo(0, &[*desc.resource_desc])
            },
            ID3D12DeviceVersion::Device12(device) => unsafe {
                let resource_desc1 = Self::d3d12_resource_desc_1(desc.resource_desc);

                let resource_descs = &[resource_desc1];

                // We always have one resource desc, hence we only have one mapping castable format array
                let num_castable_formats = desc.castable_formats.len() as u32;
                let num_castable_formats_array = &[num_castable_formats];

                let castable_formats_array = &[desc.castable_formats.as_ptr()];

                let (num_castable_formats_opt, castable_formats_opt) = if num_castable_formats > 0 {
                    (
                        Some(num_castable_formats_array.as_ptr()),
                        Some(castable_formats_array.as_ptr()),
                    )
                } else {
                    (None, None)
                };

                device.GetResourceAllocationInfo3(
                    0,
                    resource_descs.len() as u32,
                    resource_descs.as_ptr(),
                    num_castable_formats_opt,
                    castable_formats_opt,
                    None,
                )
            },
        }
    }

    /// Create a resource according to the provided parameters.
    /// Created resources should be freed at the end of their lifetime by calling [`Self::free_resource()`].
    pub fn create_resource(&mut self, desc: &ResourceCreateDesc<'_>) -> Result<Resource> {
        match desc.resource_type {
            ResourceType::Committed {
                heap_properties,
                heap_flags,
            } => {
                let mut result: Option<ID3D12Resource> = None;

                let clear_value: Option<*const D3D12_CLEAR_VALUE> =
                    desc.clear_value.map(|v| -> *const _ { v });

                if let Err(e) = unsafe {
                    match (&self.device, desc.initial_state_or_layout) {
                        (_, ResourceStateOrBarrierLayout::ResourceState(_))
                            if !desc.castable_formats.is_empty() =>
                        {
                            return Err(AllocationError::CastableFormatsRequiresEnhancedBarriers)
                        }
                        (
                            ID3D12DeviceVersion::Device12(device),
                            ResourceStateOrBarrierLayout::BarrierLayout(initial_layout),
                        ) => {
                            let resource_desc1 = Self::d3d12_resource_desc_1(desc.resource_desc);
                            device.CreateCommittedResource3(
                                *heap_properties,
                                *heap_flags,
                                &resource_desc1,
                                initial_layout,
                                clear_value,
                                None, // TODO
                                Some(desc.castable_formats),
                                &mut result,
                            )
                        }
                        (_, ResourceStateOrBarrierLayout::BarrierLayout(_))
                            if !desc.castable_formats.is_empty() =>
                        {
                            return Err(AllocationError::CastableFormatsRequiresAtLeastDevice12)
                        }
                        (
                            ID3D12DeviceVersion::Device10(device),
                            ResourceStateOrBarrierLayout::BarrierLayout(initial_layout),
                        ) => {
                            let resource_desc1 = Self::d3d12_resource_desc_1(desc.resource_desc);

                            device.CreateCommittedResource3(
                                *heap_properties,
                                *heap_flags,
                                &resource_desc1,
                                initial_layout,
                                clear_value,
                                None, // TODO
                                None,
                                &mut result,
                            )
                        }
                        (_, ResourceStateOrBarrierLayout::BarrierLayout(_)) => {
                            return Err(AllocationError::BarrierLayoutNeedsDevice10)
                        }
                        (device, ResourceStateOrBarrierLayout::ResourceState(initial_state)) => {
                            device.CreateCommittedResource(
                                *heap_properties,
                                *heap_flags,
                                desc.resource_desc,
                                initial_state,
                                clear_value,
                                &mut result,
                            )
                        }
                    }
                } {
                    if e.code() == DXGI_ERROR_DEVICE_REMOVED {
                        return Err(AllocationError::Internal(format!(
                            "ID3D12Device::CreateCommittedResource DEVICE_REMOVED: {:?}",
                            unsafe { self.device.GetDeviceRemovedReason() }
                        )));
                    }
                    return Err(AllocationError::Internal(format!(
                        "ID3D12Device::CreateCommittedResource failed: {e}"
                    )));
                }

                let resource = result.ok_or_else(|| {
                    AllocationError::Internal(
                        "CreateCommittedResource succeeded without returning a resource".into(),
                    )
                })?;

                let allocation_info = Self::resource_allocation_info(&self.device, desc);

                let memory_type = self
                    .memory_types
                    .iter_mut()
                    .find(|memory_type| {
                        let is_location_compatible = desc.memory_location
                            == MemoryLocation::Unknown
                            || desc.memory_location == memory_type.memory_location;

                        let is_category_compatible = memory_type.heap_category == HeapCategory::All
                            || memory_type.heap_category == desc.resource_category.into();

                        is_location_compatible && is_category_compatible
                    })
                    .ok_or(AllocationError::NoCompatibleMemoryTypeFound)?;

                memory_type.committed_allocations.num_allocations += 1;
                memory_type.committed_allocations.total_size += allocation_info.SizeInBytes;

                Ok(Resource {
                    name: desc.name.into(),
                    allocation: None,
                    resource: Some(resource),
                    size: allocation_info.SizeInBytes,
                    memory_location: desc.memory_location,
                    memory_type_index: Some(memory_type.memory_type_index),
                })
            }
            ResourceType::Placed => {
                let allocation_desc = {
                    let allocation_info = Self::resource_allocation_info(&self.device, desc);

                    AllocationCreateDesc {
                        name: desc.name,
                        location: desc.memory_location,
                        size: allocation_info.SizeInBytes,
                        alignment: allocation_info.Alignment.max(desc.resource_desc.Alignment),
                        resource_category: desc.resource_category,
                    }
                };

                let allocation = self.allocate(&allocation_desc)?;

                // Keep native output local so a partially returned resource is dropped
                // before its backing allocation is returned to the pool on every error.
                let created = (|| {
                    let mut result: Option<ID3D12Resource> = None;
                    if let Err(e) = unsafe {
                        match (&self.device, desc.initial_state_or_layout) {
                            (_, ResourceStateOrBarrierLayout::ResourceState(_))
                                if !desc.castable_formats.is_empty() =>
                            {
                                return Err(
                                    AllocationError::CastableFormatsRequiresEnhancedBarriers,
                                )
                            }
                            (
                                ID3D12DeviceVersion::Device12(device),
                                ResourceStateOrBarrierLayout::BarrierLayout(initial_layout),
                            ) => {
                                let resource_desc1 =
                                    Self::d3d12_resource_desc_1(desc.resource_desc);
                                device.CreatePlacedResource2(
                                    allocation.heap(),
                                    allocation.offset(),
                                    &resource_desc1,
                                    initial_layout,
                                    None,
                                    Some(desc.castable_formats),
                                    &mut result,
                                )
                            }
                            (_, ResourceStateOrBarrierLayout::BarrierLayout(_))
                                if !desc.castable_formats.is_empty() =>
                            {
                                return Err(AllocationError::CastableFormatsRequiresAtLeastDevice12)
                            }
                            (
                                ID3D12DeviceVersion::Device10(device),
                                ResourceStateOrBarrierLayout::BarrierLayout(initial_layout),
                            ) => {
                                let resource_desc1 =
                                    Self::d3d12_resource_desc_1(desc.resource_desc);
                                device.CreatePlacedResource2(
                                    allocation.heap(),
                                    allocation.offset(),
                                    &resource_desc1,
                                    initial_layout,
                                    None,
                                    None,
                                    &mut result,
                                )
                            }
                            (_, ResourceStateOrBarrierLayout::BarrierLayout(_)) => {
                                return Err(AllocationError::BarrierLayoutNeedsDevice10)
                            }
                            (
                                device,
                                ResourceStateOrBarrierLayout::ResourceState(initial_state),
                            ) => device.CreatePlacedResource(
                                allocation.heap(),
                                allocation.offset(),
                                desc.resource_desc,
                                initial_state,
                                None,
                                &mut result,
                            ),
                        }
                    } {
                        if e.code() == DXGI_ERROR_DEVICE_REMOVED {
                            return Err(AllocationError::Internal(format!(
                                "ID3D12Device::CreatePlacedResource DEVICE_REMOVED: {:?}",
                                unsafe { self.device.GetDeviceRemovedReason() }
                            )));
                        }
                        return Err(AllocationError::Internal(format!(
                            "ID3D12Device::CreatePlacedResource failed: {e}"
                        )));
                    }

                    result.ok_or_else(|| {
                        AllocationError::Internal(
                            "CreatePlacedResource succeeded without returning a resource".into(),
                        )
                    })
                })();
                let resource = match created {
                    Ok(resource) => resource,
                    Err(error) => {
                        // Report the creation failure; a failed rollback must not mask it.
                        if let Err(free_error) = self.free(allocation) {
                            log::error!("Failed to release the allocation of a failed resource: {free_error}");
                        }
                        return Err(error);
                    }
                };
                let size = allocation.size();
                Ok(Resource {
                    name: desc.name.into(),
                    allocation: Some(allocation),
                    resource: Some(resource),
                    size,
                    memory_location: desc.memory_location,
                    memory_type_index: None,
                })
            }
        }
    }

    /// Free a resource and its memory.
    pub fn free_resource(&mut self, mut resource: Resource) -> Result<()> {
        // Explicitly drop the resource (which is backed by a refcounted COM object)
        // before freeing allocated memory. Windows-rs performs a Release() on drop().
        let _ = resource
            .resource
            .take()
            .expect("Resource was already freed.");

        if let Some(allocation) = resource.allocation.take() {
            self.free(allocation)
        } else {
            // Dx12 CommittedResources do not have an application managed allocation.
            // We only have to update the tracked allocation count and memory usage.
            if let Some(memory_type_index) = resource.memory_type_index {
                let memory_type = &mut self.memory_types[memory_type_index];

                memory_type.committed_allocations.num_allocations -= 1;
                memory_type.committed_allocations.total_size -= resource.size;
            }
            Ok(())
        }
    }

    pub fn generate_report(&self) -> AllocatorReport {
        let mut allocations = vec![];
        let mut blocks = vec![];
        let mut total_capacity_bytes = 0;

        for memory_type in &self.memory_types {
            for block in memory_type.memory_blocks.iter().flatten() {
                total_capacity_bytes += block.size;
                let first_allocation = allocations.len();
                allocations.extend(block.sub_allocator.report_allocations());
                blocks.push(MemoryBlockReport {
                    size: block.size,
                    allocations: first_allocation..allocations.len(),
                });
            }
        }

        let total_allocated_bytes = allocations.iter().map(|report| report.size).sum();

        AllocatorReport {
            allocations,
            blocks,
            total_allocated_bytes,
            total_capacity_bytes,
        }
    }

    /// Current total capacity of memory blocks allocated on the device, in bytes
    pub fn capacity(&self) -> u64 {
        let mut total_capacity_bytes = 0;

        for memory_type in &self.memory_types {
            for block in memory_type.memory_blocks.iter().flatten() {
                total_capacity_bytes += block.size;
            }
        }

        total_capacity_bytes
    }
}

impl fmt::Debug for Allocator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.generate_report().fmt(f)
    }
}

impl Drop for Allocator {
    fn drop(&mut self) {
        if self.debug_settings.log_leaks_on_shutdown {
            self.report_memory_leaks(Level::Warn);
        }

        // Because Rust drop rules drop members in source-code order (that would be the
        // ID3D12Device before the ID3D12Heaps nested in these memory blocks), free
        // all remaining memory blocks manually first by dropping.
        for mem_type in self.memory_types.iter_mut() {
            mem_type.memory_blocks.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn props(
        ty: D3D12_HEAP_TYPE,
        page: D3D12_CPU_PAGE_PROPERTY,
        pool: D3D12_MEMORY_POOL,
    ) -> D3D12_HEAP_PROPERTIES {
        D3D12_HEAP_PROPERTIES {
            Type: ty,
            CPUPageProperty: page,
            MemoryPoolPreference: pool,
            ..Default::default()
        }
    }

    #[test]
    fn host_block_sizes_follow_cpu_visibility() {
        let unknown = (D3D12_CPU_PAGE_PROPERTY_UNKNOWN, D3D12_MEMORY_POOL_UNKNOWN);
        // Heaps gpu-allocator creates.
        assert!(!uses_host_block_sizes(&props(
            D3D12_HEAP_TYPE_DEFAULT,
            unknown.0,
            unknown.1
        )));
        assert!(uses_host_block_sizes(&props(
            D3D12_HEAP_TYPE_CUSTOM,
            D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE,
            D3D12_MEMORY_POOL_L0
        )));
        assert!(uses_host_block_sizes(&props(
            D3D12_HEAP_TYPE_CUSTOM,
            D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            D3D12_MEMORY_POOL_L0
        )));
        // Abstract CPU-visible heap types (incl. GPU_UPLOAD = 5, CPU-visible VRAM).
        assert!(uses_host_block_sizes(&props(
            D3D12_HEAP_TYPE_UPLOAD,
            unknown.0,
            unknown.1
        )));
        assert!(uses_host_block_sizes(&props(
            D3D12_HEAP_TYPE_READBACK,
            unknown.0,
            unknown.1
        )));
        assert!(uses_host_block_sizes(&props(
            D3D12_HEAP_TYPE_GPU_UPLOAD,
            unknown.0,
            unknown.1
        )));
        // GPU-only custom heaps (what wgpu uses for committed GPU-only resources).
        assert!(!uses_host_block_sizes(&props(
            D3D12_HEAP_TYPE_CUSTOM,
            D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE,
            D3D12_MEMORY_POOL_L1
        )));
        assert!(!uses_host_block_sizes(&props(
            D3D12_HEAP_TYPE_CUSTOM,
            D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE,
            D3D12_MEMORY_POOL_L0
        )));
        // CPU-visible VRAM through a custom heap (equivalent to GPU_UPLOAD).
        assert!(uses_host_block_sizes(&props(
            D3D12_HEAP_TYPE_CUSTOM,
            D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE,
            D3D12_MEMORY_POOL_L1
        )));
    }

    #[test]
    fn previous_rule_differs_only_for_gpu_only_custom_heaps() {
        // The rule this replaces, kept here only to document where the two differ.
        let previous = |p: &D3D12_HEAP_PROPERTIES| p.Type != D3D12_HEAP_TYPE_DEFAULT;
        let gpu_only_custom = props(
            D3D12_HEAP_TYPE_CUSTOM,
            D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE,
            D3D12_MEMORY_POOL_L1,
        );
        assert!(previous(&gpu_only_custom));
        assert!(!uses_host_block_sizes(&gpu_only_custom));
    }
    #[test]
    fn unknown_heap_and_page_properties_are_not_assumed_mappable() {
        assert!(!uses_host_block_sizes(&props(
            D3D12_HEAP_TYPE(1234),
            D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            D3D12_MEMORY_POOL_L0,
        )));
        for page in [
            D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
            D3D12_CPU_PAGE_PROPERTY(1234),
        ] {
            assert!(!uses_host_block_sizes(&props(
                D3D12_HEAP_TYPE_CUSTOM,
                page,
                D3D12_MEMORY_POOL_L0
            )));
        }
    }
}

#[cfg(all(test, feature = "std"))]
mod pressure_tests;

#[cfg(all(test, feature = "std"))]
mod resource_tests;
