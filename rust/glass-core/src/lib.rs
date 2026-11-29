//! Synchronous, thread-confined Linux render-pass core for the recovered GLSL.
//! The application supplies scene order and material inputs. No frame scheduler.
mod gl;
pub mod cache;
pub mod frame;
pub mod interaction;
pub mod matching;
pub mod material;
pub mod overlay;
pub mod raster;
pub mod scene;
pub mod shape;
pub mod surface;

use gl::*;
use std::{
    ffi::{CStr, CString},
    ptr,
    rc::Rc,
};
use surface::{
    PooledSurface, SurfaceAllocationPolicy, SurfaceBounds, SurfaceDescriptor, SurfaceFormat,
    SurfacePool, SurfacePoolStats, SurfaceProperties, surface_flags,
};

const GL_TEXTURE_2D: u32 = 0x0de1;
const GL_UNPACK_ROW_LENGTH: u32 = 0x0cf2;
const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
const GL_TEXTURE_WRAP_S: u32 = 0x2802;
const GL_TEXTURE_WRAP_T: u32 = 0x2803;
const GL_TEXTURE_BASE_LEVEL: u32 = 0x813c;
const GL_TEXTURE_MAX_LEVEL: u32 = 0x813d;
const GL_FRAMEBUFFER: u32 = 0x8d40;
const GL_COLOR_ATTACHMENT0: u32 = 0x8ce0;
const GL_RGBA: u32 = 0x1908;
const GL_FLOAT: u32 = 0x1406;
const GL_SCISSOR_TEST: u32 = 0x0c11;
const GL_TIME_ELAPSED: u32 = 0x88bf;
const GL_QUERY_COUNTER_BITS: u32 = 0x8864;
const GL_QUERY_RESULT: u32 = 0x8866;

pub type Result<T> = std::result::Result<T, String>;
pub const DEFAULT_VERTEX: &str = "#version 450\nlayout(location=0) out vec2 sourceUV;\nlayout(location=1) out vec2 sdfUV;\nvoid main(){vec2 p=vec2((gl_VertexID<<1)&2,gl_VertexID&2);\nsourceUV=p;sdfUV=p;gl_Position=vec4(p*2.0-1.0,0,1);}\n";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}
impl Size {
    pub fn new(width: u32, height: u32) -> Result<Self> {
        if !(1..=4096).contains(&width) || !(1..=4096).contains(&height) {
            return Err("dimensions must be 1..4096".into());
        }
        Ok(Self { width, height })
    }
    pub fn pixels(self) -> usize {
        self.width as usize * self.height as usize
    }
    fn validate(self) -> Result<()> {
        Self::new(self.width, self.height).map(|_| ())
    }
}

#[derive(Clone, Copy)]
pub struct Raster<'a> {
    pub size: Size,
    pub rgba: &'a [f32],
}
impl Raster<'_> {
    fn validate(&self) -> Result<()> {
        self.size.validate()?;
        if self.rgba.len() != self.size.pixels() * 4 || !self.rgba.iter().all(|v| v.is_finite()) {
            return Err("finite RGBA raster with matching dimensions required".into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Wrap {
    Clamp,
    Repeat,
    Mirror,
    Zero,
}
#[derive(Clone, Copy, Debug)]
pub enum Filter {
    Nearest,
    Linear,
}
#[derive(Clone, Copy, Debug)]
pub enum MipFilter {
    None,
    Nearest,
    Linear,
}
#[derive(Clone, Copy, Debug)]
pub struct Sampler {
    pub wrap: Wrap,
    pub min: Filter,
    pub mag: Filter,
    pub mip: MipFilter,
}
impl Default for Sampler {
    fn default() -> Self {
        Self {
            wrap: Wrap::Clamp,
            min: Filter::Linear,
            mag: Filter::Linear,
            mip: MipFilter::Linear,
        }
    }
}

pub struct TextureInput<'a> {
    pub image: Raster<'a>,
    pub mipmaps: &'a [Raster<'a>],
    pub sampler: Sampler,
}

pub struct Pass<'a> {
    pub fragment: &'a str,
    pub vertex: Option<&'a str>,
    pub source: TextureInput<'a>,
    pub sdf: TextureInput<'a>,
    pub noise: Option<TextureInput<'a>>,
    pub uniforms: &'a [u8],
    pub extension: &'a [u8],
    pub edr: f32,
    pub extra_uniforms: &'a [(u32, &'a [u8])],
    pub vertex_count: u32,
}

#[derive(Default, Debug, Clone, Copy)]
pub struct Stats {
    pub draws: u64,
    pub texture_allocations: u64,
    pub texture_pool_hits: u64,
    pub texture_evictions: u64,
    pub buffer_allocations: u64,
    pub program_compilations: u64,
    pub program_hits: u64,
    pub resident_texture_bytes: usize,
    pub resident_buffer_bytes: usize,
}

struct Buffer {
    name: u32,
    bytes: usize,
}
struct Program {
    name: u32,
    vertex: String,
    fragment: String,
}

/// GPU-resident texture binding for internal scene passes (avoids CPU readback/upload ping-pong).
pub(crate) struct GpuTextureBinding<'a> {
    pub surface: &'a PooledSurface,
    pub sampler: Sampler,
    pub base_level: u32,
    pub max_level: u32,
}

pub(crate) enum SlotBinding<'a> {
    None,
    Cpu(&'a TextureInput<'a>),
    Gpu(GpuTextureBinding<'a>),
}

/// Owns all GL objects and a QuartzCore-style [`SurfacePool`].
/// Explicit pass calls always draw. Scene reuse and content updates are
/// available through `frame::FrameCache` and `scene::LiveScene`.
pub struct Renderer {
    display: Ptr,
    context: Ptr,
    size: Size,
    vao: u32,
    fbo: u32,
    target_tex: u32,
    fbo_attachment: (u32, i32),
    active_slots: [Option<(PooledSurface, Vec<Size>)>; 3],
    surface_pool: SurfacePool,
    buffers: [Option<Buffer>; 16],
    programs: Vec<Program>,
    draws: u64,
    buffer_allocations: u64,
    resident_buffer_bytes: usize,
    program_compilations: u64,
    program_hits: u64,
    budget: usize,
    identity: Rc<()>,
    timer_query: u32,
    draw_time_ns: u64,
}

impl Renderer {
    pub fn new(size: Size) -> Result<Self> {
        Self::with_budget(size, 256 * 1024 * 1024)
    }

    pub fn with_budget(size: Size, budget: usize) -> Result<Self> {
        Self::with_surface_policy(size, budget, SurfaceAllocationPolicy::apple_rgba32f())
    }

    /// Create a renderer using an explicit QuartzCore [`SurfaceAllocationPolicy`]
    /// (for example [`SurfaceAllocationPolicy::apple_rgba16f`] to halve intermediate VRAM and bandwidth).
    pub fn with_surface_policy(
        size: Size,
        budget: usize,
        policy: SurfaceAllocationPolicy,
    ) -> Result<Self> {
        size.validate()?;
        let target_bpp = policy.destination_format.bytes_per_pixel();
        let target_bytes = size.pixels() * target_bpp;
        if target_bytes > budget {
            return Err("target exceeds texture budget".into());
        }
        let mut surface_pool = SurfacePool::new(policy, budget)?;
        unsafe {
            let display = eglGetPlatformDisplay(0x31dd, ptr::null_mut(), ptr::null());
            let (mut major, mut minor) = (0, 0);
            if display.is_null() || eglInitialize(display, &mut major, &mut minor) == 0 {
                return Err("EGL initialize failed".into());
            }
            if eglBindAPI(0x30a2) == 0 {
                return Err("OpenGL API unavailable".into());
            }
            let attrs = [0x3033, 1, 0x3040, 8, 0x3024, 8, 0x3038];
            let mut config = ptr::null_mut();
            let mut count = 0;
            if eglChooseConfig(display, attrs.as_ptr(), &mut config, 1, &mut count) == 0
                || count == 0
            {
                return Err("EGL config unavailable".into());
            }
            let attrs = [0x3098, 4, 0x30fb, 5, 0x30fd, 1, 0x3038];
            let context = eglCreateContext(display, config, ptr::null_mut(), attrs.as_ptr());
            if context.is_null() {
                return Err("OpenGL 4.5 core unavailable".into());
            }
            if eglMakeCurrent(display, ptr::null_mut(), ptr::null_mut(), context) == 0 {
                eglDestroyContext(display, context);
                return Err("EGL make current failed".into());
            }
            surface_pool.reserve_fixed_bytes(target_bytes)?;
            let mut r = Self {
                display,
                context,
                size,
                vao: 0,
                fbo: 0,
                target_tex: 0,
                fbo_attachment: (0, 0),
                active_slots: [None, None, None],
                surface_pool,
                buffers: std::array::from_fn(|_| None),
                programs: Vec::new(),
                draws: 0,
                buffer_allocations: 0,
                resident_buffer_bytes: 0,
                program_compilations: 0,
                program_hits: 0,
                budget,
                identity: Rc::new(()),
                timer_query: 0,
                draw_time_ns: 0,
            };
            glGenVertexArrays(1, &mut r.vao);
            glBindVertexArray(r.vao);
            glGenTextures(1, &mut r.target_tex);
            glBindTexture(GL_TEXTURE_2D, r.target_tex);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, 0x2601);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, 0x2601);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAX_LEVEL, 0);
            glTexImage2D(
                GL_TEXTURE_2D,
                0,
                policy.destination_format.gl_internal_format(),
                size.width as i32,
                size.height as i32,
                0,
                GL_RGBA,
                GL_FLOAT,
                ptr::null(),
            );
            glGenFramebuffers(1, &mut r.fbo);
            glBindFramebuffer(GL_FRAMEBUFFER, r.fbo);
            glFramebufferTexture2D(
                GL_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_2D,
                r.target_tex,
                0,
            );
            r.fbo_attachment = (r.target_tex, 0);
            if glCheckFramebufferStatus(GL_FRAMEBUFFER) != 0x8cd5 {
                return Err("incomplete framebuffer".into());
            }
            r.check()?;
            Ok(r)
        }
    }

    fn current(&self) -> Result<()> {
        unsafe {
            if eglMakeCurrent(self.display, ptr::null_mut(), ptr::null_mut(), self.context) == 0 {
                Err("EGL make current failed".into())
            } else {
                Ok(())
            }
        }
    }

    fn check(&self) -> Result<()> {
        let error = unsafe { glGetError() };
        if error != 0 {
            Err(format!("OpenGL error {error:#x}"))
        } else {
            Ok(())
        }
    }

    pub fn device(&self) -> Result<String> {
        self.current()?;
        unsafe {
            let name = glGetString(0x1f01);
            if name.is_null() {
                return Err("GL renderer name unavailable".into());
            }
            Ok(CStr::from_ptr(name).to_string_lossy().into_owned())
        }
    }

    pub fn stats(&self) -> Stats {
        let pool = self.surface_pool.stats();
        Stats {
            draws: self.draws,
            texture_allocations: pool.allocations,
            texture_pool_hits: pool.pool_hits,
            texture_evictions: pool.evictions,
            buffer_allocations: self.buffer_allocations,
            program_compilations: self.program_compilations,
            program_hits: self.program_hits,
            resident_texture_bytes: pool.resident_bytes,
            resident_buffer_bytes: self.resident_buffer_bytes,
        }
    }

    /// Detailed QuartzCore [`SurfacePool`] counters (transient/persistent lists, free pool, volatile transitions, frame fence).
    pub fn surface_stats(&self) -> SurfacePoolStats {
        self.surface_pool.stats()
    }

    /// Run `CA::OGL::Context::collect(purge_all)`: decrements pooled surface frame TTLs,
    /// transitions aging surfaces (`ttl <= 2`) to `Volatile`, and frees expired (`ttl == 0`)
    /// or purged GL textures.
    pub fn collect(&mut self, purge_all: bool) -> Result<()> {
        self.current()?;
        // Release any lingering slot bindings back to `_free_surfaces` before sweeping when purging.
        if purge_all {
            for slot in &mut self.active_slots {
                if let Some((surf, _)) = slot.take() {
                    let _ = self.surface_pool.release(surf, |tex| unsafe {
                        glDeleteTextures(1, &tex);
                    });
                }
            }
        }
        self.surface_pool.collect(purge_all, |tex| unsafe {
            glDeleteTextures(1, &tex);
        });
        self.check()
    }

    /// Enable GL elapsed-time queries for clear and draw, excluding readback.
    pub fn enable_draw_timing(&mut self) -> Result<()> {
        if self.timer_query == 0 {
            self.current()?;
            let mut bits = 0;
            unsafe {
                glGetQueryiv(GL_TIME_ELAPSED, GL_QUERY_COUNTER_BITS, &mut bits);
            }
            self.check()?;
            if bits == 0 {
                return Err("OpenGL elapsed-time queries unavailable".into());
            }
            unsafe {
                glGenQueries(1, &mut self.timer_query);
            }
            self.check()?;
        }
        Ok(())
    }

    /// Sum of the GL draw intervals recorded since timing was enabled.
    pub fn draw_time_ns(&self) -> u64 {
        self.draw_time_ns
    }

    pub fn size(&self) -> Size {
        self.size
    }

    pub fn surface_format(&self) -> SurfaceFormat {
        self.surface_pool.policy().destination_format
    }

    fn bind_fbo_attachment(&mut self, tex: u32, level: i32) {
        unsafe {
            glBindFramebuffer(GL_FRAMEBUFFER, self.fbo);
            glFramebufferTexture2D(
                GL_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_2D,
                tex,
                level,
            );
        }
        self.fbo_attachment = (tex, level);
    }

    fn program(&mut self, vertex: &str, fragment: &str) -> Result<u32> {
        if let Some(i) = self
            .programs
            .iter()
            .position(|p| p.vertex == vertex && p.fragment == fragment)
        {
            let p = self.programs.remove(i);
            let name = p.name;
            self.programs.push(p);
            self.program_hits += 1;
            return Ok(name);
        }
        unsafe {
            let program = glCreateProgram();
            let mut shaders = Vec::new();
            let result = (|| {
                for (kind, source) in [(0x8b31, vertex), (0x8b30, fragment)] {
                    let text = CString::new(source).map_err(|_| "shader contains NUL")?;
                    let shader = glCreateShader(kind);
                    shaders.push(shader);
                    glShaderSource(shader, 1, &text.as_ptr(), ptr::null());
                    glCompileShader(shader);
                    let mut ok = 0;
                    glGetShaderiv(shader, 0x8b81, &mut ok);
                    if ok == 0 {
                        let mut log = vec![0u8; 16384];
                        glGetShaderInfoLog(
                            shader,
                            log.len() as i32,
                            ptr::null_mut(),
                            log.as_mut_ptr().cast(),
                        );
                        return Err(String::from_utf8_lossy(&log)
                            .trim_end_matches('\0')
                            .to_string());
                    }
                    glAttachShader(program, shader);
                }
                glLinkProgram(program);
                let mut ok = 0;
                glGetProgramiv(program, 0x8b82, &mut ok);
                if ok == 0 {
                    let mut log = vec![0u8; 16384];
                    glGetProgramInfoLog(
                        program,
                        log.len() as i32,
                        ptr::null_mut(),
                        log.as_mut_ptr().cast(),
                    );
                    return Err(String::from_utf8_lossy(&log)
                        .trim_end_matches('\0')
                        .to_string());
                }
                Ok(())
            })();
            for shader in shaders {
                glDeleteShader(shader);
            }
            if let Err(error) = result {
                glDeleteProgram(program);
                return Err(error);
            }
            if self.programs.len() == 64 {
                let old = self.programs.remove(0);
                glDeleteProgram(old.name);
            }
            self.programs.push(Program {
                name: program,
                vertex: vertex.into(),
                fragment: fragment.into(),
            });
            self.program_compilations += 1;
            Ok(program)
        }
    }

    fn apply_sampler(sampler: Sampler, has_mipmaps: bool, base_level: i32, max_level: i32) {
        let filter = |v| match v {
            Filter::Nearest => 0x2600,
            Filter::Linear => 0x2601,
        };
        let min = if !has_mipmaps {
            filter(sampler.min)
        } else {
            match (sampler.min, sampler.mip) {
                (_, MipFilter::None) => filter(sampler.min),
                (Filter::Nearest, MipFilter::Nearest) => 0x2700,
                (Filter::Linear, MipFilter::Nearest) => 0x2701,
                (Filter::Nearest, MipFilter::Linear) => 0x2702,
                (Filter::Linear, MipFilter::Linear) => 0x2703,
            }
        };
        let wrap = match sampler.wrap {
            Wrap::Clamp => 0x812f,
            Wrap::Repeat => 0x2901,
            Wrap::Mirror => 0x8370,
            Wrap::Zero => 0x812d,
        };
        unsafe {
            for (param, value) in [
                (GL_TEXTURE_MIN_FILTER, min),
                (GL_TEXTURE_MAG_FILTER, filter(sampler.mag)),
                (GL_TEXTURE_WRAP_S, wrap),
                (GL_TEXTURE_WRAP_T, wrap),
                (GL_TEXTURE_BASE_LEVEL, base_level),
                (GL_TEXTURE_MAX_LEVEL, max_level),
            ] {
                glTexParameteri(GL_TEXTURE_2D, param, value);
            }
        }
    }

    fn create_gl_surface_texture(descriptor: &SurfaceDescriptor, levels: u32) -> Result<u32> {
        let mut name = 0u32;
        let internal = descriptor.format.gl_internal_format();
        let (mut w, mut h) = (descriptor.size[0], descriptor.size[1]);
        unsafe {
            glGenTextures(1, &mut name);
            glBindTexture(GL_TEXTURE_2D, name);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, 0x2601);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, 0x2601);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_BASE_LEVEL, 0);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAX_LEVEL, (levels - 1) as i32);
            for level in 0..levels {
                glTexImage2D(
                    GL_TEXTURE_2D,
                    level as i32,
                    internal,
                    w as i32,
                    h as i32,
                    0,
                    GL_RGBA,
                    GL_FLOAT,
                    ptr::null(),
                );
                w = (w / 2).max(1);
                h = (h / 2).max(1);
            }
        }
        Ok(name)
    }

    /// Release any CPU-pass textures currently parked in `active_slots` back to `_free_surfaces`
    /// so GPU-resident scene passes can reuse their pool capacity under tight budgets.
    pub(crate) fn park_cpu_slots(&mut self) {
        for slot in &mut self.active_slots {
            if let Some((surf, _)) = slot.take() {
                let _ = self.surface_pool.release(surf, |tex| unsafe {
                    glDeleteTextures(1, &tex);
                });
            }
        }
    }

    /// Acquire a GPU-resident [`PooledSurface`] from the QuartzCore [`SurfacePool`].
    pub(crate) fn acquire_gpu_surface(
        &mut self,
        bounds: SurfaceBounds,
        flags: u32,
        properties: SurfaceProperties,
        flags9c: u16,
    ) -> Result<PooledSurface> {
        self.current()?;
        let surface = self.surface_pool.acquire(
            bounds,
            flags,
            properties,
            flags9c,
            Self::create_gl_surface_texture,
            |tex| unsafe {
                glDeleteTextures(1, &tex);
            },
        )?;
        if let Err(err) = self.check() {
            let mut broken = surface;
            broken.flags9c |= 1;
            let _ = self.surface_pool.release(broken, |tex| unsafe {
                glDeleteTextures(1, &tex);
            });
            return Err(err);
        }
        Ok(surface)
    }

    /// Return a GPU-resident [`PooledSurface`] to `_free_surfaces` with its `4`/`40`-frame TTL.
    pub(crate) fn release_gpu_surface(&mut self, surface: PooledSurface) {
        let _ = self.surface_pool.release(surface, |tex| unsafe {
            glDeleteTextures(1, &tex);
        });
    }

    /// Upload a sub-rectangle of a linear RGBA float buffer into level `level` of `surface`
    /// using `GL_UNPACK_ROW_LENGTH` so zero temporary CPU row copies are allocated.
    pub(crate) fn upload_surface_subrect(
        &mut self,
        surface: &PooledSurface,
        level: u32,
        full_stride_pixels: u32,
        src_rect: raster::PixelRect,
        dst_x: u32,
        dst_y: u32,
        rgba: &[f32],
    ) -> Result<()> {
        self.current()?;
        let start = ((src_rect.y as usize * full_stride_pixels as usize) + src_rect.x as usize) * 4;
        unsafe {
            glActiveTexture(0x84c3);
            glBindTexture(GL_TEXTURE_2D, surface.gl_texture);
            glPixelStorei(GL_UNPACK_ROW_LENGTH, full_stride_pixels as i32);
            glTexSubImage2D(
                GL_TEXTURE_2D,
                level as i32,
                dst_x as i32,
                dst_y as i32,
                src_rect.width as i32,
                src_rect.height as i32,
                GL_RGBA,
                GL_FLOAT,
                rgba[start..].as_ptr().cast(),
            );
            glPixelStorei(GL_UNPACK_ROW_LENGTH, 0);
        }
        self.check()
    }

    /// Copy a sub-rectangle GPU-to-GPU between two textures via `glCopyImageSubData` (zero shader/CPU cost).
    pub(crate) fn copy_surface_subrect(
        &mut self,
        src: &PooledSurface,
        src_level: u32,
        src_x: u32,
        src_y: u32,
        dst: &PooledSurface,
        dst_level: u32,
        dst_x: u32,
        dst_y: u32,
        width: u32,
        height: u32,
    ) -> Result<()> {
        self.current()?;
        unsafe {
            glCopyImageSubData(
                src.gl_texture,
                GL_TEXTURE_2D,
                src_level as i32,
                src_x as i32,
                src_y as i32,
                0,
                dst.gl_texture,
                GL_TEXTURE_2D,
                dst_level as i32,
                dst_x as i32,
                dst_y as i32,
                0,
                width as i32,
                height as i32,
                1,
            );
        }
        self.check()
    }

    fn prepare_cpu_slots(&mut self, plans: &[Option<Vec<Size>>; 3]) -> Result<()> {
        for (slot, plan) in plans.iter().enumerate() {
            if self.active_slots[slot]
                .as_ref()
                .is_some_and(|(_, levels)| Some(levels) != plan.as_ref())
            {
                let (surf, _) = self.active_slots[slot].take().unwrap();
                self.surface_pool.release(surf, |tex| unsafe {
                    glDeleteTextures(1, &tex);
                })?;
            }
        }
        for (slot, plan) in plans.iter().enumerate() {
            let Some(levels) = plan else { continue };
            if self.active_slots[slot].is_some() {
                continue;
            }
            let base = levels[0];
            let bounds = SurfaceBounds::new(0, 0, base.width as i32, base.height as i32);
            let flags = surface_flags::EXACT_CAPACITY;
            let props = SurfaceProperties {
                flags: 0,
                mip_count: levels.len() as u32,
                colorspace_tag: 0,
                extra: 0,
            };
            let surf = self.surface_pool.acquire(
                bounds,
                flags,
                props,
                0,
                Self::create_gl_surface_texture,
                |tex| unsafe {
                    glDeleteTextures(1, &tex);
                },
            )?;
            self.active_slots[slot] = Some((surf, levels.clone()));
        }
        Ok(())
    }

    fn upload_cpu_slot(&mut self, slot: usize, input: &TextureInput<'_>) {
        let tex = self.active_slots[slot].as_ref().unwrap().0.gl_texture;
        unsafe {
            glActiveTexture(0x84c3 + slot as u32);
            glBindTexture(GL_TEXTURE_2D, tex);
            Self::apply_sampler(
                input.sampler,
                !input.mipmaps.is_empty(),
                0,
                input.mipmaps.len() as i32,
            );
            for (level, image) in std::iter::once(&input.image)
                .chain(input.mipmaps.iter())
                .enumerate()
            {
                let Size { width, height } = image.size;
                glTexSubImage2D(
                    GL_TEXTURE_2D,
                    level as i32,
                    0,
                    0,
                    width as i32,
                    height as i32,
                    GL_RGBA,
                    GL_FLOAT,
                    image.rgba.as_ptr().cast(),
                );
            }
        }
    }

    fn buffer(&mut self, binding: u32, data: &[u8]) {
        let slot = binding as usize;
        unsafe {
            if self.buffers[slot].is_none() {
                let mut name = 0;
                glGenBuffers(1, &mut name);
                self.buffers[slot] = Some(Buffer { name, bytes: 0 });
            }
            let buffer = self.buffers[slot].as_mut().unwrap();
            glBindBuffer(0x8a11, buffer.name);
            if buffer.bytes < data.len() {
                self.resident_buffer_bytes = self.resident_buffer_bytes - buffer.bytes + data.len();
                buffer.bytes = data.len();
                self.buffer_allocations += 1;
                glBufferData(0x8a11, data.len() as isize, data.as_ptr().cast(), 0x88e4);
            } else {
                glBufferSubData(0x8a11, 0, data.len() as isize, data.as_ptr().cast());
            }
            glBindBufferRange(0x8a11, binding, buffer.name, 0, data.len() as isize);
        }
    }

    fn bind_uniforms(
        &mut self,
        uniforms: &[u8],
        extension: &[u8],
        edr: f32,
        extra_uniforms: &[(u32, &[u8])],
    ) -> Result<()> {
        let mut used = [false; 16];
        used[1] = true;
        used[6] = true;
        used[9] = true;
        for (binding, data) in extra_uniforms {
            if *binding >= 16 || used[*binding as usize] || data.is_empty() || data.len() > 65536 {
                return Err("invalid or duplicate uniform binding".into());
            }
            used[*binding as usize] = true;
        }
        if uniforms.is_empty() || uniforms.len() > 65536 || extension.len() > 32 {
            return Err("uniform size outside pass contract".into());
        }
        for (binding, present) in used.iter().enumerate() {
            if !present {
                unsafe {
                    glBindBufferBase(0x8a11, binding as u32, 0);
                }
            }
        }
        self.buffer(1, uniforms);
        let mut edr_buf = [0u8; 16];
        edr_buf[..4].copy_from_slice(&edr.to_ne_bytes());
        self.buffer(6, &edr_buf);
        let mut ext_buf = [0u8; 32];
        ext_buf[..extension.len()].copy_from_slice(extension);
        self.buffer(9, &ext_buf);
        for (binding, data) in extra_uniforms {
            self.buffer(*binding, data);
        }
        if let Err(error) = self.check() {
            for buffer in self.buffers.iter_mut().filter_map(Option::take) {
                self.resident_buffer_bytes -= buffer.bytes;
                unsafe {
                    glDeleteBuffers(1, &buffer.name);
                }
            }
            return Err(error);
        }
        Ok(())
    }

    /// Execute a GPU-to-GPU draw directly into `target_surface` (level `target_level`) within `scissor`,
    /// keeping intermediate results on the GPU with zero `glReadPixels` stall or CPU allocation.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_to_surface(
        &mut self,
        vertex: Option<&str>,
        fragment: &str,
        slots: [SlotBinding<'_>; 3],
        uniforms: &[u8],
        extension: &[u8],
        edr: f32,
        extra_uniforms: &[(u32, &[u8])],
        vertex_count: u32,
        target_surface: &PooledSurface,
        target_level: u32,
        viewport_size: Size,
        scissor: raster::PixelRect,
        clear_full_attachment: bool,
    ) -> Result<()> {
        viewport_size.validate()?;
        scissor.check(viewport_size)?;
        self.current()?;
        let program = self.program(vertex.unwrap_or(DEFAULT_VERTEX), fragment)?;

        // Bind any CPU inputs in slots via temporary exact surfaces if present, or GPU surfaces directly.
        let cpu_plans: [Option<Vec<Size>>; 3] = std::array::from_fn(|i| match &slots[i] {
            SlotBinding::Cpu(inp) => Some(
                std::iter::once(inp.image.size)
                    .chain(inp.mipmaps.iter().map(|m| m.size))
                    .collect(),
            ),
            _ => None,
        });
        if cpu_plans.iter().any(Option::is_some) {
            self.prepare_cpu_slots(&cpu_plans)?;
        }

        self.bind_fbo_attachment(target_surface.gl_texture, target_level as i32);
        unsafe {
            glBindVertexArray(self.vao);
            glViewport(0, 0, viewport_size.width as i32, viewport_size.height as i32);
            glUseProgram(program);
        }
        for (slot, binding) in slots.iter().enumerate() {
            match binding {
                SlotBinding::None => unsafe {
                    glActiveTexture(0x84c3 + slot as u32);
                    glBindTexture(GL_TEXTURE_2D, 0);
                },
                SlotBinding::Cpu(inp) => self.upload_cpu_slot(slot, inp),
                SlotBinding::Gpu(gpu) => unsafe {
                    glActiveTexture(0x84c3 + slot as u32);
                    glBindTexture(GL_TEXTURE_2D, gpu.surface.gl_texture);
                    Self::apply_sampler(
                        gpu.sampler,
                        gpu.max_level > gpu.base_level,
                        gpu.base_level as i32,
                        gpu.max_level as i32,
                    );
                },
            }
        }
        self.check()?;
        self.bind_uniforms(uniforms, extension, edr, extra_uniforms)?;

        let clipped = scissor != raster::PixelRect::full(viewport_size);
        unsafe {
            if clear_full_attachment && clipped {
                glClearColor(0.0, 0.0, 0.0, 0.0);
                glClear(0x4000);
            }
            if clipped {
                glEnable(GL_SCISSOR_TEST);
                glScissor(
                    scissor.x as i32,
                    scissor.y as i32,
                    scissor.width as i32,
                    scissor.height as i32,
                );
            }
            if self.timer_query != 0 {
                glBeginQuery(GL_TIME_ELAPSED, self.timer_query);
            }
            glClearColor(0.0, 0.0, 0.0, 0.0);
            glClear(0x4000);
            glDrawArrays(4, 0, vertex_count as i32);
            if self.timer_query != 0 {
                glEndQuery(GL_TIME_ELAPSED);
            }
            if self.timer_query != 0 {
                let mut elapsed = 0;
                glGetQueryObjectui64v(self.timer_query, GL_QUERY_RESULT, &mut elapsed);
                self.draw_time_ns = self.draw_time_ns.saturating_add(elapsed);
            }
            if clipped {
                glDisable(GL_SCISSOR_TEST);
            }
        }
        self.check()?;
        self.draws += 1;
        Ok(())
    }

    /// Execute a draw into the owned primary target within `rect` and read back `rect` to CPU `Vec<f32>`,
    /// binding GPU-resident [`PooledSurface`]s directly without re-uploading from CPU RAM.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_rect_with_slots(
        &mut self,
        vertex: Option<&str>,
        fragment: &str,
        slots: [SlotBinding<'_>; 3],
        uniforms: &[u8],
        extension: &[u8],
        edr: f32,
        extra_uniforms: &[(u32, &[u8])],
        vertex_count: u32,
        output_size: Size,
        rect: raster::PixelRect,
    ) -> Result<Vec<f32>> {
        output_size.validate()?;
        rect.check(output_size)?;
        if output_size.width > self.size.width || output_size.height > self.size.height {
            return Err("output viewport exceeds render target".into());
        }
        self.current()?;
        let program = self.program(vertex.unwrap_or(DEFAULT_VERTEX), fragment)?;

        let cpu_plans: [Option<Vec<Size>>; 3] = std::array::from_fn(|i| match &slots[i] {
            SlotBinding::Cpu(inp) => Some(
                std::iter::once(inp.image.size)
                    .chain(inp.mipmaps.iter().map(|m| m.size))
                    .collect(),
            ),
            _ => None,
        });
        if cpu_plans.iter().any(Option::is_some) {
            self.prepare_cpu_slots(&cpu_plans)?;
        }

        self.bind_fbo_attachment(self.target_tex, 0);
        unsafe {
            glBindVertexArray(self.vao);
            glViewport(0, 0, output_size.width as i32, output_size.height as i32);
            glUseProgram(program);
        }
        for (slot, binding) in slots.iter().enumerate() {
            match binding {
                SlotBinding::None => unsafe {
                    glActiveTexture(0x84c3 + slot as u32);
                    glBindTexture(GL_TEXTURE_2D, 0);
                },
                SlotBinding::Cpu(inp) => self.upload_cpu_slot(slot, inp),
                SlotBinding::Gpu(gpu) => unsafe {
                    glActiveTexture(0x84c3 + slot as u32);
                    glBindTexture(GL_TEXTURE_2D, gpu.surface.gl_texture);
                    Self::apply_sampler(
                        gpu.sampler,
                        gpu.max_level > gpu.base_level,
                        gpu.base_level as i32,
                        gpu.max_level as i32,
                    );
                },
            }
        }
        if let Err(error) = self.check() {
            for (mut surf, _) in self.active_slots.iter_mut().filter_map(Option::take) {
                surf.flags9c |= 1;
                let _ = self.surface_pool.release(surf, |tex| unsafe {
                    glDeleteTextures(1, &tex);
                });
            }
            return Err(error);
        }
        self.bind_uniforms(uniforms, extension, edr, extra_uniforms)?;

        let mut output = vec![0.0f32; rect.width as usize * rect.height as usize * 4];
        let (x, y, w, h) = (
            rect.x as i32,
            rect.y as i32,
            rect.width as i32,
            rect.height as i32,
        );
        let clipped = rect != raster::PixelRect::full(output_size);
        unsafe {
            if clipped {
                glEnable(GL_SCISSOR_TEST);
                glScissor(x, y, w, h);
            }
            if self.timer_query != 0 {
                glBeginQuery(GL_TIME_ELAPSED, self.timer_query);
            }
            glClearColor(0.0, 0.0, 0.0, 0.0);
            glClear(0x4000);
            glDrawArrays(4, 0, vertex_count as i32);
            if self.timer_query != 0 {
                glEndQuery(GL_TIME_ELAPSED);
            }
            glReadPixels(x, y, w, h, GL_RGBA, GL_FLOAT, output.as_mut_ptr().cast());
            if self.timer_query != 0 {
                let mut elapsed = 0;
                glGetQueryObjectui64v(self.timer_query, GL_QUERY_RESULT, &mut elapsed);
                self.draw_time_ns = self.draw_time_ns.saturating_add(elapsed);
            }
            if clipped {
                glDisable(GL_SCISSOR_TEST);
            }
        }
        self.check()?;
        self.draws += 1;
        if !output.iter().all(|v| v.is_finite()) {
            return Err("nonfinite render output".into());
        }
        Ok(output)
    }

    pub fn render(&mut self, pass: &Pass<'_>) -> Result<Vec<f32>> {
        self.render_region(pass, self.size)
    }

    // Smaller mip outputs use a smaller viewport in the same owned target.
    fn render_region(&mut self, pass: &Pass<'_>, output_size: Size) -> Result<Vec<f32>> {
        self.render_rect(pass, output_size, raster::PixelRect::full(output_size))
    }

    // Crop the draw/readback while retaining full-viewport UVs and derivatives.
    fn render_rect(
        &mut self,
        pass: &Pass<'_>,
        output_size: Size,
        rect: raster::PixelRect,
    ) -> Result<Vec<f32>> {
        output_size.validate()?;
        rect.check(output_size)?;
        if output_size.width > self.size.width || output_size.height > self.size.height {
            return Err("output viewport exceeds render target".into());
        }
        if !matches!(pass.vertex_count, 3 | 6) || !pass.edr.is_finite() {
            return Err("finite EDR and triangle/quad vertex count required".into());
        }
        if pass.fragment.len() > 1024 * 1024
            || pass.vertex.is_some_and(|v| v.len() > 1024 * 1024)
        {
            return Err("shader exceeds source limit".into());
        }
        let bpp = self.surface_format().bytes_per_pixel();
        let mut required = self.size.pixels() * bpp;
        for image in [&pass.source, &pass.sdf]
            .into_iter()
            .chain(pass.noise.as_ref())
        {
            image.image.validate()?;
            required += image.image.size.pixels() * bpp;
            let mut previous = image.image.size;
            for level in image.mipmaps {
                level.validate()?;
                let expected = Size {
                    width: (previous.width / 2).max(1),
                    height: (previous.height / 2).max(1),
                };
                if previous.width == 1 && previous.height == 1 || level.size != expected {
                    return Err("invalid mip chain".into());
                }
                previous = level.size;
                required += level.size.pixels() * bpp;
            }
        }
        if required > self.budget {
            return Err("pass exceeds texture budget".into());
        }

        let slots = [
            SlotBinding::Cpu(&pass.source),
            SlotBinding::Cpu(&pass.sdf),
            pass.noise.as_ref().map_or(SlotBinding::None, SlotBinding::Cpu),
        ];
        self.render_rect_with_slots(
            pass.vertex,
            pass.fragment,
            slots,
            pass.uniforms,
            pass.extension,
            pass.edr,
            pass.extra_uniforms,
            pass.vertex_count,
            output_size,
            rect,
        )
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        unsafe {
            if self.current().is_ok() {
                if self.timer_query != 0 {
                    glDeleteQueries(1, &self.timer_query);
                }
                glUseProgram(0);
                for p in &self.programs {
                    glDeleteProgram(p.name);
                }
                for slot in &mut self.active_slots {
                    if let Some((surf, _)) = slot.take() {
                        let _ = self.surface_pool.release(surf, |tex| {
                            glDeleteTextures(1, &tex);
                        });
                    }
                }
                self.surface_pool.destroy_all(|tex| {
                    glDeleteTextures(1, &tex);
                });
                if self.target_tex != 0 {
                    glDeleteTextures(1, &self.target_tex);
                }
                for b in self.buffers.iter().flatten() {
                    glDeleteBuffers(1, &b.name);
                }
                glDeleteFramebuffers(1, &self.fbo);
                glDeleteVertexArrays(1, &self.vao);
                eglMakeCurrent(self.display, ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
            }
            eglDestroyContext(self.display, self.context);
        }
    }
}
