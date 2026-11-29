//! Verification of QuartzCore `CA::OGL::Context` / `MetalContext` surface allocation,
//! Best-Fit pooling, `4`/`40`-frame TTL garbage collection, variable-blur ROI planning,
//! and sub-region / `RGBA16F` GPU execution against the `26A434` / `26B123` ARM64 image.

use liquid_glass_core::{
    Renderer, Size,
    frame::Frame,
    matching::{GlassContainer, GlassEntry},
    material::recipe::RecipeRole,
    overlay::Appearance,
    raster::{Scale, Viewport},
    shape::Rectangle,
    surface::{
        INFINITE_SURFACE_BOUNDS, PurgeableState, SurfaceAllocationPolicy, SurfaceBounds,
        SurfaceFormat, SurfacePool, SurfaceProperties, apply_base_mip_omission,
        compute_variable_blur_parameters, resolve_surface_allocation, surface_flags,
    },
};

#[test]
fn surface_allocation_matches_26a434_arm64_capacity_and_alignment_oracle() {
    let base_policy = SurfaceAllocationPolicy::apple_rgba32f();
    let flags = surface_flags::DEFAULT_BLUR;

    // Exact 48-case matrix from `shaders/check_native_surface_allocation.py`.
    for format in [
        SurfaceFormat::Rgba8Unorm,
        SurfaceFormat::Bgra8Unorm,
        SurfaceFormat::Rgba16Float,
        SurfaceFormat::Rgba32Float,
    ] {
        for (w, h) in [(32, 24), (100, 30), (65, 63), (128, 128), (17, 200), (31, 513)] {
            for pow2 in [false, true] {
                let policy = SurfaceAllocationPolicy { destination_format: format, ..base_policy };
                let req_flags = flags | if pow2 { surface_flags::POWER_OF_TWO } else { 0 };
                let bounds = SurfaceBounds::new(-7, 5, w, h);
                let props = SurfaceProperties { flags: 1, mip_count: 4, colorspace_tag: 0, extra: 0 };
                let actual = resolve_surface_allocation(bounds, req_flags, props, &policy).unwrap();

                let cw = if pow2 { (w as u32).next_power_of_two() } else { w as u32 };
                let ch = if pow2 { (h as u32).next_power_of_two() } else { h as u32 };
                let expected = if pow2 {
                    [cw, ch]
                } else {
                    [cw.next_multiple_of(64).max(64), ch.next_multiple_of(64).max(64)]
                };
                assert_eq!(actual.size, expected, "{format:?} ({w},{h}) pow2={pow2}");
                assert_eq!(actual.bounds, bounds);
                assert_eq!(actual.format, format);
                assert_eq!(actual.flags98 & 0x1000_0001, 0x1000_0001);
                assert_eq!(actual.flags12c & 0x0f, 1);
                assert_eq!(actual.edr_scale, 1.0);
                assert_eq!(
                    actual.valid_extent,
                    [(w as u32 + 1).min(expected[0]), (h as u32 + 1).min(expected[1])]
                );
            }
        }
    }

    // Configured alignment, minimum_dimension, and HDR scale (`0x18b2444c0..0x18b244808`).
    for alignment in [32.0f32, 96.0] {
        for minimum in [0u8, 128] {
            let policy = SurfaceAllocationPolicy {
                surface_alignment: alignment,
                minimum_dimension: minimum,
                hdr_scale: 4.0,
                ..base_policy
            };
            let actual = resolve_surface_allocation(
                SurfaceBounds::new(0, 0, 70, 75),
                flags | surface_flags::HDR_SCALE,
                SurfaceProperties { flags: 1, mip_count: 4, colorspace_tag: 0, extra: 0 },
                &policy,
            )
            .unwrap();
            let a = alignment as u32;
            let expected = [
                (70u32.div_ceil(a) * a).max(u32::from(minimum)),
                (75u32.div_ceil(a) * a).max(u32::from(minimum)),
            ];
            assert_eq!(actual.size, expected);
            assert_eq!(actual.edr_scale, 4.0);
            assert_ne!(actual.flags64 & surface_flags::HDR_SCALE, 0);
        }
    }

    // Page-size row-packing branch (`0x18b244244..0x18b244280`): 64 KiB pages with 4 B/px => row_align = 256.
    let big_page = SurfaceAllocationPolicy {
        page_size: 65_536,
        surface_alignment: 32.0,
        ..base_policy
    };
    let packed = resolve_surface_allocation(
        SurfaceBounds::new(0, 0, 17, 130),
        flags,
        SurfaceProperties::SINGLE_LEVEL,
        &big_page,
    )
    .unwrap();
    assert_eq!(packed.size, [64, 256]);

    // Invalid inputs rejected before resource creation.
    assert!(resolve_surface_allocation(
        SurfaceBounds::new(0, 0, 0, 8),
        flags,
        SurfaceProperties::SINGLE_LEVEL,
        &base_policy
    )
    .is_err());
    assert!(resolve_surface_allocation(
        SurfaceBounds::new(0, 0, 20_000, 8),
        flags,
        SurfaceProperties::SINGLE_LEVEL,
        &base_policy
    )
    .is_err());
    assert!(resolve_surface_allocation(
        SurfaceBounds::new(0, 0, 32, 24),
        flags,
        SurfaceProperties::SINGLE_LEVEL,
        &SurfaceAllocationPolicy { texture_feature_supported: true, ..base_policy }
    )
    .is_err());
}

#[test]
fn variable_blur_roi_planner_matches_26a434_arm64_instructions() {
    // Documented example from `NATIVE-ROI-UND-BLURPLANUNG.md`:
    // source (0, 0, 256, 128), radii 0 / 4, scale 1 => ROI (-16, -16, 288, 160), 4 levels (last_mip = 3).
    let size = Size::new(256, 128).unwrap();
    let params = compute_variable_blur_parameters(
        size,
        Some(SurfaceBounds::new(0, 0, 256, 128)),
        0.0,
        4.0,
        1.0,
        false,
    )
    .unwrap();
    assert!(!params.unbounded);
    assert_eq!(params.first_level, 0);
    assert_eq!(params.level_count, 4);
    assert_eq!(params.bounds, SurfaceBounds::new(-16, -16, 288, 160));

    // Base-mip omission (`first_level > 0 && !keep_base_mip`) halves ROI toward zero and decrements level count by 1.
    let nonzero_low = compute_variable_blur_parameters(
        size,
        Some(SurfaceBounds::new(0, 0, 256, 128)),
        2.0,
        4.0,
        1.0,
        false,
    )
    .unwrap();
    assert!(nonzero_low.first_level > 0);
    let (omitted_bounds, omitted_levels, omitted_scale) =
        apply_base_mip_omission(&nonzero_low, 1.0, false);
    assert_eq!(omitted_levels, nonzero_low.level_count - 1);
    assert_eq!(omitted_scale, 0.5);
    assert_eq!(
        omitted_bounds,
        SurfaceBounds::new(
            nonzero_low.bounds.x / 2,
            nonzero_low.bounds.y / 2,
            nonzero_low.bounds.width / 2,
            nonzero_low.bounds.height / 2,
        )
    );

    let inf = compute_variable_blur_parameters(size, None, 0.0, 4.0, 1.0, false).unwrap();
    assert!(inf.unbounded);
    assert_eq!(inf.bounds, INFINITE_SURFACE_BOUNDS);
}

#[test]
fn best_fit_25_percent_waste_lifo_fence_and_4_vs_40_frame_ttl_collection() {
    let mut next_tex = 100u32;
    let mut deleted = Vec::new();
    let mut pool = SurfacePool::new(SurfaceAllocationPolicy::apple_rgba16f(), 16 * 1024 * 1024).unwrap();
    let flags = surface_flags::PERSISTENT_BEST_FIT | surface_flags::FRAME_FENCE;

    // Allocate two 128x128 surfaces and one 192x192 surface.
    let s128_older = pool
        .acquire(
            SurfaceBounds::new(0, 0, 80, 80),
            flags,
            SurfaceProperties::SINGLE_LEVEL,
            0,
            |_, _| {
                next_tex += 1;
                Ok(next_tex)
            },
            |t| deleted.push(t),
        )
        .unwrap();
    let s128_newer = pool
        .acquire(
            SurfaceBounds::new(0, 0, 90, 90),
            flags,
            SurfaceProperties::SINGLE_LEVEL,
            0x20, // 40-frame extended TTL tier (`0x18dd4f684`)
            |_, _| {
                next_tex += 1;
                Ok(next_tex)
            },
            |t| deleted.push(t),
        )
        .unwrap();
    let s192 = pool
        .acquire(
            SurfaceBounds::new(0, 0, 150, 150),
            flags,
            SurfaceProperties::SINGLE_LEVEL,
            0,
            |_, _| {
                next_tex += 1;
                Ok(next_tex)
            },
            |t| deleted.push(t),
        )
        .unwrap();

    let id_older = s128_older.gl_texture;
    let id_newer = s128_newer.gl_texture;
    let id_192 = s192.gl_texture;

    // Release in order: s192, s128_older (TTL=4), s128_newer (TTL=40 -> LIFO head!).
    pool.release(s192, |t| deleted.push(t)).unwrap();
    pool.release(s128_older, |t| deleted.push(t)).unwrap();
    pool.release(s128_newer, |t| deleted.push(t)).unwrap();

    // Same frame_id with FRAME_FENCE (`0x4000`): cannot reuse yet; allocates fresh!
    let fenced = pool
        .acquire(
            SurfaceBounds::new(0, 0, 100, 100),
            flags,
            SurfaceProperties::SINGLE_LEVEL,
            0,
            |_, _| {
                next_tex += 1;
                Ok(next_tex)
            },
            |t| deleted.push(t),
        )
        .unwrap();
    assert_eq!(fenced.gl_texture, 104);
    // Non-poolable (`flags9c & 1`) destroys immediately on release (`0x18dd4f650`).
    let mut unpooled = fenced;
    unpooled.flags9c |= 1;
    pool.release(unpooled, |t| deleted.push(t)).unwrap();
    assert_eq!(deleted, vec![104]);

    // Advance frame via `collect(false)`: TTLs tick (40->39, 4->3, 4->3), frame_id advances.
    pool.collect(false, |t| deleted.push(t));

    // Requesting (100, 100) -> aligned (128, 128):
    // - 192x192 has >25% waste (36864 - 16384 = 20480 > 4096) -> rejected!
    // - Both 128x128 have 0 waste; strict `<` keeps the LIFO head (`id_newer`)!
    let hit = pool
        .acquire(
            SurfaceBounds::new(12, 18, 100, 100),
            flags,
            SurfaceProperties::SINGLE_LEVEL,
            0x20,
            |_, _| panic!("expected pool hit"),
            |t| deleted.push(t),
        )
        .unwrap();
    assert_eq!(hit.gl_texture, id_newer);
    pool.release(hit, |t| deleted.push(t)).unwrap(); // Reset `id_newer` TTL to 40.

    // Tick 1: `id_older` & `id_192` go 3 -> 2 (transition to Volatile!), `id_newer` goes 40 -> 39 (NonVolatile).
    pool.collect(false, |t| deleted.push(t));
    let by_tex = |tex: u32| pool.free_surfaces().iter().find(|s| s.gl_texture == tex).unwrap();
    assert_eq!(by_tex(id_older).purgeable, PurgeableState::Volatile);
    assert_eq!(by_tex(id_192).purgeable, PurgeableState::Volatile);
    assert_eq!(by_tex(id_newer).purgeable, PurgeableState::NonVolatile);

    // Tick 2: 2 -> 1 (still alive, Volatile).
    pool.collect(false, |t| deleted.push(t));
    assert_eq!(pool.stats().free_count, 3);

    // Tick 3: 1 -> 0 (`id_older` and `id_192` are evicted!), while `id_newer` (TTL=37) survives!
    pool.collect(false, |t| deleted.push(t));
    assert_eq!(pool.stats().free_count, 1);
    assert!(deleted.contains(&id_older) && deleted.contains(&id_192));
    assert_eq!(pool.free_surfaces()[0].gl_texture, id_newer);

    // `collect(true)` purges everything immediately.
    pool.collect(true, |t| deleted.push(t));
    assert_eq!(pool.stats().free_count, 0);
    assert_eq!(pool.stats().resident_bytes, 0);
}

#[test]
fn animated_subregion_pooling_rgba16f_vram_halving_and_zero_draw_idle() {
    let viewport = Viewport::new(480, 320, Scale::One).unwrap();
    let size = viewport.pixels();
    let bg_pixels: Vec<[f32; 4]> = (0..size.pixels())
        .map(|i| {
            let x = (i % size.width as usize) as f32 / size.width as f32;
            let y = (i / size.width as usize) as f32 / size.height as f32;
            [0.15 + 0.55 * x, 0.22 + 0.40 * y, 0.65 - 0.30 * x, 1.0]
        })
        .collect();
    let backdrop = Frame::new(viewport, bg_pixels).unwrap();

    let mut r32 = Renderer::with_surface_policy(
        size,
        64 * 1024 * 1024,
        SurfaceAllocationPolicy::apple_rgba32f(),
    )
    .unwrap();
    let mut r16 = Renderer::with_surface_policy(
        size,
        64 * 1024 * 1024,
        SurfaceAllocationPolicy::apple_rgba16f(),
    )
    .unwrap();

    let mut c32 = GlassContainer::new();
    let mut c16 = GlassContainer::new();

    let entry_at = |x: f64, w: f64| {
        let mut e = GlassEntry::new(
            1,
            Rectangle { origin: [x, 130.0], size: [w, 44.0], radii: [22.0; 4], continuous: true },
        );
        e.role = RecipeRole::Regular;
        e.appearance = Appearance::Light;
        e
    };

    c32.submit(&[entry_at(80.0, 96.0)], 0.0).unwrap();
    c16.submit(&[entry_at(80.0, 96.0)], 0.0).unwrap();
    let f32_initial = c32.render(&mut r32, &backdrop, 0.0).unwrap();
    let f16_initial = c16.render(&mut r16, &backdrop, 0.0).unwrap();

    // Half-float (`RGhA` = 8 B/px) uses strictly half the VRAM of `RGfA` (16 B/px) while matching visually!
    assert_eq!(r16.stats().resident_texture_bytes * 2, r32.stats().resident_texture_bytes);
    // And sub-region SDF allocation uses far less VRAM than 3 full-viewport textures (`3 * 320 * 200 * 16 = 3,072,000`).
    assert!(r32.stats().resident_texture_bytes < size.pixels() * 16 * 3);

    let max_diff = f32_initial
        .pixels()
        .iter()
        .zip(f16_initial.pixels())
        .flat_map(|(a, b)| (0..4).map(move |c| (a[c] - b[c]).abs()))
        .fold(0.0f32, f32::max);
    assert!(max_diff < 0.004, "RGBA16F vs RGBA32F max channel diff: {max_diff}");

    // Animate small stretches & translations within the same 64px SDF bucket: 0 new texture allocations!
    let warm_allocs = r16.stats().texture_allocations;
    c16.submit(&[entry_at(112.0, 108.0)], 0.016).unwrap();
    for step in 1..=12 {
        c16.render(&mut r16, &backdrop, 0.016 + f64::from(step) * 0.016)
            .unwrap();
    }
    assert_eq!(r16.stats().texture_allocations, warm_allocs);

    // Settle animation completely (stepping within `Spring::advance`'s 1.0s wakeup clamp),
    // then render idle frames: 0 GPU draws (`FrameCache` hit) and 4-frame TTL cleanup!
    for t in [1.0, 2.0, 3.0, 4.0, 5.0] {
        let _ = c16.advance(t).unwrap();
    }
    let _settled = c16.render(&mut r16, &backdrop, 5.0).unwrap();
    assert!(!c16.advance(5.0).unwrap());
    let draws_before_idle = r16.stats().draws;
    for step in 1..=5 {
        c16.render(&mut r16, &backdrop, 5.0 + f64::from(step) * 0.1)
            .unwrap();
    }
    assert_eq!(r16.stats().draws, draws_before_idle, "settled idle frames must perform 0 GPU draws");
    assert_eq!(
        r16.surface_stats().free_count,
        0,
        "4-frame TTL collector must reclaim idle pooled GPU textures"
    );
}
