//! Framebuffer descriptor, format definitions, and validation logic.
//!
//! Provides the data structures and arithmetic validation for linear
//! framebuffers acquired from UEFI GOP (Graphics Output Protocol).
//!
//! This module contains pure data structures and algorithms with no firmware
//! or allocator dependencies, enabling exhaustive host-side verification.

/// Pixel layout of the linear framebuffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PixelFormat {
    /// 32-bit color: 8 bits Red, 8 bits Green, 8 bits Blue, 8 bits padding.
    /// Byte 0: R, Byte 1: G, Byte 2: B, Byte 3: 0.
    Rgb = 0,
    /// 32-bit color: 8 bits Blue, 8 bits Green, 8 bits Red, 8 bits padding.
    /// Byte 0: B, Byte 1: G, Byte 2: R, Byte 3: 0.
    /// Standard format for OVMF and PC display hardware.
    Bgr = 1,
}

impl PixelFormat {
    /// Human-readable format name.
    pub const fn name(self) -> &'static str {
        match self {
            PixelFormat::Rgb => "RGB32",
            PixelFormat::Bgr => "BGR32",
        }
    }
}

/// Errors arising during framebuffer validation or acquisition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FramebufferError {
    /// Horizontal or vertical resolution is 0.
    ZeroDimension,
    /// Stride in pixels is smaller than the visible horizontal resolution.
    StrideSmallerThanWidth,
    /// Stride or resolution multiplication caused an arithmetic overflow.
    ArithmeticOverflow,
    /// The physical buffer size reported by firmware is smaller than the
    /// minimum required bytes calculated from (stride * height * 4).
    BufferSizeTooSmall { required: usize, actual: usize },
    /// Physical base address is null.
    NullAddress,
    /// Physical address plus buffer size overflows u64.
    AddressOverflow,
    /// The firmware mode uses an unsupported pixel format (e.g. a non-equivalent bitmask or BltOnly).
    UnsupportedFormat,
    /// RGB or BGR, wider than 1280 or taller than 800.
    AboveDesktopCap,
    /// RGB or BGR inside that ceiling, but `layout::compute` returned none.
    LayoutNone,
    /// No GOP device protocol was located in the UEFI environment.
    DeviceNotFound,
    /// Failed to open the GOP protocol exclusively.
    ProtocolOpenFailed,
}

/// Validated specification of a physical linear framebuffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FramebufferDescriptor {
    /// Visible horizontal resolution in pixels.
    pub width: usize,
    /// Visible vertical resolution in pixels.
    pub height: usize,
    /// Number of pixels per scanline (including alignment padding).
    pub stride: usize,
    /// Color format (RGB32 or BGR32).
    pub format: PixelFormat,
    /// Physical starting address in host/guest memory.
    pub phys_addr: u64,
    /// Total buffer size in bytes reported by firmware.
    pub size_bytes: usize,
}

impl FramebufferDescriptor {
    /// Construct an unvalidated descriptor.
    pub const fn new(
        width: usize,
        height: usize,
        stride: usize,
        format: PixelFormat,
        phys_addr: u64,
        size_bytes: usize,
    ) -> Self {
        Self {
            width,
            height,
            stride,
            format,
            phys_addr,
            size_bytes,
        }
    }

    /// Number of bytes per pixel (always 4 for 32-bit RGB/BGR).
    #[inline]
    pub const fn bytes_per_pixel(&self) -> usize {
        4
    }

    /// Calculate the minimum required buffer size in bytes with overflow checks.
    ///
    /// Requires `stride * bytes_per_pixel * height` bytes to safely cover all visible rows.
    pub fn required_bytes(&self) -> Result<usize, FramebufferError> {
        let bpp = self.bytes_per_pixel();
        let bytes_per_row = self
            .stride
            .checked_mul(bpp)
            .ok_or(FramebufferError::ArithmeticOverflow)?;
        bytes_per_row
            .checked_mul(self.height)
            .ok_or(FramebufferError::ArithmeticOverflow)
    }

    /// Number of whole 4 KiB pages required to cover the framebuffer extent.
    pub fn page_count(&self) -> u64 {
        (self.size_bytes as u64).div_ceil(4096)
    }

    /// Validate all structural and arithmetic invariants.
    pub fn validate(&self) -> Result<(), FramebufferError> {
        if self.width == 0 || self.height == 0 {
            return Err(FramebufferError::ZeroDimension);
        }
        if self.stride < self.width {
            return Err(FramebufferError::StrideSmallerThanWidth);
        }
        if self.phys_addr == 0 {
            return Err(FramebufferError::NullAddress);
        }
        let size_u64 = self.size_bytes as u64;
        self.phys_addr
            .checked_add(size_u64)
            .ok_or(FramebufferError::AddressOverflow)?;

        let required = self.required_bytes()?;
        if self.size_bytes < required {
            return Err(FramebufferError::BufferSizeTooSmall {
                required,
                actual: self.size_bytes,
            });
        }
        Ok(())
    }
}
