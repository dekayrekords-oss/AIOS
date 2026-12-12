//! UEFI GOP discovery and framebuffer acquisition before ExitBootServices.

use super::framebuffer::{FramebufferDescriptor, FramebufferError, PixelFormat};
use uefi::boot;
use uefi::proto::console::gop::GraphicsOutput;

/// Query the UEFI Graphics Output Protocol and extract the active mode descriptor.
pub fn acquire_gop() -> Result<FramebufferDescriptor, FramebufferError> {
    let handle = boot::get_handle_for_protocol::<GraphicsOutput>()
        .map_err(|_| FramebufferError::DeviceNotFound)?;

    let mut gop = boot::open_protocol_exclusive::<GraphicsOutput>(handle)
        .map_err(|_| FramebufferError::ProtocolOpenFailed)?;

    let mode_info = gop.current_mode_info();
    let (width, height) = mode_info.resolution();
    let stride = mode_info.stride();
    let uefi_format = mode_info.pixel_format();

    let format = match uefi_format {
        uefi::proto::console::gop::PixelFormat::Rgb => PixelFormat::Rgb,
        uefi::proto::console::gop::PixelFormat::Bgr => PixelFormat::Bgr,
        _ => return Err(FramebufferError::UnsupportedFormat),
    };

    let mut fb = gop.frame_buffer();
    let phys_addr = fb.as_mut_ptr() as u64;
    let size_bytes = fb.size();

    let desc = FramebufferDescriptor::new(width, height, stride, format, phys_addr, size_bytes);

    desc.validate()?;
    Ok(desc)
}
