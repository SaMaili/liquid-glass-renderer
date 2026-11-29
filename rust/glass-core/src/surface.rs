//! QuartzCore `CA::OGL::Context` / `MetalContext` surface allocation, pooling,
//! frame-TTL collection, and variable-blur ROI planning recovered from macOS
//! builds `26A434` (`0x18b243ca4`, `0x18b10ccd0`, `0x18b3516ec`) and `26B123`
//! (`0x18df666b8`, `0x18dd4f470`, `0x18dd4dbe4`, `0x18de77f40`).

use crate::{Result, Size};

/// Supported single-plane render-target formats from `fourcc_to_mtl` (`0x18b027f50`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum SurfaceFormat {
    /// `MTLPixelFormatRGBA8Unorm` (`70`, FourCC `'RGBA'`).
    Rgba8Unorm = 70,
    /// `MTLPixelFormatBGRA8Unorm` (`80`, FourCC `'BGRA'`).
    Bgra8Unorm = 80,
    /// `MTLPixelFormatRGBA16Float` (`115`, FourCC `'RGhA'`).
    Rgba16Float = 115,
    /// `MTLPixelFormatRGBA32Float` (`125`, FourCC `'RGfA'`).
    Rgba32Float = 125,
}

impl SurfaceFormat {
    pub fn from_metal_id(id: u64) -> Result<Self> {
        match id {
            70 => Ok(Self::Rgba8Unorm),
            80 => Ok(Self::Bgra8Unorm),
            115 => Ok(Self::Rgba16Float),
            125 => Ok(Self::Rgba32Float),
            _ => Err("unsupported single-plane Surface format".into()),
        }
    }

    /// Map a 4-byte FourCC (`'RGBA'`, `'BGRA'`, `'RGhA'`, `'RGfA'`) as in `0x18b027f50`.
    pub fn from_fourcc(fourcc: [u8; 4]) -> Result<Self> {
        match &fourcc {
            b"RGBA" => Ok(Self::Rgba8Unorm),
            b"BGRA" => Ok(Self::Bgra8Unorm),
            b"RGhA" => Ok(Self::Rgba16Float),
            b"RGfA" => Ok(Self::Rgba32Float),
            _ => Err("unsupported Surface FourCC".into()),
        }
    }

    /// True physical VRAM storage bytes per pixel.
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Rgba8Unorm | Self::Bgra8Unorm => 4,
            Self::Rgba16Float => 8,
            Self::Rgba32Float => 16,
        }
    }

    /// `surface_bpp` (`0x18b244fb8`) used by QuartzCore's small-surface row-packing
    /// alignment `page_size / (bpp * 64)`. Note that `MTLPixelFormatRGBA32Float` (`125`)
    /// falls through to `4` in the original switch table (`0x18b245044`).
    pub const fn allocator_bpp(self) -> u32 {
        match self {
            Self::Rgba16Float => 8,
            Self::Rgba8Unorm | Self::Bgra8Unorm | Self::Rgba32Float => 4,
        }
    }

    /// OpenGL sized internal format token (`GL_RGBA8`, `GL_RGBA16F`, `GL_RGBA32F`).
    pub const fn gl_internal_format(self) -> i32 {
        match self {
            Self::Rgba8Unorm | Self::Bgra8Unorm => 0x8058,
            Self::Rgba16Float => 0x881a,
            Self::Rgba32Float => 0x8814,
        }
    }
}

/// Purgeability state written by `CA::OGL::Context::collect` (`0x18dd4e8cc..0x18dd4e900`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PurgeableState {
    NonVolatile = 0,
    Volatile = 2,
    Empty = 3,
}

/// Logical signed integer ROI `(x, y, width, height)` stored at `Surface + 0x38`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurfaceBounds {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl SurfaceBounds {
    pub const fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self { x, y, width, height }
    }
}

/// `SurfaceProperties` (`[u32; 2] + [u64; 2]` at `sp / D + 0x20` in `0x18b243ca4`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurfaceProperties {
    /// Bit 0 (`1`) requests automatic mipchain capacity (`floor(log2(max(w, h))) + 1`).
    pub flags: u32,
    /// Explicit mip count when `flags & 1 == 0`.
    pub mip_count: u32,
    pub colorspace_tag: u64,
    pub extra: u64,
}

impl SurfaceProperties {
    pub const SINGLE_LEVEL: Self = Self { flags: 0, mip_count: 1, colorspace_tag: 0, extra: 0 };
    pub const AUTO_MIPMAPPED: Self = Self { flags: 1, mip_count: 0, colorspace_tag: 0, extra: 0 };
}

/// Allocation flags consumed by `MetalContext::surface_allocation` (`0x18b243ca4`).
pub mod surface_flags {
    /// Selects `MTLPixelFormatRGBA16Float` (`0x73` = `115`).
    pub const FLOAT16: u32 = 0x0000_0010;
    /// Validates candidate mip count (`needed_mips <= surf.mip_count`).
    pub const MIPMAPPED: u32 = 0x0000_0200;
    /// Tracks the surface in `_inuse_surfaces` persistent list (`+0x68`) and
    /// activates the 25% max-waste Best-Fit gate (`0x18b244664`).
    pub const PERSISTENT_BEST_FIT: u32 = 0x0000_0400;
    /// Enables context HDR scale (`Context + 0xf30`) when `!= 1.0`.
    pub const HDR_SCALE: u32 = 0x0000_1000;
    /// Prevents reusing a free surface released during the current `frame_id` (`0x18b244610`).
    pub const FRAME_FENCE: u32 = 0x0000_4000;
    /// Bypasses `64x64` / `surface_alignment` rounding and requires exact capacity match (`0x18b2441ec`).
    pub const EXACT_CAPACITY: u32 = 0x0000_8000;
    /// Rounds requested `(width, height)` up to powers of two (`0x18b244188..0x18b2441e0`).
    pub const POWER_OF_TWO: u32 = 0x0004_0000;
    /// Default QuartzCore blur surface flags (`25167375` = `0x0180_060f` family).
    pub const DEFAULT_BLUR: u32 = 25_167_375;
}

/// Captured `CA::OGL::MetalContext` fields controlling fresh `Surface` allocation (`0x18b243ca4`).
#[derive(Clone, Copy, Debug)]
pub struct SurfaceAllocationPolicy {
    pub destination_format: SurfaceFormat,
    pub metal_limits: u16,
    pub max_texture_size: u32,
    pub max_planes: u32,
    pub minimum_dimension: u8,
    /// `0x1e645e978` (`0.0` selects the built-in `64` texel alignment at `0x18b2444cc`).
    pub surface_alignment: f32,
    /// Hardware/Darwin VM page size (`16384` on Apple Silicon).
    pub page_size: u32,
    pub hdr_scale: f32,
    pub context_features: u16,
    pub texture_feature_supported: bool,
    pub texture_feature_disabled: bool,
    pub platform_feature: bool,
    pub has_captured_format_info: bool,
}

impl SurfaceAllocationPolicy {
    /// Standard Apple Silicon (`j274ap` / `26A434`) QuartzCore half-float policy (`RGhA`, `16 KiB` pages, `64 px` alignment).
    pub const fn apple_rgba16f() -> Self {
        Self {
            destination_format: SurfaceFormat::Rgba16Float,
            metal_limits: 0,
            max_texture_size: 16_384,
            max_planes: 3,
            minimum_dimension: 0,
            surface_alignment: 0.0,
            page_size: 16_384,
            hdr_scale: 1.0,
            context_features: 0,
            texture_feature_supported: false,
            texture_feature_disabled: false,
            platform_feature: false,
            has_captured_format_info: false,
        }
    }

    /// Full `f32` (`RGfA`) precision policy using the same `26A434` alignment and `16 KiB` page rules.
    pub const fn apple_rgba32f() -> Self {
        Self {
            destination_format: SurfaceFormat::Rgba32Float,
            ..Self::apple_rgba16f()
        }
    }

    pub fn validate(&self) -> Result<()> {
        if !(1..=16_384).contains(&self.max_texture_size)
            || !(1..=3).contains(&self.max_planes)
            || self.page_size == 0
        {
            return Err("positive captured allocation limits required".into());
        }
        if !self.surface_alignment.is_finite() || !(0.0..=65_536.0).contains(&self.surface_alignment) {
            return Err("finite surface alignment in 0..=65536 required".into());
        }
        if !self.hdr_scale.is_finite() || self.hdr_scale < 0.0 {
            return Err("finite nonnegative HDR scale required".into());
        }
        if self.context_features & 0x18 != 0 {
            return Err("memoryless attachment flags require a live device attachment pool".into());
        }
        Ok(())
    }
}

/// Resolved metadata written to `CA::OGL::Surface` before `MTLTextureDescriptor` creation (`0x18b244848..0x18b244940`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SurfaceDescriptor {
    /// Physical texture capacity `(width, height)` at `Surface + 0x30`.
    pub size: [u32; 2],
    /// Logical ROI `(x, y, width, height)` at `Surface + 0x38`.
    pub bounds: SurfaceBounds,
    pub flags64: u32,
    pub flags98: u32,
    pub flags12c: u16,
    pub format: SurfaceFormat,
    pub edr_scale: f32,
    /// Clamped bilinear support extent `min(bounds.size + 1, size)` at `Surface + 0xf8` (`0x18b2446f4..0x18b244708`).
    pub valid_extent: [u32; 2],
    /// Allocated mipmap levels (`Surface + 0x128`).
    pub mip_count: u32,
}

impl SurfaceDescriptor {
    /// Total physical VRAM footprint across `level_count` mip levels.
    pub fn physical_bytes(&self, level_count: u32) -> usize {
        let bpp = self.format.bytes_per_pixel();
        let levels = level_count.clamp(1, self.mip_count);
        let (mut w, mut h) = (self.size[0], self.size[1]);
        let mut total = 0usize;
        for _ in 0..levels {
            total = total.saturating_add(w as usize * h as usize * bpp);
            w = (w / 2).max(1);
            h = (h / 2).max(1);
        }
        total
    }
}

#[inline]
fn align_up(value: u32, align: u32) -> u32 {
    if align <= 1 {
        return value;
    }
    if align.is_power_of_two() {
        (value + align - 1) & !(align - 1)
    } else {
        ((value + align - 1) / align) * align
    }
}

#[inline]
fn floor_log2_u32(v: u32) -> u32 {
    debug_assert!(v >= 1);
    u32::BITS - 1 - v.leading_zeros()
}

/// Internal intermediate result shared between fresh allocation and `_free_surfaces` lookup.
#[derive(Clone, Copy, Debug)]
struct AllocationPlan {
    req_w: u32,
    req_h: u32,
    aligned_w: u32,
    aligned_h: u32,
    exact_capacity: bool,
    flags64: u32,
    format: SurfaceFormat,
    edr_scale: f32,
    needed_mips: u32,
}

fn plan_surface_allocation(
    bounds: SurfaceBounds,
    flags: u32,
    properties: SurfaceProperties,
    policy: &SurfaceAllocationPolicy,
) -> Result<AllocationPlan> {
    policy.validate()?;
    if bounds.width < 1 || bounds.height < 1 {
        return Err("positive allocation bounds required".into());
    }
    if properties.flags & !1 != 0 || properties.colorspace_tag != 0 || properties.extra != 0 {
        return Err("fresh SurfaceProperties only; explicit colorspace/FourCC imports use descriptors".into());
    }
    let (req_w, req_h) = (bounds.width as u32, bounds.height as u32);
    if req_w > policy.max_texture_size || req_h > policy.max_texture_size {
        return Err("allocation dimensions exceed max_texture_size".into());
    }

    // 0x18b243d9c..0x18b243e24: capability mask & compression bit 24.
    let mut w19: u32 = if policy.metal_limits & 0x20 == 0 {
        0x04be_dedf
    } else {
        0x06be_dedf
    };
    let feat_bit = (u32::from(policy.context_features) >> 4) & 1;
    w19 = (w19 & !(1 << 13)) | (feat_bit << 13);
    if policy.texture_feature_supported && (req_w & 7) == 0 && (req_h & 3) == 0 {
        w19 |= 0x0100_0000;
    }
    if policy.texture_feature_disabled {
        w19 &= !0x0100_0000;
    }
    let w27 = flags & 0x0008_0000;
    let w20 = w19 & (flags | 7);

    // 0x18b243e28..0x18b243f2c: format & flags64 resolution.
    let mut fmt_id = policy.destination_format as u64;
    if w20 & 0x10 != 0 {
        fmt_id = 0x73;
    }
    if w20 & 0x0010_0000 != 0 {
        fmt_id = 0x50;
    }
    if w20 & 0x0020_0000 != 0 {
        fmt_id = 0x3f;
    }
    if w20 & 0x0001_0000 != 0 {
        fmt_id = if policy.metal_limits & 0x200 == 0 { 0x50 } else { 0x2b };
    }
    // 0x18b243ec8..0x18b243ef0: `sub x8, x23, #0x226; cmp x8, #5; csel x8, x23, x11, hi; csel w22, w20, w9, hi`
    // Only compressed/planar 0x226..=0x22b formats take the x11/w9 fallback; ordinary RGBA formats keep x23/w20.
    let mut w22 = if fmt_id.wrapping_sub(0x226) > 5 {
        w20
    } else if w20 & 0x240 != 0 {
        fmt_id = 0x73;
        w20 | 0x10
    } else {
        w20 | 0x100
    };
    let mut edr_scale = 1.0f32;
    if w22 & 0x1000 != 0 {
        if policy.hdr_scale != 1.0 {
            edr_scale = policy.hdr_scale;
        } else {
            w22 &= !0x1000;
        }
    }
    if (w22 & 0x0002_1930) == 0x0002_0000 {
        fmt_id = 0x50;
    }

    // 0x18b243f50..0x18b243f64 & 0x18b2440d8: lossless compression eligibility check.
    if w22 & 0x0100_0000 != 0 {
        let disqualifier = ((w22 & 0x000f_f800) & 0xfff8_0fff) | w27;
        if disqualifier == 0 {
            if !policy.has_captured_format_info {
                return Err("native compression eligibility reads uncaptured MTLPixelFormatInfo".into());
            }
        } else {
            w22 &= !0x0100_0000;
        }
    }

    let format = SurfaceFormat::from_metal_id(fmt_id)?;

    // 0x18b244180..0x18b244508: POT, 64x64 small tile, page-size row packing, and surface_alignment.
    let pow2 = (w22 & surface_flags::POWER_OF_TWO) != 0;
    let w26_pot = if pow2 { req_w.next_power_of_two() } else { req_w };
    let w28_pot = if pow2 { req_h.next_power_of_two() } else { req_h };
    let exact_capacity = ((w22 & 0x0007_8000) & 0xfffc_ffff) != 0;

    let (aligned_w, aligned_h) = if exact_capacity {
        (w26_pot, w28_pot)
    } else {
        let (w23, w19_h) = if w26_pot >= 64 && w28_pot >= 64 {
            (w26_pot, w28_pot)
        } else {
            let row_align = policy.page_size / (format.allocator_bpp() * 64);
            if w26_pot < 64 && w28_pot < 64 {
                (64, 64)
            } else if (17..=63).contains(&w26_pot) && w28_pot <= 511 {
                (64, align_up(w28_pot, row_align))
            } else if w26_pot <= 511 && (17..=63).contains(&w28_pot) {
                (align_up(w26_pot, row_align), 64)
            } else {
                (w26_pot, w28_pot)
            }
        };
        let raw_align = policy.surface_alignment as u32;
        let align = if raw_align == 0 { 64 } else { raw_align };
        (align_up(w23, align), align_up(w19_h, align))
    };

    let needed_mips = if properties.flags & 1 != 0 {
        floor_log2_u32(req_w.max(req_h)) + 1
    } else {
        properties.mip_count.max(1)
    };

    Ok(AllocationPlan {
        req_w,
        req_h,
        aligned_w,
        aligned_h,
        exact_capacity,
        flags64: w22,
        format,
        edr_scale,
        needed_mips,
    })
}

/// Replay `CA::OGL::MetalContext` fresh `Surface` metadata resolution (`0x18b243ca4`).
pub fn resolve_surface_allocation(
    bounds: SurfaceBounds,
    flags: u32,
    properties: SurfaceProperties,
    policy: &SurfaceAllocationPolicy,
) -> Result<SurfaceDescriptor> {
    let plan = plan_surface_allocation(bounds, flags, properties, policy)?;
    let min_dim = u32::from(policy.minimum_dimension);
    let cap_w = plan.aligned_w.max(min_dim);
    let cap_h = plan.aligned_h.max(min_dim);
    let mip_count = floor_log2_u32(cap_w.max(cap_h)) + 1;
    let flags98 = 0x1000_0001 | (plan.format.allocator_bpp() << 16);
    let flags12c = 1u16 | (((plan.format as u16 >> 6) & 1) << 7);
    let valid_extent = [
        plan.req_w.saturating_add(1).min(cap_w),
        plan.req_h.saturating_add(1).min(cap_h),
    ];
    Ok(SurfaceDescriptor {
        size: [cap_w, cap_h],
        bounds,
        flags64: plan.flags64,
        flags98,
        flags12c,
        format: plan.format,
        edr_scale: plan.edr_scale,
        valid_extent,
        mip_count,
    })
}

/// Resolved output of `CA::OGL::compute_variable_blur_parameters` (`0x18b10ccd0`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VariableBlurParameters {
    pub scaled_s0: f32,
    pub scaled_s1: f32,
    pub first_level: u32,
    pub level_count: u32,
    pub alignment_scale: f32,
    pub bounds: SurfaceBounds,
    pub unbounded: bool,
}

pub const INFINITE_SURFACE_BOUNDS: SurfaceBounds =
    SurfaceBounds::new(-536_870_911, -536_870_911, 1_073_741_823, 1_073_741_823);

/// Exact `26A434` port of `CA::OGL::compute_variable_blur_parameters` (`0x18b10ccd0..0x18b10d090`).
pub fn compute_variable_blur_parameters(
    source_size: Size,
    bounds: Option<SurfaceBounds>,
    low_radius: f32,
    high_radius: f32,
    backdrop_scale: f32,
    alignment_flag: bool,
) -> Result<VariableBlurParameters> {
    if !low_radius.is_finite()
        || !high_radius.is_finite()
        || !backdrop_scale.is_finite()
        || low_radius < 0.0
        || high_radius < 0.0
        || backdrop_scale <= 0.0
    {
        return Err("nonnegative finite blur radii and positive backdrop_scale required".into());
    }
    let low = (f64::from(low_radius) * 1.6) as f32;
    let high = (f64::from(high_radius) * 1.6) as f32;
    if !low.is_finite() || !high.is_finite() {
        return Err("scaled blur radius overflow".into());
    }
    let max_dim = (source_size.width.max(source_size.height).max(1)) as f32;
    let capacity = max_dim.log2().floor() as u32 + 1;
    let mut requested = if high == 0.0 {
        1
    } else {
        (high.log2().ceil().max(0.0) as u32) + 1
    };
    if requested == 1 && high != 0.0 {
        requested = 2;
    }
    let level_count = requested.min(capacity);
    let capped = level_count.min(if alignment_flag { 6 } else { 7 });
    let exp_i32 = (backdrop_scale.log2().ceil() as i32 + capped as i32).max(0);
    if exp_i32 > 30 {
        return Err("blur alignment exponent exceeds 30-bit signed shift domain".into());
    }
    let alignment_scale = (1u32 << (exp_i32 as u32)) as f32;
    let first_raw = if low == 0.0 {
        0
    } else {
        low.log2().floor().max(0.0) as u32
    };
    let first_level = first_raw.min(level_count.saturating_sub(1));

    let b = bounds.unwrap_or(INFINITE_SURFACE_BOUNDS);
    if b.width.max(b.height) > 0x3fff_fffe {
        return Ok(VariableBlurParameters {
            scaled_s0: low,
            scaled_s1: high,
            first_level,
            level_count,
            alignment_scale,
            bounds: INFINITE_SURFACE_BOUNDS,
            unbounded: true,
        });
    }

    let (mut x, mut y, mut w, mut h) = (
        f64::from(b.x),
        f64::from(b.y),
        f64::from(b.width),
        f64::from(b.height),
    );
    if b.width.min(b.height) > 0 {
        let r = f64::from(high_radius);
        x -= r * 2.8;
        y -= r * 2.8;
        w += r * 5.6;
        h += r * 5.6;
        let scale = f64::from(alignment_scale);
        if scale != 1.0 {
            let x0 = (x / scale).floor() * scale;
            let y0 = (y / scale).floor() * scale;
            let x1 = ((x + w) / scale).ceil() * scale;
            let y1 = ((y + h) / scale).ceil() * scale;
            x = x0;
            y = y0;
            w = x1 - x0;
            h = y1 - y0;
        } else {
            let x0 = x.floor();
            let y0 = y.floor();
            let x1 = (x + w).ceil();
            let y1 = (y + h).ceil();
            x = x0;
            y = y0;
            w = x1 - x0;
            h = y1 - y0;
        }
    }

    if w.max(h) >= 1_073_741_823.0 {
        Ok(VariableBlurParameters {
            scaled_s0: low,
            scaled_s1: high,
            first_level,
            level_count,
            alignment_scale,
            bounds: INFINITE_SURFACE_BOUNDS,
            unbounded: true,
        })
    } else {
        // Match ARM64 `bsl 0.5 / -0.5 + fcvtzs` round-half-away-from-zero at 0x18b10cf90..0x18b10cfc0.
        let round_zero = |v: f64| -> i32 {
            let adj = if v < 0.0 { -0.5 } else { 0.5 };
            (v + adj) as i64 as i32
        };
        let rx0 = round_zero(x);
        let ry0 = round_zero(y);
        let rx1 = round_zero(x + w);
        let ry1 = round_zero(y + h);
        Ok(VariableBlurParameters {
            scaled_s0: low,
            scaled_s1: high,
            first_level,
            level_count,
            alignment_scale,
            bounds: SurfaceBounds::new(rx0, ry0, rx1.wrapping_sub(rx0), ry1.wrapping_sub(ry0)),
            unbounded: false,
        })
    }
}

/// Optional base-mip omission rule from `create_variable_blur_mip_surface` (`0x18b249294`):
/// when `first_level > 0 && !keep_base_mip`, omits exactly one base level and halves all
/// four integer ROI components toward zero along with `buffer_scale`.
pub fn apply_base_mip_omission(
    params: &VariableBlurParameters,
    buffer_scale: f32,
    keep_base_mip: bool,
) -> (SurfaceBounds, u32, f32) {
    if params.first_level > 0 && !keep_base_mip && !params.unbounded {
        let b = params.bounds;
        (
            SurfaceBounds::new(b.x / 2, b.y / 2, (b.width / 2).max(1), (b.height / 2).max(1)),
            params.level_count.saturating_sub(1).max(1),
            buffer_scale * 0.5,
        )
    } else {
        (params.bounds, params.level_count, buffer_scale)
    }
}

/// Identifier of an allocated `Surface` inside [`SurfacePool`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SurfaceId(usize);

/// Resident metadata of a pooled GPU `Surface` (`CA::OGL::Surface`, `0x130` bytes in QuartzCore).
#[derive(Clone, Debug)]
pub struct PooledSurface {
    pub id: SurfaceId,
    /// Driver texture handle (`GLuint` on EGL/OpenGL, `0` in headless unit tests).
    pub gl_texture: u32,
    pub descriptor: SurfaceDescriptor,
    /// Number of mip levels materialized on the GPU texture (`1..=descriptor.mip_count`).
    pub allocated_levels: u32,
    pub bytes: usize,
    /// `Surface + 0x00`: active `refcount` while leased, or frame-TTL countdown (`4` / `40`) while in `_free_surfaces`.
    pub ref_or_ttl: u32,
    /// `Surface + 0x9c`: bit 0 = uncacheable, bit 5 (`0x20`) = 40-frame extended TTL tier, bit 6 (`0x40`) = pooled hit.
    pub flags9c: u16,
    /// `Surface + 0x110`: `frame_id` in which the surface was last released, checked when `FRAME_FENCE` (`0x4000`) is set.
    pub busy_frame_id: Option<u32>,
    pub purgeable: PurgeableState,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SurfacePoolStats {
    pub allocations: u64,
    pub pool_hits: u64,
    pub evictions: u64,
    pub volatile_transitions: u64,
    pub resident_bytes: usize,
    pub inuse_transient_count: usize,
    pub inuse_persistent_count: usize,
    pub free_count: usize,
    pub frame_id: u32,
}

/// Authentic QuartzCore `CA::OGL::Context` + `MetalContext` surface pool:
/// - `_inuse_surfaces` split into transient (`+0x60`) and persistent (`+0x68`, `flags64 & 0x400`) lists (`0x18de77f40`).
/// - `_free_surfaces` (`+0x58`) LIFO `push_front` on release with `ttl = (flags9c & 0x20) ? 40 : 4` (`0x18dd4f684..0x18dd4f6a0`).
/// - Best-Fit reuse with unsigned 25% max-waste gate (`0 <= cand_area - target_area <= target_area >> 2`) and strict `<` tie-breaking so the warmest LIFO surface wins (`0x18b24457c..0x18b244684`).
/// - `collect(purge_all)` frame-TTL sweep (`ttl -= 1`, `ttl <= 2 => Volatile`, `ttl == 0 => delete`) (`0x18dd4e8ac..0x18dd4e948`) plus byte-budget enforcement.
pub struct SurfacePool {
    policy: SurfaceAllocationPolicy,
    budget_bytes: usize,
    next_id: usize,
    inuse_transient: Vec<PooledSurface>,
    inuse_persistent: Vec<PooledSurface>,
    /// Index `0` is the LIFO head (`context->_free_surfaces` at `+0x58`).
    free_surfaces: Vec<PooledSurface>,
    stats: SurfacePoolStats,
}

impl SurfacePool {
    pub fn new(policy: SurfaceAllocationPolicy, budget_bytes: usize) -> Result<Self> {
        policy.validate()?;
        Ok(Self {
            policy,
            budget_bytes,
            next_id: 1,
            inuse_transient: Vec::new(),
            inuse_persistent: Vec::new(),
            free_surfaces: Vec::new(),
            stats: SurfacePoolStats::default(),
        })
    }

    pub fn policy(&self) -> &SurfaceAllocationPolicy {
        &self.policy
    }

    pub fn budget_bytes(&self) -> usize {
        self.budget_bytes
    }

    pub fn stats(&self) -> SurfacePoolStats {
        let mut s = self.stats;
        s.inuse_transient_count = self.inuse_transient.len();
        s.inuse_persistent_count = self.inuse_persistent.len();
        s.free_count = self.free_surfaces.len();
        s
    }

    pub fn free_surfaces(&self) -> &[PooledSurface] {
        &self.free_surfaces
    }

    /// Account external fixed storage (such as the primary FBO color attachment) against the pool budget.
    pub fn reserve_fixed_bytes(&mut self, bytes: usize) -> Result<()> {
        if self.stats.resident_bytes.saturating_add(bytes) > self.budget_bytes {
            return Err("fixed attachment exceeds surface pool budget".into());
        }
        self.stats.resident_bytes += bytes;
        self.stats.allocations += 1;
        Ok(())
    }

    /// Lease a matching `Surface` from `_free_surfaces` (`0x18b244518..0x18b244770`) or allocate a new one (`0x18b2447f0..0x18b244940`).
    pub fn acquire<A, D>(
        &mut self,
        bounds: SurfaceBounds,
        flags: u32,
        properties: SurfaceProperties,
        flags9c: u16,
        allocate_gl: A,
        mut delete_gl: D,
    ) -> Result<PooledSurface>
    where
        A: FnOnce(&SurfaceDescriptor, u32) -> Result<u32>,
        D: FnMut(u32),
    {
        let plan = plan_surface_allocation(bounds, flags, properties, &self.policy)?;
        let target_area = u64::from(plan.aligned_w) * u64::from(plan.aligned_h);
        let max_waste = target_area >> 2; // 25% max-waste gate (0x18b244580: lsr x11, x10, #2).

        // 0x18b2445a0..0x18b244694: scan `_free_surfaces` from LIFO head to tail for Best-Fit.
        let mut best_index: Option<usize> = None;
        let mut best_waste: u64 = u64::MAX;

        for (index, candidate) in self.free_surfaces.iter().enumerate() {
            let [cap_w, cap_h] = candidate.descriptor.size;
            if plan.exact_capacity {
                if cap_w != plan.aligned_w || cap_h != plan.aligned_h {
                    continue;
                }
            } else if cap_w < plan.req_w || cap_h < plan.req_h {
                continue;
            }
            if (candidate.descriptor.flags64 ^ plan.flags64) & 0xffff_efff != 0 {
                continue;
            }
            if candidate.descriptor.format != plan.format {
                continue;
            }
            if (plan.flags64 & surface_flags::FRAME_FENCE) != 0
                && candidate.busy_frame_id == Some(self.stats.frame_id)
            {
                continue;
            }
            if (plan.flags64 & surface_flags::MIPMAPPED) != 0 {
                if plan.needed_mips > candidate.allocated_levels {
                    continue;
                }
            } else if candidate.allocated_levels != plan.needed_mips {
                continue;
            }

            let cand_area = u64::from(cap_w) * u64::from(cap_h);
            // Unsigned subtraction matches `sub x13, x13, x10; cmp x13, x11; b.hi` (0x18b244660..0x18b24466c).
            let waste = cand_area.wrapping_sub(target_area);
            if (plan.flags64 & surface_flags::PERSISTENT_BEST_FIT) != 0 && waste > max_waste {
                continue;
            }
            let fit_metric = if waste <= max_waste {
                waste
            } else {
                cand_area.saturating_sub(target_area)
            };
            // Strict `<` (`cset w14, lo` at 0x18b244678) preserves the first (most recent LIFO) surface on ties!
            if best_index.is_none() || fit_metric < best_waste {
                best_index = Some(index);
                best_waste = fit_metric;
            }
        }

        if let Some(index) = best_index {
            let mut surface = self.free_surfaces.remove(index);
            let [cap_w, cap_h] = surface.descriptor.size;
            surface.ref_or_ttl = 1;
            surface.descriptor.bounds = bounds;
            surface.descriptor.flags64 = plan.flags64;
            surface.descriptor.edr_scale = plan.edr_scale;
            surface.descriptor.valid_extent = [
                plan.req_w.saturating_add(1).min(cap_w),
                plan.req_h.saturating_add(1).min(cap_h),
            ];
            surface.flags9c = (surface.flags9c & !0x01b3) | (flags9c & 0x21) | 0x0040;
            surface.purgeable = PurgeableState::NonVolatile;
            self.stats.pool_hits += 1;
            self.track_inuse(surface.clone());
            return Ok(surface);
        }

        // Fresh allocation path (0x18b2447f0..0x18b244940).
        let descriptor = resolve_surface_allocation(bounds, flags, properties, &self.policy)?;
        let allocated_levels = if plan.needed_mips > 1 || properties.flags & 1 != 0 {
            plan.needed_mips.min(descriptor.mip_count).max(1)
        } else {
            1
        };
        let new_bytes = descriptor.physical_bytes(allocated_levels);

        let active_bytes = self.stats.resident_bytes
            - self.free_surfaces.iter().map(|s| s.bytes).sum::<usize>();
        if active_bytes.saturating_add(new_bytes) > self.budget_bytes {
            return Err("pass exceeds texture budget".into());
        }

        // Evict oldest free surfaces from the tail of `_free_surfaces` until within budget.
        while self.stats.resident_bytes.saturating_add(new_bytes) > self.budget_bytes {
            let evicted = self
                .free_surfaces
                .pop()
                .expect("validated active storage fits the budget");
            self.stats.resident_bytes -= evicted.bytes;
            self.stats.evictions += 1;
            if evicted.gl_texture != 0 {
                delete_gl(evicted.gl_texture);
            }
        }

        let gl_texture = allocate_gl(&descriptor, allocated_levels)?;
        let id = SurfaceId(self.next_id);
        self.next_id += 1;
        let surface = PooledSurface {
            id,
            gl_texture,
            descriptor,
            allocated_levels,
            bytes: new_bytes,
            ref_or_ttl: 1,
            flags9c: flags9c & 0x21,
            busy_frame_id: None,
            purgeable: PurgeableState::NonVolatile,
        };
        self.stats.allocations += 1;
        self.stats.resident_bytes += new_bytes;
        self.track_inuse(surface.clone());
        Ok(surface)
    }

    fn track_inuse(&mut self, surface: PooledSurface) {
        // 0x18de77f68..0x18de77f84: `tst w22, #0x400` selects persistent (+0x68) vs transient (+0x60).
        if surface.descriptor.flags64 & surface_flags::PERSISTENT_BEST_FIT != 0 {
            self.inuse_persistent.push(surface);
        } else {
            self.inuse_transient.push(surface);
        }
    }

    /// Release an active `Surface` (`CA::OGL::Context::release_surface`, `0x18dd4f470..0x18dd4f6a4`).
    pub fn release<D>(&mut self, mut surface: PooledSurface, mut delete_gl: D) -> Result<()>
    where
        D: FnMut(u32),
    {
        let list = if surface.descriptor.flags64 & surface_flags::PERSISTENT_BEST_FIT != 0 {
            &mut self.inuse_persistent
        } else {
            &mut self.inuse_transient
        };
        let Some(pos) = list.iter().rposition(|s| s.id == surface.id) else {
            return Err("Failed to find Surface in _inuse_surfaces".into());
        };
        list.remove(pos);

        // 0x18dd4f64c..0x18dd4f680: bit 0 (`flags9c & 1`) destroys immediately without pooling.
        if surface.flags9c & 1 != 0 {
            self.stats.resident_bytes -= surface.bytes;
            self.stats.evictions += 1;
            if surface.gl_texture != 0 {
                delete_gl(surface.gl_texture);
            }
            return Ok(());
        }

        // 0x18dd4f684..0x18dd4f6a0: `ttl = (flags9c & 0x20) ? 40 : 4`, LIFO `push_front` onto `_free_surfaces`.
        let ttl = if surface.flags9c & 0x20 != 0 { 40 } else { 4 };
        surface.ref_or_ttl = ttl;
        surface.busy_frame_id = Some(self.stats.frame_id);
        self.free_surfaces.insert(0, surface);
        Ok(())
    }

    /// Run `CA::OGL::Context::collect(bool purge_all)` (`0x18dd4dbe4`, `0x18dd4e8ac..0x18dd4e948`)
    /// and advance the frame fence counter (`0x18dd4e9e4`).
    pub fn collect<D>(&mut self, purge_all: bool, mut delete_gl: D)
    where
        D: FnMut(u32),
    {
        let mut retained = Vec::with_capacity(if purge_all { 0 } else { self.free_surfaces.len() });
        for mut surface in self.free_surfaces.drain(..) {
            if purge_all {
                self.stats.resident_bytes -= surface.bytes;
                self.stats.evictions += 1;
                if surface.gl_texture != 0 {
                    delete_gl(surface.gl_texture);
                }
                continue;
            }
            // 0x18dd4e8bc..0x18dd4e8c8: `subs w8, w8, #1; b.eq delete`
            surface.ref_or_ttl = surface.ref_or_ttl.saturating_sub(1);
            if surface.ref_or_ttl == 0 {
                self.stats.resident_bytes -= surface.bytes;
                self.stats.evictions += 1;
                if surface.gl_texture != 0 {
                    delete_gl(surface.gl_texture);
                }
                continue;
            }
            // 0x18dd4e8cc..0x18dd4e900: `cmp w8, #2; b.hi keep; set_purgeable(Volatile = 2)`
            if surface.ref_or_ttl <= 2 && surface.purgeable != PurgeableState::Volatile {
                surface.purgeable = PurgeableState::Volatile;
                self.stats.volatile_transitions += 1;
            }
            retained.push(surface);
        }
        self.free_surfaces = retained;
        self.stats.frame_id = self.stats.frame_id.wrapping_add(1);
    }

    /// Destroy all tracked and pooled GL textures on `Renderer::drop`.
    pub fn destroy_all<D>(&mut self, mut delete_gl: D)
    where
        D: FnMut(u32),
    {
        for s in self
            .inuse_transient
            .drain(..)
            .chain(self.inuse_persistent.drain(..))
            .chain(self.free_surfaces.drain(..))
        {
            if s.gl_texture != 0 {
                delete_gl(s.gl_texture);
            }
        }
        self.stats.resident_bytes = 0;
    }
}
