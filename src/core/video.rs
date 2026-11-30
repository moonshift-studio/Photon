#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoPixelFormat {
    Yuv420p,
    Nv12,
}

/// YUV to RGB color matrix family carried through decode and render.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorSpace {
    /// ITU-R BT.601 (SD content, most MPEG-4/H.264 at SD resolutions).
    Bt601,
    /// ITU-R BT.709 (HD content, default when unspecified).
    Bt709,
    /// ITU-R BT.2020 (UHD/HDR content).
    Bt2020,
}

/// Luma/chroma quantization range of the decoded video.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorRange {
    /// Studio swing: Y in [16, 235], chroma in [16, 240] (most files).
    Limited,
    /// Full swing: Y and chroma in [0, 255] (JPEG/MPEG-4 part 2 sources).
    Full,
}

/// Electro-optical transfer characteristic of the decoded video.
///
/// Surfaced so consumers can detect HDR content and apply their own tone
/// mapping; the built-in CPU converter renders everything with the SDR path
/// (HDR sources appear washed out until tone mapping is implemented).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorTransfer {
    /// Standard dynamic range (BT.709/BT.601 gamma, unspecified).
    Sdr,
    /// SMPTE ST 2084 (PQ) — HDR10.
    Hdr10,
    /// ARIB STD-B67 — hybrid log-gamma.
    Hlg,
}
