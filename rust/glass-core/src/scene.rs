//! Caller-ordered glass groups using the recovered GLSL, GPU-resident pooled
//! surfaces, sub-region ROI scissoring, and linear SDR composition.
use std::{borrow::Cow, sync::LazyLock};

use crate::{
    Filter, GpuTextureBinding, MipFilter, Pass, Raster, Renderer, Result, Sampler, Size,
    SlotBinding, Wrap,
    raster::{Content, Patch, PixelRect},
    surface::{PooledSurface, SurfaceBounds, SurfaceProperties, surface_flags},
};

const SDF_PROBE: &str = include_str!("../../../shaders/sdf-probe.frag");
const SDF_UNION: &str = include_str!("../../../shaders/sdf-union.frag");
static SDF_UNION_WITH_TIES: LazyLock<String> = LazyLock::new(|| {
    SDF_UNION.replacen("#version 450\n", "#version 450\n#define RESOLVE_UNION_TIES\n", 1)
});
const SDF_TINT: &str = include_str!("../../../shaders/sdf-tint.frag");
const BLUR: &str = include_str!("../../../shaders/blur-agx2.frag");
const GEOMETRY_VERTEX: &str = r#"#version 450
layout(location=0) out vec2 shape;
layout(location=1) out vec2 source;
layout(std140,binding=10) uniform ShapeTransform { vec4 row0; vec4 row1; } transform;
void main(){vec2 p=vec2((gl_VertexID<<1)&2,gl_VertexID&2);
shape=vec2(dot(vec3(p,1),transform.row0.xyz),dot(vec3(p,1),transform.row1.xyz));
source=p;gl_Position=vec4(p*2-1,0,1);}
"#;
const MATERIAL_SUB_SDF_VERTEX: &str = r#"#version 450
layout(location=0) out vec2 sourceUV;
layout(location=1) out vec2 sdfUV;
layout(std140,binding=11) uniform SdfMapping { vec4 scale_bias; } sdf_map;
void main(){vec2 p=vec2((gl_VertexID<<1)&2,gl_VertexID&2);
sourceUV=p;sdfUV=p*sdf_map.scale_bias.xy+sdf_map.scale_bias.zw;
gl_Position=vec4(p*2.0-1.0,0,1);}
"#;

#[derive(Clone, Copy)]
pub enum MaterialKind {
    Foreground,
    Minimal,
    Edge,
    Refraction,
    RefractionEdge,
    Composite,
    CompositeEdge,
    CompositeRefraction,
    All,
}

impl MaterialKind {
    fn shader(self) -> &'static str {
        match self {
            Self::Foreground => include_str!("../../../shaders/foreground.frag"),
            Self::Minimal => include_str!("../../../shaders/background-minimal.frag"),
            Self::Edge => include_str!("../../../shaders/background-edge.frag"),
            Self::Refraction => include_str!("../../../shaders/background-refraction.frag"),
            Self::RefractionEdge => include_str!("../../../shaders/background-refraction-edge.frag"),
            Self::Composite => include_str!("../../../shaders/background-composite.frag"),
            Self::CompositeEdge => include_str!("../../../shaders/background-composite-edge.frag"),
            Self::CompositeRefraction => {
                include_str!("../../../shaders/background-composite-refraction.frag")
            }
            Self::All => include_str!("../../../shaders/background-all.frag"),
        }
    }
}

pub struct Material<'a> {
    pub kind: MaterialKind,
    pub uniforms: &'a [u8],
    pub extension: &'a [u8],
}

impl Material<'_> {
    fn validate(&self) -> Result<()> {
        let valid = if matches!(self.kind, MaterialKind::Foreground) {
            self.uniforms.len() == 80 && self.extension.is_empty()
        } else {
            self.uniforms.len() == 320 && matches!(self.extension.len(), 28 | 32)
        };
        if !valid {
            return Err("material payload does not match its shader".into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub enum Shape<'a> {
    Field(Raster<'a>),
    /// Recovered three-vec4 geometry payload and scene-UV-to-shape transform.
    Geometry { values: [[f32; 4]; 3], transform: [[f32; 3]; 2] },
}

/// Select shapes by comparing their masked tag bits to `value`.
#[derive(Clone, Copy)]
pub struct ShapeFilter {
    pub mask: u64,
    pub value: u64,
}

impl ShapeFilter {
    pub const ALL: Self = Self { mask: 0, value: 0 };

    pub const fn exact(tags: u64) -> Self {
        Self { mask: u64::MAX, value: tags }
    }

    fn matches(self, tags: u64) -> bool {
        tags & self.mask == self.value
    }
}

/// Signed distances in logical points. Negative values lie inside the shape.
#[derive(Clone, Copy)]
pub enum TintRamp {
    Sharp { edge: f32 },
    Soft { opaque_through: f32, transparent_at: f32 },
}

impl TintRamp {
    /// The 26A434 recipe uses opaque stops at -1 and 0, then fades to 10 points.
    pub const SOFT: Self = Self::Soft { opaque_through: 0.0, transparent_at: 10.0 };
    /// The sharp recipe moves the transparent stop from 10 to 0 points.
    pub const SHARP: Self = Self::Sharp { edge: 0.0 };

    pub(crate) fn parameters(self) -> [f32; 3] {
        match self {
            Self::Sharp { edge } => [edge, edge, 1.0],
            Self::Soft { opaque_through, transparent_at } => [opaque_through, transparent_at, 0.0],
        }
    }
}

/// A backdrop-aware color-matrix layer over the rendered glass, in linear sRGB.
#[derive(Clone, Copy)]
pub struct Tint {
    pub shape_filter: ShapeFilter,
    pub ramp: TintRamp,
    pub opacity: f32,
    /// Row-major 4×5 matrix applied to straight RGB, alpha, and a constant 1.
    pub matrix: [[f32; 5]; 4],
    /// A positive value clamps the matrix output. Zero disables clamping.
    pub max_color_component: f32,
    pub preserves_hue: bool,
}

impl Tint {
    fn validate(self) -> Result<()> {
        let [start, end, sharp] = self.ramp.parameters();
        if self.shape_filter.value & !self.shape_filter.mask != 0
            || !(0.0..=1.0).contains(&self.opacity)
            || !(0.0..=f32::MAX).contains(&self.max_color_component)
            || !self.matrix.iter().flatten().all(|v| v.is_finite())
            || !start.is_finite()
            || !end.is_finite()
            || (sharp == 0.0 && (end <= start || !(end - start).is_finite()))
        {
            return Err("invalid glass tint".into());
        }
        Ok(())
    }
}

pub struct Group<'a> {
    pub shapes: &'a [Shape<'a>],
    /// Tags in shape order. An empty slice gives every shape tag zero.
    pub shape_tags: &'a [u64],
    pub material: Material<'a>,
    /// Applied in slice order after the material pass.
    pub tints: &'a [Tint],
    pub opacity: f32,
    pub smoothness: f32,
    /// AGX2 levels for the viewport's pixel raster, counting the original image.
    /// The caller plans them from the blur radius in raster pixels.
    pub blur_levels: u32,
}

#[derive(Clone, Copy)]
pub enum Backdrop {
    Original,
    Current,
}

fn input<'a>(size: Size, rgba: &'a [f32], mipmaps: &'a [Raster<'a>], mip: MipFilter) -> crate::TextureInput<'a> {
    crate::TextureInput {
        image: Raster { size, rgba },
        mipmaps,
        sampler: Sampler { mip, ..Sampler::default() },
    }
}

fn words<const N: usize, const B: usize>(values: [f32; N]) -> [u8; B] {
    assert_eq!(N * 4, B);
    let mut out = [0; B];
    for (value, bytes) in values.into_iter().zip(out.chunks_exact_mut(4)) {
        bytes.copy_from_slice(&value.to_ne_bytes());
    }
    out
}

fn mip_capacity(size: Size) -> u32 {
    u32::BITS - size.width.max(size.height).leading_zeros()
}

/// Select the full-image AGX2 pyramid size from the recovered s1 scalar.
/// Uses the same f32 log2 decision as the portable Python planner.
pub fn blur_level_count(size: Size, s1: f32) -> Result<u32> {
    size.validate()?;
    if !s1.is_finite() || s1 < 0.0 {
        return Err("s1 must be finite and nonnegative".into());
    }
    let scaled = (f64::from(s1) * 1.6) as f32;
    if !scaled.is_finite() {
        return Err("scaled blur radius overflow".into());
    }
    let requested = if scaled == 0.0 {
        1
    } else {
        (scaled.log2().ceil().max(0.0) as u32 + 1).max(2)
    };
    Ok(requested.min(mip_capacity(size)))
}

const DUMMY: Size = Size { width: 1, height: 1 };
const ZERO: [f32; 4] = [0.0; 4];

fn validate_shape(viewport_size: Size, shape: Shape<'_>) -> Result<()> {
    match shape {
        Shape::Field(raster) => {
            raster.validate()?;
            if raster.size != viewport_size {
                return Err("distance field does not match the viewport".into());
            }
            Ok(())
        }
        Shape::Geometry { values, transform } => {
            if !values
                .iter()
                .flatten()
                .chain(transform.iter().flatten())
                .all(|v| v.is_finite())
            {
                return Err("finite geometry and transform required".into());
            }
            let mode = values[0][2];
            if mode.abs() > 2_147_483_000.0 || mode.fract() != 0.0 {
                return Err("integer geometry mode required".into());
            }
            if values[0][0] <= 0.0 || values[0][1] <= 0.0 {
                return Err("positive shape extents required".into());
            }
            let invalid_radius = if mode.abs() <= 4.0 {
                values[2][2] == 0.0
            } else {
                values[2].contains(&0.0)
            };
            if invalid_radius {
                return Err("zero geometry radius is outside the validated shader domain".into());
            }
            Ok(())
        }
    }
}

/// CPU-side distance field evaluation used by `Frame::interact` (single-shape press/glow overlay).
/// Crops GPU execution and readback to the shape's active coverage region.
pub(crate) fn field<'a>(renderer: &mut Renderer, shape: Shape<'a>) -> Result<Cow<'a, [f32]>> {
    let size = renderer.size();
    validate_shape(size, shape)?;
    match shape {
        Shape::Field(raster) => Ok(Cow::Borrowed(raster.rgba)),
        Shape::Geometry { values, transform } => {
            let [a, b] = transform;
            let transform_words = words::<8, 32>([a[0], a[1], a[2], 0.0, b[0], b[1], b[2], 0.0]);
            let uniforms = words::<12, 48>(std::array::from_fn(|i| values[i / 4][i % 4]));
            let roi = geometry_pixel_aabb(size, values, transform, 4.0, [0.0, 0.0])
                .map(|r| r.align_quads(size))
                .unwrap_or_else(|| PixelRect::full(size));
            if roi == PixelRect::full(size) {
                let output = renderer.render(&Pass {
                    fragment: SDF_PROBE,
                    vertex: Some(GEOMETRY_VERTEX),
                    source: input(DUMMY, &ZERO, &[], MipFilter::None),
                    sdf: input(DUMMY, &ZERO, &[], MipFilter::None),
                    noise: None,
                    uniforms: &uniforms,
                    extension: &[],
                    edr: 1.0,
                    extra_uniforms: &[(10, &transform_words)],
                    vertex_count: 3,
                })?;
                return Ok(Cow::Owned(output));
            }
            let cropped = renderer.render_rect_with_slots(
                Some(GEOMETRY_VERTEX),
                SDF_PROBE,
                [SlotBinding::None, SlotBinding::None, SlotBinding::None],
                &uniforms,
                &[],
                1.0,
                &[(10, &transform_words)],
                3,
                size,
                roi,
            )?;
            let mut full = [1000.0f32, 0.0, 0.0, 1.0].repeat(size.pixels());
            let row_floats = roi.width as usize * 4;
            for (span, src_row) in roi.row_spans(size).zip(cropped.chunks_exact(row_floats)) {
                full[span].copy_from_slice(src_row);
            }
            Ok(Cow::Owned(full))
        }
    }
}

fn intersect_rects(a: PixelRect, b: PixelRect) -> Option<PixelRect> {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.width).min(b.x + b.width);
    let y1 = (a.y + a.height).min(b.y + b.height);
    if x1 > x0 && y1 > y0 {
        Some(PixelRect { x: x0, y: y0, width: x1 - x0, height: y1 - y0 })
    } else {
        None
    }
}

/// Map a shape-space expanded box `[-rx, +rx] × [-ry, +ry]` through the inverse of `transform`
/// into viewport pixels, shifted by `pixel_shift` (e.g. drop-shadow offset `-U2(64) * size`).
/// Returns `None` if the transform is singular or if the box does not overlap the viewport,
/// using `Some(full)` on singular transforms.
fn geometry_pixel_aabb(
    size: Size,
    values: [[f32; 4]; 3],
    transform: [[f32; 3]; 2],
    distance_reach: f64,
    pixel_shift: [f64; 2],
) -> Option<PixelRect> {
    let (w, h) = (f64::from(size.width), f64::from(size.height));
    let [a, b] = transform;
    let j00 = f64::from(a[0]) / w;
    let j01 = f64::from(a[1]) / h;
    let j10 = f64::from(b[0]) / w;
    let j11 = f64::from(b[1]) / h;
    let det = j00 * j11 - j01 * j10;
    if !det.is_finite() || det.abs() <= 1e-12 {
        return Some(PixelRect::full(size));
    }
    let inv_det = 1.0 / det;
    let inv00 = j11 * inv_det;
    let inv01 = -j01 * inv_det;
    let inv10 = -j10 * inv_det;
    let inv11 = j00 * inv_det;

    let ext_x = f64::from(values[0][0]);
    let ext_y = f64::from(values[0][1]);
    let mode = values[0][2].abs();
    let max_r = if mode <= 4.0 {
        f64::from(values[2][2].abs())
    } else {
        values[2]
            .iter()
            .map(|v| f64::from(v.abs()))
            .fold(0.0, f64::max)
    };
    let overshoot = (max_r * 1.53 - ext_x.min(ext_y)).max(0.0);
    let step_s = j00.hypot(j10) + j01.hypot(j11);
    let pad = distance_reach.max(0.0) + overshoot + 2.0 * step_s + 2.0;
    let rx = ext_x + pad;
    let ry = ext_y + pad;

    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for sx in [-rx, rx] {
        for sy in [-ry, ry] {
            let cx = sx - f64::from(a[2]);
            let cy = sy - f64::from(b[2]);
            let px = inv00 * cx + inv01 * cy - 0.5 + pixel_shift[0];
            let py = inv10 * cx + inv11 * cy - 0.5 + pixel_shift[1];
            min_x = min_x.min(px);
            max_x = max_x.max(px);
            min_y = min_y.min(py);
            max_y = max_y.max(py);
        }
    }
    if !min_x.is_finite() || !max_x.is_finite() || !min_y.is_finite() || !max_y.is_finite() {
        return Some(PixelRect::full(size));
    }
    let x0 = (min_x.floor() - 3.0).max(0.0).min(w) as u32;
    let y0 = (min_y.floor() - 3.0).max(0.0).min(h) as u32;
    let x1 = (max_x.ceil() + 4.0).max(0.0).min(w) as u32;
    let y1 = (max_y.ceil() + 4.0).max(0.0).min(h) as u32;
    if x1 <= x0 || y1 <= y0 {
        None
    } else {
        Some(PixelRect { x: x0, y: y0, width: x1 - x0, height: y1 - y0 })
    }
}

/// Conservative active pixel ROI outside which `group` produces strictly `vec4(0.0)`.
/// Returns `(Some(material_roi), sdf_extra_x, sdf_extra_y)` or `(None, 0, 0)` if completely off-screen.
fn group_active_roi(group: &Group<'_>, size: Size) -> (Option<PixelRect>, u32, u32) {
    let full = PixelRect::full(size);
    if group.shapes.iter().any(|s| matches!(s, Shape::Field(_))) {
        return (Some(full), 0, 0);
    }
    let union_lip = (group.shapes.len().saturating_sub(1) as f64) * 0.25 * f64::from(group.smoothness);
    let material = &group.material;
    let read_f64 = |offset: usize| -> Option<f64> {
        let v = f32::from_ne_bytes(material.uniforms[offset..offset + 4].try_into().unwrap());
        v.is_finite().then_some(f64::from(v))
    };

    let (w, h) = (f64::from(size.width), f64::from(size.height));
    let mut envelopes: Vec<(f64, [f64; 2])> = Vec::with_capacity(3);
    let mut sdf_pad_x = 4u32;
    let mut sdf_pad_y = 4u32;

    if matches!(material.kind, MaterialKind::Foreground) {
        envelopes.push((union_lip, [0.0, 0.0]));
    } else {
        let Some(u64_x) = read_f64(64) else { return (Some(full), 0, 0) };
        let Some(u68_y) = read_f64(68) else { return (Some(full), 0, 0) };
        let Some(u76) = read_f64(76) else { return (Some(full), 0, 0) };
        let Some(u220) = read_f64(220) else { return (Some(full), 0, 0) };
        let Some(u240_x) = read_f64(240) else { return (Some(full), 0, 0) };
        let Some(u244_y) = read_f64(244) else { return (Some(full), 0, 0) };
        let Some(u248) = read_f64(248) else { return (Some(full), 0, 0) };
        let Some(u252) = read_f64(252) else { return (Some(full), 0, 0) };
        let Some(u256) = read_f64(256) else { return (Some(full), 0, 0) };
        let Some(u260) = read_f64(260) else { return (Some(full), 0, 0) };
        let Some(u272) = read_f64(272) else { return (Some(full), 0, 0) };
        let Some(u284) = read_f64(284) else { return (Some(full), 0, 0) };

        let light_reach = if u272 > 0.0 { (-u284).max(0.0) } else { 0.0 };
        envelopes.push((light_reach + union_lip, [0.0, 0.0]));

        if u220 > 1e-6 {
            if u76 <= 1e-6 {
                return (Some(full), 0, 0);
            }
            let shadow_reach = 2.05 / u76 + union_lip;
            let sx = -u64_x * w;
            let sy = -u68_y * h;
            if !sx.is_finite() || !sy.is_finite() {
                return (Some(full), 0, 0);
            }
            envelopes.push((shadow_reach, [sx, sy]));
            sdf_pad_x = sdf_pad_x.max((sx.abs().ceil() as u32).saturating_add(4));
            sdf_pad_y = sdf_pad_y.max((sy.abs().ceil() as u32).saturating_add(4));
        }

        if !matches!(material.kind, MaterialKind::Minimal) && u256 > 1e-6 && u260 < 1.0 {
            let r_ring = u252.max(1e-6);
            let ring_reach = (-u248).max(0.0) + (2.05 / 0.707099974155426) * r_ring + union_lip;
            let rx = -u240_x * w;
            let ry = -u244_y * h;
            if !rx.is_finite() || !ry.is_finite() {
                return (Some(full), 0, 0);
            }
            envelopes.push((ring_reach, [rx, ry]));
            sdf_pad_x = sdf_pad_x.max((rx.abs().ceil() as u32).saturating_add(4));
            sdf_pad_y = sdf_pad_y.max((ry.abs().ceil() as u32).saturating_add(4));
        }
    }

    let mut combined: Option<PixelRect> = None;
    for shape in group.shapes {
        let Shape::Geometry { values, transform } = *shape else { unreachable!() };
        for &(reach, shift) in &envelopes {
            if let Some(rect) = geometry_pixel_aabb(size, values, transform, reach, shift) {
                combined = Some(combined.map_or(rect, |acc| acc.cover(rect)));
            }
        }
    }
    (combined.map(|r| r.align_quads(size)), sdf_pad_x, sdf_pad_y)
}

fn expand_xy(rect: PixelRect, pad_x: u32, pad_y: u32, bounds: Size) -> PixelRect {
    let x0 = rect.x.saturating_sub(pad_x);
    let y0 = rect.y.saturating_sub(pad_y);
    let x1 = (rect.x + rect.width).saturating_add(pad_x).min(bounds.width);
    let y1 = (rect.y + rect.height).saturating_add(pad_y).min(bounds.height);
    PixelRect { x: x0, y: y0, width: x1 - x0, height: y1 - y0 }.align_quads(bounds)
}

/// Analytical upper bound on `max(|sdf.g|, |sdf.b|)` across `group.shapes`, avoiding CPU SDF readback.
fn max_sdf_gradient_component(group: &Group<'_>) -> f64 {
    let mut peak = 0.0f64;
    for shape in group.shapes {
        match *shape {
            Shape::Field(raster) => {
                let g = raster
                    .rgba
                    .chunks_exact(4)
                    .map(|p| f64::from(p[1].abs().max(p[2].abs())))
                    .fold(0.0, f64::max);
                peak = peak.max(g);
            }
            Shape::Geometry { values, .. } => {
                let m = values[1];
                let gx = f64::from(m[0]).hypot(f64::from(m[1]));
                let gy = f64::from(m[2]).hypot(f64::from(m[3]));
                peak = peak.max(gx.max(gy));
            }
        }
    }
    peak
}

#[derive(Clone, Copy)]
struct SdfDomain {
    /// Scene-space origin and logical size of the SDF surface (`(0, 0, W, H)` when full-viewport).
    bounds: PixelRect,
    /// True when backed by a sub-region QuartzCore `PERSISTENT_BEST_FIT` (`64 px`-aligned) surface.
    sub_region: bool,
}

impl SdfDomain {
    fn select(group: &Group<'_>, group_sdf_bounds: PixelRect, viewport: Size) -> Self {
        let interior = group_sdf_bounds.x > 0
            && group_sdf_bounds.y > 0
            && group_sdf_bounds.x + group_sdf_bounds.width < viewport.width
            && group_sdf_bounds.y + group_sdf_bounds.height < viewport.height;
        let aligned_w = group_sdf_bounds.width.next_multiple_of(64).max(64);
        let aligned_h = group_sdf_bounds.height.next_multiple_of(64).max(64);
        let smaller = (aligned_w as usize) * (aligned_h as usize) < viewport.pixels()
            && aligned_w <= 4096
            && aligned_h <= 4096;
        if interior && smaller && group.tints.is_empty() {
            Self { bounds: group_sdf_bounds, sub_region: true }
        } else {
            Self { bounds: PixelRect::full(viewport), sub_region: false }
        }
    }

    fn acquire(self, renderer: &mut Renderer) -> Result<PooledSurface> {
        if self.sub_region {
            renderer.acquire_gpu_surface(
                SurfaceBounds::new(
                    self.bounds.x as i32,
                    self.bounds.y as i32,
                    self.bounds.width as i32,
                    self.bounds.height as i32,
                ),
                surface_flags::PERSISTENT_BEST_FIT,
                SurfaceProperties::SINGLE_LEVEL,
                0,
            )
        } else {
            acquire_exact_surface(renderer, Size { width: self.bounds.width, height: self.bounds.height }, 1)
        }
    }

    fn local_scissor(self, scene_scissor: PixelRect) -> PixelRect {
        let clipped = intersect_rects(scene_scissor, self.bounds).unwrap_or(self.bounds);
        PixelRect {
            x: clipped.x - self.bounds.x,
            y: clipped.y - self.bounds.y,
            width: clipped.width,
            height: clipped.height,
        }
    }
}

fn acquire_exact_surface(renderer: &mut Renderer, size: Size, levels: u32) -> Result<PooledSurface> {
    renderer.acquire_gpu_surface(
        SurfaceBounds::new(0, 0, size.width as i32, size.height as i32),
        surface_flags::EXACT_CAPACITY,
        SurfaceProperties { flags: 0, mip_count: levels, colorspace_tag: 0, extra: 0 },
        0,
    )
}

fn render_shape_gpu(
    renderer: &mut Renderer,
    shape: Shape<'_>,
    size: Size,
    domain: SdfDomain,
    sdf_roi: PixelRect,
) -> Result<PooledSurface> {
    validate_shape(size, shape)?;
    let surface = domain.acquire(renderer)?;
    let [cap_w, cap_h] = surface.descriptor.size;
    let target_vp = Size { width: cap_w, height: cap_h };
    let local_rect = domain.local_scissor(sdf_roi);
    let result = match shape {
        Shape::Field(raster) => {
            let src_rect = intersect_rects(sdf_roi, domain.bounds).unwrap_or(domain.bounds);
            renderer.upload_surface_subrect(
                &surface,
                0,
                size.width,
                src_rect,
                local_rect.x,
                local_rect.y,
                raster.rgba,
            )
        }
        Shape::Geometry { values, transform } => {
            let [a, b] = transform;
            let mapped = if domain.sub_region {
                let sx = f64::from(cap_w) / f64::from(size.width);
                let sy = f64::from(cap_h) / f64::from(size.height);
                let ox = f64::from(domain.bounds.x) / f64::from(size.width);
                let oy = f64::from(domain.bounds.y) / f64::from(size.height);
                let map_row = |r: [f32; 3]| -> [f32; 4] {
                    [
                        (f64::from(r[0]) * sx) as f32,
                        (f64::from(r[1]) * sy) as f32,
                        (f64::from(r[0]) * ox + f64::from(r[1]) * oy + f64::from(r[2])) as f32,
                        0.0,
                    ]
                };
                let r0 = map_row(a);
                let r1 = map_row(b);
                words::<8, 32>([r0[0], r0[1], r0[2], r0[3], r1[0], r1[1], r1[2], r1[3]])
            } else {
                words::<8, 32>([a[0], a[1], a[2], 0.0, b[0], b[1], b[2], 0.0])
            };
            let uniforms = words::<12, 48>(std::array::from_fn(|i| values[i / 4][i % 4]));
            renderer.render_to_surface(
                Some(GEOMETRY_VERTEX),
                SDF_PROBE,
                [SlotBinding::None, SlotBinding::None, SlotBinding::None],
                &uniforms,
                &[],
                1.0,
                &[(10, &mapped)],
                3,
                &surface,
                0,
                target_vp,
                local_rect,
                false,
            )
        }
    };
    if let Err(err) = result {
        renderer.release_gpu_surface(surface);
        return Err(err);
    }
    Ok(surface)
}

fn union_gpu(
    renderer: &mut Renderer,
    a: &PooledSurface,
    b: &PooledSurface,
    smoothness: f32,
    domain: SdfDomain,
    sdf_roi: PixelRect,
) -> Result<PooledSurface> {
    if !smoothness.is_finite() {
        return Err("overflowing union arithmetic".into());
    }
    let out = domain.acquire(renderer)?;
    let [cap_w, cap_h] = out.descriptor.size;
    let target_vp = Size { width: cap_w, height: cap_h };
    let local_rect = domain.local_scissor(sdf_roi);
    let nearest = Sampler {
        wrap: Wrap::Clamp,
        min: Filter::Nearest,
        mag: Filter::Nearest,
        mip: MipFilter::None,
    };
    let slots = [
        SlotBinding::Gpu(GpuTextureBinding { surface: a, sampler: nearest, base_level: 0, max_level: 0 }),
        SlotBinding::Gpu(GpuTextureBinding { surface: b, sampler: nearest, base_level: 0, max_level: 0 }),
        SlotBinding::None,
    ];
    if let Err(err) = renderer.render_to_surface(
        None,
        &SDF_UNION_WITH_TIES,
        slots,
        &words::<4, 16>([smoothness, 0.0, 0.0, 0.0]),
        &[],
        1.0,
        &[],
        3,
        &out,
        0,
        target_vp,
        local_rect,
        false,
    ) {
        renderer.release_gpu_surface(out);
        return Err(err);
    }
    Ok(out)
}

/// Upload `blur_roi` of `base` once into level `0` of a pooled mipmapped `Surface` and downsample
/// levels `1..levels` directly on the GPU within `blur_roi` (using a `half_size` ping-pong scratch
/// surface to prevent same-texture FBO feedback hazards across GPU drivers).
fn blur_gpu(
    renderer: &mut Renderer,
    base: Raster<'_>,
    levels: u32,
    blur_roi: PixelRect,
) -> Result<PooledSurface> {
    let size = base.size;
    let pyramid = acquire_exact_surface(renderer, size, levels)?;
    if let Err(err) = renderer.upload_surface_subrect(
        &pyramid,
        0,
        size.width,
        blur_roi,
        blur_roi.x,
        blur_roi.y,
        base.rgba,
    ) {
        renderer.release_gpu_surface(pyramid);
        return Err(err);
    }
    if levels <= 1 {
        return Ok(pyramid);
    }

    let half_size = Size {
        width: (size.width / 2).max(1),
        height: (size.height / 2).max(1),
    };
    let scratch = match acquire_exact_surface(renderer, half_size, 1) {
        Ok(s) => s,
        Err(err) => {
            renderer.release_gpu_surface(pyramid);
            return Err(err);
        }
    };

    let sampler = Sampler {
        wrap: Wrap::Clamp,
        min: Filter::Linear,
        mag: Filter::Linear,
        mip: MipFilter::Nearest,
    };
    let mut prior_size = size;
    for level in 1..levels {
        let dst_size = Size {
            width: (prior_size.width / 2).max(1),
            height: (prior_size.height / 2).max(1),
        };
        let x0 = ((u64::from(blur_roi.x) * u64::from(dst_size.width)) / u64::from(size.width)) as u32;
        let y0 = ((u64::from(blur_roi.y) * u64::from(dst_size.height)) / u64::from(size.height)) as u32;
        let x1 = (((u64::from(blur_roi.x + blur_roi.width) * u64::from(dst_size.width))
            .div_ceil(u64::from(size.width))) as u32)
            .min(dst_size.width);
        let y1 = (((u64::from(blur_roi.y + blur_roi.height) * u64::from(dst_size.height))
            .div_ceil(u64::from(size.height))) as u32)
            .min(dst_size.height);
        let mip_rect = expand_xy(
            PixelRect {
                x: x0,
                y: y0,
                width: x1.saturating_sub(x0).max(1),
                height: y1.saturating_sub(y0).max(1),
            },
            4,
            4,
            dst_size,
        );
        let uniforms = words::<4, 16>([
            1.0 / dst_size.width as f32,
            1.0 / dst_size.height as f32,
            0.0,
            0.0,
        ]);
        let step = renderer
            .render_to_surface(
                None,
                BLUR,
                [
                    SlotBinding::Gpu(GpuTextureBinding {
                        surface: &pyramid,
                        sampler,
                        base_level: level - 1,
                        max_level: level - 1,
                    }),
                    SlotBinding::None,
                    SlotBinding::None,
                ],
                &uniforms,
                &[],
                1.0,
                &[],
                3,
                &scratch,
                0,
                dst_size,
                mip_rect,
                false,
            )
            .and_then(|()| {
                renderer.copy_surface_subrect(
                    &scratch,
                    0,
                    mip_rect.x,
                    mip_rect.y,
                    &pyramid,
                    level,
                    mip_rect.x,
                    mip_rect.y,
                    mip_rect.width,
                    mip_rect.height,
                )
            });
        if let Err(err) = step {
            renderer.release_gpu_surface(scratch);
            renderer.release_gpu_surface(pyramid);
            return Err(err);
        }
        prior_size = dst_size;
    }

    renderer.release_gpu_surface(scratch);
    Ok(pyramid)
}

fn validate_groups(size: Size, groups: &[Group<'_>]) -> Result<()> {
    let capacity = mip_capacity(size);
    for group in groups {
        group.material.validate()?;
        if group.shapes.is_empty()
            || !(0.0..=1.0).contains(&group.opacity)
            || !(0.0..=f32::MAX).contains(&group.smoothness)
            || !(1..=capacity).contains(&group.blur_levels)
            || (!group.shape_tags.is_empty() && group.shape_tags.len() != group.shapes.len())
        {
            return Err("invalid glass group".into());
        }
        for &shape in group.shapes {
            validate_shape(size, shape)?;
        }
        for &tint in group.tints {
            tint.validate()?;
        }
    }
    Ok(())
}

struct GpuGroupFields {
    union: PooledSurface,
    retained: Vec<(u64, PooledSurface)>,
}

impl GpuGroupFields {
    fn release_all(self, renderer: &mut Renderer) {
        renderer.release_gpu_surface(self.union);
        for (_, s) in self.retained {
            renderer.release_gpu_surface(s);
        }
    }
}

fn build_group_fields_gpu(
    renderer: &mut Renderer,
    group: &Group<'_>,
    size: Size,
    domain: SdfDomain,
    sdf_roi: PixelRect,
) -> Result<GpuGroupFields> {
    let mut combined: Option<PooledSurface> = None;
    let mut retained: Vec<(u64, PooledSurface)> = Vec::new();

    for (index, &shape) in group.shapes.iter().enumerate() {
        let next = match render_shape_gpu(renderer, shape, size, domain, sdf_roi) {
            Ok(s) => s,
            Err(err) => {
                if let Some(c) = combined {
                    renderer.release_gpu_surface(c);
                }
                for (_, r) in retained {
                    renderer.release_gpu_surface(r);
                }
                return Err(err);
            }
        };
        let tags = group.shape_tags.get(index).copied().unwrap_or(0);
        let need_retain = group.tints.iter().any(|tint| {
            tint.opacity != 0.0 && tint.shape_filter.mask != 0 && tint.shape_filter.matches(tags)
        });

        match combined.take() {
            None => {
                if need_retain {
                    let copy = match render_shape_gpu(renderer, shape, size, domain, sdf_roi) {
                        Ok(c) => c,
                        Err(err) => {
                            renderer.release_gpu_surface(next);
                            for (_, r) in retained {
                                renderer.release_gpu_surface(r);
                            }
                            return Err(err);
                        }
                    };
                    retained.push((tags, copy));
                }
                combined = Some(next);
            }
            Some(prev) => {
                let merged = union_gpu(renderer, &prev, &next, group.smoothness, domain, sdf_roi);
                renderer.release_gpu_surface(prev);
                if need_retain {
                    retained.push((tags, next));
                } else {
                    renderer.release_gpu_surface(next);
                }
                match merged {
                    Ok(m) => combined = Some(m),
                    Err(err) => {
                        for (_, r) in retained {
                            renderer.release_gpu_surface(r);
                        }
                        return Err(err);
                    }
                }
            }
        }
    }
    Ok(GpuGroupFields { union: combined.unwrap(), retained })
}

fn apply_tints_gpu(
    renderer: &mut Renderer,
    group: &Group<'_>,
    fields: &GpuGroupFields,
    destination: &[f32],
    layer: &[f32],
    draw_rect: PixelRect,
    domain: SdfDomain,
    sdf_roi: PixelRect,
) -> Result<Option<Vec<f32>>> {
    let size = renderer.size();
    let region = Size { width: draw_rect.width, height: draw_rect.height };
    let mut tinted: Option<Vec<f32>> = None;
    let nearest = Sampler {
        wrap: Wrap::Clamp,
        min: Filter::Nearest,
        mag: Filter::Nearest,
        mip: MipFilter::None,
    };

    for tint in group.tints.iter().filter(|tint| tint.opacity != 0.0) {
        let matching_indices: Vec<usize> = fields
            .retained
            .iter()
            .enumerate()
            .filter(|(_, (tags, _))| tint.shape_filter.matches(*tags))
            .map(|(i, _)| i)
            .collect();

        let mut owned_filtered: Option<PooledSurface> = None;
        let filtered_ref: &PooledSurface = if tint.shape_filter.mask == 0
            || matching_indices.len() == group.shapes.len()
        {
            &fields.union
        } else if matching_indices.is_empty() {
            continue;
        } else if matching_indices.len() == 1 {
            &fields.retained[matching_indices[0]].1
        } else {
            let mut acc = union_gpu(
                renderer,
                &fields.retained[matching_indices[0]].1,
                &fields.retained[matching_indices[1]].1,
                group.smoothness,
                domain,
                sdf_roi,
            )?;
            for &idx in &matching_indices[2..] {
                let next = union_gpu(
                    renderer,
                    &acc,
                    &fields.retained[idx].1,
                    group.smoothness,
                    domain,
                    sdf_roi,
                );
                renderer.release_gpu_surface(acc);
                acc = next?;
            }
            owned_filtered = Some(acc);
            owned_filtered.as_ref().unwrap()
        };

        let pixels = tinted.get_or_insert_with(|| {
            let mut pixels = layer.to_vec();
            let back = draw_rect
                .row_spans(size)
                .flat_map(|span| destination[span].as_chunks::<4>().0);
            for (front, back) in pixels.as_chunks_mut::<4>().0.iter_mut().zip(back) {
                let remaining = 1.0 - front[3];
                for (front, back) in front.iter_mut().zip(back) {
                    *front += back * remaining;
                }
            }
            pixels
        });
        let [start, end, sharp] = tint.ramp.parameters();
        let mut uniforms = [0.0; 28];
        for (index, word) in uniforms[..20].iter_mut().enumerate() {
            *word = tint.matrix[index % 4][index / 4];
        }
        uniforms[20..].copy_from_slice(&[
            start,
            end,
            tint.opacity,
            tint.max_color_component,
            draw_rect.x as f32,
            draw_rect.y as f32,
            sharp,
            f32::from(u8::from(tint.preserves_hue)),
        ]);

        let src_input = input(region, pixels, &[], MipFilter::None);
        let next_pixels = renderer.render_rect_with_slots(
            None,
            SDF_TINT,
            [
                SlotBinding::Cpu(&src_input),
                SlotBinding::Gpu(GpuTextureBinding {
                    surface: filtered_ref,
                    sampler: nearest,
                    base_level: 0,
                    max_level: 0,
                }),
                SlotBinding::Gpu(GpuTextureBinding {
                    surface: &fields.union,
                    sampler: nearest,
                    base_level: 0,
                    max_level: 0,
                }),
            ],
            &words::<28, 112>(uniforms),
            &[],
            1.0,
            &[],
            3,
            size,
            draw_rect,
        );
        if let Some(owned) = owned_filtered {
            renderer.release_gpu_surface(owned);
        }
        *pixels = next_pixels?;
    }
    Ok(tinted)
}

/// Conservative radius in base raster pixels for sampling any generated mip.
fn mip_margin(dimension: u32, levels: u32) -> f64 {
    let mut previous = dimension;
    let mut reach = 0.0;
    let pitch = |width| f64::from(dimension) / f64::from(width);
    for _ in 1..levels {
        let next = (previous / 2).max(1);
        reach += 2.0 * pitch(next) + pitch(previous);
        previous = next;
    }
    reach + pitch(previous)
}

fn material_reach_pixels(group: &Group<'_>, size: Size) -> u32 {
    let material = &group.material;
    let unbounded = std::cell::Cell::new(false);
    let word = |offset: usize| {
        let value = f32::from_ne_bytes(material.uniforms[offset..offset + 4].try_into().unwrap());
        if !value.is_finite() {
            unbounded.set(true);
        }
        f64::from(value).abs()
    };
    let foreground = matches!(material.kind, MaterialKind::Foreground);
    let minimal = matches!(material.kind, MaterialKind::Minimal);
    let refraction = matches!(
        material.kind,
        MaterialKind::Refraction
            | MaterialKind::RefractionEdge
            | MaterialKind::CompositeRefraction
            | MaterialKind::All
    );
    let edge = matches!(
        material.kind,
        MaterialKind::Edge
            | MaterialKind::CompositeEdge
            | MaterialKind::RefractionEdge
            | MaterialKind::All
    );
    let aberrates = matches!(material.kind, MaterialKind::RefractionEdge | MaterialKind::All);
    let composited_fill = matches!(
        material.kind,
        MaterialKind::Composite
            | MaterialKind::CompositeEdge
            | MaterialKind::CompositeRefraction
            | MaterialKind::All
    ) && material.extension[21] != 0;

    let mut displacement = 0.0f64;
    let extra_taps;
    if foreground {
        displacement =
            word(16) * (word(64) + word(68)) + word(28) * (word(40) + word(44));
        extra_taps = 0.0;
    } else {
        if refraction {
            displacement = word(16);
            if word(224) > 0.0 {
                displacement = displacement.max(word(24));
            }
        }
        if aberrates {
            displacement = displacement.max(word(16) + word(308) * (word(312) + word(316)));
        }
        if edge {
            if word(152) > 0.000001 && word(220) > 0.0 {
                displacement = displacement.max(word(56));
            }
            displacement = displacement.max(word(48));
        }
        let mut tap_radius = if composited_fill { word(292) } else { 0.0 };
        if aberrates && word(308) != 0.0 {
            let varying_radius = word(40) * [160, 164, 168, 172].into_iter().map(word).sum::<f64>();
            tap_radius = tap_radius.max(varying_radius);
        }
        if tap_radius >= f64::from(f32::MAX) * 0.5 {
            unbounded.set(true);
        }
        extra_taps = tap_radius.ln_1p() / (4.0 * std::f64::consts::LN_2);
    }
    let uv = if minimal || displacement == 0.0 {
        0.0
    } else {
        let grad = max_sdf_gradient_component(group);
        let row_norm = (word(0) + word(4)).max(word(8) + word(12));
        row_norm * grad * displacement
    };
    let radius = (uv * f64::from(size.width) + mip_margin(size.width, group.blur_levels))
        .max(uv * f64::from(size.height) + mip_margin(size.height, group.blur_levels))
        + extra_taps
        + 2.0;
    if radius.is_finite() && !unbounded.get() {
        radius.ceil() as u32
    } else {
        u32::MAX
    }
}

fn material_damage(group: &Group<'_>, input: PixelRect, size: Size) -> Result<PixelRect> {
    input.expanded(material_reach_pixels(group, size), size)
}

struct Prior<'a> {
    stages: &'a [Vec<f32>],
    damage: PixelRect,
}

fn render_stages(
    renderer: &mut Renderer,
    content: &Content,
    backdrop: Backdrop,
    groups: &[Group<'_>],
    prior: Option<Prior<'_>>,
    mut snapshots: Option<&mut Vec<Vec<f32>>>,
) -> Result<(Vec<f32>, PixelRect)> {
    let size = renderer.size();
    let original = content.raster();
    if size != original.size {
        return Err("scene viewport does not match render target".into());
    }
    validate_groups(size, groups)?;
    renderer.park_cpu_slots();

    let full = PixelRect::full(size);
    let input_damage = prior.as_ref().map_or(full, |prior| prior.damage);
    let mut damage = input_damage;
    let mut result = original.rgba.to_vec();
    let active_groups: Vec<&Group<'_>> = groups.iter().filter(|g| g.opacity != 0.0).collect();

    if active_groups.is_empty() {
        return Ok((result, damage));
    }

    // Precompute each active group's active ROI, SDF padding, and blur/refraction reach.
    struct PlannedGroup {
        active_roi: Option<PixelRect>,
        sdf_pad_x: u32,
        sdf_pad_y: u32,
        reach_px: u32,
    }
    let plans: Vec<PlannedGroup> = active_groups
        .iter()
        .map(|g| {
            let (active_roi, sdf_pad_x, sdf_pad_y) = group_active_roi(g, size);
            let reach_px = material_reach_pixels(g, size);
            PlannedGroup { active_roi, sdf_pad_x, sdf_pad_y, reach_px }
        })
        .collect();

    // Original-backdrop groups share one GPU-resident mip pyramid cropped to their union blur ROI.
    let shared_blur: Option<PooledSurface> = if matches!(backdrop, Backdrop::Original) {
        let max_levels = active_groups.iter().map(|g| g.blur_levels).max().unwrap_or(1);
        let mut union_blur_roi: Option<PixelRect> = None;
        for plan in &plans {
            if let Some(roi) = plan.active_roi {
                let target_rect = if prior.is_some() && damage != full {
                    // Conservative upper bound before sequential damage growth.
                    roi
                } else {
                    roi
                };
                if let Ok(expanded) = target_rect.expanded(plan.reach_px.saturating_add(6), size) {
                    union_blur_roi =
                        Some(union_blur_roi.map_or(expanded, |acc| acc.cover(expanded)));
                } else {
                    union_blur_roi = Some(full);
                }
            }
        }
        if let Some(blur_roi) = union_blur_roi {
            Some(blur_gpu(renderer, original, max_levels, blur_roi)?)
        } else {
            None
        }
    } else {
        None
    };

    let linear_mip = Sampler {
        wrap: Wrap::Clamp,
        min: Filter::Linear,
        mag: Filter::Linear,
        mip: MipFilter::Linear,
    };
    let nearest_sdf = Sampler {
        wrap: Wrap::Clamp,
        min: Filter::Nearest,
        mag: Filter::Nearest,
        mip: MipFilter::None,
    };

    let loop_result: Result<()> = (|| {
        for (index, (&group, plan)) in active_groups.iter().zip(&plans).enumerate() {
            if prior.is_some() && damage != full {
                let source_damage = match backdrop {
                    Backdrop::Original => input_damage,
                    Backdrop::Current => damage,
                };
                damage = damage
                    .cover(material_damage(group, source_damage, size)?)
                    .align_quads(size);
            }

            let draw_rect = plan
                .active_roi
                .and_then(|roi| intersect_rects(roi, damage))
                .map(|r| r.align_quads(size));

            let Some(draw_rect) = draw_rect else {
                // Active glass group is completely outside the damaged region: 0 GPU passes!
                if let Some(previous) = &prior && damage != full {
                    let mut next = previous.stages[index].clone();
                    for span in damage.row_spans(size) {
                        next[span.clone()].copy_from_slice(&result[span]);
                    }
                    result = next;
                }
                if let Some(snapshots) = snapshots.as_deref_mut() {
                    snapshots.push(result.clone());
                }
                continue;
            };

            let group_sdf_bounds =
                expand_xy(plan.active_roi.unwrap_or(full), plan.sdf_pad_x, plan.sdf_pad_y, size);
            let domain = SdfDomain::select(group, group_sdf_bounds, size);
            let sdf_roi = expand_xy(draw_rect, plan.sdf_pad_x, plan.sdf_pad_y, size);
            let fields = build_group_fields_gpu(renderer, group, size, domain, sdf_roi)?;

            let group_step: Result<()> = (|| {
                let mut owned_current_blur: Option<PooledSurface> = None;
                let blur_surface: &PooledSurface = match backdrop {
                    Backdrop::Original => shared_blur.as_ref().unwrap(),
                    Backdrop::Current => {
                        let blur_roi = draw_rect
                            .expanded(plan.reach_px.saturating_add(6), size)
                            .unwrap_or(full);
                        let base = Raster { size, rgba: &result };
                        owned_current_blur = Some(blur_gpu(renderer, base, group.blur_levels, blur_roi)?);
                        owned_current_blur.as_ref().unwrap()
                    }
                };

                let mut sub_uniforms = [0u8; 320];
                let sdf_map_bytes: [u8; 16];
                let extra_map: [(u32, &[u8]); 1];
                let (mat_vertex, mat_uniforms, mat_extra): (
                    Option<&str>,
                    &[u8],
                    &[(u32, &[u8])],
                ) = if domain.sub_region {
                    let [cap_w, cap_h] = fields.union.descriptor.size;
                    let sx = (f64::from(size.width) / f64::from(cap_w)) as f32;
                    let sy = (f64::from(size.height) / f64::from(cap_h)) as f32;
                    let bx = -(f64::from(domain.bounds.x) / f64::from(cap_w)) as f32;
                    let by = -(f64::from(domain.bounds.y) / f64::from(cap_h)) as f32;
                    sdf_map_bytes = words::<4, 16>([sx, sy, bx, by]);
                    extra_map = [(11, &sdf_map_bytes)];
                    let u_slice = if !matches!(group.material.kind, MaterialKind::Foreground) {
                        sub_uniforms.copy_from_slice(group.material.uniforms);
                        for (off_x, off_y) in [(64usize, 68usize), (240usize, 244usize)] {
                            let ux = f32::from_ne_bytes(
                                sub_uniforms[off_x..off_x + 4].try_into().unwrap(),
                            ) * sx;
                            let uy = f32::from_ne_bytes(
                                sub_uniforms[off_y..off_y + 4].try_into().unwrap(),
                            ) * sy;
                            sub_uniforms[off_x..off_x + 4].copy_from_slice(&ux.to_ne_bytes());
                            sub_uniforms[off_y..off_y + 4].copy_from_slice(&uy.to_ne_bytes());
                        }
                        &sub_uniforms[..]
                    } else {
                        group.material.uniforms
                    };
                    (Some(MATERIAL_SUB_SDF_VERTEX), u_slice, &extra_map[..])
                } else {
                    (None, group.material.uniforms, &[])
                };

                let layer_res = renderer.render_rect_with_slots(
                    mat_vertex,
                    group.material.kind.shader(),
                    [
                        SlotBinding::Gpu(GpuTextureBinding {
                            surface: blur_surface,
                            sampler: linear_mip,
                            base_level: 0,
                            max_level: group.blur_levels - 1,
                        }),
                        SlotBinding::Gpu(GpuTextureBinding {
                            surface: &fields.union,
                            sampler: nearest_sdf,
                            base_level: 0,
                            max_level: 0,
                        }),
                        SlotBinding::None,
                    ],
                    mat_uniforms,
                    group.material.extension,
                    1.0,
                    mat_extra,
                    3,
                    size,
                    draw_rect,
                );
                if let Some(cur) = owned_current_blur {
                    renderer.release_gpu_surface(cur);
                }
                let layer = layer_res?;

                let tinted = apply_tints_gpu(
                    renderer, group, &fields, &result, &layer, draw_rect, domain, sdf_roi,
                )?;
                if let Some(previous) = &prior && damage != full {
                    let mut next = previous.stages[index].clone();
                    for span in damage.row_spans(size) {
                        next[span.clone()].copy_from_slice(&result[span]);
                    }
                    result = next;
                }
                let tint_pixels = tinted.as_deref().map(|pixels| pixels.as_chunks::<4>().0);
                let mut px_index = 0;
                let rows = layer.as_chunks::<4>().0.chunks_exact(draw_rect.width as usize);
                for (span, row) in draw_rect.row_spans(size).zip(rows) {
                    for (back, front) in result[span].as_chunks_mut::<4>().0.iter_mut().zip(row) {
                        let factor = 1.0 - front[3] * group.opacity;
                        let tint = tint_pixels.map(|pixels| pixels[px_index]);
                        for (channel, back) in back.iter_mut().enumerate() {
                            let source = front[channel];
                            let plain = source * group.opacity + *back * factor;
                            *back = tint.map_or(plain, |tint| {
                                let full = source + *back * (1.0 - front[3]);
                                if tint[channel] == full {
                                    plain
                                } else {
                                    tint[channel] * group.opacity + *back * (1.0 - group.opacity)
                                }
                            });
                        }
                        px_index += 1;
                    }
                }
                if let Some(snapshots) = snapshots.as_deref_mut() {
                    snapshots.push(result.clone());
                }
                Ok(())
            })();

            fields.release_all(renderer);
            group_step?;
        }
        Ok(())
    })();

    if let Some(blur_surf) = shared_blur {
        renderer.release_gpu_surface(blur_surf);
    }
    loop_result?;

    if result.iter().any(|v| !v.is_finite()) {
        return Err("nonfinite composited scene".into());
    }
    Ok((result, damage))
}

/// Render caller-planned groups in array order. All fields and the output
/// share the content viewport. The result is linear premultiplied sRGB.
pub fn render(
    renderer: &mut Renderer,
    content: &Content,
    backdrop: Backdrop,
    groups: &[Group<'_>],
) -> Result<Vec<f32>> {
    render_stages(renderer, content, backdrop, groups, None, None).map(|(pixels, _)| pixels)
}

/// Immutable scene geometry/material with versioned, mutable background pixels.
/// Stage outputs retain the unaffected pixels for accumulated-backdrop groups.
pub struct LiveScene<'a> {
    content: Content,
    backdrop: Backdrop,
    groups: &'a [Group<'a>],
    stages: Vec<Vec<f32>>,
}

impl<'a> LiveScene<'a> {
    /// The byte budget covers the resident input raster and stage snapshots.
    /// A transactional update can temporarily hold a second set of snapshots.
    pub fn new(
        renderer: &mut Renderer,
        content: Content,
        backdrop: Backdrop,
        groups: &'a [Group<'a>],
        resident_budget_bytes: usize,
    ) -> Result<Self> {
        let stage_count = 1 + groups.iter().filter(|g| g.opacity != 0.0).count();
        let raster_bytes = content.raster().rgba.len() * size_of::<f32>();
        if raster_bytes
            .checked_mul(stage_count)
            .is_none_or(|n| n > resident_budget_bytes)
        {
            return Err("live scene exceeds stage raster budget".into());
        }
        let mut stages = Vec::new();
        render_stages(renderer, &content, backdrop, groups, None, Some(&mut stages))?;
        Ok(Self { content, backdrop, groups, stages })
    }

    pub fn version(&self) -> u64 {
        self.content.version()
    }

    pub fn pixels(&self) -> &[f32] {
        self.stages
            .last()
            .map_or(self.content.raster().rgba, Vec::as_slice)
    }

    /// Apply a versioned batch and return its conservative output damage.
    /// Failed validation or rendering leaves the current raster and frame intact.
    pub fn update(
        &mut self,
        renderer: &mut Renderer,
        version: u64,
        patches: &[Patch<'_>],
    ) -> Result<PixelRect> {
        let mut content = self.content.clone();
        content.update(version, patches)?;
        let damage = patches
            .iter()
            .map(|p| p.rect)
            .reduce(PixelRect::cover)
            .unwrap();
        let prior = Prior { stages: &self.stages, damage };
        let mut stages = Vec::new();
        let (_, damage) = render_stages(
            renderer,
            &content,
            self.backdrop,
            self.groups,
            Some(prior),
            Some(&mut stages),
        )?;
        self.content = content;
        self.stages = stages;
        Ok(damage)
    }
}
