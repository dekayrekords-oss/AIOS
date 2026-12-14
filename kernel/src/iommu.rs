//! Architecture-neutral DMA mapping interface.

#[cfg(target_arch = "x86_64")]
use crate::arch::x86_64::iommu as arch_iommu;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IommuDevId { pub segment: u16, pub bus: u8, pub dev: u8, pub func: u8 }

#[derive(Clone, Copy, Debug, Default)]
pub struct DmaAttrs { pub read: bool, pub write: bool }

pub trait IommuBackend {
    fn init(&self) -> Result<(), &'static str>;
    fn is_initialized(&self) -> bool;
    fn map_dma(&self, dev: IommuDevId, iova: u64, pa: u64, len: u64, attrs: DmaAttrs) -> Result<(), &'static str>;
    fn unmap_dma(&self, dev: IommuDevId, iova: u64, len: u64) -> Result<(), &'static str>;
    fn report(&self);
    fn report_faults(&self) -> bool;
}

impl DmaAttrs {
    pub const fn read_write() -> Self { Self { read: true, write: true } }
}

pub fn init() -> Result<(), &'static str> {
    #[cfg(target_arch = "x86_64")]
    { use crate::iommu::IommuBackend; arch_iommu::backend().init() }
    #[cfg(not(target_arch = "x86_64"))]
    { Err("VT-d is unavailable on this architecture") }
}

pub fn is_vtd_initialized() -> bool {
    #[cfg(target_arch = "x86_64")]
    { use crate::iommu::IommuBackend; arch_iommu::backend().is_initialized() }
    #[cfg(not(target_arch = "x86_64"))]
    { false }
}

pub fn is_initialized() -> bool {
    is_vtd_initialized()
}

pub fn map_at(dev: IommuDevId, iova: u64, pa: u64, len: u64, attrs: DmaAttrs) -> Result<(), &'static str> {
    #[cfg(target_arch = "x86_64")]
    { use crate::iommu::IommuBackend; arch_iommu::backend().map_dma(dev, iova, pa, len, attrs) }
    #[cfg(not(target_arch = "x86_64"))]
    { let _ = (dev, iova, pa, len, attrs); Err("DMA remapping is unavailable on this architecture") }
}

pub fn map(dev: IommuDevId, pa: u64, len: u64, attrs: DmaAttrs) -> Result<u64, &'static str> {
    let iova = pa;
    map_at(dev, iova, pa, len, attrs)?;
    Ok(iova)
}

pub fn unmap(dev: IommuDevId, iova: u64, len: u64) -> Result<(), &'static str> {
    #[cfg(target_arch = "x86_64")]
    { use crate::iommu::IommuBackend; arch_iommu::backend().unmap_dma(dev, iova, len) }
    #[cfg(not(target_arch = "x86_64"))]
    { let _ = (dev, iova, len); Err("DMA remapping is unavailable on this architecture") }
}

pub fn report() {
    #[cfg(target_arch = "x86_64")]
    { use crate::iommu::IommuBackend; arch_iommu::backend().report() }
}

pub fn report_faults() -> bool {
    #[cfg(target_arch = "x86_64")]
    { use crate::iommu::IommuBackend; arch_iommu::backend().report_faults() }
    #[cfg(not(target_arch = "x86_64"))]
    { false }
}
