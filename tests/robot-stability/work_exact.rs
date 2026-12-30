
impl VirtioPciDevice {
    /// Caller has already checked the bus and only authorizes this function.
    pub(crate) fn workspace_slot() -> Option<Self> {
        let d = work_station::SLOT;
        let id = pci::read_config_u32(0, d, 0, 0);
        if id != ((u32::from(VIRTIO_BLK_MODERN) << 16) | u32::from(VIRTIO_VENDOR)) {
            return None;
        }
        let p = Self::resolve(0, d, 0)?;
        ((p.bus, p.dev, p.func) == (0, d, 0)
            && pci::read_config_u32(0, d, 0, 0) == id).then_some(p)
    }
}
