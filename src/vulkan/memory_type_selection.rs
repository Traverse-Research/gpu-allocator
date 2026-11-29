use super::vk;
use crate::MemoryLocation;

/// Optional device features used by the Vulkan allocator.
///
/// The defaults preserve the behavior of [`super::Allocator::new`].
#[derive(Clone, Copy, Debug, Default)]
pub struct AllocatorCreateOptions {
    pub(super) device_coherent_memory: bool,
}

impl AllocatorCreateOptions {
    /// Allows memory types with `VK_MEMORY_PROPERTY_DEVICE_COHERENT_BIT_AMD`.
    ///
    /// The caller must have enabled `VK_AMD_device_coherent_memory` and its
    /// `deviceCoherentMemory` feature when creating the logical device; this
    /// option does not enable them, and physical-device support alone is not
    /// sufficient.
    ///
    /// Device-coherent memory can be substantially slower and is principally
    /// useful for GPU crash diagnostics. It is therefore never preferred: such a
    /// type is used only when the allocation's `memory_type_bits` exclude every
    /// other compatible type, or when allocating from all of them failed. The
    /// location's required properties still apply.
    pub fn with_device_coherent_memory(mut self, enabled: bool) -> Self {
        self.device_coherent_memory = enabled;
        self
    }
}

/// Candidate memory types for each [`MemoryLocation`], resolved once from the
/// device's memory properties.
///
/// Each location holds disjoint bit masks in search order: preferred types,
/// other compatible types, and then (only when enabled) the same two tiers for
/// device-coherent types.
pub(super) struct MemoryTypeSelection([[u32; TIERS]; 4]);

const TIERS: usize = 4;

fn location_index(location: MemoryLocation) -> usize {
    match location {
        MemoryLocation::GpuOnly => 0,
        MemoryLocation::CpuToGpu => 1,
        MemoryLocation::GpuToCpu => 2,
        MemoryLocation::Unknown => 3,
    }
}

impl MemoryTypeSelection {
    pub(super) fn new(types: &[vk::MemoryType], options: AllocatorCreateOptions) -> Self {
        let mut tiers = [[0; TIERS]; 4];
        for location in [
            MemoryLocation::GpuOnly,
            MemoryLocation::CpuToGpu,
            MemoryLocation::GpuToCpu,
            MemoryLocation::Unknown,
        ] {
            let required = match location {
                MemoryLocation::GpuOnly => vk::MemoryPropertyFlags::DEVICE_LOCAL,
                MemoryLocation::CpuToGpu | MemoryLocation::GpuToCpu => {
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT
                }
                MemoryLocation::Unknown => vk::MemoryPropertyFlags::empty(),
            };
            let preferred = required
                | match location {
                    MemoryLocation::CpuToGpu => vk::MemoryPropertyFlags::DEVICE_LOCAL,
                    MemoryLocation::GpuToCpu => vk::MemoryPropertyFlags::HOST_CACHED,
                    _ => vk::MemoryPropertyFlags::empty(),
                };
            let location = &mut tiers[location_index(location)];
            for (index, ty) in types.iter().enumerate() {
                let flags = ty.property_flags;
                if !flags.contains(required) {
                    continue;
                }
                // Device-uncached AMD types are always also device-coherent.
                let coherent = flags.contains(vk::MemoryPropertyFlags::DEVICE_COHERENT_AMD);
                if coherent && !options.device_coherent_memory {
                    continue;
                }
                let tier = usize::from(!flags.contains(preferred)) + 2 * usize::from(coherent);
                location[tier] |= 1 << index;
            }
        }
        Self(tiers)
    }

    /// Returns the eligible memory types allowed by `memory_type_bits`, in
    /// search order, without allocating.
    pub(super) fn indices(
        &self,
        location: MemoryLocation,
        memory_type_bits: u32,
    ) -> MemoryTypeIndices {
        let mut tiers = self.0[location_index(location)];
        for tier in &mut tiers {
            *tier &= memory_type_bits;
        }
        MemoryTypeIndices { tiers, tier: 0 }
    }
}

#[derive(Clone, Copy)]
pub(super) struct MemoryTypeIndices {
    tiers: [u32; TIERS],
    tier: usize,
}

impl MemoryTypeIndices {
    pub(super) fn is_empty(&self) -> bool {
        self.tiers[self.tier..].iter().all(|&tier| tier == 0)
    }

    /// Keeps only the remaining types for which `keep` returns true, in order.
    pub(super) fn retain(&mut self, mut keep: impl FnMut(usize) -> bool) {
        for tier in &mut self.tiers[self.tier..] {
            let mut bits = *tier;
            while bits != 0 {
                let index = bits.trailing_zeros();
                bits &= bits - 1;
                if !keep(index as usize) {
                    *tier &= !(1 << index);
                }
            }
        }
    }
}

impl Iterator for MemoryTypeIndices {
    type Item = usize;

    fn next(&mut self) -> Option<Self::Item> {
        while let Some(mask) = self.tiers.get_mut(self.tier) {
            if *mask != 0 {
                let index = mask.trailing_zeros() as usize;
                *mask &= *mask - 1;
                return Some(index);
            }
            self.tier += 1;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{vec, vec::Vec};

    #[test]
    fn full_type_mask_preserves_preference_and_visits_bit_31_once() {
        let mut types = [vk::MemoryType::default(); 32];
        for ty in &mut types {
            ty.property_flags =
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        }
        types[31].property_flags |= vk::MemoryPropertyFlags::DEVICE_LOCAL;
        let selection = MemoryTypeSelection::new(&types, AllocatorCreateOptions::default());
        let indices: Vec<_> = selection
            .indices(MemoryLocation::CpuToGpu, u32::MAX)
            .collect();
        assert_eq!(indices.len(), 32);
        assert_eq!(indices[0], 31);
        assert_eq!(indices[1..], (0..31).collect::<Vec<_>>());
        assert_eq!(
            selection
                .indices(MemoryLocation::CpuToGpu, 1 << 31)
                .collect::<Vec<_>>(),
            vec![31]
        );
        assert!(selection.indices(MemoryLocation::CpuToGpu, 0).is_empty());
    }

    #[test]
    fn device_coherent_types_follow_every_ordinary_compatible_type() {
        let host = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let local = vk::MemoryPropertyFlags::DEVICE_LOCAL;
        let amd = vk::MemoryPropertyFlags::DEVICE_COHERENT_AMD
            | vk::MemoryPropertyFlags::DEVICE_UNCACHED_AMD;
        // Representative AMD layout: ordinary types first, coherent variants after.
        let flags = [
            local,
            host,
            host | local,
            amd | local,
            amd | host,
            amd | host | local,
        ];
        let types: Vec<_> = flags
            .iter()
            .map(|&property_flags| vk::MemoryType {
                property_flags,
                heap_index: 0,
            })
            .collect();
        let order = |options, location| {
            MemoryTypeSelection::new(&types, options)
                .indices(location, u32::MAX)
                .collect::<Vec<_>>()
        };
        let enabled = AllocatorCreateOptions::default().with_device_coherent_memory(true);
        let disabled = AllocatorCreateOptions::default();
        assert_eq!(order(disabled, MemoryLocation::CpuToGpu), vec![2, 1]);
        assert_eq!(order(enabled, MemoryLocation::CpuToGpu), vec![2, 1, 5, 4]);
        assert_eq!(order(enabled, MemoryLocation::GpuOnly), vec![0, 2, 3, 5]);
        assert_eq!(
            order(enabled, MemoryLocation::Unknown),
            vec![0, 1, 2, 3, 4, 5]
        );
        let mut indices =
            MemoryTypeSelection::new(&types, enabled).indices(MemoryLocation::CpuToGpu, 1 << 4);
        assert!(!indices.is_empty());
        assert_eq!(indices.next(), Some(4));
        assert!(indices.is_empty());
        assert_eq!(indices.next(), None);
    }

    #[test]
    fn retain_filters_every_tier_and_keeps_order() {
        let host = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let flags = [
            host,
            host | vk::MemoryPropertyFlags::DEVICE_LOCAL,
            host | vk::MemoryPropertyFlags::DEVICE_COHERENT_AMD,
            host,
        ];
        let types: Vec<_> = flags
            .iter()
            .map(|&property_flags| vk::MemoryType {
                property_flags,
                heap_index: 0,
            })
            .collect();
        let options = AllocatorCreateOptions::default().with_device_coherent_memory(true);
        let mut indices =
            MemoryTypeSelection::new(&types, options).indices(MemoryLocation::CpuToGpu, u32::MAX);
        assert_eq!(indices.next(), Some(1));
        let mut rest = indices;
        rest.retain(|index| index != 3);
        assert_eq!(rest.collect::<Vec<_>>(), vec![0, 2]);
        indices.retain(|_| false);
        assert!(indices.is_empty());
    }
}
